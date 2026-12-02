import { randomBytes } from "node:crypto";
import type { Role } from "@keel/shared";
import { afterAll, beforeAll, describe, expect, it } from "vitest";
import { memberPrincipal, type Principal } from "./access";
import {
  browseDatabaseAs,
  clearDatabaseAdminAs,
  createDatabaseRoleAs,
  type DatabaseDeps,
  linkDatabaseAs,
  reencryptDatabaseSecrets,
  revokeDatabaseRoleAs,
  rotateDatabaseRoleAs,
  setDatabaseAdminAs,
  unlinkDatabaseAs,
  updateDatabaseAs,
  updateDatabaseRoleAccessAs,
} from "./databases";
import { ApiError } from "./errors";
import { Keyring } from "./secrets";
import { addMember, createTestContext } from "./testing";
import { openTestMongoServer, type TestMongoServer } from "./testing-mongo";
import { openTestPostgresServer, type TestPostgresServer } from "./testing-pg-admin";

const statusOf = async (fn: () => Promise<unknown>) => {
  try {
    await fn();
  } catch (error) {
    if (error instanceof ApiError) return error.status;
    throw error;
  }
  return 200;
};

const KEY = `k1:${randomBytes(32).toString("base64")}`;
const DOKPLOY_URL = "https://dokploy.example.com/dashboard/project/p1/environment/e1/services/postgres/pg789";

let server: TestPostgresServer;
let mongo: TestMongoServer;
const suffix = randomBytes(4).toString("hex");
const SCHEMA = `shared_${suffix}`;

beforeAll(async () => {
  server = await openTestPostgresServer();
  mongo = await openTestMongoServer();
  await server.query(`CREATE SCHEMA ${SCHEMA}`);
  await server.query(`CREATE TABLE ${SCHEMA}.payments (id int)`);
});

afterAll(async () => {
  await server.query(`DROP SCHEMA IF EXISTS ${SCHEMA} CASCADE`).catch(() => {});
  for (const role of [`hooks_${suffix}`, `other_${suffix}`]) {
    await server.query(`DROP SCHEMA IF EXISTS ${role} CASCADE`).catch(() => {});
    await server.query(`DROP ROLE IF EXISTS ${role}`).catch(() => {});
  }
  await server.close();
});

async function setup({ keyring = Keyring.fromEnv(KEY) }: { keyring?: Keyring | null } = {}) {
  const t = await createTestContext();
  // The Dokploy Postgres opens the test server's database.
  for (const p of t.dokploy.postgres) p.databaseName = server.admin.database;
  server.failWith = undefined;
  server.requested.length = 0;
  mongo.failWith = undefined;
  const deps: DatabaseDeps = {
    store: t.store,
    dokploy: t.dokploy,
    keyring,
    pg: server.connector,
    mongo: mongo.connector,
  };
  const as = async (role: Role): Promise<Principal> =>
    memberPrincipal(t.store, await addMember(t.store, t.clock.now(), { name: role, role }));
  return { ...t, deps, as, admin: await as("admin") };
}

/** Every value stored in the database projects' tables, as text, to check no secret is in clear. */
async function storedText(t: Awaited<ReturnType<typeof setup>>) {
  const rows = [
    ...(await t.db.all("SELECT * FROM databases")),
    ...(await t.db.all("SELECT * FROM database_roles")),
    ...(await t.db.all("SELECT * FROM audit_log")),
  ];
  return JSON.stringify(rows);
}

