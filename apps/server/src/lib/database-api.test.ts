import { randomBytes } from "node:crypto";
import type { Role } from "@keel/shared";
import { afterAll, beforeAll, describe, expect, it } from "vitest";
import { databaseHandlers as h } from "./database-api";
import { Keyring } from "./secrets";
import { apiRequest, createTestContext, memberToken } from "./testing";
import { openTestMongoServer } from "./testing-mongo";
import { openTestPostgresServer, type TestPostgresServer } from "./testing-pg-admin";

// The routes `keel db` uses: /api/databases and below.

const KEY = `k1:${randomBytes(32).toString("base64")}`;
const DOKPLOY_URL = "https://dokploy.example.com/dashboard/project/p1/environment/e1/services/postgres/pg789";

let server: TestPostgresServer;
const suffix = randomBytes(4).toString("hex");
const SCHEMA = `api_${suffix}`;
const ROLE = `cli_${suffix}`;

beforeAll(async () => {
  server = await openTestPostgresServer();
  await server.query(`CREATE SCHEMA ${SCHEMA}`);
});

afterAll(async () => {
  await server.query(`DROP SCHEMA IF EXISTS ${SCHEMA} CASCADE`).catch(() => {});
  await server.query(`DROP ROLE IF EXISTS ${ROLE}`).catch(() => {});
  await server.close();
});

type Headers = Record<string, string>;
const req = (method: string, headers: Headers, body?: unknown) => apiRequest("", { method, headers, body });

async function setup({ keyring = true } = {}) {
  const t = await createTestContext();
  for (const p of t.dokploy.postgres) p.databaseName = server.admin.database;
  server.failWith = undefined;
  Object.assign(t.ctx, {
    keyring: keyring ? Keyring.fromEnv(KEY) : null,
    pg: server.connector,
    mongo: (await openTestMongoServer()).connector,
  });
  const as = async (role: Role) => (await memberToken(t.store, t.clock.now(), { name: role, role })).headers;
  return { ...t, as, admin: await as("admin") };
}

const json = async (response: Response) => (await response.json()) as Record<string, unknown> & { error?: string };

