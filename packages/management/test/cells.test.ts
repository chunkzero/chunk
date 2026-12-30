import { afterAll, beforeAll, describe, expect, test } from "bun:test";

import { Code } from "@connectrpc/connect";

import { chooseCell } from "../src/cells/placement.ts";
import { chooseDrain, chooseEvictions } from "../src/cells/scaling.ts";
import { cellTokenContext, coreTokenContext } from "../src/cells/store.ts";
import { loadConfig } from "../src/config.ts";
import type { Deps } from "../src/deps.ts";
import { reconcile, type ReconcilerOptions, takeLeadership } from "../src/environments/reconciler.ts";
import { runnerCredential } from "../src/environments/runner.ts";
import { AuthService } from "../src/gen/chunk/management/v1/auth_pb.ts";
import {
  CellAdminService,
  CellEnforcement,
  CellService,
  CellState,
  CoreState,
} from "../src/gen/chunk/management/v1/cell_pb.ts";
import { CapacityState, EnvironmentService, Workload } from "../src/gen/chunk/management/v1/environment_pb.ts";
import { ProjectService } from "../src/gen/chunk/management/v1/projects_pb.ts";
import type { LogStoreIssuer } from "../src/logstore/issuer.ts";
import { ProviderTimeoutError } from "../src/providers/bounded.ts";
import { fakeProvider } from "./fake-provider.ts";
import {
  codeOf,
  createEnvironment,
  databaseUrl,
  deployRelease,
  type Harness,
  next,
  reconcilerLimits,
  startHarness,
} from "./harness.ts";

test("a waking core goes home when there is room, else to the fullest cell it fits, unless it is pinned", () => {
  const rooms = [
    { id: "a", seq: 1n, free_mib: 256 },
    { id: "b", seq: 2n, free_mib: 1024 },
    { id: "c", seq: 3n, free_mib: 512 },
  ];
  expect(chooseCell(rooms, "b", 256, true)).toBe("b");
  expect(chooseCell(rooms, null, 256, false)).toBe("a");
  expect(chooseCell(rooms, null, 300, true)).toBe("c");
  expect(chooseCell(rooms, "a", 300, true)).toBe("c");
  // Without a log store to restore from, a core never leaves its local store.
  expect(chooseCell(rooms, "a", 300, false)).toBeUndefined();
  expect(chooseCell(rooms, null, 2048, true)).toBeUndefined();
  expect(chooseCell([{ id: "d", seq: 4n, free_mib: 256 }, ...rooms], null, 256, true)).toBe("a");
});

test("scaling down drains the emptiest of several idle cells, only while the rest keep their headroom", () => {
  const cell = (id: string, seq: bigint, free: number, cores: number) => ({
    id,
    seq,
    memory_mib: 1000,
    free_mib: free,
    cores,
  });
  const busy = cell("busy", 1n, 200, 3);
  expect(chooseDrain([busy, cell("a", 2n, 1000, 3), cell("b", 3n, 1000, 1)], 256, 10, true)).toBe("b");
  // One idle cell stays as the fleet's headroom.
  expect(chooseDrain([busy, cell("a", 2n, 1000, 0)], 256, 10, true)).toBeUndefined();
  // Without it, the rest couldn't fit one more core and 10% of their memory.
  expect(chooseDrain([cell("a", 1n, 1000, 0), cell("b", 2n, 1000, 0)], 950, 10, true)).toBeUndefined();
  // Cores can't leave without a log store, so only an empty cell drains.
  expect(chooseDrain([busy, cell("a", 2n, 1000, 3), cell("b", 3n, 1000, 1)], 256, 10, false)).toBeUndefined();
  expect(chooseDrain([cell("a", 2n, 1000, 3), cell("b", 3n, 1000, 0)], 256, 0, false)).toBe("b");
});

