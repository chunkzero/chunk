import { afterAll, beforeAll, describe, expect, test } from "bun:test";

import { desiredCores } from "../src/cells/desired.ts";
import { deriveKeys } from "../src/crypto.ts";
import { reconcile, takeLeadership } from "../src/environments/reconciler.ts";
import { runnerCredential } from "../src/environments/runner.ts";
import { fakeProvider } from "./fake-provider.ts";
import {
  createEnvironment,
  databaseUrl,
  deployRelease,
  type Harness,
  reconcilerLimits,
  startHarness,
} from "./harness.ts";

test("credentials match the runner's", () => {
  // The vector `crates/chunk-runner/tests/credential.rs` checks.
  expect(runnerCredential("chunk-runner-test-key", "env_0123456789abcdef01234567")).toBe(
    "runner/v1/env_0123456789abcdef01234567/4b01a07e138600e332330d421904a2b5bd1875779ae0684741e7c29b7c6b3e8f",
  );
});

test("the runner key derives from the secret key alone", () => {
  const secret = new Uint8Array(32).fill(7);
  expect(deriveKeys(secret).runnerKey).toBe(deriveKeys(secret).runnerKey);
  expect(deriveKeys(new Uint8Array(32)).runnerKey).not.toBe(deriveKeys(secret).runnerKey);
});

describe.skipIf(!databaseUrl)("function runners", () => {
  let h: Harness;
  beforeAll(async () => {
    h = await startHarness();
  });
  afterAll(() => h.close());

  test("cores get the runner the provider ensures beside their cell, with their own credential", async () => {
    const { provider, runners } = fakeProvider();
    const key = h.keys.runnerKey;
    const options = {
      provider,
      image: "chunk/environment:test",
      jvmImage: "chunk-jvm:{java}",
      managementUrl: h.url,
      cellMemoryMib: 4096,
      cellsMax: 1,
      cellDiskMib: 32_768,
      cellHeadroomPercent: 0,
      cellDrainSeconds: 3600,
      corePort: 7070,
      ...reconcilerLimits,
    };
    const { projectId, environmentId } = await createEnvironment(h);
    await deployRelease(h, projectId, environmentId, "r1");
    await reconcile(h.deps, options, await takeLeadership(h.db));

    const [cell] = await h.sql<{ id: string; machine_name: string }[]>`
      select c.id, c.machine_name from cells c join environments e on e.cell_id = c.id where e.id = ${environmentId}`;
    expect(runners.get(cell?.machine_name ?? "")).toEqual({
      image: "chunk/environment:test",
      command: ["/usr/local/bin/chunk-runner"],
      env: { CHUNK_RUNNER_KEY: key, CHUNK_RUNNER_BIND: "0.0.0.0:25570" },
      port: 25570,
    });
    const desired = await desiredCores(h.deps, cell?.id ?? "");
    expect(desired?.cores[0]).toMatchObject({
      environmentId,
      functionRunner: "http://runner:25570",
      functionRunnerCredential: runnerCredential(key, environmentId),
    });
  });
});
