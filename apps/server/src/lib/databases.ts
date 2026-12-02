import { randomUUID } from "node:crypto";
import { type AuditActor, actorOf, type Principal } from "./access";
import { requireAdmin } from "./admin";
import { type DokployClient, DokployError, parseDokployPostgres } from "./dokploy";
import { ApiError } from "./errors";
import { errorFields, logger } from "./log";
import {
  ACCESS_LEVELS,
  type AccessLevel,
  buildDsn,
  checkAdmin,
  createRole,
  type DatabaseGrant,
  dropRole,
  generatePassword,
  listDatabaseObjects,
  PgAdminError,
  type PgConnection,
  type PgConnector,
  setRolePassword,
  validateNewSchemaName,
  validateRoleName,
} from "./pg-admin";
import { redactString } from "./redact";
import { type Keyring, SECRETS_KEY_MISSING, SecretsError } from "./secrets";
import type { DatabaseProject, DatabaseRole, Scope, Store } from "./store";

// Database projects: a Postgres service of Dokploy whose login roles keel creates, rotates and revokes. Like admin.ts,
// every function checks the role (global admin for anything that changes something) and leaves an audit entry, so it
// can be tested without Next. Secrets are encrypted with KEEL_SECRETS_KEY before they reach the store and are never
// in an audit entry, a log line or an error message.

export interface DatabaseDeps {
  store: Store;
  dokploy: DokployClient;
  /** Null without KEEL_SECRETS_KEY: database projects are off. */
  keyring: Keyring | null;
  pg: PgConnector;
  /** How the change reached keel, for the audit log: `{via: "admin"}` (the default) or `{via: "api", token}`. */
  via?: { via: "admin" | "api"; token?: string };
}

const adminContext = (id: string) => `database:${id}:admin`;
const roleContext = (id: string) => `database-role:${id}`;

const ENV_VARIABLE = /^[A-Za-z_][A-Za-z0-9_]*$/;
export const DEFAULT_DSN_VARIABLE = "POSTGRES_DSN";

function requireKeyring(keyring: Keyring | null): Keyring {
  if (!keyring) throw new ApiError(503, SECRETS_KEY_MISSING);
  return keyring;
}

/** PgAdminError and SecretsError carry messages safe to show; they become ApiErrors with their status. */
function asApiError(error: unknown): unknown {
  if (error instanceof PgAdminError) return new ApiError(error.status, error.message);
  if (error instanceof SecretsError) return new ApiError(500, error.message);
  if (error instanceof DokployError) return new ApiError(502, error.message);
  return error;
}

async function guarded<T>(fn: () => Promise<T>): Promise<T> {
  try {
    return await fn();
  } catch (error) {
    throw asApiError(error);
  }
}

const record = (
  deps: Pick<DatabaseDeps, "store" | "via">,
  actor: AuditActor,
  action: string,
  database: DatabaseProject,
  details: Record<string, unknown>,
  now: Date,
  target: { repo?: string; scope?: string } = {},
) =>
  deps.store.recordAudit(
    {
      actor: actor.name,
      actorMemberId: actor.memberId,
      action,
      repo: target.repo ?? null,
      scope: target.scope ?? null,
      details: { database: database.name, databaseId: database.id, ...details, ...(deps.via ?? { via: "admin" }) },
    },
    now,
  );

async function databaseOr404(store: Store, id: string): Promise<DatabaseProject> {
  const database = await store.getDatabase(id);
  if (!database) throw new ApiError(404, "Base de datos no encontrada.");
  return database;
}

async function roleOr404(store: Store, database: DatabaseProject, roleId: string): Promise<DatabaseRole> {
  const role = await store.getDatabaseRole(roleId);
  if (role?.databaseId !== database.id) throw new ApiError(404, "Credencial no encontrada.");
  return role;
}

/** Where keel connects to the project's Postgres: the override, else its internal address. */
export const connectAddress = (d: Pick<DatabaseProject, "host" | "port" | "connectHost" | "connectPort">) => ({
  host: d.connectHost ?? d.host,
  port: d.connectPort ?? d.port,
});

