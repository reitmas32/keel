import { PGlite } from "@electric-sql/pglite";
import { nodePgConnector, type PgConnection, type PgConnector } from "./pg-admin";

/**
 * A Postgres for the database-project tests to create roles in: the server at TEST_POSTGRES_DSN when it is set (CI),
 * where roles can also sign in; else PGlite, one in-memory database where the test is the superuser.
 */
export interface TestPostgresServer {
  /** Connects as the server's admin to the database asked for, whatever address and credentials keel passes. */
  connector: PgConnector;
  /** Every connection keel asked for, to check which address and user it used. */
  requested: PgConnection[];
  /** The admin's real connection. */
  admin: PgConnection;
  /** Whether roles can sign in (a real server). */
  real: boolean;
  /** Fails the next connections like an unreachable server or rejected credentials. */
  failWith?: Error & { code?: string };
  query(sql: string, params?: unknown[]): Promise<Record<string, unknown>[]>;
  close(): Promise<void>;
}

export async function openTestPostgresServer(): Promise<TestPostgresServer> {
  const dsn = process.env.TEST_POSTGRES_DSN;
  const requested: PgConnection[] = [];
  let server: TestPostgresServer;

  if (dsn) {
    const url = new URL(dsn);
    const admin: PgConnection = {
      host: url.hostname,
      port: Number(url.port || 5432),
      user: decodeURIComponent(url.username),
      password: decodeURIComponent(url.password),
      database: url.pathname.slice(1),
    };
    server = {
      requested,
      admin,
      real: true,
      connector: async (c) => {
        requested.push(c);
        if (server.failWith) throw server.failWith;
        return nodePgConnector({ ...admin, database: c.database });
      },
      query: async (sql, params) => {
        const session = await nodePgConnector(admin);
        try {
          return (await session.query(sql, params)).rows;
        } finally {
          await session.end();
        }
      },
      close: async () => {},
    };
    return server;
  }

  const pglite = await PGlite.create();
  const [row] = (
    await pglite.query<{ user: string; db: string }>("SELECT current_user AS user, current_database() AS db")
  ).rows;
  const admin: PgConnection = {
    host: "pglite",
    port: 5432,
    user: row?.user ?? "postgres",
    password: "",
    database: row?.db ?? "postgres",
  };
  const query = async (sql: string, params?: unknown[]) =>
    (await pglite.query<Record<string, unknown>>(sql, params)).rows;
  server = {
    requested,
    admin,
    real: false,
    connector: async (c) => {
      requested.push(c);
      if (server.failWith) throw server.failWith;
      return { query: async (sql, params) => ({ rows: await query(sql, params) }), end: async () => {} };
    },
    query,
    close: () => pglite.close(),
  };
  return server;
}
