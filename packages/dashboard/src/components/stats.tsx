import * as stylex from "@stylexjs/stylex";
import type { ReactNode } from "react";

import { colors, fontSizes, lineHeights, radii, space } from "../tokens.stylex.ts";
import { text } from "./styles.ts";

const styles = stylex.create({
  strip: {
    display: "flex",
    flexWrap: "wrap",
    // The gap shows the border color between tiles.
    gap: "1px",
    overflow: "hidden",
    borderWidth: "1px",
    borderStyle: "solid",
    borderColor: colors.border,
    borderRadius: radii.lg,
    backgroundColor: colors.border,
  },
  tile: {
    display: "flex",
    flexDirection: "column",
    flex: "1 1 10rem",
    gap: space.s1,
    minWidth: 0,
    paddingInline: space.s4,
    paddingBlock: space.s3,
    backgroundColor: colors.card,
  },
  value: { fontSize: fontSizes.xl, lineHeight: lineHeights.xl, fontWeight: 600, letterSpacing: "-0.01em" },
});

/** Headline numbers side by side. */
export function Stats({ children }: { children: ReactNode }) {
  return <dl {...stylex.props(styles.strip)}>{children}</dl>;
}

export function Stat({ label, value, detail }: { label: string; value: ReactNode; detail?: ReactNode }) {
  return (
    <div {...stylex.props(styles.tile)}>
      <dt {...stylex.props(text.small, text.muted)}>{label}</dt>
      <dd {...stylex.props(styles.value, text.truncate)}>{value}</dd>
      {detail && <dd {...stylex.props(text.small, text.muted, text.truncate)}>{detail}</dd>}
    </div>
  );
}
