import type { Timestamp } from "@bufbuild/protobuf/wkt";
import { timestampDate, timestampMs } from "@bufbuild/protobuf/wkt";
import * as stylex from "@stylexjs/stylex";
import { type ReactNode, useState } from "react";

import { type Deployment, DeploymentTrigger } from "../gen/chunk/management/v1/deployments_pb.ts";
import { formatDuration } from "../lib/format.ts";
import { colors, radii, space } from "../tokens.stylex.ts";
import { ShortId } from "./release.tsx";
import { text } from "./styles.ts";
import { Button } from "./ui/button.tsx";

const styles = stylex.create({
  source: { display: "inline-flex", flexWrap: "wrap", columnGap: space.s2, minWidth: 0 },
  branch: { overflowWrap: "anywhere" },
  failure: { display: "flex", flexDirection: "column", alignItems: "flex-start", gap: space.s1 },
  message: {
    width: "100%",
    paddingInline: space.s3,
    paddingBlock: space.s2,
    borderRadius: radii.md,
    backgroundColor: `color-mix(in oklab, ${colors.destructive} 8%, transparent)`,
    whiteSpace: "pre-wrap",
    overflowWrap: "anywhere",
  },
});

const fullTime = new Intl.DateTimeFormat("en", { dateStyle: "long", timeStyle: "short", hourCycle: "h23" });

/** A time in the words given, with its date on hover. */
export function Time({ time, children }: { time: Timestamp; children: ReactNode }) {
  const date = timestampDate(time);
  return (
    <time dateTime={date.toISOString()} title={fullTime.format(date)}>
      {children}
    </time>
  );
}

/** What to call a deployment: its commit's subject, or its release when it recorded no commit. */
export function deploymentName({ source, releaseId }: Deployment) {
  return source?.subject || (source ? `Commit ${source.commit.slice(0, 8)}` : `Release ${releaseId.slice(0, 8)}`);
}

/** The commit and branch a deployment was built from. */
export function Source({ deployment: { source } }: { deployment: Deployment }) {
  if (!source) return <>No commit recorded</>;
  return (
    <span {...stylex.props(styles.source)}>
      <ShortId id={source.commit} />
      {source.branch && <span {...stylex.props(styles.branch)}>{source.branch}</span>}
      {source.modified && <span title="Built with changes the commit doesn't hold">+ local changes</span>}
    </span>
  );
}

const origins: Record<DeploymentTrigger, string> = {
  [DeploymentTrigger.UNSPECIFIED]: "Deployed",
  [DeploymentTrigger.DEPLOY]: "Deployed",
  [DeploymentTrigger.PROMOTE]: "Promoted",
  [DeploymentTrigger.ROLLBACK]: "Rolled back",
  [DeploymentTrigger.FORK]: "Forked",
};

/** How a deployment came to be, such as `Promoted by ci`. */
export const originOf = ({ trigger, creator }: Deployment) => `${origins[trigger]}${creator ? ` by ${creator}` : ""}`;

/** How long a deployment took from being asked for to serving, or undefined before it has. */
export const timeToLive = ({ createTime, activateTime }: Deployment) =>
  createTime && activateTime && formatDuration(timestampMs(activateTime) - timestampMs(createTime));

const shortMessage = { characters: 400, lines: 6 };

/** Why a deployment failed; a long message, such as a stack trace, opens on request. */
export function FailureMessage({ message }: { message: string }) {
  const [open, setOpen] = useState(false);
  const start = message.split("\n").slice(0, shortMessage.lines).join("\n").slice(0, shortMessage.characters);
  const long = start.length < message.length;
  return (
    <div {...stylex.props(styles.failure)}>
      <p {...stylex.props(styles.message, text.small, text.mono)}>{open || !long ? message : `${start}…`}</p>
      {long && (
        <Button size="xs" variant="ghost" aria-expanded={open} onClick={() => setOpen(!open)}>
          {open ? "Show less" : "Show the whole message"}
        </Button>
      )}
    </div>
  );
}