describe("database projects", () => {
  it("are off without KEEL_SECRETS_KEY, and only global admins can manage them", async () => {
    const off = await setup({ keyring: null });
    await expect(linkDatabaseAs(off.deps, off.admin, { dokploy: DOKPLOY_URL }, off.clock.now())).rejects.toThrow(
      /necesitan KEEL_SECRETS_KEY/,
    );

    const t = await setup();
    const now = t.clock.now();
    const maintainer = await t.as("maintainer");
    expect(await statusOf(() => linkDatabaseAs(t.deps, maintainer, { dokploy: DOKPLOY_URL }, now))).toBe(403);
    const database = await linkDatabaseAs(t.deps, t.admin, { dokploy: DOKPLOY_URL }, now);
    expect(await statusOf(() => setDatabaseAdminAs(t.deps, maintainer, database.id, { source: "dokploy" }, now))).toBe(
      403,
    );
    expect(
      await statusOf(() => createDatabaseRoleAs(t.deps, maintainer, database.id, { roleName: "x", grants: [] }, now)),
    ).toBe(403);
    expect(await statusOf(() => unlinkDatabaseAs(t.deps, maintainer, database.id, now))).toBe(403);
  });

  it("links a Dokploy Postgres by URL or id, reading its internal address", async () => {
    const t = await setup();
    const now = t.clock.now();
    expect(await statusOf(() => linkDatabaseAs(t.deps, t.admin, { dokploy: "https://x.example.com/nope" }, now))).toBe(
      400,
    );
    expect(await statusOf(() => linkDatabaseAs(t.deps, t.admin, { dokploy: "missing1" }, now))).toBe(404);

    const database = await linkDatabaseAs(
      t.deps,
      t.admin,
      { dokploy: DOKPLOY_URL, connectHost: "100.64.0.7", connectPort: "5433" },
      now,
    );
    expect(database).toMatchObject({
      name: "DEV/production/konectus-db",
      dokployId: "pg789",
      host: "dev-konectus-db-a1",
      port: 5432,
      connectHost: "100.64.0.7",
      connectPort: 5433,
      adminUser: null,
    });
    expect(await statusOf(() => linkDatabaseAs(t.deps, t.admin, { dokploy: "pg789" }, now))).toBe(409);

    await updateDatabaseAs(
      t.deps,
      t.admin,
      database.id,
      { name: "Konectus dev", connectHost: "", connectPort: "" },
      now,
    );
    expect(await t.store.getDatabase(database.id)).toMatchObject({
      name: "Konectus dev",
      connectHost: null,
      connectPort: null,
    });
    const actions = (await t.store.listAudit()).map((e) => e.action);
    expect(actions).toEqual(["database.update", "database.link"]);
  });

  it("checks and stores the admin credentials encrypted, from Dokploy or by hand", async () => {
    const t = await setup();
    const now = t.clock.now();
    const database = await linkDatabaseAs(t.deps, t.admin, { dokploy: DOKPLOY_URL, connectHost: "100.64.0.7" }, now);

    server.failWith = Object.assign(new Error("connect ECONNREFUSED 100.64.0.7:5432"), { code: "ECONNREFUSED" });
    await expect(setDatabaseAdminAs(t.deps, t.admin, database.id, { source: "dokploy" }, now)).rejects.toThrow(
      /keel no alcanza 100\.64\.0\.7:5432.*Tailscale/,
    );
    expect((await t.store.getDatabase(database.id))?.adminUser).toBeNull();
    server.failWith = undefined;

    const check = await setDatabaseAdminAs(t.deps, t.admin, database.id, { source: "dokploy" }, now);
    expect(check.user).toBe("postgres");
    // keel connected where it was told to, with Dokploy's credentials.
    expect(server.requested.at(-1)).toMatchObject({
      host: "100.64.0.7",
      port: 5432,
      user: "postgres",
      password: "dokploy-test-password",
    });
    expect(await t.store.getDatabase(database.id)).toMatchObject({ adminUser: "postgres", adminSource: "dokploy" });
    expect(await t.store.getDatabaseAdminSecret(database.id)).toMatch(/^v1:k1:/);

    await setDatabaseAdminAs(
      t.deps,
      t.admin,
      database.id,
      { source: "manual", user: "admin", password: "typed-test-password" },
      now,
    );
    expect(await t.store.getDatabase(database.id)).toMatchObject({ adminUser: "admin", adminSource: "manual" });
    const text = await storedText(t);
    expect(text).not.toContain("dokploy-test-password");
    expect(text).not.toContain("typed-test-password");

    await clearDatabaseAdminAs(t.deps, t.admin, database.id, now);
    expect(await t.store.getDatabaseAdminSecret(database.id)).toBeNull();
    expect(await statusOf(() => browseDatabaseAs(t.deps, t.admin, database.id))).toBe(409);
  });

  it("creates a role, writes its DSN to a scope, rotates it and revokes it, all audited", async () => {
    const t = await setup();
    const now = t.clock.now();
    const database = await linkDatabaseAs(t.deps, t.admin, { dokploy: DOKPLOY_URL }, now);
    await setDatabaseAdminAs(t.deps, t.admin, database.id, { source: "dokploy" }, now);

    const objects = await browseDatabaseAs(t.deps, t.admin, database.id);
    expect(objects.find((o) => o.database === server.admin.database)?.schemas).toContain(SCHEMA);

    const role = `hooks_${suffix}`;
    const created = await createDatabaseRoleAs(
      t.deps,
      t.admin,
      database.id,
      {
        roleName: role,
        grants: [
          { database: server.admin.database, schema: role, level: "owner" },
          { database: server.admin.database, schema: SCHEMA, level: "read" },
        ],
        scopeId: t.scope.id,
        envVariable: "POSTGRES_DSN",
      },
      now,
    );
    // Written to the scope's env: nothing to show.
    expect(created.password).toBeUndefined();
    expect(created.dsn).toBeUndefined();
    expect(created.written).toBe("konectus-io/app · api-prod → POSTGRES_DSN (nueva)");
    const [write] = t.dokploy.envWrites;
    expect(write).toMatchObject({ kind: "application", id: "app123", name: "POSTGRES_DSN" });
    const dsn = new URL(write?.value as string);
    expect(dsn.host).toBe("dev-konectus-db-a1:5432");
    expect(dsn.username).toBe(role);
    expect(dsn.pathname).toBe(`/${server.admin.database}`);
    const password = decodeURIComponent(dsn.password);
    expect(password).toMatch(/^[A-Za-z0-9]{32}$/);
    expect(
      (await server.query("SELECT has_table_privilege($1, $2, 'SELECT') AS ok", [role, `${SCHEMA}.payments`]))[0]?.ok,
    ).toBe(true);

    expect(await t.store.listDatabaseRoles(database.id)).toEqual([
      expect.objectContaining({ roleName: role, scopeId: t.scope.id, envVariable: "POSTGRES_DSN", createdBy: "admin" }),
    ]);
    expect(await storedText(t)).not.toContain(password);
    expect(
      await statusOf(() =>
        createDatabaseRoleAs(
          t.deps,
          t.admin,
          database.id,
          { roleName: role, grants: [{ database: server.admin.database, schema: SCHEMA, level: "read" }] },
          now,
        ),
      ),
    ).toBe(409);

    const [managed] = await t.store.listDatabaseRoles(database.id);
    const rotated = await rotateDatabaseRoleAs(t.deps, t.admin, database.id, managed?.id as string, now);
    expect(rotated.password).toBeUndefined();
    expect(rotated.written).toBe("konectus-io/app · api-prod → POSTGRES_DSN (reemplazada)");
    const newPassword = decodeURIComponent(new URL(t.dokploy.envWrites[1]?.value as string).password);
    expect(newPassword).not.toBe(password);
    expect(rotated.role.rotatedAt).toBe(now.toISOString());

    await revokeDatabaseRoleAs(t.deps, t.admin, database.id, managed?.id as string, now);
    expect(await server.query("SELECT 1 FROM pg_roles WHERE rolname = $1", [role])).toEqual([]);
    expect(await t.store.listDatabaseRoles(database.id)).toEqual([]);

    const audit = await t.store.listAudit();
    expect(audit.map((e) => [e.action, e.repo, e.scope])).toEqual([
      ["database.role.revoke", "konectus-io/app", "api-prod"],
      ["database.role.rotate", "konectus-io/app", "api-prod"],
      ["database.role.create", "konectus-io/app", "api-prod"],
      ["database.admin.set", null, null],
      ["database.link", null, null],
    ]);
    const text = JSON.stringify(audit);
    expect(text).not.toContain(password);
    expect(text).not.toContain(newPassword);
    expect(text).not.toContain("dokploy-test-password");
  });

  it("refuses grant options that don't fit their level, before touching Postgres", async () => {
    const t = await setup();
    const now = t.clock.now();
    const database = await linkDatabaseAs(t.deps, t.admin, { dokploy: DOKPLOY_URL }, now);
    await setDatabaseAdminAs(t.deps, t.admin, database.id, { source: "dokploy" }, now);
    const db = server.admin.database;
    const create = (
      grants: { database: string; schema: string; level: string; tables?: string[]; existing?: boolean }[],
    ) => statusOf(() => createDatabaseRoleAs(t.deps, t.admin, database.id, { roleName: `bad_${suffix}`, grants }, now));
    expect(await create([{ database: db, schema: SCHEMA, level: "read", existing: true }])).toBe(400);
    expect(await create([{ database: db, schema: SCHEMA, level: "owner", existing: true, tables: ["payments"] }])).toBe(
      400,
    );
    expect(await create([{ database: db, schema: SCHEMA, level: "read", tables: ["drop table x"] }])).toBe(400);
    expect(await create([{ database: db, schema: SCHEMA, level: "superuser" }])).toBe(400);
    expect(await server.query("SELECT 1 FROM pg_roles WHERE rolname = $1", [`bad_${suffix}`])).toEqual([]);
  });

  it("edits a role's access, audited, and only an admin can", async () => {
    const t = await setup();
    const now = t.clock.now();
    const database = await linkDatabaseAs(t.deps, t.admin, { dokploy: DOKPLOY_URL }, now);
    await setDatabaseAdminAs(t.deps, t.admin, database.id, { source: "dokploy" }, now);
    const db = server.admin.database;
    const roleName = `other_${suffix}`;
    const { role } = await createDatabaseRoleAs(
      t.deps,
      t.admin,
      database.id,
      { roleName, grants: [{ database: db, schema: SCHEMA, level: "read" }] },
      now,
    );
    const maintainer = await t.as("maintainer");
    expect(
      await statusOf(() =>
        updateDatabaseRoleAccessAs(
          t.deps,
          maintainer,
          database.id,
          role.id,
          { grants: [{ database: db, schema: SCHEMA, level: "write" }] },
          now,
        ),
      ),
    ).toBe(403);

    const unchanged = await updateDatabaseRoleAccessAs(
      t.deps,
      t.admin,
      database.id,
      role.id,
      { grants: [{ database: db, schema: SCHEMA, level: "read" }] },
      now,
    );
    expect(unchanged.changed).toBe(false);

    const edited = await updateDatabaseRoleAccessAs(
      t.deps,
      t.admin,
      database.id,
      role.id,
      { grants: [{ database: db, schema: SCHEMA, level: "write" }] },
      now,
    );
    expect(edited.changed).toBe(true);
    expect(edited.role.grants).toEqual([{ database: db, schema: SCHEMA, level: "write" }]);
    expect(
      (await server.query("SELECT has_table_privilege($1, $2, 'INSERT') AS ok", [roleName, `${SCHEMA}.payments`]))[0]
        ?.ok,
    ).toBe(true);
    const [entry] = await t.store.listAudit();
    expect(entry).toMatchObject({
      action: "database.role.update",
      details: { role: roleName, removed: [{ level: "read" }], added: [{ level: "write" }] },
    });
    await revokeDatabaseRoleAs(t.deps, t.admin, database.id, role.id, now);
  });

  it("shows the password once when there is no scope, or when writing to it fails", async () => {
    const t = await setup();
    const now = t.clock.now();
    const database = await linkDatabaseAs(t.deps, t.admin, { dokploy: DOKPLOY_URL }, now);
    await setDatabaseAdminAs(t.deps, t.admin, database.id, { source: "dokploy" }, now);

    t.dokploy.envError = "Dokploy respondió 500";
    const role = `other_${suffix}`;
    const result = await createDatabaseRoleAs(
      t.deps,
      t.admin,
      database.id,
      {
        roleName: role,
        grants: [{ database: server.admin.database, schema: SCHEMA, level: "readwrite" }],
        scopeId: t.scope.id,
      },
      now,
    );
    expect(result.envError).toMatch(/No se pudo escribir POSTGRES_DSN en konectus-io\/app · api-prod/);
    expect(result.password).toMatch(/^[A-Za-z0-9]{32}$/);
    expect(result.dsn).toBe(`postgresql://${role}:${result.password}@dev-konectus-db-a1:5432/${server.admin.database}`);

    if (server.real) {
      const pg = (await import("pg")).default;
      const client = new pg.Client({ ...server.admin, user: role, password: result.password });
      await client.connect();
      await client.query(`INSERT INTO ${SCHEMA}.payments (id) VALUES (1)`);
      await client.end();
    }

    t.dokploy.envError = undefined;
    const [managed] = await t.store.listDatabaseRoles(database.id);
    // Without a scope linked to it, a rotation shows the new password.
    await t.db.run("UPDATE database_roles SET scope_id = NULL, env_variable = NULL");
    const rotated = await rotateDatabaseRoleAs(t.deps, t.admin, database.id, managed?.id as string, now);
    expect(rotated.password).toMatch(/^[A-Za-z0-9]{32}$/);
    expect(rotated.password).not.toBe(result.password);

    // Unlinking forgets the project; the role stays in Postgres until someone drops it.
    await unlinkDatabaseAs(t.deps, t.admin, database.id, now);
    expect(await t.store.getDatabase(database.id)).toBeUndefined();
    expect(await server.query("SELECT 1 FROM pg_roles WHERE rolname = $1", [role])).toHaveLength(1);
  });

  it("re-encrypts the stored secrets after a key rotation", async () => {
    const t = await setup();
    const now = t.clock.now();
    const database = await linkDatabaseAs(t.deps, t.admin, { dokploy: DOKPLOY_URL }, now);
    await setDatabaseAdminAs(t.deps, t.admin, database.id, { source: "dokploy" }, now);
    const before = await t.store.getDatabaseAdminSecret(database.id);

    const newKey = randomBytes(32).toString("base64");
    const rotated = Keyring.fromEnv(`k2:${newKey},${KEY}`) as Keyring;
    expect(await reencryptDatabaseSecrets(t.store, rotated)).toBe(1);
    const after = await t.store.getDatabaseAdminSecret(database.id);
    expect(after).toMatch(/^v1:k2:/);
    expect(after).not.toBe(before);
    expect(await reencryptDatabaseSecrets(t.store, rotated)).toBe(0);

    // With the new key alone, keel still uses the admin credentials.
    const deps = { ...t.deps, keyring: Keyring.fromEnv(`k2:${newKey}`) };
    expect(await browseDatabaseAs(deps, t.admin, database.id)).not.toEqual([]);
    // Without it, it says which key is missing.
    const lost = { ...t.deps, keyring: Keyring.fromEnv(KEY) };
    await expect(browseDatabaseAs(lost, t.admin, database.id)).rejects.toThrow(/llave k2/);
  });
});

