import * as stylex from "@stylexjs/stylex";
import { useParams } from "@tanstack/react-router";
import { useState } from "react";

import { ConfirmDialog } from "../components/confirm-dialog.tsx";
import { ErrorText, Page } from "../components/page.tsx";
import { listStyles, Panel, PanelNote } from "../components/panel.tsx";
import { Status } from "../components/status.tsx";
import { Button } from "../components/ui/button.tsx";
import { CellState, type CellCoreStatus } from "../gen/chunk/management/v1/cell_pb.ts";
import { api, errorMessage, refresh } from "../lib/client.ts";
import { cellStatus, coreStatus, formatBytes, timeAgo } from "../lib/format.ts";
import { useCell } from "../lib/queries.ts";
import { space } from "../tokens.stylex.ts";
import { cellStyles } from "./cells.tsx";

const styles = stylex.create({
  heading: { display: "flex", alignItems: "center", justifyContent: "space-between", gap: space.s4 },
  core: { paddingInline: space.s5, paddingBlock: space.s3 },
});

/** One cell and the cores it holds, which an operator can drain. */
export function Cell() {
  const { cell: cellId } = useParams({ from: "/cells/$cell" });
  const query = useCell(cellId);
  const cell = query.data?.cell;
  const [draining, setDraining] = useState(false);
  return (
    <Page>
      <div {...stylex.props(styles.heading)}>
        <h1 {...stylex.props(cellStyles.title, cellStyles.name)}>{cell?.machineName ?? "…"}</h1>
        {cell?.state === CellState.ACTIVE && (
          <Button size="sm" variant="outline" onClick={() => setDraining(true)}>
            Drain
          </Button>
        )}
      </div>
      {cell && (
        <div {...stylex.props(cellStyles.row)}>
          <Status status={cellStatus[cell.state]} />
          <span {...stylex.props(cellStyles.detail)}>
            {cell.memoryMib - cell.freeMemoryMib} of {cell.memoryMib} MiB · {formatBytes(cell.diskBytes)} of{" "}
            {cell.diskMib} MiB disk · {cell.address || "no address"} · {cell.version || "no version"}
            {cell.drainDeadline && ` · Drain deadline ${timeAgo(cell.drainDeadline)}`}
          </span>
        </div>
      )}
      <ErrorText error={query.error ? errorMessage(query.error) : undefined} />
      <Panel title="Cores">
        {query.data?.cores.length === 0 ? (
          <PanelNote>No cores on this cell.</PanelNote>
        ) : (
          <ul>
            {query.data?.cores.map((core) => (
              <Core key={core.environmentId} core={core} />
            ))}
          </ul>
        )}
      </Panel>
      {draining && (
        <ConfirmDialog
          title="Drain cell"
          description="The cell takes no new cores. Sleeping cores leave it now, awake ones at their next sleep or at the drain deadline, and then it is destroyed."
          confirmLabel="Drain"
          destructive
          action={async () => {
            await api.cells.drainCell({ cellId });
            await refresh("cell", "cells");
          }}
          onClose={() => setDraining(false)}
        />
      )}
    </Page>
  );
}

function Core({ core }: { core: CellCoreStatus }) {
  const report = core.report;
  return (
    <li {...stylex.props(listStyles.row, styles.core, cellStyles.row)}>
      <span {...stylex.props(cellStyles.name, cellStyles.mono)}>{core.environmentId}</span>
      {report ? (
        <Status status={coreStatus[report.state]} />
      ) : (
        <span {...stylex.props(cellStyles.detail)}>Unreported</span>
      )}
      <span {...stylex.props(cellStyles.detail)}>
        {!core.assigned ? "Leaving" : core.running ? "Awake" : "Asleep"} · {core.memoryMib} MiB limit
        {report && ` · ${formatBytes(report.residentBytes)} resident · ${formatBytes(report.diskBytes)} disk`}
        {report?.slotPort ? ` · port ${report.slotPort}` : ""}
      </span>
      {report?.message && <span {...stylex.props(cellStyles.detail)}>{report.message}</span>}
    </li>
  );
}
