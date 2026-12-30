import * as stylex from "@stylexjs/stylex";
import { Link, useNavigate, useParams, useSearch } from "@tanstack/react-router";

import { Chart, Charts, type Hue, type Line } from "../../components/chart.tsx";
import { DeployGuideLink } from "../../components/deploy-guide.tsx";
import { FailureMessage, originOf } from "../../components/deployment-parts.tsx";
import { Meter } from "../../components/meter.tsx";
import { EmptyState, ErrorText } from "../../components/page.tsx";
import { listStyles, Panel, PanelNote } from "../../components/panel.tsx";
import { RangePicker } from "../../components/ranges.tsx";
import { Release, ShortId } from "../../components/release.tsx";
import { Stat, Stats } from "../../components/stats.tsx";
import { Dot, Status } from "../../components/status.tsx";
import { text } from "../../components/styles.ts";
import { Cell, Row, Table } from "../../components/table.tsx";
import { DeploymentState, LogSeverity } from "../../gen/chunk/management/v1/common_pb.ts";
import { type Environment, EnvironmentState } from "../../gen/chunk/management/v1/projects_pb.ts";
import { errorMessage } from "../../lib/client.ts";
import {
  formatBytes,
  formatCount,
  formatDecimal,
  formatPercent,
  severityLabels,
  type Status as StatusData,
  timeAgo,
} from "../../lib/format.ts";
import { type Host, hostMetrics, hostsOf } from "../../lib/hosts.ts";
import { current, type Metrics, pointsOf, rangeOf, useEnvironmentMetrics } from "../../lib/metrics.ts";
import { useDeployment, useDeployments, useEnvironment, useProblems } from "../../lib/queries.ts";
import { space } from "../../tokens.stylex.ts";

const chartMetrics = [
  "online_players",
  "app_players",
  "logins_total",
  "jvm_tick_rate_min",
  "jvm_heap_used_bytes",
  "jvm_heap_max_bytes",
  "process_cpu_seconds_total",
  "process_resident_memory_bytes",
];
/** Minestom's and Minecraft's own rate. */
const fullTickRate = 20;

const styles = stylex.create({
  range: { display: "flex", justifyContent: "flex-end", marginBlockEnd: `calc(-1 * ${space.s2})` },
  lower: {
    display: "grid",
    gridTemplateColumns: {
      default: "minmax(0, 1fr)",
      "@media (min-width: 72rem)": "minmax(0, 3fr) minmax(0, 2fr)",
    },
    alignItems: "start",
    gap: space.s4,
  },
  failure: { display: "flex", flexDirection: "column", gap: space.s3, padding: space.s4 },
  meter: { minWidth: "9rem" },
  problem: {
    display: "grid",
    gridTemplateColumns: "auto minmax(0, 1fr) auto",
    alignItems: "baseline",
    gap: space.s2,
    paddingInline: space.s4,
    paddingBlock: space.s2,
  },
  times: { marginInlineEnd: space.s2, fontWeight: 500 },
});

/** How the environment is doing: its players, JVMs and core over time, what runs now, and recent problems. */
export function Overview() {
  const params = useParams({ from: "/p/$project/$environment" });
  const environment = useEnvironment(params.environment).data;
  if (!environment) return null;
  if (environment.state === EnvironmentState.PENDING) {
    return (
      <>
        <FailedDeployment environment={environment} />
        <EmptyState>
          <p>
            Nothing runs here yet. Run <code {...stylex.props(text.mono)}>chunk deploy --env {environment.name}</code>{" "}
            in the game's project, as the <DeployGuideLink /> shows.
          </p>
        </EmptyState>
      </>
    );
  }
  return (
    <>
      <FailedDeployment environment={environment} />
      <Health environment={environment} />
    </>
  );
}

/** Why the latest deployment failed, until another replaces it. */
function FailedDeployment({ environment }: { environment: Environment }) {
  const latest = useDeployments(environment.id).data?.[0];
  if (latest?.state !== DeploymentState.FAILED) return null;
  return (
    <Panel
      title={`The latest deployment failed ${timeAgo(latest.updateTime)}`}
      action={
        <Link
          to="/p/$project/$environment/deployments"
          params={{ project: environment.projectId, environment: environment.id }}
          {...stylex.props(text.small, text.link)}
        >
          All deployments
        </Link>
      }
    >
      <div {...stylex.props(styles.failure, text.body)}>
        <Release deployment={latest} />
        {latest.message && <FailureMessage message={latest.message} />}
      </div>
    </Panel>
  );
}

