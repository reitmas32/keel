import { createHash, createHmac, pbkdf2Sync, randomBytes, randomInt } from "node:crypto";
import pg from "pg";
import { redactString } from "./redact";

/**
 * What keel does inside a Postgres it manages credentials for (a database project): check the admin credentials,
 * list databases and schemas, create a login role with grants, change its password and drop it. Every statement goes
 * through a `PgConnector`, so tests run it on PGlite or a throwaway Postgres.
 *
 * Passwords never travel in clear: keel sends Postgres a SCRAM-SHA-256 verifier (what `\password` in psql does), so a
 * server that logs DDL (`log_statement = ddl`) doesn't write the password to its log.
 */

/** Where and as whom keel connects. */
export interface PgConnection {
  host: string;
  port: number;
  user: string;
  password: string;
  database: string;
}

export interface PgSession {
  query(sql: string, params?: unknown[]): Promise<{ rows: Record<string, unknown>[] }>;
  end(): Promise<void>;
}

export type PgConnector = (connection: PgConnection) => Promise<PgSession>;

export const PG_CONNECT_TIMEOUT_MS = 5_000;

/** node-postgres, one short-lived client per operation (keel manages few credentials, rarely). */
export const nodePgConnector: PgConnector = async (connection) => {
  const client = new pg.Client({
    ...connection,
    connectionTimeoutMillis: PG_CONNECT_TIMEOUT_MS,
    statement_timeout: 30_000,
    application_name: "keel",
  });
  // An error on an idle client (the server restarting) must not crash keel.
  client.on("error", () => {});
  await client.connect();
  return { query: (sql, params) => client.query(sql, params), end: () => client.end() };
};

export class PgAdminError extends Error {
  override name = "PgAdminError";
  constructor(
    message: string,
    /** The HTTP status the admin should answer with. */
    readonly status = 400,
  ) {
    super(message);
  }
}

export const ACCESS_LEVELS = ["read", "write", "readwrite", "owner"] as const;
export type AccessLevel = (typeof ACCESS_LEVELS)[number];

export const ACCESS_LABELS: Record<AccessLevel, string> = {
  read: "Solo lectura",
  write: "Lectura y escritura, sin borrar",
  readwrite: "Lectura y escritura",
  owner: "Dueño del schema",
};

/**
 * What a role can reach: one schema of one database, at one level. `owner` creates the schema, or with `existing`
 * takes over one that exists (the schema and what is in it become the role's). `tables` narrows the grant to those
 * tables of the schema, without the ones created later.
 */
export interface DatabaseGrant {
  database: string;
  schema: string;
  level: AccessLevel;
  tables?: string[];
  existing?: boolean;
  /**
   * Also CREATE on the database: the role may create schemas there (it owns the ones it creates). For apps that run
   * `CREATE SCHEMA IF NOT EXISTS` at startup, which Postgres checks against the database even when the schema exists.
   */
  createSchemas?: boolean;
}

/** Role and new schema names keel accepts: lowercase, so they never need quoting by whoever uses them. */
const NAME = /^[a-z_][a-z0-9_]{0,62}$/;
const RESERVED_ROLES = new Set(["postgres", "public", "none", "current_user", "current_role", "session_user"]);

export function validateRoleName(name: string, adminUser?: string | null): string {
  const role = name.trim();
  if (!NAME.test(role)) {
    throw new PgAdminError(
      "Nombre de rol inválido: usa minúsculas, números y _ (empezando por letra o _), hasta 63 caracteres.",
    );
  }
  if (role.startsWith("pg_") || RESERVED_ROLES.has(role) || role === adminUser) {
    throw new PgAdminError(`El nombre ${role} está reservado; elige otro.`);
  }
  return role;
}

export function validateNewSchemaName(name: string): string {
  const schema = name.trim();
  if (!NAME.test(schema) || schema.startsWith("pg_") || schema === "information_schema") {
    throw new PgAdminError(
      `Nombre de schema inválido: ${schema || "(vacío)"}. Usa minúsculas, números y _, empezando por letra o _.`,
    );
  }
  return schema;
}

/** `"name"`, quoted for SQL. */
export const quoteIdent = (name: string) => `"${name.replaceAll('"', '""')}"`;
/** `'text'`, quoted for SQL (standard_conforming_strings, the default since Postgres 9.1). */
export const quoteLiteral = (text: string) => `'${text.replaceAll("'", "''")}'`;

