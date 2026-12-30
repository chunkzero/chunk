import * as stylex from "@stylexjs/stylex";
import { useQuery } from "@tanstack/react-query";
import type { ReactNode } from "react";

import { DeploymentState } from "../gen/chunk/management/v1/common_pb.ts";
import type { Deployment } from "../gen/chunk/management/v1/deployments_pb.ts";
import { api } from "../lib/client.ts";
import { timeAgo } from "../lib/format.ts";
import { colors, fontSizes, lineHeights, radii, space } from "../tokens.stylex.ts";
import { deploymentName, FailureMessage, originOf, Source, Time, timeToLive } from "./deployment-parts.tsx";
import { Panel, PanelNote } from "./panel.tsx";
import { ShortId } from "./release.tsx";
import { Dot } from "./status.tsx";
import { text } from "./styles.ts";

const styles = stylex.create({
  live: { display: "flex", flexDirection: "column", gap: space.s5, padding: space.s4 },
  subject: {
    fontSize: fontSizes.lg,
    lineHeight: lineHeights.lg,
    fontWeight: 600,
    letterSpacing: "-0.01em",
    overflowWrap: "anywhere",
  },
  facts: {
    display: "grid",
    gridTemplateColumns: "repeat(auto-fit, minmax(8.5rem, 1fr))",
    columnGap: space.s6,
    rowGap: space.s4,
  },
  appsHeading: { fontWeight: 400, marginBlockEnd: space.s1 },
  apps: { display: "flex", flexWrap: "wrap", columnGap: space.s6, rowGap: space.s2 },
  app: { display: "flex", flexWrap: "wrap", alignItems: "baseline", gap: space.s1_5 },
  session: {
    paddingInline: space.s1_5,
    borderRadius: radii.sm,
    backgroundColor: colors.subtle,
  },
  attempt: {
    display: "flex",
    flexDirection: "column",
    gap: space.s2,
    padding: space.s4,
    borderWidth: "1px",
    borderStyle: "solid",
    borderRadius: radii.lg,
    backgroundColor: colors.card,
  },
  failed: { borderColor: `color-mix(in oklab, ${colors.destructive} 55%, ${colors.border})` },
  starting: { borderColor: `color-mix(in oklab, ${colors.warning} 55%, ${colors.border})` },
  heading: { display: "flex", alignItems: "center", gap: space.s2, fontWeight: 600 },
  details: { display: "flex", flexWrap: "wrap", columnGap: space.s3 },
  name: { overflowWrap: "anywhere" },
});

/** What the environment serves now: its commit, how it got here and the apps it runs. */
export function LiveDeployment({ deployment, action }: { deployment: Deployment | undefined; action: ReactNode }) {
  return (
    <Panel title="Live now" action={action}>
      {deployment ? <Live deployment={deployment} /> : <PanelNote>No deployment has gone live yet.</PanelNote>}
    </Panel>
  );
}

function Live({ deployment }: { deployment: Deployment }) {
  const took = timeToLive(deployment);
  return (
    <div {...stylex.props(styles.live)}>
      <div>
        <p {...stylex.props(styles.subject)}>{deploymentName(deployment)}</p>
        <p {...stylex.props(text.body, text.muted)}>
          <Source deployment={deployment} />
        </p>
      </div>
      <dl {...stylex.props(styles.facts, text.body)}>
        <Fact label="How it got here">{originOf(deployment)}</Fact>
        {deployment.activateTime && (
          <Fact label="Live since">
            <Time time={deployment.activateTime}>{timeAgo(deployment.activateTime)}</Time>
            {took && <span {...stylex.props(text.muted)}>, took {took} to go live</span>}
          </Fact>
        )}
        <Fact label="Release">
          <ShortId id={deployment.releaseId} />
        </Fact>
        <Fact label="Asset revision">
          {deployment.assetRevisionId ? <ShortId id={deployment.assetRevisionId} /> : "None"}
        </Fact>
      </dl>
      <Apps deployment={deployment} />
    </div>
  );
}

function Fact({ label, children }: { label: string; children: ReactNode }) {
  return (
    <div>
      <dt {...stylex.props(text.small, text.muted)}>{label}</dt>
      <dd>{children}</dd>
    </div>
  );
}

/** The release's apps and their session types, left out when the service can't tell. */
function Apps({ deployment: { environmentId, releaseId } }: { deployment: Deployment }) {
  const { data: apps } = useQuery({
    queryKey: ["apps", environmentId, releaseId],
    queryFn: async () => (await api.deployments.listApps({ environmentId, releaseId })).apps,
    // Releases don't change.
    staleTime: Infinity,
  });
  if (!apps?.length) return null;
  return (
    <div>
      <h3 {...stylex.props(text.small, text.muted, styles.appsHeading)}>Apps and their session types</h3>
      <ul {...stylex.props(styles.apps, text.body)}>
        {apps.map((app) => (
          <li key={app.id} {...stylex.props(styles.app)}>
            <span {...stylex.props(text.strong)}>{app.id}</span>
            {app.sessions.map((session) => (
              <span key={session} {...stylex.props(styles.session, text.small, text.mono)}>
                {session}
              </span>
            ))}
          </li>
        ))}
      </ul>
    </div>
  );
}

/** Whether a deployment still has to go live, or failed to. */
export const isAttempt = ({ state }: Deployment) =>
  state === DeploymentState.PENDING || state === DeploymentState.IN_PROGRESS || state === DeploymentState.FAILED;

/** The newest deployment while it starts or after it failed, and what players get meanwhile. */
export function LatestAttempt({ deployment, live }: { deployment: Deployment; live: Deployment | undefined }) {
  const failed = deployment.state === DeploymentState.FAILED;
  return (
    <section
      aria-label="Latest deployment"
      {...stylex.props(styles.attempt, failed ? styles.failed : styles.starting, text.body)}
    >
      <h2 {...stylex.props(styles.heading)}>
        <Dot tone={failed ? "danger" : "warning"} />
        {failed ? "The latest deployment failed" : "A new deployment is starting"}
      </h2>
      <div>
        <p {...stylex.props(text.strong, styles.name)}>{deploymentName(deployment)}</p>
        <p {...stylex.props(styles.details, text.muted)}>
          <Source deployment={deployment} />
          <span>
            {originOf(deployment)}
            {deployment.createTime && (
              <>
                {" "}
                <Time time={deployment.createTime}>{timeAgo(deployment.createTime)}</Time>
              </>
            )}
          </span>
        </p>
      </div>
      {deployment.message && <FailureMessage message={deployment.message} />}
      <p>
        {live
          ? `“${deploymentName(live)}” ${failed ? "is still live" : "stays live until it is ready"}.`
          : failed
            ? "Nothing is live."
            : "Nothing is live until it is ready."}
      </p>
    </section>
  );
}
