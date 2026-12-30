import * as stylex from "@stylexjs/stylex";

import { colors, fonts, fontSizes, lineHeights } from "../tokens.stylex.ts";

/** Text looks shared by every page. */
export const text = stylex.create({
  title: { fontSize: fontSizes.xl, lineHeight: lineHeights.xl, fontWeight: 600, letterSpacing: "-0.015em" },
  body: { fontSize: fontSizes.sm, lineHeight: lineHeights.sm },
  small: { fontSize: fontSizes.xs, lineHeight: lineHeights.xs },
  strong: { fontWeight: 500 },
  muted: { color: colors.mutedForeground },
  danger: { color: colors.destructive },
  mono: { fontFamily: fonts.mono, fontSize: "0.92em" },
  /** Digits of one width, for numbers that change or line up. */
  number: { fontVariantNumeric: "tabular-nums" },
  truncate: { minWidth: 0, overflow: "hidden", textOverflow: "ellipsis", whiteSpace: "nowrap" },
  link: {
    color: colors.link,
    textUnderlineOffset: "3px",
    textDecorationLine: { default: null, ":hover": "underline" },
  },
});
