# chunk-backend

The backend is the sync engine inside core. It runs a project's TypeScript queries, mutations, actions, hooks and
commands, compiled to WebAssembly, on [chunk-wasm](../chunk-wasm/README.md) over the environment's SQLite store
([`chunk-store`](../chunk-store/src/lib.rs)), keeps reactive subscriptions up to date, and runs scheduled jobs. Its only
ingress is core's `chunk.sync.v1` service in the [environment process](../chunk-environment/README.md), which
authenticates callers and supplies their identity; internal functions can't be called from there.

## Embedding

`server::run(Config { bundle, environment, state, replication, memory, database_bytes, .. }, ready, stop)` opens
`<state>/environment.sqlite` (replicated to object storage when `replication` is set), sizes its budgets from `memory`
and caps the database at `database_bytes` (see [Admission](#admission)), deploys the optional bundle (a release's
`backend.json`, with `backend.wasm` beside it), and hands back the `Backend`. Once stopped, it flushes the replicated
log and fails if that final flush does. To embed it directly, `Backend::new(environment, Box<dyn Storage>)` takes a
store with exclusive writer authority, sizes its budgets from the machine's memory (`Backend::with_budgets` takes them
instead), and starts one engine thread, one commit thread, a job timer, and one read engine and one mutation engine per
CPU (up to four of each). Construction waits for initialization, and dropping the last handle drains accepted commits
and joins the threads, so do both from a blocking task in async code.