test("cores' limits come from the operator's settings, and one core must fit a cell", () => {
  const load = (env: Record<string, string>) =>
    loadConfig({
      DATABASE_URL: "postgres://localhost",
      CHUNK_SECRET_KEY: Buffer.alloc(32).toString("base64"),
      CHUNK_ENVIRONMENT_IMAGE: "chunk/environment:test",
      ...env,
    }).coreLimits;
  expect(load({})).toEqual({ memoryMib: 512, diskMib: 8192 });
  expect(load({ CHUNK_CORE_MEMORY_MIB: "3840", CHUNK_CORE_DISK_MIB: "20000" })).toEqual({
    memoryMib: 3840,
    diskMib: 20_000,
  });
  expect(() => load({ CHUNK_CORE_MEMORY_MIB: "3841" })).toThrow(
    "must be at most CHUNK_CELL_MEMORY_MIB (4096) less 256",
  );
});

test("disk pressure evicts sleepers' local stores least recently used first, until back within 90%", () => {
  const sleepers = [
    { environment_id: "recent", disk_bytes: 30, stop_time: new Date(2_000) },
    { environment_id: "old", disk_bytes: 40, stop_time: new Date(1_000) },
    { environment_id: "unknown", disk_bytes: 10, stop_time: null },
    { environment_id: "unmeasured", disk_bytes: 0, stop_time: null },
  ];
  expect(chooseEvictions(sleepers, 80, 100)).toEqual([]);
  expect(chooseEvictions(sleepers, 100, 100)).toEqual(["unknown"]);
  expect(chooseEvictions(sleepers, 100, 80)).toEqual(["unknown", "old"]);
  expect(chooseEvictions(sleepers, 200, 80)).toEqual(["unknown", "old", "recent"]);
});

/** A deployed environment, placed by a pass, whose core attaches and can sleep and wake. */
async function deployedIn(h: Harness, pass: () => Promise<void>) {
  const { projectId, environmentId } = await createEnvironment(h);
  await deployRelease(h, projectId, environmentId, "r1");
  await pass();
  const [row] = await h.sql<{ core_token: Uint8Array | null }[]>`
    select core_token from environments where id = ${environmentId}`;
  const sealed = row?.core_token ?? new Uint8Array();
  const token = new TextDecoder().decode(await h.keys.cipher.open(sealed, coreTokenContext(environmentId)));
  const client = h.client(EnvironmentService, token);
  const aborts: AbortController[] = [];
  let lease = 0n;
  let sequence = 0n;
  const revision = async () =>
    (await h.sql<{ revision: bigint }[]>`select revision from environments where id = ${environmentId}`)[0]?.revision ??
    0n;
  /** A new core process attaches, as one does each time its cell starts it; under a higher epoch, it restored. */
  const attach = async (epoch = 1n) => {
    const abort = new AbortController();
    aborts.push(abort);
    const stream = client.attach({ instanceId: crypto.randomUUID(), core: true, epoch }, { signal: abort.signal });
    ({ lease } = await next(stream[Symbol.asyncIterator]()));
    sequence = 0n;
    return lease;
  };
  const sleep = async () => {
    await client.reportStatus({
      lease,
      sequence: ++sequence,
      desiredRevision: await revision(),
      readyToSuspend: true,
    });
    await pass();
  };
  const wake = async () => {
    await h.sql`update environments set revision = revision + 1 where id = ${environmentId}`;
    await pass();
  };
  return {
    environmentId,
    token,
    client,
    attach,
    sleep,
    wake,
    lease: () => lease,
    core: () => coreOf(h, environmentId),
    close: () => {
      for (const abort of aborts) abort.abort();
    },
  };
}

async function coreOf(h: Harness, environmentId: string) {
  const [row] = await h.sql<{ cell_id: string | null; core_running: boolean; slot_port: number | null }[]>`
    select cell_id, core_running, slot_port from environments where id = ${environmentId}`;
  return row;
}

/** Cores may move between cells only with a log store, which these passes have. */
const logStore: LogStoreIssuer = {
  grant: () => Promise.reject(new Error("unused")),
  readGrant: () => Promise.reject(new Error("unused")),
  deleteEnvironment: async () => {},
};

