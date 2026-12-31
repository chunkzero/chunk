# chunk-environment

The environment process. It runs an environment's core: the [backend](../chunk-backend/README.md) and
[control](../chunk-control/README.md), with the `chunk.sync.v1` `Core` service. `chunk dev` embeds the same `Core` type
beside a [gateway](../chunk-proxy/README.md); this crate's `chunk-environment` binary runs core on the machine that
[management](../../packages/management/README.md) provides, where the install's gateways reach it.

## Configuration

| Variable                              | Default                         | Meaning                                                                                          |
| ------------------------------------- | ------------------------------- | ------------------------------------------------------------------------------------------------ |
| `CHUNK_ENVIRONMENT_ID`                | required                        | The environment's ID; `CHUNK_ENVIRONMENT` is accepted too.                                       |
| `CHUNK_STATE`                         | required (`/data` in the image) | Core's directory: the store, unpacked releases, control's files and `control.json`.              |
| `CHUNK_MANAGEMENT_URL`                | required                        | The management service that deploys this environment.                                            |
| `CHUNK_ENVIRONMENT_TOKEN`             | required                        | The environment's bearer token for management.                                                   |
| `CHUNK_SUSPEND_AFTER_SECONDS`         | unset                           | Seconds idle, at least 1, before core reports that it may be suspended. Never if unset.          |
| `CHUNK_CONTROL_BIND`                  | `127.0.0.1:25567`               | Core's loopback listener, for `chunk players` / `chunk nodes`.                                   |
| `CHUNK_CORE_BIND`                     | unset                           | Core's listener for gateways and other machines. It drops peers that aren't loopback or private. |
| `CHUNK_PRIVATE_ADDRESS`               | see below                       | This machine's private address, where other machines reach core and its JVMs serve players.      |
| `CHUNK_FUNCTION_RUNNER`               | unset                           | A function runner's endpoint for backend functions; unset runs them in process.                  |
| `CHUNK_FUNCTION_RUNNER_CREDENTIAL`    | required with a function runner | The credential the runner's key signed for this environment.                                     |
| `CHUNK_REPLICATION_BUCKET`            | unset                           | An S3-compatible bucket core replicates its store to. Unset turns replication off.               |
| `CHUNK_REPLICATION_ACCESS_KEY_ID`     | required with a bucket          | The bucket's credentials.                                                                        |
| `CHUNK_REPLICATION_SECRET_ACCESS_KEY` | required with a bucket          | The secret for the access key.                                                                   |
| `CHUNK_REPLICATION_REGION`            | `us-east-1`                     | The bucket's region.                                                                             |
| `CHUNK_REPLICATION_ENDPOINT`          | AWS                             | The endpoint URL, for other S3-compatible stores; an `http://` URL allows plain HTTP.            |
| `CHUNK_REPLICATION_PREFIX`            | unset                           | A key prefix within the bucket.                                                                  |
| `CHUNK_MEMORY_MIB`                    | `512`                           | The memory core's backend budgets share; the machine's or cgroup's applies when lower.           |
| `CHUNK_DISK_MIB`                      | `8192`                          | Core's disk quota for `CHUNK_STATE`.                                                             |
| `CHUNK_UPLOAD_KIB_PER_SECOND`         | `4096`                          | How fast the log uploads to the bucket.                                                          |
| `RUST_LOG`                            | `info`                          | The log filter.                                                                                  |

chunk sends credentials between machines in the clear, so `CHUNK_CORE_BIND` and a
[function runner](../chunk-runner/README.md) belong on a private, encrypted network, such as WireGuard; prefer that
network's address to an unspecified one.

With replication on, every write transaction is uploaded to the bucket in batches, with periodic snapshots. A core that
starts without a local store restores the latest state from the bucket under a new epoch, and an older core writing to
the same prefix is fenced and stops. Failed uploads are logged and retried; commits keep succeeding locally meanwhile,
until the log waiting for upload outgrows its lag limit (256 MiB, or a sixteenth of `CHUNK_DISK_MIB`), after which
mutations are refused as overloaded until uploads catch up. `CHUNK_UPLOAD_KIB_PER_SECOND` paces uploads beyond a
one-second burst; flushes on suspend and shutdown aren't paced. Storage errors name the operation, key, HTTP status and
S3 error code, never the response body, which can echo the signed request. On shutdown, core flushes the log and exits
non-zero if that final flush fails, so a clean exit means the bucket holds every commit.