const PASSWORD_ALPHABET = "ABCDEFGHJKLMNPQRSTUVWXYZabcdefghijkmnopqrstuvwxyz23456789";

/** 32 characters (~185 bits) safe in a URL, an env file and a shell: letters and digits only. */
export function generatePassword(length = 32): string {
  let out = "";
  for (let i = 0; i < length; i++) out += PASSWORD_ALPHABET[randomInt(PASSWORD_ALPHABET.length)];
  return out;
}

/**
 * The SCRAM-SHA-256 verifier Postgres stores for `password` (RFC 5802/7677), in the format `CREATE ROLE … PASSWORD`
 * accepts as already hashed: `SCRAM-SHA-256$<iterations>:<salt>$<StoredKey>:<ServerKey>`. keel's passwords are ASCII,
 * so SASLprep leaves them as they are.
 */
export function scramVerifier(password: string, salt = randomBytes(16), iterations = 4096): string {
  const salted = pbkdf2Sync(password, salt, iterations, 32, "sha256");
  const clientKey = createHmac("sha256", salted).update("Client Key").digest();
  const storedKey = createHash("sha256").update(clientKey).digest();
  const serverKey = createHmac("sha256", salted).update("Server Key").digest();
  return `SCRAM-SHA-256$${iterations}:${salt.toString("base64")}$${storedKey.toString("base64")}:${serverKey.toString("base64")}`;
}

/** `postgresql://role:password@host:port/database`. */
export function buildDsn(c: { user: string; password: string; host: string; port: number; database: string }) {
  const host = c.host.includes(":") && !c.host.startsWith("[") ? `[${c.host}]` : c.host;
  return `postgresql://${encodeURIComponent(c.user)}:${encodeURIComponent(c.password)}@${host}:${c.port}/${encodeURIComponent(c.database)}`;
}

const NETWORK_CODES = new Set(["ECONNREFUSED", "ETIMEDOUT", "ENOTFOUND", "EHOSTUNREACH", "ENETUNREACH", "EAI_AGAIN"]);

/** A Postgres or network error as a message for the admin, without anything secret in it. */
export function describePgError(error: unknown, where: string): PgAdminError {
  if (error instanceof PgAdminError) return error;
  const e = error as { code?: string; message?: string };
  const message = redactString(e.message ?? String(error));
  if ((e.code && NETWORK_CODES.has(e.code)) || /timeout|terminated unexpectedly/i.test(message)) {
    return new PgAdminError(
      `keel no alcanza ${where}: ${message}. keel solo llega a bases cuyo puerto ve por su red (la interna de Dokploy en el mismo servidor, Tailscale o un puerto publicado); configura el host y puerto de conexión del proyecto.`,
      502,
    );
  }
  if (e.code === "28P01" || e.code === "28000") {
    return new PgAdminError(`Postgres rechazó las credenciales en ${where}: ${message}`, 400);
  }
  if (e.code === "3D000") return new PgAdminError(`La base no existe en ${where}: ${message}`, 404);
  if (e.code === "42501") return new PgAdminError(`Permiso denegado en ${where}: ${message}`, 403);
  return new PgAdminError(`Postgres falló en ${where}: ${message}`, 502);
}

async function withSession<T>(
  connector: PgConnector,
  connection: PgConnection,
  fn: (session: PgSession) => Promise<T>,
): Promise<T> {
  const where = `${connection.host}:${connection.port}/${connection.database}`;
  let session: PgSession;
  try {
    session = await connector(connection);
  } catch (error) {
    throw describePgError(error, where);
  }
  try {
    return await fn(session);
  } catch (error) {
    throw describePgError(error, where);
  } finally {
    await session.end().catch(() => {});
  }
}

export interface AdminCheck {
  user: string;
  superuser: boolean;
  createRole: boolean;
  serverVersion: string;
}

/** Connects with the admin credentials and checks they can create roles. */
export async function checkAdmin(connector: PgConnector, connection: PgConnection): Promise<AdminCheck> {
  return withSession(connector, connection, async (session) => {
    const { rows } = await session.query(
      "SELECT current_user AS user, rolsuper, rolcreaterole, current_setting('server_version') AS version FROM pg_roles WHERE rolname = current_user",
    );
    const row = rows[0] ?? {};
    const check: AdminCheck = {
      user: String(row.user ?? connection.user),
      superuser: row.rolsuper === true,
      createRole: row.rolcreaterole === true || row.rolsuper === true,
      serverVersion: String(row.version ?? ""),
    };
    if (!check.createRole) {
      throw new PgAdminError(
        `${check.user} no puede crear roles (necesita SUPERUSER o CREATEROLE). Usa las credenciales del superusuario del Postgres.`,
      );
    }
    return check;
  });
}

