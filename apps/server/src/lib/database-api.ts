import { roleAtLeast } from "@keel/shared";
import { z } from "zod";
import { baseRole } from "./access";
import type { Caller } from "./api-auth";
import type { AppContext } from "./context";
import {
  type AdminInput,
  browseDatabaseAs,
  clearDatabaseAdminAs,
  createDatabaseRoleAs,
  type DatabaseDeps,
  linkDatabaseAs,
  type RoleSecretResult,
  revokeDatabaseRoleAs,
  rotateDatabaseRoleAs,
  setDatabaseAdminAs,
  unlinkDatabaseAs,
  updateDatabaseAs,
  updateDatabaseRoleAccessAs,
} from "./databases";
import { ApiError } from "./errors";
import { authed, parseBody } from "./handlers";
import type { DatabaseProject, DatabaseRole, Store } from "./store";

// `/api/databases`: the database projects for `keel db`. The same functions as the admin (databases.ts), so the same
// rules: changes need a global admin and KEEL_SECRETS_KEY, and each one is audited, here with `via: "api"` and the
// token. Reads need a member with a base role of viewer or more. A response with a password says `no-store`.

const port = z.union([z.number().int(), z.string()]);
const linkSchema = z.object({
  dokploy: z.string().min(1),
  name: z.string().optional(),
  connectHost: z.string().optional(),
  connectPort: port.optional(),
});
const updateSchema = z.object({
  name: z.string().optional(),
  connectHost: z.string().nullable().optional(),
  connectPort: port.nullable().optional(),
});
const adminSchema = z.discriminatedUnion("source", [
  z.object({ source: z.literal("dokploy") }),
  z.object({ source: z.literal("manual"), user: z.string(), password: z.string() }),
]);
const grantsSchema = z
  .array(
    z.object({
      database: z.string().optional(),
      schema: z.string(),
      level: z.string(),
      tables: z.array(z.string()).optional(),
      existing: z.boolean().optional(),
      createSchemas: z.boolean().optional(),
    }),
  )
  .min(1, "elige al menos un acceso");

const roleSchema = z.object({
  roleName: z.string().min(1),
  grants: grantsSchema,
  adopt: z.boolean().optional(),
  scopeId: z.string().optional(),
  repo: z.string().optional(),
  scope: z.string().optional(),
  envVariable: z.string().optional(),
});

export interface DatabaseInfo {
  id: string;
  name: string;
  dokployUrl: string;
  dokployId: string;
  engine: DatabaseProject["engine"];
  host: string;
  port: number;
  databaseName: string;
  connectHost: string | null;
  connectPort: number | null;
  admin: { user: string; source: string | null; checkedAt: string | null } | null;
  createdAt: string;
}

export interface DatabaseRoleInfo {
  id: string;
  roleName: string;
  grants: DatabaseRole["grants"];
  /** Where keel writes its DSN; null when it was shown once. */
  env: { repo: string; scope: string; variable: string } | null;
  createdBy: string | null;
  createdAt: string;
  rotatedAt: string | null;
}

const toInfo = (d: DatabaseProject): DatabaseInfo => ({
  id: d.id,
  name: d.name,
  dokployUrl: d.dokployUrl,
  dokployId: d.dokployId,
  engine: d.engine,
  host: d.host,
  port: d.port,
  databaseName: d.databaseName,
  connectHost: d.connectHost,
  connectPort: d.connectPort,
  admin: d.adminUser ? { user: d.adminUser, source: d.adminSource, checkedAt: d.adminCheckedAt } : null,
  createdAt: d.createdAt,
});

async function rolesInfo(store: Store, roles: DatabaseRole[]): Promise<DatabaseRoleInfo[]> {
  const scopes = new Map((await store.listAllScopes()).map((s) => [s.id, s]));
  return roles.map((r) => {
    const scope = r.scopeId ? scopes.get(r.scopeId) : undefined;
    return {
      id: r.id,
      roleName: r.roleName,
      grants: r.grants,
      env: scope && r.envVariable ? { repo: scope.repo, scope: scope.alias, variable: r.envVariable } : null,
      createdBy: r.createdBy,
      createdAt: r.createdAt,
      rotatedAt: r.rotatedAt,
    };
  });
}

const depsOf = (ctx: AppContext, caller: Caller): DatabaseDeps => ({
  store: ctx.store,
  dokploy: ctx.dokploy,
  keyring: ctx.keyring,
  pg: ctx.pg,
  mongo: ctx.mongo,
  via: { via: "api", ...(caller.tokenName && { token: caller.tokenName }) },
});

