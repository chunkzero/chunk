import * as stylex from "@stylexjs/stylex";

import type { Tone } from "../lib/format.ts";
import { colors, series, space } from "../tokens.stylex.ts";
import { Dot } from "./status.tsx";
import { text } from "./styles.ts";

const styles = stylex.create({
  meter: { display: "flex", flexDirection: "column", gap: space.s1, minWidth: "7rem" },
  line: { display: "flex", alignItems: "baseline", justifyContent: "space-between", gap: space.s2 },
  value: { display: "inline-flex", alignItems: "center", gap: space.s1_5, whiteSpace: "nowrap" },
  track: {
    height: "4px",
    borderRadius: "9999px",
    overflow: "hidden",
    backgroundColor: `color-mix(in oklab, ${series.blue} 18%, transparent)`,
  },
  fill: (width: string) => ({ width, height: "100%", borderRadius: "9999px" }),
  normal: { backgroundColor: series.blue },
  warning: { backgroundColor: colors.warning },
  danger: { backgroundColor: colors.destructive },
});

/** How worrying a share of a limit is: from 80% it warrants a look, from 92% action. */
export function usageTone(share: number): Tone {
  return share >= 0.92 ? "danger" : share >= 0.8 ? "warning" : "success";
}

/** A share of a limit, from 0 to 1, with its value written out. */
export function Meter({ label, share, value }: { label?: string; share: number; value: string }) {
  const tone = usageTone(share);
  const width = `${Math.min(100, Math.max(0, share * 100)).toFixed(1)}%`;
  return (
    <div {...stylex.props(styles.meter)}>
      <div {...stylex.props(styles.line, text.small)}>
        {label && <span {...stylex.props(text.muted)}>{label}</span>}
        <span {...stylex.props(styles.value, text.number)}>
          {tone !== "success" && <Dot tone={tone} label={tone === "danger" ? "Nearly full" : "High"} />}
          {value}
        </span>
      </div>
      <div {...stylex.props(styles.track)}>
        <div
          {...stylex.props(
            styles.fill(width),
            tone === "danger" ? styles.danger : tone === "warning" ? styles.warning : styles.normal,
          )}
        />
      </div>
    </div>
  );
}
