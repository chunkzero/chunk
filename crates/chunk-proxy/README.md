# chunk-proxy

The gateway: the listener players connect to. It answers server-list pings, authenticates players with Mojang, owns
their connection's encryption and compression, and relays each player to a session in a gameplay JVM over a native
Minecraft connection. It can move a player between sessions and JVMs without reconnecting them. It supports Minecraft
Java Edition 26.4.1 (protocol 779).

Under management, the `chunk-gateway` binary runs it as one member of the install's gateway fleet, which serves every
environment. `chunk dev` runs it in process for its one environment, with its own flags. It reaches each environment's
core over the `chunk.sync.v1` `Core` service with that environment's gateway credential, and uses the Minecraft messages
of `chunk.minecraft.v1` (profile, resource packs, commands) that service carries.

## The `chunk-gateway` process

`chunk-gateway` (image `ghcr.io/chunkzero/chunk-gateway`, or built with `just gateway-image`) follows management's
`GatewayService.WatchRoutes` and keeps serving the last routes it had while management is unreachable. It answers pings
for sleeping environments from the status management stored, unless the environment asks to be woken by pings, and
otherwise wakes one through `GatewayService.Wake` only once a login has authenticated with Mojang. Every ten seconds it
reports, through `ReportStatus`, the statuses it answered that changed, in their sleeping form: no players online and no
sample.

With `CHUNK_HTTP_BIND`, it also serves environments' [HTTP routes](../chunk-build/sdk/README.md#http): a request goes to
the environment its `Host` names, whose core answers it. A request that matches a route in management's table wakes a
sleeping environment; others are refused without waking it.

| Variable                                                                                                                                                         | Default         | Meaning                                                                                                                                                                                                                               |
| ---------------------------------------------------------------------------------------------------------------------------------------------------------------- | --------------- | ------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------- |
| `CHUNK_MANAGEMENT_URL`                                                                                                                                           | required        | Management's base URL.                                                                                                                                                                                                                |
| `CHUNK_GATEWAY_TOKEN`                                                                                                                                            | required        | The token management's `GatewayService` accepts (management's `CHUNK_GATEWAY_TOKEN`).                                                                                                                                                 |
| `CHUNK_GATEWAY_ID`                                                                                                                                               | `HOSTNAME`      | This gateway's ID in every core: 1 to 128 printable ASCII characters without `/`. Keep it stable across restarts, so cores recognize the gateway that holds their players, but give a gateway that replaces a running one another ID. |
| `CHUNK_BIND`                                                                                                                                                     | `0.0.0.0:25565` | Where players connect.                                                                                                                                                                                                                |
| `CHUNK_HTTP_BIND`                                                                                                                                                | unset           | Where environments' HTTP routes are served, as plain HTTP/1.1 for a TLS-terminating proxy.                                                                                                                                            |
| `CHUNK_HEALTH_BIND`                                                                                                                                              | unset           | Where `GET /ready` answers `200` once routes have loaded and until a drain starts, and `503` otherwise.                                                                                                                               |
| `CHUNK_MAX_CONNECTIONS`                                                                                                                                          | `1024`          | Live connections across every environment.                                                                                                                                                                                            |
| `CHUNK_CONNECTION_TIMEOUT_SECONDS`                                                                                                                               | `10`            | Each login exchange's deadline, 1 to 3600.                                                                                                                                                                                            |
| `CHUNK_TRUSTED_PROXIES`                                                                                                                                          | unset           | Comma-separated IPs or CIDRs of load balancers that open each connection with a PROXY protocol v2 header.                                                                                                                             |
| `CHUNK_ENVIRONMENT_CONNECTIONS`, `CHUNK_ENVIRONMENT_AUTHENTICATING`, `CHUNK_ENVIRONMENT_LOGIN_RATE`, `CHUNK_ENVIRONMENT_EGRESS_RATE`, `CHUNK_PLAYER_EGRESS_RATE` | see below       | Each environment's limits, unless its route sets them.                                                                                                                                                                                |
| `CHUNK_DRAIN_CUTOFF_SECONDS`                                                                                                                                     | `43200`         | How long after a drain starts players who haven't moved between sessions are handed off anyway.                                                                                                                                       |
| `CHUNK_OFFLINE_LOGINS`                                                                                                                                           | unset           | `1` admits unauthenticated players under any name. Insecure; for tests only.                                                                                                                                                          |

`chunk-gateway ready`, run beside the gateway with the same `CHUNK_HEALTH_BIND`, exits with 0 once it is ready and 1
otherwise, for a container health check.

### Replacing a running gateway

A new gateway takes over while the old one's players play on:

1. Start the new gateway beside the old one, under its own `CHUNK_GATEWAY_ID`. In the same network namespace, both can
   bind the same `CHUNK_BIND` address if they run as the same user (`SO_REUSEPORT`, on Unix), but each needs its own
   `CHUNK_HEALTH_BIND`. Connections that reach the new one wait until its first routes load.
2. Once the new one is ready, send the old one SIGTERM, which starts its drain. `/ready` fails, and the gateway serves
   the connections already queued and closes its listener, so later ones reach only the new gateway.
