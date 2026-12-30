import type { ServiceImpl } from "@connectrpc/connect";
import { eq } from "drizzle-orm";

import type { Deps } from "../deps.ts";
import type { MetricsService } from "../gen/chunk/management/v1/metrics_pb.ts";
import { loadEnvironment } from "../projects/store.ts";
import { callerOf, requireInstallWide } from "../rpc/caller.ts";
import { invalid, notFound, required } from "../rpc/validate.ts";
import { cells } from "../schema.ts";
import { defaultWindowSeconds, maxWindowSeconds, readMetrics } from "./store.ts";

const maxNames = 50;

export function metricsService({ db }: Deps): ServiceImpl<typeof MetricsService> {
  return {
    async readEnvironmentMetrics(request, context) {
      const environment = await loadEnvironment(db, callerOf(context), request.environmentId);
      return readMetrics(db, { environmentId: environment.id }, names(request.names), window(request.windowSeconds));
    },

    async readCellMetrics(request, context) {
      requireInstallWide(callerOf(context));
      const cellId = required(request.cellId, "cell_id");
      const [cell] = await db.select({ id: cells.id }).from(cells).where(eq(cells.id, cellId));
      if (!cell) throw notFound("cell");
      return readMetrics(db, { cellId }, names(request.names), window(request.windowSeconds));
    },
  };
}

function names(requested: string[]): string[] {
  if (requested.length === 0 || requested.length > maxNames) throw invalid(`names must hold 1 to ${maxNames} metrics`);
  return requested;
}

function window(seconds: number): number {
  if (seconds > maxWindowSeconds) throw invalid(`window_seconds must be at most ${maxWindowSeconds}`);
  return seconds || defaultWindowSeconds;
}
