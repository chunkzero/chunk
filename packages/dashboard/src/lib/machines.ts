import type { Cell } from "../gen/chunk/management/v1/cell_pb.ts";
import { type Metrics, type Point, pointsOf, ratio, useCellMetrics } from "./metrics.ts";

const names = [
  "machine_cpus",
  "machine_cpu_busy_seconds_total",
  "machine_memory_used_bytes",
  "machine_memory_total_bytes",
  "machine_disk_used_bytes",
  "machine_disk_total_bytes",
  "core_cpu_seconds_total",
  "core_memory_bytes",
];

/** The use of a cell's whole machine over time; its CPU as a share of all its CPUs. */
export interface MachineUse {
  metrics: Metrics | undefined;
  stale: boolean;
  error: Error | null;
  cpu: Point[];
  memory: Point[];
  memoryTotal: number | undefined;
  disk: Point[];
  diskTotal: number | undefined;
}

export function useMachine(cellId: string, windowSeconds: number): MachineUse {
  const { data: metrics, isPlaceholderData: stale, error } = useCellMetrics(cellId, names, windowSeconds);
  return {
    metrics,
    stale,
    error,
    cpu: ratio(pointsOf(metrics, "machine_cpu_busy_seconds_total"), pointsOf(metrics, "machine_cpus")),
    memory: pointsOf(metrics, "machine_memory_used_bytes"),
    memoryTotal: pointsOf(metrics, "machine_memory_total_bytes").at(-1)?.value,
    disk: pointsOf(metrics, "machine_disk_used_bytes"),
    diskTotal: pointsOf(metrics, "machine_disk_total_bytes").at(-1)?.value,
  };
}

/** Agents report every ten seconds; one silent for longer than this has likely lost its machine or its network. */
const silentMs = 60_000;

export function silentFor(cell: Cell): number | undefined {
  if (!cell.reportTime) return undefined;
  const age = Date.now() - Number(cell.reportTime.seconds) * 1000;
  return age > silentMs ? age : undefined;
}
