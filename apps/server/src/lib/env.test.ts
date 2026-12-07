import { describe, expect, it } from "vitest";
import { loadEnv } from "./env";

const base = {
  DOKPLOY_URL: "https://dokploy.example.com",
  DOKPLOY_API_KEY: "key",
  KEEL_ADMIN_PASSWORD: "a-long-password",
};

describe("loadEnv", () => {
  it("applies defaults", () => {
    const env = loadEnv(base);
    expect(env.KEEL_DB_PATH).toBe("./data/keel.db");
    expect(env.KEEL_CI_EXPIRY_MINUTES).toBe(60);
    expect(env.KEEL_API_AUTH).toBe("optional");
  });

  it("accepts KEEL_API_AUTH=required and rejects other values", () => {
    expect(loadEnv({ ...base, KEEL_API_AUTH: "required" }).KEEL_API_AUTH).toBe("required");
    expect(() => loadEnv({ ...base, KEEL_API_AUTH: "yes" })).toThrow();
  });

  it("defaults KEEL_ANONYMOUS_ROLE to deployer and accepts only roles anonymous calls can have", () => {
    expect(loadEnv(base).KEEL_ANONYMOUS_ROLE).toBe("deployer");
    expect(loadEnv({ ...base, KEEL_ANONYMOUS_ROLE: "" }).KEEL_ANONYMOUS_ROLE).toBe("deployer");
    expect(loadEnv({ ...base, KEEL_ANONYMOUS_ROLE: "none" }).KEEL_ANONYMOUS_ROLE).toBe("none");
    expect(() => loadEnv({ ...base, KEEL_ANONYMOUS_ROLE: "admin" })).toThrow(/KEEL_ANONYMOUS_ROLE/);
  });

  it("rejects a missing Dokploy key", () => {
    expect(() => loadEnv({ ...base, DOKPLOY_API_KEY: undefined })).toThrow();
  });

  it("uses SQLite by default, also when the compose passes the variables empty", () => {
    expect(loadEnv(base).DB_ENGINE).toBe("sqlite");
    expect(loadEnv(base).POSTGRES_DSN).toBeUndefined();
    expect(loadEnv({ ...base, DB_ENGINE: "", POSTGRES_DSN: "", KEEL_DB_PATH: "" })).toMatchObject({
      DB_ENGINE: "sqlite",
      KEEL_DB_PATH: "./data/keel.db",
    });
    expect(loadEnv({ ...base, KEEL_DB_PATH: "/data/keel.db" }).KEEL_DB_PATH).toBe("/data/keel.db");
  });

  it("requires a postgres:// POSTGRES_DSN with DB_ENGINE=postgres, without echoing it", () => {
    const dsn = "postgres://keel:secreta@postgres:5432/keel";
    expect(loadEnv({ ...base, DB_ENGINE: "postgres", POSTGRES_DSN: dsn })).toMatchObject({
      DB_ENGINE: "postgres",
      POSTGRES_DSN: dsn,
    });
    expect(loadEnv({ ...base, DB_ENGINE: "postgres", POSTGRES_DSN: "postgresql://h/keel" }).POSTGRES_DSN).toBe(
      "postgresql://h/keel",
    );
    expect(() => loadEnv({ ...base, DB_ENGINE: "postgres" })).toThrow(
      /POSTGRES_DSN: es obligatoria con DB_ENGINE=postgres/,
    );
    expect(() => loadEnv({ ...base, DB_ENGINE: "postgres", POSTGRES_DSN: "mysql://u:secreta@h/keel" })).toThrow(
      /POSTGRES_DSN: debe ser una URL postgres:\/\//,
    );
    expect(() => loadEnv({ ...base, POSTGRES_DSN: "mysql://u:secreta@h/keel" })).not.toThrow(/secreta/);
    expect(() => loadEnv({ ...base, DB_ENGINE: "mysql" })).toThrow(/DB_ENGINE: debe ser sqlite o postgres/);
  });

  it("accepts a lowercase POSTGRES_SCHEMA and treats an empty one as public", () => {
    const pgEnv = { ...base, DB_ENGINE: "postgres", POSTGRES_DSN: "postgres://keel:k@h:5432/keel" };
    expect(loadEnv(pgEnv).POSTGRES_SCHEMA).toBeUndefined();
    expect(loadEnv({ ...pgEnv, POSTGRES_SCHEMA: "" }).POSTGRES_SCHEMA).toBeUndefined();
    expect(loadEnv({ ...pgEnv, POSTGRES_SCHEMA: " keel_prod " }).POSTGRES_SCHEMA).toBe("keel_prod");
    for (const bad of ["Keel", "keel-prod", "1keel", "keel;drop", "public.keel", "a".repeat(64)]) {
      expect(() => loadEnv({ ...pgEnv, POSTGRES_SCHEMA: bad })).toThrow(
        /POSTGRES_SCHEMA: debe ser un nombre de schema/,
      );
    }
  });

  it("allows KEEL_MIGRATE_FROM_SQLITE only with DB_ENGINE=postgres", () => {
    const pgEnv = { ...base, DB_ENGINE: "postgres", POSTGRES_DSN: "postgres://keel:k@h:5432/keel" };
    expect(loadEnv(base).KEEL_MIGRATE_FROM_SQLITE).toBe("false");
    expect(loadEnv({ ...base, KEEL_MIGRATE_FROM_SQLITE: "" }).KEEL_MIGRATE_FROM_SQLITE).toBe("false");
    expect(loadEnv({ ...base, KEEL_MIGRATE_FROM_SQLITE: "false" }).KEEL_MIGRATE_FROM_SQLITE).toBe("false");
    expect(loadEnv({ ...pgEnv, KEEL_MIGRATE_FROM_SQLITE: "true" }).KEEL_MIGRATE_FROM_SQLITE).toBe("true");
    expect(() => loadEnv({ ...base, KEEL_MIGRATE_FROM_SQLITE: "true" })).toThrow(
      /KEEL_MIGRATE_FROM_SQLITE: solo sirve con DB_ENGINE=postgres/,
    );
    expect(() => loadEnv({ ...pgEnv, KEEL_MIGRATE_FROM_SQLITE: "yes" })).toThrow(
      /KEEL_MIGRATE_FROM_SQLITE: debe ser true o false/,
    );
  });
});
