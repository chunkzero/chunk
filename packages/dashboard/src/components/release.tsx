import * as stylex from "@stylexjs/stylex";

import type { Deployment } from "../gen/chunk/management/v1/deployments_pb.ts";
import { space } from "../tokens.stylex.ts";
import { text } from "./styles.ts";

const styles = stylex.create({
  release: { display: "flex", flexDirection: "column", minWidth: 0 },
  details: { display: "flex", gap: space.s1_5 },
});

/** The first characters of a release, asset revision or commit ID, which is shown whole on hover. */
export function ShortId({ id }: { id: string }) {
  return (
    <span title={id} {...stylex.props(text.mono)}>
      {id.slice(0, 8)}
    </span>
  );
}

/** What a deployment runs, by the commit it was built from, or by its release ID when it recorded none. */
export function Release({ deployment }: { deployment: Deployment }) {
  const { source } = deployment;
  if (!source) {
    return (
      <span {...stylex.props(text.truncate)}>
        Release <ShortId id={deployment.releaseId} />
      </span>
    );
  }
  return (
    <span {...stylex.props(styles.release)}>
      <span title={source.subject} {...stylex.props(text.truncate)}>
        {source.subject || "No commit message"}
      </span>
      <span {...stylex.props(styles.details, text.small, text.muted)}>
        <ShortId id={source.commit} />
        {source.branch && <span {...stylex.props(text.truncate)}>{source.branch}</span>}
        {source.modified && <span title="Built with changes the commit doesn't hold">+ local changes</span>}
      </span>
    </span>
  );
}
