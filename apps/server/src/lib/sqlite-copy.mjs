// Copies a keel SQLite database into Postgres. Shared by scripts/sqlite-to-postgres.mjs (a one-shot copy into an
// empty database) and by the server's start with KEEL_MIGRATE_FROM_SQLITE (src/lib/sqlite-migration.ts), which only
// adds the rows Postgres lacks. Plain JS so the script can import it with `node`, without a TypeScript step.

import {
  applyPostgresMigrations,
  BOOTSTRAP_ADMIN,
  bootstrapAdminSql,
  POSTGRES_NOW_ISO,
  TABLES,
} from "./postgres-schema.mjs";

const BATCH = 200;

/**
 * Before v0.7.0 the linked repos were `scopes` and their deploy targets `services`. For a source in that shape, where
 * each new table and column comes from. The new `scopes` table is the old `services`, so the table map only applies
 * to a source in the old shape (see `isOldShape`).
 */
const OLD_TABLES = { apps: "scopes", scopes: "services", scope_locks: "service_locks" };
const OLD_COLUMNS = {
  scopes: { app_id: "scope_id" },
  deploys: { scope_id: "service_id", scope_alias: "service_alias" },
  scope_locks: { scope_id: "service_id" },
  member_grants: { scope_pattern: "service_pattern" },
  audit_log: { scope: "service" },
};

/** The member columns the bootstrap admin of SQLite brings to Postgres (see `adoptBootstrapAdmin`). */
const MEMBER_COLUMNS = ["name", "email", "role", "password_hash", "status", "created_at", "last_login_at"];

/** @typedef {import("node:sqlite").DatabaseSync} DatabaseSync */
/** @typedef {(sql: string, params?: unknown[]) => Promise<{ rows: Record<string, unknown>[] }>} Query */

/** @param {DatabaseSync} sqlite @param {string} table */
const hasTable = (sqlite, table) =>
  sqlite.prepare("SELECT name FROM sqlite_master WHERE type = 'table' AND name = ?").get(table) !== undefined;

/** @param {DatabaseSync} sqlite @param {string} table @returns {Set<string>} */
const columnsOf = (sqlite, table) =>
  new Set(
    sqlite
      .prepare(`PRAGMA table_info(${table})`)
      .all()
      .map((c) => String(c.name)),
  );

/**
 * Whether the source was last opened by keel v0.6.0 or earlier: it has `services`, or a `scopes` table that holds
 * repos (with their CI token) instead of deploy targets.
 *
 * @param {DatabaseSync} sqlite
 */
const isOldShape = (sqlite) =>
  hasTable(sqlite, "services") || (hasTable(sqlite, "scopes") && columnsOf(sqlite, "scopes").has("ci_token_hash"));

/**
 * Copies every keel table from `sqlite` to Postgres in foreign-key order, reading an old-shape source with the new
 * names. Columns an old SQLite database lacks are left to Postgres (NULL or their default, like `seq`); tables it
 * lacks are skipped. With `onlyMissing`, a row whose primary key Postgres already has is skipped, never overwritten.
 *
 * @param {{ sqlite: DatabaseSync, query: Query, onlyMissing: boolean }} options
 * @returns {Promise<{ table: string, read: number, inserted: number, skipped: number }[]>}
 */
