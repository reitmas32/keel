import pg from "pg";
import type { Db, Row, SqlValue } from "./db";
import { POSTGRES_SCHEMA_NAME } from "./env";
import { logger } from "./log";
import { applyPostgresMigrations } from "./postgres-schema.mjs";

/** What keel uses of a node-postgres connection. */
export interface PgClientLike {
  query(text: string, values?: unknown[]): Promise<{ rows: Row[]; rowCount: number | null }>;
}

/** What keel uses of a node-postgres Pool. Tests implement it over PGlite (see testing-postgres.ts). */
export interface PgPoolLike extends PgClientLike {
  connect(): Promise<PgClientLike & { release(error?: Error): void }>;
  end(): Promise<void>;
}

const translated = new Map<string, string>();

/** Rewrites `?` placeholders to `$1, $2…`, leaving `?` inside quoted strings and identifiers alone. */
export function toPostgresPlaceholders(sql: string): string {
  const cached = translated.get(sql);
  if (cached !== undefined) return cached;
  let out = "";
  let n = 0;
  let quote: string | undefined;
  for (const char of sql) {
    if (quote) {
      if (char === quote) quote = undefined;
    } else if (char === "'" || char === '"') {
      quote = char;
    } else if (char === "?") {
      out += `$${++n}`;
      continue;
    }
    out += char;
  }
  translated.set(sql, out);
  return out;
}

/** Statements on one connection, already inside a transaction. */
class PostgresConnection implements Db {
  readonly dialect = "postgres";

  constructor(private readonly client: PgClientLike) {}

  async all(sql: string, params: SqlValue[] = []): Promise<Row[]> {
    return (await this.client.query(toPostgresPlaceholders(sql), params)).rows;
  }

  async get(sql: string, params: SqlValue[] = []): Promise<Row | undefined> {
    return (await this.all(sql, params))[0];
  }

  async run(sql: string, params: SqlValue[] = []): Promise<{ changes: number }> {
    return { changes: (await this.client.query(toPostgresPlaceholders(sql), params)).rowCount ?? 0 };
  }

  async exec(sql: string): Promise<void> {
    await this.client.query(sql);
  }

  /** Already inside a transaction: join it. */
  transaction<T>(fn: (tx: Db) => Promise<T>): Promise<T> {
    return fn(this);
  }

  async close(): Promise<void> {}
}

/**
 * Postgres over a connection pool. Each statement outside a transaction takes any free connection;
 * `transaction` holds one connection from BEGIN to COMMIT so row locks (`FOR UPDATE`) work.
 */
export class PostgresDb extends PostgresConnection {
  constructor(private readonly pool: PgPoolLike) {
    super(pool);
  }

  /**
   * Wraps the pool and applies pending migrations before anything else can query it. With `schema`, creates that
   * schema first if it is missing; the pool's connections must already have it as their search_path (see
   * `postgresPoolConfig`), so the migrations, `schema_migrations` and every query land in it.
   */
  static async open(pool: PgPoolLike, { schema }: { schema?: string } = {}): Promise<PostgresDb> {
    const db = new PostgresDb(pool);
    if (schema) await ensureSchema(pool, schema);
    await db.transaction((tx) =>
      applyPostgresMigrations(async (sql, params) => ({ rows: await tx.all(sql, params as SqlValue[]) })),
    );
    return db;
  }

  override async transaction<T>(fn: (tx: Db) => Promise<T>): Promise<T> {
    const client = await this.pool.connect();
    try {
      await client.query("BEGIN");
      const result = await fn(new PostgresConnection(client));
      await client.query("COMMIT");
      client.release();
      return result;
    } catch (error) {
      // A connection that can't even roll back is broken: release it with the error so the pool discards it.
      await client.query("ROLLBACK").then(
        () => client.release(),
        (rollbackError: Error) => client.release(rollbackError),
      );
      throw error;
    }
  }

  private closing: Promise<void> | undefined;

  /** Ends the pool once; calling it again waits for that same end (pg throws if `end` runs twice). */
  override close(): Promise<void> {
    this.closing ??= this.pool.end();
    return this.closing;
  }
}

/**
 * Creates `schema` unless it exists. Checked first because CREATE SCHEMA IF NOT EXISTS still needs the CREATE
 * privilege on the database, which a role given an existing schema may lack.
 */
async function ensureSchema(pool: PgClientLike, schema: string): Promise<void> {
  if (!POSTGRES_SCHEMA_NAME.test(schema)) throw new Error(`POSTGRES_SCHEMA inválido: ${schema}`);
  const { rows } = await pool.query("SELECT 1 FROM pg_namespace WHERE nspname = $1", [schema]);
  if (rows.length === 0) await pool.query(`CREATE SCHEMA IF NOT EXISTS ${schema}`);
}

/**
 * node-postgres settings for keel's pool. With `schema`, every connection starts with it as its search_path (a
 * startup parameter, so it holds before the first query and after a reconnect). Only that schema: keel's tables and
 * `schema_migrations` never fall back to public.
 */
export function postgresPoolConfig(dsn: string, schema?: string): pg.PoolConfig {
  if (schema !== undefined && !POSTGRES_SCHEMA_NAME.test(schema))
    throw new Error(`POSTGRES_SCHEMA inválido: ${schema}`);
  return { connectionString: dsn, max: 10, ...(schema && { options: `-c search_path=${schema}` }) };
}

/** Connects to `dsn` (postgres://user:pass@host:5432/db) and migrates the schema, in `schema` when given. */
export async function openPostgresDb(dsn: string, { schema }: { schema?: string } = {}): Promise<PostgresDb> {
  const pool = new pg.Pool(postgresPoolConfig(dsn, schema));
  // An idle connection dropped by the server must not crash the process; the pool replaces it.
  pool.on("error", (error) => logger.error("conexión a Postgres perdida", { error: error.message }));
  const like: PgPoolLike = {
    query: (text, values) => pool.query(text, values),
    connect: () => pool.connect(),
    end: () => pool.end(),
  };
  // A failed start (unreachable server, migration error) must not leave the pool's connections open.
  return PostgresDb.open(like, { schema }).catch(async (error) => {
    await pool.end().catch(() => {});
    throw error;
  });
}
