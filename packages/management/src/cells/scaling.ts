/** An active cell as scaling sees it. */
export interface CellLoad {
  id: string;
  seq: bigint;
  memory_mib: number;
  /** Its memory less the limits of the cores it runs or should run. */
  free_mib: number;
  /** Environments assigned to it, awake or asleep. */
  cores: number;
}

/** The free memory active cells of `fleetMib` keep: room for the largest core, plus `percent` of their memory. */
export function headroomMib(largestMib: number, fleetMib: number, percent: number): number {
  return largestMib + Math.ceil((fleetMib * percent) / 100);
}

/** Whether the active cells `cells` lack headroom for cores of up to `largestMib`. */
export function needsCell(cells: CellLoad[], largestMib: number, percent: number): boolean {
  const free = cells.reduce((sum, cell) => sum + cell.free_mib, 0);
  const fleet = cells.reduce((sum, cell) => sum + cell.memory_mib, 0);
  return free < headroomMib(largestMib, fleet, percent);
}

/**
 * The active cell to drain to scale down: the emptiest of the idle cells, those running no core, while another idle
 * one stays and the rest keep their headroom without it. Without a log store (`movable` false) cores can't leave, so
 * only a cell holding none may drain.
 */
export function chooseDrain(
  cells: CellLoad[],
  largestMib: number,
  percent: number,
  movable: boolean,
): string | undefined {
  const idle = cells.filter((cell) => cell.free_mib === cell.memory_mib);
  if (idle.length < 2) return undefined;
  const [emptiest] = idle
    .filter((cell) => movable || cell.cores === 0)
    .toSorted((a, b) => a.cores - b.cores || Number(b.seq - a.seq));
  if (!emptiest) return undefined;
  const rest = cells.filter((cell) => cell.id !== emptiest.id);
  return needsCell(rest, largestMib, percent) ? undefined : emptiest.id;
}

/** A sleeping core's local store on a cell. */
export interface Sleeper {
  environment_id: string;
  disk_bytes: number;
  /** When it last stopped; unknown counts as longest ago. */
  stop_time: Date | null;
}

/** The share of a cell's disk its cores' directories may fill before sleepers' local stores are evicted. */
const evictAbove = 0.9;

/**
 * The sleepers whose local stores to evict from a cell whose cores' directories take `usedBytes` of `diskBytes`: none
 * while within 90% of it, otherwise those least recently stopped first until back within it.
 */
export function chooseEvictions(sleepers: Sleeper[], usedBytes: number, diskBytes: number): string[] {
  const limit = diskBytes * evictAbove;
  const evicted: string[] = [];
  let used = usedBytes;
  const oldestFirst = sleepers
    .filter((sleeper) => sleeper.disk_bytes > 0)
    .toSorted((a, b) => (a.stop_time?.getTime() ?? 0) - (b.stop_time?.getTime() ?? 0));
  for (const sleeper of oldestFirst) {
    if (used <= limit) break;
    evicted.push(sleeper.environment_id);
    used -= sleeper.disk_bytes;
  }
  return evicted;
}
