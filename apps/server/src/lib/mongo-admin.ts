import { type Document, MongoClient } from "mongodb";
import {
  type AccessLevel,
  type AdminCheck,
  type DatabaseGrant,
  PG_CONNECT_TIMEOUT_MS,
  PgAdminError,
  type PgConnection,
} from "./pg-admin";
import { redactString } from "./redact";

// MongoDB users for database projects on a MongoDB service of Dokploy: the same operations as pg-admin.ts (check the
// admin, list databases, create a user with roles, change its password, drop it), as database commands. Users live in
// `admin` (the auth database) with roles on the databases they reach, so their DSN says `authSource=admin`.

/** A session that runs database commands as the admin. */
export interface MongoSession {
  command(database: string, command: Document): Promise<Document>;
  end(): Promise<void>;
}

/** Opens a session; `connection.database` is the auth database (`admin`). */
export type MongoConnector = (connection: PgConnection) => Promise<MongoSession>;

export const nodeMongoConnector: MongoConnector = async (c) => {
  const client = new MongoClient(`mongodb://${c.host}:${c.port}/`, {
    auth: { username: c.user, password: c.password },
    authSource: c.database || "admin",
    // One server: keel talks to the address it was given, not to the replica set members it advertises.
    directConnection: true,
    serverSelectionTimeoutMS: PG_CONNECT_TIMEOUT_MS,
    connectTimeoutMS: PG_CONNECT_TIMEOUT_MS,
    socketTimeoutMS: 30_000,
  });
  await client.connect();
  return {
    command: (database, command) => client.db(database).command(command),
    end: () => client.close(),
  };
};

/** The built-in role each access level gets on its database. */
export const MONGO_ROLES: Record<AccessLevel, string> = {
  read: "read",
  // Not offered for MongoDB (parseGrants refuses it); readWrite is the closest.
  write: "readWrite",
  readwrite: "readWrite",
  owner: "dbOwner",
};

const SYSTEM_DATABASES = new Set(["admin", "local", "config"]);

