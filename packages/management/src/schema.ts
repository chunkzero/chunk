// The database's tables, the source of truth for `migrations/`: after changing them, run `pnpm db:generate` and review
// the migration it writes. Enum columns store chunk.management.v1 enum numbers.
import { sql } from "drizzle-orm";
import {
  bigint,
  bigserial,
  boolean,
  check,
  customType,
  doublePrecision,
  foreignKey,
  index,
  integer,
  pgTable,
  primaryKey,
  smallint,
  text,
  timestamp,
  unique,
  uniqueIndex,
} from "drizzle-orm/pg-core";

import type { AssetRevisionState } from "./gen/chunk/management/v1/assets_pb.ts";
import type { CellEnforcement, CoreExitReason, CoreState } from "./gen/chunk/management/v1/cell_pb.ts";
import type { DeploymentState, LogSeverity, LogSource, SleepingPingMode } from "./gen/chunk/management/v1/common_pb.ts";
import type { DeploymentTrigger, ReleaseState } from "./gen/chunk/management/v1/deployments_pb.ts";
import type { DomainState } from "./gen/chunk/management/v1/domains_pb.ts";
import type { CapacityState, Workload } from "./gen/chunk/management/v1/environment_pb.ts";
import type { EnvironmentState } from "./gen/chunk/management/v1/projects_pb.ts";
import type { ReleaseManifest } from "./releases/manifest.ts";

const bytea = customType<{ data: Uint8Array }>({ dataType: () => "bytea" });
/** jsonb that Bun.SQL encodes and parses itself; it would encode the JSON text Drizzle's `jsonb` sends as a string. */
const jsonb = <T>() => customType<{ data: T }>({ dataType: () => "jsonb" })();
const int8 = () => bigint({ mode: "bigint" });
const seq = () => bigserial({ mode: "bigint" }).notNull().unique();
const time = () => timestamp({ withTimezone: true });
const createTime = () => time().notNull().defaultNow();
const environmentId = () =>
  text()
    .notNull()
    .references(() => environments.id, { onDelete: "cascade" });

/** Request IDs are scoped to the calling principal and its token's project scope. */
export const idempotentRequests = pgTable(
  "idempotent_requests",
  {
    scope: text().notNull(),
    request_id: text().notNull(),
    method: text().notNull(),
    fingerprint: bytea().notNull(),
    response: bytea(),
    /** The project the response belongs to, which a replay's caller must still reach. */
    project_id: text(),
    create_time: createTime(),
  },
  (t) => [primaryKey({ columns: [t.scope, t.request_id] })],
);

export const projects = pgTable(
  "projects",
  {
    seq: seq(),
    id: text().primaryKey(),
    owner_id: text().notNull(),
    name: text().notNull(),
    create_time: createTime(),
    /** The asset revision `chunk platform assets push` last published; empty before the first. */
    asset_head_id: text().notNull().default(""),
  },
  (t) => [unique().on(t.owner_id, t.name)],
);

/** Environment and gateway tokens authenticate processes rather than people; their principal_id is empty. */
export const apiTokens = pgTable(
  "api_tokens",
  {
    seq: seq(),
    id: text().primaryKey(),
    principal_id: text().notNull(),
    name: text().notNull(),
    project_id: text().references(() => projects.id, { onDelete: "cascade" }),
    secret_hash: bytea().notNull().unique(),
    create_time: createTime(),
    expire_time: time(),
    revoke_time: time(),
    kind: text().notNull().default("person"),
    environment_id: text().references(() => environments.id, { onDelete: "cascade" }),
    /** A renewing token's expire_time slides forward each time it authenticates. */
    renews: boolean().notNull().default(false),
  },
  (t) => [
    index("api_tokens_principal").on(t.principal_id, t.seq),
    index("api_tokens_environment")
      .on(t.environment_id)
      .where(sql`${t.environment_id} is not null`),
  ],
);

export const logins = pgTable("logins", {
  id_hash: bytea().primaryKey(),
  user_code: text().notNull().unique(),
  client_name: text().notNull(),
  expire_time: time().notNull(),
  principal_id: text(),
  token_id: text(),
  /** The approved token's secret, sealed with the operator key, served to polls until expire_time. */
  token_secret: bytea(),
  create_time: createTime(),
});

/**
 * Machines that each run many environments' cores, one process per core under the `chunk-cell` agent. The agent dials
 * `CellService` with its token and runs the cores management lists for it.
 */
