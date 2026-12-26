import { and, eq, inArray, ne, type SQL, sql } from "drizzle-orm";

import { issueEnvironmentToken } from "../auth/tokens.ts";
import { notify } from "../changes.ts";
import { type Keys, newId, randomToken, sha256 } from "../crypto.ts";
import { type Db, fetchRows } from "../db.ts";
import { cellMachineName, cellReserveMib, type MachineOptions } from "../environments/machines.ts";
import { releasable, releasedState } from "../environments/store.ts";
import { CoreState } from "../gen/chunk/management/v1/cell_pb.ts";
import { EnvironmentState } from "../gen/chunk/management/v1/projects_pb.ts";
import { cpusFor } from "../providers/provider.ts";
import { capacityRequests, cells, environments } from "../schema.ts";
import { endedUncleanly, holdsProcess } from "./cores.ts";
import { cellTokenContext, coreTokenContext, touchCell } from "./store.ts";

/** Serializes placements, so two cores never take the same room. */
const placementLock = 0x63656c6c;

/** Takes the placement lock until the transaction ends, so no core is placed, started or moved meanwhile. */
export async function lockPlacement(tx: Db): Promise<void> {
  await tx.execute(sql`select pg_advisory_xact_lock(${placementLock})`);
}

/** Slot uids are this plus the slot's port, so they are unique where ports are. */
const slotUidBase = 100_000;

/** How new cells are made. */
export type CellOptions = Pick<MachineOptions, "image" | "cellsMax" | "cellMemoryMib" | "cellDiskMib">;

export interface PlacementOptions extends CellOptions {
  /** Each core's memory limit. */
  coreMemoryMib: number;
  /** The first slot port on each cell. */
  corePort: number;
  /** Whether a sleeping core may wake on another cell: only with a log store, which it then restores from. */
  movable: boolean;
}

/** An active cell's memory that no awake or still-running core takes. */
export interface Room {
  id: string;
  seq: bigint;
  free_mib: number;
}

/**
 * Picks the cell a waking core of `needMib` runs on: its home cell, which holds its local store, when that has room;
 * otherwise, when it may move, the cell with the least room that still fits it. Undefined when none fits.
 */
export function chooseCell(rooms: Room[], home: string | null, needMib: number, movable: boolean): string | undefined {
  const fits = rooms.filter((room) => room.free_mib >= needMib);
  if (home && fits.some((room) => room.id === home)) return home;
  if (home && !movable) return undefined;
  return fits.toSorted((a, b) => a.free_mib - b.free_mib || Number(a.seq - b.seq))[0]?.id;
}

/**
 * The memory the cores on cell `cell` (a column) take at `coreMib` each, leaving environment `environmentId`'s out:
 * those it should run, and those it still reports running, stopping or backing off that it should not.
 */
export function usedMib(cell: SQL, environmentId: string, coreMib: number): SQL {
  const running = [CoreState.RUNNING, CoreState.STOPPING, CoreState.BACKOFF];
  return sql`${coreMib}::int * (
    select count(*) from environments e
    where e.id <> ${environmentId} and (
      (e.cell_id = ${cell} and e.core_running)
      or exists (
        select 1 from cell_cores r
        where r.cell_id = ${cell} and r.environment_id = e.id
          and (r.state in (${sql.join(running, sql`, `)}) or r.slot_port <> 0)
      )
    )
  )`;
}

/**
 * Each active cell's room for environment `environmentId`'s core, leaving its own out, and that of `alsoCellId` even
 * while it drains.
 */
async function rooms(db: Db, environmentId: string, alsoCellId: string | null, coreMib: number): Promise<Room[]> {
  return fetchRows<Room>(
    db,
    sql`
    select c.id, c.seq, (c.memory_mib - ${usedMib(sql`c.id`, environmentId, coreMib)})::int as free_mib
    from cells c
    where c.state = 'active' or c.id = ${alsoCellId}
    order by c.seq`,
  );
}

