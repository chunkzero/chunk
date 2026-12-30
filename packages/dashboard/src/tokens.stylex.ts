import * as stylex from "@stylexjs/stylex";

const dark = "@media (prefers-color-scheme: dark)";

/* Jade on warm paper. */
export const colors = stylex.defineVars({
  background: { default: "oklch(0.972 0.006 90)", [dark]: "oklch(0.185 0.004 160)" },
  foreground: { default: "oklch(0.24 0.02 170)", [dark]: "oklch(0.94 0.005 100)" },
  card: { default: "oklch(0.995 0.003 90)", [dark]: "oklch(0.222 0.005 160)" },
  /** Behind the sidebar, table heads and hovered rows. */
  subtle: { default: "oklch(0.95 0.008 100)", [dark]: "oklch(0.255 0.006 160)" },
  primary: { default: "oklch(0.43 0.085 170)", [dark]: "oklch(0.8 0.09 165)" },
  primaryForeground: { default: "oklch(0.99 0.008 170)", [dark]: "oklch(0.2 0.02 165)" },
  accent: { default: "oklch(0.925 0.028 170)", [dark]: "oklch(0.31 0.025 165)" },
  accentForeground: { default: "oklch(0.32 0.065 170)", [dark]: "oklch(0.93 0.03 165)" },
  mutedForeground: { default: "oklch(0.48 0.018 170)", [dark]: "oklch(0.72 0.01 150)" },
  destructive: { default: "oklch(0.53 0.19 25)", [dark]: "oklch(0.72 0.15 25)" },
  border: { default: "oklch(0.895 0.01 110)", [dark]: "oklch(0.3 0.006 160)" },
  input: { default: "oklch(0.82 0.018 130)", [dark]: "oklch(0.38 0.008 160)" },
  ring: { default: "oklch(0.55 0.105 170)", [dark]: "oklch(0.73 0.09 165)" },
  link: { default: "oklch(0.43 0.085 170)", [dark]: "oklch(0.83 0.08 165)" },
  success: { default: "oklch(0.55 0.13 155)", [dark]: "oklch(0.76 0.12 155)" },
  warning: { default: "oklch(0.64 0.14 70)", [dark]: "oklch(0.8 0.13 80)" },
});

/** Chart series, assigned in this order; checked for color blindness against `card` in both modes. */
export const series = stylex.defineVars({
  blue: { default: "#257de0", [dark]: "#338ced" },
  orange: { default: "#f47230", [dark]: "#e76624" },
  aqua: { default: "#00b894", [dark]: "#00a888" },
});

/** Multiples of 0.25rem: `s2_5` is 2.5 of them. */
export const space = stylex.defineVars({
  s1: "0.25rem",
  s1_5: "0.375rem",
  s2: "0.5rem",
  s2_5: "0.625rem",
  s3: "0.75rem",
  s4: "1rem",
  s5: "1.25rem",
  s6: "1.5rem",
  s8: "2rem",
});

export const radii = stylex.defineVars({
  xs: "0.125rem",
  sm: "4px",
  md: "6px",
  lg: "8px",
  xl: "12px",
});

export const fonts = stylex.defineVars({
  sans: "Inter, ui-sans-serif, system-ui, sans-serif",
  mono: '"JetBrains Mono", ui-monospace, "SF Mono", Menlo, monospace',
});

export const fontSizes = stylex.defineVars({
  xs: "0.75rem",
  sm: "0.8125rem",
  base: "1rem",
  lg: "1.125rem",
  xl: "1.25rem",
  xxl: "1.5rem",
});

/** The line height that goes with each of `fontSizes`. */
export const lineHeights = stylex.defineVars({
  xs: "1rem",
  sm: "1.25rem",
  base: "1.5rem",
  lg: "1.75rem",
  xl: "1.75rem",
  xxl: "2rem",
});
