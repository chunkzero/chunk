import { expect, test } from "vitest";

import { hostsOf } from "./hosts.ts";
import type { Series } from "./metrics.ts";

const step = 30_000;
const end = 10 * step;
const series = (name: string, host: string, at: number, value: number, phase?: string): Series => ({
  name,
  labels: { host, app: "lobby", deployment: "dep", ...(phase !== undefined && { phase }) },
  points: [{ time: at, value, peak: value }],
});

test("hosts take their latest phase and values, and stopped ones are left out", () => {
  const metrics = {
    start: 0,
    end,
    step,
    series: [
      series("host_phase", "a", 9 * step, 1, "online"),
      series("host_phase", "a", 8 * step, 1, "starting"),
      series("host_players", "a", 9 * step, 12),
      series("host_phase", "stopped", 3 * step, 1, "online"),
      series("host_players", "stopped", 3 * step, 5),
    ],
  };
  const hosts = hostsOf(metrics);
  expect(hosts.map(({ id, phase }) => [id, phase])).toEqual([["a", "online"]]);
  expect(hosts[0]?.values.get("host_players")).toBe(12);
  expect(hostsOf({ ...metrics, end: end + 600_000 })).toEqual([]);
});