const SYSTEM_SCHEMA = "nspname NOT LIKE 'pg\\_%' AND nspname <> 'information_schema'";

/** The databases a role can connect to (without templates), and the schemas of each. */
export async function listDatabaseObjects(
  connector: PgConnector,
  connection: PgConnection,
  { maxDatabases = 25 } = {},
): Promise<{ database: string; schemas: string[]; error?: string }[]> {
  const databases = await withSession(connector, connection, async (session) => {
    const { rows } = await session.query(
      "SELECT datname FROM pg_database WHERE datallowconn AND NOT datistemplate ORDER BY datname LIMIT $1",
      [maxDatabases],
    );
    return rows.map((r) => String(r.datname));
  });
  const out: { database: string; schemas: string[]; error?: string }[] = [];
  for (const database of databases) {
    try {
      const schemas = await withSession(connector, { ...connection, database }, async (session) => {
        const { rows } = await session.query(`SELECT nspname FROM pg_namespace WHERE ${SYSTEM_SCHEMA} ORDER BY 1`);
        return rows.map((r) => String(r.nspname));
      });
      out.push({ database, schemas });
    } catch (error) {
      out.push({ database, schemas: [], error: (error as Error).message });
    }
  }
  return out;
}

const roleExists = async (session: PgSession, role: string) =>
  (await session.query("SELECT 1 FROM pg_roles WHERE rolname = $1", [role])).rows.length > 0;

/**
 * Lets a CREATEROLE admin act as `role` (needed for `CREATE SCHEMA … AUTHORIZATION` and `REASSIGN OWNED`): since
 * Postgres 16 the creator only gets ADMIN OPTION on the roles it creates. A superuser needs nothing.
 */
async function joinRole(session: PgSession, role: string): Promise<void> {
  const { rows } = await session.query("SELECT rolsuper FROM pg_roles WHERE rolname = current_user");
  if (rows[0]?.rolsuper === true) return;
  await session.query(`GRANT ${quoteIdent(role)} TO CURRENT_USER`);
}

const TABLE_PRIVILEGES: Record<Exclude<AccessLevel, "owner">, { tables: string; sequences: string }> = {
  read: { tables: "SELECT", sequences: "SELECT" },
  // What an app usually needs: it never deletes rows (a soft delete is an UPDATE) nor changes the schema.
  write: { tables: "SELECT, INSERT, UPDATE", sequences: "USAGE, SELECT" },
  readwrite: { tables: "SELECT, INSERT, UPDATE, DELETE", sequences: "USAGE, SELECT, UPDATE" },
};