export const cells = pgTable(
  "cells",
  {
    seq: seq(),
    id: text().primaryKey(),
    /** The provider machine's name, and its ID once created. */
    machine_name: text().notNull().unique(),
    machine_id: text().notNull().default(""),
    /** What awake cores' limits may add up to. */
    memory_mib: integer().notNull(),
    cpus: integer().notNull(),
    /** What its cores' state directories may take before sleepers' local stores are evicted. */
    disk_mib: integer().notNull(),
    /** The environment image it was created with; a cell on another is replaced or drained. */
    image: text().notNull(),
    /** `active` takes new cores; `draining` takes none, and is destroyed once empty. */
    state: text().$type<CellStatus>().notNull().default("active"),
    /** Set while draining: when its remaining awake cores are restarted elsewhere. */
    drain_deadline: time(),
    /** The agent's token, sealed, saved before the machine is created; and its SHA-256, which authenticates the agent. */
    token: bytea().notNull(),
    token_hash: bytea().notNull().unique(),
    /** Advances with every change to the cell's desired cores. */
    revision: int8()
      .notNull()
      .default(sql`1`),
    /** The function runner beside the cell, which its cores run backend functions on; empty until ensured. */
    runner_endpoint: text().notNull().default(""),
    // The agent's latest attach: its run, image version, and the address its cores listen at.
    instance_id: text().notNull().default(""),
    version: text().notNull().default(""),
    address: text().notNull().default(""),
    // The agent's latest report from that run.
    enforcement: smallint().$type<CellEnforcement>().notNull().default(0),
    enforcement_message: text().notNull().default(""),
    reported_revision: int8()
      .notNull()
      .default(sql`0`),
    report_time: time(),
    create_time: createTime(),
  },
  (t) => [check("cells_state", sql`${t.state} in ('active', 'draining')`)],
);

export type CellStatus = "active" | "draining";

/** Each core the cell's agent last reported, by environment, replaced whole by every report. */
export const cellCores = pgTable(
  "cell_cores",
  {
    cell_id: text()
      .notNull()
      .references(() => cells.id, { onDelete: "cascade" }),
    environment_id: text().notNull(),
    state: smallint().$type<CoreState>().notNull(),
    failures: integer().notNull(),
    resident_bytes: int8().notNull(),
    cpu_micros: int8().notNull(),
    disk_bytes: int8().notNull(),
    upload_lag_bytes: int8().notNull(),
    message: text().notNull(),
    exit_reason: smallint().$type<CoreExitReason>().notNull(),
    exit_time: time(),
    /** The exit code of the process's latest exit; null when it was killed or has not exited. */
    exit_code: integer(),
    /** The port the core's process listens at; 0 without a process. */
    slot_port: integer().notNull().default(0),
  },
  (t) => [primaryKey({ columns: [t.cell_id, t.environment_id] }), index("cell_cores_environment").on(t.environment_id)],
);

