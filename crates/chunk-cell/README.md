# chunk-cell

The cell agent: the environment image's `chunk-cell` command. A cell is one machine that runs many environments' cores,
one [`chunk-environment`](../chunk-environment/README.md) process each. The agent dials
[management](../../packages/management/README.md#machines) and runs the cores it lists; each core then attaches to
management itself, as any core does.

## What it does

- Follows `CellService.Attach` ([`cell.proto`](../../proto/chunk/management/v1/cell.proto)), which streams the cell's
  desired cores: each with its environment's token, its slot (a port and a uid), its limits, its function runner and
  whether it should run. Until the first message arrives it starts, stops and deletes nothing.
- Runs each core that should run with `CHUNK_STATE=<state>/cores/<environment>`, `CHUNK_CORE_BIND` at the cell's private
  address and the slot's port, its control listener on loopback at the same port, and its limits as `CHUNK_MEMORY_MIB`,
  `CHUNK_DISK_MIB` and `CHUNK_UPLOAD_KIB_PER_SECOND`. A core whose `start` changed is replaced by a new process.
- Hands cores over with `SIGUSR1` when they are to run again at once: when it replaces one, and all of them when the
  agent itself is stopped. They leave their JVMs running for the next process.
- Stops a listed core that shouldn't run and keeps its state directory, a sleeping environment's local store. Stops an
  unlisted core and then deletes its directory. A core gets 90 seconds to exit after either signal before it is killed.
- Restarts a core that exits unasked, backing off from 1 second to a minute, and resets the backoff once one has run a
  minute.
- Reports every core it holds through `CellService.ReportCores` every 10 seconds and on each change: its state, its last
  exit, resident memory, CPU time, state directory size, upload lag, and the slot port of its process while it has one.
  Management places and evicts cores from these reports, and reuses a port only once no process holds it.

## Limits

Where the agent can create cgroups (a writable cgroup v2 hierarchy), each core runs in its own cgroup with `memory.max`
at its memory limit, `memory.high` about 10% lower, its CPU weight and burst cap, and a process limit. Otherwise, as in
an unprivileged container, the agent polls each core's resident memory and kills one past its limit, and CPU isn't
limited; it reports which it does. Either way it stops a core whose directory passes its disk limit and doesn't start it
again until its limits change. Running as root, it runs each core under its slot's uid.

## Configuration

| Variable                  | Default                               | Meaning                                                                |
| ------------------------- | ------------------------------------- | ---------------------------------------------------------------------- |
| `CHUNK_MANAGEMENT_URL`    | required                              | Where the agent and its cores reach management.                        |
| `CHUNK_CELL_TOKEN`        | required                              | The cell's token, which management issues when it records the cell.    |
| `CHUNK_CELL_STATE`        | `/cell`                               | Holds the cores' state directories; it should be the machine's volume. |
| `CHUNK_PRIVATE_ADDRESS`   | the address that routes to management | Where cores listen for their JVMs and gateways.                        |
| `CHUNK_CELL_CGROUPS`      | `true`                                | Whether to try cgroups before falling back to polling.                 |
| `CHUNK_CELL_CORE_WORKERS` | `2`                                   | Each core's Tokio worker threads.                                      |
| `CHUNK_CELL_CORE_PROGRAM` | `chunk-environment` beside the agent  | The core binary.                                                       |

Management's reconciler creates cells through its provider, with these set; nobody runs the agent by hand.
