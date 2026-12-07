import { randomUUID } from "node:crypto";
import { mkdtemp, rm } from "node:fs/promises";
import { tmpdir } from "node:os";
import { join } from "node:path";
import { DatabaseSync } from "node:sqlite";
import pg from "pg";
import { afterEach, describe, expect, it } from "vitest";
import { type Db, openDb } from "./db";
import { openSqliteDb } from "./db-sqlite";
import { registerVersion, requestDeploy } from "./deploys";
import type { LogFields } from "./log";
import { BOOTSTRAP_ADMIN, TABLES } from "./postgres-schema.mjs";
import { migrateFromSqliteOnStart, SqliteMigrationError } from "./sqlite-migration";
import { Store } from "./store";
import { openTestDb, SHA, TEST_DB_ENGINE } from "./testing";
import { expectV060Data, LEGACY_V060_DATA, SQLITE_V060_SCHEMA } from "./testing-legacy";
import { openPostgresSchemaTestDb } from "./testing-postgres";

let dir: string | undefined;

afterEach(async () => {
  if (dir) await rm(dir, { recursive: true, force: true });
  dir = undefined;
});

const now = new Date("2026-10-26T12:00:00Z");

/** Records what the migration logs. */
function recordingLog() {
  const lines: { level: "info" | "warn"; msg: string; fields?: LogFields }[] = [];
  return {
    lines,
    info: (msg: string, fields?: LogFields) => lines.push({ level: "info", msg, fields }),
    warn: (msg: string, fields?: LogFields) => lines.push({ level: "warn", msg, fields }),
  };
}

/** A SQLite keel database filled through the Store, the way a running instance leaves it. */
async function sampleSqlite() {
  dir = await mkdtemp(join(tmpdir(), "keel-migrate-"));
  const path = join(dir, "keel.db");
  const sqliteDb = openSqliteDb(path);
  const source = new Store(sqliteDb);
  const app = await source.createApp({ name: "app", repo: "konectus-io/app", ciTokenHash: "hash" }, now);
  const other = await source.createApp({ name: "other", repo: "konectus-io/other", ciTokenHash: "hash2" }, now);
  const scope = await source.addScope(
    { appId: app.id, alias: "api-prod", dokployUrl: "u", kind: "compose", dokployId: "c1", tagVariable: "TAG" },
    now,
  );
  await registerVersion(source, { repo: "konectus-io/app", tag: "v1", sha: SHA, branch: "main" }, now);
  await requestDeploy(source, { repo: "konectus-io/app", tag: "v1", sha: SHA, scope: "api-prod" }, now, "rafa");
  const member = await source.createMember(
    { name: "Rafa", email: "rafa@example.com", role: "deployer", status: "active" },
    now,
  );
  await source.createApiToken({ name: "rafa", tokenHash: "th", memberId: member.id, maxRole: "publisher" }, now);
  await source.recordAudit(
    { actor: "Rafa", actorMemberId: member.id, action: "lock.set", repo: "konectus-io/app" },
    now,
  );
  await source.lockScope({ scopeId: scope.id, reason: "release", lockedBy: "rafa" }, now);
  // The bootstrap admin of SQLite has a history (a login) that the fresh one in Postgres lacks.
  await source.touchMemberLogin(BOOTSTRAP_ADMIN.id, now);
  await sqliteDb.close();
  return { path, app, other, scope, member };
}

const countsOf = (result: Awaited<ReturnType<typeof migrateFromSqliteOnStart>>) =>
  Object.fromEntries((result?.tables ?? []).map(({ table, ...counts }) => [table, counts]));

const rowCounts = async (db: Db) => {
  const counts: Record<string, number> = {};
  for (const table of TABLES) counts[table] = Number((await db.get(`SELECT count(*) AS n FROM ${table}`))?.n);
  return counts;
};

describe.runIf(TEST_DB_ENGINE === "postgres")("POSTGRES_SCHEMA", () => {
  it("creates the schema and puts keel's tables and schema_migrations in it, not in public", async () => {
    const schema = `keel_schema_${randomUUID().replaceAll("-", "").slice(0, 12)}`;
    const tablesIn = async (inspect: (sql: string, v?: unknown[]) => Promise<Record<string, unknown>[]>, s: string) =>
      (
        await inspect("SELECT table_name FROM information_schema.tables WHERE table_schema = $1 ORDER BY table_name", [
          s,
        ])
      ).map((r) => String(r.table_name));

    const { db, inspect } = await openPostgresSchemaTestDb(schema);
    expect(await tablesIn(inspect, schema)).toEqual([...TABLES, "schema_migrations"].sort());
    expect(await tablesIn(inspect, "public")).not.toContain("schema_migrations");
    expect(await tablesIn(inspect, "public")).not.toContain("apps");
    // The Store's unqualified queries use it too.
    await new Store(db).createApp({ name: "app", repo: "o/app", ciTokenHash: "h" }, now);
    expect(await inspect(`SELECT repo FROM ${schema}.apps`)).toEqual([{ repo: "o/app" }]);
    expect((await db.get("SELECT current_schema() AS s"))?.s).toBe(schema);
  });
});