const MONGO_URL = "https://dokploy.example.com/dashboard/project/p1/environment/e1/services/mongo/mg456";

describe("MongoDB database projects", () => {
  it("link a Dokploy MongoDB by URL or bare id, and check its admin", async () => {
    const t = await setup();
    const now = t.clock.now();
    // A bare id finds the service in either engine.
    const database = await linkDatabaseAs(t.deps, t.admin, { dokploy: "mg456" }, now);
    expect(database).toMatchObject({
      engine: "mongo",
      host: "dev-konectus-mongo-b2",
      port: 27017,
      databaseName: "admin",
    });
    await unlinkDatabaseAs(t.deps, t.admin, database.id, now);
    const linked = await linkDatabaseAs(t.deps, t.admin, { dokploy: MONGO_URL }, now);
    expect(linked.engine).toBe("mongo");
    expect(await statusOf(() => linkDatabaseAs(t.deps, t.admin, { dokploy: "nope1234" }, now))).toBe(404);

    // The Dokploy credentials of the fake are the test server's root.
    for (const d of t.dokploy.databases) {
      if (d.engine === "mongo")
        Object.assign(d, { databaseUser: mongo.admin.user, databasePassword: mongo.admin.password });
    }
    const check = await setDatabaseAdminAs(t.deps, t.admin, linked.id, { source: "dokploy" }, now);
    expect(check).toMatchObject({ user: mongo.admin.user, superuser: true });
    expect(mongo.requested.at(-1)).toMatchObject({ host: "dev-konectus-mongo-b2", port: 27017, database: "admin" });

    mongo.failWith = Object.assign(new Error("connect ECONNREFUSED"), { name: "MongoServerSelectionError" });
    expect(await statusOf(() => setDatabaseAdminAs(t.deps, t.admin, linked.id, { source: "dokploy" }, now))).toBe(502);
  });

  it("creates a user with roles on databases, writes its DSN, rotates and drops it", async () => {
    const t = await setup();
    const now = t.clock.now();
    for (const d of t.dokploy.databases) {
      if (d.engine === "mongo")
        Object.assign(d, { databaseUser: mongo.admin.user, databasePassword: mongo.admin.password });
    }
    const database = await linkDatabaseAs(t.deps, t.admin, { dokploy: MONGO_URL }, now);
    await setDatabaseAdminAs(t.deps, t.admin, database.id, { source: "dokploy" }, now);
    const events = `events_${suffix}`;
    await mongo.createDatabase(events);
    expect((await browseDatabaseAs(t.deps, t.admin, database.id)).map((d) => d.database)).toContain(events);

    const user = `hooks_${suffix}`;
    const reject = (grants: { database: string; schema: string; level: string }[]) =>
      statusOf(() => createDatabaseRoleAs(t.deps, t.admin, database.id, { roleName: user, grants }, now));
    expect(await reject([{ database: events, schema: "public", level: "read" }])).toBe(400);
    expect(await reject([{ database: "admin", schema: "", level: "read" }])).toBe(400);

    const created = await createDatabaseRoleAs(
      t.deps,
      t.admin,
      database.id,
      {
        roleName: user,
        grants: [
          { database: events, schema: "", level: "readwrite" },
          { database: `hooks_${suffix}`, schema: "", level: "owner" },
        ],
        scopeId: t.scope.id,
        envVariable: "MONGO_URL",
      },
      now,
    );
    expect(created.written).toBe("konectus-io/app · api-prod → MONGO_URL (nueva)");
    const dsn = new URL(t.dokploy.envWrites[0]?.value as string);
    expect(dsn.protocol).toBe("mongodb:");
    expect(dsn.host).toBe("dev-konectus-mongo-b2:27017");
    expect(dsn.pathname).toBe(`/${events}`);
    expect(dsn.searchParams.get("authSource")).toBe("admin");
    const password = decodeURIComponent(dsn.password);
    const found = (await mongo.users()).find((u) => u.user === user);
    expect(found?.roles).toEqual(
      expect.arrayContaining([
        { role: "readWrite", db: events },
        { role: "dbOwner", db: `hooks_${suffix}` },
      ]),
    );
    expect(await mongo.canSignIn(user, password)).toBe(true);
    expect(await storedText(t)).not.toContain(password);

    const [managed] = await t.store.listDatabaseRoles(database.id);
    await rotateDatabaseRoleAs(t.deps, t.admin, database.id, managed?.id as string, now);
    const rotated = decodeURIComponent(new URL(t.dokploy.envWrites[1]?.value as string).password);
    expect(await mongo.canSignIn(user, password)).toBe(false);
    expect(await mongo.canSignIn(user, rotated)).toBe(true);

    expect(await revokeDatabaseRoleAs(t.deps, t.admin, database.id, managed?.id as string, now)).toEqual({
      existed: true,
    });
    expect((await mongo.users()).some((u) => u.user === user)).toBe(false);
    expect(JSON.stringify(await t.store.listAudit())).not.toContain(rotated);
  });
});