/** Applies the grants of one database, in one transaction. Returns warnings worth showing. */
async function applyGrants(
  session: PgSession,
  role: string,
  grants: DatabaseGrant[],
  revoke: DatabaseGrant[] = [],
): Promise<string[]> {
  const warnings: string[] = [];
  const r = quoteIdent(role);
  await session.query("BEGIN");
  try {
    for (const grant of revoke) await revokeGrant(session, role, grant);
    for (const grant of grants) {
      const s = quoteIdent(grant.schema);
      const { rows } = await session.query(
        "SELECT pg_get_userbyid(nspowner) AS owner FROM pg_namespace WHERE nspname = $1",
        [grant.schema],
      );
      if (grant.level === "owner") {
        if (rows.length === 0) {
          await session.query(`CREATE SCHEMA ${s} AUTHORIZATION ${r}`);
          continue;
        }
        if (!grant.existing) {
          throw new PgAdminError(
            `El schema ${grant.schema} ya existe en ${grant.database}; elige un nombre nuevo.`,
            409,
          );
        }
        await takeOverSchema(session, role, grant.schema);
        continue;
      }
      if (rows.length === 0) throw new PgAdminError(`El schema ${grant.schema} no existe en ${grant.database}.`, 404);
      const owner = String(rows[0]?.owner);
      const { tables, sequences } = TABLE_PRIVILEGES[grant.level];
      if (grant.tables?.length) {
        await session.query(`GRANT USAGE ON SCHEMA ${s} TO ${r}`);
        for (const table of grant.tables) {
          const { rows: found } = await session.query(
            "SELECT 1 FROM pg_class c JOIN pg_namespace n ON n.oid = c.relnamespace WHERE n.nspname = $1 AND c.relname = $2 AND c.relkind IN ('r', 'p', 'v', 'm')",
            [grant.schema, table],
          );
          if (found.length === 0) {
            throw new PgAdminError(`La tabla ${grant.schema}.${table} no existe en ${grant.database}.`, 404);
          }
          await session.query(`GRANT ${tables} ON ${s}.${quoteIdent(table)} TO ${r}`);
        }
        continue;
      }
      await session.query(`GRANT USAGE ON SCHEMA ${s} TO ${r}`);
      await session.query(`GRANT ${tables} ON ALL TABLES IN SCHEMA ${s} TO ${r}`);
      await session.query(`GRANT ${sequences} ON ALL SEQUENCES IN SCHEMA ${s} TO ${r}`);
      // Tables created later by the schema's owner (its migrations) get the same privileges. Altering another role's
      // defaults needs to be (or be a member of) that role; without it, only the admin's own new tables are covered.
      await session.query("SAVEPOINT keel_defaults");
      try {
        const forOwner = `ALTER DEFAULT PRIVILEGES FOR ROLE ${quoteIdent(owner)} IN SCHEMA ${s}`;
        await session.query(`${forOwner} GRANT ${tables} ON TABLES TO ${r}`);
        await session.query(`${forOwner} GRANT ${sequences} ON SEQUENCES TO ${r}`);
        await session.query("RELEASE SAVEPOINT keel_defaults");
      } catch {
        await session.query("ROLLBACK TO SAVEPOINT keel_defaults");
        warnings.push(
          `${grant.database}.${grant.schema}: las tablas que ${owner} cree después no quedan incluidas (el admin no puede cambiar los privilegios por defecto de ${owner}). Vuelve a crear la credencial o da GRANT a mano tras cada migración.`,
        );
      }
    }
    await session.query("COMMIT");
  } catch (error) {
    await session.query("ROLLBACK").catch(() => {});
    throw error;
  }
  return warnings;
}

/**
 * Undoes one grant keel gave: the table privileges (and the defaults for the tables created later), the schema's USAGE
 * and, for an owner, the schema itself and what is in it, which pass to the admin (nothing is dropped).
 */
async function revokeGrant(session: PgSession, role: string, grant: DatabaseGrant): Promise<void> {
  const r = quoteIdent(role);
  const s = quoteIdent(grant.schema);
  const { rows } = await session.query(
    "SELECT pg_get_userbyid(nspowner) AS owner, current_user AS me FROM pg_namespace WHERE nspname = $1",
    [grant.schema],
  );
  if (rows.length === 0) return; // The schema is gone: nothing left to revoke.
  const owner = String(rows[0]?.owner);
  if (grant.level === "owner") {
    if (owner === role) await takeOverSchema(session, String(rows[0]?.me), grant.schema);
    return;
  }
  if (grant.tables?.length) {
    for (const table of grant.tables) {
      await session.query(`REVOKE ALL ON ${s}.${quoteIdent(table)} FROM ${r}`).catch(() => {});
    }
  } else {
    await session.query(`REVOKE ALL ON ALL TABLES IN SCHEMA ${s} FROM ${r}`);
    await session.query(`REVOKE ALL ON ALL SEQUENCES IN SCHEMA ${s} FROM ${r}`);
    await session.query("SAVEPOINT keel_defaults");
    try {
      const forOwner = `ALTER DEFAULT PRIVILEGES FOR ROLE ${quoteIdent(owner)} IN SCHEMA ${s}`;
      await session.query(`${forOwner} REVOKE ALL ON TABLES FROM ${r}`);
      await session.query(`${forOwner} REVOKE ALL ON SEQUENCES FROM ${r}`);
      await session.query("RELEASE SAVEPOINT keel_defaults");
    } catch {
      await session.query("ROLLBACK TO SAVEPOINT keel_defaults");
    }
  }
  await session.query(`REVOKE ALL ON SCHEMA ${s} FROM ${r}`);
}

