import { isIP, isIPv6 } from "node:net";

import { sha256 } from "../crypto.ts";
import { Workload } from "../gen/chunk/management/v1/environment_pb.ts";
import { cpusFor, type MachineSpec, type RunnerSpec } from "../providers/provider.ts";
import type { CapacityRow } from "./capacity.ts";

/** How machines are built for environments. */
export interface MachineOptions {
  /** The environment image, which core machines and function runners run. */
  image: string;
  /** The image JVM machines run, with `{java}` standing for the release's Java version. */
  jvmImage: string | undefined;
  /** Where machines reach this service. */
  managementUrl: string;
  coreMemoryMib: number;
  /** The port core's network listener binds on every interface, and JVM machines and gateways reach it on. */
  corePort: number;
  /** Passed to core as `CHUNK_SUSPEND_AFTER_SECONDS`, the idle time after which it may be suspended; unset, it never is. */
  suspendAfterSeconds?: number | undefined;
}

/** The runner image for a release's Java version, or undefined when there is none. */
export function jvmImage(template: string | undefined, javaVersion: number | null | undefined): string | undefined {
  if (!template || !javaVersion) return undefined;
  return template.replaceAll("{java}", String(javaVersion));
}

/** The first IP literal among core's addresses, which is what JVM machines and gateways accept as core's endpoint. */
export function coreHostOf(addresses: string[]): string | undefined {
  return addresses.find((address) => isIP(address) !== 0);
}

/** Machine names are unique per provider and valid hostnames, so they carry the environment ID with `_` as `-`. */
function namePrefix(environmentId: string): string {
  return `chunk-${environmentId.replaceAll("_", "-")}`;
}

export function coreMachineName(environmentId: string): string {
  return `${namePrefix(environmentId)}-core`;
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

/** Core keeps its data volume and is restarted by the host. */
export function coreMachineSpec(
  options: MachineOptions,
  environmentId: string,
  token: string,
  runner: FunctionRunner,
): MachineSpec {
  return {
    name: coreMachineName(environmentId),
    image: options.image,
    env: {
      CHUNK_ENVIRONMENT_ID: environmentId,
      CHUNK_MANAGEMENT_URL: options.managementUrl,
      CHUNK_ENVIRONMENT_TOKEN: token,
      CHUNK_CORE_BIND: `[::]:${options.corePort}`,
      CHUNK_MEMORY_MIB: String(options.coreMemoryMib),
      ...(options.suspendAfterSeconds ? { CHUNK_SUSPEND_AFTER_SECONDS: String(options.suspendAfterSeconds) } : {}),
      CHUNK_FUNCTION_RUNNER: runner.endpoint,
      CHUNK_FUNCTION_RUNNER_CREDENTIAL: runner.credential,
    },
    memoryMib: options.coreMemoryMib,
    cpus: cpusFor(options.coreMemoryMib),
    labels: { "chunk.environment": environmentId, "chunk.request": "core", "chunk.workload": "core" },
    volumes: [{ name: `${namePrefix(environmentId)}-data`, path: "/data" }],
    restart: true,
  };
}

/**
 * A JVM machine joins core directly with the credential core minted for it; it never calls this service, and is never
 * restarted by the host. It runs the runner image for its release's Java.
 */
export function capacityMachineSpec(
  options: MachineOptions,
  request: CapacityRow,
  { coreHost, credential }: { coreHost: string; credential: string },
): MachineSpec {
  const workload = workloadName(request.workload);
  const host = isIPv6(coreHost) ? `[${coreHost}]` : coreHost;
  const env = {
    CHUNK_ENVIRONMENT_ID: request.environment_id,
    CHUNK_RELEASE_ID: request.release_id,
    CHUNK_APP_ID: request.app_id,
    CHUNK_MACHINE_PROFILE: request.machine_profile,
    CHUNK_CORE_ENDPOINT: `http://${host}:${options.corePort}`,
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
