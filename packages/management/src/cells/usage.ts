import type { ReportCoresRequest } from "../gen/chunk/management/v1/cell_pb.ts";
import type { Sample } from "../metrics/store.ts";

/** The metrics a cell's report holds: its machine's use, and each core's with a process, by environment. */
export function usageSamples({ instanceId, machine, cores }: ReportCoresRequest): Sample[] {
  const time = new Date().toISOString();
  const sample = (name: string, value: number, labels: Record<string, string> = {}): Sample => ({
    instance_id: instanceId,
    name,
    labels,
    time,
    value,
  });
  const samples: Sample[] = [];
  if (machine) {
    samples.push(
      sample("machine_cpus", machine.cpus),
      sample("machine_cpu_busy_seconds_total", Number(machine.cpuBusyMicros) / 1e6),
      sample("machine_memory_total_bytes", Number(machine.memoryTotalBytes)),
      sample("machine_memory_used_bytes", Number(machine.memoryTotalBytes - machine.memoryAvailableBytes)),
      sample("machine_disk_total_bytes", Number(machine.diskTotalBytes)),
      sample("machine_disk_used_bytes", Number(machine.diskTotalBytes - machine.diskAvailableBytes)),
    );
  }
  for (const core of cores) {
    if (core.slotPort === 0) continue;
    const labels = { environment_id: core.environmentId };
    samples.push(
      sample("core_cpu_seconds_total", Number(core.cpuMicros) / 1e6, labels),
      sample("core_memory_bytes", Number(core.residentBytes), labels),
    );
  }
  return samples;
}