3. Each player stays on the old gateway until their next move between sessions. At that move it sends them a Minecraft
   transfer to the hostname they joined, and they log in through the new gateway straight into the destination.
4. Players who haven't moved by the cutoff are told in chat five minutes and 30 seconds before it. At the cutoff they
   are transferred back to the session they are in, about twenty a second.
5. The process exits with 0 once its last connection closed. What remains five minutes after the cutoff is closed.

A second SIGTERM, or SIGINT at any time, skips to the transfers of step 4 without a notice.

Until the old gateway exits, both hold connections in the same environments, so each applies its own limits to its own
connections, and an environment stays awake while either has players. A transfer ends the player's connection: apps see
them disconnect and connect again, the login hooks run again, and the client reloads the server's resource packs, which
it has cached.

## Environments

One gateway serves many environments, each a tenant. `Config::routes` is a `RouteSource`: a table from handshake
hostname to a `Route`, which names the environment, its core's endpoint (none while it sleeps or doesn't serve), the
gateway's credential there, the machine addresses it may dial, its limits, and how to answer pings while it sleeps.
`StaticRoutes::new(RouteTable::any(route))` sends every hostname to one environment, as `chunk dev` does. A route whose
core endpoint or credential changes closes the tenant, and the next connection links anew.

A tenant starts with its environment's first connection: it links to core, withdraws claims an earlier process under the
same gateway ID left open, follows core's `deployment` topic, and reports its connections (`chunk:active`). Its link and
connections run apart from other tenants', so a broken link ends only its own players. After 60 seconds with no
connection and no claim, it closes and tells core the gateway is leaving. A login to a sleeping environment asks the
route source to wake it and waits in configuration up to a minute.

## Logins

Through a tenant's link:

1. A server-list ping runs the project's `server.ping` hooks through core. The answer is kept for five seconds per
   hostname, and `chunk-gateway` reports it to management so gateways can answer with it while the environment sleeps.
2. A login is authenticated with Mojang over HTTPS (five-second timeout); the UUID and profile come from Mojang, never
   from the client, and a failed check never falls back to an offline identity.
3. The player waits in the configuration phase while the `player.login` and `player.route` hooks pick a destination and
   control places them (`chunk:claim`, see [control](../chunk-control/README.md#placing-players)). Admission and
   preparation get 45 seconds, and arrival in the session 20 seconds more.
4. The gateway opens a dedicated connection to the session's JVM with the capability control returned, and relays the
   player's packets from then on.

Later logins route with the deployment core's topic names; established connections keep theirs.

## Moves

A move keeps the player's socket, authentication, encryption and compression, across JVMs too. The destination's
`player.login` and `player.beforeMove` hooks approve it. The gateway reserves the destination, withdraws the source
claim before logging in to the destination, discards late output from the source, takes the client back to the
configuration phase, keeps its latest settings, and relays the destination's configuration. If preparation fails, the
player keeps playing on the source. A cutover that can't finish ends within a bounded deadline; it doesn't replay
packets or roll back.

A draining gateway reserves the destination the same way, then withdraws the source with `handoff` naming it and
transfers the player. Core keeps their place in the destination for 30 seconds, and the gateway they log in through
finds it with `chunk:reconnect`. A client that arrives by transfer first drops the resource packs it brought.

## Limits and settings

- `CHUNK_MAX_CONNECTIONS` (default 1024) caps live connections; further accepts are dropped. One client address (an IPv6
  one by its /64) may hold 32 connections that haven't authenticated yet.
- Each environment has its own `Limits` (`Config::limits`, or the route's): connections (1024), logins authenticating at
  once (64), logins per second (50), and bytes per second to all its players (128 MiB) and to one (4 MiB). Its manifest
  and command tree are refused above 4 MiB. The gateway dials only private addresses, and only the route's machines when
  it lists them.
- Each login exchange, authentication included, has a ten-second deadline (`Config::connection_timeout`,
  `CHUNK_CONNECTION_TIMEOUT_SECONDS`). While configuring, a player waits at most 60 seconds for a sleeping environment
  to wake and 45 for a session, then gets 30 seconds to load resource packs and 45 to finish configuring;
  `Config::configuration_timeout` can only shorten these. Clients must send their settings within ten seconds. While a
  player waits, keepalives go out ten seconds after the last answer, and each gets fifteen seconds. Writes have a
  five-second deadline.
- Compression starts at 256 bytes; `Config::compression_threshold = None` turns it off.
- `CHUNK_TRUSTED_PROXIES` lists load balancer IPs or CIDRs whose connections must open with a PROXY protocol v2 header;
  the header's source becomes the player's address. Connections from other addresses are never parsed for one.
- `CHUNK_OFFLINE_LOGINS=1` (`Config::offline_logins`) skips encryption and Mojang, as vanilla offline mode does. It is
  insecure; use it only for local tests.
- `Drain::start` and `Drain::hand_off_now` drain a gateway as
  [Replacing a running gateway](#replacing-a-running-gateway) describes, and each tenant tells its core when the gateway
  leaves. `RUST_LOG=debug` logs individual connection failures.

## Testing

`cargo test -p chunk-proxy` runs the crate's tests. Packet codecs are documented in
[`chunk-protocol`](../chunk-protocol/src/lib.rs).
