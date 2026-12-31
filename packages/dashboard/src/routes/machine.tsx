import { Code, ConnectError } from "@connectrpc/connect";
import * as stylex from "@stylexjs/stylex";
import { Link, useNavigate, useParams, useSearch } from "@tanstack/react-router";
import { useState } from "react";

import { Chart, Charts } from "../components/chart.tsx";
import { ConfirmDialog } from "../components/confirm-dialog.tsx";
import { Meter } from "../components/meter.tsx";
import { ErrorText, Page, PageHeader } from "../components/page.tsx";
import { Panel, PanelNote } from "../components/panel.tsx";
import { RangePicker } from "../components/ranges.tsx";
import { Stat, Stats } from "../components/stats.tsx";
import { Status } from "../components/status.tsx";
import { text } from "../components/styles.ts";
import { Cell as TableCell, Row, Table } from "../components/table.tsx";
import { Button } from "../components/ui/button.tsx";
import { type Cell, type CellCoreStatus, CellEnforcement, CellState } from "../gen/chunk/management/v1/cell_pb.ts";
import { api, errorMessage, refresh } from "../lib/client.ts";
import { coreStatus, formatBytes, formatPercent, timeAgo } from "../lib/format.ts";
import { useMachine } from "../lib/machines.ts";
import { current, type Metrics, rangeOf } from "../lib/metrics.ts";
import { useCell, useEnvironment, useProject } from "../lib/queries.ts";
import { space } from "../tokens.stylex.ts";
import { machineStatus } from "./machines.tsx";
import { Missing } from "./missing.tsx";

const mib = 1024 ** 2;

const styles = stylex.create({
  meter: { minWidth: "9rem" },
  message: { maxWidth: "24rem" },
  range: { display: "flex", justifyContent: "flex-end", marginBlockEnd: `calc(-1 * ${space.s2})` },
});

