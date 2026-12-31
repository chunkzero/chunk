import * as stylex from "@stylexjs/stylex";
import type { ReactNode } from "react";

import { colors, radii, space } from "../tokens.stylex.ts";
import { text } from "./styles.ts";

const styles = stylex.create({
  panel: {
    minWidth: 0,
    borderWidth: "1px",
    borderStyle: "solid",
    borderColor: colors.border,
    borderRadius: radii.lg,
    backgroundColor: colors.card,
  },
  header: {
    display: "flex",
    alignItems: "center",
    justifyContent: "space-between",
    gap: space.s4,
    minHeight: "2.75rem",
    paddingInline: space.s4,
    paddingBlock: space.s1_5,
    borderBottomWidth: "1px",
    borderBottomStyle: "solid",
    borderBottomColor: colors.border,
  },
  title: { fontWeight: 600 },
  note: { paddingInline: space.s4, paddingBlock: space.s6 },
  footer: {
    paddingInline: space.s4,
    paddingBlock: space.s2_5,
    borderTopWidth: "1px",
    borderTopStyle: "solid",
    borderTopColor: colors.border,
  },
});

/** Rows of a divided list: a line between each row and the next. */
export const listStyles = stylex.create({
  row: {
    borderBottomWidth: { default: "1px", ":last-child": 0 },
    borderBottomStyle: "solid",
    borderBottomColor: colors.border,
  },
});

export function Panel({
  title,
  action,
  children,
  style,
}: {
  title?: string;
  action?: ReactNode;
  children: ReactNode;
  style?: stylex.StyleXStyles;
}) {
  return (
    <section {...stylex.props(styles.panel, style)}>
      {title && (
        <div {...stylex.props(styles.header)}>
          <h2 {...stylex.props(text.body, styles.title)}>{title}</h2>
          {action}
        </div>
      )}
      {children}
    </section>
  );
}

/** A panel's placeholder line, for empty and loading lists. */
export function PanelNote({ children }: { children: ReactNode }) {
  return <p {...stylex.props(styles.note, text.body, text.muted)}>{children}</p>;
}

/** A quiet line below a panel's content. */
export function PanelFooter({ children }: { children: ReactNode }) {
  return <p {...stylex.props(styles.footer, text.small, text.muted)}>{children}</p>;
}
