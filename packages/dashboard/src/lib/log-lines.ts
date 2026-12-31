import { timestampMs } from "@bufbuild/protobuf/wkt";

import { type LogEntry, LogSeverity, LogSource } from "../gen/chunk/management/v1/common_pb.ts";
import { sourceLabels } from "./format.ts";

export const lineId = (entry: LogEntry) => `${entry.instanceId}:${entry.sequence}`;

export const timeOf = (entry: LogEntry) => (entry.time ? timestampMs(entry.time) : 0);

/** What wrote a line: `core`, `gateway`, or a JVM's app. */
export const sourceName = (entry: LogEntry) => entry.appId || sourceLabels[entry.source];

/** A line's source as a filter value, which keeps an app named `core` apart from core. */
export const sourceId = (entry: LogEntry) =>
  entry.source === LogSource.JVM ? `app:${entry.appId}` : sourceLabels[entry.source];

export type MessagePart = { text: string } | { key: string; value: string };

// A value is a word, in which quoted strings may hold spaces.
const field = /(?<=^|\s)([A-Za-z_][\w.-]*)=((?!=)(?:"(?:[^"\\]|\\.)*"|[^\s"]|")+)/g;

/** Splits one line of a message into its text and `key=value` fields, in order. */
export function messageParts(line: string): MessagePart[] {
  const parts: MessagePart[] = [];
  const addText = (value: string) => {
    const text = value.trim();
    if (text) parts.push({ text });
  };
  let end = 0;
  for (const match of line.matchAll(field)) {
    addText(line.slice(end, match.index));
    parts.push({ key: match[1]!, value: match[2]! });
    end = match.index + match[0].length;
  }
  addText(line.slice(end));
  return parts;
}

/** A line, or several alike in a row. */
export interface LineGroup {
  first: LogEntry;
  last: LogEntry;
  count: number;
}

/** A local day's lines. */
export interface Day {
  start: number;
  groups: LineGroup[];
}

/** Repeats further apart than this stay lines of their own, so their times show. */
const repeatGapMs = 10 * 60_000;

/** Splits lines by local day, and collapses those that soon repeat the one before them. */
export function groupLines(entries: LogEntry[]): Day[] {
  const days: Day[] = [];
  let nextDay = -Infinity;
  for (const entry of entries) {
    const time = timeOf(entry);
    let day = days.at(-1);
    if (!day || time < day.start || time >= nextDay) {
      const midnight = new Date(time);
      day = { start: midnight.setHours(0, 0, 0, 0), groups: [] };
      nextDay = midnight.setDate(midnight.getDate() + 1);
      days.push(day);
    }
    const previous = day.groups.at(-1);
    if (
      previous &&
      previous.last.message === entry.message &&
      previous.last.severity === entry.severity &&
      sourceId(previous.last) === sourceId(entry) &&
      time - timeOf(previous.last) <= repeatGapMs
    ) {
      previous.last = entry;
      previous.count++;
    } else {
      day.groups.push({ first: entry, last: entry, count: 1 });
    }
  }
  return days;
}

export interface Bucket {
  start: number;
  errors: number;
  warnings: number;
  other: number;
}

export interface Buckets {
  /** Milliseconds each bucket covers. */
  step: number;
  buckets: Bucket[];
}

const second = 1000;
const minute = 60 * second;
const hour = 60 * minute;
const day = 24 * hour;
const steps = [
  ...[1, 2, 5, 10, 15, 30].map((count) => count * second),
  ...[1, 2, 5, 10, 15, 30].map((count) => count * minute),
  ...[1, 2, 3, 6, 12].map((count) => count * hour),
  ...[1, 2, 7, 14, 30].map((count) => count * day),
];

/** The first and last times of lines, which may arrive slightly out of order. */
export function spanOf(entries: LogEntry[]): { start: number; end: number } | undefined {
  if (entries.length === 0) return undefined;
  let [start, end] = [Infinity, -Infinity];
  for (const entry of entries) {
    const time = timeOf(entry);
    start = Math.min(start, time);
    end = Math.max(end, time);
  }
  return { start, end };
}

/** Counts lines in at most `most` buckets on round local times, over `span` or the minute up to its end if longer. */
export function bucketLines(entries: LogEntry[], span: { start: number; end: number }, most: number): Buckets {
  const from = Math.min(span.start, span.end - minute);
  const offset = new Date(span.end).getTimezoneOffset() * minute;
  const floor = (time: number, step: number) => Math.floor((time - offset) / step) * step + offset;
  const lengthIn = (step: number) => (floor(span.end, step) - floor(from, step)) / step + 1;
  const step =
    steps.find((candidate) => lengthIn(candidate) <= most) ?? Math.ceil((span.end - from) / day / most) * day;
  const start = floor(from, step);
  const buckets = Array.from({ length: lengthIn(step) }, (_, index) => ({
    start: start + index * step,
    errors: 0,
    warnings: 0,
    other: 0,
  }));
  for (const entry of entries) {
    const bucket = buckets[Math.floor((timeOf(entry) - start) / step)];
    if (!bucket) continue;
    if (entry.severity === LogSeverity.ERROR) bucket.errors++;
    else if (entry.severity === LogSeverity.WARN) bucket.warnings++;
    else bucket.other++;
  }
  return { step, buckets };
}
