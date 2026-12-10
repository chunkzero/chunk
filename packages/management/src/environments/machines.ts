import { isIPv6 } from "node:net";

import { sha256 } from "../crypto.ts";
import { Workload } from "../gen/chunk/management/v1/environment_pb.ts";
import { cpusFor, type MachineSpec, type RunnerSpec } from "../providers/provider.ts";
import type { CapacityRow } from "./capacity.ts";

/** How machines are built for environments. */
export interface MachineOptions {
  /** The environment image, which cells and function runners run. */
  image: string;
  /** The image JVM machines run, with `{java}` standing for the release's Java version. */
  jvmImage: string | undefined;
  /** Where machines reach this service. */
  managementUrl: string;
  /** Each new cell's memory; its cores may take all of it but `cellReserveMib`. */
  cellMemoryMib: number;
  /** What each new cell's cores' state directories may take before sleepers' local stores are evicted. */
  cellDiskMib: number;
  /** How many active cells the reconciler keeps at most; draining ones come on top until destroyed. */
  cellsMax: number;
  /** The share of the active cells' memory, in percent, kept free beyond the largest core's limit. */
  cellHeadroomPercent: number;
  /** How long a draining cell's awake cores may stay before they are restarted elsewhere. */
  cellDrainSeconds: number;
  /** The first slot port on each cell; each core listens at its own port from here. */
  corePort: number;
}

/** What a cell keeps for its agent and page cache, outside its cores' limits. */
export const cellReserveMib = 256;

/** The runner image for a release's Java version, or undefined when there is none. */
export function jvmImage(template: string | undefined, javaVersion: number | null | undefined): string | undefined {
  if (!template || !javaVersion) return undefined;
  return template.replaceAll("{java}", String(javaVersion));
}

/** Machine names are unique per provider and valid hostnames, so they carry the environment ID with `_` as `-`. */
function namePrefix(environmentId: string): string {
  return `chunk-${environmentId.replaceAll("_", "-")}`;
}

/** A cell's machine name, from its install's ID and its own number: readable, and never used again. */
export function cellMachineName(installId: string, seq: bigint): string {
  return `chunk-cell-${installId.slice(0, 8)}-${seq}`;
}

/** Stable per request, so a replacement machine takes the name of the one it replaces. */
export function capacityMachineName(request: Pick<CapacityRow, "environment_id" | "request_id" | "workload">): string {
  return `${namePrefix(request.environment_id)}-${workloadName(request.workload)}-${sha256(request.request_id).toString("hex").slice(0, 12)}`;
}

function workloadName(workload: Workload): string {
  return workload === Workload.JVM ? "jvm" : "unknown";
}

/** The port function runners serve cores on. */
const runnerPort = 25570;

/** A function runner, which checks cores' credentials with `key`. */
export function runnerSpec(options: MachineOptions, key: string): RunnerSpec {
  return {
    image: options.image,
    command: ["/usr/local/bin/chunk-runner"],
    env: { CHUNK_RUNNER_KEY: key, CHUNK_RUNNER_BIND: `0.0.0.0:${runnerPort}` },
    port: runnerPort,
  };
}

/** Where core runs its backend functions. */
export interface FunctionRunner {
  endpoint: string;
  credential: string;
}

/**
 * A cell runs the image's `chunk-cell` agent, which dials management with `token` and runs the cores it lists. It keeps
 * their local stores on its volume, mounted where the image lets its user write, and is restarted by the host.
 */
export function cellSpec(
  options: MachineOptions,
  cell: { id: string; machine_name: string },
  token: string,
): MachineSpec {
  return {
    name: cell.machine_name,
    image: options.image,
    command: ["/usr/local/bin/chunk-cell"],
    env: { CHUNK_MANAGEMENT_URL: options.managementUrl, CHUNK_CELL_TOKEN: token, CHUNK_CELL_STATE: "/data" },
    memoryMib: options.cellMemoryMib,
    cpus: cpusFor(options.cellMemoryMib),
    labels: { "chunk.cell": cell.id, "chunk.workload": "cell" },
    volumes: [{ name: `${cell.machine_name}-state`, path: "/data" }],
    restart: true,
  };
}

/** Core's endpoint on its cell, where its JVMs and gateways reach it. */
export function coreEndpoint(address: string, port: number): string {
  return `http://${isIPv6(address) ? `[${address}]` : address}:${port}`;
}

/**
 * A JVM machine joins core at `core`, its endpoint, directly with the credential core minted for it; it never calls this service, and is never
 * restarted by the host. It runs the runner image for its release's Java.
 */
export function capacityMachineSpec(
  options: Pick<MachineOptions, "jvmImage">,
  request: CapacityRow,
  { core, credential }: { core: string; credential: string },
): MachineSpec {
  const workload = workloadName(request.workload);
  const env = {
    CHUNK_ENVIRONMENT_ID: request.environment_id,
    CHUNK_RELEASE_ID: request.release_id,
    CHUNK_APP_ID: request.app_id,
    CHUNK_MACHINE_PROFILE: request.machine_profile,
    CHUNK_CORE_ENDPOINT: core,
    CHUNK_JVM_CREDENTIAL: credential,
  };
  const image = jvmImage(options.jvmImage, request.java_version);
  if (!image) throw new Error(`no JVM image is configured for Java ${request.java_version ?? "(none)"}`);
  return {
    name: capacityMachineName(request),
    image,
    env,
    memoryMib: request.memory_mib,
    cpus: cpusFor(request.memory_mib),
    labels: {
      "chunk.environment": request.environment_id,
      "chunk.request": request.request_id,
      "chunk.workload": workload,
    },
    volumes: [],
    restart: false,
  };
}