export const environments = pgTable(
  "environments",
  {
    seq: seq(),
    id: text().primaryKey(),
    project_id: text()
      .notNull()
      .references(() => projects.id, { onDelete: "cascade" }),
    name: text().notNull(),
    state: smallint().$type<EnvironmentState>().notNull(),
    active_deployment_id: text().notNull().default(""),
    hostname: text().notNull().default(""),
    sleeping_ping: smallint().$type<SleepingPingMode>().notNull(),
    online_players: integer().notNull().default(0),
    forked_from_environment_id: text().notNull().default(""),
    forked_from_snapshot_id: text().notNull().default(""),
    create_time: createTime(),
    /** The desired-state revision Attach streams; every change to what core should serve advances it. */
    revision: int8()
      .notNull()
      .default(sql`1`),
    // The current core owner: its lease, the highest log epoch seen, its instance, and since when it owns the
    // environment, on management's clock.
    lease: int8()
      .notNull()
      .default(sql`0`),
    epoch: int8()
      .notNull()
      .default(sql`0`),
    owner_instance_id: text().notNull().default(""),
    owner_since: time(),
    // The latest accepted status report under the current lease.
    /** Whether core routes players: a deployment is active, and gateways may log players in. */
    serving: boolean().notNull().default(false),
    /** The deployments resident in core's backend, loading or not, as that report said. */
    resident_deployment_ids: text().array().notNull().default([]),
    /** Whether the latest accepted report under the current lease read the resident set rather than repeating it. */
    resident_deployments_known: boolean().notNull().default(false),
    /** The server-list status gateways last answered for each hostname, as they answer it while the environment sleeps. */
    pings: jsonb<Record<string, string>>()
      .notNull()
      .default(sql`'{}'::jsonb`),
    report_sequence: int8()
      .notNull()
      .default(sql`0`),
    report_desired_revision: int8()
      .notNull()
      .default(sql`0`),
    ready_to_suspend: boolean().notNull().default(false),
    /** The login count of the latest accepted report from the lease owner's core instance. */
    report_logins: int8()
      .notNull()
      .default(sql`0`),
    // The stored wake alarm, keyed by (epoch, generation); a null due time means no alarm.
    alarm_epoch: int8()
      .notNull()
      .default(sql`0`),
    alarm_generation: int8()
      .notNull()
      .default(sql`0`),
    alarm_due_seconds: int8(),
    alarm_due_nanos: integer(),
    alarm_fired: boolean().notNull().default(false),
    /** Core's token, sealed, issued before core first runs. */
    core_token: bytea(),
    // The cell holding core, and core's slot there: the port it listens at and the uid it runs as. A sleeping core
    // keeps its cell, which holds its local store, until it wakes somewhere else.
    cell_id: text().references(() => cells.id),
    slot_port: integer(),
    slot_uid: integer(),
    /** Whether core should run on its cell; false while the environment sleeps. */
    core_running: boolean().notNull().default(false),
    /** When core last stopped running, which orders sleepers' local stores for eviction. */
    core_stop_time: time(),
    /** Counts core's starts, so its cell replaces the process at each one, even having missed the stop before it. */
    core_start: int8()
      .notNull()
      .default(sql`0`),
    /** Core's log upload rate; its other limits are the install's (`CoreLimits`). */
    upload_kib_per_second: integer().notNull().default(4096),
    // Accepted wakes that advanced the revision within the current one-minute window, for the per-environment
    // limit, and the login wakes among them that no login reported since has confirmed yet.
    wake_window_start: time().notNull().defaultNow(),
    wake_count: integer().notNull().default(0),
    wake_logins_pending: integer().notNull().default(0),
    // How long a deployment keeps running once another replaces it: after the max age its sessions take no
    // reconnects and its players move to the current deployment, and at the deadline its JVMs stop.
    drain_max_age_seconds: integer().notNull().default(10800),
    drain_deadline_seconds: integer().notNull().default(14400),
    /** Names the environment in its resource pack URLs, which players' clients fetch without other credentials. */
    pack_token: text()
      .notNull()
      .unique()
      .default(sql`replace(gen_random_uuid()::text || gen_random_uuid()::text, '-', '')`),
  },
  (t) => [
    unique().on(t.project_id, t.name),
    uniqueIndex("environments_cell_port").on(t.cell_id, t.slot_port),
    uniqueIndex("environments_cell_uid").on(t.cell_id, t.slot_uid),
    check(
      "environments_slot",
      sql`(${t.cell_id} is null) = (${t.slot_port} is null) and (${t.cell_id} is null) = (${t.slot_uid} is null)`,
    ),
    check("environments_drain_max_age_seconds_check", sql`${t.drain_max_age_seconds} > 0`),
    check("environments_drain_deadline_seconds_check", sql`${t.drain_deadline_seconds} > 0`),
    check("drain_deadline_after_max_age", sql`${t.drain_deadline_seconds} >= ${t.drain_max_age_seconds}`),
  ],
);

export const releases = pgTable(
  "releases",
  {
    project_id: text()
      .notNull()
      .references(() => projects.id, { onDelete: "cascade" }),
    id: text().notNull(),
    state: smallint().$type<ReleaseState>().notNull(),
    archive_sha256: text().notNull(),
    archive_size_bytes: int8().notNull(),
    manifest: jsonb<ReleaseManifest>(),
    create_time: createTime(),
  },
  (t) => [primaryKey({ columns: [t.project_id, t.id] })],
);

/** Asset revisions by the SHA-256 of their canonical manifest. */
export const assetRevisions = pgTable(
  "asset_revisions",
  {
    seq: seq(),
    project_id: text()
      .notNull()
      .references(() => projects.id, { onDelete: "cascade" }),
    id: text().notNull(),
    state: smallint().$type<AssetRevisionState>().notNull(),
    manifest: bytea().notNull(),
    /** The distinct bytes of its blobs. */
    size_bytes: int8().notNull(),
    create_time: createTime(),
    /** Collection keeps the revision until then, as long as the upload URLs of its latest declaration last. */
    protected_until: time().notNull().defaultNow(),
  },
  (t) => [primaryKey({ columns: [t.project_id, t.id] }), index("asset_revisions_project").on(t.project_id, t.seq)],
);