/** A database a user can be given: MongoDB's rules for names, and never a system database. */
export function validateMongoDatabase(name: string): string {
  const value = name.trim();
  if (!value || value.length > 63 || /[/\\. "$*<>:|?\0]/.test(value)) {
    throw new PgAdminError(`Nombre de base inválido: ${value || "(vacío)"}.`, 400);
  }
  if (SYSTEM_DATABASES.has(value)) throw new PgAdminError(`${value} es una base del sistema de MongoDB.`, 400);
  return value;
}

export function buildMongoDsn(c: { user: string; password: string; host: string; port: number; database: string }) {
  const user = encodeURIComponent(c.user);
  const password = encodeURIComponent(c.password);
  return `mongodb://${user}:${password}@${c.host}:${c.port}/${encodeURIComponent(c.database)}?authSource=admin`;
}

const NETWORK_ERRORS = new Set(["MongoServerSelectionError", "MongoNetworkError", "MongoNetworkTimeoutError"]);

/** A safe message (no credentials) with a status for what MongoDB answered. */
export function describeMongoError(error: unknown, where: string): PgAdminError {
  if (error instanceof PgAdminError) return error;
  const e = error as { name?: string; code?: number; codeName?: string; message?: string };
  if (e.name && NETWORK_ERRORS.has(e.name)) {
    return new PgAdminError(
      `keel no alcanza ${where}. Si MongoDB corre en otro servidor, configura un host y puerto de conexión que keel alcance (Tailscale o un puerto publicado).`,
      502,
    );
  }
  if (e.code === 18) return new PgAdminError("MongoDB rechazó el usuario o la contraseña de admin.", 400);
  if (e.code === 13) {
    return new PgAdminError(`El admin no tiene permiso para esto en MongoDB: ${redactString(e.message ?? "")}`, 403);
  }
  if (e.code === 11) return new PgAdminError("El usuario ya no existe en MongoDB.", 404);
  if (e.code === 51003) return new PgAdminError("El usuario ya existe en MongoDB.", 409);
  return new PgAdminError(`MongoDB respondió: ${redactString(e.message ?? String(error))}`, 502);
}

async function withSession<T>(
  connector: MongoConnector,
  connection: PgConnection,
  fn: (session: MongoSession) => Promise<T>,
): Promise<T> {
  const where = `${connection.host}:${connection.port}`;
  let session: MongoSession;
  try {
    session = await connector(connection);
  } catch (error) {
    throw describeMongoError(error, where);
  }
  try {
    return await fn(session);
  } catch (error) {
    throw describeMongoError(error, where);
  } finally {
    await session.end().catch(() => {});
  }
}

const ADMIN_ROLES = new Set(["root", "userAdminAnyDatabase", "__system"]);

/** Connects and checks the user can create users on any database (root or userAdminAnyDatabase). */
export async function checkMongoAdmin(connector: MongoConnector, connection: PgConnection): Promise<AdminCheck> {
  return withSession(connector, connection, async (session) => {
    const status = await session.command("admin", { connectionStatus: 1 });
    const roles: { role: string; db: string }[] = status.authInfo?.authenticatedUserRoles ?? [];
    const superuser = roles.some((r) => r.db === "admin" && r.role === "root");
    if (!roles.some((r) => r.db === "admin" && ADMIN_ROLES.has(r.role))) {
      throw new PgAdminError(
        `${connection.user} no puede crear usuarios: necesita el rol root o userAdminAnyDatabase en admin.`,
        400,
      );
    }
    const info = await session.command("admin", { buildInfo: 1 });
    return { user: connection.user, superuser, createRole: true, serverVersion: String(info.version ?? "?") };
  });
}

/** The databases the admin sees, without the system ones. MongoDB has no schemas, so `schemas` is empty. */
export async function listMongoDatabases(
  connector: MongoConnector,
  connection: PgConnection,
): Promise<{ database: string; schemas: string[]; error?: string }[]> {
  return withSession(connector, connection, async (session) => {
    const result = await session.command("admin", { listDatabases: 1, nameOnly: true });
    return ((result.databases ?? []) as { name: string }[])
      .map((d) => d.name)
      .filter((name) => !SYSTEM_DATABASES.has(name))
      .sort()
      .map((database) => ({ database, schemas: [] }));
  });
}

const roleList = (grants: DatabaseGrant[]) => grants.map((g) => ({ role: MONGO_ROLES[g.level], db: g.database }));

/** Creates the user in `admin` with a role on each database (MongoDB creates a database on its first write). */
export async function createMongoUser(
  connector: MongoConnector,
  connection: PgConnection,
  input: { role: string; password: string; grants: DatabaseGrant[] },
): Promise<{ warnings: string[] }> {
  return withSession(connector, connection, async (session) => {
    const existing = await session.command("admin", { usersInfo: { user: input.role, db: "admin" } });
    if ((existing.users ?? []).length > 0)
      throw new PgAdminError(`El usuario ${input.role} ya existe en MongoDB.`, 409);
    await session.command("admin", { createUser: input.role, pwd: input.password, roles: roleList(input.grants) });
    return { warnings: [] };
  });
}

/** Replaces the user's roles with one per database in `grants`. */
export async function setMongoUserRoles(
  connector: MongoConnector,
  connection: PgConnection,
  role: string,
  grants: DatabaseGrant[],
): Promise<{ warnings: string[] }> {
  return withSession(connector, connection, async (session) => {
    const existing = await session.command("admin", { usersInfo: { user: role, db: "admin" } });
    if ((existing.users ?? []).length === 0) throw new PgAdminError(`El usuario ${role} ya no existe en MongoDB.`, 404);
    await session.command("admin", { updateUser: role, roles: roleList(grants) });
    return { warnings: [] };
  });
}

export async function setMongoUserPassword(
  connector: MongoConnector,
  connection: PgConnection,
  role: string,
  password: string,
): Promise<void> {
  await withSession(connector, connection, async (session) => {
    await session.command("admin", { updateUser: role, pwd: password });
  });
}

/** Drops the user (its data stays: users don't own data in MongoDB). */
export async function dropMongoUser(
  connector: MongoConnector,
  connection: PgConnection,
  role: string,
): Promise<{ existed: boolean }> {
  return withSession(connector, connection, async (session) => {
    try {
      await session.command("admin", { dropUser: role });
      return { existed: true };
    } catch (error) {
      if ((error as { code?: number }).code === 11) return { existed: false };
      throw error;
    }
  });
}
