# Self-hosting with Compose

`compose.yaml` runs chunk on one Docker or Podman host: Postgres with daily [backups](#backups),
[management](../../packages/management/README.md) with its dashboard, and the
[gateway](../../crates/chunk-proxy/README.md) that players connect to, which serves every environment. Management starts
each environment's machines itself, through the engine's socket, on the `chunk` network the bundle declares.

## Security

- **The engine socket is root-equivalent.** Management can start any container with any mount: root on the host with
  rootful Docker, the Podman user's account with rootless Podman. Guard the operator token and `CHUNK_SECRET_KEY`
  accordingly.
- **One host, one tenant.** Every environment's machines share one engine and one network with Postgres and management.
  Only deploy code you trust.
- **Players' real addresses need a rootful engine**, which forwards the published IPv4 port with NAT. Rootless Podman
  forwards through `rootlessport`, so every player arrives from the bridge's address, and per-player limits and logs see
  only that. The player port is published on IPv4 only, since Docker's userland proxy hides IPv6 players the same way.

## Running

You need Linux with Docker and its Compose plugin, or Podman with `docker-compose` as its compose provider. For rootless
Podman, enable its socket: `systemctl --user enable --now podman.socket`. Then
[install the CLI](../../docs/distribution.md#install) on that machine and run:

```sh
chunk server install --domain chunk.example.com
```

Point `chunk.example.com` and `*.chunk.example.com` at the machine: the dashboard and API are served at the domain over
HTTPS, and environments get their hostnames below it, where their [HTTP routes](#http-routes) are served too. Without
`--domain`, only the machine itself can use the install, which is enough to try chunk.

The command writes `compose.yaml` and `.env`, with fresh secrets, to `~/.local/share/chunk/server` or `--directory`,
downloads the images of the CLI's own version, and starts everything. Keep `.env` for the life of the install:
`CHUNK_SECRET_KEY` encrypts stored secrets. [`.env.example`](.env.example) describes every setting. Change them there,
then run `docker compose up -d` in that directory. The `chunk` network has a fixed name, so one engine runs one install.

To manage the files yourself instead, copy this directory, fill in `.env` from `.env.example`, and run
`docker compose up -d`.

Every [release](https://github.com/chunkzero/chunk/releases), nightlies included, publishes its images for x64 and ARM
to `ghcr.io/chunkzero` under its version. To run a checkout instead, build them from the repository root with
`just image && just gateway-image && just management-image && just jvm-image`, then run its own CLI's
`chunk server install --image-registry localhost`.

Other management settings go in a `compose.override.yaml` next to `compose.yaml`, which Compose reads automatically. For
example, to let idle environments sleep until a player logs in:

```yaml
services:
  management:
    environment:
      CHUNK_MACHINE_SUSPEND_AFTER_SECONDS: "600"
```

An S3-compatible bucket for release archives (the `CHUNK_RELEASE_STORE_*` variables) and log storage (the
`CHUNK_LOG_STORE_*` variables) are added the same way.

## Upgrading

Update the CLI, then run:

```sh
chunk server upgrade
```

It downloads the new images, dumps the database to `before-<version>.dump` in the [backups](#backups), and replaces
management, which migrates the database. Management then replaces the [cell](#cells) and the function runner. Games keep
running on their JVMs, but their backends pause for a second or two. After management, the command starts the new
version's gateway beside the old one, on the same port. New players join through the new gateway. The old one keeps its
players until they next move between sessions, then sends their client to the new one, where they arrive in the session
they were moving to. After 12 hours it warns whoever is left and sends them over too, then exits.

`chunk server upgrade --now` moves everyone at once. A second upgrade while players are still on the old gateway needs
it, since only two gateways fit. If an upgrade fails partway, run it again: it continues where it stopped. Upgrades only
go forward, because the database can't be migrated back. Don't change `CHUNK_VERSION` by hand: `docker compose up -d`
would then replace the gateway and disconnect its players.

## Cells

Every environment's core runs as a process in one container, the cell, `chunk-cell-<install>-<number>`, which management
creates when an environment first wakes. Each core may use `CHUNK_CORE_MEMORY_MIB` (512 MiB), and the cores awake at
once share `CHUNK_CELL_MEMORY_MIB` less 256 MiB, so seven fit by default; a wake that doesn't fit waits until another
environment sleeps. Raise `CHUNK_CELL_MEMORY_MIB` in `.env` to run more environments at once. A sleeping environment's
core stops and takes no memory, but keeps its data on the cell's volume.

Two failures mean a project outgrew its core's limits. If a deployment never becomes active and the cell's log repeats
`stopping a core past its limit problem=Memory`, raise `CHUNK_CORE_MEMORY_MIB`. If it fails because "core's disk quota
for files" is too small, raise `CHUNK_CORE_DISK_MIB` (8 GiB): releases and assets get a quarter of it, and a replaced
release takes room until its players have left. `docker compose up -d` then restarts management, and every awake core
with the new limits.

Without log storage that volume is the only copy of every environment's data, and environments never leave the cell.
With log storage, a cell drained on the dashboard moves its environments to another one: sleeping ones at once, awake
ones at their next sleep, and the rest after an hour (`CHUNK_CELL_DRAIN_SECONDS`), by restarting them. Its local copies
also make room for themselves: when the cores' data passes 90% of `CHUNK_CELL_DISK_MIB` (32 GiB), the least recently
used sleepers' copies are dropped and restored from the bucket at their next wake.

The dashboard's Machines page shows the cell, its cores and its CPU, memory and disk over time, and can drain it.

## Reaching management

The dashboard is at `CHUNK_PUBLIC_URL`, `http://localhost:8080` by default; sign in with the operator token from `.env`.
The [`chunk` CLI](../../crates/chunk-cli/README.md) logs in through it. Scripts can call the `chunk.management.v1` API
over Connect JSON with the operator token as a bearer token.

To use chunk from another machine, management needs a public URL: the CLI uploads releases to it, and players download
resource packs from it. `chunk server install --domain` sets one up. To add one later, point it at the host, set these
in `.env`, and run `docker compose up -d`:

```sh
COMPOSE_PROFILES=gateway-a,https  # keep the gateway it names
CHUNK_DOMAIN=chunk.example.com
CHUNK_PUBLIC_URL=https://chunk.example.com
```

[Caddy](https://caddyserver.com) then serves management there, and obtains and renews the certificate. It needs ports 80
and 443, reachable from the internet, which rootless engines can't publish by default. To use your own reverse proxy
instead, set `CHUNK_PUBLIC_URL` to its URL and `CHUNK_MANAGEMENT_PUBLISH` to where the proxy reaches management.

## HTTP routes

With a domain set up, the [HTTP routes](../../crates/chunk-build/sdk/README.md#http) a project declares in
`server/http.ts` are public at `https://<environment hostname>/<path>`, for example
`https://env-<id>.chunk.example.com/webhooks/vote`. Caddy obtains the certificate at the first request, which takes a
few seconds, and only for hostnames of environments whose release has routes. Certificates are logged publicly, so
expect scanners to find those hostnames. For a custom domain, verify it as for players and point its A record at this
host beside the SRV record.

A request that matches a route wakes a sleeping environment and waits for up to a minute; others are refused without
waking it. Each environment answers up to 100 requests a second and 64 at once, and the rest get status 429. Neither
Caddy nor chunk logs requests' URLs, headers, bodies or addresses.

To use your own reverse proxy, attach it to the `chunk` network and send environments' hostnames, with the `Host` header
unchanged, to `http://player-port:25580`. If it obtains certificates on demand,
`http://management:8080/certificates/check?domain=<hostname>` answers 200 for the hostnames that should have one.

## Backups

The `backup` service dumps Postgres once a day to the `backups` volume and keeps 14 days. With a release or log bucket
configured, management copies each dump there under `backups/` and keeps it 30 days. Keep a copy of `.env` elsewhere
too: a dump's secrets can be read only with its `CHUNK_SECRET_KEY`.

**Dumps hold projects, deployments, logs and settings, not the games' own data.** Each environment's data is on the
cell's volume, and log storage is what copies it off the host, continuously. Release archives are on the `management`
volume unless a release bucket holds them. Without buckets, back up those volumes too.

To restore a dump into a running install:

```sh
docker compose exec backup ls /backups
docker compose stop management
docker compose exec backup pg_restore --clean --if-exists --single-transaction -d chunk /backups/chunk-2026-12-29.dump
docker compose start management
```

## Deploying

[Install the CLI](../../docs/distribution.md#install), at the version the install runs, then log in, create a project
and an environment, and deploy a project to it, here the [local example](../../examples/local/README.md) from the
repository root:

```sh
chunk auth login --url http://localhost:8080  # CHUNK_PUBLIC_URL
chunk projects create my-server
chunk environments create prod
chunk deploy examples/local --env prod
```

`chunk auth login` prints a link to the dashboard; open it, signed in with the operator token, and approve the login.
`chunk deploy` builds a release, uploads it unless management already holds it, deploys it and waits until it is active,
then prints the address players join at. Run it again to deploy a new release; the dashboard can roll back to an earlier
one. Set the secrets the project's `chunk.toml` requires with `chunk secrets put NAME --env prod`; deploy warns about
any without a value.

Players join at that address: the environment's hostname, followed by `:port` when `CHUNK_PLAYER_PORT` is not 25565, for
example `env-<id>.localhost` from this host with the defaults. The gateway routes by hostname, so a bare IP address or
`localhost` reaches no environment.

To see what is running:

```sh
chunk environments            # state, players and join address
chunk deployments --env prod  # recent deployments
chunk apps --env prod         # the active release's apps and session types
chunk logs --env prod         # recent logs from the environment
```

`docker ps --filter label=chunk.environment` lists the machines, and `docker logs` shows each one's raw output.

`just managed-smoke`, from the repository root, deploys the local example to a throwaway install like this one, plays it
with offline test players, and removes everything it created. It refuses to run while another install uses the engine.

## Stopping

Environments' machines, the cell that runs their cores, and the [function runner](../../crates/chunk-runner/README.md)
beside it are not part of the Compose project: they keep running without management, and they keep the `chunk` network
in use. To take the install down, delete every environment first. Note each environment's ID before you do, since the
cleanup below finds leftovers by it. Delete them with the CLI you logged in with, naming the project with `--project` if
you have several:

```sh
chunk environments  # note every ID
chunk environments delete prod --wait --yes  # for each environment
```

Deleting destroys an environment's machines and data, so without `--yes` the CLI asks first, and refuses to run without
a terminal. `--wait` returns once management reports the environment gone.

Once management reports them gone, stop it so it starts nothing new, remove anything a provider call still in flight
left behind, the cell and the function runner, and take the stack down:

```sh
cd ~/.local/share/chunk/server  # or the install's --directory
environments="ENVIRONMENT_ID ..."  # the IDs you noted
docker compose stop
for environment in $environments; do
  for container in $(docker ps -aq --filter "label=chunk.environment=$environment"); do docker rm -fv "$container"; done
  for volume in $(docker volume ls -q --filter "label=chunk.environment=$environment"); do docker volume rm "$volume"; done
done
for workload in cell runner; do
  for container in $(docker ps -aq --filter "label=chunk.workload=$workload"); do docker rm -fv "$container"; done
done
for volume in $(docker volume ls -q --filter label=chunk.workload=cell); do docker volume rm "$volume"; done
docker compose down
```

With Podman, write `podman` for `docker`. Add `-v` to `compose down` only once no environment remains: it deletes the
database and stored releases, including the install ID that management uses to recognize and clean up its own machines.
