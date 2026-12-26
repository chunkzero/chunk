# chunk-wasm

A WebAssembly runtime for backend functions compiled from TypeScript, built on wasmtime with Cranelift. Each call runs
in a fresh instance with its own memory, deadline and host. The guest's host calls block like ordinary function calls,
while wasmtime parks the call's fiber until the host's Rust future resolves. This crate is a tenant isolation boundary:
a guest can reach only the imports below.

## API

`Runtime::new(&Config)` builds one engine and starts its epoch ticker thread. `Runtime::load(wasm)` compiles a module
and checks it against the ABI, returning a `Module`. A module with the same SHA-256 is shared while any handle to it is
alive. Compiling a 1 MB module takes hundreds of milliseconds, so load off the async executor.

`Module::call(host, function, args, deadline)` instantiates the module and runs its `_initialize` and `chunk_init`
exports, if any, then calls `Host::started`, so the embedder can serve initialization differently from the call. It then
dispatches `function` with JSON `args` and returns the guest's JSON result. `Module::describe(host, deadline)` runs
`chunk_describe` the same way, without inputs, for builds that read what a module declares. Calls need a Tokio runtime
with time enabled. A call fails with a `CallError` that says why: `Deadline`, `OutOfMemory`, `Trap`, `Abi` (the guest
broke the protocol), `MessageTooLarge`, `Host` (the embedder returned `HostError::Fatal` or refused `random`),
`Instantiate` (for example, the pool is full) or `Failed` (the guest reported an error body). The instance is always
dropped after the call, so a failure never affects later calls. Dropping the call future cancels it.

