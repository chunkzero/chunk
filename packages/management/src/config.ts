import type { Backups } from "./backups.ts";
import { cellReserveMib } from "./environments/machines.ts";
import type { ProviderTimeouts } from "./providers/bounded.ts";
import type { ArchiveLimits } from "./releases/archive.ts";
import type { Bucket } from "./s3.ts";

export interface Config {
  databaseUrl: string;
  /** 32 bytes; encrypts secrets and signs upload URLs. */
  secretKey: Uint8Array;
  /** Bootstraps the operator's first API token. */
  operatorToken: string | undefined;
  /** How clients reach this service; used in upload and login URLs. */
  publicUrl: string;
  host: string;
  port: number;
  /** Release archives live under here unless `releaseStore` is set. */
  dataDir: string;
  /** Where release archives live instead of `dataDir`. */
  releaseStore: ReleaseBucket | undefined;
  archiveLimits: ArchiveLimits;
  /** Where players reach environments; unset leaves environments without hostnames. */
  gateways: Gateways | undefined;
  /** Bootstraps the token gateways call GatewayService with. */
  gatewayToken: string | undefined;
  /** Where environments replicate their logs; unset turns replication off. */
  logStore: LogStore | undefined;
  /** Database backups to copy to the release store's bucket, or else the log store's; unset copies none. */
  backups: Backups | undefined;
  coreLimits: CoreLimits;
  /** How environments get machines; unset leaves every environment unprovisioned. */
  machines: Machines | undefined;
  /** The dashboard's static build; unset serves no dashboard. */
  dashboardDir: string | undefined;
}

/** What each environment's core may use. */
export interface CoreLimits {
  /** Cores are placed only where the awake ones' limits fit the cell's memory together. */
  memoryMib: number;
  /** The most its state directory may take: its database, log, releases and assets. */
  diskMib: number;
}

export interface Machines {
  /** A Docker-compatible engine socket, as unix://<path>. */
  dockerHost: string;
  /** The container network machines share. */
  network: string;
  image: string;
  /** The image JVM machines run, with `{java}` standing for the release's Java version; unset, no JVM can run. */
  jvmImage: string | undefined;
  managementUrl: string;
  /** Each cell's memory, which its cores' limits share. */
  cellMemoryMib: number;
  /** What each cell's cores' state directories may take before sleepers' local stores are evicted. */
  cellDiskMib: number;
  /** How many active cells the reconciler keeps at most; unset, 1 with the Docker provider and unbounded otherwise. */
  cellsMax: number | undefined;
  /** The share of the fleet's memory, in percent, kept free beyond one core's limit. */
  cellHeadroomPercent: number;
  /** How long a draining cell's awake cores may stay before they are restarted elsewhere. */
  cellDrainSeconds: number;
  /** The first core slot port on each cell. */
  corePort: number;
  /** How long an environment stays idle before it sleeps, until a player logs in; unset, environments never sleep. */
  suspendAfterSeconds: number | undefined;
  /** How many environments the reconciler works on at once. */
  concurrency: number;
  /** How long the reconciler waits for each provider call. */
  timeouts: ProviderTimeouts;
  /** How long a capacity request retries a provider with no room, or one timing out, before it fails. */
  capacityRetryMs: number;
}

/** An S3-compatible bucket; each environment replicates below `<prefix><environment ID>/`. */
export interface LogStore {
  endpoint: string;
  region: string;
  bucket: string;
  prefix: string;
  /** The operator's credentials, which environments get only with `sharedCredentials`. */
  accessKeyId: string;
  secretAccessKey: string;
  /** Hands every environment the operator's credentials, trusting each with every other environment's logs. */
  sharedCredentials: boolean;
  /** Where environments' prefix-limited credentials come from, unless `sharedCredentials`. */
  stsEndpoint: string;
  roleArn: string;
  credentialSeconds: number;
}

/** An S3-compatible bucket holding release archives below `prefix`. */
export interface ReleaseBucket extends Bucket {
  prefix: string;
  /** The endpoint clients upload to; machines and this service use `endpoint`. */
  publicEndpoint: string;
}

export interface Gateways {
  /** Environments get hostnames below this domain, whose wildcard the operator points at the gateways. */
  domain: string;
  /** The port players connect to. */
  port: number;
}