/**
 * Assigns environment `environmentId`'s sleeping core a cell to wake on, issuing its token first if it has none: its
 * home cell when that has room, otherwise another with room when it may move, otherwise a new cell when there may be
 * more. A move takes the lowest free slot there. An awake core stays where it is. Returns the cell, undefined when
 * none has room, `stopping` while its process on the cell it would leave is still stopping, and `deleting` for an
 * environment being deleted.
 */
export async function placeCore(
  tx: Db,
  keys: Keys,
  environmentId: string,
  options: PlacementOptions,
): Promise<string | "deleting" | "stopping" | undefined> {
  await lockPlacement(tx);
  const thisEnvironment = eq(environments.id, environmentId);
  const [environment] = await tx
    .select({
      state: environments.state,
      cell_id: environments.cell_id,
      core_running: environments.core_running,
      core_token: environments.core_token,
    })
    .from(environments)
    .where(thisEnvironment)
    .for("update");
  if (!environment || environment.state === EnvironmentState.DELETING) return "deleting";
  if (!environment.core_token) {
    const token = await issueEnvironmentToken(tx, environmentId);
    const sealed = await keys.cipher.seal(new TextEncoder().encode(token), coreTokenContext(environmentId));
    await tx.update(environments).set({ core_token: sealed }).where(thisEnvironment);
  }
  const home = environment.cell_id;
  if (home && environment.core_running) return home;
  const need = options.coreMemoryMib;
  // A core that can't move wakes at home even while its cell drains.
  const pinnedHome = options.movable ? null : home;
  const chosen = chooseCell(await rooms(tx, environmentId, pinnedHome, need), home, need, options.movable);
  // A core leaves its cell only once its process there is gone, so it never runs twice, and its successor restores
  // everything it uploaded.
  if (home && chosen !== home && (await homeHolds(tx, home, environmentId))) return "stopping";
  // One that didn't stop cleanly restarts at home, where its local store has what it never uploaded.
  if (home && chosen !== home && (await endedHome(tx, home, environmentId))) return home;
  const cellId = chosen ?? (home && !options.movable ? undefined : await addCell(tx, keys, need, options));
  if (!cellId || cellId === home) return cellId;
  // A port stays taken while the cell reports a process at it, such as one still stopping after its core left.
  const [slot] = await fetchRows<{ port: number }>(
    tx,
    sql`
    select port from generate_series(${options.corePort}::int, 65535) port
    where not exists (select 1 from environments where cell_id = ${cellId} and slot_port = port)
      and not exists (select 1 from cell_cores where cell_id = ${cellId} and slot_port = port)
    order by port limit 1`,
  );
  if (!slot) return undefined;
  await tx
    .update(environments)
    .set({ cell_id: cellId, slot_port: slot.port, slot_uid: slotUidBase + slot.port })
    .where(thisEnvironment);
  await touchCell(tx, home);
  await touchCell(tx, cellId);
  return cellId;
}

async function endedHome(tx: Db, home: string, environmentId: string): Promise<boolean> {
  const [row] = await fetchRows<{ ended: boolean }>(
    tx,
    sql`select ${endedUncleanly(sql`${home}`, sql`${environmentId}`)} as ended`,
  );
  return row?.ended ?? false;
}

async function homeHolds(tx: Db, home: string, environmentId: string): Promise<boolean> {
  const [row] = await fetchRows<{ holds: boolean }>(
    tx,
    sql`select ${holdsProcess(sql`${home}`, sql`${environmentId}`)} as holds`,
  );
  return row?.holds ?? false;
}

/**
 * Records a new cell on `options.image` with room for `needMib` and its agent's token, unless there are as many active
 * cells as there may be. Returns its ID.
 */
