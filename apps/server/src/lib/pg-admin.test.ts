import { randomBytes } from "node:crypto";
import { PGlite } from "@electric-sql/pglite";
import pg from "pg";
import { afterAll, beforeAll, describe, expect, it } from "vitest";
import {
  buildDsn,
  checkAdmin,
  createRole,
  dropRole,
  generatePassword,
  listDatabaseObjects,
  nodePgConnector,
  type PgConnection,
  type PgConnector,
  scramVerifier,
  setRolePassword,
  updateRoleGrants,
  validateRoleName,
} from "./pg-admin";

// Against the Postgres at TEST_POSTGRES_DSN when it is set (CI), where it also signs in as the roles it creates; else
// against PGlite, one in-memory database where keel is the superuser.
const DSN = process.env.TEST_POSTGRES_DSN;

let connector: PgConnector;
let admin: PgConnection;
let pglite: PGlite | undefined;
const suffix = randomBytes(4).toString("hex");
const SCHEMA = `app_data_${suffix}`;

/** Runs SQL as the admin, outside the code under test. */
async function adminQuery(sql: string, params?: unknown[]) {
  const session = await connector(admin);
  try {
    return (await session.query(sql, params)).rows;
  } finally {
    await session.end();
  }
}

/** Signs in as `user` (real Postgres only). */
async function signIn(user: string, password: string) {
  const client = new pg.Client({ ...admin, user, password });
  await client.connect();
  return client;
}

beforeAll(async () => {
  if (DSN) {
    const url = new URL(DSN);
    admin = {
      host: url.hostname,
      port: Number(url.port || 5432),
      user: decodeURIComponent(url.username),
      password: decodeURIComponent(url.password),
      database: url.pathname.slice(1),
    };
    connector = nodePgConnector;
  } else {
    pglite = await PGlite.create();
    const db = pglite;
    connector = async () => ({
      query: async (sql, params) => ({ rows: (await db.query<Record<string, unknown>>(sql, params)).rows }),
      end: async () => {},
    });
    const [row] = (
      await db.query<{ user: string; db: string }>("SELECT current_user AS user, current_database() AS db")
    ).rows;
    admin = {
      host: "pglite",
      port: 5432,
      user: row?.user ?? "postgres",
      password: "",
      database: row?.db ?? "postgres",
    };
  }
  await adminQuery(`CREATE SCHEMA ${SCHEMA}`);
  await adminQuery(`CREATE TABLE ${SCHEMA}.items (id serial PRIMARY KEY, name text)`);
  await adminQuery(`INSERT INTO ${SCHEMA}.items (name) VALUES ('uno')`);
});

afterAll(async () => {
  await adminQuery(`DROP SCHEMA IF EXISTS ${SCHEMA} CASCADE`).catch(() => {});
  await adminQuery(`DROP SCHEMA IF EXISTS svc_${suffix} CASCADE`).catch(() => {});
  await pglite?.close();
});

const roleExists = async (role: string) =>
  (await adminQuery("SELECT 1 FROM pg_roles WHERE rolname = $1", [role])).length > 0;
const privilege = async (sql: string, params: unknown[]) => (await adminQuery(sql, params))[0]?.ok === true;

describe("pg-admin helpers", () => {
  it("generates URL-safe passwords and a SCRAM verifier Postgres accepts as a hash", () => {
    const password = generatePassword();
    expect(password).toMatch(/^[A-Za-z0-9]{32}$/);
    const verifier = scramVerifier(password, Buffer.alloc(16, 1));
    expect(verifier).toMatch(/^SCRAM-SHA-256\$4096:AQEBAQEBAQEBAQEBAQEBAQ==\$[A-Za-z0-9+/=]{44}:[A-Za-z0-9+/=]{44}$/);
    expect(verifier).not.toContain(password);
    expect(scramVerifier(password, Buffer.alloc(16, 1))).toBe(verifier);
  });

  it("validates role names and builds DSNs", () => {
    expect(validateRoleName(" webhooks_dev ")).toBe("webhooks_dev");
    expect(() => validateRoleName("Webhooks")).toThrow(/inválido/);
    expect(() => validateRoleName("x; DROP ROLE y")).toThrow(/inválido/);
    expect(() => validateRoleName("pg_monitor")).toThrow(/reservado/);
    expect(() => validateRoleName("keel", "keel")).toThrow(/reservado/);
    expect(buildDsn({ user: "svc", password: "a/b@c", host: "db-x1", port: 5432, database: "konectus" })).toBe(
      "postgresql://svc:a%2Fb%40c@db-x1:5432/konectus",
    );
  });
});

