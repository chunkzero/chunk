import { sql } from "drizzle-orm";

import type { Database, Db } from "./db.ts";

const channel = "chunk_management_changes";

/** What changed: an environment's desired state, status or routes, its stored logs, or a cell's desired cores. */
export type Change = { kind: "environment" | "logs"; environmentId: string } | { kind: "cell"; cellId: string };

/** Wakes streams when data they serve changes. */
export interface Changes {
  /** Starts collecting matching changes; subscribe before reading, so nothing between the two is missed. */
  subscribe(matches: (change: Change) => boolean): Subscription;
}

export interface Subscription {
  /** Resolves once a matching change arrived since the last call, after `timeoutMs`, or when `signal` aborts. */
  next(timeoutMs: number, signal: AbortSignal): Promise<void>;
  close(): void;
}

/** Announces a change. Inside a transaction, Postgres delivers it only when the transaction commits. */
export async function notify(db: Db, change: Change): Promise<void> {
  const id = change.kind === "cell" ? change.cellId : change.environmentId;
  await db.execute(sql`select pg_notify(${channel}, ${`${change.kind}:${id}`})`);
}

/** Listens for changes from every process sharing the database, on a connection Bun.SQL keeps for listening. */
export async function listenForChanges(db: Database): Promise<Changes> {
  const subscribers = new Set<{ matches: (change: Change) => boolean; signal: () => void }>();
  await db.$client.listen(channel, (payload) => {
    const [kind, id = ""] = payload.split(":");
    let change: Change;
    if (kind === "environment" || kind === "logs") change = { kind, environmentId: id };
    else if (kind === "cell") change = { kind, cellId: id };
    else return;
    for (const subscriber of subscribers) {
      if (subscriber.matches(change)) subscriber.signal();
    }
  });
  return {
    subscribe(matches) {
      let pending = false;
      let wake: (() => void) | undefined;
      const subscriber = {
        matches,
        signal() {
          pending = true;
          wake?.();
        },
      };
      subscribers.add(subscriber);
      return {
        async next(timeoutMs, signal) {
          if (!pending && !signal.aborted) {
            await new Promise<void>((resolve) => {
              const done = () => {
                clearTimeout(timer);
                signal.removeEventListener("abort", done);
                resolve();
              };
              const timer = setTimeout(done, timeoutMs);
              signal.addEventListener("abort", done);
              wake = done;
            });
          }
          wake = undefined;
          pending = false;
        },
        close() {
          subscribers.delete(subscriber);
        },
      };
    },
  };
}
