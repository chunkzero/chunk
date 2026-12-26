import { create } from "@bufbuild/protobuf";
import { timestampFromDate } from "@bufbuild/protobuf/wkt";
import { Code, ConnectError, type HandlerContext, type ServiceImpl } from "@connectrpc/connect";
import { sql } from "drizzle-orm";

import { type Db, fetchRows } from "../db.ts";
import type { Deps } from "../deps.ts";
import {
  type Cell,
  type CellAdminService,
  CellSchema,
  CellState,
  type CoreExitReason,
  type CoreState,
  type CellEnforcement,
} from "../gen/chunk/management/v1/cell_pb.ts";
import { callerOf } from "../rpc/caller.ts";
import { invalid, notFound } from "../rpc/validate.ts";
import { markDraining } from "./drain.ts";
import { usedMib } from "./placement.ts";

interface CellRow {
  id: string;
  machine_name: string;
  state: "active" | "draining";
  memory_mib: number;
  free_mib: number;
  disk_mib: number;
  disk_bytes: bigint;
  cores: number;
  awake_cores: number;
  image: string;
  version: string;
  address: string;
  enforcement: CellEnforcement;
  enforcement_message: string;
  report_time: Date | null;
  drain_deadline: Date | null;
  create_time: Date;
}

interface CoreRow {
  environment_id: string;
  assigned: boolean;
  running: boolean;
  state: CoreState | null;
  failures: number;
  resident_bytes: bigint;
  cpu_micros: bigint;
  disk_bytes: bigint;
  upload_lag_bytes: bigint;
  message: string;
  exit_reason: CoreExitReason;
  exit_time: Date | null;
  exit_code: number | null;
  slot_port: number;
}

/** Serves operators the cells and lets them drain one. Cells are the install's, so only callers reaching every project may. */
export function cellAdminService({ db, coreLimits }: Deps): Partial<ServiceImpl<typeof CellAdminService>> {
  return {
    async listCells(_request, context) {
      installWide(context);
      return { cells: (await loadCells(db, coreLimits.memoryMib)).map(toCell) };
    },

    async getCell(request, context) {
      installWide(context);
      const [cell] = await loadCells(db, coreLimits.memoryMib, request.cellId);
      if (!cell) throw notFound("cell");
      const cores = await loadCores(db, request.cellId);
      return { cell: toCell(cell), cores: cores.map((core) => toCore(core, coreLimits.memoryMib)) };
    },

    async drainCell(request, context) {
      installWide(context);
      if (!request.cellId) throw invalid("cell_id must be set");
      if (!(await markDraining(db, request.cellId))) throw notFound("cell");
      const [cell] = await loadCells(db, coreLimits.memoryMib, request.cellId);
      return { cell: cell && toCell(cell) };
    },
  };
}

function installWide(context: HandlerContext) {
  const caller = callerOf(context);
  if (caller.projectId !== undefined || caller.owners !== undefined) {
    throw new ConnectError("only a caller that reaches every project can see cells", Code.PermissionDenied);
  }
}

function loadCells(db: Db, coreMib: number, cellId?: string): Promise<CellRow[]> {
  return fetchRows<CellRow>(
    db,
    sql`
    select c.id, c.machine_name, c.state, c.memory_mib, c.disk_mib, c.image, c.version, c.address, c.enforcement,
      c.enforcement_message, c.report_time, c.drain_deadline, c.create_time,
      (c.memory_mib - ${usedMib(sql`c.id`, "", coreMib)})::int as free_mib,
      (select coalesce(sum(r.disk_bytes), 0) from cell_cores r where r.cell_id = c.id)::int8 as disk_bytes,
      (select count(*) from environments e where e.cell_id = c.id)::int as cores,
      (select count(*) from environments e where e.cell_id = c.id and e.core_running)::int as awake_cores
    from cells c
    ${cellId === undefined ? sql`` : sql`where c.id = ${cellId}`}
    order by c.seq`,
  );
}

/** The cores assigned to cell `cellId` and those it reports, by environment. */
function loadCores(db: Db, cellId: string): Promise<CoreRow[]> {
  return fetchRows<CoreRow>(
    db,
    sql`
    with ids as (
      select id from environments where cell_id = ${cellId}
      union select environment_id from cell_cores where cell_id = ${cellId}
    )
    select ids.id as environment_id,
      coalesce(e.cell_id = ${cellId}, false) as assigned,
      coalesce(e.cell_id = ${cellId} and e.core_running, false) as running,
      r.state, r.failures, r.resident_bytes, r.cpu_micros, r.disk_bytes, r.upload_lag_bytes, r.message, r.exit_reason,
      r.exit_time, r.exit_code, r.slot_port
    from ids
    left join environments e on e.id = ids.id
    left join cell_cores r on r.cell_id = ${cellId} and r.environment_id = ids.id
    order by ids.id`,
  );
}

function toCell(row: CellRow): Cell {
  return create(CellSchema, {
    id: row.id,
    machineName: row.machine_name,
    state: row.state === "draining" ? CellState.DRAINING : CellState.ACTIVE,
    memoryMib: row.memory_mib,
    freeMemoryMib: Math.max(0, row.free_mib),
    diskMib: row.disk_mib,
    diskBytes: BigInt(row.disk_bytes),
    assignedCores: row.cores,
    awakeCores: row.awake_cores,
    image: row.image,
    version: row.version,
    address: row.address,
    enforcement: row.enforcement,
    enforcementMessage: row.enforcement_message,
    reportTime: row.report_time ? timestampFromDate(row.report_time) : undefined,
    drainDeadline: row.drain_deadline ? timestampFromDate(row.drain_deadline) : undefined,
    createTime: timestampFromDate(row.create_time),
  });
}

function toCore(row: CoreRow, memoryMib: number) {
  return {
    environmentId: row.environment_id,
    assigned: row.assigned,
    running: row.running,
    memoryMib,
    report:
      row.state === null
        ? undefined
        : {
            environmentId: row.environment_id,
            state: row.state,
            lastExit: row.exit_time
              ? { time: timestampFromDate(row.exit_time), reason: row.exit_reason, code: row.exit_code ?? undefined }
              : undefined,
            failures: row.failures,
            residentBytes: BigInt(row.resident_bytes),
            cpuMicros: BigInt(row.cpu_micros),
            diskBytes: BigInt(row.disk_bytes),
            uploadLagBytes: BigInt(row.upload_lag_bytes),
            message: row.message,
            slotPort: row.slot_port,
          },
  };
}