describe("pg-admin against Postgres", () => {
  it("checks the admin and lists databases and schemas", async () => {
    const check = await checkAdmin(connector, admin);
    expect(check.createRole).toBe(true);
    const objects = await listDatabaseObjects(connector, admin);
    const current = objects.find((o) => o.database === admin.database);
    expect(current?.schemas).toContain(SCHEMA);
    expect(current?.schemas).not.toContain("pg_catalog");
    expect(current?.schemas).not.toContain("information_schema");
  });

  it("creates a role with read access, a schema of its own, rotates its password and drops it", async () => {
    const role = `svc_${suffix}`;
    const ownSchema = `svc_${suffix}`;
    const password = generatePassword();
    const { warnings } = await createRole(connector, admin, {
      role,
      password,
      grants: [
        { database: admin.database, schema: SCHEMA, level: "read" },
        { database: admin.database, schema: ownSchema, level: "owner" },
      ],
    });
    expect(warnings).toEqual([]);
    expect(await roleExists(role)).toBe(true);

    const can = (sql: string) => privilege(sql, [role]);
    expect(await can(`SELECT has_schema_privilege($1, '${SCHEMA}', 'USAGE') AS ok`)).toBe(true);
    expect(await can(`SELECT has_table_privilege($1, '${SCHEMA}.items', 'SELECT') AS ok`)).toBe(true);
    expect(await can(`SELECT has_table_privilege($1, '${SCHEMA}.items', 'INSERT') AS ok`)).toBe(false);
    expect(await can(`SELECT has_schema_privilege($1, '${ownSchema}', 'CREATE') AS ok`)).toBe(true);
    const [owner] = await adminQuery("SELECT pg_get_userbyid(nspowner) AS owner FROM pg_namespace WHERE nspname = $1", [
      ownSchema,
    ]);
    expect(owner?.owner).toBe(role);
    // A table the schema's owner creates later (a migration) is readable too.
    await adminQuery(`CREATE TABLE ${SCHEMA}.later (id int)`);
    expect(await can(`SELECT has_table_privilege($1, '${SCHEMA}.later', 'SELECT') AS ok`)).toBe(true);
    // Postgres keeps the SCRAM verifier keel sent, never the password.
    const [stored] = await adminQuery("SELECT rolpassword FROM pg_authid WHERE rolname = $1", [role]);
    expect(String(stored?.rolpassword)).toMatch(/^SCRAM-SHA-256\$4096:/);

    if (DSN) {
      const client = await signIn(role, password);
      expect((await client.query(`SELECT name FROM ${SCHEMA}.items`)).rows).toEqual([{ name: "uno" }]);
      await expect(client.query(`INSERT INTO ${SCHEMA}.items (name) VALUES ('dos')`)).rejects.toThrow(/permission/);
      await client.query(`CREATE TABLE ${ownSchema}.events (id int)`);
      await client.end();
    }

    await expect(
      createRole(connector, admin, {
        role,
        password,
        grants: [{ database: admin.database, schema: SCHEMA, level: "read" }],
      }),
    ).rejects.toThrow(/ya existe/);

    const rotated = generatePassword();
    await setRolePassword(connector, admin, role, rotated);
    if (DSN) {
      await expect(signIn(role, password)).rejects.toThrow(/password authentication failed/);
      await (await signIn(role, rotated)).end();
    }

    expect(await dropRole(connector, admin, role, [admin.database])).toEqual({ existed: true });
    expect(await roleExists(role)).toBe(false);
    // Its schema (and data) stay, now the admin's.
    const [after] = await adminQuery("SELECT pg_get_userbyid(nspowner) AS owner FROM pg_namespace WHERE nspname = $1", [
      ownSchema,
    ]);
    expect(after?.owner).toBe(admin.user);
    expect(await dropRole(connector, admin, role, [admin.database])).toEqual({ existed: false });
  });

  it("gives read-write on data but not DDL, and undoes the role when a grant fails", async () => {
    const role = `rw_${suffix}`;
    await createRole(connector, admin, {
      role,
      password: generatePassword(),
      grants: [{ database: admin.database, schema: SCHEMA, level: "readwrite" }],
    });
    const can = (sql: string) => privilege(sql, [role]);
    expect(await can(`SELECT has_table_privilege($1, '${SCHEMA}.items', 'INSERT, UPDATE, DELETE') AS ok`)).toBe(true);
    expect(await can(`SELECT has_sequence_privilege($1, '${SCHEMA}.items_id_seq', 'USAGE') AS ok`)).toBe(true);
    expect(await can(`SELECT has_schema_privilege($1, '${SCHEMA}', 'CREATE') AS ok`)).toBe(false);
    await dropRole(connector, admin, role, [admin.database]);

    const failing = `fail_${suffix}`;
    await expect(
      createRole(connector, admin, {
        role: failing,
        password: generatePassword(),
        grants: [
          { database: admin.database, schema: SCHEMA, level: "read" },
          { database: admin.database, schema: "no_such_schema", level: "read" },
        ],
      }),
    ).rejects.toThrow(/no existe/);
    expect(await roleExists(failing)).toBe(false);

    await expect(
      createRole(connector, admin, {
        role: failing,
        password: generatePassword(),
        grants: [{ database: admin.database, schema: SCHEMA, level: "owner" }],
      }),
    ).rejects.toThrow(/ya existe/);
    expect(await roleExists(failing)).toBe(false);
  });

  it("writes without DELETE, reads only the tables named, and takes over an existing schema", async () => {
    const role = `svc_app_${suffix}`;
    const owned = `owned_${suffix}`;
    await adminQuery(`CREATE SCHEMA ${owned}`);
    await adminQuery(`CREATE TABLE ${owned}.events (id serial PRIMARY KEY)`);
    await adminQuery(`CREATE TABLE ${SCHEMA}.secret (id int)`);
    try {
      await createRole(connector, admin, {
        role,
        password: generatePassword(),
        grants: [
          { database: admin.database, schema: SCHEMA, level: "read", tables: ["items"] },
          { database: admin.database, schema: owned, level: "owner", existing: true },
        ],
      });
      const can = (sql: string) => privilege(sql, [role]);
      expect(await can(`SELECT has_table_privilege($1, '${SCHEMA}.items', 'SELECT') AS ok`)).toBe(true);
      expect(await can(`SELECT has_table_privilege($1, '${SCHEMA}.secret', 'SELECT') AS ok`)).toBe(false);
      expect(await can(`SELECT has_table_privilege($1, '${SCHEMA}.items', 'INSERT') AS ok`)).toBe(false);
      const [schemaOwner] = await adminQuery(
        "SELECT pg_get_userbyid(nspowner) AS o FROM pg_namespace WHERE nspname = $1",
        [owned],
      );
      expect(schemaOwner?.o).toBe(role);
      const [tableOwner] = await adminQuery("SELECT tableowner AS o FROM pg_tables WHERE schemaname = $1", [owned]);
      expect(tableOwner?.o).toBe(role);
      await dropRole(connector, admin, role, [admin.database]);

      const writer = `svc_w_${suffix}`;
      await createRole(connector, admin, {
        role: writer,
        password: generatePassword(),
        grants: [{ database: admin.database, schema: SCHEMA, level: "write" }],
      });
      const w = (sql: string) => privilege(sql, [writer]);
      expect(await w(`SELECT has_table_privilege($1, '${SCHEMA}.items', 'SELECT, INSERT, UPDATE') AS ok`)).toBe(true);
      expect(await w(`SELECT has_table_privilege($1, '${SCHEMA}.items', 'DELETE') AS ok`)).toBe(false);
      expect(await w(`SELECT has_sequence_privilege($1, '${SCHEMA}.items_id_seq', 'USAGE') AS ok`)).toBe(true);
      await dropRole(connector, admin, writer, [admin.database]);

      // A table that isn't there fails the whole role.
      await expect(
        createRole(connector, admin, {
          role: writer,
          password: generatePassword(),
          grants: [{ database: admin.database, schema: SCHEMA, level: "read", tables: ["nope"] }],
        }),
      ).rejects.toThrow(/nope no existe/);
      expect(await roleExists(writer)).toBe(false);
    } finally {
      await adminQuery(`DROP SCHEMA IF EXISTS ${owned} CASCADE`).catch(() => {});
      await adminQuery(`DROP TABLE IF EXISTS ${SCHEMA}.secret`).catch(() => {});
    }
  });

  it("adopts a role made outside keel only when asked, and leaves it in place if a grant fails", async () => {
    const role = `adopt_${suffix}`;
    await adminQuery(`CREATE ROLE ${role} LOGIN PASSWORD 'old-password'`);
    try {
      const grants = [{ database: admin.database, schema: SCHEMA, level: "read" as const }];
      await expect(createRole(connector, admin, { role, password: generatePassword(), grants })).rejects.toThrow(
        /ya existe/,
      );
      const result = await createRole(connector, admin, { role, password: generatePassword(), grants, adopt: true });
      expect(result.adopted).toBe(true);
      expect(result.warnings[0]).toMatch(/ya existía/);
      expect(await privilege(`SELECT has_table_privilege($1, '${SCHEMA}.items', 'SELECT') AS ok`, [role])).toBe(true);

      await expect(
        createRole(connector, admin, {
          role,
          password: generatePassword(),
          grants: [{ database: admin.database, schema: "no_such_schema", level: "read" }],
          adopt: true,
        }),
      ).rejects.toThrow(/no existe/);
      expect(await roleExists(role)).toBe(true);
    } finally {
      await dropRole(connector, admin, role, [admin.database]).catch(() => {});
    }
  });

  it("changes a role's grants: revokes what was removed, grants what was added, hands back an owned schema", async () => {
    const role = `edit_${suffix}`;
    const own = `own_${suffix}`;
    const db = admin.database;
    await createRole(connector, admin, {
      role,
      password: generatePassword(),
      grants: [
        { database: db, schema: SCHEMA, level: "readwrite" },
        { database: db, schema: own, level: "owner" },
      ],
    });
    try {
      await adminQuery(`CREATE TABLE ${own}.t (id int)`);
      await adminQuery(`ALTER TABLE ${own}.t OWNER TO ${role}`);
      // readwrite → write on the shared schema, and the owned schema goes back to the admin.
      await updateRoleGrants(connector, admin, role, {
        remove: [
          { database: db, schema: SCHEMA, level: "readwrite" },
          { database: db, schema: own, level: "owner" },
        ],
        add: [{ database: db, schema: SCHEMA, level: "write" }],
        keep: [],
      });
      const can = (sql: string) => privilege(sql, [role]);
      expect(await can(`SELECT has_table_privilege($1, '${SCHEMA}.items', 'INSERT') AS ok`)).toBe(true);
      expect(await can(`SELECT has_table_privilege($1, '${SCHEMA}.items', 'DELETE') AS ok`)).toBe(false);
      const [owner] = await adminQuery("SELECT pg_get_userbyid(nspowner) AS o FROM pg_namespace WHERE nspname = $1", [
        own,
      ]);
      expect(owner?.o).toBe(admin.user);
      const [table] = await adminQuery("SELECT tableowner AS o FROM pg_tables WHERE schemaname = $1", [own]);
      expect(table?.o).toBe(admin.user);

      // Removing the last grant leaves it with nothing on the schema.
      await updateRoleGrants(connector, admin, role, {
        remove: [{ database: db, schema: SCHEMA, level: "write" }],
        add: [{ database: db, schema: own, level: "read" }],
        keep: [],
      });
      expect(await can(`SELECT has_table_privilege($1, '${SCHEMA}.items', 'SELECT') AS ok`)).toBe(false);
      expect(await can(`SELECT has_schema_privilege($1, '${SCHEMA}', 'USAGE') AS ok`)).toBe(false);
      expect(await can(`SELECT has_table_privilege($1, '${own}.t', 'SELECT') AS ok`)).toBe(true);
    } finally {
      await dropRole(connector, admin, role, [db]).catch(() => {});
      await adminQuery(`DROP SCHEMA IF EXISTS ${own} CASCADE`).catch(() => {});
    }
  });

  it("lets a role create schemas when asked (CREATE on the database), and takes it back", async () => {
    const role = `mk_${suffix}`;
    const db = admin.database;
    const grant = { database: db, schema: SCHEMA, level: "write" as const };
    await createRole(connector, admin, {
      role,
      password: generatePassword(),
      grants: [{ ...grant, createSchemas: true }],
    });
    try {
      const can = () => privilege("SELECT has_database_privilege($1, current_database(), 'CREATE') AS ok", [role]);
      expect(await can()).toBe(true);
      await updateRoleGrants(connector, admin, role, {
        remove: [{ ...grant, createSchemas: true }],
        add: [grant],
        keep: [],
      });
      expect(await can()).toBe(false);
      expect(await privilege(`SELECT has_table_privilege($1, '${SCHEMA}.items', 'INSERT') AS ok`, [role])).toBe(true);
    } finally {
      await dropRole(connector, admin, role, [db]).catch(() => {});
    }
  });

  it("explains a Postgres keel can't reach", async () => {
    if (!DSN) return;
    await expect(checkAdmin(nodePgConnector, { ...admin, host: "127.0.0.1", port: 1 })).rejects.toThrow(
      /keel no alcanza 127\.0\.0\.1:1\/.*Tailscale/,
    );
  });
});
