import { afterAll, beforeAll, describe, expect, test } from "bun:test";

import { Code } from "@connectrpc/connect";

import { cellTokenContext, coreTokenContext } from "../src/cells/store.ts";
import { notify } from "../src/changes.ts";
import { capacityCredentialContext, type CapacityRow } from "../src/environments/capacity.ts";
import {
  capacityMachineName,
  capacityMachineSpec,
  cellMachineName,
  cellSpec,
  coreEndpoint,
} from "../src/environments/machines.ts";
import {
  createReconciler,
  reconcile,
  type ReconcilerOptions,
  startReconciler,
  Superseded,
  takeLeadership,
} from "../src/environments/reconciler.ts";
import { CoreState } from "../src/gen/chunk/management/v1/cell_pb.ts";
import { CapacityState, EnvironmentService, Workload } from "../src/gen/chunk/management/v1/environment_pb.ts";
import { EnvironmentState, ProjectService } from "../src/gen/chunk/management/v1/projects_pb.ts";
import { NoCapacityError } from "../src/providers/provider.ts";
import { fakeProvider } from "./fake-provider.ts";
import { releaseArchive } from "./fixtures.ts";
import {
  codeOf,
  createEnvironment,
  databaseUrl,
  deployRelease,
  type Harness,
  next,
  reconcilerLimits,
  startHarness,
  uploadRelease,
} from "./harness.ts";

test("JVM machines run the runner for their Java, at core's endpoint", () => {
  const options = { jvmImage: "ghcr.io/chunkzero/chunk-jvm:{java}" };
  const request = {
    environment_id: "env_1",
    request_id: "cap",
    workload: Workload.JVM,
    machine_profile: "default",
    release_id: "r1",
    app_id: "lobby",
    memory_mib: 512,
    java_version: 25,
  } as CapacityRow;
  expect(coreEndpoint("fdaa::1", 7071)).toBe("http://[fdaa::1]:7071");
  expect(coreEndpoint("10.0.0.2", 7070)).toBe("http://10.0.0.2:7070");
  const spec = (request: CapacityRow) =>
    capacityMachineSpec(options, request, { core: "http://[fdaa::1]:7071", credential: "secret" });

  expect(spec(request)).toMatchObject({
    image: "ghcr.io/chunkzero/chunk-jvm:25",
    env: {
      CHUNK_CORE_ENDPOINT: "http://[fdaa::1]:7071",
      CHUNK_JVM_CREDENTIAL: "secret",
      CHUNK_ENVIRONMENT_ID: "env_1",
      CHUNK_RELEASE_ID: "r1",
      CHUNK_APP_ID: "lobby",
      CHUNK_MACHINE_PROFILE: "default",
    },
  });
  expect(Object.keys(spec(request).env)).toHaveLength(6);
  expect(() => spec({ ...request, java_version: null })).toThrow("no JVM image");
  expect(() => capacityMachineSpec({ jvmImage: undefined }, request, { core: "", credential: "" })).toThrow(
    "no JVM image",
  );
});

