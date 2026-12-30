import type { Db } from "../db.ts";
import { pruneMetrics } from "./store.ts";

const intervalMs = 10 * 60_000;

/** Prunes metric history every ten minutes. Several processes may, as deleting twice changes nothing. */
export function startPruner(db: Db) {
  let running = Promise.resolve();
  const prune = () => {
    running = running
      .then(() => pruneMetrics(db))
      .catch((error: unknown) => console.error("pruning metrics failed:", error));
  };
  const timer = setInterval(prune, intervalMs);
  return {
    async stop() {
      clearInterval(timer);
      await running;
    },
  };
}