type Env = Record<string, string | undefined>;

/** The first core slot port on each cell unless `CHUNK_CORE_PORT` says otherwise. */
export const defaultCorePort = 7070;

export function loadConfig(env: Env = process.env): Config {
  const port = Number(env.PORT ?? "8080");
  if (!Number.isInteger(port) || port < 0 || port > 65_535) {
    throw new Error("PORT must be a port number");
  }
  const secretKey = Buffer.from(required(env, "CHUNK_SECRET_KEY"), "base64");
  if (secretKey.length !== 32) {
    throw new Error("CHUNK_SECRET_KEY must be 32 bytes, base64-encoded (for example `openssl rand -base64 32`)");
  }
  const coreLimits = {
    memoryMib: positive(env, "CHUNK_CORE_MEMORY_MIB", 512),
    diskMib: positive(env, "CHUNK_CORE_DISK_MIB", 8192),
  };
  const releaseStore = releaseStoreOf(env);
  const logStore = logStoreOf(env);
  const backupDir = env.CHUNK_BACKUP_DIR;
  const bucket = releaseStore ?? logStore;
  const publicUrl = (env.CHUNK_PUBLIC_URL ?? `http://localhost:${port}`).replace(/\/+$/, "");
  return {
    databaseUrl: required(env, "DATABASE_URL"),
    secretKey,
    operatorToken: token(env, "CHUNK_OPERATOR_TOKEN"),
    publicUrl,
    host: env.HOST ?? "0.0.0.0",
    port,
    dataDir: env.CHUNK_DATA_DIR ?? "data",
    releaseStore,
    backups: backupDir && bucket ? { directory: backupDir, bucket } : undefined,
    archiveLimits: {
      maxExpandedBytes: positive(env, "CHUNK_MAX_RELEASE_EXPANDED_BYTES", 8 * 1024 ** 3),
      maxEntries: positive(env, "CHUNK_MAX_RELEASE_ENTRIES", 100_000),
    },
    gateways: gatewaysOf(env),
    gatewayToken: token(env, "CHUNK_GATEWAY_TOKEN"),
    logStore,
    coreLimits,
    machines: machinesOf(env, publicUrl, coreLimits),
    dashboardDir: env.CHUNK_DASHBOARD_DIR || undefined,
  };
}

function machinesOf(env: Env, publicUrl: string, coreLimits: CoreLimits): Machines | undefined {
  const image = env.CHUNK_ENVIRONMENT_IMAGE;
  if (!image) return undefined;
  const jvmImage = env.CHUNK_JVM_IMAGE || undefined;
  if (jvmImage !== undefined && !jvmImage.includes("{java}")) {
    throw new Error("CHUNK_JVM_IMAGE must contain {java}, which stands for a release's Java version");
  }
  const cellMemoryMib = positive(env, "CHUNK_CELL_MEMORY_MIB", 4096);
  if (coreLimits.memoryMib > cellMemoryMib - cellReserveMib) {
    throw new Error(
      `CHUNK_CORE_MEMORY_MIB (${coreLimits.memoryMib}) must be at most CHUNK_CELL_MEMORY_MIB (${cellMemoryMib}) less ${cellReserveMib}`,
    );
  }
  return {
    dockerHost: env.DOCKER_HOST ?? "unix:///var/run/docker.sock",
    network: env.CHUNK_MACHINE_NETWORK ?? "chunk",
    image,
    jvmImage,
    managementUrl: env.CHUNK_MACHINE_MANAGEMENT_URL ?? publicUrl,
    cellMemoryMib,
    cellDiskMib: positive(env, "CHUNK_CELL_DISK_MIB", 32_768),
    cellsMax: env.CHUNK_CELLS_MAX ? positive(env, "CHUNK_CELLS_MAX", 1) : undefined,
    cellHeadroomPercent: percent(env, "CHUNK_CELL_HEADROOM_PERCENT", 10),
    cellDrainSeconds: positive(env, "CHUNK_CELL_DRAIN_SECONDS", 3600),
    corePort: positive(env, "CHUNK_CORE_PORT", defaultCorePort),
    suspendAfterSeconds: env.CHUNK_MACHINE_SUSPEND_AFTER_SECONDS
      ? positive(env, "CHUNK_MACHINE_SUSPEND_AFTER_SECONDS", 0)
      : undefined,
    concurrency: positive(env, "CHUNK_RECONCILE_CONCURRENCY", 8),
    timeouts: {
      startMs: positive(env, "CHUNK_PROVIDER_START_TIMEOUT_SECONDS", 120) * 1000,
      callMs: positive(env, "CHUNK_PROVIDER_TIMEOUT_SECONDS", 60) * 1000,
    },
    capacityRetryMs: positive(env, "CHUNK_CAPACITY_RETRY_SECONDS", 300) * 1000,
  };
}

