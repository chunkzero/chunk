import { afterAll, beforeAll, describe, expect, test } from "bun:test";

import { Code } from "@connectrpc/connect";

import { chooseCell } from "../src/cells/placement.ts";
import { cellTokenContext, coreTokenContext } from "../src/cells/store.ts";
import { reconcile, type ReconcilerOptions, takeLeadership } from "../src/environments/reconciler.ts";
import { runnerCredential } from "../src/environments/runner.ts";
import { CellEnforcement, CellService, CoreState } from "../src/gen/chunk/management/v1/cell_pb.ts";
import { CapacityState, EnvironmentService, Workload } from "../src/gen/chunk/management/v1/environment_pb.ts";
import type { LogStoreIssuer } from "../src/logstore/issuer.ts";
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

describe.skipIf(!databaseUrl)("cells", () => {
  let h: Harness;
  const { provider, machines, hooks } = fakeProvider();
  let options: ReconcilerOptions;
  let epoch = 0n;
  /** Cores may move between cells only with a log store, which these passes have. */
  const logStore: LogStoreIssuer = {
    grant: () => Promise.reject(new Error("unused")),
    readGrant: () => Promise.reject(new Error("unused")),
    deleteEnvironment: async () => {},
  };
  beforeAll(async () => {
    h = await startHarness({ suspendAfterSeconds: 300 });
    epoch = await takeLeadership(h.db);
    options = {
      provider,
      image: "chunk/environment:test",
      jvmImage: "chunk-jvm:{java}",
      managementUrl: h.url,
      // Room for two cores of the default 256 MiB.
      cellMemoryMib: 768,
      cellsMax: 2,
      corePort: 7070,
      ...reconcilerLimits,
    };
  });
  afterAll(() => h.close());

  const pass = () => reconcile({ ...h.deps, logStore }, options, epoch);

  async function coreOf(environmentId: string) {
    const [row] = await h.sql<{ cell_id: string | null; core_running: boolean; slot_port: number | null }[]>`
      select cell_id, core_running, slot_port from environments where id = ${environmentId}`;
    return row;
  }

  async function cellToken(cellId: string) {
    const [row] = await h.sql<{ token: Uint8Array }[]>`select token from cells where id = ${cellId}`;
    return new TextDecoder().decode(await h.keys.cipher.open(row?.token ?? new Uint8Array(), cellTokenContext(cellId)));
  }

  /** A deployed environment, placed by a pass, whose core attaches and can sleep and wake. */
  async function deployed() {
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
      (await h.sql<{ revision: bigint }[]>`select revision from environments where id = ${environmentId}`)[0]
        ?.revision ?? 0n;
    /** A new core process attaches, as one does each time its cell starts it. */
    const attach = async () => {
      const abort = new AbortController();
      aborts.push(abort);
      const stream = client.attach(
        { instanceId: crypto.randomUUID(), core: true, epoch: 1n },
        { signal: abort.signal },
      );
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
      core: () => coreOf(environmentId),
      close: () => {
        for (const abort of aborts) abort.abort();
      },
    };
  }

  /** The cores cell `cellId` should run now, by environment. */
  async function running(cellId: string) {
    const rows = await h.sql<{ id: string }[]>`
      select id from environments where cell_id = ${cellId} and core_running order by seq`;
    return rows.map(({ id }) => id);
  }

  /** The cell's agent reports `environmentId`'s core in `state`, or none. */
  async function report(cellId: string, environmentId: string, state: CoreState | undefined) {
    await h.sql`delete from cell_cores where cell_id = ${cellId} and environment_id = ${environmentId}`;
    if (state === undefined) return;
    await h.sql`
      insert into cell_cores (cell_id, environment_id, state, failures, resident_bytes, cpu_micros, disk_bytes,
        upload_lag_bytes, message, exit_reason)
      values (${cellId}, ${environmentId}, ${state}, 0, 0, 0, 0, 0, '', 0)`;
  }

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

    // #355: a core restored in place, as after its process restarted, supersedes the instance before it, whose machine
    // is torn down before the new instance's capacity is created.
    await e1.attach();
    await e1.client.ensureCapacity(capacity(e1.lease(), "first"));
    await pass();
    const firstName = machineOf(e1.environmentId, "first");
    expect(machines.get(firstName)?.machine.state).toBe("running");
    expect(machines.get(firstName)?.spec.env.CHUNK_CORE_ENDPOINT).toBe("http://10.0.1.5:7072");
    await e1.attach();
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
    await e1.attach();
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
