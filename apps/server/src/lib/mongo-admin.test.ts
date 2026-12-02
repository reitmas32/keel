import { afterAll, beforeAll, describe, expect, it } from "vitest";
import {
  buildMongoDsn,
  checkMongoAdmin,
  createMongoUser,
  describeMongoError,
  dropMongoUser,
  listMongoDatabases,
  setMongoUserPassword,
  validateMongoDatabase,
} from "./mongo-admin";
import { generatePassword } from "./pg-admin";
import { openTestMongoServer, type TestMongoServer } from "./testing-mongo";

let mongo: TestMongoServer;
const suffix = Math.random().toString(36).slice(2, 8);

beforeAll(async () => {
  mongo = await openTestMongoServer();
});

afterAll(async () => {
  await dropMongoUser(mongo.connector, mongo.admin, `svc_${suffix}`).catch(() => {});
});

describe("mongo-admin helpers", () => {
  it("validates database names and builds DSNs that authenticate against admin", () => {
    expect(validateMongoDatabase(" events ")).toBe("events");
    for (const bad of ["", "a.b", "a/b", "a b", "x$", "admin", "local", "config"]) {
      expect(() => validateMongoDatabase(bad)).toThrow();
    }
    expect(buildMongoDsn({ user: "svc", password: "a/b@c", host: "mongo-x", port: 27017, database: "events" })).toBe(
      "mongodb://svc:a%2Fb%40c@mongo-x:27017/events?authSource=admin",
    );
  });

  it("explains MongoDB errors without credentials", () => {
    const unreachable = describeMongoError(Object.assign(new Error("x"), { name: "MongoServerSelectionError" }), "h:1");
    expect(unreachable).toMatchObject({ status: 502 });
    expect(unreachable.message).toMatch(/keel no alcanza h:1.*Tailscale/);
    expect(describeMongoError(Object.assign(new Error("Authentication failed."), { code: 18 }), "h:1")).toMatchObject({
      status: 400,
    });
    expect(describeMongoError(Object.assign(new Error("no"), { code: 13 }), "h:1").status).toBe(403);
  });
});

describe("mongo-admin against MongoDB", () => {
  it("checks the admin, lists databases, and creates, rotates and drops a user", async () => {
    expect(await checkMongoAdmin(mongo.connector, mongo.admin)).toMatchObject({ superuser: true, createRole: true });
    const database = `data_${suffix}`;
    await mongo.createDatabase(database);
    const listed = (await listMongoDatabases(mongo.connector, mongo.admin)).map((d) => d.database);
    expect(listed).toContain(database);
    expect(listed).not.toContain("admin");

    const user = `svc_${suffix}`;
    const password = generatePassword();
    await createMongoUser(mongo.connector, mongo.admin, {
      role: user,
      password,
      grants: [{ database, schema: "", level: "read" }],
    });
    expect((await mongo.users()).find((u) => u.user === user)?.roles).toEqual([{ role: "read", db: database }]);
    expect(await mongo.canSignIn(user, password)).toBe(true);
    await expect(
      createMongoUser(mongo.connector, mongo.admin, { role: user, password, grants: [] }),
    ).rejects.toMatchObject({ status: 409 });

    const rotated = generatePassword();
    await setMongoUserPassword(mongo.connector, mongo.admin, user, rotated);
    expect(await mongo.canSignIn(user, password)).toBe(false);
    expect(await mongo.canSignIn(user, rotated)).toBe(true);

    expect(await dropMongoUser(mongo.connector, mongo.admin, user)).toEqual({ existed: true });
    expect(await dropMongoUser(mongo.connector, mongo.admin, user)).toEqual({ existed: false });
    await expect(setMongoUserPassword(mongo.connector, mongo.admin, user, rotated)).rejects.toMatchObject({
      status: 404,
    });

    // A user without userAdmin rights can't manage others.
    const weak = `weak_${suffix}`;
    await createMongoUser(mongo.connector, mongo.admin, {
      role: weak,
      password,
      grants: [{ database, schema: "", level: "readwrite" }],
    });
    await expect(checkMongoAdmin(mongo.connector, { ...mongo.admin, user: weak, password })).rejects.toThrow(
      /userAdminAnyDatabase/,
    );
    await dropMongoUser(mongo.connector, mongo.admin, weak);
  });
});
