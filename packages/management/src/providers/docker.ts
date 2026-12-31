import { createHash } from "node:crypto";

import { type Machine, type MachineSpec, type MachineState, OwnershipError, type Provider } from "./provider.ts";

export interface DockerProviderOptions {
  /** Path of the Docker-compatible API's unix socket. */
  socketPath: string;
  /** A user-defined network every machine joins; created when missing and never removed. */
  network: string;
  /** Identifies this chunk install; the provider only touches containers and volumes labelled with it. */
  installId: string;
}

/** An unexpected response from the engine. */
export class ProviderError extends Error {
  constructor(
    readonly status: number,
    message: string,
  ) {
    super(`${message} (HTTP ${status})`);
    this.name = "ProviderError";
  }
}

// The oldest version current Docker accepts, and the one Podman 5 reports.
const apiPrefix = "/v1.44";
const installLabel = "chunk.install";
const machineLabel = "chunk.machine";
/** Records the spec a container was created from, by its hash. */
const specLabel = "chunk.spec";
/** Records the address and MAC a replacement takes over, so one cut short still finds them. */
const addressLabel = "chunk.address";
const stopTimeoutSeconds = 10;
/** How long a replaced machine has to exit, such as a cell whose cores finish their work and flush. */
const replaceTimeoutSeconds = 30;
/** How long a new function runner must have run before it takes over from the old one. */
const runnerSettleMs = 1000;
/** How long cores then have to compile their functions on it before anything else that players wait for is replaced. */
const runnerWarmMs = 2000;
/** Room for the runner's default 64 instances at its 48 MiB module memory limit, plus its module cache. */
const runnerMemoryMib = 4096;

type Labels = Record<string, string> | null | undefined;

interface Inspection {
  Id: string;
  Name: string;
  Config: { Labels?: Labels };
  State: { Status: string };
  RestartCount?: number;
  NetworkSettings?: { Networks?: Record<string, { IPAddress?: string; MacAddress?: string }> };
}

interface Summary {
  Id: string;
  Names: string[];
  State: string;
  Labels?: Labels;
  NetworkSettings?: { Networks?: Record<string, { IPAddress?: string }> };
}

interface Volume {
  Name: string;
  Labels?: Labels;
}

/** The socket path from a DOCKER_HOST value such as unix:///run/user/1000/podman/podman.sock; throws for non-unix hosts. */
export function socketPathFrom(dockerHost: string): string {
  const url = new URL(dockerHost);
  if (url.protocol !== "unix:" || !url.pathname)
    throw new Error(`unsupported DOCKER_HOST ${dockerHost}; expected unix://`);
  return url.pathname;
}

/**
 * Runs machines as containers through the Docker Engine API, which Podman also serves. Cells are ordinary machines, and
 * every cell shares one function runner, `chunk-runner-<install ID>`, created when the first cell needs it and
 * restarted by the engine.
 *
 * A replacement is created as `<name>-next` while the old container still runs, and takes its name once that is gone.
 */
