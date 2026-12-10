import { create } from "@bufbuild/protobuf";
import { and, eq, isNotNull, ne } from "drizzle-orm";

import type { Deps } from "../deps.ts";
import { runnerCredential } from "../environments/runner.ts";
import { type CellServiceAttachResponse, CellServiceAttachResponseSchema } from "../gen/chunk/management/v1/cell_pb.ts";
import { EnvironmentState } from "../gen/chunk/management/v1/projects_pb.ts";
import { cells, environments } from "../schema.ts";
import { coreTokenContext } from "./store.ts";

/**
 * Cell `cellId`'s desired cores, read from one snapshot: every environment assigned to it but those being deleted, each
 * running while awake. Undefined once the cell is gone.
 */
export async function desiredCores(
  { db, keys, suspendAfterSeconds }: Deps,
  cellId: string,
): Promise<CellServiceAttachResponse | undefined> {
  const snapshot = await db.transaction(
    async (tx) => {
      const [cell] = await tx
        .select({ revision: cells.revision, runner_endpoint: cells.runner_endpoint })
        .from(cells)
        .where(eq(cells.id, cellId));
      if (!cell) return undefined;
      const cores = await tx
        .select({
          id: environments.id,
          core_token: environments.core_token,
          core_running: environments.core_running,
          core_start: environments.core_start,
          slot_port: environments.slot_port,
          slot_uid: environments.slot_uid,
          memory_mib: environments.memory_mib,
          disk_mib: environments.disk_mib,
          upload_kib_per_second: environments.upload_kib_per_second,
        })
        .from(environments)
        .where(
          and(
            eq(environments.cell_id, cellId),
            ne(environments.state, EnvironmentState.DELETING),
            isNotNull(environments.core_token),
          ),
        )
        .orderBy(environments.seq);
      return { cell, cores };
    },
    { isolationLevel: "repeatable read", accessMode: "read only" },
  );
  if (!snapshot) return undefined;
  const { cell } = snapshot;
  const env = suspendAfterSeconds ? { CHUNK_SUSPEND_AFTER_SECONDS: String(suspendAfterSeconds) } : {};
  return create(CellServiceAttachResponseSchema, {
    revision: cell.revision,
    cores: await Promise.all(
      snapshot.cores.map(async (core) => ({
        environmentId: core.id,
        environmentToken: new TextDecoder().decode(
          await keys.cipher.open(core.core_token ?? new Uint8Array(), coreTokenContext(core.id)),
        ),
        running: core.core_running,
        slot: { port: core.slot_port ?? 0, uid: core.slot_uid ?? 0 },
        limits: {
          memoryMib: BigInt(core.memory_mib),
          diskMib: BigInt(core.disk_mib),
          uploadKibPerSecond: BigInt(core.upload_kib_per_second),
        },
        functionRunner: cell.runner_endpoint,
        functionRunnerCredential: cell.runner_endpoint ? runnerCredential(keys.runnerKey, core.id) : "",
        env,
        start: core.core_start,
      })),
    ),
  });
}