describe.runIf(TEST_DB_ENGINE === "postgres")("KEEL_MIGRATE_FROM_SQLITE", () => {
  it("copies a SQLite database into an empty Postgres, then inserts nothing on the next start", async () => {
    const { path, app, member } = await sampleSqlite();
    const { db } = await openTestDb();
    const log = recordingLog();

    const first = await migrateFromSqliteOnStart(db, path, log);
    expect(countsOf(first)).toEqual({
      apps: { read: 2, inserted: 2, skipped: 0 },
      scopes: { read: 1, inserted: 1, skipped: 0 },
      ci_results: { read: 0, inserted: 0, skipped: 0 },
      deploys: { read: 1, inserted: 1, skipped: 0 },
      versions: { read: 1, inserted: 1, skipped: 0 },
      // The bootstrap admin is there already (the migrations made it); Rafa is new.
      members: { read: 2, inserted: 1, skipped: 1 },
      member_grants: { read: 0, inserted: 0, skipped: 0 },
      invites: { read: 0, inserted: 0, skipped: 0 },
      api_tokens: { read: 1, inserted: 1, skipped: 0 },
      scope_locks: { read: 1, inserted: 1, skipped: 0 },
      audit_log: { read: 1, inserted: 1, skipped: 0 },
      notification_channels: { read: 0, inserted: 0, skipped: 0 },
      freeze_windows: { read: 0, inserted: 0, skipped: 0 },
      databases: { read: 0, inserted: 0, skipped: 0 },
      database_roles: { read: 0, inserted: 0, skipped: 0 },
    });
    // ...but it was the untouched one, so SQLite's (with its login) replaced it.
    expect(first?.bootstrapAdmin).toBe("adopted");
    expect(log.lines).toContainEqual({
      level: "info",
      msg: "sqlite_migration.table",
      fields: { table: "members", read: 2, inserted: 1, skipped: 1 },
    });
    expect(log.lines.at(-1)).toMatchObject({
      msg: "sqlite_migration.finished",
      fields: { read: 10, inserted: 9, skipped: 1, bootstrapAdmin: "adopted" },
    });

    const before = new Store(openSqliteDb(path));
    const after = new Store(db);
    expect(await after.listApps()).toEqual(await before.listApps());
    expect(await after.listDeploys()).toEqual(await before.listDeploys());
    expect(await after.listMembers()).toEqual(await before.listMembers());
    expect((await after.getMember(BOOTSTRAP_ADMIN.id))?.lastLoginAt).toBe(now.toISOString());
    expect(await after.listApiTokens()).toEqual(await before.listApiTokens());
    expect(await after.listAudit()).toEqual(await before.listAudit());
    expect(await after.getCiTokenHash(app.id)).toBe("hash");
    expect(await after.getMember(member.id)).toEqual(await before.getMember(member.id));

    const rows = await rowCounts(db);
    const second = await migrateFromSqliteOnStart(db, path, recordingLog());
    for (const { read, inserted, skipped } of second?.tables ?? []) {
      expect(inserted).toBe(0);
      expect(skipped).toBe(read);
    }
    expect(second?.bootstrapAdmin).toBe("kept");
    expect(await rowCounts(db)).toEqual(rows);
  });

  it("keeps what Postgres already has and adds only the missing rows", async () => {
    const { path, app, other } = await sampleSqlite();
    const { db } = await openTestDb();
    const target = new Store(db);
    // Postgres already has one of SQLite's apps (same id, renamed there), an app of its own, and an admin login.
    await db.run("INSERT INTO apps (id, name, repo, ci_token_hash, created_at) VALUES (?, ?, ?, ?, ?)", [
      app.id,
      "renamed in postgres",
      app.repo,
      "postgres-hash",
      now.toISOString(),
    ]);
    const own = await target.createApp({ name: "pg-only", repo: "konectus-io/pg-only", ciTokenHash: "h" }, now);
    const login = new Date("2026-12-01T00:00:00Z");
    await target.touchMemberLogin(BOOTSTRAP_ADMIN.id, login);

    const result = await migrateFromSqliteOnStart(db, path, recordingLog());
    expect(countsOf(result).apps).toEqual({ read: 2, inserted: 1, skipped: 1 });
    expect(countsOf(result).scopes).toEqual({ read: 1, inserted: 1, skipped: 0 });
    // The bootstrap admin had been used in Postgres: its row stays.
    expect(result?.bootstrapAdmin).toBe("kept");
    expect((await target.getMember(BOOTSTRAP_ADMIN.id))?.lastLoginAt).toBe(login.toISOString());

    expect(await target.getApp(app.id)).toMatchObject({ name: "renamed in postgres" });
    expect(await target.getCiTokenHash(app.id)).toBe("postgres-hash");
    expect(await target.getApp(other.id)).toMatchObject({ name: "other" });
    expect(await target.getApp(own.id)).toMatchObject({ name: "pg-only" });
    expect(await target.listDeploys()).toHaveLength(1);
  });

  it("rolls everything back and stops the start when a row collides on another unique key", async () => {
    const { path, app } = await sampleSqlite();
    const { db } = await openTestDb();
    // Another app (another id) already claims the repo of SQLite's.
    await new Store(db).createApp({ name: "dup", repo: app.repo, ciTokenHash: "h" }, now);
    const rows = await rowCounts(db);

    const error = await migrateFromSqliteOnStart(db, path, recordingLog()).catch((e: unknown) => e);
    expect(error).toBeInstanceOf(SqliteMigrationError);
    expect((error as Error).message).toMatch(/KEEL_MIGRATE_FROM_SQLITE: no se copió nada .* apps: /);
    expect(await rowCounts(db)).toEqual(rows);
  });

  it("copies a v0.6.0 database (scopes and services) with the new names", async () => {
    dir = await mkdtemp(join(tmpdir(), "keel-migrate-"));
    const path = join(dir, "v060.db");
    const old = new DatabaseSync(path);
    old.exec(SQLITE_V060_SCHEMA);
    for (const statement of LEGACY_V060_DATA) old.exec(statement);
    old.close();

    const { db } = await openTestDb();
    const result = await migrateFromSqliteOnStart(db, path, recordingLog());
    expect(countsOf(result).apps).toEqual({ read: 1, inserted: 1, skipped: 0 });
    expect(countsOf(result).scopes).toEqual({ read: 2, inserted: 2, skipped: 0 });
    await expectV060Data(new Store(db));
  });

  it("warns and goes on when the SQLite file doesn't exist", async () => {
    const { db } = await openTestDb();
    const log = recordingLog();
    expect(await migrateFromSqliteOnStart(db, join(tmpdir(), `missing-${randomUUID()}.db`), log)).toBeNull();
    expect(log.lines).toEqual([expect.objectContaining({ level: "warn", msg: "sqlite_migration.source_missing" })]);
  });
});