/** Each distinct blob of an asset revision, and whether the revision holds it as a resource pack. */
export const assetRevisionBlobs = pgTable(
  "asset_revision_blobs",
  {
    project_id: text().notNull(),
    revision_id: text().notNull(),
    sha256: text().notNull(),
    pack: boolean().notNull(),
  },
  (t) => [
    primaryKey({ columns: [t.project_id, t.revision_id, t.sha256] }),
    foreignKey({
      columns: [t.project_id, t.revision_id],
      foreignColumns: [assetRevisions.project_id, assetRevisions.id],
    }).onDelete("cascade"),
  ],
);

/** The blobs the release store holds verified for a project: their size and SHA-1, which packs are checked against. */
export const assetBlobs = pgTable(
  "asset_blobs",
  {
    project_id: text()
      .notNull()
      .references(() => projects.id, { onDelete: "cascade" }),
    sha256: text().notNull(),
    size_bytes: int8().notNull(),
    sha1: text().notNull(),
    create_time: createTime(),
  },
  (t) => [primaryKey({ columns: [t.project_id, t.sha256] })],
);

/** Blobs whose database rows are gone and whose release store objects are yet to be deleted. */
export const assetDeletions = pgTable(
  "asset_deletions",
  {
    project_id: text()
      .notNull()
      .references(() => projects.id, { onDelete: "cascade" }),
    sha256: text().notNull(),
    create_time: createTime(),
  },
  (t) => [primaryKey({ columns: [t.project_id, t.sha256] })],
);

export const deployments = pgTable(
  "deployments",
  {
    seq: seq(),
    id: text().primaryKey(),
    environment_id: environmentId(),
    release_id: text().notNull(),
    state: smallint().$type<DeploymentState>().notNull(),
    trigger: smallint().$type<DeploymentTrigger>().notNull(),
    message: text().notNull().default(""),
    create_time: createTime(),
    update_time: time().notNull().defaultNow(),
    activate_time: time(),
    /** Stop the deployments this one replaces at once instead of draining them. */
    stop_previous: boolean().notNull().default(false),
    asset_revision_id: text().notNull(),
    source: jsonb<DeploymentSource>(),
    creator: text().notNull().default(""),
  },
  (t) => [index("deployments_environment").on(t.environment_id, t.seq)],
);

/** What a deployment's release was built from. */
export interface DeploymentSource {
  commit: string;
  branch: string;
  subject: string;
  modified: boolean;
}

/** A deleted secret keeps its row without a value, so a later set continues its versions. */
export const secrets = pgTable(
  "secrets",
  {
    environment_id: environmentId(),
    name: text().notNull(),
    version: int8().notNull(),
    ciphertext: bytea(),
    update_time: time().notNull().defaultNow(),
  },
  (t) => [primaryKey({ columns: [t.environment_id, t.name] })],
);

export const domains = pgTable(
  "domains",
  {
    seq: seq(),
    id: text().primaryKey(),
    environment_id: environmentId(),
    hostname: text().notNull(),
    state: smallint().$type<DomainState>().notNull(),
    challenge: text().notNull(),
    create_time: createTime(),
  },
  (t) => [
    unique().on(t.environment_id, t.hostname),
    // Several environments may claim a hostname, but only one can verify it (DOMAIN_STATE_VERIFIED).
    uniqueIndex("domains_verified_hostname")
      .on(t.hostname)
      .where(sql`${t.state} = 2`),
  ],
);

/**
 * Core instances another core's attach replaced; they never own the environment again. Each owned the environment
 * from `owned_since` until `superseded_time`, on management's clock.
 */
export const supersededInstances = pgTable(
  "superseded_instances",
  {
    environment_id: environmentId(),
    instance_id: text().notNull(),
    owned_since: time(),
    superseded_time: time().notNull().defaultNow(),
  },
  (t) => [primaryKey({ columns: [t.environment_id, t.instance_id] })],
);

/** Usage spans, each cut to the interval its core instance owned the environment. */
export const usageRecords = pgTable(
  "usage_records",
  {
    environment_id: environmentId(),
    id: text().notNull(),
    instance_id: text().notNull().default(""),
    start_time: time().notNull(),
    end_time: time().notNull(),
    player_seconds: int8().notNull(),
  },
  (t) => [primaryKey({ columns: [t.environment_id, t.id] })],
);