/**
 * Makes `role` the owner of an existing schema and of what is in it (tables, views, materialized views and the
 * sequences not tied to a column, which follow their table), so it can run its own migrations there. The admin must be
 * a superuser or a member of the current owners.
 */
async function takeOverSchema(session: PgSession, role: string, schema: string): Promise<void> {
  const r = quoteIdent(role);
  const s = quoteIdent(schema);
  await session.query(`ALTER SCHEMA ${s} OWNER TO ${r}`);
  const { rows } = await session.query(
    `SELECT c.relname, c.relkind FROM pg_class c JOIN pg_namespace n ON n.oid = c.relnamespace
      WHERE n.nspname = $1 AND c.relkind IN ('r', 'p', 'v', 'm', 'S') AND pg_get_userbyid(c.relowner) <> $2
        AND NOT (c.relkind = 'S' AND EXISTS (
          SELECT 1 FROM pg_depend d WHERE d.objid = c.oid AND d.classid = 'pg_class'::regclass AND d.deptype IN ('a', 'i')))
      ORDER BY c.relkind DESC, c.relname`,
    [schema, role],
  );
  const keyword: Record<string, string> = {
    r: "TABLE",
    p: "TABLE",
    v: "VIEW",
    m: "MATERIALIZED VIEW",
    S: "SEQUENCE",
  };
  for (const row of rows) {
    await session.query(`ALTER ${keyword[String(row.relkind)]} ${s}.${quoteIdent(String(row.relname))} OWNER TO ${r}`);
  }
}

/** Databases where some grant asks for CREATE (to create schemas). */
const creating = (grants: DatabaseGrant[]) => new Set(grants.filter((g) => g.createSchemas).map((g) => g.database));

const byDatabase = (grants: DatabaseGrant[]) => {
  const groups = new Map<string, DatabaseGrant[]>();
  for (const g of grants) groups.set(g.database, [...(groups.get(g.database) ?? []), g]);
  return groups;
};

/**
 * Creates a login role with `password` and applies `grants` (CONNECT on each database, then the schema privileges, in
 * one transaction per database). On any failure it undoes what it did (drops the role and what it owns) and throws.
 *
 * With `adopt`, a role that already exists (made by hand or by a script) is taken instead of refused: keel sets its
 * password and adds the grants. What it was granted before stays; on a failure it is left as it was, not dropped.
 */
export async function createRole(
  connector: PgConnector,
  admin: PgConnection,
  input: { role: string; password: string; grants: DatabaseGrant[]; adopt?: boolean },
): Promise<{ warnings: string[]; adopted: boolean }> {
  const role = validateRoleName(input.role, admin.user);
  if (input.grants.length === 0) throw new PgAdminError("Elige al menos una base y schema para la credencial.");
  const groups = byDatabase(input.grants);

  const adopted = await withSession(connector, admin, async (session) => {
    const verifier = quoteLiteral(scramVerifier(input.password));
    if (await roleExists(session, role)) {
      if (!input.adopt) throw new PgAdminError(`El rol ${role} ya existe en este Postgres.`, 409);
      const { rows } = await session.query("SELECT rolsuper FROM pg_roles WHERE rolname = $1", [role]);
      if (rows[0]?.rolsuper === true) throw new PgAdminError(`${role} es superusuario: keel no lo adopta.`, 400);
      await session.query(`ALTER ROLE ${quoteIdent(role)} WITH LOGIN PASSWORD ${verifier}`);
      return true;
    }
    await session.query(`CREATE ROLE ${quoteIdent(role)} LOGIN PASSWORD ${verifier}`);
    return false;
  });

  const warnings: string[] = adopted
    ? [`${role} ya existía: keel le puso contraseña nueva y sumó estos accesos; los que tenía antes se conservan.`]
    : [];
  try {
    await withSession(connector, admin, async (session) => {
      await joinRole(session, role);
      for (const database of groups.keys()) {
        await session.query(`GRANT CONNECT ON DATABASE ${quoteIdent(database)} TO ${quoteIdent(role)}`);
      }
      for (const database of creating(input.grants)) {
        await session.query(`GRANT CREATE ON DATABASE ${quoteIdent(database)} TO ${quoteIdent(role)}`);
      }
    });
    for (const [database, grants] of groups) {
      warnings.push(
        ...(await withSession(connector, { ...admin, database }, (session) => applyGrants(session, role, grants))),
      );
    }
  } catch (error) {
    if (!adopted) await dropRole(connector, admin, role, [...groups.keys()]).catch(() => {});
    throw error;
  }
  return { warnings, adopted };
}

