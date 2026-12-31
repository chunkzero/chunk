# @chunkzero/management

The self-hosted control plane. Management stores projects, environments and release archives, deploys releases, and
reconciles each environment's machines through a provider. It serves the `chunk.management.v1` API
([`proto/chunk/management/v1`](../../proto/chunk/management/v1)) and the [dashboard](../dashboard) on Bun, backed by
Postgres, and applies the migrations in `migrations/` on start. It ships a Docker/Podman provider;
[`deploy/compose`](../../deploy/compose/README.md) runs it with Postgres and a
[gateway](../../crates/chunk-proxy/README.md) on one host.

## Running

```sh
DATABASE_URL=postgres://user:password@localhost:5432/chunk \
CHUNK_SECRET_KEY=$(head -c 32 /dev/urandom | base64) \
CHUNK_OPERATOR_TOKEN=chunk_$(head -c 32 /dev/urandom | base64 | tr -d '/+=') \
bun src/main.ts
```

Each release publishes the `ghcr.io/chunkzero/chunk-management:<version>` image, dashboard included;
`just management-image` builds `localhost/chunk-management:<workspace version>`.

| Variable                               | Default                       | Meaning                                                                                                  |
| -------------------------------------- | ----------------------------- | -------------------------------------------------------------------------------------------------------- |
| `DATABASE_URL`                         | required                      | The Postgres connection URL.                                                                             |
| `CHUNK_SECRET_KEY`                     | required                      | 32 random bytes, base64. Encrypts stored secrets and signs upload URLs; keep it for the database's life. |
| `CHUNK_OPERATOR_TOKEN`                 | unset                         | An API token for the operator, at least 32 characters, recorded on start.                                |
| `CHUNK_PUBLIC_URL`                     | `http://localhost:$PORT`      | How clients reach this service; used in upload and login URLs.                                           |
| `HOST` / `PORT`                        | `0.0.0.0` / `8080`            | The listen address.                                                                                      |
| `CHUNK_DATA_DIR`                       | `data`                        | Release archives and asset blobs are stored under `releases/` here, unless a release bucket is set.      |
| `CHUNK_DASHBOARD_DIR`                  | unset                         | The dashboard's build (`pnpm build:dashboard` writes `packages/dashboard/dist`), served at `/`.          |
| `CHUNK_MAX_RELEASE_EXPANDED_BYTES`     | `8589934592`                  | How far a release archive may expand while it is verified.                                               |
| `CHUNK_MAX_RELEASE_ENTRIES`            | `100000`                      | How many entries a release archive may hold.                                                             |
| `CHUNK_BACKUP_DIR`                     | unset                         | Where database backups (`*.dump`) appear; see [Backups](#backups).                                       |
| `CHUNK_GATEWAY_DOMAIN`                 | unset                         | New environments get the hostname `env-<24 hex digits>.<domain>`; point `*.<domain>` at the gateways.    |
| `CHUNK_GATEWAY_PORT`                   | `25565`                       | The gateways' player port, used in custom domains' SRV records and environments' join addresses.         |
| `CHUNK_GATEWAY_TOKEN`                  | unset                         | The token gateways call `GatewayService` with, at least 32 characters, recorded on start.                |
| `CHUNK_ENVIRONMENT_IMAGE`              | unset                         | The image cells and function runners run. Unset, no machines run and nothing can be deployed.            |
| `CHUNK_JVM_IMAGE`                      | unset                         | The JVM runner image, containing `{java}`, which is replaced by the release's Java version.              |
| `DOCKER_HOST`                          | `unix:///var/run/docker.sock` | The Docker or Podman API socket machines run on; only `unix://` works.                                   |
| `CHUNK_MACHINE_NETWORK`                | `chunk`                       | The container network machines join; created when missing.                                               |
| `CHUNK_MACHINE_MANAGEMENT_URL`         | `$CHUNK_PUBLIC_URL`           | How machines reach this service, including release downloads.                                            |
| `CHUNK_CELL_MEMORY_MIB`                | `4096`                        | Memory for each cell; its awake cores' limits share all but 256 MiB. One CPU per 2 GiB, at least one.    |
| `CHUNK_CELL_DISK_MIB`                  | `32768`                       | What each cell's cores' state directories may take; past 90%, sleepers' local stores are evicted.        |
| `CHUNK_CORE_MEMORY_MIB`                | `512`                         | Each environment's core's memory limit; at most a cell's memory less 256 MiB.                            |
| `CHUNK_CORE_DISK_MIB`                  | `8192`                        | What each core's state directory may take: a third for its database, a quarter for releases and assets.  |
| `CHUNK_CELLS_MAX`                      | `1` with Docker               | How many active cells the reconciler keeps; unbounded with an install's own provider.                    |
| `CHUNK_CELL_HEADROOM_PERCENT`          | `10`                          | Free memory kept on active cells beyond one core's limit, as a share of their memory.                    |
| `CHUNK_CELL_DRAIN_SECONDS`             | `3600`                        | How long a draining cell's awake cores may stay before they are restarted on another cell.               |
| `CHUNK_CORE_PORT`                      | `7070`                        | The first slot port on each cell; each core listens at its own port from there.                          |
| `CHUNK_MACHINE_SUSPEND_AFTER_SECONDS`  | unset                         | Seconds idle before an environment sleeps; it wakes when a player logs in. Never if unset.               |
| `CHUNK_RECONCILE_CONCURRENCY`          | `8`                           | How many environments the reconciler works on at once.                                                   |
| `CHUNK_PROVIDER_START_TIMEOUT_SECONDS` | `120`                         | How long the reconciler waits for a machine's create or start.                                           |
| `CHUNK_PROVIDER_TIMEOUT_SECONDS`       | `60`                          | How long it waits for every other provider call.                                                         |
| `CHUNK_CAPACITY_RETRY_SECONDS`         | `300`                         | How long a JVM request keeps retrying a provider with no room, or timing out, before it fails.           |
| `CHUNK_RELEASE_STORE_*`                | unset                         | A bucket for release archives; see [Release storage](#release-storage).                                  |
| `CHUNK_LOG_STORE_*`                    | unset                         | Log storage; see [Log storage](#log-storage).                                                            |

The machine and reconciler variables apply only when `CHUNK_ENVIRONMENT_IMAGE` is set.

## API

Clients call `POST $CHUNK_PUBLIC_URL/chunk.management.v1.<Service>/<Method>` with `Authorization: Bearer <token>`, over
the Connect protocol (`application/json` or `application/proto`) or gRPC-Web. Bun serves HTTP/1.1 only, so plain gRPC
clients don't work. `GET /healthz` answers `ok`, and `GET /certificates/check?domain=<hostname>` answers 200 when the
hostname belongs to an environment with HTTP routes, so an HTTPS proxy should obtain a certificate for it, and 404
otherwise.

| Service                                                                                                                 | Callers                                                              |
| ----------------------------------------------------------------------------------------------------------------------- | -------------------------------------------------------------------- |
| `ProjectService`, `DeploymentService`, `AssetService`, `SecretService`, `DomainService`, `LogService`, `MetricsService` | The operator's tokens                                                |
| `AuthService`                                                                                                           | The operator's tokens; `StartLogin` and `PollLogin` need none        |
| `EnvironmentService`                                                                                                    | Each environment's core, with the token management gives its machine |
| `GatewayService`                                                                                                        | Gateways, with `CHUNK_GATEWAY_TOKEN`                                 |
| `CellService`                                                                                                           | Each cell's `chunk-cell` agent, with the token management gives it   |
| `CellAdminService`, `MetricsService.ReadCellMetrics`                                                                    | The operator's tokens that reach every project                       |

The operator signs in to the dashboard with a token. More tokens, optionally limited to one project or given an expiry,
come from `AuthService.CreateToken`, or from a device-style login: `StartLogin` returns a URL whose `/login` page the
operator approves in the dashboard, and `PollLogin` then hands the new token to the client that started it.

## Releases

A release is uploaded in three steps. `DeploymentService.UploadRelease` declares its ID, SHA-256 and size and returns an
`upload` target: a `PUT` URL valid for an hour, with its headers. Management serves it under `/releases/upload/`, signed
with `CHUNK_SECRET_KEY`, or presigns it for the release bucket (see [Release storage](#release-storage)). When the
project already holds the release intact, it returns no `upload`. After the `PUT`, `CompleteReleaseUpload` verifies the
archive and marks the release `RELEASE_STATE_READY`: it matches the declared size and digest, it is a well-formed gzip
tar within the expansion and entry limits, and its `release.json` names the release and declares its apps, sessions and
machine profiles. Management doesn't check the backend contract; the environment decides whether it can serve a release
when it loads it.

`Deploy` makes a ready release and a ready asset revision an environment's desired deployment, which the environment's
core loads and reports as `DEPLOYMENT_STATE_ACTIVE` or `DEPLOYMENT_STATE_FAILED`. The revision must hold every world and
pack the release's `release.json` declares, or the call fails with `FAILED_PRECONDITION`; `Promote`, `Rollback` and
forks carry the revision along with the release. `Deploy`, `Promote`, `Rollback` and JVM capacity requests refuse a
release with `FAILED_PRECONDITION` when there is no JVM image for it: `CHUNK_JVM_IMAGE` is unset, or `release.json` has
no integer `java_version` from 1 to 1000. A release of only Blood apps names no Java and runs in the image for Java 25.

A deployment records who asked for it, by display name, and the commit its release was built from when `Deploy` gets a
`source`, which `Promote`, `Rollback` and forks carry on.

## Logs and metrics

`LogService.ReadLogs` reads an environment's stored log entries and can follow new ones, filtered by deployment, app,
start time or minimum severity. Management deletes entries older than 30 days.

`MetricsService` reads the history of what environments' cores report, and of what cell agents report about their
machines and cores (operators that reach every project only). Management keeps it in Postgres in 30-second steps for 6
hours and in 5-minute steps for 30 days.

## Assets

An asset revision is a canonical JSON manifest of a project's worlds, resource packs and files by SHA-256, which
`chunk build` writes beside a release; its ID is the SHA-256 of the manifest. `AssetService.UploadAssets` declares one
and returns an upload target for each blob the project doesn't hold yet, and `CompleteAssetUpload` verifies every blob's
size and SHA-256, and each pack's SHA-1, before marking the revision `ASSET_REVISION_STATE_READY`. Blobs are stored once
per project in the release store, under `<project>/blobs/<sha256>`. `SetAssetHead` moves the project's head, the
revision `chunk platform assets pull` fetches, only from the head the caller expects.

Environments fetch blobs at `GET /blobs/<sha256>` with their bearer token, and players' clients fetch resource packs at
`GET /packs/<pack token>/<sha256>` on `CHUNK_PUBLIC_URL`, each environment having a random pack token of its own. Both
serve only blobs of revisions the environment's deployments pin, packs only for the pack URL, streaming them from disk
or redirecting to a presigned URL of the release bucket.

Each `SetAssetHead` collects the project's unused revisions. A revision is kept while it is the head, one of the
project's 10 newest ready revisions, or declared by an upload within the last hour (as long as its upload URLs last). It
is also kept while a deployment of one of the project's environments pins it and is active or unfinished, one of the
environment's 10 newest (so a rollback to it works), superseded but newer than the environment's active deployment (core
may still activate it), or in the set of deployments resident in core's backend that the environment's latest accepted
status report listed. While that report didn't read the set, or none has been accepted since core's latest attach, every
deployment of the environment is kept. Core decides what stays resident, so no clock or setting of management's can lag
it. The rest are deleted, and with them every blob no remaining revision holds, from the database; their keys are
recorded in `asset_deletions` and the release store's objects are deleted in a second transaction that skips a key a new
upload has claimed again. A delete the store fails stays recorded and is retried by the next collection. A store delete
still running when management loses its lock, such as to a crash, can land after the same content is uploaded again,
which pushing the assets again repairs. A rollback to a deployment older than the 10 newest fails once its revision is
gone. Collection holds a per-project lock that uploads, deployments, activations and head moves share, so it never
deletes a blob a revision is being declared with or a revision a deployment or the head is pinning.

## Release storage

Release archives stay on management's disk under `CHUNK_DATA_DIR` unless `CHUNK_RELEASE_STORE_BUCKET` names an
S3-compatible bucket, such as AWS S3, MinIO or Cloudflare R2. Clients then upload to presigned URLs below
`<prefix>uploads/`, and machines download from presigned URLs below `<prefix>archives/`. A presigned URL can't bind an
upload to its digest, so `CompleteReleaseUpload` verifies the upload where it landed, then copies it to
`<prefix>archives/` through a second check of its size and digest, which refuses bytes replaced in between. Completing
reads the archive twice and writes it once, streaming. An upload that is never completed stays; a lifecycle rule can
expire `<prefix>uploads/`.

The connection settings fall back to the log store's, so one bucket can hold both; keep the two prefixes apart.

| Variable                                | Default                      | Meaning                                                                                     |
| --------------------------------------- | ---------------------------- | ------------------------------------------------------------------------------------------- |
| `CHUNK_RELEASE_STORE_BUCKET`            | unset                        | The S3-compatible bucket. Unset keeps archives on management's disk.                        |
| `CHUNK_RELEASE_STORE_ENDPOINT`          | the log store's              | The bucket's endpoint URL, as management and machines reach it; required without either.    |
| `CHUNK_RELEASE_STORE_PUBLIC_ENDPOINT`   | the endpoint                 | The endpoint clients upload to, when they reach the bucket at another address.              |
| `CHUNK_RELEASE_STORE_REGION`            | the log store's, `us-east-1` | The bucket's region.                                                                        |
| `CHUNK_RELEASE_STORE_PREFIX`            | `releases/`                  | The prefix uploads and archives go under.                                                   |
| `CHUNK_RELEASE_STORE_ACCESS_KEY_ID`     | the log store's              | Credentials that read, write and delete below the prefix; required without the log store's. |
| `CHUNK_RELEASE_STORE_SECRET_ACCESS_KEY` | the log store's              | The secret for the access key.                                                              |

## Backups

Management takes no backups itself. When something else writes database dumps to `CHUNK_BACKUP_DIR` as `*.dump`, as
[`deploy/compose`](../../deploy/compose/README.md#backups) does every night, management copies each to the release
store's bucket, or else the log store's, under `backups/<install ID>/`, checking every hour. Its credentials then need
to list, write and delete there. Copies older than 30 days are deleted when a newer one arrives.

## Machines

The reconciler runs environments' cores on cells: machines running `CHUNK_ENVIRONMENT_IMAGE`'s `chunk-cell` agent
([`chunk-cell`](../../crates/chunk-cell)), which dials `CellService` with its own token and runs one
[`chunk-environment`](../../crates/chunk-environment/README.md) process for each core management lists for it. Core asks
for JVM machines with `EnvironmentService.EnsureCapacity`, which run `CHUNK_JVM_IMAGE`
([`chunk-jvm`](../../crates/chunk-jvm/README.md)). Players reach every environment through the install's gateways, which
management doesn't run.

Every environment's core has the same limits (`CHUNK_CORE_MEMORY_MIB`, `CHUNK_CORE_DISK_MIB` and 4 MiB/s of log upload),
and no core is placed where the awake cores' memory would add up to more than the cell has. Changing a limit restarts
awake cores with it once management restarts, wherever they run. A core is placed when it wakes: on its home cell, which
holds its local store, when that has room; otherwise, with a log store to restore from, on the cell with the least room
that fits it; otherwise on a new cell, up to `CHUNK_CELLS_MAX`. Without a log store a core never leaves its cell. A
sleeping core takes no memory, and an awake one moves only when its cell's drain deadline passes. A core leaves a cell
only once its process there has exited, so it never runs twice, and a slot port stays taken while the cell reports a
process at it. Each core gets a slot on its cell, a port from `CHUNK_CORE_PORT` and a uid, its token, its limits, and
`CHUNK_MACHINE_SUSPEND_AFTER_SECONDS` as `CHUNK_SUSPEND_AFTER_SECONDS`. JVM machines never call management: they get
`CHUNK_CORE_ENDPOINT` (the cell's address and the core's port), `CHUNK_ENVIRONMENT_ID`, the `CHUNK_JVM_CREDENTIAL` core
minted for them, and the request's `CHUNK_RELEASE_ID`, `CHUNK_APP_ID` and `CHUNK_MACHINE_PROFILE`, which the JVM runner
checks core's launch against. Credentials are stored sealed and never returned. Traffic between machines is plaintext,
so they must share a private, encrypted network.

Cores run their backend functions on a [function runner](../../crates/chunk-runner/README.md): the environment image's
`chunk-runner` command. The reconciler asks the provider to make sure a runner is running beside each cell, and the
provider answers with the runner's private endpoint; it decides where runners live and how many cells share one. Core
gets it as `CHUNK_FUNCTION_RUNNER`, with `CHUNK_FUNCTION_RUNNER_CREDENTIAL`, which management derives for the
environment from the runner key. Management derives that key from `CHUNK_SECRET_KEY` and hands it to runners as
`CHUNK_RUNNER_KEY`, so changing the secret key changes it too. The Docker provider runs one runner for the install,
`chunk-runner-<install ID>` on the machine network, created when the first cell needs it, restarted by the engine,
recreated by the reconciler if it disappears or its image or environment changes, and kept while management runs; cores
reach it by name. It has 4 GiB of memory and no CPU limit, and the reconciler's sweep leaves it alone.

Every container and named volume the provider creates carries `chunk.install`, `chunk.environment`, `chunk.request` and
`chunk.workload` labels (the function runner only `chunk.install` and `chunk.workload`) (anonymous volumes an image
declares, such as the JVM runner's cache, go with their container), and the provider refuses to touch anything under a
name it uses that lacks this install's labels. A cell is one container,
`chunk-cell-<first 8 characters of the install ID>-<cell number>`, with a named volume for its cores' local stores, and
restarts with the engine. A JVM machine boots at most once: if it exits or disappears, its request fails and core asks
for new capacity. A released request never gets a running machine.

When core reports that it may be suspended, the reconciler suspends the environment's JVM machines (the Docker provider
pauses them) and takes core out of its cell's running set, so the agent stops it. An accepted `GatewayService.Wake` or a
due wake alarm starts core again as a new process. A core that starts with the epoch of the one before, on the same
store, takes over its capacity requests; once running, it keeps the JVMs whose machines still run and ends the sessions
of the others at once. A core restored from the log store has a new epoch, and management releases the JVM machines of
the one before.

Several management processes may share a database; the one holding the reconciler's advisory lock leads, and a new
leader fences the old one's writes. The leader works on up to `CHUNK_RECONCILE_CONCURRENCY` environments at once, one
operation per environment, and tears down released machines alongside those operations, so an environment going to sleep
never waits on its own releases. It gives up on a provider call after its timeout and observes the machines again on the
next pass.

**Scaling and draining.** Each pass the reconciler keeps the active cells' free memory at least one core's limit plus
`CHUNK_CELL_HEADROOM_PERCENT` of their memory, recording a new cell when it falls short, up to `CHUNK_CELLS_MAX` active
cells. Draining cells come on top until they are destroyed. A draining cell takes no new cores. With a log store its
sleeping cores leave it at once and wake cold elsewhere, its awake cores leave at their next sleep, and at its deadline,
`CHUNK_CELL_DRAIN_SECONDS` after the reconciler first sees it draining, the rest are stopped and started on another
cell. Once no environment is on it and its processes are gone, the cell and its volume are destroyed. A cell drains when
the operator asks (`CellAdminService.DrainCell`, or Drain on the dashboard's Machines page), when it is the emptiest of
several idle cells and the rest keep their headroom without it, and, with a provider that can't replace machines, when
it runs another image than `CHUNK_ENVIRONMENT_IMAGE`. Without a log store nothing can leave a cell: a draining cell
keeps its environments, which still wake there, and goes only once none is left, and an image change doesn't drain
cells.

**Changing the environment image.** With the Docker provider, or another with `replace`, management replaces each cell
that runs another image than `CHUNK_ENVIRONMENT_IMAGE` in place, with or without a log store. It pulls the image and
creates the new container before it stops the old one, then starts the new one under the same name, address and volume.
The old cores hand over: they stop without stopping their JVMs, and the new cores take those JVMs and the gateways'
players back over. Players stay connected and sessions keep running; calls to the backend and logins wait or fail until
the new core serves. Cells go one at a time, and the next only once the last one's agent has attached, so an image that
doesn't start affects one cell. A pass cut short is finished by the next one. The function runner is replaced before the
cells, the new one starting beside the old.

- Images are compared by the reference as configured, so pushing a new image to the same tag changes nothing.
- JVMs and gateways keep the image they run: JVMs take a changed `CHUNK_JVM_IMAGE` when they next start, and the
  operator replaces gateways.
- Docker keeps a container's address across the replacement from 29.0.4 on, or on a network created with an explicit
  subnet; Podman always does. Otherwise the cell gets a new address: management releases the JVMs that used the old one,
  and their players are disconnected.

**Versions.** The protocol between management, cores, gateways and JVMs carries no version. The rule is that each side
accepts the others one release older: update management first, then the environment image, then gateways and the JVM
image. A release that changes `chunk.sync.v1` or `chunk.management.v1` keeps accepting what the release before it sends,
and new fields have to work when absent.

**Disk.** When the state directories a cell's agent reports add up to more than 90% of `CHUNK_CELL_DISK_MIB`, the
reconciler takes sleeping cores off the cell, least recently stopped first, until they fit again; the agent deletes
their local stores, and their next wake restores from the log store. Without a log store nothing is evicted.

**Silent cells.** A cell whose agent hasn't reported for a minute isn't waited on: deleting an environment on it goes
ahead, and a draining one is destroyed with whatever it still runs.

**Providers.** The package exports `start(config, extensions)` from `src/index.ts`. An install can plug in its own
provider (`Provider` in `src/providers/provider.ts`, including `ensureRunner`, which places function runners, and the
optional `replace`, which swaps a machine for a new one under the same name with the same volumes), extra Connect
services and migrations, its own authentication, and its own log store credential issuer through `Extensions`, instead
of the Docker/Podman provider `src/main.ts` uses.

## Log storage

With `CHUNK_LOG_STORE_BUCKET` set, management hands each environment credentials for its own prefix,
`<prefix><environment ID>/`, in `Attach`: temporary ones from STS `AssumeRole` with an inline policy that allows only
that prefix, refreshed before they expire. This works with AWS S3 and MinIO. Core replicates its log there, restores it
from there when it starts without its volume, and picks up the fresh credentials each desired state carries. Deleting an
environment removes its prefix, with the environment's own credentials, once its machines are gone; an install's own
issuer removes it through `LogStoreIssuer.deleteEnvironment`. Deletion removes current objects only, so leave bucket
versioning off, or add a lifecycle rule that expires noncurrent versions.

Forks need log storage too. `ListSnapshots` and `ForkEnvironment` list the source's prefix with read-only credentials
from `LogStoreIssuer.readGrant`, and `Attach` hands a fork's core the same kind for the source's prefix until that core
first attaches, by which time the fork's own prefix holds a snapshot. Until then, deleting the source keeps its prefix.
A fork starts without a deployment: its core restores it, and its first attach names the newest deployment the restored
data holds, whose release management then deploys to the fork under the `FORK` trigger.

| Variable                             | Default                | Meaning                                                                                            |
| ------------------------------------ | ---------------------- | -------------------------------------------------------------------------------------------------- |
| `CHUNK_LOG_STORE_BUCKET`             | unset                  | The S3-compatible bucket. Unset turns log storage off.                                             |
| `CHUNK_LOG_STORE_ENDPOINT`           | required with a bucket | The bucket's endpoint URL.                                                                         |
| `CHUNK_LOG_STORE_REGION`             | `us-east-1`            | The bucket's region, also used to sign STS requests.                                               |
| `CHUNK_LOG_STORE_PREFIX`             | `environments/`        | The prefix environments' prefixes go under.                                                        |
| `CHUNK_LOG_STORE_ACCESS_KEY_ID`      | required with a bucket | The operator's credentials, used to request each environment's own.                                |
| `CHUNK_LOG_STORE_SECRET_ACCESS_KEY`  | required with a bucket | The secret for the access key.                                                                     |
| `CHUNK_LOG_STORE_ROLE_ARN`           | required with a bucket | The role STS issues environment credentials under; not needed with shared credentials.             |
| `CHUNK_LOG_STORE_STS_ENDPOINT`       | the endpoint           | The STS endpoint; MinIO serves it on the S3 endpoint, AWS at `https://sts.<region>.amazonaws.com`. |
| `CHUNK_LOG_STORE_CREDENTIAL_SECONDS` | `3600`                 | How long issued credentials last.                                                                  |
| `CHUNK_LOG_STORE_SHARED_CREDENTIALS` | unset                  | `1` hands every environment the operator's credentials instead.                                    |

Shared credentials trust every environment's code with every other environment's logs; use them only when all
environments run code you trust.

## Development

```sh
pnpm --filter @chunkzero/management generate   # regenerate src/gen from proto/ (needs buf from mise)
pnpm --filter @chunkzero/management db:generate  # write a migration for changes to src/schema.ts
pnpm --filter @chunkzero/management typecheck
podman run -d --rm --name chunk-test-postgres -e POSTGRES_PASSWORD=test -p 127.0.0.1:55432:5432 \
  docker.io/library/postgres:17
TEST_DATABASE_URL=postgres://postgres:test@127.0.0.1:55432/postgres pnpm --filter @chunkzero/management test
```

`src/schema.ts` defines the tables, and `migrations/` holds the drizzle-kit migrations generated from it; review each
generated migration before committing it. Tests that need Postgres skip when `TEST_DATABASE_URL` is unset; each test
file uses its own database. The provider tests use `DOCKER_HOST`, or rootless Podman's socket, and skip when neither
exists. The STS and S3 release store tests run against MinIO when `TEST_MINIO_URL` is set, for example
`podman run --rm -p 127.0.0.1:59000:9000 -e MINIO_ROOT_USER=chunkroot -e MINIO_ROOT_PASSWORD=chunkrootsecret cgr.dev/chainguard/minio server /data`
with `TEST_MINIO_URL=http://127.0.0.1:59000`. `just managed-smoke` runs the whole self-hosted path end to end.
