import * as stylex from "@stylexjs/stylex";
import type { ReactNode } from "react";

import { colors, space } from "../tokens.stylex.ts";
import { text } from "./styles.ts";

const styles = stylex.create({
  scroll: { overflowX: "auto" },
  table: { width: "100%", textAlign: "left" },
  head: { color: colors.mutedForeground },
  th: { paddingInline: space.s3, paddingBlock: space.s2, fontWeight: 500, whiteSpace: "nowrap" },
  row: {
    borderTopWidth: "1px",
    borderTopStyle: "solid",
    borderTopColor: colors.border,
  },
  hover: { backgroundColor: { default: null, ":hover": colors.subtle } },
  td: { height: "2.75rem", paddingInline: space.s3, paddingBlock: space.s2, verticalAlign: "middle" },
  end: { textAlign: "right" },
  edge: {
    paddingInlineStart: { default: space.s3, ":first-child": space.s4 },
    paddingInlineEnd: { default: space.s3, ":last-child": space.s4 },
  },
});

export interface Column {
  label: string;
  /** Lines numbers up on their right. */
  end?: boolean;
  /** Names the column for screen readers alone. */
  hidden?: boolean;
}

/** A table that scrolls sideways when it doesn't fit; its rows are `Row`s of `Cell`s. */
export function Table({ columns, label, children }: { columns: Column[]; label: string; children: ReactNode }) {
  return (
    <div {...stylex.props(styles.scroll)}>
      <table aria-label={label} {...stylex.props(styles.table, text.body)}>
        <thead {...stylex.props(styles.head, text.small)}>
          <tr>
            {columns.map((column) => (
              <th
                key={column.label}
                scope="col"
                aria-label={column.hidden ? column.label : undefined}
                {...stylex.props(styles.th, styles.edge, column.end && styles.end)}
              >
                {!column.hidden && column.label}
              </th>
            ))}
          </tr>
        </thead>
        <tbody>{children}</tbody>
      </table>
    </div>
  );
}

export function Row({ children, hover = false }: { children: ReactNode; hover?: boolean }) {
  return <tr {...stylex.props(styles.row, hover && styles.hover)}>{children}</tr>;
}

export function Cell({
  children,
  end = false,
  style,
}: {
  children?: ReactNode;
  end?: boolean;
  style?: stylex.StyleXStyles;
}) {
  return <td {...stylex.props(styles.td, styles.edge, end && styles.end, end && text.number, style)}>{children}</td>;
}