`Runtime::snapshot(wasm, host, time)`, behind the `snapshot` feature, runs a module's `_initialize` and `chunk_init`
once and returns a module that starts in the state they leave, using
[Wizer](https://github.com/bytecodealliance/wasmtime/tree/main/crates/wizer): the same code without those exports, with
its memory and globals as they were. chunk-build ships that module, so calls skip initialization. A snapshot is an
ordinary module that loads like any other, and each call still gets memory of its own, mapped copy-on-write from the
compiled module where the platform allows it.

The embedder implements `Host` for each call: `call(op, request)` serves `chunk.call`; `log` receives stdout and stderr;
`time` and `random` answer the WASI clock and random functions, so mutations can be deterministic; `random` may refuse,
which fails the call with `Host`. `call` receives the largest reply the call accepts and must refuse to build a bigger
one. Its future is polled on the call's fiber stack, so it must not block, and deep or heavy work belongs on a spawned
task that it awaits. A busy guest yields to the executor at each epoch tick; `preempt` may return a future to await
instead, so the embedder can make it wait its turn.

## Limits

- **Deadline.** Each call has a deadline. An engine-wide ticker advances the epoch every `epoch_tick` (10 ms by
  default). At each tick a running guest checks the deadline: it traps if the deadline has passed and otherwise yields
  to the executor, so busy guests share a thread fairly. An epoch never wakes a parked fiber, so every `chunk.call`
  future is also raced against the deadline. The deadline is checked before the host is invoked, after its future
  resolves and before a result is accepted, so a call that finishes late still fails with `Deadline`.
- **Messages.** `max_message_bytes` (16 MiB by default) bounds the call's function name and arguments, and each host
  reply, request and guest output. Host replies live outside linear memory, so the limit is passed to `Host::call`, and
  a longer reply or request fails the call with `MessageTooLarge` before it is retained.
- **Memory and tables.** A `ResourceLimiter` traps any growth beyond `max_memory` (64 MiB by default) or
  `max_table_elements`. It also caps each instance at one memory and `max_tables` tables. Instantiating a module whose
  initial memory is over the limit fails the same way.
- **Stacks.** `max_wasm_stack` bounds native wasm frames. Each call's fiber stack is `async_stack_size` bytes, and host
  futures are polled on it too. A guest language's own stack, such as scriptc's 16 MiB shadow stack, lives in linear
  memory and counts toward `max_memory`.

## Guest ABI

A guest is a core wasm module that may also be a WASI preview 1 reactor. Scalars that guests return are `f64` because
scriptc lowers TypeScript `number` to `f64`; they always hold non-negative integers below 2^32, apart from the sign used
for error replies. Pointers and lengths are `i32` values read as unsigned. Strings are UTF-8, and arguments, results and
host requests are JSON by convention; the runtime moves bytes and parses none of them.

### Exports

| Export           | Type          | Meaning                                                                                                                                    |
| ---------------- | ------------- | ------------------------------------------------------------------------------------------------------------------------------------------ |
| `memory`         | 32-bit memory | The memory every pointer refers to.                                                                                                        |
| `_initialize`    | `() -> ()`    | Optional. Runs once per instance before `chunk_invoke`.                                                                                    |
| `chunk_init`     | `() -> ()`    | Optional. Runs once per instance after `_initialize`, before the call's inputs are queued; it may call the host but must read every reply. |
| `chunk_invoke`   | `() -> f64`   | Runs one function. Returns `0` on success, `1` on failure.                                                                                 |
| `chunk_describe` | `() -> f64`   | Optional. Reports what the module declares through `chunk.output`, with the same statuses; only builds call it.                            |

The guest needs no allocator export. The host never writes into guest memory except into a buffer the guest has just
offered.

### Imports from `chunk`

| Import   | Type                                              | Meaning                                                       |
| -------- | ------------------------------------------------- | ------------------------------------------------------------- |
| `read`   | `(out, out_cap) -> f64`                           | Takes the oldest pending message.                             |
| `call`   | `(op, op_len, req, req_len, out, out_cap) -> f64` | Calls host operation `op` with request bytes; blocks.         |
| `output` | `(ptr, len) -> f64`                               | Sets the function's result, or its error body. Returns `len`. |
| `panic`  | `(ptr, len) -> ()`                                | Traps the call with this UTF-8 message.                       |

The host keeps a queue of pending messages per call. Messages reach the guest through a buffer the guest offers (`out`,
`out_cap`):

- **Input.** When `chunk_invoke` starts, the queue holds two messages: the function name, then the JSON arguments. The
  guest reads both with `chunk.read`, in that order.
- **`chunk.read`** returns the length `n` of the oldest message. If `n <= out_cap`, the message is copied to `out` and
  removed from the queue. Otherwise nothing is copied, and the guest calls `read` again with a buffer of at least `n`
  bytes. Reading from an empty queue traps.
- **`chunk.call`** parks the guest until the host replies. A result `r >= 0` is a reply of `r` bytes. A result `r < 0`
  is an error reply of `-r - 1` bytes, whose body comes from the host's `HostError::Reject`. A reply that fits `out_cap`
  is written to `out`. A larger one is queued, and the guest takes it with `chunk.read`. Calling while any message is
  unread traps, so the host holds at most one undelivered reply.
- **Result.** Before returning, the guest calls `chunk.output` with its JSON result (status `0`) or error body (status
  `1`). A success without `output` is an ABI error. A later `output` replaces an earlier one.

A guest typically keeps one reusable buffer, for example 64 KiB, and grows it only for oversized messages. In scriptc, a
callback declared as `(request: string, response: Uint8Array): number` lowers to exactly this pointer, length and `f64`
shape. Modules that chunk-build compiles with scriptc run their top-level code in `chunk_init`, which the build
snapshots away, and report a trap or an uncaught exception through `panic`, which fails the call with `Trap`.
AssemblyScript can declare the same imports with `@external("chunk", "call")`.

### WASI preview 1

Only imports under `chunk` and `wasi_snapshot_preview1` link. Within preview 1:

| Function                          | Behavior                                                                                           |
| --------------------------------- | -------------------------------------------------------------------------------------------------- |
| `fd_write`                        | fds 1–2 go to `Host::log`: 1 MiB (short write), 1024 iovecs.                                       |
| `fd_fdstat_get`                   | fds 0–2 are character devices; other fds are `EBADF`.                                              |
| `fd_prestat_get`                  | `EBADF`: there are no preopened directories.                                                       |
| `clock_time_get`, `clock_res_get` | Realtime and monotonic come from `Host::time`; other clocks are `EINVAL`.                          |
| `random_get`                      | Filled by `Host::random`, at most 64 KiB per call; larger gets `EINVAL`. A refusal traps the call. |
| `args_*`, `environ_*`             | Empty.                                                                                             |
| `proc_exit`                       | Traps the call.                                                                                    |
| `sched_yield`                     | Returns success.                                                                                   |
| anything else returning an errno  | `ENOSYS`, including every path, socket, `fd_read` and `poll_oneoff` call.                          |