Modules run in process unless `ActionEffects::with_executor` (or `server::Config::executor`) names a function runner;
see [Function runners](#function-runners).

From transport tasks, use the async `query`, `mutate`, `subscribe` (one query) and `subscribe_group` (up to 16 queries
that update together). Actions, jobs and commands have their own methods below. Dropping a request cancels queued work
and running queries.

## Deployments and schema

`deploy` validates a `chunk_contract::Deployment` (the backend part of a release), installs its schema and indexes, and
retains its bundle before its functions become callable; retained bundles reload after a restart. It returns `Busy` if
commits are outstanding or another deployment change is in progress. At most 16 deployments are resident, and they all
serve against the one database.

Table names are the keys of the schema the project's `server/schema/index.ts` exports, not file paths. A deployment's
tables are merged into the store's installed schema: new tables, optional new fields and new indexes are accepted, and
deployments that declare one index name with different fields each read their own. Removing or renaming a field, or
adding a required one, needs a migration in the deployment's journal (see the SDK's
[migrations](../chunk-build/sdk/README.md#migrations)); a field's type can't change in place. While an expand migration
is active the store keeps both shapes, and a resident deployment that carries it runs its `to` on each write from the
old shape, and its `back`, where it has one, on each write from the new. Finishing it drops the old shape. Tables
starting with `chunk_` are reserved.

Release a deployment once its mutations and subscriptions have drained; `release` returns `Busy` while an action still
uses it. Releasing removes the bundle and permanently retires the ID; data, schema and operation outcomes stay. If a
retained bundle stops the backend from starting, open the store and call `Storage::release_deployment` with its ID.

## Mutations

Every mutation carries an operation ID. Its fingerprint covers the function, the canonical arguments and the caller, not
the deployment: a retry with the same ID returns the stored outcome without running again, even after a redeploy, and
reusing an ID for a different request fails. Outcomes are kept for 24 hours after their commit. Retry after a lost reply
with the same ID; a request whose outcome was never stored runs on the deployment it names, so transports must keep that
binding when retrying.

Mutations execute in parallel on the mutation engines, each against a snapshot of the latest state, including writes
that are staged but not yet durable. Each execution records what it read: the documents (misses included), key ranges
and index ranges, as subscriptions do. The engine thread is the only committer. It validates results as they arrive: one
whose reads no commit staged since its snapshot changed is staged on the latest state, with stored fields its deployment
doesn't declare and active migrations' transforms merged in there, and the commit thread persists staged commits in
order. Committed mutations are therefore equivalent to running one at a time in commit order. Mutations in flight
together have no order of their own; a caller that needs one waits for each reply.

A result whose reads changed runs again against a newer snapshot, with the same timestamp, seed and operation ID, so it
schedules jobs and stores its outcome only once, from the execution that commits. A mutation that conflicted runs in a
contended lane, one at a time and ahead of new work, while other mutations keep the other engines; results whose writes,
once merged with stored fields and migrated, would change what it read wait until it is validated, so a hot document
costs each of its mutations at most one wasted execution and never starves unrelated ones. Held results and the
executions that may become held never outnumber the engines, and held results, with their reads, and the reads of
conflicted mutations charge the pending mutation budget. After eight executions a mutation fails with
`Overloaded(Limit::Contention)` and commits nothing. A failed execution replies at once and commits nothing; logs are
written only for the execution that decides a mutation's outcome.

A reply waits until its commit is durable. Queries whose reads don't touch pending writes answer at once from the
durable state. If a commit is rejected (`Conflict`, `Invalid`, `Capacity`, `OperationMismatch`, `RolledBack`, or a full
job queue), the mutations staged after it, and those still waiting or executing, fail with `Error::Retry`. An ambiguous
commit failure stops the pipeline and closes subscriptions; restart on the same store and recover outcomes by operation
ID. The backend retries a mutation on its own only when its reads conflict.

## Subscriptions

Subscriptions read only durable snapshots. They record the documents, index ranges and misses they read, and rerun after
commits that touch them, in batches against one snapshot. Identical subscriptions share one evaluation until one reads
`ctx.caller`. Slow subscribers get the latest result rather than every revision. A group publishes once all its queries
hold for the same revision. Application errors are results too: they keep their dependencies and recover when the data
changes.

Time passing doesn't rerun a subscription. `Date.now()` in a watched query is the time of its last evaluation, so a
filter such as "not yet expired" stays as it was until data the query read changes. Return the timestamp and compare it
where the result is used, or have a scheduled mutation change the data when the time comes.

## Admission

Admission is bounded by waiting time and memory. New work is refused with `Error::Overloaded`, naming its `Limit`, once
queued work of the same kind has waited over 500 ms, or when its memory budget is spent. A mutation queues while it
prepares, waits for a mutation engine (re-executions included) and waits for durability, but not while it executes.

Every memory budget is a share of one figure (`Budgets`): the lowest of `server::Config::memory`, the machine's memory
and the process's cgroup limit, or 2 GiB when none is known. Together they take 39/64 of it, so a 256 MiB core keeps
about 100 MiB for its own heap, buffers and allocator:

| Budget                                      | Share | Floor  | At 256 MiB | At 1 GiB |
| ------------------------------------------- | ----- | ------ | ---------- | -------- |
| Admitted requests and replies               | 1/16  | 4 MiB  | 16 MiB     | 64 MiB   |
| Pending mutations and their writes          | 1/16  | 20 MiB | 20 MiB     | 64 MiB   |
| Subscriptions and their latest results      | 1/8   | 8 MiB  | 32 MiB     | 128 MiB  |
| Live actions                                | 1/8   | one    | 32 MiB     | 128 MiB  |
| Core's outgoing sync messages               | 1/16  | 4 MiB  | 16 MiB     | 64 MiB   |
| Action and command records, prepared IDs    | 1/32  | 2 MiB  | 8 MiB      | 32 MiB   |
| Commits kept to validate running mutations  | 1/64  | 1 MiB  | 4 MiB      | 16 MiB   |
| Commits a subscription batch logs in full   | 1/64  | 1 MiB  | 4 MiB      | 16 MiB   |
| Scheduled jobs (`JobLimits`, one per 2 KiB) | 1/32  | 2 MiB  | 8 MiB      | 32 MiB   |
| Queued system writes                        | 1/64  | 1 MiB  | 4 MiB      | 16 MiB   |
| SQLite page caches, writer and pooled reads | 1/16  | 2 MiB  | 16 MiB     | 64 MiB   |

Each request is charged its input plus 1 KiB and any retained result. A live action reserves its 32 MiB heap in process
or 1 MiB on a function runner, so a 256 MiB core runs one action at a time in process and 32 on a runner. A system write
declares what it holds, and the lane always takes one write when empty. While a replicated log has more bytes waiting
for upload than its lag limit, mutations are refused with `Limit::Durability` until uploads catch up. A commit the store
has no room for, past `database_bytes` or its other size limits, fails that mutation with `chunk_store::Error::Capacity`
and changes nothing; the commits staged on it retry.

Each function invocation may decode at most 4,096 rows or 4 MiB across all its reads, and `scanIndex` takes a limit of 1
to 1,024 results; exceeding a bound fails the read rather than truncating it. These are logical bounds, not an RSS
limit.

## Actions

Actions (`action` / `internalAction`) run outside transactions, each on a fresh instance in a bounded worker. Their
context has `caller`, `invocationId`, `env`, `fetch`, `runQuery`, `runMutation` and `sleep`; it has no `db`. Each nested
query or mutation runs through the engine against a fresh snapshot, as the original caller and deployment, and a
mutation gets the operation ID `action/<invocationId>/<effect sequence>`.

Call `allocate_action_id` and then `start_action(id, call)`, keeping the ID when acceptance is uncertain: one ID starts
at most one invocation, and repeating the same request attaches to it. An action gets 30 seconds, 32 MiB of heap, 256
effects, one pending at a time, and 1 MiB inputs. Cancellation, failure or a lost backend can follow a committed
mutation; earlier effects are never rolled back, and actions are never retried automatically.

**Variables and secrets.** `ctx.env` holds the deployment's `chunk.toml` variables: its `[vars]`, with the
`[env.<name>.vars]` that `ActionEffects::with_vars` selects applied over them. Queries, mutations and hooks see those
alone. Actions and commands also see the environment's secrets, which `Backend::set_secrets` replaces at runtime: each
invocation keeps the secrets it started with, and later ones read the new set. A secret's value enters the action's
instance only when the action reads that name. Secrets live in memory only, and `server::Config` installs them before
the backend starts, so a restored job reads them too. Action errors, and the logs of actions and of every query and
mutation, are redacted when they contain a value of a secret any invocation still holds, raw or JSON-escaped once or
twice.

**HTTP.** `ctx.fetch({url, method, headers, body})` reaches any public HTTP(S) URL through one client shared by the
environment. It refuses loopback, private, CGNAT, link-local, cloud metadata (Azure's WireServer included),
unique-local, multicast and reserved addresses, and IPv6 addresses embedding any of those IPv4 ones, after DNS
resolution, and follows up to ten redirects itself, checking each; a redirect to another origin drops `Authorization`
and `Cookie`. Proxies, retries, decompression and cookies are off; bodies are UTF-8 text up to 64 KiB out and 128 KiB
back, with 32 request headers of up to 8 KiB in total and 64 response headers of up to 32 KiB, and a fetch has ten
seconds. Each action has one fetch in flight. An outcome is `completed`, `rejected` (never sent) or `unknown` (sent,
result lost), with a stable `effectId`. Error messages never include URLs or bodies.

## Scheduled jobs

A mutation can call `ctx.scheduler.runAt(time, action, args)`, `cancel(jobId)` and
`retry(jobId, time, {acknowledgePossibleEffects: true})`; the job commits with the mutation's writes, under its caller.
The backend's timer starts due jobs, using up to a quarter of the live-action budget. A job is `pending`, `running`,
`succeeded` (with a result up to 64 KiB), `failed`, `cancelled` or `unknown`: a job interrupted by cancellation, a
deadline or a restart is `unknown`, is never restarted automatically, and needs an explicit `retry` that acknowledges
possible earlier effects. Its attempts run as `job/<jobId>/attempt/<n>`. The queue holds the jobs budget's bytes and one
job per 2 KiB of it, at most 20,000 (`chunk_store::JobLimits`), with up to 16 intents per mutation and times at most 366
days ahead; a full queue fails the whole mutation. Finished jobs are kept until 24 hours after their last change.

The timer only runs while the process does. To wake a suspended host, read `Backend::wake_handoff()`, which holds the
earliest due time under a generation, install that alarm durably outside the process, and then call
`acknowledge_wake(generation, due_at)`; a changed generation rejects the acknowledgement, so read again. Core does this
with management's `SetWakeAlarm`.

## Commands and hooks

Core runs a player's commands and the project's hooks through the Rust API; the backend serves no transport of its own.
`command_catalog` lists the commands an app's scope declares and those the player may run, `command_suggestions` runs a
command's suggestion query, and `start_command` starts a command under an ID from `allocate_action_id`, rechecking
permission and parsing input against the declared command. Commands run like actions, one platform effect (a message,
player move or session method call) at a time, which the returned `CommandEffects` hands to core to perform. A retry
under the same ID joins the running command and never replays it.

## WebAssembly guests

A deployment's `module` is a [chunk-wasm](../chunk-wasm/README.md) module, which [chunk-build](../chunk-build/README.md)
compiles from the project's TypeScript with scriptc. Its JSON form leaves the module out; releases keep it in
`backend.wasm` and the store in its own column. The module compiles once, when the deployment installs, and each call
gets a fresh instance with the call's deadline, a memory limit of 32 MiB of heap plus scriptc's 16 MiB shadow stack, and
the size, read, write, effect and log limits in `engine::transaction`. The guest's top-level code ran once, in the
build, so a call starts from the state it left. A module that still exports an initializer runs it at the start of every
call, in the environment a build gives it: the clock at zero, no op but `log`, within the call's log limits, and no
randomness. The invocation's clock, seed and capabilities apply once the function starts.

The guest invokes the export a function's contract names, with its JSON arguments, and reaches the backend through
`chunk.call(op, request)`. Each request and reply is one JSON value. A refused op replies with the error body
`{"name": "Error" | "RangeError" | "TypeError" | "SyntaxError", "message": "…"}`, which the guest throws.

| Op           | Serves             | Request                                                                                                             | Reply                                  |
| ------------ | ------------------ | ------------------------------------------------------------------------------------------------------------------- | -------------------------------------- |
| `read`       | queries, mutations | `{"kind":"get",table,id}`, `scan` with `table,start,end`, or `index` with `query`                                   | the document or `null`; `[[id, doc]]`  |
| `write`      | mutations          | `{"kind":"put",key:{table,id},value}` or `{"kind":"delete",key:{table,id}}`                                         | `null`                                 |
| `schedule`   | mutations          | `{"kind":"run_at",at,function,arguments}`, `cancel` with `id`, or `retry` with `id,at,acknowledge_possible_effects` | the job ID for `run_at`, else `null`   |
| `caller`     | all                | `null`                                                                                                              | the caller                             |
| `env`        | all                | `null`                                                                                                              | the variables, as `ctx.env` holds them |
| `secrets`    | all                | `null`                                                                                                              | the secrets' names                     |
| `secret`     | all                | `{name}`                                                                                                            | the secret's value or `null`           |
| `invocation` | all                | `null`                                                                                                              | the action's `invocationId` or `null`  |
| `log`        | all                | `{level,message}`, `level` one of `debug`, `info`, `log`, `warn`, `error`                                           | `null`                                 |
| `query`      | actions            | `{function,arguments}`                                                                                              | the query's result                     |
| `mutation`   | actions            | `{function,arguments}`                                                                                              | the mutation's result                  |
| `fetch`      | actions            | `{url,method,headers,body}`                                                                                         | the fetch's outcome                    |
| `sleep`      | actions            | `{milliseconds}`                                                                                                    | `null`                                 |
| `platform`   | actions            | a command's effect, or an action's move                                                                             | the effect's result                    |

Reading the caller makes a query's result per caller. Only actions and commands see secrets; elsewhere `secrets` is `[]`
and `secret` is `null`. An op another kind of function doesn't serve is refused. The guest blocks on each op, so an
action has one effect pending at a time.

Time and randomness come through WASI. The realtime clock is the invocation's timestamp, and reading it makes a query's
result change with every commit. The monotonic clock, which scriptc's runtime reads as it starts, stays at zero.
`random_get` draws from the invocation's seed, and fails the call during top-level code. What the guest writes to stdout
and stderr is logged like `log` at `info` and `error`, within the same limits, and dropped past them.

## Function runners

With `Executor::Remote { endpoint, credential }`, modules run on a [chunk-runner](../chunk-runner/README.md) and the
backend keeps everything else. Each call is an invocation on one shared `chunk.runner.v1` stream. The runner forwards
every `chunk.call` op back, and the backend serves it with the same host code an in-process call uses, against the
call's snapshot: it records reads and writes itself, keeps logs within their limits, and performs effects under its own
policy. The runner draws randomness from the invocation's seed, answers the clock from its timestamp, and reports stdout
and stderr writes, that initialization finished, and that the function read the clock.

Deploying uploads and compiles the module on the runner, so one that doesn't compile fails the deploy; retained
deployments load on first use after a restart. A runner that lost a module asks for it again. The upload takes at most a
minute, and a query or mutation doesn't count it toward its deadline, as an in-process compile happens at deploy; an
action or hook keeps its original deadline, uploads included. The backend enforces each deadline itself and cancels the
runner's instance when a call is dropped. If the stream breaks, the backend reconnects and invokes again with the same
inputs. Calls are deterministic in their inputs and replies, so it answers the ops it already served with the replies it
gave, after checking each op and request match their SHA-256, and serves only new ones: nothing is read, written, logged
or performed twice. It accepts an outcome only after serving every event the invocation sent, in order and on that
stream; anything else fails the call.

Attempts to open a stream share one backoff per runner, starting at 10 ms and doubling to 1 s, whether the attempt
failed or its stream closed again; concurrent calls wait on it together, within their deadlines. A stream that completed
an invocation or stayed open for 5 s resets it once it closes.

Neither side lets the other grow its memory. The backend keeps each call's replies for that replay, within the
function's 32 MiB heap limit: every record counts its own size, its digest included, room for the largest reply is
reserved before an op is served, so an effect never runs unless it can be replayed, and a call past the limit fails as
out of memory. A runner may have one `Call` outstanding per invocation, and a few notices (start, clock read, output)
before it, each within the message limit; more, or a second `Call` before the reply, breaks the protocol and closes the
stream, so the backend reconnects and invokes again. The same goes for a runner that stops reading: the backend queues
at most 16,384 requests or 64 MiB for it, then closes the stream and drops the queue. Opening a stream, from connecting
to the runner's response headers, takes at most 10 s and stops when its caller gives up, closing whatever it opened. A
caller that stops waiting for a module's load leaves the waiters, and the next one sends the load again.

## System tables

`Backend::system` returns a `System` for core's own state, such as [control](../chunk-control/README.md)'s.
`System::open` installs `chunk_`-prefixed tables and `System::commit` writes to them in one durable commit, ahead of
queued app commits. Apps can't read or write them. `System::lock_scope` holds a scope of system rows exclusively.

## Testing

`cargo test -p chunk-backend -p chunk-store`. Tests compile their JavaScript deployments with
`chunk_build::compile_script`, which installs scriptc on first use and caches each module by its source. With
`CHUNK_TEST_FUNCTION_RUNNER=1`, every test backend runs its modules on one function runner the test process starts. The
`bench-support` feature exposes phase timings for [`chunk-bench`](../chunk-bench/README.md).