export const logEntries = pgTable(
  "log_entries",
  {
    seq: bigserial({ mode: "bigint" }).primaryKey(),
    environment_id: environmentId(),
    instance_id: text().notNull(),
    sequence: int8().notNull(),
    time: time().notNull(),
    source: smallint().$type<LogSource>().notNull(),
    severity: smallint().$type<LogSeverity>().notNull(),
    message: text().notNull(),
    app_id: text().notNull(),
    deployment_id: text().notNull(),
  },
  (t) => [
    unique().on(t.environment_id, t.instance_id, t.sequence),
    index("log_entries_environment").on(t.environment_id, t.seq),
    index("log_entries_problems")
      .on(t.environment_id, t.seq)
      .where(sql`${t.severity} >= 3`),
    // Entries arrive in about the order of their times, so this stays tiny.
    index("log_entries_time").using("brin", t.time),
  ],
);

/** A metric with one set of labels, as one process reported it: an environment's core or a cell's agent. */
export const metricSeries = pgTable(
  "metric_series",
  {
    id: bigserial({ mode: "bigint" }).primaryKey(),
    environment_id: text().references(() => environments.id, { onDelete: "cascade" }),
    cell_id: text().references(() => cells.id, { onDelete: "cascade" }),
    instance_id: text().notNull(),
    name: text().notNull(),
    labels: jsonb<Record<string, string>>().notNull(),
    create_time: createTime(),
  },
  (t) => [
    unique("metric_series_identity")
      .on(t.environment_id, t.cell_id, t.name, t.instance_id, t.labels)
      .nullsNotDistinct(),
    index("metric_series_cell").on(t.cell_id, t.name),
    check("metric_series_subject", sql`num_nonnulls(${t.environment_id}, ${t.cell_id}) = 1`),
  ],
);

/** A series' samples, summed up over spans of `step` seconds; each sample counts once at every step kept. */
export const metricPoints = pgTable(
  "metric_points",
  {
    series_id: int8()
      .notNull()
      .references(() => metricSeries.id, { onDelete: "cascade" }),
    step: integer().notNull(),
    time: time().notNull(),
    count: integer().notNull(),
    sum: doublePrecision().notNull(),
    max: doublePrecision().notNull(),
    /** When its latest sample was taken, which a counter's rate is measured between. */
    last_time: time().notNull(),
  },
  (t) => [primaryKey({ columns: [t.series_id, t.step, t.time] }), index("metric_points_age").on(t.step, t.time)],
);

/**
 * EnsureCapacity intents. The reconciler provisions PROVISIONING ones and removes the machines of releasing or failed
 * ones.
 */
export const capacityRequests = pgTable(
  "capacity_requests",
  {
    environment_id: environmentId(),
    request_id: text().notNull(),
    workload: smallint().$type<Workload>().notNull(),
    machine_profile: text().notNull(),
    release_id: text().notNull(),
    app_id: text().notNull(),
    memory_mib: integer().notNull(),
    /** The release's Java version, which picks its machine's runner image. */
    java_version: integer(),
    state: smallint().$type<CapacityState>().notNull(),
    message: text().notNull().default(""),
    machine_id: text().notNull().default(""),
    machine_addresses: text().array().notNull().default([]),
    torn_down: boolean().notNull().default(false),
    /** Whether the reconciler ever started the request's JVM machine; one that was is never started again. */
    started: boolean().notNull().default(false),
    /**
     * Whether the reconciler asked the request's suspended JVM machine to resume and has not seen it running since;
     * one that is still not running then fails its request rather than being resumed again.
     */
    resuming: boolean().notNull().default(false),
    /** The credential core minted for the request's machine, sealed under `capacityCredentialContext`. */
    credential: bytea().notNull(),
    /** `keys.fingerprint` of the plaintext credential, which retries are matched on. */
    credential_digest: bytea().notNull(),
    /** The core instance that asked for the request; superseding it releases its requests. */
    owner_instance_id: text().notNull(),
    create_time: createTime(),
  },
  (t) => [primaryKey({ columns: [t.environment_id, t.request_id] })],
);

/** Identifies this install to the provider, which labels every machine and volume it creates with it. One row. */
export const installation = pgTable("installation", {
  id: text().primaryKey(),
});

/**
 * The reconciler leader's epoch, in one row. A process that takes the leader lock bumps it, and every reconciler
 * transaction that acts first shares a lock on the row while checking its epoch is still current: a bump waits for an
 * older leader's open transaction and refuses its later ones.
 */
export const reconcilerLeader = pgTable("reconciler_leader", {
  epoch: int8().notNull(),
});