async function copyTables({ sqlite, query, onlyMissing }) {
  const oldShape = isOldShape(sqlite);
  const counts = [];
  for (const table of TABLES) {
    const sourceTable = (oldShape && OLD_TABLES[table]) || table;
    if (!hasTable(sqlite, sourceTable)) {
      counts.push({ table, read: 0, inserted: 0, skipped: 0 });
      continue;
    }
    const sourceColumns = columnsOf(sqlite, sourceTable);
    /** The source column for a target column, under its current or its pre-v0.7.0 name; undefined if it lacks it. */
    const sourceOf = (column) => {
      if (sourceColumns.has(column)) return column;
      const old = OLD_COLUMNS[table]?.[column];
      return old && sourceColumns.has(old) ? old : undefined;
    };
    const { rows: targetColumns } = await query(
      "SELECT column_name FROM information_schema.columns WHERE table_schema = current_schema() AND table_name = $1 ORDER BY ordinal_position",
      [table],
    );
    // `seq` (deploys, audit_log) is filled by Postgres; copying in rowid order keeps SQLite's insertion order.
    const columns = targetColumns.map((c) => String(c.column_name)).filter((c) => sourceOf(c) !== undefined);
    const select = columns.map((c) => (sourceOf(c) === c ? c : `${sourceOf(c)} AS ${c}`));
    const onConflict = onlyMissing ? ` ON CONFLICT (${(await primaryKeyOf(query, table)).join(", ")}) DO NOTHING` : "";

    const rows = sqlite.prepare(`SELECT ${select.join(", ")} FROM ${sourceTable} ORDER BY rowid`).all();
    let inserted = 0;
    for (let start = 0; start < rows.length; start += BATCH) {
      const batch = rows.slice(start, start + BATCH);
      const params = [];
      const tuples = batch.map((row) => {
        const placeholders = columns.map((column) => {
          const value = row[column];
          params.push(value === null || value === undefined ? null : String(value));
          return `$${params.length}`;
        });
        return `(${placeholders.join(", ")})`;
      });
      // RETURNING lists only the rows written: the ones ON CONFLICT skipped don't come back.
      const { rows: written } = await query(
        `INSERT INTO ${table} (${columns.join(", ")}) VALUES ${tuples.join(", ")}${onConflict} RETURNING 1 AS inserted`,
        params,
      ).catch((error) => {
        throw new Error(`${table}: ${error.message || error}`, { cause: error });
      });
      inserted += written.length;
    }
    await syncSequences(query, table, columns);
    counts.push({ table, read: rows.length, inserted, skipped: rows.length - inserted });
  }
  return counts;
}

/** @param {Query} query @param {string} table @returns {Promise<string[]>} */
async function primaryKeyOf(query, table) {
  const { rows } = await query(
    `SELECT a.attname AS name FROM pg_index i
     JOIN pg_attribute a ON a.attrelid = i.indrelid AND a.attnum = ANY(i.indkey)
     WHERE i.indrelid = to_regclass($1) AND i.indisprimary`,
    [table],
  );
  if (rows.length === 0) throw new Error(`${table}: la tabla de Postgres no tiene llave primaria.`);
  return rows.map((r) => String(r.name));
}

/**
 * Moves the sequence behind each copied serial or identity column past the largest value copied, so the next row
 * Postgres numbers doesn't collide. keel's ids are text and `seq` is never copied, so today this finds nothing; it
 * keeps the copy right if a table ever copies a numbered column.
 *
 * @param {Query} query @param {string} table @param {string[]} columns
 */
async function syncSequences(query, table, columns) {
  for (const column of columns) {
    const { rows } = await query("SELECT pg_get_serial_sequence($1, $2) AS seq", [table, column]);
    const sequence = rows[0]?.seq;
    if (!sequence) continue;
    // With the table empty, the sequence restarts at 1 (is_called false); otherwise it continues after the max.
    await query(
      `SELECT setval($1, COALESCE((SELECT max(${column}) FROM ${table}), 1), (SELECT count(*) > 0 FROM ${table}))`,
      [sequence],
    );
  }
}

/**
 * Copies every keel table from `sqlite` to the Postgres connection behind `query`, which must already be inside a
 * transaction: the one-shot copy of scripts/sqlite-to-postgres.mjs. The source can be in the current shape or in the
 * one before v0.7.0 (scopes and services), which is read with the new names; it is never modified.
 *
 * @param {{ sqlite: DatabaseSync, query: Query, force?: boolean }} options
 * @returns {Promise<{ table: string, rows: number }[]>}
 */
