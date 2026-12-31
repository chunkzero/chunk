import { timestampMs } from "@bufbuild/protobuf/wkt";
import { type Query, useQuery } from "@tanstack/react-query";

import type { MetricSeries } from "../gen/chunk/management/v1/metrics_pb.ts";
import { api } from "./client.ts";

export interface Range {
  id: string;
  label: string;
  seconds: number;
}

export const ranges: readonly Range[] = [
  { id: "1h", label: "Last hour", seconds: 3600 },
  { id: "6h", label: "Last 6 hours", seconds: 6 * 3600 },
  { id: "24h", label: "Last 24 hours", seconds: 86_400 },
  { id: "7d", label: "Last 7 days", seconds: 7 * 86_400 },
  { id: "30d", label: "Last 30 days", seconds: 30 * 86_400 },
];

/** The range a URL names, or the last hour. */
export const rangeOf = (id: string | undefined): Range => ranges.find((range) => range.id === id) ?? ranges[0]!;

export interface Point {
  /** Unix milliseconds. */
  time: number;
  value: number;
  peak: number;
}

export interface Series {
  name: string;
  labels: Record<string, string>;
  points: Point[];
}

export interface Metrics {
  series: Series[];
  /** The span the window covers, and the length each point does, in milliseconds. */
  start: number;
  end: number;
  step: number;
}

function toMetrics(windowSeconds: number, response: { stepSeconds: number; series: MetricSeries[] }): Metrics {
  const end = Date.now();
  return {
    end,
    start: end - windowSeconds * 1000,
    step: response.stepSeconds * 1000,
    series: response.series.map(({ name, labels, points }) => ({
      name,
      labels,
      points: points.map(({ time, value, peak }) => ({ time: time ? timestampMs(time) : 0, value, peak })),
    })),
  };
}

const options = (subject: string, windowSeconds: number) => ({
  // Another range's charts stay until this one's are there, but never another environment's or cell's.
  placeholderData: (
    previous: Metrics | undefined,
    query: Query<Metrics, Error, Metrics, (string | number | string[])[]> | undefined,
  ) => (query?.queryKey[1] === subject ? previous : undefined),
  refetchInterval: windowSeconds <= 6 * 3600 ? 15_000 : 60_000,
});

export function useEnvironmentMetrics(environmentId: string, names: string[], windowSeconds: number) {
  return useQuery({
    queryKey: ["environment-metrics", environmentId, names, windowSeconds],
    queryFn: async () =>
      toMetrics(windowSeconds, await api.metrics.readEnvironmentMetrics({ environmentId, names, windowSeconds })),
    ...options(environmentId, windowSeconds),
  });
}

/** For operators, like the cells themselves. */
export function useCellMetrics(cellId: string, names: string[], windowSeconds: number) {
  return useQuery({
    queryKey: ["cell-metrics", cellId, names, windowSeconds],
    queryFn: async () => toMetrics(windowSeconds, await api.metrics.readCellMetrics({ cellId, names, windowSeconds })),
    ...options(cellId, windowSeconds),
  });
}

/** The points of the metric `name` that has no labels. */
export function pointsOf(metrics: Metrics | undefined, name: string): Point[] {
  return metrics?.series.find((series) => series.name === name)?.points ?? [];
}

/** How long after its last point a metric still counts as current. */
const currentMs = 90_000;

/** A series' value now; undefined once nothing reported it for a while, as when an environment sleeps. */
export function current(points: Point[], metrics: Metrics | undefined): number | undefined {
  const last = points.at(-1);
  if (!last || !metrics || metrics.end - last.time > metrics.step + currentMs) return undefined;
  return last.value;
}

/** Every point's value divided by the other metric's at the same time. */
export function ratio(points: Point[], by: Point[]): Point[] {
  const divisors = new Map(by.map((point) => [point.time, point.value]));
  return points.flatMap((point) => {
    const divisor = divisors.get(point.time);
    return divisor ? [{ time: point.time, value: point.value / divisor, peak: point.peak / divisor }] : [];
  });
}
