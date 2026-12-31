import { afterAll, beforeAll, describe, expect, test } from "bun:test";

import { Code } from "@connectrpc/connect";

import { ensureGatewayToken } from "../src/auth/tokens.ts";
import { coreTokenContext } from "../src/cells/store.ts";
import { randomToken } from "../src/crypto.ts";
import { reconcile, type ReconcilerOptions, takeLeadership } from "../src/environments/reconciler.ts";
import { gatewayCredential } from "../src/gateway/routes.ts";
import { wakesPerMinute } from "../src/gateway/service.ts";
import { LogSeverity, LogSource, SleepingPingMode } from "../src/gen/chunk/management/v1/common_pb.ts";
import { EnvironmentService } from "../src/gen/chunk/management/v1/environment_pb.ts";
import { GatewayService, WakeOutcome, WakeReason } from "../src/gen/chunk/management/v1/gateway_pb.ts";
import { LogService } from "../src/gen/chunk/management/v1/logs_pb.ts";
import { EnvironmentState, ProjectService } from "../src/gen/chunk/management/v1/projects_pb.ts";
import { pruneLogs } from "../src/logs/store.ts";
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
} from "./harness.ts";

// The same vector checks core's issuer in `crates/chunk-environment/src/core/sync/auth.rs`.
test("a gateway's credential is the one core's issuer derives from the environment's token", () => {
  expect(gatewayCredential("environment-token", "env_one", "gateway-1")).toBe(
    "machine/v1/env_one/gateway/gateway-1/915d227dcf0cdd0dbd990b408d11e8ef563a922adc1d98640f54c8b9aacf4208",
  );
});

