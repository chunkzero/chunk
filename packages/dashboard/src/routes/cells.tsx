import * as stylex from "@stylexjs/stylex";

import { ListLink } from "../components/list-link.tsx";
import { EmptyState, ErrorText, Page } from "../components/page.tsx";
import { listStyles } from "../components/panel.tsx";
import { Status } from "../components/status.tsx";
import { errorMessage } from "../lib/client.ts";
import { cellStatus, formatBytes, timeAgo } from "../lib/format.ts";
import { useCells } from "../lib/queries.ts";
import { colors, fonts, fontSizes, lineHeights, radii, space } from "../tokens.stylex.ts";

export const cellStyles = stylex.create({
  title: { fontSize: fontSizes.xl, lineHeight: lineHeights.xl, fontWeight: 600, letterSpacing: "-0.025em" },
  list: {
    overflow: "hidden",
    borderWidth: "1px",
    borderStyle: "solid",
    borderColor: colors.border,
    borderRadius: radii.lg,
    backgroundColor: colors.card,
  },
  name: { flex: 1, minWidth: 0, overflow: "hidden", textOverflow: "ellipsis", whiteSpace: "nowrap" },
  mono: { fontFamily: fonts.mono, fontSize: fontSizes.sm, lineHeight: lineHeights.sm },
  detail: { fontSize: fontSizes.xs, lineHeight: lineHeights.xs, color: colors.mutedForeground },
  row: { display: "flex", flexWrap: "wrap", alignItems: "center", gap: space.s4 },
});

/** The install's cells, for operators. */
export function Cells() {
  const cells = useCells();
  return (
    <Page>
      <h1 {...stylex.props(cellStyles.title)}>Cells</h1>
      {cells.data?.length === 0 ? (
        <EmptyState>
          <p>No cells yet. One is created when an environment first wakes.</p>
        </EmptyState>
      ) : (
        <ul {...stylex.props(cellStyles.list)}>
          {cells.data?.map((cell) => (
            <li key={cell.id} {...stylex.props(listStyles.row)}>
              <ListLink to="/cells/$cell" params={{ cell: cell.id }}>
                <span {...stylex.props(cellStyles.name, cellStyles.mono)}>{cell.machineName}</span>
                <Status status={cellStatus[cell.state]} />
                <span {...stylex.props(cellStyles.detail)}>
                  {cell.awakeCores} awake of {cell.assignedCores} · {cell.memoryMib - cell.freeMemoryMib} of{" "}
                  {cell.memoryMib} MiB · {formatBytes(cell.diskBytes)} disk
                </span>
                <span {...stylex.props(cellStyles.detail)}>
                  {cell.reportTime ? `Reported ${timeAgo(cell.reportTime)}` : "Not reported"}
                </span>
              </ListLink>
            </li>
          ))}
        </ul>
      )}
      <ErrorText error={cells.error ? errorMessage(cells.error) : undefined} />
    </Page>
  );
}
