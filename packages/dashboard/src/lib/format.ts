import type { Timestamp } from "@bufbuild/protobuf/wkt";
import { timestampDate, timestampMs } from "@bufbuild/protobuf/wkt";

import { CellState, CoreState } from "../gen/chunk/management/v1/cell_pb.ts";
import { DeploymentState, LogSeverity, LogSource } from "../gen/chunk/management/v1/common_pb.ts";
import { DomainState } from "../gen/chunk/management/v1/domains_pb.ts";
import { EnvironmentState } from "../gen/chunk/management/v1/projects_pb.ts";

export type Tone = "success" | "warning" | "danger" | "muted";
export interface Status {
  label: string;
  tone: Tone;
}

export const environmentStatus: Record<EnvironmentState, Status> = {
  [EnvironmentState.UNSPECIFIED]: { label: "Unknown", tone: "muted" },
  [EnvironmentState.PENDING]: { label: "Not deployed", tone: "muted" },
  [EnvironmentState.STARTING]: { label: "Starting", tone: "warning" },
  [EnvironmentState.RUNNING]: { label: "Running", tone: "success" },
  [EnvironmentState.SUSPENDED]: { label: "Asleep", tone: "muted" },
  [EnvironmentState.DELETING]: { label: "Deleting", tone: "danger" },
};

export const deploymentStatus: Record<DeploymentState, Status> = {
  [DeploymentState.UNSPECIFIED]: { label: "Unknown", tone: "muted" },
  [DeploymentState.PENDING]: { label: "Pending", tone: "warning" },
  [DeploymentState.IN_PROGRESS]: { label: "Starting", tone: "warning" },
  [DeploymentState.ACTIVE]: { label: "Live", tone: "success" },
  [DeploymentState.FAILED]: { label: "Failed", tone: "danger" },
  [DeploymentState.SUPERSEDED]: { label: "Replaced", tone: "muted" },
};

export const domainStatus: Record<DomainState, Status> = {
  [DomainState.UNSPECIFIED]: { label: "Unknown", tone: "muted" },
  [DomainState.PENDING_VERIFICATION]: { label: "Pending verification", tone: "warning" },
  [DomainState.VERIFIED]: { label: "Verified", tone: "success" },
};

export const cellStatus: Record<CellState, Status> = {
  [CellState.UNSPECIFIED]: { label: "Unknown", tone: "muted" },
  [CellState.ACTIVE]: { label: "Active", tone: "success" },
  [CellState.DRAINING]: { label: "Draining", tone: "warning" },
};

export const coreStatus: Record<CoreState, Status> = {
  [CoreState.UNSPECIFIED]: { label: "Unknown", tone: "muted" },
  [CoreState.RUNNING]: { label: "Running", tone: "success" },
  [CoreState.STOPPING]: { label: "Stopping", tone: "warning" },
  [CoreState.STOPPED]: { label: "Stopped", tone: "muted" },
  [CoreState.BACKOFF]: { label: "Backing off", tone: "warning" },
  [CoreState.FAILED]: { label: "Failed", tone: "danger" },
  [CoreState.REMOVING]: { label: "Removing", tone: "muted" },
};

export const severityLabels: Record<LogSeverity, string> = {
  [LogSeverity.UNSPECIFIED]: "",
  [LogSeverity.DEBUG]: "DEBUG",
  [LogSeverity.INFO]: "INFO",
  [LogSeverity.WARN]: "WARN",
  [LogSeverity.ERROR]: "ERROR",
};

export const sourceLabels: Record<LogSource, string> = {
  [LogSource.UNSPECIFIED]: "",
  [LogSource.CORE]: "core",
  [LogSource.GATEWAY]: "gateway",
  [LogSource.JVM]: "jvm",
};

const units: [Intl.RelativeTimeFormatUnit, number][] = [
  ["year", 31_536_000],
  ["month", 2_592_000],
  ["day", 86_400],
  ["hour", 3_600],
  ["minute", 60],
];
/** The same as a time ago, in as few characters as a table column takes. */
export function ageOf(timestamp: Timestamp | undefined) {
  if (!timestamp) return "";
  return formatDuration(Date.now() - timestampMs(timestamp));
}

/** A span of time in its largest unit, such as `4m`. */
export function formatDuration(milliseconds: number) {
  const seconds = Math.max(0, Math.round(milliseconds / 1000));
  if (seconds < 60) return `${seconds}s`;
  if (seconds < 3600) return `${Math.floor(seconds / 60)}m`;
  if (seconds < 86_400) return `${Math.floor(seconds / 3600)}h`;
  return `${Math.floor(seconds / 86_400)}d`;
}

const relative = new Intl.RelativeTimeFormat("en", { numeric: "auto" });

export function timeAgo(timestamp: Timestamp | undefined) {
  if (!timestamp) return "";
  const seconds = Math.round((timestampDate(timestamp).getTime() - Date.now()) / 1000);
  for (const [unit, size] of units) {
    if (Math.abs(seconds) >= size) return relative.format(Math.round(seconds / size), unit);
  }
  return "just now";
}

const byteUnits = ["B", "KiB", "MiB", "GiB", "TiB"];

/** A byte count in binary units, such as `1.5 MiB`. */
export function formatBytes(bytes: bigint | number) {
  let value = Number(bytes);
  let unit = 0;
  while (value >= 1024 && unit < byteUnits.length - 1) {
    value /= 1024;
    unit++;
  }
  return `${unit === 0 ? Math.round(value) : formatDecimal(value)} ${byteUnits[unit]}`;
}

export const clock = new Intl.DateTimeFormat("en", { hour12: false, timeStyle: "medium" });

/** A whole number with separators. */
export const formatCount = (value: number) => Math.round(value).toLocaleString("en");

/** A number with at most one decimal. */
export const formatDecimal = (value: number) => value.toLocaleString("en", { maximumFractionDigits: 1 });

/** A share from 0 to 1 as a percentage. */
export const formatPercent = (share: number) =>
  `${(share * 100).toLocaleString("en", { maximumFractionDigits: share < 0.1 ? 1 : 0 })}%`;
