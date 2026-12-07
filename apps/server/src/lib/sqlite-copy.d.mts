import type { DatabaseSync } from "node:sqlite";

export type CopyQuery = (sql: string, params?: unknown[]) => Promise<{ rows: Record<string, unknown>[] }>;

export interface TableCopy {
  table: string;
  read: number;
  inserted: number;
  skipped: number;
}

export declare function copySqliteToPostgres(options: {
  sqlite: DatabaseSync;
  query: CopyQuery;
  force?: boolean;
}): Promise<{ table: string; rows: number }[]>;

export declare function copyMissingSqliteRows(options: {
  sqlite: DatabaseSync;
  query: CopyQuery;
}): Promise<{ tables: TableCopy[]; bootstrapAdmin: "adopted" | "kept" | "absent" }>;