function Health({ environment }: { environment: Environment }) {
  const range = rangeOf(useSearch({ from: "/p/$project/$environment/" }).range);
  const navigate = useNavigate({ from: "/p/$project/$environment/" });
  const {
    data: metrics,
    isPlaceholderData: stale,
    error,
  } = useEnvironmentMetrics(environment.id, chartMetrics, range.seconds);
  // The table shows now, whatever range the charts do.
  const live = useEnvironmentMetrics(environment.id, hostMetrics, 300).data;
  const hosts = hostsOf(live);
  const asleep = environment.state === EnvironmentState.SUSPENDED;

  const logins = pointsOf(metrics, "logins_total").map((point) => ({ ...point, value: point.value * 60 }));
  const tickRate = pointsOf(metrics, "jvm_tick_rate_min");
  const heap = pointsOf(metrics, "jvm_heap_used_bytes");
  const heapMax = pointsOf(metrics, "jvm_heap_max_bytes");
  const cpu = pointsOf(metrics, "process_cpu_seconds_total");
  const memory = pointsOf(metrics, "process_resident_memory_bytes");
  const now = (points: typeof heap, format: (value: number) => string) => {
    const value = current(points, metrics);
    return value === undefined ? undefined : format(value);
  };
  const chart = {
    metrics,
    stale,
  };
  const reported = metrics?.series.some((series) => series.points.length > 0) ?? true;
  return (
    <>
      <Facts environment={environment} metrics={metrics} hosts={hosts} />
      <div {...stylex.props(styles.range)}>
        <RangePicker value={range} onChange={({ id }) => void navigate({ search: { range: id }, replace: true })} />
      </div>
      <ErrorText error={error ? errorMessage(error) : undefined} />
      {reported ? (
        <Charts>
          <Chart
            title="Players"
            lines={playerLines(metrics)}
            format={formatCount}
            reach={4}
            now={asleep ? undefined : formatCount(environment.onlinePlayers)}
            {...chart}
          />
          <Chart
            title="Logins per minute"
            lines={[{ label: "Logins", hue: "blue", points: logins }]}
            format={formatDecimal}
            reach={4}
            now={now(logins, formatDecimal)}
            {...chart}
          />
          <Chart
            title="Ticks per second, slowest JVM"
            lines={[{ label: "Slowest JVM", hue: "blue", points: tickRate }]}
            format={formatDecimal}
            reference={{ value: fullTickRate, label: "Full speed" }}
            now={now(tickRate, formatDecimal)}
            {...chart}
          />
          <Chart
            title="JVM heap, all JVMs"
            lines={[
              { label: "Used", hue: "blue", points: heap },
              { label: "Limit", hue: "orange", points: heapMax },
            ]}
            format={formatBytes}
            base={1024}
            now={now(heap, formatBytes)}
            {...chart}
          />
          <Chart
            title="Core CPU"
            lines={[{ label: "Share of one CPU", hue: "blue", points: cpu }]}
            format={formatPercent}
            reach={0.1}
            now={now(cpu, formatPercent)}
            {...chart}
          />
          <Chart
            title="Core memory"
            lines={[{ label: "Resident", hue: "blue", points: memory }]}
            format={formatBytes}
            base={1024}
            now={now(memory, formatBytes)}
            {...chart}
          />
        </Charts>
      ) : (
        <EmptyState>
          <p>{asleep ? "Asleep for all of this time. A player joining wakes it." : "Nothing reported in this time."}</p>
        </EmptyState>
      )}
      <div {...stylex.props(styles.lower)}>
        <Panel title="JVMs">
          {hosts.length === 0 ? (
            <PanelNote>{asleep ? "None while the environment sleeps." : "None reported yet."}</PanelNote>
          ) : (
            <HostTable hosts={hosts} activeDeploymentId={environment.activeDeploymentId} />
          )}
        </Panel>
        <Problems environment={environment} />
      </div>
    </>
  );
}

const hues: Hue[] = ["blue", "orange", "aqua"];

/** Players of each app when there are two or three, and of all of them otherwise. */
function playerLines(metrics: Metrics | undefined): Line[] {
  const apps = metrics?.series.filter((series) => series.name === "app_players") ?? [];
  if (apps.length < 2 || apps.length > hues.length) {
    return [{ label: "Players", hue: "blue", points: pointsOf(metrics, "online_players") }];
  }
  return apps.map(({ labels, points }, index) => ({ label: labels.app ?? "", hue: hues[index]!, points }));
}