describe.skipIf(!databaseUrl)("GatewayService and LogService", () => {
  let h: Harness;
  let gateway: ReturnType<typeof h.client<typeof GatewayService>>;
  const { provider } = fakeProvider();
  let options: ReconcilerOptions;
  let epoch = 0n;
  beforeAll(async () => {
    h = await startHarness();
    epoch = await takeLeadership(h.db);
    const token = `chunk_${randomToken()}`;
    await ensureGatewayToken(h.db, token);
    gateway = h.client(GatewayService, token);
    options = {
      provider,
      image: "chunk/environment:test",
      jvmImage: "chunk-jvm:{java}",
      managementUrl: h.url,
      cellMemoryMib: 1 << 20,
      cellsMax: 1,
      cellDiskMib: 32_768,
      cellHeadroomPercent: 0,
      cellDrainSeconds: 3600,
      corePort: 7070,
      ...reconcilerLimits,
    };
  });
  afterAll(() => h.close());

  /** A deployed environment with its core on an attached cell, attached as core. */
  async function running() {
    const { projectId, environmentId } = await createEnvironment(h);
    await deployRelease(h, projectId, environmentId, "r1");
    await reconcile(h.deps, options, epoch);
    const [row] = await h.sql<
      { hostname: string; core_token: Uint8Array; cell_id: string; slot_port: number }[]
    >`select hostname, core_token, cell_id, slot_port from environments where id = ${environmentId}`;
    await h.sql`update cells set address = '10.0.1.1', instance_id = 'agent' where id = ${row?.cell_id ?? ""}`;
    const token = (
      await h.keys.cipher.open(row?.core_token ?? new Uint8Array(), coreTokenContext(environmentId))
    ).toString();
    const client = h.client(EnvironmentService, token);
    const abort = new AbortController();
    const stream = client.attach({ instanceId: crypto.randomUUID(), core: true, epoch: 1n }, { signal: abort.signal });
    const messages = stream[Symbol.asyncIterator]();
    const { lease } = await next(messages);
    const revision = async () =>
      (await h.sql<{ revision: bigint }[]>`select revision from environments where id = ${environmentId}`)[0]
        ?.revision ?? 0n;
    let sequence = 0n;
    const report = async (fields: { serving?: boolean; readyToSuspend?: boolean; logins?: bigint }) =>
      client.reportStatus({
        lease,
        sequence: ++sequence,
        desiredRevision: await revision(),
        serving: fields.serving ?? false,
        readyToSuspend: fields.readyToSuspend ?? false,
        logins: fields.logins ?? 0n,
      });
    return {
      projectId,
      environmentId,
      hostname: row?.hostname ?? "",
      coreEndpoint: `http://10.0.1.1:${row?.slot_port ?? 0}`,
      token,
      client,
      report,
      revision,
      close: () => abort.abort(),
    };
  }

  test("WatchRoutes sends every route, then only changes, with core and the gateway's credential while core serves", async () => {
    const env = await running();
    const abort = new AbortController();
    const routes = gateway.watchRoutes({ gatewayId: "gateway-1" }, { signal: abort.signal })[Symbol.asyncIterator]();
    const first = await next(routes);
    expect(first.reset).toBe(true);
    expect(first.routes.find((route) => route.hostname === env.hostname)).toMatchObject({
      environmentId: env.environmentId,
      coreEndpoint: "",
      credential: "",
      machineAddresses: [],
      asleep: false,
      sleepingPing: SleepingPingMode.CACHE,
    });

    await env.report({ serving: true });
    const second = await next(routes);
    expect(second.reset).toBe(false);
    expect(second.revision).toBe(first.revision + 1n);
    expect(second.routes).toHaveLength(1);
    expect(second.routes[0]).toMatchObject({
      hostname: env.hostname,
      coreEndpoint: env.coreEndpoint,
      credential: gatewayCredential(env.token, env.environmentId, "gateway-1"),
    });

    // A gateway's status replaces the stored one for a hostname the environment routes, and is skipped otherwise.
    const status = (hostname: string, statusJson: string) =>
      gateway.reportStatus({ statuses: [{ environmentId: env.environmentId, hostname, statusJson }] });
    await status("elsewhere.example.com", '{"players":{"online":0}}');
    await status(`${env.hostname.toUpperCase()}.`, '{"players":{"online":0}}');
    const third = await next(routes);
    expect(third.routes[0]).toMatchObject({ hostname: env.hostname, cachedStatusJson: '{"players":{"online":0}}' });
    const [row] = await h.sql<{ pings: Record<string, string> }[]>`
      select pings from environments where id = ${env.environmentId}`;
    expect(Object.keys(row?.pings ?? {})).toEqual([env.hostname]);

    env.close();
    await h.client(ProjectService).deleteEnvironment({ environmentId: env.environmentId });
    expect((await next(routes)).removedHostnames).toEqual([env.hostname]);
    abort.abort();
  });

  test("WatchRoutes needs a gateway ID core accepts", async () => {
    for (const gatewayId of ["", "gateway/1", "x".repeat(129)]) {
      expect(await codeOf(gateway.watchRoutes({ gatewayId })[Symbol.asyncIterator]().next())).toBe(
        Code.InvalidArgument,
      );
    }
  });

  test("Wake coalesces, throttles, and advances the revision it accepts", async () => {
    const empty = await createEnvironment(h);
    const wake = (environmentId: string, reason = WakeReason.LOGIN) => gateway.wake({ environmentId, reason });
    expect(await codeOf(wake(empty.environmentId))).toBe(Code.FailedPrecondition);
    expect(await codeOf(wake("env_missing"))).toBe(Code.NotFound);

    const env = await running();
    await env.report({ serving: true, readyToSuspend: true });
    await reconcile(h.deps, options, epoch);
    const state = async () =>
      (await h.client(ProjectService).getEnvironment({ environmentId: env.environmentId })).environment?.state;
    expect(await state()).toBe(EnvironmentState.SUSPENDED);

    const before = await env.revision();
    expect((await wake(env.environmentId, WakeReason.PING)).outcome).toBe(WakeOutcome.AWAKE);
    expect(await env.revision()).toBe(before);

    expect((await wake(env.environmentId)).outcome).toBe(WakeOutcome.WAKING);
    expect((await wake(env.environmentId)).outcome).toBe(WakeOutcome.WAKING);
    expect(await env.revision()).toBe(before + 1n);
    await reconcile(h.deps, options, epoch);
    // A woken core is a new process, which runs the environment once it reports that it serves.
    expect(await state()).toBe(EnvironmentState.STARTING);
    const abort = new AbortController();
    const stream = env.client.attach(
      { instanceId: crypto.randomUUID(), core: true, epoch: 1n },
      { signal: abort.signal },
    );
    const { lease, revision } = await next(stream[Symbol.asyncIterator]());
    await env.client.reportStatus({ lease, sequence: 1n, desiredRevision: revision, serving: true });
    expect(await state()).toBe(EnvironmentState.RUNNING);

    await h.sql`update environments set wake_count = ${wakesPerMinute} where id = ${env.environmentId}`;
    expect((await wake(env.environmentId)).outcome).toBe(WakeOutcome.THROTTLED);
    abort.abort();
    env.close();
  });

  test("routes list the HTTP routes of the release to serve, whose hostnames get certificates and which wake it", async () => {
    const { projectId, environmentId } = await createEnvironment(h);
    const table = async () => {
      const abort = new AbortController();
      const routes = gateway.watchRoutes({ gatewayId: "gateway-1" }, { signal: abort.signal })[Symbol.asyncIterator]();
      const { routes: all } = await next(routes);
      abort.abort();
      return all.find((route) => route.environmentId === environmentId);
    };
    const certificate = async (domain: string) =>
      (await fetch(`${h.url}/certificates/check?domain=${encodeURIComponent(domain)}`)).status;
    await deployRelease(h, projectId, environmentId, "r1");
    const plain = await table();
    expect(plain?.httpRoutes).toEqual([]);
    expect(await certificate(plain?.hostname ?? "")).toBe(404);

    const http = { vote: { method: "POST", path: "/vote/:site" } };
    const archive = releaseArchive("r2", undefined, { manifest: (manifest) => ({ ...manifest, http }) });
    await deployRelease(h, projectId, environmentId, "r2", archive);
    expect((await table())?.httpRoutes).toMatchObject([{ name: "vote", method: "POST", path: "/vote/:site" }]);
    expect(await certificate(plain?.hostname.toUpperCase() ?? "")).toBe(200);
    expect(await certificate("unknown.example.com")).toBe(404);
    expect((await gateway.wake({ environmentId, reason: WakeReason.HTTP })).outcome).toBe(WakeOutcome.WAKING);
  });

  test("reported logins refund each counted login wake of the current window once", async () => {
    const env = await running();
    const { environmentId } = env;
    let logins = 0n;
    const report = (added = 0n) => env.report({ serving: true, logins: (logins += added) });
    await report();
    const wakes = async () => {
      const [row] = await h.sql<{ wake_count: number; wake_logins_pending: number }[]>`
        select wake_count, wake_logins_pending from environments where id = ${environmentId}`;
      return [row?.wake_count, row?.wake_logins_pending];
    };
    const wake = (reason = WakeReason.LOGIN) => gateway.wake({ environmentId, reason });
    const expire = () =>
      h.sql`update environments set wake_window_start = wake_window_start - interval '2 minutes'
        where id = ${environmentId}`;

    // Two login wakes, each followed by a report from before anyone logged in.
    await wake();
    await report();
    await wake();
    await report();
    expect(await wakes()).toEqual([2, 2]);
    await report(1n);
    expect(await wakes()).toEqual([1, 1]);
    await report();
    expect(await wakes()).toEqual([1, 1]);
    await report(3n);
    expect(await wakes()).toEqual([0, 0]);
    await h.sql`update environments set wake_count = 2 where id = ${environmentId}`;
    await report(1n);
    expect(await wakes()).toEqual([2, 0]);

    // A login wake whose window ended is dropped, not refunded from a later window.
    await wake();
    await expire();
    await report(1n);
    expect(await wakes()).toEqual([3, 0]);
    await wake();
    await report();
    await expire();
    await h.sql`update environments set sleeping_ping = ${SleepingPingMode.WAKE} where id = ${environmentId}`;
    await wake(WakeReason.PING);
    expect(await wakes()).toEqual([1, 0]);
    await report(1n);
    expect(await wakes()).toEqual([1, 0]);
    env.close();
  });

  test("log entries older than 30 days go, however many there are", async () => {
    const { environmentId } = await createEnvironment(h);
    await h.sql`
      insert into log_entries (environment_id, instance_id, sequence, time, source, severity, message, app_id, deployment_id)
      select ${environmentId}, 'a', day, now() - make_interval(days => day), 1, 2, 'day ' || day, '', ''
      from generate_series(27, 36) day`;
    await pruneLogs(h.db, 3);
    const left = await h.sql<{ message: string }[]>`
      select message from log_entries where environment_id = ${environmentId} order by sequence`;
    expect(left.map((entry) => entry.message)).toEqual(["day 27", "day 28", "day 29"]);
  });

  test("ReadLogs sends the newest stored entries oldest first, then follows", async () => {
    const env = await running();
    let sequence = 0n;
    const ship = (...apps: string[]) =>
      env.client.reportLogs({
        entries: apps.map((appId) => ({
          time: { seconds: BigInt(Math.floor(Date.now() / 1000)) },
          source: appId ? LogSource.JVM : LogSource.CORE,
          severity: LogSeverity.INFO,
          message: `line ${++sequence}`,
          instanceId: "core-a",
          appId,
          sequence,
        })),
      });
    await ship("", "lobby", "", "lobby");
    const logs = h.client(LogService);
    const read = async (request: { limit?: number; appId?: string }) =>
      (await Array.fromAsync(logs.readLogs({ environmentId: env.environmentId, ...request })))
        .flatMap((response) => response.entries)
        .map((entry) => entry.message);
    expect(await read({ limit: 2 })).toEqual(["line 3", "line 4"]);
    expect(await read({ appId: "lobby" })).toEqual(["line 2", "line 4"]);

    const abort = new AbortController();
    const stream = logs.readLogs(
      { environmentId: env.environmentId, appId: "lobby", limit: 1, follow: true },
      { signal: abort.signal },
    );
    const following = stream[Symbol.asyncIterator]();
    expect((await next(following)).entries.map((entry) => entry.message)).toEqual(["line 4"]);
    await ship("", "lobby");
    expect((await next(following)).entries.map((entry) => entry.message)).toEqual(["line 6"]);
    abort.abort();
    env.close();
  });

  test("min_severity reads and follows only entries at least that severe", async () => {
    const env = await running();
    let sequence = 0n;
    const ship = (...severities: LogSeverity[]) =>
      env.client.reportLogs({
        entries: severities.map((severity) => ({
          time: { seconds: BigInt(Math.floor(Date.now() / 1000)) },
          source: LogSource.CORE,
          severity,
          message: `line ${++sequence}`,
          instanceId: "core-a",
          sequence,
        })),
      });
    await ship(LogSeverity.ERROR, LogSeverity.DEBUG, LogSeverity.INFO, LogSeverity.WARN);
    const logs = h.client(LogService);
    const read = async (minSeverity: LogSeverity) =>
      (await Array.fromAsync(logs.readLogs({ environmentId: env.environmentId, minSeverity })))
        .flatMap((response) => response.entries)
        .map((entry) => entry.message);
    expect(await read(LogSeverity.INFO)).toEqual(["line 1", "line 3", "line 4"]);
    expect(await read(LogSeverity.ERROR)).toEqual(["line 1"]);

    const abort = new AbortController();
    const stream = logs.readLogs(
      { environmentId: env.environmentId, minSeverity: LogSeverity.WARN, follow: true },
      { signal: abort.signal },
    );
    const following = stream[Symbol.asyncIterator]();
    expect((await next(following)).entries.map((entry) => entry.message)).toEqual(["line 1", "line 4"]);
    await ship(LogSeverity.INFO, LogSeverity.ERROR);
    expect((await next(following)).entries.map((entry) => entry.message)).toEqual(["line 6"]);
    abort.abort();
    env.close();
  });

  test("following with start_time skips entries that arrive late with earlier times", async () => {
    const env = await running();
    const now = BigInt(Math.floor(Date.now() / 1000));
    const entry = (sequence: bigint, seconds: bigint) => ({
      time: { seconds },
      source: LogSource.CORE,
      severity: LogSeverity.INFO,
      message: `at ${seconds - now}`,
      instanceId: "core-a",
      sequence,
    });
    await env.client.reportLogs({ entries: [entry(1n, now)] });
    const abort = new AbortController();
    const stream = h
      .client(LogService)
      .readLogs(
        { environmentId: env.environmentId, startTime: { seconds: now }, follow: true },
        { signal: abort.signal },
      );
    const following = stream[Symbol.asyncIterator]();
    expect((await next(following)).entries.map((line) => line.message)).toEqual(["at 0"]);
    await env.client.reportLogs({ entries: [entry(2n, now - 60n), entry(3n, now + 1n)] });
    expect((await next(following)).entries.map((line) => line.message)).toEqual(["at 1"]);
    abort.abort();
    env.close();
  });
});