export async function addCell(tx: Db, keys: Keys, needMib: number, options: CellOptions) {
  const memory = options.cellMemoryMib - cellReserveMib;
  if (needMib > memory) return undefined;
  const [count] = await fetchRows<{ cells: number }>(
    tx,
    sql`select count(*)::int as cells from cells where state = 'active'`,
  );
  if ((count?.cells ?? 0) >= options.cellsMax) return undefined;
  const [next] = await fetchRows<{ seq: bigint; install: string }>(
    tx,
    sql`select nextval(pg_get_serial_sequence('cells', 'seq')) as seq, (select id from installation) as install`,
  );
  if (!next) throw new Error("no cell sequence");
  const id = newId("cell");
  const token = `chunk_${randomToken()}`;
  await tx.insert(cells).values({
    seq: BigInt(next.seq),
    id,
    machine_name: cellMachineName(next.install, BigInt(next.seq)),
    memory_mib: memory,
    cpus: cpusFor(options.cellMemoryMib),
    disk_mib: options.cellDiskMib,
    image: options.image,
    token: await keys.cipher.seal(new TextEncoder().encode(token), cellTokenContext(id)),
    token_hash: sha256(token),
  });
  return id;
}

/**
 * Runs environment `environmentId`'s core on cell `cellId`, its cell, once that still has room for its `coreMib`. A core that
 * wasn't running starts as a new process under a new start, which replaces any process its cell still runs, so the lease
 * `lease` of the one before is closed to further reports and its serving dropped, its capacity is released, and the
 * environment is starting until the new core reports that it serves. Returns whether the core runs.
 */
export async function startCore(
  tx: Db,
  environmentId: string,
  cellId: string,
  lease: bigint,
  coreMib: number,
): Promise<boolean> {
  await lockPlacement(tx);
  const thisEnvironment = eq(environments.id, environmentId);
  const [environment] = await tx
    .select({
      state: environments.state,
      cell_id: environments.cell_id,
      core_running: environments.core_running,
      owner_instance_id: environments.owner_instance_id,
    })
    .from(environments)
    .where(thisEnvironment)
    .for("update");
  if (!environment || environment.state === EnvironmentState.DELETING || environment.cell_id !== cellId) return false;
  if (environment.core_running) return true;
  const room = (await rooms(tx, environmentId, cellId, coreMib)).find((room) => room.id === cellId);
  if (!room || room.free_mib < coreMib) return false;
  await tx
    .update(environments)
    .set({ core_running: true, core_start: sql`${environments.core_start} + 1` })
    .where(thisEnvironment);
  await closeLease(tx, environmentId, lease);
  // The stopped core's JVM machines can't join its successor, which would release them once it attaches.
  if (environment.owner_instance_id) {
    await tx
      .update(capacityRequests)
      .set({ state: releasedState })
      .where(
        and(
          eq(capacityRequests.environment_id, environmentId),
          eq(capacityRequests.owner_instance_id, environment.owner_instance_id),
          inArray(capacityRequests.state, releasable),
        ),
      );
  }
  await touchCell(tx, cellId);
  return true;
}

/** A report sequence no report exceeds, which closes a lease to further reports. */
const closedSequence = 2n ** 63n - 1n;

/**
 * Closes lease `lease` to further reports, since its core stopped: it serves no one, and its successor attaches under a
 * new lease. The environment is starting from here, so the successor's first report that it serves runs it.
 */
export async function closeLease(tx: Db, environmentId: string, lease: bigint): Promise<void> {
  const closed = await tx
    .update(environments)
    .set({
      serving: false,
      ready_to_suspend: false,
      report_sequence: closedSequence,
      state: sql`case
        when state in (${EnvironmentState.PENDING}, ${EnvironmentState.SUSPENDED}) then ${EnvironmentState.STARTING}::smallint
        else state
      end`,
    })
    .where(
      and(
        eq(environments.id, environmentId),
        eq(environments.lease, lease),
        ne(environments.report_sequence, closedSequence),
      ),
    )
    .returning({ id: environments.id });
  if (closed.length > 0) await notify(tx, { kind: "environment", environmentId });
}