/**
 * Changes what a role keel manages can reach: undoes `remove` and applies `add`, one transaction per database (a level
 * changed on a schema is in both). Databases it no longer reaches lose CONNECT. Returns warnings worth showing.
 */
export async function updateRoleGrants(
  connector: PgConnector,
  admin: PgConnection,
  role: string,
  change: { remove: DatabaseGrant[]; add: DatabaseGrant[]; keep: DatabaseGrant[] },
): Promise<{ warnings: string[] }> {
  const removed = byDatabase(change.remove);
  const added = byDatabase(change.add);
  const reached = new Set([...change.keep, ...change.add].map((g) => g.database));
  const warnings: string[] = [];
  await withSession(connector, admin, async (session) => {
    if (!(await roleExists(session, role)))
      throw new PgAdminError(`El rol ${role} ya no existe en este Postgres.`, 404);
    await joinRole(session, role);
    for (const database of added.keys()) {
      await session.query(`GRANT CONNECT ON DATABASE ${quoteIdent(database)} TO ${quoteIdent(role)}`);
    }
  });
  for (const database of new Set([...removed.keys(), ...added.keys()])) {
    warnings.push(
      ...(await withSession(connector, { ...admin, database }, (session) =>
        applyGrants(session, role, added.get(database) ?? [], removed.get(database) ?? []),
      )),
    );
  }
  const gone = [...removed.keys()].filter((d) => !reached.has(d));
  const wants = creating([...change.keep, ...change.add]);
  const had = creating([...change.keep, ...change.remove]);
  const grantCreate = [...wants].filter((d) => !had.has(d));
  const revokeCreate = [...had].filter((d) => !wants.has(d));
  if (gone.length > 0 || grantCreate.length > 0 || revokeCreate.length > 0) {
    await withSession(connector, admin, async (session) => {
      const r = quoteIdent(role);
      for (const database of grantCreate)
        await session.query(`GRANT CREATE ON DATABASE ${quoteIdent(database)} TO ${r}`);
      for (const database of revokeCreate)
        await session.query(`REVOKE CREATE ON DATABASE ${quoteIdent(database)} FROM ${r}`);
      for (const database of gone) await session.query(`REVOKE CONNECT ON DATABASE ${quoteIdent(database)} FROM ${r}`);
    });
  }
  return { warnings };
}

/** Changes a role's password (as a SCRAM verifier). */
export async function setRolePassword(
  connector: PgConnector,
  admin: PgConnection,
  role: string,
  password: string,
): Promise<void> {
  await withSession(connector, admin, async (session) => {
    if (!(await roleExists(session, role)))
      throw new PgAdminError(`El rol ${role} ya no existe en este Postgres.`, 404);
    await session.query(`ALTER ROLE ${quoteIdent(role)} WITH PASSWORD ${quoteLiteral(scramVerifier(password))}`);
  });
}

/**
 * Revokes everything `role` was granted and drops it. What it owns (the schemas it was created as owner of, with their
 * data) is handed to the admin first, never deleted. A database that no longer exists is skipped.
 */
export async function dropRole(
  connector: PgConnector,
  admin: PgConnection,
  role: string,
  databases: string[],
): Promise<{ existed: boolean }> {
  const exists = await withSession(connector, admin, async (session) => {
    if (!(await roleExists(session, role))) return false;
    await joinRole(session, role);
    return true;
  });
  if (!exists) return { existed: false };
  const r = quoteIdent(role);
  for (const database of new Set([admin.database, ...databases])) {
    try {
      await withSession(connector, { ...admin, database }, async (session) => {
        await session.query(`REASSIGN OWNED BY ${r} TO CURRENT_USER`);
        await session.query(`DROP OWNED BY ${r}`);
      });
    } catch (error) {
      if (error instanceof PgAdminError && error.status === 404) continue;
      throw error;
    }
  }
  await withSession(connector, admin, async (session) => {
    for (const database of databases) {
      await session.query(`REVOKE ALL ON DATABASE ${quoteIdent(database)} FROM ${r}`).catch(() => {});
    }
    await session.query(`DROP ROLE IF EXISTS ${r}`);
  });
  return { existed: true };
}