/** The admin connection, decrypting the stored password. 409 when the project has no admin credentials. */
async function adminConnection(store: Store, keyring: Keyring, database: DatabaseProject): Promise<PgConnection> {
  const secret = await store.getDatabaseAdminSecret(database.id);
  if (!database.adminUser || !secret) {
    throw new ApiError(409, "Guarda primero las credenciales de admin de esta base para gestionar credenciales.");
  }
  return {
    ...connectAddress(database),
    user: database.adminUser,
    password: keyring.decrypt(secret, adminContext(database.id)),
    database: database.databaseName,
  };
}

function parsePort(raw: string | number | null | undefined): number | null {
  if (raw === null || raw === undefined || raw === "") return null;
  const port = Number(raw);
  if (!Number.isInteger(port) || port < 1 || port > 65535) throw new ApiError(400, "El puerto debe ser 1–65535.");
  return port;
}

function parseHost(raw: string | null | undefined): string | null {
  const host = raw?.trim() ?? "";
  if (!host) return null;
  if (!/^[A-Za-z0-9.:_[\]-]+$/.test(host)) throw new ApiError(400, "Host de conexión inválido.");
  return host;
}

// --- projects ---

export async function linkDatabaseAs(
  deps: DatabaseDeps,
  p: Principal,
  input: { dokploy: string; name?: string; connectHost?: string; connectPort?: string | number },
  now: Date,
): Promise<DatabaseProject> {
  requireAdmin(p, "vincular bases de datos");
  requireKeyring(deps.keyring);
  const id = parseDokployPostgres(input.dokploy);
  if (!id) {
    throw new ApiError(
      400,
      "Pega la URL del Postgres en Dokploy (…/services/postgres/<id>) o su id. keel solo gestiona servicios Postgres.",
    );
  }
  if (await deps.store.getDatabaseByDokployId(id)) throw new ApiError(409, "Ese Postgres ya está vinculado.");
  const service = await guarded(() => deps.dokploy.findPostgres(id));
  if (!service) throw new ApiError(404, `Dokploy no tiene un Postgres con id ${id}.`);
  const database = await deps.store.createDatabase(
    {
      name: input.name?.trim() || [service.project, service.environment, service.name].filter(Boolean).join("/"),
      dokployUrl: service.dashboardUrl,
      dokployId: id,
      host: service.appName,
      port: service.internalPort,
      databaseName: service.databaseName,
      connectHost: parseHost(input.connectHost),
      connectPort: parsePort(input.connectPort),
    },
    now,
  );
  await record(
    deps,
    actorOf(p),
    "database.link",
    database,
    { dokployId: id, host: database.host, port: database.port, databaseName: database.databaseName },
    now,
  );
  return database;
}

export async function updateDatabaseAs(
  deps: DatabaseDeps,
  p: Principal,
  databaseId: string,
  input: { name: string; connectHost: string; connectPort: string | number },
  now: Date,
): Promise<void> {
  requireAdmin(p, "configurar bases de datos");
  const database = await databaseOr404(deps.store, databaseId);
  const change = {
    name: input.name.trim() || database.name,
    connectHost: parseHost(input.connectHost),
    connectPort: parsePort(input.connectPort),
  };
  await deps.store.updateDatabaseConnection(database.id, change);
  await record(deps, actorOf(p), "database.update", database, change, now);
}

/** Forgets the project and its credentials in keel. The roles stay in Postgres: revoke them first to drop them. */
export async function unlinkDatabaseAs(deps: DatabaseDeps, p: Principal, databaseId: string, now: Date) {
  requireAdmin(p, "desvincular bases de datos");
  const database = await databaseOr404(deps.store, databaseId);
  const roles = await deps.store.listDatabaseRoles(database.id);
  await deps.store.deleteDatabase(database.id);
  await record(deps, actorOf(p), "database.unlink", database, { rolesKept: roles.map((r) => r.roleName) }, now);
}

