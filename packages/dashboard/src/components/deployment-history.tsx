import { timestampDate } from "@bufbuild/protobuf/wkt";
import * as stylex from "@stylexjs/stylex";

import { DeploymentState } from "../gen/chunk/management/v1/common_pb.ts";
import type { Deployment } from "../gen/chunk/management/v1/deployments_pb.ts";
import { groupByDay } from "../lib/days.ts";
import { deploymentStatus } from "../lib/format.ts";
import { colors, space } from "../tokens.stylex.ts";
import { deploymentName, FailureMessage, originOf, Source, Time, timeToLive } from "./deployment-parts.tsx";
import { ShortId } from "./release.tsx";
import { Dot } from "./status.tsx";
import { text } from "./styles.ts";
import { Button } from "./ui/button.tsx";

const wide = "@media (min-width: 48rem)";
const railCenter = "0.25rem";

const styles = stylex.create({
  history: { paddingInline: space.s4, paddingBlock: space.s3 },
  day: {
    display: "grid",
    gridTemplateColumns: { default: "minmax(0, 1fr)", [wide]: "11.5rem minmax(0, 1fr)" },
  },
  date: {
    paddingBlockStart: { default: space.s3, [wide]: space.s2_5 },
    paddingBlockEnd: { default: space.s1, [wide]: 0 },
  },
  entry: {
    display: "grid",
    gridTemplateColumns: { default: "auto minmax(0, 1fr) auto", [wide]: "auto minmax(0, 1fr) 9rem 5.5rem" },
    gridTemplateAreas: {
      default: '"rail what action" "rail state state"',
      [wide]: '"rail what state action"',
    },
    columnGap: space.s3,
    rowGap: space.s1,
    paddingBlock: space.s2_5,
  },
  rail: { gridArea: "rail", position: "relative", paddingBlockStart: "0.375rem", lineHeight: 0 },
  /** The line from this entry's dot to the next one's. */
  line: {
    position: "absolute",
    insetInlineStart: `calc(${railCenter} - 0.5px)`,
    top: "1.125rem",
    bottom: "-0.75rem",
    width: "1px",
    backgroundColor: colors.input,
  },
  what: { gridArea: "what", display: "flex", flexDirection: "column", gap: "0.125rem", minWidth: 0 },
  name: { overflowWrap: "anywhere" },
  details: { display: "flex", flexWrap: "wrap", columnGap: space.s3 },
  message: { marginBlockStart: space.s1 },
  state: {
    gridArea: "state",
    display: "flex",
    flexDirection: { default: "row", [wide]: "column" },
    columnGap: space.s2,
    alignItems: { default: "baseline", [wide]: "flex-start" },
  },
  action: { gridArea: "action", textAlign: "right" },
});

const clockTime = new Intl.DateTimeFormat("en", { hour: "2-digit", minute: "2-digit", hourCycle: "h23" });
const createdAt = ({ createTime }: Deployment) => (createTime ? timestampDate(createTime) : new Date(0));

/** Deployments, newest first, under the days they were asked for. */
export function DeploymentHistory({
  deployments,
  explainedId,
  onRollback,
}: {
  deployments: Deployment[];
  /** A deployment whose failure message the page shows elsewhere. */
  explainedId: string | undefined;
  onRollback: (deployment: Deployment) => void;
}) {
  const previous = new Map(deployments.map((deployment, index) => [deployment.id, deployments[index + 1]]));
  const oldest = deployments.at(-1);
  return (
    <div {...stylex.props(styles.history)}>
      {groupByDay(deployments, createdAt, new Date()).map(({ day, label, items }) => (
        <div key={day} {...stylex.props(styles.day)}>
          <h3 {...stylex.props(styles.date, text.body, text.strong, text.muted)}>{label}</h3>
          <ol aria-label={label}>
            {items.map((deployment) => (
              <Entry
                key={deployment.id}
                deployment={deployment}
                previous={previous.get(deployment.id)}
                last={deployment === oldest}
                explained={deployment.id === explainedId}
                onRollback={() => onRollback(deployment)}
              />
            ))}
          </ol>
        </div>
      ))}
    </div>
  );
}

function Entry({
  deployment,
  previous,
  last,
  explained,
  onRollback,
}: {
  deployment: Deployment;
  previous: Deployment | undefined;
  last: boolean;
  explained: boolean;
  onRollback: () => void;
}) {
  const { state, createTime, activateTime, assetRevisionId, message } = deployment;
  const status = deploymentStatus[state];
  const took = timeToLive(deployment);
  return (
    <li {...stylex.props(styles.entry, text.body)}>
      <div {...stylex.props(styles.rail)}>
        <Dot tone={status.tone} />
        {!last && <span {...stylex.props(styles.line)} />}
      </div>
      <div {...stylex.props(styles.what)}>
        <p {...stylex.props(text.strong, styles.name)}>{deploymentName(deployment)}</p>
        <p {...stylex.props(styles.details, text.small, text.muted)}>
          <Source deployment={deployment} />
          <span>
            {originOf(deployment)}
            {createTime && (
              <>
                {" at "}
                <Time time={createTime}>{clockTime.format(timestampDate(createTime))}</Time>
              </>
            )}
          </span>
        </p>
        {previous && previous.assetRevisionId !== assetRevisionId && (
          <p {...stylex.props(text.small, text.muted)}>
            {assetRevisionId ? (
              <>
                Assets changed to <ShortId id={assetRevisionId} />
              </>
            ) : (
              "Assets removed"
            )}
          </p>
        )}
        {message && !explained && (
          <div {...stylex.props(styles.message)}>
            <FailureMessage message={message} />
          </div>
        )}
      </div>
      <div {...stylex.props(styles.state)}>
        <span>{status.label}</span>
        {took ? (
          <span {...stylex.props(text.small, text.muted)}>Took {took} to go live</span>
        ) : (
          state === DeploymentState.SUPERSEDED && <span {...stylex.props(text.small, text.muted)}>Never went live</span>
        )}
      </div>
      <div {...stylex.props(styles.action)}>
        {activateTime && state !== DeploymentState.ACTIVE && (
          <Button
            size="xs"
            variant="outline"
            aria-label={`Roll back to ${deploymentName(deployment)}`}
            onClick={onRollback}
          >
            Roll back
          </Button>
        )}
      </div>
    </li>
  );
}
