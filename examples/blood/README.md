# Blood example

A meadow and two mines, written in [Blood](https://github.com/anomalyco/blood) on
[bloodyhell](https://github.com/chunkzero/bloodyhell), with a TypeScript backend that keeps each player's coins. Its
apps are native executables. [`blood/`](../../blood/README.md) describes the API and what doesn't work yet.

## Run it

You need the `blood` launcher; [Building](../../blood/README.md#building) lists what else the first build takes, and why
the Minecraft EULA applies to it. From the repository root, after `mise install`:

```sh
just toolchain
target/debug/chunk dev examples/blood --bind 127.0.0.1:25570
```

Join `localhost:25570` with a signed-in Minecraft Java Edition 26.4.1 client; add `--offline-logins` to test without
Mojang authentication.

- `/mine stone` and `/mine deep` move you to a mine. Each is a session of the `mine` app, with another block and pay.
- Every block you break there pays through the `earn` mutation, and the total shows above the hotbar.
- `/leave` takes you back, and `/coins` asks the backend what you have. Coins persist across runs.
- `/wave` is a command of the backend, which has the lobby show a message through a session method.

## Project layout

| Path                                                     | Contents                                                            |
| -------------------------------------------------------- | ------------------------------------------------------------------- |
| [`apps/scope.ts`](apps/scope.ts)                         | The server-list ping, and routing every login to the lobby          |
| [`apps/lobby/lobby.blood`](apps/lobby/lobby.blood)       | The meadow, its commands and the balance query                      |
| [`apps/mine/app.ts`](apps/mine/app.ts)                   | One `quarry` session type with a config, and a destination per mine |
| [`apps/mine/mine.blood`](apps/mine/mine.blood)           | The rock, which reads that config and pays for blocks               |
| [`server/session-methods.ts`](server/session-methods.ts) | `announce`, which the lobby implements                              |
| [`server/coins.ts`](server/coins.ts)                     | `balance` and `earn`, for the calling player                        |
| [`workspace.blood`](workspace.blood), `package.lock`     | The Blood release and dependencies; `chunk` writes both             |
