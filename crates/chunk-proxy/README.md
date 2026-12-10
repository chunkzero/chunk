# chunk-proxy

The gateway: the listener players connect to. It answers server-list pings, authenticates players with Mojang, owns
their connection's encryption and compression, and relays each player to a session in a gameplay JVM over a native
Minecraft connection. It can move a player between sessions and JVMs without reconnecting them. It supports Minecraft
Java Edition 26.2 (protocol 776), selected by the default `mc-26-2` feature; without a version feature the proxy refuses
to start.

The gateway runs in the [environment process](../chunk-environment/README.md), next to core or alone on a gateway
machine, which configures it through `CHUNK_BIND`, `CHUNK_MOTD`, `CHUNK_MAX_CONNECTIONS`,
`CHUNK_CONNECTION_TIMEOUT_SECONDS`, `CHUNK_TRUSTED_EDGES` and `CHUNK_OFFLINE_LOGINS`, and in `chunk dev`, which uses its
own flags. It reaches core over the `chunk.sync.v1` `Core` service with the credential core minted for it, and uses the
Minecraft messages of `chunk.minecraft.v1` (profile, resource packs, commands) that service carries.

## Environments

One gateway serves many environments, each a tenant. `Config::routes` is a `RouteSource`: a table from handshake
hostname to a `Route`, which names the environment, its core's endpoint (none while it sleeps), the gateway's credential
there, the machine addresses it may dial and its limits. `StaticRoutes::new(RouteTable::any(route))` sends every
hostname to one environment, as the environment process and `chunk dev` do.

A tenant starts with its environment's first connection: it links to core, withdraws claims an earlier process under the
same gateway ID left open, follows core's `deployment` topic, and reports its connections (`chunk:active`). Its link and
connections run apart from other tenants', so a broken link ends only its own players. After 60 seconds with no
connection and no claim, it closes and tells core the gateway is leaving. A login to a sleeping environment asks the
route source to wake it and waits in configuration up to a minute.

## Logins

Through a tenant's link:

1. A server-list ping runs the project's `server.ping` hooks through core, and core reports the answer so the
   [edge](../chunk-edge/README.md) can reuse it while the environment sleeps.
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

## Limits and settings

- `CHUNK_MAX_CONNECTIONS` (default 1024) caps live connections; further accepts are dropped.
- Each environment has its own `Limits` (`Config::limits`, or the route's): connections (1024), logins authenticating at
  once (64), logins per second (50), and bytes per second to all its players (128 MiB) and to one (4 MiB). Its manifest
  and command tree are refused above 4 MiB. The gateway dials only private addresses, and only the route's machines when
  it lists them.
- Each login exchange, authentication included, has a ten-second deadline (`Config::connection_timeout`,
  `CHUNK_CONNECTION_TIMEOUT_SECONDS`). Each configuration phase has five minutes (`Config::configuration_timeout`), and
  clients must send their settings within ten seconds. While a player waits there, keepalives go out ten seconds after
  the last answer, and each gets fifteen seconds. Writes have a five-second deadline.
- Compression starts at 256 bytes; `Config::compression_threshold = None` turns it off.
- `CHUNK_TRUSTED_EDGES` lists edge IPs or CIDRs whose connections must open with a PROXY protocol v2 header; the
  header's source becomes the player's address. Connections from other addresses are never parsed for one.
- `CHUNK_OFFLINE_LOGINS=1` (`Config::offline_logins`) skips encryption and Mojang, as vanilla offline mode does. It is
  insecure; use it only for local tests.
- `Drain::start` (a gateway machine's SIGTERM) refuses new logins, and about twenty players a second are withdrawn with
  `handoff` and sent a Minecraft transfer to the hostname they joined. After five minutes, what remains is closed and
  each tenant tells its core the gateway is leaving. `RUST_LOG=debug` logs individual connection failures.

A library caller can leave `Config::routes` unset; the gateway then sends every player to a waiting world (an empty End
sky over 5×5 empty chunks) and disconnects them sixty seconds after login. The tests use it.

## Testing

`cargo test -p chunk-proxy` runs the listener tests, and `cargo test -p chunk-proxy --no-default-features` checks the
build without a version feature. Packet codecs are documented in [`chunk-protocol`](../chunk-protocol/src/lib.rs).