export function dockerProvider({ socketPath, network, installId }: DockerProviderOptions): Provider {
  const runnerName = `chunk-runner-${installId}`;
  const call = async (
    method: string,
    path: string,
    { body, allow = [] }: { body?: unknown; allow?: number[] } = {},
  ) => {
    const response = await fetch(`http://engine${apiPrefix}${path}`, {
      method,
      unix: socketPath,
      ...(body === undefined ? {} : { headers: { "content-type": "application/json" }, body: JSON.stringify(body) }),
    });
    if (response.ok || allow.includes(response.status)) return response;
    const text = await response.text();
    let message = text.trim();
    try {
      message = (JSON.parse(text) as { message?: string }).message ?? message;
    } catch {}
    throw new ProviderError(response.status, `${method} ${path}: ${message}`);
  };

  const ownership = (name: string) => ({ [installLabel]: installId, [machineLabel]: name });
  const owned = (labels: Labels) => labels?.[installLabel] === installId;
  const ownedFor = (labels: Labels, machine: string) => owned(labels) && labels?.[machineLabel] === machine;

  const inspect = async (id: string) => {
    const response = await call("GET", `/containers/${encodeURIComponent(id)}/json`, { allow: [404] });
    return response.status === 404 ? undefined : ((await response.json()) as Inspection);
  };

  const nameOf = (inspection: Inspection) => inspection.Name.replace(/^\//, "");

  const machine = (id: string, name: string, status: string, networks: Summary["NetworkSettings"]): Machine => {
    const ip = networks?.Networks?.[network]?.IPAddress;
    return { id, name, state: stateOf(status), addresses: ip ? [name, ip] : [name] };
  };

  const machineFrom = (inspection: Inspection) =>
    machine(inspection.Id, nameOf(inspection), inspection.State.Status, inspection.NetworkSettings);

  const refuseForeign = (inspection: Inspection | undefined, what: string) => {
    if (inspection && !owned(inspection.Config.Labels)) throw new OwnershipError(`container ${what}`);
    return inspection;
  };

  const status = async (id: string): Promise<Machine> => {
    const inspection = refuseForeign(await inspect(id), id);
    return inspection ? machineFrom(inspection) : { id, name: "", state: "missing", addresses: [] };
  };

  // Inspecting also matches ID prefixes, so a name only counts when it is the container's exact name.
  const named = async (name: string) => {
    const inspection = await inspect(name);
    return inspection && nameOf(inspection) === name ? inspection : undefined;
  };

  const existing = async (id: string) => {
    const inspection = refuseForeign(await inspect(id), id);
    if (!inspection) throw new ProviderError(404, `no such machine ${id}`);
    return machineFrom(inspection);
  };

  // An existing container is adopted only when it carries this install's labels and every label the spec asks for.
  const adopt = (spec: MachineSpec, inspection: Inspection) => {
    const labels = inspection.Config.Labels;
    const wanted = Object.entries({ ...spec.labels, ...ownership(spec.name) });
    if (!wanted.every(([key, value]) => labels?.[key] === value)) throw new OwnershipError(`container ${spec.name}`);
    return machineFrom(inspection);
  };

  /** The volumes this install created, only those for machine `name` when given. */
  const volumes = async (name?: string) => {
    const filters = JSON.stringify({
      label: [`${installLabel}=${installId}`, ...(name === undefined ? [] : [`${machineLabel}=${name}`])],
    });
    const response = await call("GET", `/volumes?${new URLSearchParams({ filters })}`);
    const { Volumes } = (await response.json()) as { Volumes?: Volume[] | null };
    return (Volumes ?? []).filter((volume) =>
      name === undefined
        ? owned(volume.Labels) && Boolean(volume.Labels?.[machineLabel])
        : ownedFor(volume.Labels, name),
    );
  };

  const containerAction = (id: string, action: string, query = "") =>
    call("POST", `/containers/${encodeURIComponent(id)}/${action}${query}`, { allow: [304] });

  const pull = async (image: string) => {
    const response = await call("POST", `/images/create?${new URLSearchParams({ fromImage: image })}`);
    for (const line of (await response.text()).split("\n")) {
      if (!line.trim()) continue;
      const { error } = JSON.parse(line) as { error?: string };
      if (error) throw new ProviderError(response.status, `pull ${image}: ${error}`);
    }
  };

  // Docker returns an existing volume from create while Podman answers 409, so both paths check the labels.
  const createVolume = async (spec: MachineSpec, name: string) => {
    let response = await call("POST", "/volumes/create", {
      body: { Name: name, Labels: { ...spec.labels, ...ownership(spec.name) } },
      allow: [409],
    });
    if (response.status === 409) response = await call("GET", `/volumes/${encodeURIComponent(name)}`);
    const volume = (await response.json()) as Volume;
    if (!ownedFor(volume.Labels, spec.name)) throw new OwnershipError(`volume ${name}`);
  };

  /** The address and MAC a replacement takes over, so its peers keep reaching it, even by the ARP entries they hold. */
  interface Address {
    ip: string;
    mac: string;
  }

  /** Creates `spec`'s container as `name`, at `address` when given and answering to `alias`; undefined without its image. */
  const createContainer = async (
    spec: MachineSpec,
    { name = spec.name, address, alias }: { name?: string; address?: Address | undefined; alias?: string } = {},
  ) => {
    const body = {
      Image: spec.image,
      ...(spec.command ? { Cmd: spec.command } : {}),
      Env: Object.entries(spec.env).map(([key, value]) => `${key}=${value}`),
      Labels: {
        ...spec.labels,
        ...ownership(spec.name),
        [specLabel]: specHash(spec),
        ...(address ? { [addressLabel]: `${address.ip} ${address.mac}` } : {}),
      },
      HostConfig: {
        Memory: spec.memoryMib * 1024 * 1024,
        NanoCpus: Math.round(spec.cpus * 1e9),
        RestartPolicy: { Name: spec.restart ? "unless-stopped" : "no" },
        Binds: spec.volumes.map(({ name, path }) => `${name}:${path}`),
      },
      NetworkingConfig: {
        EndpointsConfig: {
          [network]: {
            ...(alias ? { Aliases: [alias] } : {}),
            ...(address ? { IPAMConfig: { IPv4Address: address.ip }, MacAddress: address.mac } : {}),
          },
        },
      },
    };
    const response = await call("POST", `/containers/create?${new URLSearchParams({ name })}`, { body, allow: [404] });
    return response.status === 404 ? undefined : ((await response.json()) as { Id: string }).Id;
  };

  const removeContainer = (id: string) =>
    // `v` also removes the anonymous volumes the image declares, such as the JVM runner's cache, but no named one.
    call("DELETE", `/containers/${encodeURIComponent(id)}?force=true&v=true`, { allow: [404] });

  const nextName = (name: string) => `${name}-next`;
  const runs = (inspection: Inspection | undefined, spec: MachineSpec) =>
    inspection?.Config.Labels?.[specLabel] === specHash(spec);

  const addressOf = (current: Inspection | undefined, next: Inspection | undefined): Address | undefined => {
    const { IPAddress: ip, MacAddress: mac } = current?.NetworkSettings?.Networks?.[network] ?? {};
    if (ip && mac) return { ip, mac };
    const [keptIp, keptMac] = next?.Config.Labels?.[addressLabel]?.split(" ") ?? [];
    return keptIp && keptMac ? { ip: keptIp, mac: keptMac } : undefined;
  };

  /** Prepares the container that replaces `current`, reusing one an earlier call prepared for the same spec. */
  const prepareNext = async (spec: MachineSpec, address: Address | undefined, alias?: string): Promise<string> => {
    const name = nextName(spec.name);
    const found = refuseForeign(await named(name), name);
    if (found) {
      const kept = addressOf(undefined, found);
      // One made without its address, since the engine refused that, is as good as another.
      if (runs(found, spec) && (!kept || kept.ip === address?.ip)) return found.Id;
      await removeContainer(found.Id);
    }
    await call("POST", "/networks/create", { body: { Name: network }, allow: [409] });
    for (const volume of spec.volumes) await createVolume(spec, volume.name);
    const image = await call("GET", `/images/${encodeURIComponent(spec.image)}/json`, { allow: [404] });
    if (image.status === 404) await pull(spec.image);
    const options = { name, ...(alias ? { alias } : {}) };
    const created = await createContainer(spec, { ...options, address }).catch((error: unknown) => {
      if (!address) throw error;
      // Docker before 29.0.4 refuses a fixed address on a network whose subnet it chose itself.
      console.warn(`${spec.name} can't keep its address ${address.ip}, so its players will be disconnected:`, error);
      return createContainer(spec, options);
    });
    if (!created) throw new ProviderError(404, `image ${spec.image} is missing after pulling it`);
    return created;
  };

  const rename = (id: string, name: string) =>
    call("POST", `/containers/${encodeURIComponent(id)}/rename?${new URLSearchParams({ name })}`);

  const replaceMachine = async (spec: MachineSpec): Promise<Machine> => {
    const current = await named(spec.name);
    if (current) adopt(spec, current);
    const next = refuseForeign(await named(nextName(spec.name)), nextName(spec.name));
    if (current && runs(current, spec)) {
      if (next) await removeContainer(next.Id);
      return provider.start(current.Id);
    }
    const id = await prepareNext(spec, addressOf(current, next));
    if (current) {
      if (current.State.Status === "paused") await containerAction(current.Id, "unpause");
      await containerAction(current.Id, "stop", `?t=${replaceTimeoutSeconds}`);
      await removeContainer(current.Id);
    }
    await rename(id, spec.name);
    return provider.start(id);
  };

  /** Starts the new runner beside the old one under the same network name, and stops that once the new one stays up. */
  const replaceRunner = async (spec: MachineSpec): Promise<Machine> => {
    const current = await named(spec.name);
    if (current) adopt(spec, current);
    if (current && runs(current, spec)) return provider.start(current.Id);
    const id = await prepareNext(spec, undefined, spec.name);
    await provider.start(id);
    await new Promise((resolve) => setTimeout(resolve, runnerSettleMs));
    const started = await inspect(id);
    if (started?.State.Status !== "running" || started.RestartCount) {
      throw new Error(`the new function runner on ${spec.image} doesn't stay up; the old one keeps running`);
    }
    if (current) {
      await containerAction(current.Id, "stop", `?t=${stopTimeoutSeconds}`);
      await removeContainer(current.Id);
    }
    await rename(id, spec.name);
    if (current) await new Promise((resolve) => setTimeout(resolve, runnerWarmMs));
    return status(id);
  };

  /** Replacements under way by name. A caller that gave up on one joins it when it calls again. */
  const replacing = new Map<string, { hash: string; done: Promise<Machine> }>();
  const once = (spec: MachineSpec, work: (spec: MachineSpec) => Promise<Machine>): Promise<Machine> => {
    const hash = specHash(spec);
    const earlier = replacing.get(spec.name);
    if (earlier?.hash === hash) return earlier.done;
    const settled = earlier ? earlier.done.then(ignore, ignore) : Promise.resolve();
    const done = settled
      .then(() => work(spec))
      .finally(() => {
        if (replacing.get(spec.name)?.done === done) replacing.delete(spec.name);
      });
    replacing.set(spec.name, { hash, done });
    return done;
  };

  const provider: Provider = {
    async create(spec) {
      const found = await named(spec.name);
      if (found) return adopt(spec, found);
      await call("POST", "/networks/create", { body: { Name: network }, allow: [409] });
      for (const volume of spec.volumes) await createVolume(spec, volume.name);
      try {
        let id = await createContainer(spec);
        if (!id) {
          await pull(spec.image);
          id = await createContainer(spec);
        }
        if (!id) throw new ProviderError(404, `image ${spec.image} is missing after pulling it`);
        return existing(id);
      } catch (error) {
        // Another caller created the same name concurrently; Podman reports that as a 500 rather than a 409.
        const raced = await named(spec.name);
        if (raced) return adopt(spec, raced);
        throw error;
      }
    },

    replace: (spec) => once(spec, replaceMachine),

    async start(id) {
      const machine = await existing(id);
      if (machine.state === "running") return machine;
      if (machine.state === "suspended") {
        await containerAction(id, "unpause");
        return status(id);
      }
      try {
        await containerAction(id, "start");
      } catch (error) {
        // Another container may have taken the address this one was to keep, such as after a reboot.
        const kept = error instanceof ProviderError && (await inspect(id))?.Config.Labels?.[addressLabel];
        if (!kept) throw error;
        console.warn(`${machine.name} doesn't start at the address it kept; trying another:`, error);
        const at = `/networks/${encodeURIComponent(network)}`;
        await call("POST", `${at}/disconnect`, { body: { Container: id, Force: true }, allow: [404] });
        await call("POST", `${at}/connect`, { body: { Container: id } });
        await containerAction(id, "start");
      }
      return status(id);
    },

    async suspend(id) {
      const machine = await existing(id);
      if (machine.state !== "running") return machine;
      await containerAction(id, "pause");
      return status(id);
    },

    async stop(id) {
      const machine = await existing(id);
      if (machine.state === "stopped") return machine;
      if (machine.state === "suspended") await containerAction(id, "unpause");
      await containerAction(id, "stop", `?t=${stopTimeoutSeconds}`);
      return status(id);
    },

    status,

    async find(name) {
      const inspection = refuseForeign(await named(name), name);
      return inspection && machineFrom(inspection);
    },

    async destroy(name, options) {
      const inspection = refuseForeign(await named(name), name);
      if (options && inspection?.Id !== options.id) return;
      const next = await named(nextName(name));
      for (const container of [inspection, next]) {
        if (container && ownedFor(container.Config.Labels, name)) await removeContainer(container.Id);
      }
      for (const volume of await volumes(name)) {
        await call("DELETE", `/volumes/${encodeURIComponent(volume.Name)}`, { allow: [404] });
      }
    },

    async list() {
      const filters = JSON.stringify({ label: [`${installLabel}=${installId}`] });
      const response = await call("GET", `/containers/json?${new URLSearchParams({ all: "true", filters })}`);
      const containers = (await response.json()) as Summary[];
      const listed = containers
        .filter((container) => owned(container.Labels) && container.Labels?.[machineLabel] !== runnerName)
        .map(({ Id, Names, Labels, State, NetworkSettings }) => {
          const name = (Names[0] ?? "").replace(/^\//, "");
          return { name, machine: machine(Id, Labels?.[machineLabel] ?? name, State, NetworkSettings) };
        });
      // A replacement not under its machine's name yet counts as that machine once the old one is gone.
      const settled = listed.filter(({ name, machine }) => name === machine.name);
      const machines = listed
        .filter(
          ({ name, machine }) => name === machine.name || !settled.some((other) => other.machine.name === machine.name),
        )
        .map(({ machine }) => machine);
      const names = new Set(machines.map(({ name }) => name));
      for (const volume of await volumes()) {
        const name = volume.Labels?.[machineLabel] ?? "";
        if (names.has(name)) continue;
        names.add(name);
        machines.push({ id: "", name, state: "missing", addresses: [] });
      }
      return machines;
    },

    async ensureRunner(_cell, { image, command, env, port }) {
      const runner: MachineSpec = {
        name: runnerName,
        image,
        command,
        env,
        memoryMib: runnerMemoryMib,
        // Unbounded, since it runs every environment's functions.
        cpus: 0,
        labels: { "chunk.workload": "runner" },
        volumes: [],
        restart: true,
      };
      await once(runner, replaceRunner);
      // By name, which the network resolves to the runner's address even after it restarts with another.
      return `http://${runnerName}:${port}`;
    },
  };
  return provider;
}

/** A hash of everything a container is created from. Images count by the reference configured, not what a tag names now. */
function specHash({ image, command, env, memoryMib, cpus, volumes, restart }: MachineSpec): string {
  const parts = [image, command, env, memoryMib, cpus, volumes, restart];
  return createHash("sha256").update(JSON.stringify(parts)).digest("hex");
}

const ignore = () => {};

function stateOf(status: string): MachineState {
  if (status === "running" || status === "restarting") return "running";
  if (status === "paused") return "suspended";
  return "stopped";
}
