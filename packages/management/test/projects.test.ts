import { afterAll, beforeAll, describe, expect, test } from "bun:test";

import { Code } from "@connectrpc/connect";

import { SleepingPingMode } from "../src/gen/chunk/management/v1/common_pb.ts";
import { EnvironmentState, ProjectService } from "../src/gen/chunk/management/v1/projects_pb.ts";
import { codeOf, databaseUrl, type Harness, startHarness } from "./harness.ts";

describe.skipIf(!databaseUrl)("ProjectService", () => {
  let h: Harness;
  beforeAll(async () => {
    h = await startHarness();
  });
  afterAll(() => h.close());

  test("creates projects and environments idempotently with unique names", async () => {
    const projects = h.client(ProjectService);
    const request = { requestId: crypto.randomUUID(), name: "survival" };
    const project = (await projects.createProject(request)).project;
    expect((await projects.createProject(request)).project?.id).toBe(project?.id ?? "");
    expect(await codeOf(projects.createProject({ ...request, requestId: crypto.randomUUID() }))).toBe(
      Code.AlreadyExists,
    );
    expect(await codeOf(projects.createProject({ requestId: crypto.randomUUID(), name: "Bad Name" }))).toBe(
      Code.InvalidArgument,
    );

    await h.sql`update idempotent_requests set create_time = now() - interval '25 hours'`;
    expect(await codeOf(projects.createProject(request))).toBe(Code.AlreadyExists);
    expect(await h.sql`select request_id from idempotent_requests`).toHaveLength(0);

    const projectId = project?.id ?? "";
    const names = ["production", "staging", "preview"];
    for (const name of names) await projects.createEnvironment({ requestId: crypto.randomUUID(), projectId, name });
    expect(
      await codeOf(projects.createEnvironment({ requestId: crypto.randomUUID(), projectId, name: "staging" })),
    ).toBe(Code.AlreadyExists);

    const seen: string[] = [];
    let pageToken = "";
    do {
      const page = await projects.listEnvironments({ projectId, pageSize: 2, pageToken });
      seen.push(...page.environments.map((environment) => environment.name));
      pageToken = page.nextPageToken;
    } while (pageToken);
    expect(seen).toEqual(names);

    const [production] = (await projects.listEnvironments({ projectId })).environments;
    expect(production?.state).toBe(EnvironmentState.PENDING);
    expect(production?.sleepingPing).toBe(SleepingPingMode.CACHE);
    expect(production?.hostname).toBe(`${production?.id.replace("_", "-")}.play.example.net`);
    expect(production?.joinAddress).toBe(production?.hostname);
    const updated = await projects.updateEnvironment({
      environmentId: production?.id ?? "",
      sleepingPing: SleepingPingMode.WAKE,
    });
    expect(updated.environment?.sleepingPing).toBe(SleepingPingMode.WAKE);
    expect(updated.environment?.drain).toMatchObject({ maxAgeSeconds: 10_800, deadlineSeconds: 14_400 });
    const environmentId = production?.id ?? "";
    for (const drain of [
      { maxAgeSeconds: 0, deadlineSeconds: 60 },
      { maxAgeSeconds: 120, deadlineSeconds: 60 },
      { maxAgeSeconds: 60, deadlineSeconds: 604_801 },
    ]) {
      expect(await codeOf(projects.updateEnvironment({ environmentId, drain }))).toBe(Code.InvalidArgument);
    }
    const drained = await projects.updateEnvironment({
      environmentId,
      drain: { maxAgeSeconds: 60, deadlineSeconds: 120 },
    });
    expect(drained.environment?.drain).toMatchObject({ maxAgeSeconds: 60, deadlineSeconds: 120 });
    expect((await projects.listSnapshots({ environmentId: production?.id ?? "" })).snapshots).toEqual([]);

    await projects.deleteEnvironment({ environmentId: production?.id ?? "" });
    await projects.deleteEnvironment({ environmentId: production?.id ?? "" });
    expect(await codeOf(projects.getEnvironment({ environmentId: production?.id ?? "" }))).toBe(Code.NotFound);
  });

  test("forks need log replication", async () => {
    expect(
      await codeOf(h.client(ProjectService).forkEnvironment({ requestId: crypto.randomUUID(), name: "fork" })),
    ).toBe(Code.FailedPrecondition);
  });
});