// --- admin credentials ---

export type AdminInput = { source: "manual"; user: string; password: string } | { source: "dokploy" };

/** Checks the admin credentials against the Postgres (they must be able to create roles) and stores them encrypted. */
export async function setDatabaseAdminAs(
  deps: DatabaseDeps,
  p: Principal,
  databaseId: string,
  input: AdminInput,
  now: Date,
): Promise<{ user: string; superuser: boolean; serverVersion: string }> {
  requireAdmin(p, "guardar credenciales de bases de datos");
  const keyring = requireKeyring(deps.keyring);
  const database = await databaseOr404(deps.store, databaseId);
  let user: string;
  let password: string;
  if (input.source === "dokploy") {
    const service = await guarded(() => deps.dokploy.findPostgres(database.dokployId));
    if (!service) throw new ApiError(404, "Dokploy ya no tiene este Postgres.");
    if (!service.databaseUser || !service.databasePassword) {
      throw new ApiError(400, "Dokploy no expone las credenciales de este Postgres; escríbelas a mano.");
    }
    user = service.databaseUser;
    password = service.databasePassword;
  } else {
    user = input.user.trim();
    password = input.password;
    if (!user || !password) throw new ApiError(400, "Escribe el usuario y la contraseña de admin.");
  }
  const check = await guarded(() =>
    checkAdmin(deps.pg, { ...connectAddress(database), user, password, database: database.databaseName }),
  );
  await deps.store.setDatabaseAdmin(database.id, {
    user,
    secret: keyring.encrypt(password, adminContext(database.id)),
    source: input.source,
    checkedAt: now,
  });
  await record(
    deps,
    actorOf(p),
    "database.admin.set",
    database,
    { user, source: input.source, superuser: check.superuser },
    now,
  );
  return { user, superuser: check.superuser, serverVersion: check.serverVersion };
}

export async function clearDatabaseAdminAs(deps: DatabaseDeps, p: Principal, databaseId: string, now: Date) {
  requireAdmin(p, "borrar credenciales de bases de datos");
  const database = await databaseOr404(deps.store, databaseId);
  await deps.store.setDatabaseAdmin(database.id, null);
  await record(deps, actorOf(p), "database.admin.clear", database, { user: database.adminUser }, now);
}

/** The databases and schemas the admin sees, live, for the new credential form. */
export async function browseDatabaseAs(deps: DatabaseDeps, p: Principal, databaseId: string) {
  requireAdmin(p, "ver los schemas de bases de datos");
  const keyring = requireKeyring(deps.keyring);
  const database = await databaseOr404(deps.store, databaseId);
  return guarded(async () => listDatabaseObjects(deps.pg, await adminConnection(deps.store, keyring, database)));
}

// --- managed roles ---

export interface NewRoleInput {
  roleName: string;
  grants: { database: string; schema: string; level: string }[];
  /** Writes the DSN to this scope's env instead of showing the password. */
  scopeId?: string | null;
  envVariable?: string | null;
}

export interface RoleSecretResult {
  role: DatabaseRole;
  /** Only when keel didn't write it to a scope (or that failed): shown once, never stored in clear. */
  password?: string;
  dsn?: string;
  /** Where keel wrote the DSN, e.g. `konectus-io/webhooks · dev → POSTGRES_DSN (nueva)`. */
  written?: string;
  /** Why the DSN couldn't be written to the scope; the password is returned instead. */
  envError?: string;
  warnings: string[];
}

