import { and, eq } from "drizzle-orm";

import type { Db } from "../db.ts";
import type { CoreState } from "../gen/chunk/management/v1/cell_pb.ts";
import { cellCores, cells } from "../schema.ts";

/** The state cell `cellId` last reported environment `environmentId`'s core in, undefined when it reported none. */
export async function reportedCore(db: Db, cellId: string, environmentId: string): Promise<CoreState | undefined> {
  const [core] = await db
    .select({ state: cellCores.state })
    .from(cellCores)
    .where(and(eq(cellCores.cell_id, cellId), eq(cellCores.environment_id, environmentId)));
  return core?.state;
}

/**
 * Whether cell `cellId` no longer holds environment `environmentId`'s core, which its desired cores leave out: its agent
 * reported the latest of them, and no core for the environment. A cell whose agent never attached ran nothing.
 */
export async function coreRemoved(db: Db, cellId: string, environmentId: string): Promise<boolean> {
  const [cell] = await db
    .select({ revision: cells.revision, reported: cells.reported_revision, instance_id: cells.instance_id })
    .from(cells)
    .where(eq(cells.id, cellId));
  if (!cell || !cell.instance_id) return true;
  return cell.reported >= cell.revision && (await reportedCore(db, cellId, environmentId)) === undefined;
}