export async function copySqliteToPostgres({ sqlite, query, force = false }) {
  await applyPostgresMigrations(query);

  // The migrations create the bootstrap admin; on its own it doesn't count as data.
  const ignoreBootstrap = (table) => (table === "members" ? ` WHERE id <> '${BOOTSTRAP_ADMIN.id}'` : "");
  const existing = [];
  for (const table of TABLES) {
    const { rows } = await query(`SELECT count(*) AS n FROM ${table}${ignoreBootstrap(table)}`);
    if (Number(rows[0]?.n) > 0) existing.push(`${table} (${rows[0]?.n})`);
  }
  if (existing.length > 0) {
    if (!force) {
      throw new Error(
        `La base de Postgres ya tiene datos de keel: ${existing.join(", ")}. Usa --force para borrarlos y copiar de nuevo.`,
      );
    }
    await query(`TRUNCATE ${TABLES.join(", ")} CASCADE`);
  }
  // SQLite has its own bootstrap admin (with its tokens); without one it is recreated after the copy.
  await query("DELETE FROM members WHERE id = $1", [BOOTSTRAP_ADMIN.id]);

  const counts = await copyTables({ sqlite, query, onlyMissing: false });
  for (const { table, read } of counts) {
    const { rows: copied } = await query(`SELECT count(*) AS n FROM ${table}`);
    if (Number(copied[0]?.n) !== read) {
      throw new Error(`${table}: se leyeron ${read} filas de SQLite pero Postgres tiene ${copied[0]?.n}.`);
    }
  }

  await ownOrphanTokens(query);
  return counts.map(({ table, read }) => ({ table, rows: read }));
}

/**
 * Adds to Postgres the rows of `sqlite` it lacks, for KEEL_MIGRATE_FROM_SQLITE at start. `query` must be one
 * connection already inside a transaction. A row whose primary key Postgres already has is skipped, never
 * overwritten, and nothing is deleted, so running it again inserts nothing. A row that collides on another unique key
 * (the same repo or email under another id) or lacks its parent makes it throw: the caller rolls everything back.
 *
 * The one exception is the bootstrap admin the migrations create in an empty Postgres: see `adoptBootstrapAdmin`.
 *
 * @param {{ sqlite: DatabaseSync, query: Query }} options
 * @returns {Promise<{ tables: { table: string, read: number, inserted: number, skipped: number }[], bootstrapAdmin: "adopted" | "kept" | "absent" }>}
 */
export async function copyMissingSqliteRows({ sqlite, query }) {
  // Also takes the migrations' advisory lock until the caller commits: two replicas starting at once copy one by one.
  await applyPostgresMigrations(query);
  const tables = await copyTables({ sqlite, query, onlyMissing: true });
  const bootstrapAdmin = await adoptBootstrapAdmin(sqlite, query);
  await ownOrphanTokens(query);
  return { tables, bootstrapAdmin };
}

/**
 * The bootstrap admin is the one row Postgres has before any copy: migration 2 creates it with today's date and no
 * login. SQLite's is the same member (same id) with its real history: when it was created and last signed in, and its
 * name, email, role or status if an admin changed them. So SQLite's wins, but only over the untouched row the
 * migration made (never signed in): once someone has used the Postgres instance as the bootstrap admin, that row is
 * Postgres data and is kept. It is updated in place, never deleted, so tokens and grants that point at it stay.
 *
 * @param {DatabaseSync} sqlite @param {Query} query
 * @returns {Promise<"adopted" | "kept" | "absent">}
 */
async function adoptBootstrapAdmin(sqlite, query) {
  if (!hasTable(sqlite, "members")) return "absent";
  const sourceColumns = columnsOf(sqlite, "members");
  const columns = MEMBER_COLUMNS.filter((c) => sourceColumns.has(c));
  const source = sqlite.prepare(`SELECT ${columns.join(", ")} FROM members WHERE id = ?`).get(BOOTSTRAP_ADMIN.id);
  if (!source) return "absent";
  const values = columns.map((c) => (source[c] === null || source[c] === undefined ? null : String(source[c])));
  const assignments = columns.map((c, i) => `${c} = $${i + 2}`).join(", ");
  const differs = columns.map((c, i) => `${c} IS DISTINCT FROM $${i + 2}`).join(" OR ");
  const { rows } = await query(
    `UPDATE members SET ${assignments} WHERE id = $1 AND last_login_at IS NULL AND (${differs}) RETURNING id`,
    [BOOTSTRAP_ADMIN.id, ...values],
  );
  return rows.length > 0 ? "adopted" : "kept";
}

/**
 * A SQLite database from before members (never opened by keel v0.6.0+) has no bootstrap admin and tokens without an
 * owner: the same migration the server runs gives them to the bootstrap admin.
 *
 * @param {Query} query
 */
async function ownOrphanTokens(query) {
  await query(bootstrapAdminSql(POSTGRES_NOW_ISO));
  await query("UPDATE api_tokens SET member_id = $1 WHERE member_id IS NULL", [BOOTSTRAP_ADMIN.id]);
}
