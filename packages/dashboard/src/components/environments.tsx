import * as stylex from "@stylexjs/stylex";
import { Link } from "@tanstack/react-router";

import type { Environment } from "../gen/chunk/management/v1/projects_pb.ts";
import { environmentStatus, formatCount, timeAgo } from "../lib/format.ts";
import { pointsOf, useEnvironmentMetrics } from "../lib/metrics.ts";
import { useDeployment } from "../lib/queries.ts";
import { space } from "../tokens.stylex.ts";
import { Sparkline } from "./chart.tsx";
import { Copy } from "./copy.tsx";
import { Release } from "./release.tsx";
import { Status } from "./status.tsx";
import { text } from "./styles.ts";
import { Cell, Row, Table } from "./table.tsx";

const styles = stylex.create({
  name: { minWidth: "8rem" },
  players: { display: "flex", alignItems: "center", gap: space.s3 },
  count: { minWidth: "1.75rem", textAlign: "right" },
  release: { maxWidth: "18rem" },
  nowrap: { whiteSpace: "nowrap" },
});

const day = 86_400;

/** Environments with their state, players over the last day, release and address. */
export function EnvironmentTable({ label, environments }: { label: string; environments: Environment[] }) {
  return (
    <Table
      label={label}
      columns={[
        { label: "Environment" },
        { label: "State" },
        { label: "Players, last 24 hours" },
        { label: "Release" },
        { label: "Live since" },
        { label: "Join address" },
      ]}
    >
      {environments.map((environment) => (
        <EnvironmentRow key={environment.id} environment={environment} />
      ))}
    </Table>
  );
}

function EnvironmentRow({ environment }: { environment: Environment }) {
  const deployment = useDeployment(environment.activeDeploymentId).data;
  const metrics = useEnvironmentMetrics(environment.id, ["online_players"], day).data;
  const points = pointsOf(metrics, "online_players");
  const peak = Math.max(0, ...points.map((point) => point.peak));
  return (
    <Row hover>
      <Cell style={styles.name}>
        <Link
          to="/p/$project/$environment"
          params={{ project: environment.projectId, environment: environment.id }}
          {...stylex.props(text.link, text.strong)}
        >
          {environment.name}
        </Link>
      </Cell>
      <Cell>
        <Status status={environmentStatus[environment.state]} />
      </Cell>
      <Cell>
        <span {...stylex.props(styles.players)}>
          <span {...stylex.props(styles.count, text.number, text.strong)}>
            {formatCount(environment.onlinePlayers)}
          </span>
          {peak > 0 && (
            <Sparkline points={points} metrics={metrics} label={`At most ${formatCount(peak)} players at once`} />
          )}
          {peak > 0 && (
            <span {...stylex.props(text.small, text.muted, text.number, styles.nowrap)}>peak {formatCount(peak)}</span>
          )}
        </span>
      </Cell>
      <Cell style={styles.release}>
        {deployment ? (
          <Release deployment={deployment} />
        ) : (
          <span {...stylex.props(text.muted)}>{environment.activeDeploymentId ? "…" : "Nothing deployed"}</span>
        )}
      </Cell>
      <Cell style={[text.muted, styles.nowrap]}>{timeAgo(deployment?.activateTime)}</Cell>
      <Cell style={styles.nowrap}>
        {environment.joinAddress ? (
          <Copy value={environment.joinAddress} label="join address" />
        ) : (
          <span {...stylex.props(text.muted)}>None</span>
        )}
      </Cell>
    </Row>
  );
}