/** The cell's agent reports `environmentId`'s core in `state`, with a process at `port` when given, or no core. */
async function reportCore(
  h: Harness,
  cellId: string,
  environmentId: string,
  state: CoreState | undefined,
  { port = 0, diskBytes = 0 } = {},
) {
  await h.sql`delete from cell_cores where cell_id = ${cellId} and environment_id = ${environmentId}`;
  if (state === undefined) return;
  await h.sql`
    insert into cell_cores (cell_id, environment_id, state, failures, resident_bytes, cpu_micros, disk_bytes,
      upload_lag_bytes, message, exit_reason, slot_port)
    values (${cellId}, ${environmentId}, ${state}, 0, 0, 0, ${diskBytes}, 0, '', 0, ${port})`;
}

describe.skipIf(!databaseUrl)("cells", () => {
  let h: Harness;
  const { provider, machines, hooks } = fakeProvider();
  let options: ReconcilerOptions;
  let epoch = 0n;
  beforeAll(async () => {
    h = await startHarness({ suspendAfterSeconds: 300 });
    epoch = await takeLeadership(h.db);
    options = {
      provider,
      image: "chunk/environment:test",
      jvmImage: "chunk-jvm:{java}",
      managementUrl: h.url,
      // Room for two cores of 256 MiB.
      cellMemoryMib: 768,
      cellsMax: 2,
      cellDiskMib: 32_768,
      cellHeadroomPercent: 0,
      cellDrainSeconds: 3600,
      corePort: 7070,
      ...reconcilerLimits,
    };
  });
  afterAll(() => h.close());

  const pass = () => reconcile({ ...h.deps, logStore }, options, epoch);

  async function cellToken(cellId: string) {
    const [row] = await h.sql<{ token: Uint8Array }[]>`select token from cells where id = ${cellId}`;
    return new TextDecoder().decode(await h.keys.cipher.open(row?.token ?? new Uint8Array(), cellTokenContext(cellId)));
  }

  const deployed = () => deployedIn(h, pass);

  /** The cores cell `cellId` should run now, by environment. */
  async function running(cellId: string) {
    const rows = await h.sql<{ id: string }[]>`
      select id from environments where cell_id = ${cellId} and core_running order by seq`;
    return rows.map(({ id }) => id);
  }

  const report = (cellId: string, environmentId: string, state: CoreState | undefined) =>
    reportCore(h, cellId, environmentId, state);

  test("CellService streams the cell's desired cores to its own agent alone, and keeps that agent's reports", async () => {
    const env = await deployed();
    const { cell_id: cellId, slot_port: port } = (await env.core()) ?? {};
    if (!cellId || !port) throw new Error("the core was not placed");
    const token = await cellToken(cellId);
    const attachRequest = {
      instanceId: "agent-1",
      version: "0.1.0",
      privateAddress: "10.0.1.5",
      enforcement: CellEnforcement.POLLING,
    };

    expect(await codeOf(next(h.client(CellService, "chunk_wrong").attach(attachRequest)[Symbol.asyncIterator]()))).toBe(
      Code.Unauthenticated,
    );
    expect(await codeOf(next(h.client(CellService, env.token).attach(attachRequest)[Symbol.asyncIterator]()))).toBe(
      Code.PermissionDenied,
    );
    expect(await codeOf(h.client(EnvironmentService, token).reportStatus({}))).toBe(Code.PermissionDenied);

    const cells = h.client(CellService, token);
    const abort = new AbortController();
    const stream = cells.attach(attachRequest, { signal: abort.signal })[Symbol.asyncIterator]();
    const first = await next(stream);
    expect(first.cores).toHaveLength(1);
    expect(first.cores[0]).toMatchObject({
      environmentId: env.environmentId,
      environmentToken: env.token,
      running: true,
      slot: { port, uid: 100_000 + port },
      limits: { memoryMib: 256n, diskMib: 2048n, uploadKibPerSecond: 4096n },
      functionRunner: "http://runner:25570",
      functionRunnerCredential: runnerCredential(h.keys.runnerKey, env.environmentId),
      env: { CHUNK_SUSPEND_AFTER_SECONDS: "300" },
    });
    const [cell] = await h.sql<{ address: string; instance_id: string }[]>`
      select address, instance_id from cells where id = ${cellId}`;
    expect(cell).toEqual({ address: "10.0.1.5", instance_id: "agent-1" });

    const core = { environmentId: env.environmentId, state: CoreState.RUNNING, residentBytes: 64n << 20n };
    await cells.reportCores({ instanceId: "agent-0", desiredRevision: first.revision, cores: [core] });
    expect(await h.sql`select 1 from cell_cores where cell_id = ${cellId}`).toHaveLength(0);
    await cells.reportCores({
      instanceId: "agent-1",
      desiredRevision: first.revision,
      cores: [core],
      enforcement: CellEnforcement.POLLING,
      enforcementMessage: "cgroups unavailable",
    });
    const [stored] = await h.sql<{ state: number; resident_bytes: bigint }[]>`
      select state, resident_bytes from cell_cores where cell_id = ${cellId}`;
    expect(stored).toEqual({ state: CoreState.RUNNING, resident_bytes: 64n << 20n });
    const [reported] = await h.sql<{ reported_revision: bigint; enforcement_message: string }[]>`
      select reported_revision, enforcement_message from cells where id = ${cellId}`;
    expect(reported).toEqual({ reported_revision: first.revision, enforcement_message: "cgroups unavailable" });

    // Sleeping takes the core out of the running set, which the stream sends, and waking puts it back under a new
    // start, so an agent that missed the stop still replaces the process.
    await env.attach();
    await env.sleep();
    const asleep = await next(stream);
    expect(asleep.revision).toBeGreaterThan(first.revision);
    expect(asleep.cores[0]).toMatchObject({
      environmentId: env.environmentId,
      running: false,
      start: first.cores[0]?.start,
    });
    await env.wake();
    expect((await next(stream)).cores[0]).toMatchObject({
      environmentId: env.environmentId,
      running: true,
      start: (first.cores[0]?.start ?? 0n) + 1n,
    });
    abort.abort();
    env.close();
  });

  test("cores pack strictly: home when there is room, else best fit or a new cell, and wait when no cell has room", async () => {
    // The first test's environment runs on the first cell; these two fill both cells' remaining room.
    const [first] = await h.sql<{ id: string }[]>`select id from cells order by seq limit 1`;
    const a = first?.id ?? "";
    const e1 = await deployed();
    expect((await e1.core())?.cell_id).toBe(a);
    const e2 = await deployed();
    const b = (await e2.core())?.cell_id ?? "";
    expect(b).not.toBe(a);
    expect(await h.sql`select 1 from cells`).toHaveLength(2);
    await h.sql`update cells set address = '10.0.1.5', instance_id = 'agent'`;

    // A warm wake: the sleeping core's home has room, so it stays there in its slot.
    await e1.attach();
    const homeSlot = (await e1.core())?.slot_port;
    await e1.sleep();
    expect(await e1.core()).toMatchObject({ cell_id: a, core_running: false });
    await e1.wake();
    expect(await e1.core()).toMatchObject({ cell_id: a, core_running: true, slot_port: homeSlot });

    // Its JVM machine, from the instance that ran before it slept.
    await e1.attach();
    const old = await e1.client.ensureCapacity(capacity(e1.lease(), "before-move"));
    expect(old.capacity?.state).toBe(CapacityState.PROVISIONING);
    await pass();
    const oldName = machineOf(e1.environmentId, "before-move");
    expect(machines.get(oldName)?.machine.state).toBe("running");

    // Asleep, while its process is still stopping, its memory still counts on its cell, so the next core goes to the
    // other one.
    await e1.sleep();
    await report(a, e1.environmentId, CoreState.STOPPING);
    const e3 = await deployed();
    expect(await e3.core()).toMatchObject({ cell_id: b, core_running: true });
    // Once it stopped, its room goes to another core, and a wake finds none on any cell and waits.
    await report(a, e1.environmentId, undefined);
    const e4 = await deployed();
    expect(await e4.core()).toMatchObject({ cell_id: a, core_running: true });
    await e1.wake();
    expect(await e1.core()).toMatchObject({ cell_id: a, core_running: false });
    for (const cell of [a, b]) expect(await running(cell)).toHaveLength(2);

    // A cold wake: the best fit elsewhere, at the lowest free slot there. Its old cell drops it, and the instance that
    // ran there has its JVM machine torn down.
    await e2.attach();
    await e2.sleep();
    await e1.wake();
    expect(await e1.core()).toMatchObject({ cell_id: b, core_running: true, slot_port: 7072 });
    expect(await running(a)).not.toContain(e1.environmentId);
    expect(await running(b)).toContain(e1.environmentId);
    // Released by the wake, and torn down by the run its release schedules.
    await pass();
    expect(machines.has(oldName)).toBe(false);
    expect((await e1.client.ensureCapacity(capacity(e1.lease(), "before-move"))).capacity?.state).toBe(
      CapacityState.RELEASED,
    );

    // #355: a core restored under a new epoch supersedes the instance before it, whose machine
    // is torn down before the new instance's capacity is created.
    await e1.attach();
    await e1.client.ensureCapacity(capacity(e1.lease(), "first"));
    await pass();
    const firstName = machineOf(e1.environmentId, "first");
    expect(machines.get(firstName)?.machine.state).toBe("running");
    expect(machines.get(firstName)?.spec.env.CHUNK_CORE_ENDPOINT).toBe("http://10.0.1.5:7072");
    await e1.attach(2n);
    await e1.client.ensureCapacity(capacity(e1.lease(), "restored"));
    const calls: string[] = [];
    // A slow removal, which new capacity waits for.
    hooks.destroy = async (name) => {
      if (name === firstName) await Bun.sleep(200);
      calls.push(`destroy ${name}`);
    };
    hooks.create = (name) => {
      calls.push(`create ${name}`);
    };
    try {
      await pass();
    } finally {
      hooks.destroy = hooks.create = undefined;
    }
    const restoredName = machineOf(e1.environmentId, "restored");
    expect(machines.has(firstName)).toBe(false);
    expect(machines.get(restoredName)?.machine.state).toBe("running");
    expect(calls.indexOf(`destroy ${firstName}`)).toBeGreaterThanOrEqual(0);
    expect(calls.indexOf(`destroy ${firstName}`)).toBeLessThan(calls.indexOf(`create ${restoredName}`));

    // A removal that fails holds the new capacity back until a later pass removes the old machine.
    await e1.attach(3n);
    await e1.client.ensureCapacity(capacity(e1.lease(), "again"));
    hooks.destroy = (name) => {
      if (name === restoredName) throw new Error("host unreachable");
    };
    try {
      await pass();
    } finally {
      hooks.destroy = undefined;
    }
    expect(machines.has(restoredName)).toBe(true);
    expect(machineOf(e1.environmentId, "again")).toBe("");
    await pass();
    expect(machines.has(restoredName)).toBe(false);
    expect(machines.get(machineOf(e1.environmentId, "again"))?.machine.state).toBe("running");
    for (const env of [e1, e2, e3, e4]) env.close();
  });

  function capacity(lease: bigint, requestId: string) {
    return {
      requestId,
      workload: Workload.JVM,
      machineProfile: "default",
      releaseId: "r1",
      appId: "lobby",
      lease,
      credential: `credential-${requestId}`,
    };
  }

  function machineOf(environmentId: string, requestId: string) {
    return (
      [...machines.values()].find(
        ({ spec }) => spec.labels["chunk.environment"] === environmentId && spec.labels["chunk.request"] === requestId,
      )?.spec.name ?? ""
    );
  }
});

