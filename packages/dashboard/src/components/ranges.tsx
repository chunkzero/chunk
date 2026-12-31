import * as stylex from "@stylexjs/stylex";

import { type Range, ranges } from "../lib/metrics.ts";
import { colors, radii, space } from "../tokens.stylex.ts";
import { text } from "./styles.ts";

const styles = stylex.create({
  group: {
    display: "inline-flex",
    padding: "2px",
    borderRadius: radii.md,
    borderWidth: "1px",
    borderStyle: "solid",
    borderColor: colors.border,
    backgroundColor: colors.subtle,
  },
  option: {
    paddingInline: space.s2_5,
    paddingBlock: space.s1,
    borderRadius: radii.sm,
    cursor: "pointer",
    color: { default: colors.mutedForeground, ":hover": colors.foreground },
    outline: { default: "none", ":focus-visible": `2px solid ${colors.ring}` },
  },
  chosen: {
    color: colors.foreground,
    fontWeight: 500,
    backgroundColor: colors.card,
    boxShadow: `0 0 0 1px ${colors.border}`,
  },
});

/** Picks how far back every chart on the page reaches. */
export function RangePicker({ value, onChange }: { value: Range; onChange: (range: Range) => void }) {
  return (
    <div role="group" aria-label="Time range" {...stylex.props(styles.group)}>
      {ranges.map((range) => (
        <button
          key={range.id}
          type="button"
          aria-pressed={range.id === value.id}
          aria-label={range.label}
          onClick={() => onChange(range)}
          {...stylex.props(styles.option, text.small, range.id === value.id && styles.chosen)}
        >
          {range.id}
        </button>
      ))}
    </div>
  );
}
