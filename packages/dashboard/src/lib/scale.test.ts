import { expect, test } from "vitest";

import { runs, timeTicks, valueTicks } from "./scale.ts";

test("value ticks are round and reach the highest value", () => {
  expect(valueTicks(73, 10)).toEqual([0, 20, 40, 60, 80]);
  expect(valueTicks(20, 10)).toEqual([0, 5, 10, 15, 20]);
  expect(valueTicks(0, 10)).toEqual([0, 1]);
  const mib = 1024 ** 2;
  expect(valueTicks(900 * mib, 1024)).toEqual([0, 256 * mib, 512 * mib, 768 * mib, 1024 * mib]);
});

test("time ticks fall on round times within the window", () => {
  const start = new Date(2026, 0, 5, 9, 7).getTime();
  const ticks = timeTicks(start, start + 3_600_000, 6);
  expect(ticks.map((tick) => new Date(tick).getMinutes())).toEqual([10, 20, 30, 40, 50, 0]);
});

test("a line breaks where nothing was reported", () => {
  const points = [0, 30, 60, 200, 230].map((time) => ({ time }));
  expect(runs(points, 60).map((run) => run.length)).toEqual([3, 2]);
});