describe.skipIf(!databaseUrl)("draining cells", () => {
  let h: Harness;
  const { provider, machines } = fakeProvider();
  let options: ReconcilerOptions;
  let epoch = 0n;
  beforeAll(async () => {
    h = await startHarness({ suspendAfterSeconds: 300 });
    epoch = await takeLeadership(h.db);
    options = {
      provider,
      image: "chunk/environment:test",
      jvmImage: "chunk-jvm:{java}",
      managementUrl: h.url,
      // Room for three cores of 256 MiB.
      cellMemoryMib: 1024,
      cellsMax: 2,
      cellDiskMib: 32_768,
      cellHeadroomPercent: 0,
      cellDrainSeconds: 3600,
      corePort: 7070,
      ...reconcilerLimits,
    };
  });
  afterAll(() => h.close());

  const pass = () => reconcile({ ...h.deps, logStore }, options, epoch);
  const report = (cellId: string, environmentId: string, state: CoreState | undefined, port = 0) =>
    reportCore(h, cellId, environmentId, state, { port });
  const cellOf = async (env: { core: () => Promise<{ cell_id: string | null } | undefined> }) =>
    (await env.core())?.cell_id ?? null;

  test("a draining cell sheds sleepers at once, awake cores as they sleep and the rest at its deadline, then goes", async () => {
    const [e1, e2, e3] = [await deployedIn(h, pass), await deployedIn(h, pass), await deployedIn(h, pass)];
    const a = (await cellOf(e1)) ?? "";
    expect([await cellOf(e2), await cellOf(e3)]).toEqual([a, a]);
    await h.sql`update cells set address = '10.0.1.5', instance_id = 'agent', report_time = now()`;
    const [cellA] = await h.sql<{ machine_name: string }[]>`select machine_name from cells where id = ${a}`;
    await e1.attach();
    await e1.sleep();
    await report(a, e1.environmentId, CoreState.STOPPED);
    await report(a, e2.environmentId, CoreState.RUNNING, 7071);
    await report(a, e3.environmentId, CoreState.RUNNING, 7072);

    // Cells are the install's, so a token limited to one project can't see or drain them.
    const { projectId } = await createEnvironment(h, "other");
    const limited = await h.client(AuthService).createToken({ requestId: crypto.randomUUID(), name: "ci", projectId });
    expect(await codeOf(h.client(CellAdminService, limited.secret).drainCell({ cellId: a }))).toBe(
      Code.PermissionDenied,
    );
    const admin = h.client(CellAdminService);
    expect((await admin.drainCell({ cellId: a })).cell?.state).toBe(CellState.DRAINING);
    await pass();
    // Its sleeper leaves at once, and with no active cell left another is recorded for the headroom.
    expect(await cellOf(e1)).toBeNull();
    expect([await cellOf(e2), await cellOf(e3)]).toEqual([a, a]);
    const { cells } = await admin.listCells({});
    expect(cells.map((cell) => cell.state)).toEqual([CellState.DRAINING, CellState.ACTIVE]);
    expect(cells[0]?.drainDeadline).toBeDefined();

    // An awake core leaves at its next sleep, once its process there is gone.
    await e2.attach();
    await e2.sleep();
    await report(a, e2.environmentId, CoreState.STOPPING, 7071);
    await pass();
    expect(await cellOf(e2)).toBe(a);
    await report(a, e2.environmentId, CoreState.STOPPED);
    await pass();
    expect(await cellOf(e2)).toBeNull();

    // At the deadline the last awake core stops, and starts elsewhere only once its process here is gone.
    await h.sql`update cells set drain_deadline = now() where id = ${a}`;
    await pass();
    expect(await e3.core()).toMatchObject({ cell_id: a, core_running: false });
    await pass();
    expect(await e3.core()).toMatchObject({ cell_id: a, core_running: false });
    await report(a, e3.environmentId, CoreState.STOPPED);
    await pass();
    await pass();
    const moved = await e3.core();
    expect(moved?.cell_id).not.toBe(a);
    expect(moved?.core_running).toBe(true);

    // Empty, it is destroyed.
    expect(await h.sql`select 1 from cells where id = ${a}`).toHaveLength(0);
    expect(machines.has(cellA?.machine_name ?? "")).toBe(false);
    for (const env of [e1, e2, e3]) env.close();
  });

  test("a slot port stays taken while its cell still reports a process at it", async () => {
    const [b] = await h.sql<{ id: string }[]>`select id from cells`;
    const cellId = b?.id ?? "";
    await h.sql`update cells set address = '10.0.1.6', instance_id = 'agent', report_time = now()`;
    const used = await h.sql<{ slot_port: number }[]>`select slot_port from environments where cell_id = ${cellId}`;
    const ports = used.map(({ slot_port }) => slot_port);
    const free = [7070, 7071, 7072].filter((port) => !ports.includes(port));
    // A core that left the cell, still stopping at the lowest free port.
    await report(cellId, "env_departed", CoreState.REMOVING, free[0]);
    const env = await deployedIn(h, pass);
    expect(await env.core()).toMatchObject({ cell_id: cellId, slot_port: free[1] });
    env.close();
  });

  test("deleting an environment waits for its cell to drop its core, unless the cell went silent", async () => {
    const [cell] = await h.sql<{ id: string }[]>`select id from cells`;
    const cellId = cell?.id ?? "";
    const env = await deployedIn(h, pass);
    expect(await cellOf(env)).toBe(cellId);
    await h.sql`update cells set instance_id = 'agent', report_time = now() where id = ${cellId}`;
    await h.client(ProjectService).deleteEnvironment({ environmentId: env.environmentId });
    await pass();
    expect(await env.core()).toBeDefined();
    await h.sql`update cells set report_time = now() - interval '5 minutes' where id = ${cellId}`;
    await pass();
    expect(await env.core()).toBeUndefined();
    env.close();
  });

  test("a core that exited nonzero at the drain deadline keeps its cell and local store, a clean one leaves", async () => {
    const env = await deployedIn(h, pass);
    const cellId = (await cellOf(env)) ?? "";
    await h.sql`update cells set instance_id = 'agent', report_time = now() where id = ${cellId}`;
    await report(cellId, env.environmentId, CoreState.RUNNING, 7070);
    await h.sql`update cells set state = 'draining', drain_deadline = now() where id = ${cellId}`;
    await pass();
    await h.sql`
      update cell_cores set state = ${CoreState.STOPPED}, slot_port = 0, exit_time = now(), exit_code = 1
      where cell_id = ${cellId} and environment_id = ${env.environmentId}`;
    await pass();
    await pass();
    expect(await cellOf(env)).toBe(cellId);
    expect(await h.sql`select 1 from cells where id = ${cellId}`).toHaveLength(1);

    await h.sql`update cell_cores set exit_code = 0 where cell_id = ${cellId} and environment_id = ${env.environmentId}`;
    await h.sql`update environments set core_running = false where id = ${env.environmentId}`;
    await pass();
    expect(await cellOf(env)).not.toBe(cellId);
    env.close();
  });

  test("a just-started management does not destroy a draining cell whose stale report shows a process", async () => {
    const [cell] = await h.sql<{ id: string }[]>`select id from cells where state = 'draining' limit 1`;
    const cellId = cell?.id ?? "";
    await h.sql`update environments set cell_id = null, slot_port = null, slot_uid = null where cell_id = ${cellId}`;
    await report(cellId, "env_ghost", CoreState.RUNNING, 7099);
    await h.sql`update cells set instance_id = 'agent', report_time = now() - interval '5 minutes' where id = ${cellId}`;
    await pass();
    expect(await h.sql`select 1 from cells where id = ${cellId}`).toHaveLength(1);
  });
});