function requireReader(caller: Caller): void {
  const base = caller.member ? baseRole(caller) : null;
  if (!roleAtLeast(base, "viewer")) {
    throw new ApiError(
      403,
      `Tu rol (${base ?? "none"}) no permite ver las bases de datos en keel. Usa un token de API de un miembro.`,
    );
  }
}

/** By id or by name (the CLI takes either). */
async function resolveDatabase(store: Store, ref: string): Promise<DatabaseProject> {
  const byId = await store.getDatabase(ref);
  if (byId) return byId;
  const matches = (await store.listDatabases()).filter((d) => d.name === ref);
  if (matches.length > 1) throw new ApiError(409, `Hay ${matches.length} bases llamadas ${ref}; usa su id.`);
  if (!matches[0]) throw new ApiError(404, `Base de datos ${ref} no encontrada.`);
  return matches[0];
}

/** By role name or id, within the database. */
async function resolveRole(store: Store, database: DatabaseProject, ref: string): Promise<DatabaseRole> {
  const role = (await store.listDatabaseRoles(database.id)).find((r) => r.roleName === ref || r.id === ref);
  if (!role) throw new ApiError(404, `keel no gestiona un rol ${ref} en ${database.name}.`);
  return role;
}

async function scopeIdOf(store: Store, body: z.infer<typeof roleSchema>): Promise<string | null> {
  if (body.scopeId) return body.scopeId;
  if (!body.repo && !body.scope) return null;
  if (!body.repo || !body.scope) throw new ApiError(400, "Para escribir el DSN en un scope pasa repo y scope.");
  const repo = body.repo.trim().toLowerCase();
  const app = await store.getAppByRepo(repo);
  if (!app) throw new ApiError(404, `El repo ${repo} no está vinculado a ninguna app de keel.`);
  const scope = await store.getScopeByAlias(app.id, body.scope.trim());
  if (!scope) throw new ApiError(404, `${repo} no tiene un scope ${body.scope}.`);
  return scope.id;
}

/** In MongoDB an access is a database: `pagos:readwrite` names it in `schema` (the CLI's `[base.]schema`). */
const grantsFor = (database: DatabaseProject, grants: z.infer<typeof grantsSchema>) =>
  grants.map((g) =>
    database.engine === "mongo"
      ? { database: g.database?.trim() || g.schema, schema: g.database?.trim() ? g.schema : "", level: g.level }
      : { ...g, database: g.database?.trim() || database.databaseName },
  );

/** A role with its new password: shown once, so it must not be cached anywhere on the way. */
const secretResponse = async (store: Store, result: RoleSecretResult, status = 200) => {
  const [role] = await rolesInfo(store, [result.role]);
  const { role: _role, ...rest } = result;
  return Response.json({ role, ...rest }, { status, headers: { "cache-control": "no-store" } });
};

