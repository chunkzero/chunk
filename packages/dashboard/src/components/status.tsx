import * as stylex from "@stylexjs/stylex";

import type { Status as StatusData, Tone } from "../lib/format.ts";
import { colors, space } from "../tokens.stylex.ts";
import { text } from "./styles.ts";

const styles = stylex.create({
  status: { display: "inline-flex", alignItems: "center", gap: space.s1_5, whiteSpace: "nowrap" },
  dot: { display: "inline-block", flexShrink: 0, width: space.s2, height: space.s2, borderRadius: "9999px" },
});

const tones = stylex.create({
  success: { backgroundColor: colors.success },
  warning: { backgroundColor: colors.warning },
  danger: { backgroundColor: colors.destructive },
  muted: { boxShadow: `inset 0 0 0 1.5px ${colors.mutedForeground}` },
});

export function Dot({ tone, label }: { tone: Tone; label?: string }) {
  return (
    <span
      {...(label === undefined ? { "aria-hidden": true } : { role: "img", "aria-label": label, title: label })}
      {...stylex.props(styles.dot, tones[tone])}
    />
  );
}

export function Status({ status }: { status: StatusData }) {
  return (
    <span {...stylex.props(styles.status, text.body)}>
      <Dot tone={status.tone} />
      {status.label}
    </span>
  );
}
