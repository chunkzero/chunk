# Blood apps

An app can be a [Blood](https://github.com/anomalyco/blood) program on
[bloodyhell](https://github.com/chunkzero/bloodyhell) instead of a Java or Kotlin program on Minestom. It is a native
executable: no JVM, no Gradle. A project can have both kinds, and players move between them without reconnecting.
[`examples/blood`](../examples/blood/README.md) is a small one to run.

[What doesn't work yet](#what-doesnt-work-yet) lists what JVM apps can do and these can't.

| Directory        | Package      | Contents                                                                    |
| ---------------- | ------------ | --------------------------------------------------------------------------- |
| [`chunk`](chunk) | `chunk`      | The runtime: sessions, players, moves and backend calls, and the core link  |
| [`sync`](sync)   | `chunk.sync` | Core's protocol, generated from `proto/` by `just blood-proto`              |
| (generated)      | `backend`    | The project's functions, session types and destinations, typed for its apps |

The CLI embeds the first two and writes all three into a project's `.chunk/blood/`.

## An app

An app is a directory under `apps/` with an `app.ts`, like any other, and a `package.blood` instead of a
`build.gradle.kts`. The package is named after the app's `id` and has a public `Game`:

```blood
namespace lobby

pub struct Game { session: chunk.Session, meadow: bloodyhell.WorldId }

impl chunk.Game for Game {
    fn open(mut s: bloodyhell.Server, session: chunk.Session) -> Game fails { chunk.Unfit } {
        Game { session: session.clone(), meadow: s.add_world(bloodyhell.World {}) }
    }
}

impl bloodyhell.Game for Game {
    fn on(mut g: Game, mut s: bloodyhell.Server, e: bloodyhell.Event) -> bloodyhell.Reply {
        match e {
            .Join { player } => s.spawn(player, g.meadow, mc.Pos.new(0.5, -60.0, 0.5)),
            _ => (),
        }
        .Allow
    }
}

impl java.Tap for Game {}
```

One value of `Game` is one session. A process runs several, up to the profile's `max_sessions`, on one
`bloodyhell.Server`. A session hears of its own players and worlds, and gets every `Tick`. `chunk.run` is the loop
around them; the CLI writes the `main` that calls it.

`Game` has to be plain data (`std.Storable`), as bloodyhell asks of every game that is to keep running while its code
changes. So nothing in it is a callback: what comes of a call or a file is a `chunk.Event`, matched in
`chunk.Game.heard` like the server's events are in `on`.

The `chunk.Session` a game keeps is its way to core:

| Call                          | Answer                                                                   |
| ----------------------------- | ------------------------------------------------------------------------ |
| `session.players()`           | Everyone in the session, at once                                         |
| `session.move_player(id, to)` | They quit, or `Event.Stays` says why core refused                        |
| `session.end()`               | `Event.Ending`, then the players are disconnected                        |
| `session.read(path)`          | `Event.File`: an asset of the app or the project, or `worlds/NAME.polar` |
| `session.now_ms()`            | The wall clock, at once                                                  |
| `session.log(line)`           | None; the line is in the app's log, which `chunk dev` shows              |
| A function of `backend`       | `Event.Answer`; see below                                                |
| `session.unwatch(id)`         | None; ends a [watch](#watching-queries)                                  |

## Backend calls

`backend` is generated from the project's TypeScript on every build. Its names follow the paths of the contract, in
Blood's case: `earn` in `server/coins.ts` is `backend.shared.coins.earn`.

```blood
backend.shared.coins.earn(g.session, .Some(player), .{ amount: 3 })
```

The second argument is the player the call is made for, or `.None` for the session itself. It returns at once; the
result comes as an event:

```blood
fn heard(mut g: Game, mut s: bloodyhell.Server, e: chunk.Event) {
    match e {
        .Answer { answer } => match backend.read(answer) {
            .SharedCoinsEarn { result: .Ok(coins) } => g.show(mut s, answer.player, coins),
            _ => (),
        },
        _ => (),
    }
}
```

- `answer.call` is the `chunk.CallId` the function returned, to tell two calls apart.
- A `chunk.Failure` says whether the call can have had an effect: `Unknown` may have, `Refused` and `Unavailable`
  haven't. Queries are repeated for 5 seconds while core can't be reached, and so are mutations, which core runs once
  however often they arrive. A process makes 8 calls at once and keeps up to 1024 more waiting, which counts towards
  those 5 seconds.
- Core refuses calls for a player who has left. On `Quit`, call as the session and pass the player's ID as an argument.
- `backend.apps.mine.implementation(session)` is an enum of the app's `implementations` with their typed configuration,
  and `backend.apps.mine.destinations.STONE` a destination for `move_player`.

### Watching queries

Each query also has a `watch_` function. It answers like the query does, and again whenever the result changes, whoever
changed it:

```blood
backend.shared.coins.watch_balance(g.session, .Some(player))
```

Every answer has the `CallId` that `watch_balance` returned and is read as `.SharedCoinsBalance`. A watch ends with
`session.unwatch(id)`, when its player leaves, or with the session. If changes come faster than they can be sent, only
the latest arrives. A query that throws answers with the failure and stays watched. While core can't be reached nothing
comes, and afterwards only what is different. The one end you hear of is a refusal, such as for an unknown function.

A process watches up to 4096 queries at once, all on one connection.

## Session methods

A `sessionMethod` in the project's TypeScript is something the backend can have a session do, as a command does with
`ctx.session.call`. For each of an app's `implementations` that has some, `backend.apps.APP` has a trait which the app's
`Game` must implement; the build fails if one is missing or has other types.

```blood
impl backend.apps.lobby.DefaultMethods for Game {
    fn announce(mut g: Game, mut s: bloodyhell.Server, player: bloodyhell.EntityId, args: backend.apps.lobby.DefaultAnnounceArgs) -> i64 {
        ..
    }
}
```

`player` is whom the backend called it for. The method runs once, between two ticks, while that player is in the
session. What it returns goes straight back, so it can't wait for a backend call; make that call from the TypeScript
that calls the method. Results are at most 48 KiB of JSON.

## Building

`chunk build` and `chunk dev` need, besides what the backend needs:

- the `blood` launcher in `PATH` or `~/.blood/bin`. The project's `workspace.blood` names the release, 0.0.25, which the
  launcher picks by itself. The CLI writes that file and `package.lock` when they are missing; keep both in version
  control.
- the first time, `git`, [`just`](https://just.systems) and Java. bloodyhell's code is partly generated from Minecraft's
  own data, which nobody may redistribute, so the CLI clones the commit it was tested with into the user's cache and
  generates it there. `CHUNK_BLOODYHELL=<checkout>` uses a checkout of yours instead, after `just gen` in it.

**That first build downloads and runs Mojang's Minecraft server, so the
[Minecraft EULA](https://www.minecraft.net/en-us/eula) applies to you.** Don't publish the server or what is generated
from it, for example in a build cache others can read.

Everything Blood compiles besides your apps is in `.chunk/blood/`, which each build brings up to date.

A process that holds more memory than its profile's `memory_mib` is stopped, in `chunk dev` too, which says so. On macOS
`chunk dev` can't tell. As a rough guide, the example's lobby holds 50 MiB when empty and 400 MiB with 100 players.

## Changing code while you play

When you save a `.blood` file, `chunk dev` compiles only that app's code and hands it to the processes that already run
it, in one or two seconds. Players stay where they are and `Game` keeps what is in it. A session that is open already
isn't opened again, so a change to `chunk.Game.open` shows in the next one. If the code doesn't compile, the old code
goes on.

- **A change to what `Game` holds**, such as a new field anywhere in it, can't be handed over. The process ends, which
  disconnects its players, and sessions start over with the new code when they join again.
- **The runtime's connection to core** has threads of its own, which run the code the process started with. That only
  matters if you change Chunk itself.
- **Any other change**, such as to TypeScript, assets, `chunk.toml` or a `package.blood`, builds a new release, which
  `chunk dev` starts beside the old one as it does for JVM apps: new players go to it, and the old process ends once it
  is empty or after `--drain-seconds`. Once you have changed Blood code in place, the next TypeScript change also
  replaces the Blood processes, even if it wouldn't have otherwise.

`r` in `chunk dev` restarts everything. None of this is in what `chunk build` and `chunk deploy` make.

## Deploying

`chunk deploy` works as for JVM apps, and a release can have both kinds. An executable runs on one platform only:
`chunk dev` builds for the machine it runs on, while `chunk build` and `chunk deploy` build for `linux-x86_64`, whatever
machine you are on. When your install's machines are ARM, pass `--platform linux-aarch64`; a machine that gets the wrong
one refuses to start it and says which to build. Release builds link with the Zig that Chunk already downloads for
backend code, against glibc 2.34. x86 machines need AVX2.

## When a session crashes

Blood can't catch a trap, such as an index out of bounds, an integer overflow or a failed `assert`. **One in any session
ends the whole process, and with it every session it runs**; their players are disconnected.

To lose less at once, run fewer sessions per process: `max_sessions = 1` in the machine profile gives each its own, at
the cost of a process per session. In the code, check numbers and indexes that come from players or the backend before
using them, and prefer functions that answer an `Option` or declare `fails`.

## What doesn't work yet

- **Constants for `chunk.toml`'s `[vars]`**, which JVM apps get. Backend code reads them as always, and can return one
  from a query.
- **Different commands in one process.** Players of every session see the commands of the first one that started, which
  is the same list unless `Game.commands` depends on the session. The tab list shows everyone in the process.
- **Bedrock players.** The gateway speaks Java Edition only.
