#!/usr/bin/env node
// Copies a keel SQLite database into Postgres, once, when moving an instance to DB_ENGINE=postgres.
//
//   node apps/server/scripts/sqlite-to-postgres.mjs <ruta.db> <postgres://…> [--force]
//   pnpm --filter @keel/server db:sqlite-to-postgres <ruta.db> <postgres://…> [--force]
//
// Stop keel first so the SQLite file doesn't change mid-copy. The target gets keel's schema (same migrations the
// server runs) and every table is copied in foreign-key order inside one transaction: on any error nothing is written.
// A target that already has data is refused unless --force, which empties keel's tables before copying.

import { existsSync } from "node:fs";
import { DatabaseSync } from "node:sqlite";
import { pathToFileURL } from "node:url";
import pg from "pg";
import { copySqliteToPostgres } from "../src/lib/sqlite-copy.mjs";

// The copy itself lives in src/lib/sqlite-copy.mjs, shared with the server's start (KEEL_MIGRATE_FROM_SQLITE).
export { copySqliteToPostgres };

async function main(argv) {
  const force = argv.includes("--force");
  const [sqlitePath, dsn] = argv.filter((a) => a !== "--force");
  if (!sqlitePath || !dsn) {
    console.error("Uso: node apps/server/scripts/sqlite-to-postgres.mjs <ruta.db> <postgres://…> [--force]");
    process.exit(2);
  }

  if (!existsSync(sqlitePath)) {
    // With `pnpm --filter`, relative paths resolve from apps/server.
    console.error(`No existe ${sqlitePath}. Usa una ruta absoluta a la base SQLite.`);
    process.exit(2);
  }
  // Not read-only: SQLite may need to fold a leftover -wal file into the database to read it.
  const sqlite = new DatabaseSync(sqlitePath);
  const client = new pg.Client({ connectionString: dsn });
  let connected = false;
  try {
    await client.connect();
    connected = true;
    await client.query("BEGIN");
    const counts = await copySqliteToPostgres({ sqlite, query: (sql, params) => client.query(sql, params), force });
    await client.query("COMMIT");
    console.log(`Copiado de ${sqlitePath} a Postgres:`);
    for (const { table, rows } of counts) console.log(`  ${table.padEnd(15)} ${rows}`);
  } catch (error) {
    if (connected) await client.query("ROLLBACK").catch(() => {});
    console.error(`No se copió nada: ${error.message || error.code || error}`);
    process.exitCode = 1;
  } finally {
    await client.end().catch(() => {});
    sqlite.close();
  }
}

if (process.argv[1] && import.meta.url === pathToFileURL(process.argv[1]).href) {
  await main(process.argv.slice(2));
}