/** One machine's use over time and the environments it runs, which an operator can drain. */
export function Machine() {
  const { machine: cellId } = useParams({ from: "/machines/$machine" });
  const range = rangeOf(useSearch({ from: "/machines/$machine" }).range);
  const navigate = useNavigate({ from: "/machines/$machine" });
  const query = useCell(cellId);
  const use = useMachine(cellId, range.seconds);
  const cell = query.data?.cell;
  const [draining, setDraining] = useState(false);
  if (query.error && ConnectError.from(query.error).code === Code.NotFound) return <Missing />;

  const cpu = current(use.cpu, use.metrics);
  const memory = current(use.memory, use.metrics);
  const disk = current(use.disk, use.metrics);
  const chart = {
    metrics: use.metrics,
    stale: use.stale,
    empty: "This machine's agent reported nothing in this time. Older agents don't report their machine's use.",
  };
  return (
    <Page>
      <PageHeader
        title={cell?.machineName ?? "…"}
        actions={
          cell?.state === CellState.ACTIVE && (
            <Button size="sm" variant="outline" onClick={() => setDraining(true)}>
              Drain
            </Button>
          )
        }
      >
        {cell && <Status status={machineStatus(cell)} />}
      </PageHeader>
      <ErrorText error={query.error ? errorMessage(query.error) : undefined} />
      {cell && <Facts cell={cell} />}
      <div {...stylex.props(styles.range)}>
        <RangePicker value={range} onChange={({ id }) => void navigate({ search: { range: id }, replace: true })} />
      </div>
      <ErrorText error={use.error ? errorMessage(use.error) : undefined} />
      <Charts columns={3}>
        <Chart
          title="CPU"
          lines={[{ label: "Busy", hue: "blue", points: use.cpu }]}
          format={formatPercent}
          reach={1}
          now={cpu === undefined ? undefined : formatPercent(cpu)}
          {...chart}
        />
        <Chart
          title="Memory"
          lines={[{ label: "Used", hue: "blue", points: use.memory }]}
          format={formatBytes}
          base={1024}
          reference={
            use.memoryTotal ? { value: use.memoryTotal, label: `${formatBytes(use.memoryTotal)} installed` } : undefined
          }
          now={memory === undefined ? undefined : formatBytes(memory)}
          {...chart}
        />
        <Chart
          title="Disk"
          lines={[{ label: "Used", hue: "blue", points: use.disk }]}
          format={formatBytes}
          base={1024}
          reference={
            use.diskTotal ? { value: use.diskTotal, label: `${formatBytes(use.diskTotal)} in total` } : undefined
          }
          now={disk === undefined ? undefined : formatBytes(disk)}
          {...chart}
        />
      </Charts>
      <Panel title="Environments on this machine">
        {query.data?.cores.length === 0 ? (
          <PanelNote>None.</PanelNote>
        ) : (
          <Table
            label="Environments on this machine"
            columns={[
              { label: "Environment" },
              { label: "Core" },
              { label: "CPU", end: true },
              { label: "Core memory" },
              { label: "Disk", end: true },
              { label: "Problem" },
            ]}
          >
            {query.data?.cores.map((core) => (
              <Core key={core.environmentId} core={core} metrics={use.metrics} />
            ))}
          </Table>
        )}
      </Panel>
      {draining && (
        <ConfirmDialog
          title="Drain machine"
          description="The machine takes no more environments. Sleeping ones leave it now, awake ones when they next sleep or at the drain deadline, and then it is destroyed."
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

function Facts({ cell }: { cell: Cell }) {
  const reserved = cell.memoryMib - cell.freeMemoryMib;
  return (
    <Stats>
      <Stat label="Environments awake" value={cell.awakeCores} detail={`${cell.assignedCores} placed here`} />
      <Stat
        label="Memory reserved for cores"
        value={formatBytes(reserved * mib)}
        detail={`of ${formatBytes(cell.memoryMib * mib)} they may take`}
      />
      <Stat
        label="Environments' stored data"
        value={formatBytes(cell.diskBytes)}
        detail={`of ${formatBytes(cell.diskMib * mib)} before sleeping ones are evicted`}
      />
      <Stat
        label="Agent"
        value={cell.version || "Unknown"}
        detail={
          cell.enforcement === CellEnforcement.POLLING ? (
            <span title={cell.enforcementMessage}>Limits memory by polling, CPU not at all</span>
          ) : (
            cell.address || "No address yet"
          )
        }
      />
      {cell.drainDeadline && (
        <Stat label="Drain deadline" value={timeAgo(cell.drainDeadline)} detail="Then the rest move" />
      )}
    </Stats>
  );
}

function Core({ core, metrics }: { core: CellCoreStatus; metrics: Metrics | undefined }) {
  const { report } = core;
  const environment = useEnvironment(core.environmentId).data;
  const project = useProject(environment?.projectId).data;
  const cpu = metrics?.series.find(
    ({ name, labels }) => name === "core_cpu_seconds_total" && labels.environment_id === core.environmentId,
  );
  const busy = cpu && current(cpu.points, metrics);
  const limit = core.memoryMib * mib;
  const resident = Number(report?.residentBytes ?? 0n);
  return (
    <Row>
      <TableCell>
        {environment ? (
          <Link
            to="/p/$project/$environment"
            params={{ project: environment.projectId, environment: environment.id }}
            {...stylex.props(text.link, text.strong)}
          >
            {project?.name ?? "…"} / {environment.name}
          </Link>
        ) : (
          <span {...stylex.props(text.mono)}>{core.environmentId}</span>
        )}
      </TableCell>
      <TableCell>
        <Status
          status={
            !core.assigned
              ? { label: "Leaving", tone: "warning" }
              : !core.running && !report?.slotPort
                ? { label: "Asleep", tone: "muted" }
                : report
                  ? coreStatus[report.state]
                  : { label: "Not reported", tone: "muted" }
          }
        />
      </TableCell>
      <TableCell end>{busy === undefined || !report?.slotPort ? "–" : formatPercent(busy)}</TableCell>
      <TableCell style={styles.meter}>
        {report?.slotPort ? (
          <Meter share={limit ? resident / limit : 0} value={`${formatBytes(resident)} of ${formatBytes(limit)}`} />
        ) : (
          "–"
        )}
      </TableCell>
      <TableCell end>{report ? formatBytes(report.diskBytes) : "–"}</TableCell>
      <TableCell style={styles.message}>{report?.message}</TableCell>
    </Row>
  );
}