`CHUNK_DISK_MIB` splits the state directory: a third for the backend's database, which a snapshot upload copies once
more beside it, and a quarter for releases, assets and control's files. A commit that would grow the database past its
share fails that mutation as overloaded and changes nothing. Core refuses to download a release whose archive and
install, counted as twice the archive's size, or asset blobs that would take its files past their share, and the
deployment fails. Remote runners' AOT caches don't count against that check: core skips recording a cache that would
take its files past their share, and a release never waits on one.

## Under management

With `CHUNK_MANAGEMENT_URL`, core attaches to management (`EnvironmentService.Attach`) and serves the deployment its
desired state names. Before it opens its store, core reads the first desired state from an attach that takes no lease:
when it grants a log store, core replicates there instead of to the `CHUNK_REPLICATION_*` bucket, restoring an empty
store from it, and then attaches as core with the epoch it serves. Every later desired state renews the log store's
credentials in place: those of that first attach, kept open while core restores and starts, then those of the core
attach, and after it ends, those of another attach that takes no lease, until the final flush. A log store moved
elsewhere takes effect only when core starts again. Core waits for management before opening its store, and exits
non-zero if stopped before management answered. It downloads each release archive, unpacks it under
`$CHUNK_STATE/releases/`, and verifies it with the same checks as `chunk build`. It checks the asset revision the
deployment pins against the worlds and packs the release declares, and downloads each blob that JVMs read and
`$CHUNK_STATE/assets/` lacks, four at a time, verified against its digest, then writes the revision there; packs reach
players' clients from management, never through core. Once no deployment resident in the backend, nor the one loading,
pins a revision, core removes it and the blobs no kept revision holds. A status report lists those resident deployments
and the one loading, which management keeps the asset revisions of, only when it read them; otherwise it says so, and
management keeps the assets of every deployment. Only then does it make the deployment the backend's and control's
current release, and report it `ACTIVE`. A deployment it rejects is reported `FAILED`, and the previous deployment keeps
serving. From the first active deployment on, core's reports say it serves, and management lists core's endpoint in the
gateways' routes while they do. Core retires the versions it no longer needs, stopping their JVMs first, and removes
their unpacked releases. JVMs run on machines core asks management for (`EnsureCapacity`), each running
[`chunk-jvm`](../chunk-jvm/README.md). A core that management fences stops.

A core that starts on the store of the one before takes back its JVMs and players, which keep trying to reach it. It
asks management which JVM machines still run (`ListCapacity`), and at once ends the sessions of those that don't, so no
login waits for a JVM that is gone. Until its first deployment decision it sends no report that would take it out of the
gateways' routes.

Core reports its status about every 15 seconds, and at once when whether it serves or may be suspended changes. Under
management, `CHUNK_PRIVATE_ADDRESS` defaults to the local address of this machine's route towards management, which must
be private; JVM machines reach core there.

With `CHUNK_SUSPEND_AFTER_SECONDS`, core reports `ready_to_suspend` once nothing has been active for that long: no
action, hook, command or job in the backend, no gateway holding connections (server-list pings and logins in progress
included), no open claim or launching JVM in control, and no deployment loading. Replication must also have flushed, no
job may be due within the grace period, and the backend's next due job must be handed to management as a wake alarm
(`SetWakeAlarm`). Queries, mutations and operator calls don't count as activity. Any activity starts the grace period
over.

## Without management

Use `chunk dev` to run a whole project on one machine.

SIGTERM or SIGINT stops control and its JVMs, then the backend. SIGUSR1 stops core for a replacement: it takes no new
work, flushes and exits, but leaves its JVMs running and their sessions as they are.

## Container image

Each release publishes `ghcr.io/chunkzero/chunk-environment:<version>`; `just image` builds
`localhost/chunk-environment:<workspace version>` from `Dockerfile` with Podman or Docker. The image runs as a non-root
user, sets `CHUNK_STATE=/data` on a volume, and exposes core's port as management binds it, 7070. Its default command is
`chunk-environment`, which management starts for core machines; see [`deploy/compose`](../../deploy/compose/README.md).
With `/usr/local/bin/chunk-runner` as the command, the same image runs a [function runner](../chunk-runner/README.md) on
port 25570.

## Testing

`cargo test -p chunk-environment` runs the crate's tests. `just jvm-e2e` checks a managed core that launches its JVM in
the `chunk-jvm` image; see [`chunk-jvm`](../chunk-jvm/README.md#testing).
