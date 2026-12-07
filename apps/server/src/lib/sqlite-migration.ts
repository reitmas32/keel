import { existsSync } from "node:fs";
import { DatabaseSync } from "node:sqlite";
import type { Db, SqlValue } from "./db";
import { type LogFields, logger } from "./log";
import { copyMissingSqliteRows, type TableCopy } from "./sqlite-copy.mjs";

/** The start of keel stops on it: the copy KEEL_MIGRATE_FROM_SQLITE asks for failed and nothing was written. */
export class SqliteMigrationError extends Error {
  override name = "SqliteMigrationError";
}

interface MigrationLogger {
  info(msg: string, fields?: LogFields): void;
  warn(msg: string, fields?: LogFields): void;
}

export interface SqliteMigrationResult {
  tables: TableCopy[];
  bootstrapAdmin: "adopted" | "kept" | "absent";
}

/**
 * KEEL_MIGRATE_FROM_SQLITE: adds to the Postgres behind `db` (already migrated) every row of the SQLite at
 * `sqlitePath` it lacks, in one transaction. Rows Postgres has are kept as they are, so it is safe to leave the flag
 * on across restarts: later runs insert nothing. Without the file it only warns. Any error rolls the whole copy back
 * and is thrown as a SqliteMigrationError, which stops keel's start.
 */
export async function migrateFromSqliteOnStart(
  db: Db,
  sqlitePath: string,
  log: MigrationLogger = logger,
): Promise<SqliteMigrationResult | null> {
  if (!existsSync(sqlitePath)) {
    log.warn("sqlite_migration.source_missing", {
      path: sqlitePath,
      hint: "KEEL_MIGRATE_FROM_SQLITE=true pero no existe la base SQLite en KEEL_DB_PATH; keel sigue con Postgres sin copiar nada.",
    });
    return null;
  }
  log.info("sqlite_migration.started", { path: sqlitePath });
  let sqlite: DatabaseSync;
  try {
    // Not read-only: SQLite may need to fold a leftover -wal file into the database to read it.
    sqlite = new DatabaseSync(sqlitePath);
  } catch (error) {
    throw new SqliteMigrationError(`No se pudo abrir la base SQLite ${sqlitePath}: ${(error as Error).message}`, {
      cause: error,
    });
  }
  try {
    const result = await db.transaction((tx) =>
      copyMissingSqliteRows({
        sqlite,
        query: async (sql, params) => ({ rows: await tx.all(sql, params as SqlValue[]) }),
      }),
    );
    for (const { table, read, inserted, skipped } of result.tables) {
      log.info("sqlite_migration.table", { table, read, inserted, skipped });
    }
    const total = (key: "read" | "inserted" | "skipped") => result.tables.reduce((n, t) => n + t[key], 0);
    log.info("sqlite_migration.finished", {
      path: sqlitePath,
      read: total("read"),
      inserted: total("inserted"),
      skipped: total("skipped"),
      bootstrapAdmin: result.bootstrapAdmin,
    });
    return result;
  } catch (error) {
    throw new SqliteMigrationError(
      `KEEL_MIGRATE_FROM_SQLITE: no se copió nada de ${sqlitePath} a Postgres: ${(error as Error).message}`,
      { cause: error },
    );
  } finally {
    sqlite.close();
  }
}
