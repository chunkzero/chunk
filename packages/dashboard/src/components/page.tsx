import * as stylex from "@stylexjs/stylex";
import type { ReactNode } from "react";

import { colors, radii, space } from "../tokens.stylex.ts";
import { text } from "./styles.ts";

const wide = "@media (min-width: 48rem)";

const styles = stylex.create({
  page: {
    display: "flex",
    flexDirection: "column",
    gap: space.s6,
    width: "100%",
    maxWidth: "84rem",
    marginInline: "auto",
    paddingInline: { default: space.s4, [wide]: space.s8 },
    paddingBlock: { default: space.s5, [wide]: space.s8 },
  },
  header: { display: "flex", flexWrap: "wrap", alignItems: "center", gap: space.s3, minHeight: space.s8 },
  title: { flex: 1 },
  actions: { display: "flex", alignItems: "center", gap: space.s2 },
  empty: {
    display: "flex",
    flexDirection: "column",
    alignItems: "center",
    justifyContent: "center",
    gap: space.s2,
    minHeight: "12rem",
    padding: space.s8,
    borderWidth: "1px",
    borderStyle: "dashed",
    borderColor: colors.input,
    borderRadius: radii.lg,
    textAlign: "center",
  },
});

export function Page({ children }: { children: ReactNode }) {
  return <main {...stylex.props(styles.page)}>{children}</main>;
}

/** A page's title, with what sits beside it and its actions. */
export function PageHeader({ title, actions, children }: { title: string; actions?: ReactNode; children?: ReactNode }) {
  return (
    <header {...stylex.props(styles.header)}>
      <h1 {...stylex.props(text.title, text.truncate, !children && styles.title)}>{title}</h1>
      {children && <div {...stylex.props(styles.title)}>{children}</div>}
      {actions && <div {...stylex.props(styles.actions)}>{actions}</div>}
    </header>
  );
}

export function EmptyState({ children }: { children: ReactNode }) {
  return <div {...stylex.props(styles.empty, text.body, text.muted)}>{children}</div>;
}

export function ErrorText({ error, style }: { error: string | undefined; style?: stylex.StyleXStyles }) {
  if (!error) return null;
  return (
    <p role="alert" {...stylex.props(text.body, text.danger, style)}>
      {error}
    </p>
  );
}
