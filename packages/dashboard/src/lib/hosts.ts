import type { Metrics } from "./metrics.ts";

export const hostMetrics = [
  "host_phase",
  "host_players",
  "host_sessions",
  "host_tick_rate",
  "host_heap_used_bytes",
  "host_heap_max_bytes",
  "host_cpu_load",
];

/** A JVM as its environment last reported it. A value it has not measured yet is undefined. */
export interface Host {
  id: string;
  app: string;
  deployment: string;
  /** Its lifecycle phase in lower case, such as `online`. */
  phase: string;
  values: Map<string, number>;
}

/** The JVMs in the newest span of `metrics`; one that stopped is in none after it. */
export function hostsOf(metrics: Metrics | undefined): Host[] {
  if (!metrics) return [];
  const phases = metrics.series.filter((series) => series.name === "host_phase");
  const newest = Math.max(...phases.map((series) => series.points.at(-1)?.time ?? 0));
  if (metrics.end - newest > metrics.step + 90_000) return [];
  // A span that began a moment ago may not hold every JVM yet, so the one before counts too.
  const since = newest - metrics.step;
  const hosts = new Map<string, Host & { at: number }>();
  for (const { labels, points } of phases) {
    const at = points.at(-1)?.time ?? 0;
    const id = labels.host ?? "";
    if (at < since || (hosts.get(id)?.at ?? 0) > at) continue;
    hosts.set(id, {
      id,
      app: labels.app ?? "",
      deployment: labels.deployment ?? "",
      phase: labels.phase ?? "",
      values: new Map(),
      at,
    });
  }
  for (const { name, labels, points } of metrics.series) {
    const last = points.at(-1);
    if (name !== "host_phase" && last && last.time >= since) hosts.get(labels.host ?? "")?.values.set(name, last.value);
  }
  return [...hosts.values()].sort((a, b) => a.app.localeCompare(b.app) || a.id.localeCompare(b.id));
}
