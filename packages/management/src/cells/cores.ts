import { and, eq, type SQL, sql } from "drizzle-orm";

import type { Db } from "../db.ts";
import { CoreState } from "../gen/chunk/management/v1/cell_pb.ts";
import { cellCores, cells } from "../schema.ts";

/** How long a cell's agent, which reports every 10 seconds, may go unheard before nothing waits on it. */
export const silentAfterMs = 60_000;

/** Whether cell `cell`'s agent went unheard so long that it may be dead or cut off, which nothing waits on. */
export function isSilent(cell: { report_time: Date | null; create_time: Date }, now = Date.now()): boolean {
  return now - (cell.report_time ?? cell.create_time).getTime() > silentAfterMs;
}

/**
 * Whether cell `cell` (a column or value) still reports a process for environment `environment`'s core, running or
 * stopping. Unless `anyAge`, the report must also be recent enough to be believed.
 */
export function holdsProcess(cell: SQL, environment: SQL, anyAge = false): SQL {
  const fresh = anyAge
    ? sql``
    : sql`and coalesce(c.report_time, c.create_time) > now() - ${sql.raw(`interval '${silentAfterMs / 1000} seconds'`)}`;
  return sql`exists (
    select 1 from cell_cores r join cells c on c.id = r.cell_id
    where r.cell_id = ${cell} and r.environment_id = ${environment}
      and (r.slot_port <> 0 or r.state in (${CoreState.RUNNING}, ${CoreState.STOPPING}))
      ${fresh}
  )`;
}

/**
 * Whether cell `cell` (a column or value) reports environment `environment`'s core's latest process as ended other than
 * by exiting with status 0, such as killed or crashed while flushing. Its local store may hold commits that never
 * reached the log store.
 */
export function endedUncleanly(cell: SQL, environment: SQL): SQL {
  return sql`exists (
    select 1 from cell_cores r
    where r.cell_id = ${cell} and r.environment_id = ${environment}
      and r.exit_time is not null and r.exit_code is distinct from 0
  )`;
}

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
 * reported the latest of them, and no core for the environment. A cell whose agent never attached ran nothing, and one
 * gone silent is not waited on.
 */
export async function coreRemoved(db: Db, cellId: string, environmentId: string): Promise<boolean> {
  const [cell] = await db
    .select({
      revision: cells.revision,
      reported: cells.reported_revision,
      instance_id: cells.instance_id,
      report_time: cells.report_time,
      create_time: cells.create_time,
    })
    .from(cells)
    .where(eq(cells.id, cellId));
  if (!cell || !cell.instance_id || isSilent(cell)) return true;
  return cell.reported >= cell.revision && (await reportedCore(db, cellId, environmentId)) === undefined;
}
