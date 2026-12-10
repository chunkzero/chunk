# chunk-runner

A function runner: one process that runs the backend functions of many environments, while each environment's core keeps
its database, read tracking, effects and commits ([chunk-backend](../chunk-backend/README.md#function-runners)). Cores
reach it over the `chunk.runner.v1` protocol in [`proto/chunk/runner/v1`](../../proto/chunk/runner/v1/runner.proto).

## Trust model

The runner is pure compute. It holds compiled modules and runs each invocation in a fresh
[chunk-wasm](../chunk-wasm/README.md) instance, and it forwards every host operation the guest makes back to the core
that invoked it, which serves it against its own state. It never holds a database, a core's credentials or another
environment's state, and core never takes a read set, write or effect from it: core records what it served. The runner
reports only what core can't serve: the guest's stdout and stderr (only what core's log limits keep), that the module
initialized, and that the function read the clock.

A core presents `Bearer runner/v1/<environment>/<MAC>`, where the MAC is the hex HMAC-SHA256 of the scope under the
runner's key, as `chunk_runner::credential(key, environment)` mints it. So a credential names one environment and only
the key's holder can mint one. Each stream belongs to that environment: its invocation IDs, replies and modules are its
own. Modules are cached by SHA-256 across streams, but a stream may invoke only modules it loaded itself, so knowing a
hash doesn't let another tenant run a module. The link carries the secrets actions read, so, like core's other links, it
belongs on a private, encrypted network.

## Deployment

The runner is the [environment image](../chunk-environment/README.md#container-image)'s `chunk-runner` command.
[Management](../../packages/management/README.md#machines) has its provider run runners for every core it creates,
derives the key from its secret key, and gives each core the runner's endpoint and the environment's credential as
`CHUNK_FUNCTION_RUNNER` and `CHUNK_FUNCTION_RUNNER_CREDENTIAL`. The Docker provider, which
[`deploy/compose`](../../deploy/compose/README.md) uses, runs one runner per install; another provider may place them
however it likes, such as one next to each group of cores. `chunk dev`, and a core started without those variables, run
functions in process.

## Limits

| Variable                                 | Default         | Meaning                                                                           |
| ---------------------------------------- | --------------- | --------------------------------------------------------------------------------- |
| `CHUNK_RUNNER_KEY`                       | required        | The key core credentials are signed with.                                         |
| `CHUNK_RUNNER_BIND`                      | `0.0.0.0:25570` | The listener cores connect to.                                                    |
| `CHUNK_RUNNER_INSTANCES`                 | `64`            | Instances live at once in all, each within the module memory limit (48 MiB).      |
| `CHUNK_RUNNER_INSTANCES_PER_ENVIRONMENT` | `8`             | Instances of each class one environment has live at once, across its streams.     |
| `CHUNK_RUNNER_RUNNING`                   | CPU count       | Instances running at once; the other live ones wait on their cores or their turn. |
| `CHUNK_RUNNER_STREAMS_PER_ENVIRONMENT`   | `4`             | Streams one environment has open at once.                                         |
| `CHUNK_RUNNER_INVOCATIONS_PER_STREAM`    | `256`           | Invocations one stream has running or waiting; more fail as overloaded.           |
| `CHUNK_RUNNER_MODULE_CACHE_BYTES`        | 256 MiB         | WebAssembly bytes whose compiled modules stay cached, least recently used first.  |
| `CHUNK_RUNNER_CONNECTIONS`               | `1024`          | Transport connections open at once; one past it is closed when accepted.          |

A connection that goes 10 s without an authenticated stream, from when it is accepted or its last stream ends, is
closed, whether the runner is waiting to read from it or to write to it, so only connections that carry a core's streams
stay open. A core holds one.

An instance is live from when it is created until its invocation ends, and running while its guest isn't parked on a
call to its core. A live instance holds memory and a running one a CPU, so they are budgeted apart. Core names each
invocation's class: queries and mutations, which wait only on core's reads and writes, or actions and hooks, which may
wait up to 30 s on effects such as fetches. An invocation takes a live slot of its environment's class, then, for an
action or hook, one of the half of the runner's live slots they may hold, then one of the runner's, then a turn to run,
each first come first served. So a busy environment waits on its own slots and never holds more than its share of the
runner's, its parked actions never hold back its queries and mutations, and actions parked across environments always
leave half the runner's memory to queries and mutations. A guest gives up its turn while it waits on its core. Once its
core replies, it waits ahead of the others, and a running guest hands its turn over within a millisecond, until it has
run 50 ms since it last waited behind them; a busy guest waits behind them after every 50 ms. So neither parked nor busy
guests keep the rest from running, and a function that calls its core often doesn't wait out a busy guest's 50 ms for
each call. The runner runs guests on a thread per running instance and keeps one more for its I/O. Waiting counts
against the invocation's deadline, which the runner caps at 30 s, the longest any function may run. A cancelled
invocation counts against its stream's limits until its task has ended. Invocation IDs must increase within a stream,
and an invocation that reuses or lowers one ends the stream, so a cancelled invocation's late events never name a live
invocation. A stream's waiting and running invocations hold at most 64 MiB of arguments, and the responses it hasn't
read are bounded too: past 16,384 messages or 64 MiB, the runner drops them and ends the stream with
`RESOURCE_EXHAUSTED`. An environment's uploaded modules wait and compile within 32 MiB across its streams, charged from
the upload's arrival until its compile ends or its stream closes before it starts. Closing a stream drops its uploads
still waiting for a compile slot, but a compile already running keeps its bytes and its slot until it finishes. An
environment's budgets last while a stream, invocation or upload charged to them does, so reconnecting doesn't reset
them. An upload whose hash isn't 32 bytes or whose module is over the size limit (16 MiB) is refused on arrival. Modules
compile on blocking threads, two at a time and one per stream, and a stream remembers its 64 most recent modules. Busy
guests yield every epoch tick, each millisecond, so they share threads fairly.

## Failure

The runner enforces each invocation's deadline; core enforces it too and cancels invocations it gives up on. Stopping
the runner, or a stream closing, cancels its invocations at once without reporting their outcomes; their cores invoke
them again elsewhere. See [chunk-backend](../chunk-backend/README.md#function-runners) for how core replays them.
