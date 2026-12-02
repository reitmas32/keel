import type { Role } from "@keel/shared";
import { describe, expect, it } from "vitest";
import { memberPrincipal } from "./access";
import { setAppDetailsAs } from "./admin";
import { appOverviews, imageUrl, parseImage, parseTech } from "./app-overview";
import { addScope } from "./apps";
import { ApiError } from "./errors";
import { addMember, createTestContext } from "./testing";

describe("parseImage and imageUrl", () => {
  it("drops the tag and digest, keeps a registry port, and rejects what is not an image", () => {
    expect(parseImage("Konectus/Core-API:v2.15.0")).toBe("konectus/core-api");
    expect(parseImage("ghcr.io/org/app@sha256:abc123")).toBe("ghcr.io/org/app");
    expect(parseImage("registry.example.com:5000/team/app:latest")).toBe("registry.example.com:5000/team/app");
    expect(parseImage("  ")).toBeNull();
    expect(() => parseImage("no spaces/allowed here")).toThrow(ApiError);
    expect(() => parseImage("https://hub.docker.com/r/x/y")).toThrow(ApiError);
    expect(parseTech("  Node   y  TypeScript ")).toBe("Node y TypeScript");
    expect(() => parseTech("x".repeat(41))).toThrow(ApiError);
  });

  it("links Docker Hub and GitHub images, and nothing for a private registry", () => {
    expect(imageUrl("konectus/core-api")).toBe("https://hub.docker.com/r/konectus/core-api");
    expect(imageUrl("postgres")).toBe("https://hub.docker.com/_/postgres");
    expect(imageUrl("docker.io/library/redis")).toBe("https://hub.docker.com/_/redis");
    expect(imageUrl("docker.io/getfoundathyon/keel-api")).toBe("https://hub.docker.com/r/getfoundathyon/keel-api");
    expect(imageUrl("ghcr.io/org/app")).toBe("https://ghcr.io/org/app");
    expect(imageUrl("registry.konectus.internal/core-api")).toBeNull();
  });
});

describe("appOverviews", () => {
  it("counts scopes, what needs attention, the versions and where the newest runs", async () => {
    const { store, clock, app, scope } = await createTestContext();
    const stg = await addScope(
      store,
      app,
      { alias: "api-stg", dokployUrl: "https://dokploy.example.com/dashboard/project/p1/services/application/stg1" },
      clock.now(),
    );
    const base = { repo: app.repo, sha: "a".repeat(40) };
    await store.registerVersion({ ...base, tag: "v1.0.0" }, clock.now());
    await store.insertDeploy({ ...base, tag: "v1.0.0", scope, status: "deployed" }, clock.now());
    clock.advanceMinutes(5);
    await store.registerVersion({ ...base, tag: "v1.1.0" }, clock.now());
    await store.insertDeploy({ ...base, tag: "v1.1.0", scope: stg, status: "deployed" }, clock.now());
    clock.advanceMinutes(5);
    await store.insertDeploy({ ...base, tag: "v1.1.0", scope, status: "deploy_failed" }, clock.now());
    await store.lockScope({ scopeId: stg.id, reason: "cierre", lockedBy: "rafa" }, clock.now());

    const [row] = await appOverviews(store);
    expect(row).toMatchObject({
      scopes: 2,
      attention: { failed: 1, locked: 1 },
      versions: 2,
      latest: { tag: "v1.1.0", runningIn: 1 },
    });
  });

  it("shows an app without versions or scopes", async () => {
    const { store, app } = await createTestContext();
    for (const s of await store.listScopes(app.id)) await store.deleteScope(s.id);
    const [row] = await appOverviews(store);
    expect(row).toMatchObject({ scopes: 0, attention: {}, versions: 0, latest: null });
  });
});

describe("setAppDetailsAs", () => {
  it("lets a maintainer set the tech and image, audited", async () => {
    const { store, clock, app } = await createTestContext();
    const as = async (role: Role) =>
      memberPrincipal(store, await addMember(store, clock.now(), { name: role, role, grants: [] }));
    const input = { tech: "TypeScript", image: "konectus/app:v1" };

    await expect(setAppDetailsAs(store, await as("deployer"), app.id, input, clock.now())).rejects.toMatchObject({
      status: 403,
    });
    const updated = await setAppDetailsAs(store, await as("maintainer"), app.id, input, clock.now());
    expect(updated).toMatchObject({ tech: "TypeScript", image: "konectus/app" });
    expect(await store.getApp(app.id)).toMatchObject({ tech: "TypeScript", image: "konectus/app" });

    const [entry] = await store.listAudit({ repo: app.repo });
    expect(entry).toMatchObject({ action: "app.update", details: { tech: "TypeScript", image: "konectus/app" } });

    await setAppDetailsAs(store, await as("admin"), app.id, { tech: "", image: "" }, clock.now());
    expect(await store.getApp(app.id)).toMatchObject({ tech: null, image: null });
  });
});

describe("listDatabaseAudit", () => {
  it("returns only the database.* entries of that database, newest first", async () => {
    const { store, clock } = await createTestContext();
    const entry = (action: string, databaseId: string) =>
      store.recordAudit(
        { actor: "rafa", actorMemberId: null, action, repo: null, scope: null, details: { databaseId } },
        clock.now(),
      );
    await entry("database.link", "db-1");
    clock.advanceMinutes(1);
    await entry("database.role.create", "db-1");
    await entry("database.link", "db-2");
    await entry("app.update", "db-1");

    const audit = await store.listDatabaseAudit("db-1");
    expect(audit.map((e) => e.action)).toEqual(["database.role.create", "database.link"]);
  });
});
