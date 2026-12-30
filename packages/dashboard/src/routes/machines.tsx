import * as stylex from "@stylexjs/stylex";
import { Link } from "@tanstack/react-router";

import { Meter } from "../components/meter.tsx";
import { EmptyState, ErrorText, Page, PageHeader } from "../components/page.tsx";
import { Panel } from "../components/panel.tsx";
import { Status } from "../components/status.tsx";
import { text } from "../components/styles.ts";
import { Cell as TableCell, Row, Table } from "../components/table.tsx";
import type { Cell } from "../gen/chunk/management/v1/cell_pb.ts";
import { errorMessage } from "../lib/client.ts";
import { cellStatus, formatBytes, formatPercent, type Status as StatusData, timeAgo } from "../lib/format.ts";
import { silentFor, useMachine } from "../lib/machines.ts";
import { current } from "../lib/metrics.ts";
import { useCells } from "../lib/queries.ts";

const styles = stylex.create({
  name: { whiteSpace: "nowrap" },
  meter: { width: "19%", minWidth: "9.5rem" },
});

/** The install's machines, for operators. */
export function Machines() {
  const cells = useCells();
  return (
    <Page>
      <PageHeader title="Machines" />
      <ErrorText error={cells.error ? errorMessage(cells.error) : undefined} />
      {cells.data?.length === 0 ? (
        <EmptyState>No machines yet. One is created when an environment first wakes.</EmptyState>
      ) : (
        cells.data && (
          <Panel>
            <MachineTable cells={cells.data} />
          </Panel>
        )
      )}
    </Page>
  );
}

/** What a machine is doing: silent when its agent stopped reporting, whatever its last state. */
export function machineStatus(cell: Cell): StatusData {
  if (!cell.reportTime) return { label: "Starting", tone: "warning" };
  if (silentFor(cell) !== undefined) return { label: `Silent, last seen ${timeAgo(cell.reportTime)}`, tone: "danger" };
  return cellStatus[cell.state];
}

export function MachineTable({ cells }: { cells: Cell[] }) {
  return (
    <Table
      label="Machines"
      columns={[
        { label: "Machine" },
        { label: "State" },
        { label: "Environments" },
        { label: "CPU" },
        { label: "Memory" },
        { label: "Disk" },
      ]}
    >
      {cells.map((cell) => (
        <MachineRow key={cell.id} cell={cell} />
      ))}
    </Table>
  );
}

function MachineRow({ cell }: { cell: Cell }) {
  const { metrics, cpu, memory, memoryTotal, disk, diskTotal } = useMachine(cell.id, 3600);
  const busy = current(cpu, metrics);
  const usedMemory = current(memory, metrics);
  const usedDisk = current(disk, metrics);
  return (
    <Row hover>
      <TableCell style={styles.name}>
        <Link to="/machines/$machine" params={{ machine: cell.id }} {...stylex.props(text.link, text.strong)}>
          {cell.machineName}
        </Link>
      </TableCell>
      <TableCell>
        <Status status={machineStatus(cell)} />
      </TableCell>
      <TableCell style={text.number}>
        {cell.awakeCores} awake
        {cell.assignedCores > cell.awakeCores && (
          <span {...stylex.props(text.muted)}>, {cell.assignedCores - cell.awakeCores} asleep</span>
        )}
      </TableCell>
      <TableCell style={styles.meter}>
        {busy === undefined ? <Unknown /> : <Meter share={busy} value={formatPercent(busy)} />}
      </TableCell>
      <TableCell style={styles.meter}>
        <Use used={usedMemory} total={memoryTotal} />
      </TableCell>
      <TableCell style={styles.meter}>
        <Use used={usedDisk} total={diskTotal} />
      </TableCell>
    </Row>
  );
}

function Use({ used, total }: { used: number | undefined; total: number | undefined }) {
  if (used === undefined || !total) return <Unknown />;
  return <Meter share={used / total} value={`${formatBytes(used)} of ${formatBytes(total)}`} />;
}

const Unknown = () => (
  <span title="The machine's agent doesn't report this" {...stylex.props(text.muted)}>
    –
  </span>
);
