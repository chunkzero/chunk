# chunk-build

The toolchain library behind the [`chunk` CLI](../chunk-cli/README.md): it reads a project's manifests, compiles its
TypeScript backend, generates the SDK and backend clients, and publishes and verifies releases. It embeds the TypeScript
SDK, whose [guide](sdk/README.md) covers writing backend code. The Gradle plugin in `jvm/gradle-plugin` calls the CLI
for the parts that need it.

## Project manifest

A project has a `chunk.toml` at its root, its apps under `apps/`, its backend under `server/`, and shared assets under
`assets/`. `chunk.toml` holds the settings for `chunk dev`:

```toml
[local]
environment = "local" # the local environment's name
machine_profile = "local" # the default profile for sessions
capacity = 16 # default players per session, 1 to 128
max_processes = 4 # JVMs at most, 1 to 256
# idle_node_timeout_seconds = 60 # stop a JVM with no unfinished session after this long, 0 to 3600

[local.profiles.local]
memory_mib = 512 # 128 to 8192
max_sessions = 2 # sessions per JVM, 1 to 16
```

It also declares the variables backend functions read as `ctx.env` and gameplay code as the generated `Vars`, and the
secrets backend functions need:

```toml
[vars]
MOTD = "Welcome"

[env.prod.vars] # overrides [vars] in the environment named prod
MOTD = "Welcome to the live server"

[secrets]
required = ["STORE_API_KEY"] # names only; values are set per environment
```

Names are 1 to 128 letters, digits or underscores, not starting with a digit, and a name is either a variable or a
secret. Values are non-empty strings of up to 64 KiB, a section holds at most 256, and all sections together name at
most 256 variables. The release carries every section, and the environment serving it picks its own, so one release
moves between environments unchanged. An `[env.<name>.vars]` table overrides `[vars]` key by key, unlike Wrangler's,
which replaces the whole table: keys it leaves out keep their top-level values. Variable values are plain configuration
in the release; secret values never are.

Each app is a directory under `apps/` with an `app.ts` and its own `build.gradle.kts`, or a `package.blood` for a
[Blood app](../../blood/README.md). The app's `id` is stable and independent of its path: `apps/games/arena/app.ts` may
declare `id: "arena"` while Gradle knows it as `:apps:games:arena`.

```ts
import { defineApp, v } from "#chunk";

export default defineApp({
  id: "arena",
  runtime: { machineProfile: "local", maxPlayers: 16 },
  implementations: { default: { config: v.object({ label: v.string() }) } },
  destinations: {
    standard: { implementation: "default", key: "arena", config: { label: "Arena" } },
    large: { implementation: "default", key: "arena-large", maxPlayers: 32, config: { label: "Large arena" } },
  },
});
```

`implementations` are the app's session types, each backed by a `@SessionType` class in the app's JVM code (omitted, it
is one `default`). `runtime` sets the machine profile and players per session, which an implementation or destination
can override. `destinations` name the sessions other code can send players to, with their creation config.
`apps/scope.ts` and any `scope.ts` in a directory under it declare hooks and commands with `defineScope`; policy
composes down the directory tree. An app's own backend functions live in its `server/` directory.

An app's `worlds` and the `packs` of apps and scopes name assets by `source`: a path inside the app's `assets/`, or for
a scope the project's `assets/`, with no symlinks. A world is a `.polar` file; Chunk doesn't convert Anvil saves. A pack
is a directory with `pack.mcmeta` or a `.zip`, optionally `required` and with a `prompt`. Pack names are unique in the
project, and an app's players hold the packs of its scopes, outermost first, then its own. Gameplay code names worlds
through the generated `Worlds`, such as `Worlds.Arena.KOTH`.

Manifests are read without running any code: the default export must be a direct `defineApp({...})` or
`defineScope({...})` call, and IDs, runtime settings, implementation keys and destination identities must be literals.
`chunk inspect` prints what the tools read, as JSON with `version: 1`, `apps` and `local`; each app lists its `worlds`
with their project-relative `source`. `inspect`, `gen`, `build` and `dev` need `chunk.toml`; `codegen` doesn't.

