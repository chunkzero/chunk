import { timestampFromMs, timestampMs } from "@bufbuild/protobuf/wkt";
import { useEffect, useRef, useState } from "react";

import type { LogEntry, LogSeverity } from "../gen/chunk/management/v1/common_pb.ts";
import { api, errorMessage } from "./client.ts";
import { lineId } from "./log-lines.ts";

const keep = 5000;
/** How many more there may be before the oldest go, so that the list seldom shifts. */
const spare = 500;
/** How far behind the newest line another process's lines may still arrive. */
const overlapMs = 30_000;
/** The most lines the server sends of those already stored. */
const catchUpLimit = 10_000;

interface Loaded {
  /** The environment and severity the lines are for. */
  key: string;
  entries: LogEntry[];
  /** Whether the stored lines are in. */
  loaded: boolean;
  error: string | undefined;
}

export interface LogStream {
  entries: LogEntry[];
  loading: boolean;
  error: string | undefined;
  retry: () => void;
}

/**
 * An environment's latest log lines of at least `minSeverity`, and new ones while `follow` is on. Lines stay when
 * following stops, and following or retrying catches up on what was missed.
 */
export function useLogStream(environmentId: string, minSeverity: LogSeverity, follow: boolean): LogStream {
  const key = `${environmentId} ${minSeverity}`;
  const [state, setState] = useState<Loaded>({ key, entries: [], loaded: false, error: undefined });
  const held = useRef(state);
  const [attempt, setAttempt] = useState(0);

  useEffect(() => {
    const controller = new AbortController();
    const { signal } = controller;
    const update = (change: Partial<Loaded>) => {
      if (signal.aborted) return;
      held.current = { ...held.current, ...change };
      setState(held.current);
    };
    const read = async () => {
      const request = { environmentId, minSeverity };
      if (!held.current.loaded) {
        const stored: LogEntry[] = [];
        for await (const { entries } of api.logs.readLogs(request, { signal })) stored.push(...entries);
        update({ entries: stored, loaded: true });
      }
      if (!follow || signal.aborted) return;
      const newest = held.current.entries.at(-1)?.time;
      const since = newest && { startTime: timestampFromMs(timestampMs(newest) - overlapMs), limit: catchUpLimit };
      const known = new Set(held.current.entries.map(lineId));
      for await (const { entries } of api.logs.readLogs({ ...request, ...since, follow: true }, { signal })) {
        const added = entries.filter((entry) => !known.has(lineId(entry)));
        if (added.length === 0) continue;
        const all = [...held.current.entries, ...added];
        update({ entries: all.length > keep + spare ? all.slice(-keep) : all });
      }
    };
    update(held.current.key === key ? { error: undefined } : { key, entries: [], loaded: false, error: undefined });
    read().catch((caught: unknown) => update({ error: errorMessage(caught) }));
    return () => controller.abort();
  }, [environmentId, minSeverity, key, follow, attempt]);

  const current = state.key === key ? state : { entries: [], loaded: false, error: undefined };
  return {
    entries: current.entries,
    loading: !current.loaded && current.error === undefined,
    error: current.error,
    retry: () => setAttempt((value) => value + 1),
  };
}
