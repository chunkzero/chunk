import { afterAll, beforeAll, describe, expect, test } from "bun:test";
import { existsSync } from "node:fs";

import { dockerProvider, socketPathFrom } from "../src/providers/docker.ts";
import { type MachineSpec, OwnershipError } from "../src/providers/provider.ts";

const socketPath = process.env.DOCKER_HOST
  ? socketPathFrom(process.env.DOCKER_HOST)
  : `${process.env.XDG_RUNTIME_DIR}/podman/podman.sock`;
const socketExists = existsSync(socketPath);

test("socketPathFrom reads unix hosts and rejects others", () => {
  expect(socketPathFrom("unix:///run/user/1000/podman/podman.sock")).toBe("/run/user/1000/podman/podman.sock");
  expect(() => socketPathFrom("tcp://127.0.0.1:2375")).toThrow();
});

describe.skipIf(!socketExists)("dockerProvider", () => {
  const prefix = `chunk-test-${crypto.randomUUID().slice(0, 8)}`;
  const image = "docker.io/library/busybox:1.36";
  const provider = dockerProvider({ socketPath, network: prefix, installId: prefix });
  const names: string[] = [];

  const engine = (method: string, path: string, body?: unknown) =>
    fetch(`http://engine/v1.44${path}`, {
      method,
      unix: socketPath,
      ...(body === undefined ? {} : { headers: { "content-type": "application/json" }, body: JSON.stringify(body) }),
    });
  const exists = async (path: string) => (await engine("GET", path)).status === 200;

  const specFor = (suffix: string, overrides: Partial<MachineSpec> = {}): MachineSpec => {
    const name = `${prefix}-${suffix}`;
    names.push(name);
    return {
      name,
      image,
      command: ["sh", "-c", "trap 'exit 0' TERM; sleep 3600 & wait"],
      env: { GREETING: "hello" },
      memoryMib: 64,
      cpus: 1,
      labels: { "chunk.test": "true" },
      volumes: [{ name: `${name}-data`, path: "/data" }],
      restart: true,
      ...overrides,
    };
  };

  beforeAll(async () => {
    await (await engine("POST", `/images/create?${new URLSearchParams({ fromImage: image })}`)).text();
  }, 120_000);

  afterAll(async () => {
    for (const name of names) {
      for (const container of [name, `${name}-next`]) await engine("DELETE", `/containers/${container}?force=true`);
      await engine("DELETE", `/volumes/${name}-data?force=true`);
    }
    await engine("DELETE", `/networks/${prefix}`);
  });

  test("runs a machine through its lifecycle", async () => {
    const spec = specFor("life");
    const created = await provider.create(spec);
    expect(created).toMatchObject({ name: spec.name, state: "stopped" });
    expect((await provider.create(spec)).id).toBe(created.id);
    expect((await provider.find(spec.name))?.id).toBe(created.id);
    expect(await provider.list()).toContainEqual(created);

    const running = await provider.start(created.id);
    expect(running.state).toBe("running");
    expect(running.addresses[0]).toBe(spec.name);
    expect(running.addresses.length).toBeGreaterThan(1);
    expect((await provider.start(created.id)).state).toBe("running");

    expect((await provider.suspend(created.id)).state).toBe("suspended");
    expect((await provider.suspend(created.id)).state).toBe("suspended");
    expect((await provider.start(created.id)).state).toBe("running");
    expect((await provider.stop(created.id)).state).toBe("stopped");
    expect((await provider.stop(created.id)).state).toBe("stopped");

    await provider.destroy(spec.name);
    expect((await provider.status(created.id)).state).toBe("missing");
    expect(await provider.find(spec.name)).toBeUndefined();
    await provider.destroy(spec.name);
    expect(await exists(`/volumes/${spec.name}-data`)).toBe(false);
  }, 60_000);

  test("refuses containers this install did not create", async () => {
    const foreign = specFor("foreign");
    const response = await engine("POST", `/containers/create?name=${foreign.name}`, { Image: image });
    expect(response.status).toBe(201);
    const { Id } = (await response.json()) as { Id: string };

    await expect(provider.create(foreign)).rejects.toThrow(OwnershipError);
    await expect(provider.find(foreign.name)).rejects.toThrow(OwnershipError);
    await expect(provider.destroy(foreign.name)).rejects.toThrow(OwnershipError);
    await expect(provider.start(Id)).rejects.toThrow(OwnershipError);
    await expect(provider.status(Id)).rejects.toThrow(OwnershipError);
    expect(await exists(`/containers/${foreign.name}/json`)).toBe(true);

    const other = dockerProvider({ socketPath, network: prefix, installId: `${prefix}-other` });
    const spec = specFor("other", { volumes: [] });
    await other.create(spec);
    expect((await other.list()).map((machine) => machine.name)).toEqual([spec.name]);
    expect((await provider.list()).map((machine) => machine.name)).not.toContain(spec.name);
    await expect(provider.create(spec)).rejects.toThrow(OwnershipError);
    await expect(provider.find(spec.name)).rejects.toThrow(OwnershipError);
    await expect(provider.destroy(spec.name)).rejects.toThrow(OwnershipError);
    await expect(other.create({ ...spec, labels: { "chunk.test": "other" } })).rejects.toThrow(OwnershipError);
    expect(await exists(`/containers/${spec.name}/json`)).toBe(true);
  }, 60_000);

  test("destroy removes the anonymous volumes an image declares", async () => {
    // Postgres declares `VOLUME /var/lib/postgresql/data`, as the JVM runner image declares its cache.
    const withVolume = "docker.io/library/postgres:17";
    await (await engine("POST", `/images/create?${new URLSearchParams({ fromImage: withVolume })}`)).text();
    const { name } = await provider.create(specFor("anonymous", { image: withVolume, volumes: [], restart: false }));
    const inspection = (await (await engine("GET", `/containers/${name}/json`)).json()) as {
      Mounts: { Type: string; Name?: string }[];
    };
    const anonymous = inspection.Mounts.filter((mount) => mount.Type === "volume").map((mount) => mount.Name ?? "");
    expect(anonymous).toHaveLength(1);

    await provider.destroy(name);
    for (const volume of anonymous) expect(await exists(`/volumes/${volume}`)).toBe(false);
  }, 120_000);

  test("destroy removes volumes left behind by an interrupted destroy", async () => {
    const spec = specFor("orphan");
    await provider.create(spec);
    await engine("DELETE", `/containers/${spec.name}?force=true`);
    expect(await exists(`/volumes/${spec.name}-data`)).toBe(true);

    await provider.destroy(spec.name);
    expect(await exists(`/volumes/${spec.name}-data`)).toBe(false);
  }, 60_000);

  test("destroy under an ID leaves a replacement, and list shows names only volumes are left under", async () => {
    const spec = specFor("scoped");
    const volume = `/volumes/${spec.name}-data`;
    const first = await provider.create(spec);
    await provider.destroy(spec.name, { id: first.id });
    expect(await provider.find(spec.name)).toBeUndefined();
    expect(await exists(volume)).toBe(false);

    const replacement = await provider.create(spec);
    await provider.destroy(spec.name, { id: first.id });
    expect((await provider.find(spec.name))?.id).toBe(replacement.id);
    expect(await exists(volume)).toBe(true);

    await engine("DELETE", `/containers/${spec.name}?force=true`);
    expect(await provider.list()).toContainEqual({ id: "", name: spec.name, state: "missing", addresses: [] });
    await provider.destroy(spec.name, { id: replacement.id });
    expect(await exists(volume)).toBe(true);
    await provider.destroy(spec.name);
    expect(await exists(volume)).toBe(false);
    expect((await provider.list()).map(({ name }) => name)).not.toContain(spec.name);
  }, 60_000);

  /** A machine that appends `version` to its volume each time it starts. */
  const versioned = (suffix: string, version: string) =>
    specFor(suffix, {
      command: [
        "sh",
        "-c",
        "echo $VERSION >> /data/log; trap 'echo exit >> /data/log; exit 0' TERM; sleep 3600 & wait",
      ],
      env: { VERSION: version },
    });
  const logOf = async (name: string) => {
    const archive = await (await engine("GET", `/containers/${name}/archive?path=/data/log`)).arrayBuffer();
    // A tar of one file: its content starts after the first header block that isn't an extended one.
    return (
      new TextDecoder()
        .decode(archive)
        .match(/(?:v\d|exit)\n(?:(?:v\d|exit)\n)*/)?.[0]
        .trim()
        .split("\n") ?? []
    );
  };
  const endpointOf = async (name: string) => {
    const inspection = (await (await engine("GET", `/containers/${name}/json`)).json()) as {
      NetworkSettings: { Networks: Record<string, { IPAddress: string; MacAddress: string }> };
    };
    const { IPAddress, MacAddress } = inspection.NetworkSettings.Networks[prefix] ?? {};
    return { IPAddress, MacAddress };
  };
  const replace = (spec: MachineSpec) => provider.replace?.(spec) ?? Promise.reject(new Error("unsupported"));
  /** Waits until the machine wrote `lines` to its volume. */
  const logged = async (name: string, lines: string[]) => {
    for (let tries = 0; tries < 50 && (await logOf(name)).length < lines.length; tries++) await Bun.sleep(100);
    expect(await logOf(name)).toEqual(lines);
  };

  test("replace runs a new spec under the same name, address and volume, once the old one exited", async () => {
    const first = await replace(versioned("replaced", "v1"));
    await logged(first.name, ["v1"]);
    const endpoint = await endpointOf(first.name);
    expect(endpoint.IPAddress).toBeTruthy();
    expect((await replace(versioned("replaced", "v1"))).id).toBe(first.id);
    // Other machines take addresses meanwhile.
    const { id } = await provider.create(specFor("neighbour", { volumes: [] }));
    await provider.start(id);

    const calls = await Promise.all([replace(versioned("replaced", "v2")), replace(versioned("replaced", "v2"))]);
    const [second] = calls;
    expect(calls[1]?.id).toBe(second.id);
    expect(second).toMatchObject({ name: first.name, state: "running", addresses: first.addresses });
    expect(second.id).not.toBe(first.id);
    await logged(first.name, ["v1", "exit", "v2"]);
    expect(await endpointOf(first.name)).toEqual(endpoint);
    expect(await exists(`/containers/${first.name}-next/json`)).toBe(false);
  }, 60_000);

  test("replace finishes one that was cut short at any step", async () => {
    const { name } = await replace(versioned("cut", "v1"));
    await logged(name, ["v1"]);
    const endpoint = await endpointOf(name);
    // Made by a provider that stops at the call `fails` names, as one whose process died there.
    const cutAt = async (version: string, fails: RegExp) => {
      const original = globalThis.fetch;
      const cut = Object.assign(
        (input: string, init?: RequestInit) =>
          fails.test(`${init?.method} ${input}`) ? Promise.reject(new Error("cut")) : original(input, init),
        original,
      );
      globalThis.fetch = cut as typeof fetch;
      try {
        await expect(
          dockerProvider({ socketPath, network: prefix, installId: prefix }).replace?.(versioned("cut", version)),
        ).rejects.toThrow("cut");
      } finally {
        globalThis.fetch = original;
      }
    };
    const listed = async () => (await provider.list()).filter((machine) => machine.name.startsWith(name));

    // Before the old one stopped, before it was removed, before the new one took its name, and before it started.
    await cutAt("v2", /POST .*\/stop/);
    expect(await listed()).toMatchObject([{ name, state: "running" }]);
    await replace(versioned("cut", "v2"));
    await logged(name, ["v1", "exit", "v2"]);
    await cutAt("v3", /DELETE /);
    expect(await listed()).toMatchObject([{ name, state: "stopped" }]);
    await replace(versioned("cut", "v3"));
    await logged(name, ["v1", "exit", "v2", "exit", "v3"]);
    await cutAt("v4", /POST .*\/rename/);
    expect(await listed()).toMatchObject([{ name, state: "stopped" }]);
    await replace(versioned("cut", "v4"));
    await cutAt("v5", /POST .*\/start/);
    const last = await replace(versioned("cut", "v5"));
    await logged(name, ["v1", "exit", "v2", "exit", "v3", "exit", "v4", "exit", "v5"]);
    expect(await endpointOf(name)).toEqual(endpoint);
    expect(await listed()).toEqual([last]);

    // Destroying a machine cut short removes what its replacement left too.
    await cutAt("v6", /POST .*\/rename/);
    await provider.destroy(name);
    expect(await listed()).toEqual([]);
    expect(await exists(`/volumes/${name}-data`)).toBe(false);
  }, 120_000);

  test("a replaced machine whose address was taken starts at another", async () => {
    await replace(versioned("moved", "v1"));
    const { id, name } = await replace(versioned("moved", "v2"));
    const { IPAddress } = await endpointOf(name);
    await provider.stop(id);
    const taker = specFor("taker", { volumes: [] });
    const created = await engine("POST", `/containers/create?name=${taker.name}`, {
      Image: image,
      Cmd: taker.command,
      Labels: { "chunk.install": prefix, "chunk.machine": taker.name },
      NetworkingConfig: { EndpointsConfig: { [prefix]: { IPAMConfig: { IPv4Address: IPAddress } } } },
    });
    await provider.start(((await created.json()) as { Id: string }).Id);

    expect((await provider.start(id)).state).toBe("running");
    const moved = await endpointOf(name);
    expect(moved.IPAddress).toBeTruthy();
    expect(moved.IPAddress).not.toBe(IPAddress);
  }, 60_000);

  test("runs one shared function runner, outside the machines it lists, and brings it back", async () => {
    const runner = `chunk-runner-${prefix}`;
    names.push(runner);
    const spec = { image, command: ["sh", "-c", "trap 'exit 0' TERM; sleep 3600 & wait"], env: {}, port: 25570 };
    const endpoint = await provider.ensureRunner("chunk-cell-a", spec);
    expect(endpoint).toBe(`http://${runner}:25570`);
    expect(await provider.ensureRunner("chunk-cell-b", spec)).toBe(endpoint);
    expect((await provider.find(runner))?.state).toBe("running");
    expect((await provider.list()).map(({ name }) => name)).not.toContain(runner);

    await engine("DELETE", `/containers/${runner}?force=true`);
    await provider.ensureRunner("chunk-cell-a", spec);
    const first = await provider.find(runner);
    expect(first?.state).toBe("running");

    // One that doesn't stay up never takes over.
    const broken = { ...spec, command: ["false"] };
    await expect(provider.ensureRunner("chunk-cell-a", broken)).rejects.toThrow("doesn't stay up");
    expect(await provider.find(runner)).toEqual(first);

    const changed = { ...spec, env: { VERSION: "2" } };
    const client = await provider.create(specFor("client", { volumes: [] }));
    await provider.start(client.id);
    expect(await provider.ensureRunner("chunk-cell-a", changed)).toBe(endpoint);
    const second = await provider.find(runner);
    expect(second?.state).toBe("running");
    expect(second?.id).not.toBe(first?.id);
    expect(await exists(`/containers/${runner}-next/json`)).toBe(false);
    expect((await provider.list()).map(({ name }) => name)).not.toContain(runner);
    // Machines still find it by name.
    const execution = await engine("POST", `/containers/${client.id}/exec`, {
      AttachStdout: true,
      Cmd: ["nslookup", "-type=a", runner],
    });
    const { Id } = (await execution.json()) as { Id: string };
    const answer = await (await engine("POST", `/exec/${Id}/start`, { Detach: false })).text();
    expect(answer).toContain(`Address: ${(await endpointOf(runner)).IPAddress}`);
  }, 60_000);

  test("maps restart to the container's restart policy", async () => {
    const policyOf = async (restart: boolean) => {
      const { name } = await provider.create(specFor(`restart-${restart}`, { restart, volumes: [] }));
      const inspection = (await (await engine("GET", `/containers/${name}/json`)).json()) as {
        HostConfig: { RestartPolicy: { Name: string } };
      };
      return inspection.HostConfig.RestartPolicy.Name;
    };
    expect(await policyOf(true)).toBe("unless-stopped");
    expect(await policyOf(false)).toBe("no");
  }, 60_000);
});