function parseGrants(raw: NewRoleInput["grants"]): DatabaseGrant[] {
  const seen = new Set<string>();
  const grants: DatabaseGrant[] = [];
  for (const g of raw) {
    const database = g.database.trim();
    const level = g.level as AccessLevel;
    if (!ACCESS_LEVELS.includes(level)) throw new ApiError(400, `Nivel de acceso inválido: ${g.level}.`);
    const schema = level === "owner" ? validateNewSchemaName(g.schema) : g.schema.trim();
    if (!database || !schema) throw new ApiError(400, "Cada acceso necesita una base y un schema.");
    const key = `${database}\u0000${schema}`;
    if (seen.has(key)) throw new ApiError(400, `${database}.${schema} aparece dos veces.`);
    seen.add(key);
    grants.push({ database, schema, level });
  }
  if (grants.length === 0) throw new ApiError(400, "Elige al menos una base y schema para la credencial.");
  return grants;
}

async function scopeTarget(store: Store, scopeId: string): Promise<{ scope: Scope; repo: string }> {
  const scope = await store.getScope(scopeId);
  const app = scope ? await store.getApp(scope.appId) : undefined;
  if (!scope || !app) throw new ApiError(404, "Scope no encontrado.");
  return { scope, repo: app.repo };
}

/** The DSN an app uses: the project's internal address, the role and the first database it was granted. */
const dsnFor = (database: DatabaseProject, role: DatabaseRole, password: string) =>
  buildDsn({
    user: role.roleName,
    password,
    host: database.host,
    port: database.port,
    database: role.grants[0]?.database ?? database.databaseName,
  });

/** Writes the DSN to the scope's env; on failure returns the error message to show instead. */
async function writeDsn(
  dokploy: DokployClient,
  target: { scope: Scope; repo: string },
  variable: string,
  dsn: string,
): Promise<{ written?: string; envError?: string }> {
  try {
    const result = await dokploy.setServiceEnv({ kind: target.scope.kind, id: target.scope.dokployId }, variable, dsn);
    return {
      written: `${target.repo} · ${target.scope.alias} → ${variable} (${result === "added" ? "nueva" : "reemplazada"})`,
    };
  } catch (error) {
    logger.warn("database.env_write_failed", { repo: target.repo, scope: target.scope.alias, ...errorFields(error) });
    const reason = redactString((error as Error).message);
    return { envError: `No se pudo escribir ${variable} en ${target.repo} · ${target.scope.alias}: ${reason}` };
  }
}

export async function createDatabaseRoleAs(
  deps: DatabaseDeps,
  p: Principal,
  databaseId: string,
  input: NewRoleInput,
  now: Date,
): Promise<RoleSecretResult> {
  requireAdmin(p, "crear credenciales de bases de datos");
  const keyring = requireKeyring(deps.keyring);
  const database = await databaseOr404(deps.store, databaseId);
  const roleName = await guarded(async () => validateRoleName(input.roleName, database.adminUser));
  const grants = await guarded(async () => parseGrants(input.grants));
  const variable = input.envVariable?.trim() || DEFAULT_DSN_VARIABLE;
  if (!ENV_VARIABLE.test(variable)) throw new ApiError(400, `Nombre de variable inválido: ${variable}.`);
  const target = input.scopeId ? await scopeTarget(deps.store, input.scopeId) : undefined;
  if ((await deps.store.listDatabaseRoles(database.id)).some((r) => r.roleName === roleName)) {
    throw new ApiError(409, `keel ya gestiona un rol ${roleName} en esta base.`);
  }

  const admin = await guarded(() => adminConnection(deps.store, keyring, database));
  const password = generatePassword();
  const { warnings } = await guarded(() => createRole(deps.pg, admin, { role: roleName, password, grants }));
  const id = randomUUID();
  const role = await deps.store.createDatabaseRole(
    {
      id,
      databaseId: database.id,
      roleName,
      grants,
      scopeId: target?.scope.id ?? null,
      envVariable: target ? variable : null,
      createdBy: actorOf(p).name,
      secret: keyring.encrypt(password, roleContext(id)),
    },
    now,
  );
  const dsn = dsnFor(database, role, password);
  const env = target ? await writeDsn(deps.dokploy, target, variable, dsn) : {};
  await record(
    deps,
    actorOf(p),
    "database.role.create",
    database,
    { role: roleName, grants, ...(target && { envVariable: variable, envWritten: Boolean(env.written) }) },
    now,
    target ? { repo: target.repo, scope: target.scope.alias } : {},
  );
  const reveal = !env.written;
  return { role, warnings, ...env, ...(reveal && { password, dsn }) };
}