function token(env: Env, name: string): string | undefined {
  const value = env[name] || undefined;
  if (value !== undefined && value.length < 32) throw new Error(`${name} must be at least 32 characters`);
  return value;
}

function logStoreOf(env: Env): LogStore | undefined {
  const bucket = env.CHUNK_LOG_STORE_BUCKET;
  if (!bucket) return undefined;
  const endpoint = required(env, "CHUNK_LOG_STORE_ENDPOINT");
  const sharedCredentials = env.CHUNK_LOG_STORE_SHARED_CREDENTIALS === "1";
  return {
    endpoint,
    region: env.CHUNK_LOG_STORE_REGION ?? "us-east-1",
    bucket,
    prefix: env.CHUNK_LOG_STORE_PREFIX ?? "environments/",
    accessKeyId: required(env, "CHUNK_LOG_STORE_ACCESS_KEY_ID"),
    secretAccessKey: required(env, "CHUNK_LOG_STORE_SECRET_ACCESS_KEY"),
    sharedCredentials,
    stsEndpoint: env.CHUNK_LOG_STORE_STS_ENDPOINT ?? endpoint,
    roleArn: sharedCredentials ? "" : required(env, "CHUNK_LOG_STORE_ROLE_ARN"),
    credentialSeconds: positive(env, "CHUNK_LOG_STORE_CREDENTIAL_SECONDS", 3600),
  };
}

/** Connection settings left unset fall back to the log store's, for installs that keep both in one bucket. */
function releaseStoreOf(env: Env): ReleaseBucket | undefined {
  const bucket = env.CHUNK_RELEASE_STORE_BUCKET;
  if (!bucket) return undefined;
  const setting = (name: string) => env[`CHUNK_RELEASE_STORE_${name}`] || env[`CHUNK_LOG_STORE_${name}`];
  const connection = (name: string) => {
    const value = setting(name);
    if (!value) throw new Error(`CHUNK_RELEASE_STORE_${name} is required`);
    return value;
  };
  const endpoint = connection("ENDPOINT");
  return {
    endpoint,
    publicEndpoint: env.CHUNK_RELEASE_STORE_PUBLIC_ENDPOINT || endpoint,
    region: setting("REGION") ?? "us-east-1",
    bucket,
    prefix: env.CHUNK_RELEASE_STORE_PREFIX ?? "releases/",
    accessKeyId: connection("ACCESS_KEY_ID"),
    secretAccessKey: connection("SECRET_ACCESS_KEY"),
  };
}

function gatewaysOf(env: Env): Gateways | undefined {
  const domain = env.CHUNK_GATEWAY_DOMAIN?.toLowerCase().replace(/\.$/, "");
  if (!domain) return undefined;
  const port = Number(env.CHUNK_GATEWAY_PORT ?? "25565");
  if (!Number.isInteger(port) || port < 1 || port > 65_535) {
    throw new Error("CHUNK_GATEWAY_PORT must be a port number");
  }
  return { domain, port };
}

function positive(env: Env, name: string, fallback: number): number {
  const value = Number(env[name] ?? fallback);
  if (!Number.isSafeInteger(value) || value < 1) throw new Error(`${name} must be a positive integer`);
  return value;
}

function percent(env: Env, name: string, fallback: number): number {
  const value = Number(env[name] ?? fallback);
  if (!Number.isSafeInteger(value) || value < 0 || value > 100) throw new Error(`${name} must be from 0 to 100`);
  return value;
}

function required(env: Env, name: string): string {
  const value = env[name];
  if (!value) throw new Error(`${name} is required`);
  return value;
}
