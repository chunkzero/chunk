import * as stylex from "@stylexjs/stylex";
import { useQueries } from "@tanstack/react-query";
import { Link } from "@tanstack/react-router";
import type { ReactNode } from "react";

import { DeployGuideLink } from "../components/deploy-guide.tsx";
import { EnvironmentTable } from "../components/environments.tsx";
import { EmptyState, ErrorText, Page, PageHeader } from "../components/page.tsx";
import { listStyles, Panel, PanelNote } from "../components/panel.tsx";
import { Stat, Stats } from "../components/stats.tsx";
import { Dot } from "../components/status.tsx";
import { text } from "../components/styles.ts";
import { CellState } from "../gen/chunk/management/v1/cell_pb.ts";
import { DeploymentState } from "../gen/chunk/management/v1/common_pb.ts";
import { type Environment, EnvironmentState, type Project } from "../gen/chunk/management/v1/projects_pb.ts";
import { errorMessage } from "../lib/client.ts";
import { formatCount, timeAgo } from "../lib/format.ts";
import { silentFor } from "../lib/machines.ts";
import { deploymentsQuery, environmentsQuery, useCells, usePrincipal, useProjects } from "../lib/queries.ts";
import { space } from "../tokens.stylex.ts";
import { MachineTable } from "./machines.tsx";

const styles = stylex.create({
  issue: {
    display: "flex",
    flexWrap: "wrap",
    alignItems: "baseline",
    gap: space.s2,
    paddingInline: space.s4,
    paddingBlock: space.s2_5,
  },
  message: { flex: "1 1 16rem", whiteSpace: { default: "normal", "@media (min-width: 48rem)": "nowrap" } },
  project: { display: "flex", alignItems: "baseline", gap: space.s2 },
});

/** Every environment the caller reaches, what needs attention, and the machines for operators. */
export function Home() {
  const projects = useProjects();
  const cells = useCells();
  const owners = usePrincipal().data?.owners ?? [];
  // Owners matter only to callers who reach several.
  const ownerNames = owners.length > 1 ? new Map(owners.map((owner) => [owner.id, owner.displayName])) : undefined;
  const listed = useQueries({ queries: (projects.data ?? []).map((project) => environmentsQuery(project.id)) });
  const environments = listed.flatMap((query) => query.data ?? []);
  const running = environments.filter((environment) => environment.state === EnvironmentState.RUNNING);
  const asleep = environments.filter((environment) => environment.state === EnvironmentState.SUSPENDED);
  const players = environments.reduce((total, environment) => total + environment.onlinePlayers, 0);
  const error = projects.error ?? listed.find((query) => query.error)?.error;

  return (
    <Page>
      <PageHeader title="Overview" />
      <ErrorText error={error ? errorMessage(error) : undefined} />
      {projects.data?.length === 0 ? (
        <EmptyState>
          <p>
            No projects yet. Create one from the sidebar, then deploy to it as the <DeployGuideLink /> shows.
          </p>
        </EmptyState>
      ) : (
        <>
          <Stats>
            <Stat label="Players online" value={formatCount(players)} />
            <Stat
              label="Environments running"
              value={running.length}
              detail={`${environments.length} in total${asleep.length > 0 ? `, ${asleep.length} asleep` : ""}`}
            />
            {cells.data && (
              <Stat
                label="Machines"
                value={cells.data.length}
                detail={`${cells.data.filter((cell) => cell.state === CellState.ACTIVE).length} taking environments`}
              />
            )}
          </Stats>
          <Attention projects={projects.data ?? []} environments={environments} />
          {projects.data?.map((project, index) => {
            const own = listed[index]?.data;
            return (
              <Panel
                key={project.id}
                title={project.name}
                action={
                  <span {...stylex.props(styles.project, text.small)}>
                    {ownerNames && (
                      <span {...stylex.props(text.muted)}>{ownerNames.get(project.ownerId) ?? project.ownerId}</span>
                    )}
                    <Link to="/p/$project" params={{ project: project.id }} {...stylex.props(text.link)}>
                      Open project
                    </Link>
                  </span>
                }
              >
                {own?.length === 0 ? (
                  <PanelNote>No environments yet.</PanelNote>
                ) : (
                  <EnvironmentTable label={`Environments of ${project.name}`} environments={own ?? []} />
                )}
              </Panel>
            );
          })}
          {cells.data && cells.data.length > 0 && (
            <Panel title="Machines">
              <MachineTable cells={cells.data} />
            </Panel>
          )}
        </>
      )}
    </Page>
  );
}

/** What someone should look at: failed deployments that nothing replaced yet, and machines that went silent. */
function Attention({ projects, environments }: { projects: Project[]; environments: Environment[] }) {
  const newest = useQueries({ queries: environments.map((environment) => deploymentsQuery(environment.id)) });
  const cells = useCells();
  const names = new Map(projects.map((project) => [project.id, project.name]));
  const issues: { key: string; what: ReactNode; message: string }[] = [];
  environments.forEach((environment, index) => {
    const latest = newest[index]?.data?.[0];
    if (latest?.state !== DeploymentState.FAILED) return;
    issues.push({
      key: latest.id,
      what: (
        <Link
          to="/p/$project/$environment/deployments"
          params={{ project: environment.projectId, environment: environment.id }}
          {...stylex.props(text.link, text.strong)}
        >
          {names.get(environment.projectId)} / {environment.name}
        </Link>
      ),
      message: `The latest deployment failed ${timeAgo(latest.updateTime)}${latest.message ? `: ${latest.message}` : ""}`,
    });
  });
  for (const cell of cells.data ?? []) {
    if (silentFor(cell) === undefined) continue;
    issues.push({
      key: cell.id,
      what: (
        <Link to="/machines/$machine" params={{ machine: cell.id }} {...stylex.props(text.link, text.strong)}>
          {cell.machineName}
        </Link>
      ),
      message: `The machine last reported ${timeAgo(cell.reportTime)}`,
    });
  }
  if (issues.length === 0) return null;
  return (
    <Panel title="Needs attention">
      <ul>
        {issues.map((issue) => (
          <li key={issue.key} {...stylex.props(listStyles.row, styles.issue, text.body)}>
            <Dot tone="danger" />
            {issue.what}
            <span title={issue.message} {...stylex.props(text.muted, text.truncate, styles.message)}>
              {issue.message}
            </span>
          </li>
        ))}
      </ul>
    </Panel>
  );
}