describe.skipIf(!databaseUrl)("reconciler", () => {
  let h: Harness;
  const { provider, machines, volumes, boots, hooks, behaviour, runners } = fakeProvider();
  let options: ReconcilerOptions;
  let epoch = 0n;
  beforeAll(async () => {
    h = await startHarness();
    epoch = await takeLeadership(h.db);
    options = {
      provider,
      image: "chunk/environment:test",
      jvmImage: "chunk-jvm:{java}",
      managementUrl: h.url,
      // Room for every environment these tests run on one cell.
      cellMemoryMib: 1 << 20,
      cellsMax: 1000,
      cellDiskMib: 32_768,
      cellHeadroomPercent: 0,
      cellDrainSeconds: 3600,
      corePort: 7070,
      ...reconcilerLimits,
    };
  });
  afterAll(() => h.close());

  const pass = () => reconcile(h.deps, options, epoch);

  /** What the reconciler recorded for the environment's core. */
  async function coreOf(environmentId: string) {
    const [row] = await h.sql<
      { cell_id: string | null; core_running: boolean; slot_port: number | null; core_token: Uint8Array | null }[]
    >`select cell_id, core_running, slot_port, core_token from environments where id = ${environmentId}`;
    return row;
  }

  /** Records an attach of the cell's agent, which says where its cores listen. */
  async function attachCell(cellId: string, address = "10.0.1.1") {
    await h.sql`update cells set address = ${address}, instance_id = 'agent' where id = ${cellId}`;
  }

  /** A deployed environment whose core the reconciler placed and runs on an attached cell, attached as core. */
  async function running() {
    const { projectId, environmentId } = await createEnvironment(h);
    await deployRelease(h, projectId, environmentId, "r1");
    await pass();
    const placed = await coreOf(environmentId);
    const cellId = placed?.cell_id ?? "";
    await attachCell(cellId);
    const sealed = placed?.core_token ?? new Uint8Array();
    const token = new TextDecoder().decode(await h.keys.cipher.open(sealed, coreTokenContext(environmentId)));
    const client = h.client(EnvironmentService, token);
    const abort = new AbortController();
    const instanceId = crypto.randomUUID();
    const stream = client.attach({ instanceId, core: true, epoch: 1n }, { signal: abort.signal });
    const { lease, revision } = await next(stream[Symbol.asyncIterator]());
    const state = async () => (await h.client(ProjectService).getEnvironment({ environmentId })).environment?.state;
    const coreRunning = async () => (await coreOf(environmentId))?.core_running;
    return {
      projectId,
      environmentId,
      cellId,
      cellName:
        (await h.sql<{ machine_name: string }[]>`select machine_name from cells where id = ${cellId}`)[0]
          ?.machine_name ?? "",
      endpoint: coreEndpoint("10.0.1.1", placed?.slot_port ?? 0),
      coreRunning,
      token,
      client,
      instanceId,
      lease,
      revision,
      state,
      close: () => abort.abort(),
    };
  }

  function capacityRequest(env: Awaited<ReturnType<typeof running>>, requestId: string) {
    return {
      requestId,
      workload: Workload.JVM,
      machineProfile: "default",
      releaseId: "r1",
      appId: "lobby",
      lease: env.lease,
      credential: `machine/v1/${env.environmentId}/jvm/${requestId}/secret`,
    };
  }

  const nameOf = (environmentId: string, requestId: string, workload = Workload.JVM) =>
    capacityMachineName({ environment_id: environmentId, request_id: requestId, workload } as never);
  const idOf = (name: string) => machines.get(name)?.machine.id ?? "";

  /** Waits until some query is blocked on a lock; false when none was within two seconds. */
  async function lockWaited() {
    for (let tries = 0; tries < 100; tries++) {
      const [waiting] = await h.sql<{ count: bigint }[]>`
        select count(*) from pg_stat_activity where wait_event_type = 'Lock' and datname = current_database()`;
      if ((waiting?.count ?? 0n) > 0n) return true;
      await Bun.sleep(20);
    }
    return false;
  }

  async function until(condition: () => boolean) {
    for (let tries = 0; tries < 200 && !condition(); tries++) await Bun.sleep(50);
  }

  /** Runs a pass under the current epoch that `takeOver` supersedes, expecting it to stop at its next write. */
  async function supersededPass() {
    const stale = epoch;
    await expect(reconcile(h.deps, options, stale)).rejects.toThrow(Superseded);
  }
  async function takeOver() {
    epoch = await takeLeadership(h.db);
    await pass();
  }

  test("core runs on a cell with its own token and slot, beside the cell's function runner", async () => {
    const env = await running();
    expect(await env.coreRunning()).toBe(true);
    expect(env.cellName).toMatch(/^chunk-cell-[0-9a-f]{8}-\d+$/);
    const cell = machines.get(env.cellName);
    expect(cell?.machine.state).toBe("running");
    const [row] = await h.sql<{ token: Uint8Array; runner_endpoint: string; memory_mib: number }[]>`
      select token, runner_endpoint, memory_mib from cells where id = ${env.cellId}`;
    const token = new TextDecoder().decode(
      await h.keys.cipher.open(row?.token ?? new Uint8Array(), cellTokenContext(env.cellId)),
    );
    expect(cell?.spec).toEqual(cellSpec(options, { id: env.cellId, machine_name: env.cellName }, token));
    expect(cell?.spec).toMatchObject({
      command: ["/usr/local/bin/chunk-cell"],
      restart: true,
      labels: { "chunk.workload": "cell" },
    });
    expect(row?.memory_mib).toBe(options.cellMemoryMib - 256);
    expect(row?.runner_endpoint).toBe("http://runner:25570");
    expect(runners.get(env.cellName)?.command).toEqual(["/usr/local/bin/chunk-runner"]);
    const [slot] = await h.sql<{ slot_port: number; slot_uid: number }[]>`
      select slot_port, slot_uid from environments where id = ${env.environmentId}`;
    expect(slot?.slot_port).toBeGreaterThanOrEqual(7070);
    expect(slot?.slot_uid).toBe(100_000 + (slot?.slot_port ?? 0));
    expect(await env.state()).toBe(EnvironmentState.STARTING);
    env.close();
  });

  test("a cell machine that went missing is created again with the same token", async () => {
    const env = await running();
    const first = machines.get(env.cellName);
    machines.delete(env.cellName);
    await pass();
    const cell = machines.get(env.cellName);
    expect(cell?.machine.id).not.toBe(first?.machine.id);
    expect(cell?.machine.state).toBe("running");
    expect(cell?.spec.env.CHUNK_CELL_TOKEN).toBe(first?.spec.env.CHUNK_CELL_TOKEN ?? "");
    const [row] = await h.sql<{ machine_id: string }[]>`select machine_id from cells where id = ${env.cellId}`;
    expect(row?.machine_id).toBe(cell?.machine.id ?? "");
    expect(await env.coreRunning()).toBe(true);
    env.close();
  });

  test("capacity requests are durable intents the reconciler provisions and removes", async () => {
    const env = await running();
    const request = capacityRequest(env, "cap-1");
    expect((await env.client.ensureCapacity(request)).capacity?.state).toBe(CapacityState.PROVISIONING);
    expect((await env.client.ensureCapacity(request)).capacity?.state).toBe(CapacityState.PROVISIONING);
    expect(await codeOf(env.client.ensureCapacity({ ...request, appId: "hub" }))).toBe(Code.AlreadyExists);
    expect(await codeOf(env.client.ensureCapacity({ ...request, credential: "another" }))).toBe(Code.AlreadyExists);
    expect(await codeOf(env.client.ensureCapacity({ ...request, requestId: "cap-2", credential: "" }))).toBe(
      Code.InvalidArgument,
    );
    expect(await codeOf(env.client.ensureCapacity({ ...request, requestId: "cap-2", machineProfile: "huge" }))).toBe(
      Code.InvalidArgument,
    );
    // 3 is the reserved WORKLOAD_EXEC; without an app ID, only the workload check can refuse it.
    expect(
      await codeOf(env.client.ensureCapacity({ ...request, requestId: "cap-2", workload: 3 as Workload, appId: "" })),
    ).toBe(Code.InvalidArgument);
    await uploadRelease(
      h,
      env.projectId,
      "r-java",
      releaseArchive("r-java", undefined, { manifest: (m) => ({ ...m, java_version: 25.5 }) }),
    );
    expect(await codeOf(env.client.ensureCapacity({ ...request, requestId: "cap-2", releaseId: "r-java" }))).toBe(
      Code.FailedPrecondition,
    );

    // Extra machines wait while the cell's agent hasn't said where its cores listen.
    await attachCell(env.cellId, "");
    await pass();
    expect(machines.has(nameOf(env.environmentId, "cap-1"))).toBe(false);
    await attachCell(env.cellId);

    await pass();
    const ready = (await env.client.ensureCapacity(request)).capacity;
    expect(ready?.state).toBe(CapacityState.READY);
    const name = nameOf(env.environmentId, "cap-1");
    expect(ready?.machineId).toBe(idOf(name));
    const machine = machines.get(name);
    expect(machine?.spec).toMatchObject({
      image: "chunk-jvm:25",
      restart: false,
      env: { CHUNK_CORE_ENDPOINT: env.endpoint, CHUNK_JVM_CREDENTIAL: request.credential },
    });

    const [stored] = await h.sql<{ credential: Uint8Array }[]>`
      select credential from capacity_requests where environment_id = ${env.environmentId} and request_id = 'cap-1'`;
    const sealed = Buffer.from(stored?.credential ?? []);
    expect(sealed.includes(request.credential)).toBe(false);
    const open = (requestId: string) =>
      h.deps.keys.cipher.open(sealed, capacityCredentialContext(env.environmentId, requestId));
    expect(new TextDecoder().decode(await open("cap-1"))).toBe(request.credential);
    await expect(open("cap-2")).rejects.toThrow();

    const released = await env.client.releaseCapacity({ requestId: "cap-1", lease: env.lease });
    expect(released.capacity?.state).toBe(CapacityState.RELEASING);
    await pass();
    expect(machines.has(name)).toBe(false);
    expect((await env.client.ensureCapacity(request)).capacity?.state).toBe(CapacityState.RELEASED);

    // An ensure delayed past the release of its ID finds it released.
    const unknown = await env.client.releaseCapacity({ requestId: "never", lease: env.lease });
    expect(unknown.capacity?.state).toBe(CapacityState.RELEASED);
    const late = { ...capacityRequest(env, "never"), credential: "late" };
    expect((await env.client.ensureCapacity(late)).capacity?.state).toBe(CapacityState.RELEASED);
    await pass();
    expect(machines.has(name)).toBe(false);
    expect(machines.has(nameOf(env.environmentId, "never"))).toBe(false);
    env.close();
  });

  test("an exited JVM machine fails its request, and release waits for its removal", async () => {
    const env = await running();
    const request = capacityRequest(env, "cap-jvm");
    await env.client.ensureCapacity(request);
    await pass();
    const name = nameOf(env.environmentId, "cap-jvm");
    const first = machines.get(name)?.spec;
    await provider.stop(idOf(name));
    await pass();
    expect((await env.client.ensureCapacity(request)).capacity).toMatchObject({
      state: CapacityState.FAILED,
      message: "the JVM machine exited",
    });
    expect(machines.get(name)?.spec).toBe(first);
    expect(machines.get(name)?.machine.state).toBe("stopped");

    const release = () => env.client.releaseCapacity({ requestId: "cap-jvm", lease: env.lease });
    expect((await release()).capacity?.state).toBe(CapacityState.RELEASING);
    expect((await release()).capacity?.state).toBe(CapacityState.RELEASING);
    await pass();
    expect(machines.has(name)).toBe(false);
    expect((await release()).capacity?.state).toBe(CapacityState.RELEASED);
    env.close();
  });

  test("a started JVM machine that went missing fails its request and is not created again", async () => {
    const env = await running();
    const request = capacityRequest(env, "cap-missing");
    await env.client.ensureCapacity(request);
    await pass();
    const name = nameOf(env.environmentId, "cap-missing");
    machines.delete(name);
    await pass();
    expect((await env.client.ensureCapacity(request)).capacity).toMatchObject({
      state: CapacityState.FAILED,
      message: "the JVM machine went missing",
    });
    expect(machines.has(name)).toBe(false);
    expect(boots.get(name)).toBe(1);
    env.close();
  });

  test("a release racing a pass's start leaves no machine once RELEASED", async () => {
    const env = await running();
    const release = (requestId: string) => env.client.releaseCapacity({ requestId, lease: env.lease });
    // Released once the pass read the suspended machine, before it resumes it.
    await env.client.ensureCapacity(capacityRequest(env, "suspended"));
    await pass();
    const suspended = nameOf(env.environmentId, "suspended");
    await provider.suspend(idOf(suspended));
    hooks.status = async (id) => {
      if (id === suspended) await release("suspended");
    };
    // Released once the pass created the machine, before it saved and started it.
    await env.client.ensureCapacity(capacityRequest(env, "created"));
    const created = nameOf(env.environmentId, "created");
    hooks.create = async (id) => {
      if (id === created) await release("created");
    };
    // Released once the pass recorded the boot, while the start is under way.
    await env.client.ensureCapacity(capacityRequest(env, "starting"));
    const starting = nameOf(env.environmentId, "starting");
    hooks.start = async (name) => {
      if (name === starting) expect((await release("starting")).capacity?.state).toBe(CapacityState.RELEASING);
    };
    try {
      await pass();
    } finally {
      hooks.status = undefined;
      hooks.create = undefined;
      hooks.start = undefined;
    }
    expect(machines.get(suspended)?.machine.state).toBe("suspended");
    expect(machines.has(created)).toBe(false);
    await pass();
    for (const requestId of ["suspended", "created", "starting"]) {
      expect(machines.has(nameOf(env.environmentId, requestId))).toBe(false);
      expect((await release(requestId)).capacity?.state).toBe(CapacityState.RELEASED);
    }
    env.close();
  });

  test("a JVM machine created before a crash is adopted and boots once", async () => {
    const env = await running();
    const request = capacityRequest(env, "cap-crash");
    await env.client.ensureCapacity(request);
    // What a pass that crashed between creating the machine and saving its ID leaves behind.
    const [row] = await h.sql<CapacityRow[]>`
      select * from capacity_requests where environment_id = ${env.environmentId} and request_id = 'cap-crash'`;
    await provider.create(
      capacityMachineSpec(options, row as CapacityRow, { core: env.endpoint, credential: request.credential }),
    );
    const name = nameOf(env.environmentId, "cap-crash");
    const created = machines.get(name)?.spec;
    let boots = 0;
    hooks.start = (id) => {
      if (id === name) boots++;
    };
    try {
      await pass();
      await pass();
    } finally {
      hooks.start = undefined;
    }
    expect(machines.get(name)?.spec).toBe(created);
    expect(boots).toBe(1);
    expect((await env.client.ensureCapacity(request)).capacity).toMatchObject({
      state: CapacityState.READY,
      machineId: idOf(name),
    });
    env.close();
  });

  test("a new core instance takes over the previous one's requests under the same epoch and releases them under a new one", async () => {
    const env = await running();
    await env.client.ensureCapacity(capacityRequest(env, "cap-owned"));
    await pass();
    const name = nameOf(env.environmentId, "cap-owned");
    const attach = async (instanceId: string, epoch = 1n) => {
      const abort = new AbortController();
      const stream = env.client.attach({ instanceId, core: true, epoch }, { signal: abort.signal });
      const { lease } = await next(stream[Symbol.asyncIterator]());
      abort.abort();
      return lease;
    };
    const state = async () => {
      const [row] = await h.sql<{ state: CapacityState }[]>`
        select state from capacity_requests where environment_id = ${env.environmentId} and request_id = 'cap-owned'`;
      return row?.state;
    };
    const serving = async () =>
      (await h.sql<{ serving: boolean }[]>`select serving from environments where id = ${env.environmentId}`)[0]
        ?.serving;
    const listed = async (lease: bigint) =>
      (await env.client.listCapacity({ lease })).capacity.map(({ requestId, state }) => ({ requestId, state }));

    const first = await attach(env.instanceId);
    await env.client.reportStatus({ lease: first, sequence: 1n, serving: true });
    await pass();
    expect(await state()).toBe(CapacityState.READY);
    expect(machines.get(name)?.machine.state).toBe("running");

    // The next core on the same local store keeps the machines, and players keep being routed to it.
    const second = await attach(crypto.randomUUID());
    expect(await codeOf(env.client.listCapacity({ lease: first }))).toBe(Code.FailedPrecondition);
    expect(await listed(second)).toEqual([{ requestId: "cap-owned", state: CapacityState.READY }]);
    expect(await serving()).toBe(true);
    await pass();
    expect(await state()).toBe(CapacityState.READY);
    expect(machines.get(name)?.machine.state).toBe("running");

    // One that restored an earlier state doesn't.
    const restored = await attach(crypto.randomUUID(), 2n);
    expect(await serving()).toBe(false);
    expect(await state()).toBe(CapacityState.RELEASING);
    await pass();
    expect(await state()).toBe(CapacityState.RELEASED);
    expect(await listed(restored)).toEqual([]);
    expect(machines.has(name)).toBe(false);
    env.close();
  });

  test("only the reconciler holding the leader lock acts, and another takes over once it stops", async () => {
    const other = await startHarness();
    const fakes = [fakeProvider(), fakeProvider()];
    const reconcilers = fakes.map(({ provider }) =>
      startReconciler(other.deps, { ...options, provider, managementUrl: other.url }, databaseUrl ?? ""),
    );
    try {
      const { projectId, environmentId } = await createEnvironment(other);
      await deployRelease(other, projectId, environmentId, "r1");
      const acted = () =>
        fakes.map(({ machines }) =>
          [...machines.values()].some(({ spec }) => spec.labels["chunk.workload"] === "cell"),
        );
      await until(() => acted().some(Boolean));
      await Bun.sleep(100);
      expect(acted().filter(Boolean)).toHaveLength(1);

      await reconcilers[acted().indexOf(true)]?.stop();
      await notify(other.db, { kind: "environment", environmentId });
      await until(() => acted().every(Boolean));
      expect(acted()).toEqual([true, true]);
    } finally {
      await Promise.all(reconcilers.map((reconciler) => reconciler.stop()));
      await other.close();
    }
  });

  test("a leader superseded mid-pass saves and starts nothing, so its JVM machine boots once", async () => {
    const env = await running();
    const request = capacityRequest(env, "cap-stale");
    await env.client.ensureCapacity(request);
    const name = nameOf(env.environmentId, "cap-stale");
    let boots = 0;
    hooks.start = (id) => {
      if (id === name) boots++;
    };
    // Once the stale pass created the machine, a new leader adopts and starts it, and it exits.
    hooks.create = async (id) => {
      if (id !== name) return;
      hooks.create = undefined;
      await takeOver();
      await provider.stop(idOf(name));
    };
    try {
      await supersededPass();
      await pass();
    } finally {
      hooks.start = undefined;
      hooks.create = undefined;
    }
    expect(boots).toBe(1);
    expect((await env.client.ensureCapacity(request)).capacity).toMatchObject({
      state: CapacityState.FAILED,
      message: "the JVM machine exited",
    });
    env.close();
  });

  test("a JVM boot recorded before its leader was superseded is the only one", async () => {
    const env = await running();
    const request = capacityRequest(env, "boot-once");
    await env.client.ensureCapacity(request);
    const name = nameOf(env.environmentId, "boot-once");
    // The boot is committed and the start under way when a new leader takes over and finds the machine not running.
    hooks.start = async (started) => {
      if (started !== name) return;
      hooks.start = undefined;
      await takeOver();
    };
    try {
      await supersededPass();
    } finally {
      hooks.start = undefined;
    }
    // The new leader may already have removed the machine, and then the superseded start boots nothing.
    const booted = boots.get(name) ?? 0;
    expect(booted).toBeLessThanOrEqual(1);
    expect((await env.client.ensureCapacity(request)).capacity).toMatchObject({
      state: CapacityState.FAILED,
      message: "the JVM machine exited",
    });
    await pass();
    expect(boots.get(name) ?? 0).toBe(booted);
    expect(machines.has(name)).toBe(false);
    env.close();
  });

  test("a start under way when its released machine is torn down boots nothing", async () => {
    const env = await running();
    await env.client.ensureCapacity(capacityRequest(env, "start-late"));
    const name = nameOf(env.environmentId, "start-late");
    hooks.start = async (started) => {
      if (started !== name) return;
      hooks.start = undefined;
      await env.client.releaseCapacity({ requestId: "start-late", lease: env.lease });
      await takeOver();
    };
    try {
      await supersededPass();
    } finally {
      hooks.start = undefined;
    }
    expect(machines.has(name)).toBe(false);
    expect(boots.get(name)).toBeUndefined();
    const released = await env.client.releaseCapacity({ requestId: "start-late", lease: env.lease });
    expect(released.capacity?.state).toBe(CapacityState.RELEASED);
    env.close();
  });

  test("a cell machine and volume no longer recorded are swept, and recorded cells are kept", async () => {
    const env = await running();
    const name = cellMachineName("gone", 999n);
    await provider.create(cellSpec(options, { id: "cell_gone", machine_name: name }, "token"));
    expect(volumes.has(name)).toBe(true);
    await pass();
    expect(machines.has(name)).toBe(false);
    expect(volumes.has(name)).toBe(false);
    expect(machines.get(env.cellName)?.machine.state).toBe("running");
    env.close();
  });

  test("a create that finishes after its request was released never starts, and a later pass sweeps it", async () => {
    const env = await running();
    const release = (requestId: string) => env.client.releaseCapacity({ requestId, lease: env.lease });
    const started: string[] = [];
    hooks.start = (id) => {
      started.push(id);
    };
    /** Releases the request and tears it down while its machine's create is under way. */
    const releasedDuringCreate = async (requestId: string, newLeader: boolean) => {
      await env.client.ensureCapacity(capacityRequest(env, requestId));
      const name = nameOf(env.environmentId, requestId);
      hooks.creating = async (id) => {
        if (id !== name) return;
        hooks.creating = undefined;
        await release(requestId);
        if (newLeader) epoch = await takeLeadership(h.db);
        await pass();
      };
      return name;
    };
    try {
      // Under a new leader, and the stale create's reply is lost.
      const lost = await releasedDuringCreate("late-lost", true);
      hooks.create = (id) => {
        if (id === lost) throw new Error("connection reset");
      };
      const stale = epoch;
      await expect(reconcile(h.deps, options, stale)).rejects.toThrow(Superseded);
      expect(machines.get(lost)?.machine.state).toBe("stopped");
      expect((await release("late-lost")).capacity?.state).toBe(CapacityState.RELEASED);

      // Under the same leader, whose destroy of the machine it could not save fails.
      const unsaved = await releasedDuringCreate("late-unsaved", false);
      hooks.destroy = (name) => {
        if (name === unsaved && machines.has(name)) throw new Error("engine unavailable");
      };
      await pass();
      expect(machines.has(lost)).toBe(false);
      expect(machines.get(unsaved)?.machine.state).toBe("stopped");
      expect((await release("late-unsaved")).capacity?.state).toBe(CapacityState.RELEASED);
      hooks.destroy = undefined;
      await pass();
      expect(machines.has(unsaved)).toBe(false);
      expect(started.filter((id) => id === lost || id === unsaved)).toEqual([]);
    } finally {
      hooks.start = undefined;
      hooks.creating = undefined;
      hooks.create = undefined;
      hooks.destroy = undefined;
    }
    env.close();
  });

  test("a create whose reply was lost fails the request and its machine is removed by name", async () => {
    const env = await running();
    const name = nameOf(env.environmentId, "cap-4");
    hooks.create = (id) => {
      if (id === name) throw new Error("connection reset");
    };
    await env.client.ensureCapacity(capacityRequest(env, "cap-4"));
    await pass();
    hooks.create = undefined;
    expect(machines.has(name)).toBe(true);
    expect((await env.client.ensureCapacity(capacityRequest(env, "cap-4"))).capacity?.state).toBe(CapacityState.FAILED);
    await pass();
    expect(machines.has(name)).toBe(false);
    env.close();
  });

  test("an idle report stops core only for the current revision, and a wake runs it again", async () => {
    const env = await running();
    const report = (sequence: bigint, desiredRevision: bigint) =>
      env.client.reportStatus({
        lease: env.lease,
        sequence,
        desiredRevision,
        serving: true,
        readyToSuspend: true,
      });

    await report(1n, env.revision - 1n);
    await pass();
    expect(await env.state()).toBe(EnvironmentState.RUNNING);

    expect(await env.coreRunning()).toBe(true);

    await report(2n, env.revision);
    await pass();
    expect(await env.state()).toBe(EnvironmentState.SUSPENDED);
    expect(await env.coreRunning()).toBe(false);
    const [{ revision } = { revision: 0n }] = await h.sql<{ revision: bigint }[]>`
      select revision from cells where id = ${env.cellId}`;

    // A wake advances the environment's revision, which the idle report no longer matches.
    await h.sql`update environments set revision = revision + 1 where id = ${env.environmentId}`;
    await pass();
    expect(await env.coreRunning()).toBe(true);
    expect(await env.state()).toBe(EnvironmentState.STARTING);
    const [cell] = await h.sql<{ revision: bigint }[]>`select revision from cells where id = ${env.cellId}`;
    expect(cell?.revision).toBeGreaterThan(revision);
    env.close();
  });

  test("a provider that stops machines on suspend fails their JVM requests, which are torn down while asleep", async () => {
    const env = await running();
    await env.client.ensureCapacity(capacityRequest(env, "stops"));
    await pass();
    const name = nameOf(env.environmentId, "stops");
    expect(machines.get(name)?.machine.state).toBe("running");
    await env.client.reportStatus({
      lease: env.lease,
      sequence: 1n,
      desiredRevision: env.revision,
      serving: true,
      readyToSuspend: true,
    });
    behaviour.suspendStops = true;
    try {
      await pass();
      expect(await env.state()).toBe(EnvironmentState.SUSPENDED);
      expect((await env.client.ensureCapacity(capacityRequest(env, "stops"))).capacity).toMatchObject({
        state: CapacityState.FAILED,
        message: "the JVM machine stopped while its environment was suspended",
      });
      await pass();
      expect(machines.has(name)).toBe(false);
      expect(await env.state()).toBe(EnvironmentState.SUSPENDED);
    } finally {
      behaviour.suspendStops = false;
    }
    env.close();
  });

  test("a request core releases while its suspension is under way is torn down before the suspension ends", async () => {
    const reconciler = createReconciler(h.deps, { ...options, concurrency: 1 });
    const env = await running();
    await env.client.ensureCapacity(capacityRequest(env, "suspending"));
    await env.client.ensureCapacity(capacityRequest(env, "stopping"));
    await pass();
    const suspending = nameOf(env.environmentId, "suspending");
    const name = nameOf(env.environmentId, "stopping");
    await env.client.reportStatus({
      lease: env.lease,
      sequence: 1n,
      desiredRevision: env.revision,
      serving: true,
      readyToSuspend: true,
    });
    // Core, going to sleep, releases capacity and waits, up to a bound, for the release to finish while another of
    // its machines is being suspended.
    let waitedMs: number | undefined;
    hooks.suspend = async (suspended) => {
      if (suspended !== suspending) return;
      const started = Date.now();
      await env.client.releaseCapacity({ requestId: "stopping", lease: env.lease });
      // What the release's notification schedules.
      void reconciler.pass(epoch, [env.environmentId]);
      while (Date.now() - started < 2000) {
        const released = await env.client.releaseCapacity({ requestId: "stopping", lease: env.lease });
        if (released.capacity?.state === CapacityState.RELEASED) {
          waitedMs = Date.now() - started;
          break;
        }
        await Bun.sleep(20);
      }
    };
    behaviour.suspendStops = true;
    try {
      await reconciler.pass(epoch, [env.environmentId]);
      await reconciler.idle();
    } finally {
      hooks.suspend = undefined;
      behaviour.suspendStops = false;
    }
    expect(waitedMs).toBeLessThan(1000);
    expect(machines.has(name)).toBe(false);
    expect(await env.coreRunning()).toBe(false);
    env.close();
  });

  test("a JVM machine found stopped while its environment sleeps fails its request, however its suspension ended", async () => {
    const env = await running();
    await env.client.ensureCapacity(capacityRequest(env, "cut-short"));
    await env.client.ensureCapacity(capacityRequest(env, "paused"));
    await pass();
    const stopped = nameOf(env.environmentId, "cut-short");
    const paused = nameOf(env.environmentId, "paused");
    await env.client.reportStatus({
      lease: env.lease,
      sequence: 1n,
      desiredRevision: env.revision,
      serving: true,
      readyToSuspend: true,
    });
    // A suspension that stopped the machine, but whose reply never arrived.
    hooks.suspend = async (name) => {
      if (name !== stopped) return;
      await provider.stop(idOf(name));
      throw new Error("connection reset");
    };
    await pass();
    hooks.suspend = undefined;
    // The failed suspension holds up neither the other machine's nor core's.
    expect(machines.get(paused)?.machine.state).toBe("suspended");
    expect(await env.coreRunning()).toBe(false);
    await pass();
    expect(await env.state()).toBe(EnvironmentState.SUSPENDED);
    expect((await env.client.ensureCapacity(capacityRequest(env, "cut-short"))).capacity).toMatchObject({
      state: CapacityState.FAILED,
      message: "the JVM machine stopped while its environment was suspended",
    });
    expect((await env.client.ensureCapacity(capacityRequest(env, "paused"))).capacity?.state).toBe(CapacityState.READY);
    await pass();
    expect(machines.has(stopped)).toBe(false);
    expect(machines.get(paused)?.machine.state).toBe("suspended");
    env.close();
  });

  test("a due alarm wakes a suspended environment, but not after a newer alarm replaced it", async () => {
    const env = await running();
    await env.client.ensureCapacity(capacityRequest(env, "alarm"));
    await pass();
    const jvm = nameOf(env.environmentId, "alarm");
    await env.client.reportStatus({
      lease: env.lease,
      sequence: 1n,
      desiredRevision: env.revision,
      readyToSuspend: true,
    });
    await pass();
    expect(await env.state()).toBe(EnvironmentState.SUSPENDED);

    const now = BigInt(Math.floor(Date.now() / 1000));
    const alarm = (generation: bigint, seconds: bigint) =>
      env.client.setWakeAlarm({ lease: env.lease, epoch: 1n, generation, dueTime: { seconds } });
    await alarm(1n, now - 1n);
    // The pass reads the due alarm, then a newer one replaces it before the pass fires it.
    hooks.status = async (id) => {
      if (id !== jvm) return;
      hooks.status = undefined;
      await alarm(2n, now + 3600n);
    };
    await pass();
    await pass();
    expect(await env.state()).toBe(EnvironmentState.SUSPENDED);

    await alarm(3n, now - 1n);
    await pass();
    await pass();
    expect(await env.state()).toBe(EnvironmentState.STARTING);
    expect(await env.coreRunning()).toBe(true);
    env.close();
  });

  test("a delete while core is being placed leaves no token or core", async () => {
    const { projectId, environmentId } = await createEnvironment(h);
    await deployRelease(h, projectId, environmentId, "r1");
    let passing: Promise<void> | undefined;
    await h.sql.begin(async (tx) => {
      // This lock holds back placement, which locks the row before it issues a token.
      await tx`select 1 from environments where id = ${environmentId} for no key update`;
      passing = pass();
      await lockWaited();
      await tx`delete from environments where id = ${environmentId}`;
    });
    await passing;
    await pass();
    const [tokens] = await h.sql<{ count: bigint }[]>`
      select count(*) from api_tokens where environment_id = ${environmentId}`;
    expect(tokens?.count).toBe(0n);
  });

  test("a late activity report during an extra machine status lookup prevents both suspensions", async () => {
    const env = await running();
    try {
      await env.client.ensureCapacity(capacityRequest(env, "late-activity"));
      await pass();
      const extraName = nameOf(env.environmentId, "late-activity");
      const report = {
        lease: env.lease,
        desiredRevision: env.revision,
        serving: true,
      };
      await env.client.reportStatus({ ...report, sequence: 1n, readyToSuspend: true });

      // The extra machine's lookup happens after the conditional idle update has committed.
      hooks.status = async (id) => {
        if (id !== extraName) return;
        hooks.status = undefined;
        await env.client.reportStatus({ ...report, sequence: 2n, readyToSuspend: false, onlinePlayers: 1 });
      };
      await pass();

      const [activity] = await h.sql`
        select report_sequence, ready_to_suspend, online_players
        from environments where id = ${env.environmentId}`;
      expect(activity).toEqual({ report_sequence: 2n, ready_to_suspend: false, online_players: 1 });
      expect({ core: await env.coreRunning(), extra: machines.get(extraName)?.machine.state }).toEqual({
        core: true,
        extra: "running",
      });
    } finally {
      hooks.status = undefined;
      env.close();
    }
  });

  /** Puts `env` to sleep, firing a due alarm that wakes it on the next pass. */
  async function asleepWithAlarm(env: Awaited<ReturnType<typeof running>>) {
    await env.client.reportStatus({
      lease: env.lease,
      sequence: 1n,
      desiredRevision: env.revision,
      serving: true,
      readyToSuspend: true,
    });
    const now = BigInt(Math.floor(Date.now() / 1000));
    await env.client.setWakeAlarm({ lease: env.lease, epoch: 1n, generation: 1n, dueTime: { seconds: now - 1n } });
    await pass();
    expect(await env.coreRunning()).toBe(false);
  }

  /** Attaches a new core instance and reports that it serves. */
  async function successor(env: Awaited<ReturnType<typeof running>>, signal: AbortSignal) {
    const stream = env.client.attach({ instanceId: crypto.randomUUID(), core: true, epoch: 1n }, { signal });
    const { lease, revision } = await next(stream[Symbol.asyncIterator]());
    await env.client.reportStatus({
      lease,
      sequence: 1n,
      desiredRevision: revision,
      serving: true,
    });
  }

  test("a woken core's predecessor no longer serves or reports, and its successor's report runs it", async () => {
    const env = await running();
    await asleepWithAlarm(env);
    await pass();
    expect(await env.coreRunning()).toBe(true);
    expect(await env.state()).toBe(EnvironmentState.STARTING);
    await env.client.reportStatus({ lease: env.lease, sequence: 2n, desiredRevision: env.revision, serving: true });
    const [row] = await h.sql<{ serving: boolean }[]>`
      select serving from environments where id = ${env.environmentId}`;
    expect(row?.serving).toBe(false);
    const abort = new AbortController();
    await successor(env, abort.signal);
    expect(await env.state()).toBe(EnvironmentState.RUNNING);
    abort.abort();
    env.close();
  });

  test("a successor that attached while its core was being woken keeps serving", async () => {
    const env = await running();
    await asleepWithAlarm(env);
    const abort = new AbortController();
    hooks.status = async (name) => {
      if (name !== env.cellName) return;
      hooks.status = undefined;
      await successor(env, abort.signal);
    };
    try {
      await createReconciler(h.deps, options).pass(epoch, [env.environmentId]);
    } finally {
      hooks.status = undefined;
    }
    const [row] = await h.sql<{ serving: boolean }[]>`
      select serving from environments where id = ${env.environmentId}`;
    expect(row?.serving).toBe(true);
    expect(await env.state()).toBe(EnvironmentState.RUNNING);
    abort.abort();
    env.close();
  });

  test("a core its cell reports crashed stops serving until its successor reports", async () => {
    const env = await running();
    await env.client.reportStatus({ lease: env.lease, sequence: 1n, desiredRevision: env.revision, serving: true });
    expect(await env.state()).toBe(EnvironmentState.RUNNING);
    await h.sql`
      insert into cell_cores (cell_id, environment_id, state, failures, resident_bytes, cpu_micros, disk_bytes,
        upload_lag_bytes, message, exit_reason)
      values (${env.cellId}, ${env.environmentId}, ${CoreState.BACKOFF}, 1, 0, 0, 0, 0, '', 2)`;
    try {
      await pass();
      const [row] = await h.sql<{ serving: boolean }[]>`
        select serving from environments where id = ${env.environmentId}`;
      expect(row?.serving).toBe(false);
      expect(await env.coreRunning()).toBe(true);
      const abort = new AbortController();
      await successor(env, abort.signal);
      const [after] = await h.sql<{ serving: boolean }[]>`
        select serving from environments where id = ${env.environmentId}`;
      expect(after?.serving).toBe(true);
      abort.abort();
    } finally {
      await h.sql`delete from cell_cores where environment_id = ${env.environmentId}`;
    }
    env.close();
  });

  test("a slow environment does not hold up another's progress", async () => {
    const reconciler = createReconciler(h.deps, options);
    const envs = [await running(), await running()];
    for (const env of envs) await env.client.ensureCapacity(capacityRequest(env, "slow"));
    const [slow, quick] = envs.map(({ environmentId }) => nameOf(environmentId, "slow"));
    let unblock = () => {};
    const blocked = new Promise<void>((resolve) => {
      unblock = resolve;
    });
    hooks.creating = async (name) => {
      if (name === slow) await blocked;
    };
    try {
      const passing = reconciler.pass(
        epoch,
        envs.map(({ environmentId }) => environmentId),
      );
      await until(() => machines.get(quick ?? "")?.machine.state === "running");
      expect(machines.get(quick ?? "")?.machine.state).toBe("running");
      expect(machines.has(slow ?? "")).toBe(false);
      unblock();
      await passing;
    } finally {
      hooks.creating = undefined;
    }
    expect(machines.get(slow ?? "")?.machine.state).toBe("running");
    for (const env of envs) env.close();
  });

  test("an environment never has two operations in flight, while others run alongside it", async () => {
    const reconciler = createReconciler(h.deps, options);
    const envs = [await running(), await running()];
    for (const env of envs) await env.client.ensureCapacity(capacityRequest(env, "overlap"));
    const prefixes = envs.map(({ environmentId }) => `chunk-${environmentId.replaceAll("_", "-")}-`);
    const inFlight = new Map<string, number>();
    let most = 0;
    let alongside = 0;
    const track = async (name: string) => {
      const prefix = prefixes.find((prefix) => name.startsWith(prefix));
      if (!prefix) return;
      inFlight.set(prefix, (inFlight.get(prefix) ?? 0) + 1);
      most = Math.max(most, ...inFlight.values());
      alongside = Math.max(alongside, [...inFlight.values()].filter((count) => count > 0).length);
      await Bun.sleep(20);
      inFlight.set(prefix, (inFlight.get(prefix) ?? 0) - 1);
    };
    hooks.status = hooks.creating = hooks.start = track;
    try {
      const ids = envs.map(({ environmentId }) => environmentId);
      await Promise.all([reconciler.pass(epoch, ids), reconciler.pass(epoch, ids), reconciler.pass(epoch)]);
    } finally {
      hooks.status = hooks.creating = hooks.start = undefined;
    }
    expect(most).toBe(1);
    expect(alongside).toBe(2);
    for (const env of envs) {
      expect(machines.get(nameOf(env.environmentId, "overlap"))?.machine.state).toBe("running");
      env.close();
    }
  });

  test("a full pool keeps to its limit and serves queued environments before rescheduled ones", async () => {
    const reconciler = createReconciler(h.deps, { ...options, concurrency: 2 });
    const envs: Awaited<ReturnType<typeof running>>[] = [];
    for (let i = 0; i < 5; i++) envs.push(await running());
    for (const env of envs) await env.client.ensureCapacity(capacityRequest(env, "pool"));
    const ids = envs.map(({ environmentId }) => environmentId);
    await reconciler.pass(epoch, ids);
    const [hot0, hot1, first, second, last] = ids as [string, string, string, string, string];
    const idByCore = new Map(ids.map((id) => [nameOf(id, "pool"), id]));
    // The first two queued runs hold their slots until let go, so a freed slot can only go to the next in line.
    const gates = new Map([first, second].map((id) => [id, Promise.withResolvers<void>()]));
    const served = new Map<string, number>();
    const reschedules: Promise<void>[] = [];
    let active = 0;
    let most = 0;
    let hotRuns = 0;
    // Each run looks up its JVM machine once; the busy environments ask for another run every time they get one.
    hooks.status = async (name) => {
      const id = idByCore.get(name);
      if (!id) return;
      most = Math.max(most, ++active);
      if (id === hot0 || id === hot1) {
        hotRuns++;
        if (!served.has(last) && reschedules.length < 20) reschedules.push(reconciler.pass(epoch, [id]));
        await Bun.sleep(20);
      } else {
        served.set(id, hotRuns);
        await gates.get(id)?.promise;
      }
      active--;
    };
    try {
      const passing = reconciler.pass(epoch, ids);
      await until(() => served.has(first) && served.has(second));
      gates.get(first)?.resolve();
      await until(() => served.has(last));
      gates.get(second)?.resolve();
      await passing;
      await Promise.all(reschedules);
    } finally {
      for (const gate of gates.values()) gate.resolve();
      hooks.status = undefined;
    }
    expect(most).toBe(2);
    expect([...served.values()]).toEqual([2, 2, 2]);
    for (const env of envs) env.close();
  });

  test("a request with no room retries with backoff, and fails once there was none for the bound", async () => {
    const reconciler = createReconciler(h.deps, { ...options, capacityRetryMs: 300 });
    const env = await running();
    const pass = () => reconciler.pass(epoch, [env.environmentId]);
    const capacity = async (requestId: string) =>
      (await env.client.ensureCapacity(capacityRequest(env, requestId))).capacity;
    const full = nameOf(env.environmentId, "no-room");
    const later = nameOf(env.environmentId, "room-later");
    await capacity("no-room");
    await capacity("room-later");
    const attempts = new Map<string, number>();
    const room = new Set<string>();
    hooks.creating = (name) => {
      attempts.set(name, (attempts.get(name) ?? 0) + 1);
      if ((name === full || name === later) && !room.has(name)) throw new NoCapacityError();
    };
    try {
      await pass();
      expect(await capacity("no-room")).toMatchObject({ state: CapacityState.PROVISIONING });
      // Backing off: no attempt until the retry is due.
      await pass();
      expect(attempts.get(full)).toBe(1);
      room.add(later);
      await Bun.sleep(350);
      await pass();
    } finally {
      hooks.creating = undefined;
    }
    expect(attempts.get(full)).toBe(2);
    expect(await capacity("no-room")).toMatchObject({
      state: CapacityState.FAILED,
      message: new NoCapacityError().message,
    });
    expect(await capacity("room-later")).toMatchObject({ state: CapacityState.READY, machineId: idOf(later) });
    expect(machines.has(full)).toBe(false);
    env.close();
  });

  test("a teardown that hangs or fails holds up neither other machines nor core, and is retried later", async () => {
    const reconciler = createReconciler(h.deps, { ...options, timeouts: { startMs: 100, callMs: 100 } });
    const env = await running();
    const state = async (requestId: string) =>
      (await env.client.ensureCapacity(capacityRequest(env, requestId))).capacity?.state;
    const released = ["hangs", "fails", "removed"];
    for (const requestId of released) await env.client.ensureCapacity(capacityRequest(env, requestId));
    await pass();
    for (const requestId of released) await env.client.releaseCapacity({ requestId, lease: env.lease });
    await env.client.ensureCapacity(capacityRequest(env, "fresh"));
    const [hangs, fails, removed] = released.map((requestId) => nameOf(env.environmentId, requestId));
    const hung = Promise.withResolvers<void>();
    let attempts = 0;
    hooks.destroy = async (name) => {
      if (name === hangs) await hung.promise;
      if (name === fails) {
        attempts++;
        throw new Error("host unreachable");
      }
    };
    try {
      await reconciler.pass(epoch, [env.environmentId]);
      // Backing off, so an immediate run leaves them alone.
      await reconciler.pass(epoch, [env.environmentId]);
      expect(attempts).toBe(1);
      expect(machines.has(hangs ?? "")).toBe(true);
      expect(machines.has(fails ?? "")).toBe(true);
      expect(machines.has(removed ?? "")).toBe(false);
      expect(await state("hangs")).toBe(CapacityState.RELEASING);
      expect(await state("removed")).toBe(CapacityState.RELEASED);
      expect(await state("fresh")).toBe(CapacityState.READY);
      // The same reconciler retries them once they have backed off, while the hung removal is still under way.
      hooks.destroy = undefined;
      await Bun.sleep(1050);
      await reconciler.pass(epoch, [env.environmentId]);
      for (const requestId of released) {
        expect(machines.has(nameOf(env.environmentId, requestId))).toBe(false);
        expect(await state(requestId)).toBe(CapacityState.RELEASED);
      }
    } finally {
      hooks.destroy = undefined;
      hung.resolve();
    }
    env.close();
  });

  test("a create that timed out is retried, and one finishing late makes no second machine", async () => {
    const reconciler = createReconciler(h.deps, {
      ...options,
      timeouts: { startMs: 100, callMs: 100 },
      capacityRetryMs: 500,
    });
    const env = await running();
    const pass = () => reconciler.pass(epoch, [env.environmentId]);
    const request = capacityRequest(env, "slow-create");
    await env.client.ensureCapacity(request);
    const name = nameOf(env.environmentId, "slow-create");
    let finish = () => {};
    const late = new Promise<void>((resolve) => {
      finish = resolve;
    });
    let creates = 0;
    hooks.creating = async (created) => {
      if (created !== name) return;
      creates++;
      if (creates === 1) await late;
    };
    try {
      await pass();
      expect((await env.client.ensureCapacity(request)).capacity?.state).toBe(CapacityState.PROVISIONING);
      expect(machines.has(name)).toBe(false);
      await Bun.sleep(550);
      // The retry creates the machine while the first create is still under way, which then finds it.
      await pass();
      finish();
      await Bun.sleep(10);
      await pass();
    } finally {
      hooks.creating = undefined;
    }
    expect(creates).toBe(2);
    expect(boots.get(name)).toBe(1);
    expect((await env.client.ensureCapacity(request)).capacity).toMatchObject({
      state: CapacityState.READY,
      machineId: idOf(name),
    });
    env.close();
  });

  test("a JVM resume that timed out is never repeated, and its late landing is torn down with the request", async () => {
    const reconciler = createReconciler(h.deps, {
      ...options,
      timeouts: { startMs: 100, callMs: 100 },
      capacityRetryMs: 300,
    });
    const env = await running();
    const pass = () => reconciler.pass(epoch, [env.environmentId]);
    const request = capacityRequest(env, "slow-resume");
    const release = () => env.client.releaseCapacity({ requestId: "slow-resume", lease: env.lease });
    await env.client.ensureCapacity(request);
    await pass();
    const name = nameOf(env.environmentId, "slow-resume");
    await provider.suspend(idOf(name));
    let finish = () => {};
    const late = new Promise<void>((resolve) => {
      finish = resolve;
    });
    let starts = 0;
    hooks.start = async (started) => {
      if (started !== name) return;
      starts++;
      if (starts === 1) await late;
    };
    try {
      await pass();
      expect(machines.get(name)?.machine.state).toBe("suspended");
      await Bun.sleep(350);
      // Repeating the resume would let the first one land after the JVM exited and boot it again.
      await pass();
      expect(starts).toBe(1);
      expect((await env.client.ensureCapacity(request)).capacity).toMatchObject({
        state: CapacityState.FAILED,
        message: "the JVM machine did not resume",
      });
      finish();
      await until(() => machines.get(name)?.machine.state === "running");
      expect((await release()).capacity?.state).toBe(CapacityState.RELEASING);
      await pass();
    } finally {
      hooks.start = undefined;
    }
    expect(machines.has(name)).toBe(false);
    expect(boots.get(name)).toBe(1);
    expect((await release()).capacity?.state).toBe(CapacityState.RELEASED);
    env.close();
  });

  test("a resume that lands after timing out is seen running, so the next suspension resumes as usual", async () => {
    const reconciler = createReconciler(h.deps, {
      ...options,
      timeouts: { startMs: 100, callMs: 100 },
      capacityRetryMs: 300,
    });
    const env = await running();
    const pass = () => reconciler.pass(epoch, [env.environmentId]);
    const request = capacityRequest(env, "late-resume");
    const state = async () => (await env.client.ensureCapacity(request)).capacity?.state;
    await env.client.ensureCapacity(request);
    await pass();
    const name = nameOf(env.environmentId, "late-resume");
    const machine = () => machines.get(name)?.machine;
    let held: Promise<void> | undefined;
    hooks.start = async (started) => {
      if (started !== name || !held) return;
      const landing = held;
      held = undefined;
      await landing;
    };
    /** Suspends the machine, times out its resume, then lets that resume land once the backoff has passed. */
    const resumeLate = async () => {
      await provider.suspend(machine()?.id ?? "");
      const landing = Promise.withResolvers<void>();
      held = landing.promise;
      await pass();
      expect(machine()?.state).toBe("suspended");
      landing.resolve();
      await until(() => machine()?.state === "running");
      await Bun.sleep(350);
    };
    const report = (sequence: bigint, readyToSuspend: boolean) =>
      env.client.reportStatus({
        lease: env.lease,
        sequence,
        desiredRevision: env.revision,
        serving: true,
        readyToSuspend,
        onlinePlayers: readyToSuspend ? 0 : 1,
      });
    try {
      // Seen running by a normal run.
      await resumeLate();
      await pass();
      await provider.suspend(machine()?.id ?? "");
      await pass();
      expect(machine()?.state).toBe("running");
      expect(await state()).toBe(CapacityState.READY);

      // Seen running right before an idle suspension, which may then be resumed.
      await resumeLate();
      await report(1n, true);
      await pass();
      expect(machine()?.state).toBe("suspended");
    } finally {
      hooks.start = undefined;
    }
    const [row] = await h.sql<{ resuming: boolean; state: number }[]>`
      select resuming, state from capacity_requests
      where environment_id = ${env.environmentId} and request_id = 'late-resume'`;
    expect(row).toEqual({ resuming: false, state: CapacityState.READY });
    expect(boots.get(name)).toBe(1);
    // Woken, core is a new process, which the stopped one's machines can't join.
    await report(2n, false);
    await pass();
    expect(await state()).toBe(CapacityState.RELEASING);
    env.close();
  });

  test("deleting an environment revokes its token and removes its machines, then its log objects once no fork restores from them", async () => {
    const env = await running();
    env.close();
    await h.client(ProjectService).deleteEnvironment({ environmentId: env.environmentId });
    expect(await env.state()).toBe(EnvironmentState.DELETING);
    expect(await codeOf(env.client.reportUsage({}))).toBe(Code.Unauthenticated);
    const deleted: string[] = [];
    let unavailable = true;
    let calls = 0;
    const logStore = {
      grant: () => Promise.reject(new Error("unused")),
      readGrant: () => Promise.reject(new Error("unused")),
      async deleteEnvironment(environmentId: string) {
        calls++;
        if (unavailable) throw new Error("log store unavailable");
        deleted.push(environmentId);
      },
    };
    // The cell's agent still reports the core, so its log stays.
    const [cell] = await h.sql<{ revision: bigint }[]>`select revision from cells where id = ${env.cellId}`;
    await h.sql`
      insert into cell_cores (cell_id, environment_id, state, failures, resident_bytes, cpu_micros, disk_bytes,
        upload_lag_bytes, message, exit_reason)
      values (${env.cellId}, ${env.environmentId}, ${CoreState.REMOVING}, 0, 0, 0, 0, 0, '', 0)`;
    await h.sql`update cells set reported_revision = ${cell?.revision ?? 0n} where id = ${env.cellId}`;
    // Other environments' changes may advance the cell's revision; its agent applies and reports them.
    const caughtUp = () => h.sql`update cells set reported_revision = revision where id = ${env.cellId}`;
    await reconcile({ ...h.deps, logStore }, options, epoch);
    expect(calls).toBe(0);
    expect(await env.state()).toBe(EnvironmentState.DELETING);
    await h.sql`delete from cell_cores where environment_id = ${env.environmentId}`;
    await caughtUp();
    await reconcile({ ...h.deps, logStore }, options, epoch);
    expect(calls).toBe(1);
    expect(await env.state()).toBe(EnvironmentState.DELETING);
    unavailable = false;
    await h.sql`
      insert into environments (id, project_id, name, state, sleeping_ping, forked_from_environment_id)
      select 'env_fork', project_id, 'fork', ${EnvironmentState.PENDING}, 1, id from environments
      where id = ${env.environmentId}`;
    await caughtUp();
    await reconcile({ ...h.deps, logStore }, options, epoch);
    expect(deleted).toEqual([]);
    await h.sql`update environments set epoch = 1 where id = 'env_fork'`;
    await caughtUp();
    await reconcile({ ...h.deps, logStore }, options, epoch);
    expect(deleted).toContain(env.environmentId);
    expect(await codeOf(env.state())).toBe(Code.NotFound);
  });
});