/** A new password for the role; written to its scope's env when it has one, else returned once. */
export async function rotateDatabaseRoleAs(
  deps: DatabaseDeps,
  p: Principal,
  databaseId: string,
  roleId: string,
  now: Date,
): Promise<RoleSecretResult> {
  requireAdmin(p, "rotar credenciales de bases de datos");
  const keyring = requireKeyring(deps.keyring);
  const database = await databaseOr404(deps.store, databaseId);
  const role = await roleOr404(deps.store, database, roleId);
  const admin = await guarded(() => adminConnection(deps.store, keyring, database));
  const password = generatePassword();
  await guarded(() => setRolePassword(deps.pg, admin, role.roleName, password));
  await deps.store.setDatabaseRoleSecret(role.id, keyring.encrypt(password, roleContext(role.id)), now);
  const target =
    role.scopeId && role.envVariable ? await scopeTarget(deps.store, role.scopeId).catch(() => undefined) : undefined;
  const dsn = dsnFor(database, role, password);
  const env = target && role.envVariable ? await writeDsn(deps.dokploy, target, role.envVariable, dsn) : {};
  await record(
    deps,
    actorOf(p),
    "database.role.rotate",
    database,
    { role: role.roleName, ...(target && { envVariable: role.envVariable, envWritten: Boolean(env.written) }) },
    now,
    target ? { repo: target.repo, scope: target.scope.alias } : {},
  );
  const updated = (await deps.store.getDatabaseRole(role.id)) as DatabaseRole;
  return { role: updated, warnings: [], ...env, ...(!env.written && { password, dsn }) };
}

/** REVOKE + DROP ROLE in Postgres (what it owns passes to the admin), then forgets it. */
export async function revokeDatabaseRoleAs(
  deps: DatabaseDeps,
  p: Principal,
  databaseId: string,
  roleId: string,
  now: Date,
): Promise<{ existed: boolean }> {
  requireAdmin(p, "revocar credenciales de bases de datos");
  const keyring = requireKeyring(deps.keyring);
  const database = await databaseOr404(deps.store, databaseId);
  const role = await roleOr404(deps.store, database, roleId);
  const admin = await guarded(() => adminConnection(deps.store, keyring, database));
  const databases = [...new Set(role.grants.map((g) => g.database))];
  const result = await guarded(() => dropRole(deps.pg, admin, role.roleName, databases));
  await deps.store.deleteDatabaseRole(role.id);
  const target = role.scopeId ? await scopeTarget(deps.store, role.scopeId).catch(() => undefined) : undefined;
  await record(
    deps,
    actorOf(p),
    "database.role.revoke",
    database,
    { role: role.roleName, existed: result.existed },
    now,
    target ? { repo: target.repo, scope: target.scope.alias } : {},
  );
  return result;
}

/**
 * Re-encrypts every database secret that isn't under the primary key of KEEL_SECRETS_KEY (after a key rotation). A
 * secret whose key is gone is left as it is and logged. Returns how many it re-encrypted.
 */
export async function reencryptDatabaseSecrets(store: Store, keyring: Keyring): Promise<number> {
  let count = 0;
  for (const { kind, id, secret } of await store.listDatabaseSecrets()) {
    if (!keyring.needsReencrypt(secret)) continue;
    const context = kind === "admin" ? adminContext(id) : roleContext(id);
    try {
      const fresh = keyring.encrypt(keyring.decrypt(secret, context), context);
      if (kind === "admin") await store.replaceDatabaseAdminSecret(id, secret, fresh);
      else await store.replaceDatabaseRoleSecret(id, secret, fresh);
      count++;
    } catch (error) {
      logger.warn("secrets.reencrypt_failed", { kind, id, ...errorFields(error) });
    }
  }
  return count;
}