function Facts({
  environment,
  metrics,
  hosts,
}: {
  environment: Environment;
  metrics: Metrics | undefined;
  hosts: Host[];
}) {
  const deployment = useDeployment(environment.activeDeploymentId).data;
  const peak = Math.max(0, ...pointsOf(metrics, "online_players").map((point) => point.peak));
  const sessions = hosts.reduce((total, host) => total + (host.values.get("host_sessions") ?? 0), 0);
  return (
    <Stats>
      <Stat
        label="Players online"
        value={formatCount(environment.onlinePlayers)}
        detail={`At most ${formatCount(peak)} in this range`}
      />
      <Stat
        label="Sessions"
        value={formatCount(sessions)}
        detail={`on ${hosts.length} JVM${hosts.length === 1 ? "" : "s"}`}
      />
      <Stat
        label="Release"
        value={
          deployment ? (
            <span {...stylex.props(text.body)}>
              <Release deployment={deployment} />
            </span>
          ) : (
            "…"
          )
        }
        detail={deployment?.activateTime && `${originOf(deployment)}, live since ${timeAgo(deployment.activateTime)}`}
      />
    </Stats>
  );
}

const phases: Record<string, StatusData> = {
  starting: { label: "Starting", tone: "warning" },
  online: { label: "Online", tone: "success" },
  draining: { label: "Draining", tone: "warning" },
  stopping: { label: "Stopping", tone: "warning" },
  unhealthy: { label: "Unhealthy", tone: "danger" },
  unreachable: { label: "Unreachable", tone: "danger" },
};

function HostTable({ hosts, activeDeploymentId }: { hosts: Host[]; activeDeploymentId: string }) {
  return (
    <Table
      label="JVMs"
      columns={[
        { label: "App" },
        { label: "State" },
        { label: "Players", end: true },
        { label: "Sessions", end: true },
        { label: "TPS", end: true },
        { label: "Heap" },
        { label: "CPU", end: true },
      ]}
    >
      {hosts.map((host) => {
        const value = (name: string, format: (value: number) => string) => {
          const measured = host.values.get(name);
          return measured === undefined ? "–" : format(measured);
        };
        const used = host.values.get("host_heap_used_bytes");
        const max = host.values.get("host_heap_max_bytes");
        return (
          <Row key={host.id}>
            <Cell>
              <span {...stylex.props(text.strong)}>{host.app}</span>{" "}
              <span title={`Host ${host.id}`} {...stylex.props(text.small, text.muted)}>
                <ShortId id={host.id} />
              </span>
              {host.deployment !== activeDeploymentId && (
                <p {...stylex.props(text.small, text.muted)}>Another deployment's</p>
              )}
            </Cell>
            <Cell>
              <Status status={phases[host.phase] ?? { label: host.phase, tone: "muted" }} />
            </Cell>
            <Cell end>{value("host_players", formatCount)}</Cell>
            <Cell end>{value("host_sessions", formatCount)}</Cell>
            <Cell end>{value("host_tick_rate", formatDecimal)}</Cell>
            <Cell style={styles.meter}>
              {used === undefined || !max ? (
                "–"
              ) : (
                <Meter share={used / max} value={`${formatBytes(used)} of ${formatBytes(max)}`} />
              )}
            </Cell>
            <Cell end>{value("host_cpu_load", formatPercent)}</Cell>
          </Row>
        );
      })}
    </Table>
  );
}

const shownProblems = 8;

/** The latest warnings and errors, with a message logged several times shown once. */
function Problems({ environment }: { environment: Environment }) {
  const { data, error } = useProblems(environment.id);
  const grouped = new Map<string, { entry: NonNullable<typeof data>[number]; count: number }>();
  for (const entry of data ?? []) {
    const seen = grouped.get(entry.message);
    if (seen) seen.count++;
    else grouped.set(entry.message, { entry, count: 1 });
  }
  return (
    <Panel
      title="Recent warnings and errors"
      action={
        <Link
          to="/p/$project/$environment/logs"
          params={{ project: environment.projectId, environment: environment.id }}
          {...stylex.props(text.small, text.link)}
        >
          All logs
        </Link>
      }
    >
      {error && <PanelNote>{errorMessage(error)}</PanelNote>}
      {data?.length === 0 && <PanelNote>None logged.</PanelNote>}
      <ul>
        {[...grouped.values()].slice(0, shownProblems).map(({ entry, count }) => (
          <li
            key={`${entry.instanceId}:${entry.sequence}`}
            {...stylex.props(listStyles.row, styles.problem, text.small)}
          >
            <Dot
              tone={entry.severity === LogSeverity.ERROR ? "danger" : "warning"}
              label={severityLabels[entry.severity]}
            />
            <span title={entry.message} {...stylex.props(text.mono, text.truncate)}>
              {entry.message}
            </span>
            <span {...stylex.props(text.muted, text.number)}>
              {count > 1 && <span {...stylex.props(styles.times)}>{count}×</span>}
              {timeAgo(entry.time)}
            </span>
          </li>
        ))}
      </ul>
    </Panel>
  );
}
