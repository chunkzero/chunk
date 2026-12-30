import { afterAll, beforeAll, describe, expect, test } from "bun:test";

import { timestampFromDate } from "@bufbuild/protobuf/wkt";
import { Code } from "@connectrpc/connect";

import { issueEnvironmentToken } from "../src/auth/tokens.ts";
import { sha256 } from "../src/crypto.ts";
import { AuthService } from "../src/gen/chunk/management/v1/auth_pb.ts";
import { CellAdminService, CellService, CoreState } from "../src/gen/chunk/management/v1/cell_pb.ts";
import { EnvironmentService } from "../src/gen/chunk/management/v1/environment_pb.ts";
import { type MetricSeries, MetricsService } from "../src/gen/chunk/management/v1/metrics_pb.ts";
import { pruneMetrics, recordSamples } from "../src/metrics/store.ts";
import { codeOf, createEnvironment, databaseUrl, type Harness, startHarness } from "./harness.ts";

describe.skipIf(!databaseUrl)("MetricsService", () => {
  let h: Harness;
  beforeAll(async () => {
    h = await startHarness();
  });
  afterAll(() => h.close());

  const ago = (seconds: number) => new Date(Date.now() - seconds * 1000);
  const values = (series: MetricSeries | undefined) => series?.points.map((point) => point.value) ?? [];

  test("gauges read as their mean and peak, and counters as their rate, joined across instances", async () => {
    const { environmentId } = await createEnvironment(h);
    const environment = h.client(EnvironmentService, await issueEnvironmentToken(h.db, environmentId));
    // Spans are aligned to the epoch, so start every sample at one.
    const start = Math.floor(Date.now() / 30_000) * 30_000 - 600_000;
    const sample = (name: string, seconds: number, value: number, instanceId = "a", labels = {}) => ({
      name,
      labels,
      value,
      instanceId,
      time: timestampFromDate(new Date(start + seconds * 1000)),
    });
    await environment.reportMetrics({
      samples: [
        sample("online_players", 0, 10),
        sample("online_players", 10, 20),
        sample("online_players", 60, 4, "b"),
        sample("app_players", 0, 7, "a", { app: "lobby" }),
        sample("app_players", 0, 3, "a", { app: "arena" }),
        sample("logins_total", 0, 100),
        sample("logins_total", 30, 160),
        sample("logins_total", 60, 15),
        sample("logins_total", 30, 5, "b"),
        sample("logins_total", 60, 35, "b"),
      ],
    });
    await environment.reportMetrics({ samples: [sample("online_players", 20, 30)] });

    const { stepSeconds, series } = await h.client(MetricsService).readEnvironmentMetrics({
      environmentId,
      names: ["online_players", "app_players", "logins_total"],
    });
    expect(stepSeconds).toBe(30);
    expect(series.map(({ name, labels }) => [name, labels])).toEqual([
      ["app_players", { app: "arena" }],
      ["app_players", { app: "lobby" }],
      ["logins_total", {}],
      ["online_players", {}],
    ]);
    expect(series[3]?.points.map(({ value, peak }) => [value, peak])).toEqual([
      [20, 30],
      [4, 4],
    ]);
    // 60 more in 30 seconds; then instance a restarted from zero and reached 15 while b grew by 30.
    expect(values(series[2])).toEqual([2, 1.5]);

    const long = await h.client(MetricsService).readEnvironmentMetrics({
      environmentId,
      windowSeconds: 86_400,
      names: ["app_players"],
    });
    expect(long.stepSeconds).toBe(900);
    expect(long.series.map(values)).toEqual([[3], [7]]);
  });

  test("a counter reads the same rate however wide the spans are and wherever samples fall in them", async () => {
    const { environmentId } = await createEnvironment(h);
    const start = Math.floor(Date.now() / 1000) - 1800;
    const samples = Array.from({ length: 60 }, (_, index) => ({
      instance_id: "a",
      name: "work_total",
      labels: {},
      time: new Date((start + index * 20) * 1000).toISOString(),
      value: index * 20,
    }));
    await recordSamples(h.db, { environmentId }, samples);
    for (const windowSeconds of [3600, 86_400, 30 * 86_400]) {
      const { series } = await h
        .client(MetricsService)
        .readEnvironmentMetrics({ environmentId, windowSeconds, names: ["work_total"] });
      const rates = values(series[0]);
      expect(rates.length).toBeGreaterThan(0);
      for (const rate of rates) expect(rate).toBeCloseTo(1);
    }
  });

  test("history past its keep goes, with the series it leaves empty", async () => {
    const { environmentId } = await createEnvironment(h);
    const point = (name: string, time: Date) => ({
      instance_id: "a",
      name,
      labels: {},
      time: time.toISOString(),
      value: 1,
    });
    await recordSamples(h.db, { environmentId }, [point("recent", ago(86_400)), point("old", ago(40 * 86_400))]);
    await h.sql`update metric_series set create_time = now() - interval '40 days' where environment_id = ${environmentId}`;
    await pruneMetrics(h.db);
    const left = await h.sql<{ name: string; step: number }[]>`
      select name, step from metric_series join metric_points on series_id = id where environment_id = ${environmentId}`;
    expect([...left]).toEqual([{ name: "recent", step: 300 }]);
    expect(await h.sql`select 1 from metric_series where environment_id = ${environmentId}`).toHaveLength(1);
  });

  test("a cell's reports give its machine's and cores' use, to operators alone", async () => {
    const { projectId, environmentId } = await createEnvironment(h);
    await h.sql`
      insert into cells (id, machine_name, memory_mib, cpus, disk_mib, image, token, token_hash, instance_id)
      values ('cell_1', 'm1', 4096, 4, 10240, 'image', ${Buffer.from("x")}, ${sha256("cell-token")}, 'agent')`;
    const gib = 1n << 30n;
    await h.client(CellService, "cell-token").reportCores({
      instanceId: "agent",
      cores: [
        { environmentId, state: CoreState.RUNNING, residentBytes: 5n, slotPort: 26_000 },
        { environmentId: "env_asleep", state: CoreState.STOPPED },
      ],
      machine: { cpus: 4, memoryTotalBytes: 16n * gib, memoryAvailableBytes: 10n * gib },
    });
    const metrics = h.client(MetricsService);
    const request = { cellId: "cell_1", names: ["machine_memory_used_bytes", "core_memory_bytes"] };
    const { series } = await metrics.readCellMetrics(request);
    expect(series.map(({ name, labels, points }) => [name, labels, points.at(-1)?.value])).toEqual([
      ["core_memory_bytes", { environment_id: environmentId }, 5],
      ["machine_memory_used_bytes", {}, Number(6n * gib)],
    ]);
    expect(await codeOf(metrics.readCellMetrics({ ...request, cellId: "cell_2" }))).toBe(Code.NotFound);

    const { secret: scoped } = await h
      .client(AuthService)
      .createToken({ requestId: crypto.randomUUID(), name: "scoped", projectId });
    expect(await codeOf(h.client(MetricsService, scoped).readCellMetrics(request))).toBe(Code.PermissionDenied);
    expect(await codeOf(h.client(CellAdminService, scoped).listCells({}))).toBe(Code.PermissionDenied);
  });
});
