import { and, eq, inArray, isNull, ne, not, sql } from "drizzle-orm";

import { notify } from "../changes.ts";
import type { Db } from "../db.ts";
import { EnvironmentState } from "../gen/chunk/management/v1/projects_pb.ts";
import { cells, environments } from "../schema.ts";
import { endedUncleanly, holdsProcess } from "./cores.ts";
import { lockPlacement } from "./placement.ts";
import { touchCell } from "./store.ts";

/** Marks cell `cellId` draining, which the reconciler gives a deadline. Returns whether the cell exists. */
export async function markDraining(db: Db, cellId: string): Promise<boolean> {
  const marked = await db
    .update(cells)
    .set({ state: "draining" })
    .where(eq(cells.id, cellId))
    .returning({ id: cells.id });
  return marked.length > 0;
}

/** Gives draining cell `cellId` its deadline, `seconds` from now, unless it has one. */
export async function setDrainDeadline(tx: Db, cellId: string, seconds: number): Promise<void> {
  await tx
    .update(cells)
    .set({ drain_deadline: sql`now() + ${sql.raw(`interval '${seconds} seconds'`)}` })
    .where(and(eq(cells.id, cellId), eq(cells.state, "draining"), isNull(cells.drain_deadline)));
}

/**
 * Takes sleeping cores off cell `cellId`, only those of `only` when given: each that sleeps, isn't being deleted, and
 * whose process there is gone, however long ago the cell reported that, having exited with status 0 if it ran. A core
 * that was killed or failed stays, with its local store, to restart there. Their local stores go with the others, so
 * their next wake is cold. Returns the environments taken off.
 */
export async function unassignSleepers(tx: Db, cellId: string, only?: string[]): Promise<string[]> {
  await lockPlacement(tx);
  const moved = await tx
    .update(environments)
    .set({ cell_id: null, slot_port: null, slot_uid: null })
    .where(
      and(
        eq(environments.cell_id, cellId),
        not(environments.core_running),
        ne(environments.state, EnvironmentState.DELETING),
        only ? inArray(environments.id, only) : undefined,
        not(holdsProcess(sql`${cellId}`, sql`${environments.id}`, true)),
        not(endedUncleanly(sql`${cellId}`, sql`${environments.id}`)),
      ),
    )
    .returning({ id: environments.id });
  if (moved.length === 0) return [];
  await touchCell(tx, cellId);
  for (const { id } of moved) await notify(tx, { kind: "environment", environmentId: id });
  return moved.map(({ id }) => id);
}

/**
 * Stops the awake cores on cell `cellId`, past its drain deadline. Each flushes as it stops and then leaves the cell;
 * its environment, still awake, starts it again elsewhere.
 */
export async function stopAwake(tx: Db, cellId: string): Promise<void> {
  await lockPlacement(tx);
  const stopped = await tx
    .update(environments)
    .set({ core_running: false, core_stop_time: new Date() })
    .where(
      and(
        eq(environments.cell_id, cellId),
        environments.core_running,
        ne(environments.state, EnvironmentState.DELETING),
      ),
    )
    .returning({ id: environments.id });
  if (stopped.length === 0) return;
  await touchCell(tx, cellId);
  for (const { id } of stopped) await notify(tx, { kind: "environment", environmentId: id });
}

/** Deletes draining cell `cellId`'s record once no environment is on it, and returns its machine's name. */
export async function removeCell(tx: Db, cellId: string): Promise<string | undefined> {
  await lockPlacement(tx);
  const [held] = await tx
    .select({ id: environments.id })
    .from(environments)
    .where(eq(environments.cell_id, cellId))
    .limit(1);
  if (held) return undefined;
  const [removed] = await tx
    .delete(cells)
    .where(and(eq(cells.id, cellId), eq(cells.state, "draining")))
    .returning({ machine_name: cells.machine_name });
  return removed?.machine_name;
}
