import { create } from "@bufbuild/protobuf";
import { timestampFromDate } from "@bufbuild/protobuf/wkt";
import { expect, test } from "vitest";

import { LogEntrySchema, LogSeverity, LogSource } from "../gen/chunk/management/v1/common_pb.ts";
import { bucketLines, groupLines, messageParts, spanOf } from "./log-lines.ts";

let sequence = 0n;
const line = (time: Date, message: string, severity = LogSeverity.INFO, appId = "") =>
  create(LogEntrySchema, {
    time: timestampFromDate(time),
    message,
    severity,
    source: appId ? LogSource.JVM : LogSource.CORE,
    appId,
    instanceId: "one",
    sequence: ++sequence,
  });
const at = (hour: number, minute = 0, second = 0) => new Date(2026, 11, 29, hour, minute, second);

test("fields stand apart from a message's text", () => {
  expect(messageParts('player joined name=Mossback claim=4f2a error="connect \\"home\\" timeout"')).toEqual([
    { text: "player joined" },
    { key: "name", value: "Mossback" },
    { key: "claim", value: "4f2a" },
    { key: "error", value: '"connect \\"home\\" timeout"' },
  ]);
  expect(messageParts("Loaded island owner=Wrenly chunks=49 in 118 ms")).toEqual([
    { text: "Loaded island" },
    { key: "owner", value: "Wrenly" },
    { key: "chunks", value: "49" },
    { text: "in 118 ms" },
  ]);
  expect(messageParts('wake failed host=Some("lobby 3") reason="cut o')).toEqual([
    { text: "wake failed" },
    { key: "host", value: 'Some("lobby 3")' },
    { key: "reason", value: '"cut' },
    { text: "o" },
  ]);
});

test("text that only resembles fields stays text", () => {
  const plain = "Expected a == b at https://example.com/?page=2 = 4";
  expect(messageParts(plain)).toEqual([{ text: plain }]);
});

test("repeats soon after collapse within one source and day", () => {
  const behind = "Can't keep up! Running 1240 ms or 24 ticks behind";
  const days = groupLines([
    line(at(22), behind, LogSeverity.WARN, "islands"),
    line(at(22, 55), behind, LogSeverity.WARN, "islands"),
    line(at(23), behind, LogSeverity.WARN, "islands"),
    line(at(23, 1), behind, LogSeverity.WARN, "lobby"),
    line(at(23, 59), behind, LogSeverity.WARN, "lobby"),
    line(at(24), behind, LogSeverity.WARN, "lobby"),
  ]);
  expect(days.map((day) => [day.start, day.groups.map(({ count }) => count)])).toEqual([
    [at(0).getTime(), [1, 2, 1, 1]],
    [at(24).getTime(), [1]],
  ]);
});

test("buckets fall on round times and count by severity", () => {
  const entries = [
    line(at(9, 7), "ready"),
    line(at(9, 9), "slow", LogSeverity.WARN),
    line(at(9, 48), "failed", LogSeverity.ERROR),
    line(at(10, 2), "query", LogSeverity.DEBUG),
  ];
  const { step, buckets } = bucketLines(entries, spanOf(entries)!, 12);
  expect(step).toBe(5 * 60_000);
  expect(buckets[0]).toEqual({ start: at(9, 5).getTime(), errors: 0, warnings: 1, other: 1 });
  expect(buckets.find((bucket) => bucket.errors)?.start).toBe(at(9, 45).getTime());
  expect(buckets.at(-1)).toEqual({ start: at(10).getTime(), errors: 0, warnings: 0, other: 1 });
});

test("lines of one instant still get a minute of buckets", () => {
  const entries = [line(at(9), "ready"), line(at(9), "listening")];
  const { buckets } = bucketLines(entries, spanOf(entries)!, 100);
  expect(buckets).toHaveLength(61);
  expect(buckets.at(-1)?.other).toBe(2);
});
