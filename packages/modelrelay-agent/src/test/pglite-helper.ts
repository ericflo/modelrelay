import type { PGlite } from "@electric-sql/pglite";
import type { PgClientLike, PgPoolLike } from "../postgres-storage.js";

/** Wrap a real PostgreSQL WASM instance (`@electric-sql/pglite`) as a `PgPoolLike`. */
export function pgliteAdapter(db: PGlite, options?: { ownsDb?: boolean }): PgPoolLike {
  const owns = options?.ownsDb ?? true;
  return {
    async query<R extends Record<string, any> = Record<string, any>>(
      sql: string,
      params?: readonly unknown[],
    ) {
      const res = await db.query<R>(sql, params ? [...params] : undefined);
      return { rows: res.rows, rowCount: res.affectedRows ?? res.rows.length };
    },
    async transaction<T>(fn: (client: PgClientLike) => Promise<T>): Promise<T> {
      return db.transaction(async (tx) => {
        const wrapped: PgClientLike = {
          async query<R extends Record<string, any> = Record<string, any>>(
            sql: string,
            params?: readonly unknown[],
          ) {
            const res = await tx.query<R>(sql, params ? [...params] : undefined);
            return { rows: res.rows, rowCount: res.affectedRows ?? res.rows.length };
          },
        };
        return fn(wrapped);
      });
    },
    async close(): Promise<void> {
      if (owns) {
        await db.close();
      }
    },
  };
}
