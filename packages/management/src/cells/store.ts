import { eq, sql } from "drizzle-orm";

import { notify } from "../changes.ts";
import type { Db } from "../db.ts";
import { cells } from "../schema.ts";

/** Binds a sealed cell token to its cell. */
export function cellTokenContext(cellId: string): string {
  return `cell-token/${cellId}`;
}

/** Binds a sealed core token to its environment. */
export function coreTokenContext(environmentId: string): string {
  return `core-token/${environmentId}`;
}

/** Advances the cell's desired revision, so its agent receives the new set. */
export async function touchCell(db: Db, cellId: string | null): Promise<void> {
  if (!cellId) return;
  await db
    .update(cells)
    .set({ revision: sql`${cells.revision} + 1` })
    .where(eq(cells.id, cellId));
  await notify(db, { kind: "cell", cellId });
}