describe("/api/databases", () => {
  it("links, configures, manages roles and unlinks, audited as the API", async () => {
    const t = await setup();
    const { ctx, admin } = t;

    const linked = await h.link(ctx, req("POST", admin, { dokploy: DOKPLOY_URL, name: "pagos" }));
    expect(linked.status).toBe(201);
    const { database } = (await linked.json()) as { database: { id: string; name: string; admin: unknown } };
    expect(database).toMatchObject({ name: "pagos", admin: null });

    // By name or id.
    const patched = await json(await h.update(ctx, req("PATCH", admin, { connectHost: "100.64.0.9" }), "pagos"));
    expect(patched.database).toMatchObject({ id: database.id, connectHost: "100.64.0.9", name: "pagos" });
    await h.update(ctx, req("PATCH", admin, { connectHost: null }), database.id);

    const set = await h.setAdmin(ctx, req("PUT", admin, { source: "dokploy" }), "pagos");
    expect(set.status).toBe(200);
    expect(await set.json()).toMatchObject({ user: expect.any(String), serverVersion: expect.any(String) });

    const schemas = await json(await h.schemas(ctx, req("GET", admin), "pagos"));
    expect(JSON.stringify(schemas.databases)).toContain(SCHEMA);

    // The DSN goes to the scope's env by repo and alias: no password in the response.
    const created = await h.createRole(
      ctx,
      req("POST", admin, {
        roleName: ROLE,
        grants: [{ schema: SCHEMA, level: "read" }],
        repo: "Konectus-IO/app",
        scope: "api-prod",
        envVariable: "PAGOS_DSN",
      }),
      "pagos",
    );
    expect(created.status).toBe(201);
    expect(created.headers.get("cache-control")).toBe("no-store");
    const role = await json(created);
    expect(role).toMatchObject({
      role: {
        roleName: ROLE,
        grants: [{ database: server.admin.database, schema: SCHEMA, level: "read" }],
        env: { repo: "konectus-io/app", scope: "api-prod", variable: "PAGOS_DSN" },
      },
      written: expect.stringContaining("PAGOS_DSN"),
    });
    expect(role.password).toBeUndefined();
    expect(t.dokploy.envWrites.at(-1)).toMatchObject({ name: "PAGOS_DSN" });

    // Rotating writes the env again; with the env failing, the password comes back once.
    t.dokploy.envError = "Dokploy caído";
    const rotated = await json(await h.rotateRole(ctx, req("POST", admin), "pagos", ROLE));
    expect(rotated).toMatchObject({
      password: expect.stringMatching(/^[A-Za-z0-9]{32}$/),
      envError: expect.any(String),
    });
    expect(String(rotated.dsn)).toContain(`postgresql://${ROLE}:`);

    const shown = await json(await h.get(ctx, req("GET", admin), "pagos"));
    expect(shown.roles).toEqual([expect.objectContaining({ roleName: ROLE, rotatedAt: expect.any(String) })]);
    const listed = await json(await h.list(ctx, req("GET", admin)));
    expect(listed).toMatchObject({ enabled: true, databases: [{ name: "pagos", roleCount: 1 }] });

    expect(await json(await h.revokeRole(ctx, req("DELETE", admin), "pagos", ROLE))).toEqual({
      role: ROLE,
      existed: true,
    });
    expect((await h.revokeRole(ctx, req("DELETE", admin), "pagos", ROLE)).status).toBe(404);
    expect(await json(await h.clearAdmin(ctx, req("DELETE", admin), "pagos"))).toEqual({ cleared: true });
    expect(await json(await h.unlink(ctx, req("DELETE", admin), "pagos"))).toEqual({
      unlinked: "pagos",
      rolesKept: [],
    });
    expect((await h.get(ctx, req("GET", admin), "pagos")).status).toBe(404);

    const audit = await t.store.listAudit({}, { limit: 50 });
    const actions = audit.filter((e) => e.action.startsWith("database.")).map((e) => e.action);
    expect(actions.sort()).toEqual(
      [
        "database.admin.clear",
        "database.admin.set",
        "database.link",
        "database.role.create",
        "database.role.revoke",
        "database.role.rotate",
        "database.unlink",
        "database.update",
        "database.update",
      ].sort(),
    );
    const entry = audit.find((e) => e.action === "database.role.create");
    expect(entry).toMatchObject({ repo: "konectus-io/app", scope: "api-prod", details: { via: "api" } });
    expect((entry?.details as { token?: string } | undefined)?.token).toMatch(/^admin-/);
    // No password or DSN reached the audit log.
    expect(JSON.stringify(audit)).not.toContain(String(rotated.password));
  });

  it("lets viewers read but only admins change, and is off without KEEL_SECRETS_KEY", async () => {
    const t = await setup();
    await h.link(t.ctx, req("POST", t.admin, { dokploy: DOKPLOY_URL, name: "pagos" }));
    const viewer = await t.as("viewer");
    expect((await h.list(t.ctx, req("GET", viewer))).status).toBe(200);
    expect((await h.get(t.ctx, req("GET", viewer), "pagos")).status).toBe(200);
    const maintainer = await t.as("maintainer");
    const denied = await h.setAdmin(t.ctx, req("PUT", maintainer, { source: "dokploy" }), "pagos");
    expect(denied.status).toBe(403);
    expect((await json(denied)).error).toMatch(/no permite/);
    // Anonymous calls (KEEL_API_AUTH=optional) see nothing.
    expect((await h.list(t.ctx, req("GET", {}))).status).toBe(403);
    expect((await h.get(t.ctx, req("GET", {}), "nope")).status).toBe(403);

    const bad = await h.createRole(t.ctx, req("POST", t.admin, { roleName: "x", grants: [] }), "pagos");
    expect(bad.status).toBe(400);
    const halfScope = await h.createRole(
      t.ctx,
      req("POST", t.admin, { roleName: "x", grants: [{ schema: "public", level: "read" }], repo: "konectus-io/app" }),
      "pagos",
    );
    expect((await json(halfScope)).error).toMatch(/repo y scope/);

    const off = await setup({ keyring: false });
    const response = await h.link(off.ctx, req("POST", off.admin, { dokploy: DOKPLOY_URL }));
    expect(response.status).toBe(503);
    expect(await json(await h.list(off.ctx, req("GET", off.admin)))).toMatchObject({ enabled: false });
  });
});
