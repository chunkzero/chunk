import { isIP } from "node:net";

import { timestampDate } from "@bufbuild/protobuf/wkt";
import type { ServiceImpl } from "@connectrpc/connect";
import { and, eq, inArray } from "drizzle-orm";

import { notify } from "../changes.ts";
import type { Deps } from "../deps.ts";
import { releasable, releasedState } from "../environments/store.ts";
import type { CellService } from "../gen/chunk/management/v1/cell_pb.ts";
import { recordSamples } from "../metrics/store.ts";
import { cellOf } from "../rpc/caller.ts";
import { endIfShuttingDown, invalid, notFound, streamSignal } from "../rpc/validate.ts";
import { capacityRequests, cellCores, cells, environments } from "../schema.ts";
import { desiredCores } from "./desired.ts";
import { usageSamples } from "./usage.ts";

const keepaliveMs = 30_000;
const maxCores = 10_000;

/**
 * Serves cells' agents. Each attach records the agent's run and the address its cores listen at, and streams the cell's
 * desired cores. Reports from that run replace what the cell last reported, which placement counts and the reconciler
 * waits on; a report from any other run is dropped.
 */
export function cellService(deps: Deps): Partial<ServiceImpl<typeof CellService>> {
  const { db, changes, shutdown } = deps;
  return {
    async *attach(request, context) {
      const cellId = cellOf(context);
      if (!request.instanceId || request.instanceId.length > 128) {
        throw invalid("instance_id must be set, and at most 128 characters");
      }
      if (isIP(request.privateAddress) === 0) throw invalid("private_address must be an IP address");
      const subscription = changes.subscribe((change) => change.kind === "cell" && change.cellId === cellId);
      try {
        await db.transaction(async (tx) => {
          const [cell] = await tx
            .select({ address: cells.address })
            .from(cells)
            .where(eq(cells.id, cellId))
            .for("update");
          if (!cell) throw notFound("cell");
          await tx
            .update(cells)
            .set({
              instance_id: request.instanceId,
              version: request.version,
              address: request.privateAddress,
              enforcement: request.enforcement,
            })
            .where(eq(cells.id, cellId));
          // Routes and new JVM machines reach cores at the cell's address.
          if (cell.address === request.privateAddress) return;
          const hosted = await tx
            .select({ id: environments.id })
            .from(environments)
            .where(eq(environments.cell_id, cellId));
          const ids = hosted.map(({ id }) => id);
          // Running JVMs know only the address before, so their cores can't take them over.
          if (cell.address && ids.length > 0) {
            await tx
              .update(capacityRequests)
              .set({ state: releasedState })
              .where(and(inArray(capacityRequests.environment_id, ids), inArray(capacityRequests.state, releasable)));
          }
          for (const id of ids) await notify(tx, { kind: "environment", environmentId: id });
        });
        let sentRevision: bigint | undefined;
        let sentAt = 0;
        const signal = streamSignal(context.signal, shutdown);
        while (!signal.aborted) {
          const message = await desiredCores(deps, cellId);
          if (!message) throw notFound("cell");
          if (message.revision !== sentRevision || Date.now() - sentAt >= keepaliveMs) {
            yield message;
            sentRevision = message.revision;
            sentAt = Date.now();
          }
          await subscription.next(keepaliveMs - (Date.now() - sentAt), signal);
        }
        endIfShuttingDown(shutdown);
      } finally {
        subscription.close();
      }
    },

    async reportCores(request, context) {
      const cellId = cellOf(context);
      if (request.cores.length > maxCores) throw invalid(`at most ${maxCores} cores are allowed`);
      const reported = new Map(
        request.cores.map((core) => {
          if (!core.environmentId || core.environmentId.length > 128) {
            throw invalid("cores[].environment_id must be set, and at most 128 characters");
          }
          return [
            core.environmentId,
            {
              cell_id: cellId,
              environment_id: core.environmentId,
              state: core.state,
              failures: core.failures,
              resident_bytes: core.residentBytes,
              cpu_micros: core.cpuMicros,
              disk_bytes: core.diskBytes,
              upload_lag_bytes: core.uploadLagBytes,
              message: core.message,
              exit_reason: core.lastExit?.reason ?? 0,
              exit_code: core.lastExit?.code ?? null,
              exit_time: core.lastExit?.time ? timestampDate(core.lastExit.time) : null,
              slot_port: core.slotPort,
            },
          ];
        }),
      );
      const accepted = await db.transaction(async (tx) => {
        const [cell] = await tx
          .select({ instance_id: cells.instance_id })
          .from(cells)
          .where(eq(cells.id, cellId))
          .for("update");
        if (!cell) throw notFound("cell");
        if (cell.instance_id !== request.instanceId) return false;
        const previous = await tx
          .delete(cellCores)
          .where(eq(cellCores.cell_id, cellId))
          .returning({ environment_id: cellCores.environment_id, state: cellCores.state });
        if (reported.size > 0) await tx.insert(cellCores).values([...reported.values()]);
        await tx
          .update(cells)
          .set({
            reported_revision: request.desiredRevision,
            enforcement: request.enforcement,
            enforcement_message: request.enforcementMessage,
            report_time: new Date(),
          })
          .where(eq(cells.id, cellId));
        // The reconciler waits on cores' states: to delete an environment, and to find one that stopped unasked.
        const before = new Map(previous.map((core) => [core.environment_id, core.state]));
        const changed = new Set([...before.keys(), ...reported.keys()]);
        for (const environmentId of changed) {
          if (before.get(environmentId) === reported.get(environmentId)?.state) continue;
          await notify(tx, { kind: "environment", environmentId });
        }
        return true;
      });
      if (accepted) {
        // Best effort: the report itself is stored already.
        await recordSamples(db, { cellId }, usageSamples(request)).catch((error: unknown) =>
          console.error(`recording cell ${cellId}'s metrics failed:`, error),
        );
      }
      return {};
    },
  };
}
