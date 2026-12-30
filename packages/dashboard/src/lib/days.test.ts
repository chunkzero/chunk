import { expect, test } from "vitest";

import { groupByDay } from "./days.ts";

test("items group by local day, named relative to now", () => {
  const now = new Date(2027, 0, 1, 0, 30);
  const times = [
    new Date(2027, 0, 1, 0, 10),
    new Date(2026, 11, 31, 23, 50),
    new Date(2026, 11, 31, 0, 0),
    new Date(2026, 11, 30, 23, 59),
  ];
  const groups = groupByDay(times, (time) => time, now);
  expect(groups.map(({ label, items }) => [label, items.length])).toEqual([
    ["Today", 1],
    ["Yesterday", 2],
    ["December 30, 2026", 1],
  ]);
});

test("days of this year leave the year out", () => {
  const now = new Date(2026, 11, 29, 12);
  expect(groupByDay([new Date(2026, 11, 22, 7)], (time) => time, now)[0]?.label).toBe("Tuesday, December 22");
});