// The whole start on a real server: openDb with the variables an operator sets, as context.ts calls it.
describe.runIf(TEST_DB_ENGINE === "postgres" && process.env.TEST_POSTGRES_DSN)(
  "openDb with KEEL_MIGRATE_FROM_SQLITE",
  () => {
    it("migrates the schema in POSTGRES_SCHEMA and copies the SQLite at KEEL_DB_PATH into it", async () => {
      const dsn = process.env.TEST_POSTGRES_DSN as string;
      const schema = `keel_start_${randomUUID().replaceAll("-", "").slice(0, 12)}`;
      const { path, app } = await sampleSqlite();
      const env = {
        DB_ENGINE: "postgres",
        POSTGRES_DSN: dsn,
        POSTGRES_SCHEMA: schema,
        KEEL_DB_PATH: path,
        KEEL_MIGRATE_FROM_SQLITE: "true",
      } as const;
      const admin = new pg.Client({ connectionString: dsn });
      await admin.connect();
      try {
        const db = await openDb(env);
        expect(await new Store(db).getApp(app.id)).toMatchObject({ repo: "konectus-io/app" });
        await db.close();
        const { rows } = await admin.query(`SELECT count(*)::int AS n FROM ${schema}.apps`);
        expect(rows).toEqual([{ n: 2 }]);
        // A restart with the flag still on finds everything there and keeps going.
        const again = await openDb(env);
        expect(await new Store(again).listApps()).toHaveLength(2);
        await again.close();
      } finally {
        await admin.query(`DROP SCHEMA IF EXISTS ${schema} CASCADE`);
        await admin.end();
      }
    });
  },
);