describe.skipIf(!databaseUrl)("replacing cells", () => {
  let h: Harness;
  const { provider, machines, hooks, boots, runners, replaced } = fakeProvider({ replaces: true });
  let options: ReconcilerOptions;
  let epoch = 0n;
  beforeAll(async () => {
    h = await startHarness();
    epoch = await takeLeadership(h.db);
    options = {
      provider,
      image: "chunk/environment:1",
      jvmImage: "chunk-jvm:{java}",
      managementUrl: h.url,
      // Room for one core of 256 MiB.
      cellMemoryMib: 512,
      cellsMax: 2,
      cellDiskMib: 32_768,
      cellHeadroomPercent: 0,
      cellDrainSeconds: 3600,
      corePort: 7070,
      ...reconcilerLimits,
    };
  });
  afterAll(() => h.close());

  const cellRows = () =>
    h.sql<
      {
        id: string;
        image: string;
        state: string;
        machine_id: string;
        machine_name: string;
        instance_id: string;
        token: Uint8Array;
      }[]
    >`select id, image, state, machine_id, machine_name, instance_id, token from cells order by seq`;

  /** Cell `cellId`'s agent attaches from `address` as `instanceId`. */
  async function attachAgent(cellId: string, instanceId: string, address: string) {
    const [row] = (await cellRows()).filter(({ id }) => id === cellId);
    const token = new TextDecoder().decode(
      await h.keys.cipher.open(row?.token ?? new Uint8Array(), cellTokenContext(cellId)),
    );
    const abort = new AbortController();
    const stream = h
      .client(CellService, token)
      .attach({ instanceId, version: "1", privateAddress: address }, { signal: abort.signal });
    await next(stream[Symbol.asyncIterator]());
    abort.abort();
  }

  test("cells on another image are replaced in place one at a time, with or without a log store", async () => {
    let deps: Deps = h.deps;
    const pass = () => reconcile(deps, options, epoch);
    const a = await deployedIn(h, pass);
    const b = await deployedIn(h, pass);
    const [first, second] = await cellRows();
    if (!first || !second) throw new Error("each core takes a cell");
    await attachAgent(first.id, "a-1", "10.0.1.1");
    await attachAgent(second.id, "b-1", "10.0.1.2");
    await pass();
    expect(replaced).toEqual([]);

    // The provider gives up midway, as when the image is still being fetched.
    options = { ...options, image: "chunk/environment:2" };
    hooks.replace = () => Promise.reject(new ProviderTimeoutError("slow"));
    await pass();
    expect((await cellRows()).map(({ image }) => image)).toEqual(["chunk/environment:1", "chunk/environment:1"]);
    hooks.replace = undefined;

    await pass();
    expect(replaced).toEqual([first.machine_name]);
    expect(runners.get(first.machine_name)?.image).toBe("chunk/environment:2");
    let [row, other] = await cellRows();
    expect(row).toMatchObject({ image: "chunk/environment:2", state: "active", instance_id: "" });
    expect(row?.machine_id).toBe(machines.get(first.machine_name)?.machine.id ?? "");
    expect(other).toMatchObject({ image: "chunk/environment:1", instance_id: "b-1" });
    expect((await a.core())?.cell_id).toBe(first.id);
    expect((await a.core())?.core_running).toBe(true);

    // The next one waits until the first's new agent attached.
    await pass();
    expect(replaced).toHaveLength(1);
    await attachAgent(first.id, "a-2", "10.0.1.1");
    deps = { ...h.deps, logStore };
    await pass();
    expect(replaced).toEqual([first.machine_name, second.machine_name]);
    [row, other] = await cellRows();
    expect([row?.state, other?.state]).toEqual(["active", "active"]);
    expect((await b.core())?.cell_id).toBe(second.id);
    // Neither old machine was ever started again.
    expect([boots.get(first.machine_name), boots.get(second.machine_name)]).toEqual([1, 1]);
    a.close();
    b.close();
  });

  test("a cell whose address changed releases its environments' JVM machines, which can't reach it", async () => {
    const [first] = await cellRows();
    const [environment] = await h.sql<{ id: string }[]>`select id from environments where cell_id = ${first?.id ?? ""}`;
    await h.sql`
      insert into capacity_requests (environment_id, request_id, workload, machine_profile, release_id, app_id,
        memory_mib, state, credential, credential_digest, owner_instance_id)
      values (${environment?.id ?? ""}, 'cap', 1, 'default', 'r1', 'lobby', 512, ${CapacityState.READY}, '', '', 'core')`;
    const state = async () =>
      (await h.sql<{ state: number }[]>`select state from capacity_requests where request_id = 'cap'`)[0]?.state;
    await attachAgent(first?.id ?? "", "a-3", "10.0.1.1");
    expect(await state()).toBe(CapacityState.READY);
    await attachAgent(first?.id ?? "", "a-4", "10.0.1.9");
    expect(await state()).toBe(CapacityState.RELEASING);
  });
});