export const databaseHandlers = {
  list: (ctx: AppContext, request: Request) =>
    authed(ctx, request, async (caller) => {
      requireReader(caller);
      const databases = await ctx.store.listDatabases();
      const counts = await ctx.store.countDatabaseRoles();
      return Response.json({
        enabled: ctx.keyring !== null,
        databases: databases.map((d) => ({ ...toInfo(d), roleCount: counts[d.id] ?? 0 })),
      });
    }),

  get: (ctx: AppContext, request: Request, ref: string) =>
    authed(ctx, request, async (caller) => {
      requireReader(caller);
      const database = await resolveDatabase(ctx.store, ref);
      return Response.json({
        enabled: ctx.keyring !== null,
        database: toInfo(database),
        roles: await rolesInfo(ctx.store, await ctx.store.listDatabaseRoles(database.id)),
      });
    }),

  link: (ctx: AppContext, request: Request) =>
    authed(ctx, request, async (caller) => {
      requireReader(caller);
      const body = await parseBody(request, linkSchema);
      const database = await linkDatabaseAs(depsOf(ctx, caller), caller, body, ctx.now());
      return Response.json({ database: toInfo(database) }, { status: 201 });
    }),

  update: (ctx: AppContext, request: Request, ref: string) =>
    authed(ctx, request, async (caller) => {
      requireReader(caller);
      const body = await parseBody(request, updateSchema);
      const database = await resolveDatabase(ctx.store, ref);
      // Absent keeps the value; null or "" clears the override.
      await updateDatabaseAs(
        depsOf(ctx, caller),
        caller,
        database.id,
        {
          name: body.name ?? database.name,
          connectHost: body.connectHost === undefined ? (database.connectHost ?? "") : (body.connectHost ?? ""),
          connectPort: body.connectPort === undefined ? (database.connectPort ?? "") : (body.connectPort ?? ""),
        },
        ctx.now(),
      );
      return Response.json({ database: toInfo((await ctx.store.getDatabase(database.id)) as DatabaseProject) });
    }),

  unlink: (ctx: AppContext, request: Request, ref: string) =>
    authed(ctx, request, async (caller) => {
      requireReader(caller);
      const database = await resolveDatabase(ctx.store, ref);
      const roles = await ctx.store.listDatabaseRoles(database.id);
      await unlinkDatabaseAs(depsOf(ctx, caller), caller, database.id, ctx.now());
      return Response.json({ unlinked: database.name, rolesKept: roles.map((r) => r.roleName) });
    }),

  setAdmin: (ctx: AppContext, request: Request, ref: string) =>
    authed(ctx, request, async (caller) => {
      requireReader(caller);
      const body: AdminInput = await parseBody(request, adminSchema);
      const database = await resolveDatabase(ctx.store, ref);
      const check = await setDatabaseAdminAs(depsOf(ctx, caller), caller, database.id, body, ctx.now());
      return Response.json(check);
    }),

  clearAdmin: (ctx: AppContext, request: Request, ref: string) =>
    authed(ctx, request, async (caller) => {
      requireReader(caller);
      const database = await resolveDatabase(ctx.store, ref);
      await clearDatabaseAdminAs(depsOf(ctx, caller), caller, database.id, ctx.now());
      return Response.json({ cleared: true });
    }),

  schemas: (ctx: AppContext, request: Request, ref: string) =>
    authed(ctx, request, async (caller) => {
      requireReader(caller);
      const database = await resolveDatabase(ctx.store, ref);
      const databases = await browseDatabaseAs(depsOf(ctx, caller), caller, database.id);
      return Response.json({ databases });
    }),

  createRole: (ctx: AppContext, request: Request, ref: string) =>
    authed(ctx, request, async (caller) => {
      requireReader(caller);
      const body = await parseBody(request, roleSchema);
      const database = await resolveDatabase(ctx.store, ref);
      const result = await createDatabaseRoleAs(
        depsOf(ctx, caller),
        caller,
        database.id,
        {
          roleName: body.roleName,
          grants: grantsFor(database, body.grants),
          adopt: body.adopt,
          scopeId: await scopeIdOf(ctx.store, body),
          envVariable: body.envVariable ?? null,
        },
        ctx.now(),
      );
      return secretResponse(ctx.store, result, 201);
    }),

  rotateRole: (ctx: AppContext, request: Request, ref: string, roleRef: string) =>
    authed(ctx, request, async (caller) => {
      requireReader(caller);
      const database = await resolveDatabase(ctx.store, ref);
      const role = await resolveRole(ctx.store, database, roleRef);
      const result = await rotateDatabaseRoleAs(depsOf(ctx, caller), caller, database.id, role.id, ctx.now());
      return secretResponse(ctx.store, result);
    }),

  updateRole: (ctx: AppContext, request: Request, ref: string, roleRef: string) =>
    authed(ctx, request, async (caller) => {
      requireReader(caller);
      const body = await parseBody(request, z.object({ grants: grantsSchema }));
      const database = await resolveDatabase(ctx.store, ref);
      const role = await resolveRole(ctx.store, database, roleRef);
      const result = await updateDatabaseRoleAccessAs(
        depsOf(ctx, caller),
        caller,
        database.id,
        role.id,
        { grants: grantsFor(database, body.grants) },
        ctx.now(),
      );
      const [info] = await rolesInfo(ctx.store, [result.role]);
      return Response.json({ role: info, warnings: result.warnings, changed: result.changed });
    }),

  revokeRole: (ctx: AppContext, request: Request, ref: string, roleRef: string) =>
    authed(ctx, request, async (caller) => {
      requireReader(caller);
      const database = await resolveDatabase(ctx.store, ref);
      const role = await resolveRole(ctx.store, database, roleRef);
      const result = await revokeDatabaseRoleAs(depsOf(ctx, caller), caller, database.id, role.id, ctx.now());
      return Response.json({ role: role.roleName, ...result });
    }),
};