## Backend compilation

Compilation prepares the SDK, type-checks the backend (`server/`, each app's `server/`, and the discovered `app.ts` and
`scope.ts` modules) with the pinned native TypeScript 7.0.2, bundles it with Rolldown, and compiles the bundle into one
[WebAssembly backend](#webassembly-backends). It then runs the module's top-level code once, on chunk-wasm with no host
capabilities and a one-second limit, and keeps the module as that code leaves it, so calls don't run it again. The
module's `chunk_describe` then reports the contract its declarations make, under the same rules; project code never runs
under Node, and Node built-ins, remote imports and native modules are unsupported. The default export of
`server/schema/index.ts` defines the database schema. Exported functions get paths from their file and export name, such
as `shared/profile/get` for `get` in `server/profile.ts`, or `apps/arena/match/score` for `score` in the `arena` app's
`server/match.ts`. The output, by default in `.chunk/build/backend`, is `backend.wasm` and `contract.json`.

`chunk codegen` writes the SDK into `.chunk/sdk/` and the types derived from the project's schema and apps into
`.chunk/generated/`, and maps the `#chunk` imports in `package.json`; it creates `tsconfig.json` if missing and leaves
unchanged files untouched. `chunk gen` compiles and then generates one client:

| Target       | Default output                | Contents                                                                          |
| ------------ | ----------------------------- | --------------------------------------------------------------------------------- |
| `java`       | `.chunk/generated/java`       | `java/<package>/BackendTypes.java` and `java-client/<package>/BackendClient.java` |
| `kotlin`     | `.chunk/generated/kotlin`     | The Java sources plus `kotlin/<package>/CoroutineBackendClient.kt`                |
| `typescript` | `.chunk/generated/typescript` | `api.ts`                                                                          |

The package defaults to `com.chunkzero.chunk.generated`. Each output directory holds a `.chunk-codegen.json` ownership
record: regeneration removes files it generated before, keeps other files, and refuses to overwrite handwritten or
edited generated files. The Gradle plugin runs `chunk gen` before compiling apps, so builds keep clients current.

The TypeScript compiler is looked up at `toolchain/typescript/7.0.2/tsc` beside the CLI (`just toolchain` installs it
into `target/debug`); `CHUNK_TYPESCRIPT` points at another installation of the same version.

## WebAssembly backends

The bundle compiles with [scriptc](https://github.com/vercel-labs/scriptc) into a WebAssembly reactor that
[`chunk-wasm`](../chunk-wasm/README.md) loads as is. scriptc compiles a typed entry whose `invoke()` and `describe()`
become `chunk_invoke` and `chunk_describe`, over the bundled JavaScript, which its dynamic tier compiles, and the SDK's
`bridge.ts`, which declares the host functions it calls:

```ts
declare function call(op: string, request: string, response: Uint8Array): number;
declare function read(out: Uint8Array): number;
declare function output(body: string): number;
```

They become chunk-wasm's `chunk.call`, `chunk.read` and `chunk.output`, and the module's top-level code compiles into
`chunk_init`. The build runs it and ships a [snapshot](../chunk-wasm/README.md#api) of the initialized module instead,
printing what it logs to stderr. The snapshot holds the heap that code leaves, so large top-level data makes the module
larger, up to its 16 MiB limit. scriptc puts its imports, including its `panic` hook, in a `scriptc` namespace; the
build renames that namespace to `chunk` after linking. scriptc's errors come back as
`path(line,column): error code: message` lines, located in the project's sources through the bundle's source map. Every
global `console` reference resolves to the SDK's `console.ts`, which logs through the backend's `log` op at its method's
level.

scriptc caches by the directory it compiles in, so a project compiles in `.chunk/scriptc/backend` (and its schema alone
in `.chunk/scriptc/schema`), one build at a time. The initialized module and its contract are kept there too, and reused
while scriptc's output is unchanged.

`scriptc::Toolchain::install()` returns the pinned toolchain, downloading it into the user cache directory
(`chunk/scriptc/<version>-<platform>`) on first use: the scriptc compiler and its LLVM code generator and WebAssembly
runtime pack from npm, and Zig, which links, from PyPI. Each download is checked against a pinned hash. The first
download is about 220 MB and unpacks to about 490 MB, and needs no Node. `Toolchain::cached()` never uses the network.
Linux x64 and arm64 (glibc) and macOS x64 and arm64 are supported. scriptc's and Zig's build caches live beside the
toolchain.

`compile_script(script)` compiles JavaScript whose exports take the raw context of their kind, with the SDK's runtime,
for tests that run modules without a project. Modules are cached by their inputs beside the toolchain.

## Releases

`chunk build` runs Gradle's `chunkArtifacts`, which compiles the backend and apps and writes a JVM descriptor
(`.chunk/build/jvm/artifacts.json`, version 4) naming each app's executable JAR, dependencies, session types and Java
version. `publish_release(&ReleaseInputs { project, backend, jvm_descriptor, executables, archive }, dist)` then
combines the backend output and app JARs into `dist/<id>/` and, with `archive`, `dist/<id>.tar.gz`. Publication never
runs Java or Gradle. It checks that every discovered app has exactly one descriptor entry whose session types match its
implementations, that each JAR has a valid `Main-Class`, that no two classes on an app's classpath conflict, and that
the bytecode fits the declared Java version.

A release holds:

- `backend.wasm`, `contract.json` and `backend.json`, the backend deployment, whose JSON leaves out its module;
- `apps/<id>/<sha256>.jar`, a small launcher JAR for each app, whose `Class-Path` names its own JAR and each dependency;
- `apps/<id>/<sha256>`, the executable of each Blood app, which `release.json` names with the platform it runs on;
- `libs/<sha256>.jar`, those JARs, each stored once however many apps use it;
- `release.json` (version 4), the manifest control and management read: app identities, JAR hashes, Java version,
  session types with their profile and capacity, profiles, and `assets`, the worlds and packs its apps declare and each
  app's packs in order.

A release holds no assets. `chunk build` then builds the project's asset revision into `dist/assets/`
(`.chunk/local/assets/` for `chunk dev`): the files of `assets/` and each app's `assets/`, each app's worlds and every
pack, stored once by SHA-256 under `blobs/`, and the revision's manifest under `revisions/<id>.json`. Pack directories
are zipped reproducibly. A deployment pairs a release with a revision holding every world and pack the release declares.

The release ID is one SHA-256 over the sorted payload names and bytes plus the normalized manifest, so identical inputs
give the same ID and archive bytes on any machine; archives use fixed ordering, permissions and timestamps. Local paths,
the Java executable, environment names, local limits, generated sources and unrelated files such as `.env` are excluded.
Inputs are limited to 4096 files and 256 MiB, and 128 MiB per file; symlinks and ambiguous paths are rejected.
Directories and archives are published atomically and never replace existing content, and files identical to those of an
earlier release in the same directory are hard-linked.

`chunk dev` publishes development releases into `.chunk/local/releases` without an archive. Installing a release, on a
JVM machine or in core, verifies it again with the same checks, including that each `Class-Path` entry stays inside the
release and matches its hash.

## Repository tools

`just package-cli` builds the SDK archive, `target/dist/chunk-<version>-linux-x64.tar.gz`, holding the CLI, the
TypeScript compiler and licenses, plus the JVM publications in `target/dist/maven/`; see
[`docs/distribution.md`](../../docs/distribution.md). Two helper binaries serve the repository's own builds:
`chunk-compile PROJECT OUTPUT` compiles a backend without generating clients, and
`chunk-codegen java|kotlin CONTRACT OUTPUT JAVA_PACKAGE` or `chunk-codegen typescript CONTRACT OUTPUT` generates a
client from an existing contract, as the JVM libraries' builds do.

`cargo test -p chunk-build` runs the tests; `just typecheck` covers the SDK's type tests.
