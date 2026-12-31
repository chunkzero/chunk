import { sql } from "drizzle-orm";

import { type Db, fetchRows } from "../db.ts";
import { CoreState } from "../gen/chunk/management/v1/cell_pb.ts";
import { EnvironmentState } from "../gen/chunk/management/v1/projects_pb.ts";
import { markDraining, removeCell, setDrainDeadline, stopAwake, unassignSleepers } from "./drain.ts";
import type { CellRun } from "./machine.ts";
import { addCell, lockPlacement, usedMib } from "./placement.ts";
import { type CellLoad, chooseDrain, chooseEvictions, needsCell, type Sleeper } from "./scaling.ts";

interface CellRow extends CellLoad {
  state: "active" | "draining";
  image: string;
  machine_name: string;
  disk_mib: number;
  drain_deadline: Date | null;
  report_time: Date | null;
  create_time: Date;
  /** Processes the agent reports running or stopping. */
  processes: number;
  disk_bytes: number;
}

async function loadCells(db: Db, coreMib: number): Promise<CellRow[]> {
  return fetchRows<CellRow>(
    db,
    sql`
    select c.id, c.seq, c.state, c.image, c.machine_name, c.memory_mib, c.disk_mib, c.drain_deadline, c.report_time,
      c.create_time,
      (c.memory_mib - ${usedMib(sql`c.id`, "", coreMib)})::int as free_mib,
      (select count(*) from environments e where e.cell_id = c.id)::int as cores,
      (select count(*) from cell_cores r where r.cell_id = c.id
        and (r.slot_port <> 0 or r.state in (${CoreState.RUNNING}, ${CoreState.STOPPING})))::int as processes,
      (select coalesce(sum(r.disk_bytes), 0) from cell_cores r where r.cell_id = c.id)::float8 as disk_bytes
    from cells c
    order by c.seq`,
  );
}

/** Whether any core has run, which headroom keeps room for. */
async function hasCores(db: Db): Promise<boolean> {
  const [row] = await fetchRows<{ found: boolean }>(
    db,
    sql`
    select exists (
      select 1 from environments where core_token is not null and state <> ${EnvironmentState.DELETING}
    ) as found`,
  );
  return row?.found ?? false;
}

/**
 * Scales and drains the cells, one step each pass:
 * 1. With a log store, drains the emptiest of several idle cells while the rest keep their headroom and, where the
 *    provider can't replace a machine, active cells on another image than the configured one.
 * 2. Moves cores off draining cells: sleepers at once, awake cores at their next sleep, and at the deadline stops
 *    those still awake, which their environments start again elsewhere. Without a log store nothing moves.
 * 3. Destroys draining cells that no environment is on, once their agent reports no processes. A core that ended
 *    other than by exiting with status 0 stays on its cell, which restarts it, until it next sleeps cleanly.
 * 4. With a log store, evicts sleepers' local stores from cells whose disk is nearly full, least recently used first.
 * 5. Records a new cell when the active cells lack headroom, which the next pass creates.
 */
export async function tendCells(run: CellRun): Promise<void> {
  const { deps, options, fenced } = run;
  const movable = deps.logStore !== undefined;
  const percent = options.cellHeadroomPercent;
  const coreMib = deps.coreLimits.memoryMib;
  const needMib = (await hasCores(deps.db)) ? coreMib : 0;

  let loaded = await loadCells(deps.db, coreMib);
  const active = () => loaded.filter((cell) => cell.state === "active");
  const drains = movable && !options.provider.replace;
  const outdated = drains ? active().filter((cell) => cell.image !== options.image) : [];
  for (const cell of outdated) await fenced((tx) => markDraining(tx, cell.id));
  if (outdated.length > 0) loaded = await loadCells(deps.db, coreMib);
  const idle = chooseDrain(active(), needMib, percent, movable);
  if (idle) await fenced((tx) => markDraining(tx, idle));
  loaded = await loadCells(deps.db, coreMib);

  for (const cell of loaded.filter((cell) => cell.state === "draining")) {
    await fenced((tx) => setDrainDeadline(tx, cell.id, options.cellDrainSeconds));
    if (movable) {
      if (cell.drain_deadline && cell.drain_deadline.getTime() <= Date.now()) {
        await fenced((tx) => stopAwake(tx, cell.id));
      }
      const moved = await fenced((tx) => unassignSleepers(tx, cell.id));
      if (moved.length < cell.cores) continue;
    } else if (cell.cores > 0) {
      continue;
    }
    if (cell.processes > 0) continue;
    const name = await fenced((tx) => removeCell(tx, cell.id));
    // A machine whose removal fails is untracked from here, so the sweep removes it.
    if (name) await options.provider.destroy(name);
  }

  if (movable) {
    for (const cell of active()) {
      const evicted = chooseEvictions(await sleepers(deps.db, cell.id), cell.disk_bytes, cell.disk_mib * 1024 * 1024);
      if (evicted.length === 0) continue;
      await fenced((tx) => unassignSleepers(tx, cell.id, evicted));
    }
  }

  await fenced(async (tx) => {
    await lockPlacement(tx);
    const current = (await loadCells(tx, coreMib)).filter((cell) => cell.state === "active");
    if (needsCell(current, needMib, percent)) await addCell(tx, deps.keys, needMib, options);
  });
}

/** Cell `cellId`'s sleeping cores, with the size of their local stores as last reported. */
async function sleepers(db: Db, cellId: string): Promise<Sleeper[]> {
  return fetchRows<Sleeper>(
    db,
    sql`
    select e.id as environment_id, r.disk_bytes::float8 as disk_bytes, e.core_stop_time as stop_time
    from environments e join cell_cores r on r.cell_id = e.cell_id and r.environment_id = e.id
    where e.cell_id = ${cellId} and not e.core_running and e.state <> ${EnvironmentState.DELETING}`,
  );
}
