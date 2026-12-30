set shell := ["bash", "-euo", "pipefail", "-c"]

default:
    @just --list

# Format repository sources, configuration and documentation.
fmt:
    cargo fmt --all
    ktlint --format "jvm/**/*.kt" "jvm/**/*.kts" "buildSrc/**/*.kt" "buildSrc/**/*.kts" "examples/**/*.kt" "examples/**/*.kts" "crates/chunk-cli/templates/**/*.kt" "crates/chunk-cli/templates/**/*.kts" "*.kts" "!**/build/**" "!**/.chunk/**"
    buf format --write proto
    git ls-files -z --cached --others --exclude-standard -- '*.java' | xargs -0 google-java-format --aosp --replace
    pnpm fmt
    just --unstable --fmt

# Verify formatting without modifying files.
fmt-check:
    cargo fmt --all --check
    ktlint "jvm/**/*.kt" "jvm/**/*.kts" "buildSrc/**/*.kt" "buildSrc/**/*.kts" "examples/**/*.kt" "examples/**/*.kts" "crates/chunk-cli/templates/**/*.kt" "crates/chunk-cli/templates/**/*.kts" "*.kts" "!**/build/**" "!**/.chunk/**"
    buf format --diff --exit-code proto
    git ls-files -z --cached --others --exclude-standard -- '*.java' | xargs -0 google-java-format --aosp --dry-run --set-exit-if-changed
    pnpm fmt:check
    just --unstable --fmt --check

# Run linters.
lint:
    cargo clippy --workspace --all-targets -- -D warnings
    buf lint proto
    pnpm lint

# Regenerate `blood/sync` from `proto/`. `bproto` is built from Blood's own repository.
blood-proto:
    bproto generate --grpc --out blood/sync --proto-path proto chunk/sync/v1/core.proto chunk/sync/v1/gateway.proto chunk/sync/v1/jvm.proto chunk/minecraft/v1/gateway.proto

# Reject Rust dependencies whose licenses are not allowed in deny.toml.
licenses:
    cargo deny check licenses

# Type-check the embedded TypeScript SDK.
typecheck:
    pnpm install --frozen-lockfile
    pnpm typecheck

# Run the test suites.
test: toolchain
    pnpm test
    cargo test --workspace
    ./gradlew test
    examples/local/gradlew test
    examples/arena/gradlew test

# Build everything.
build: toolchain
    cargo build --workspace
    ./gradlew assemble
    examples/local/gradlew assemble

# Everything CI runs. Run before opening a PR.
ready: fmt-check lint licenses typecheck test build consumers

# Run an opt-in local workload benchmark (see crates/chunk-bench/README.md).
bench *args:
    cargo run --release --locked -p chunk-bench -- {{ args }}

# Create Java/Kotlin projects and build consumers from source-only scratch copies.
consumers: toolchain
    python3 scripts/check-consumers.py target/debug/chunk

# Build and run the complete local example. Ctrl-C stops its services and gameplay JVMs.
local *args: toolchain
    cargo run -p chunk-cli -- dev examples/local {{ args }}

# Operate on players connected to the local example.
players *args:
    cargo run -p chunk-cli -- players --control-file examples/local/.chunk/local/control.json {{ args }}

# Build the development CLI and install its pinned native TypeScript toolchain.
toolchain:
    cargo build -p chunk-cli
    pnpm install --frozen-lockfile
    node scripts/install-typescript.mjs

# Build a CLI SDK archive for this platform and separate JVM publications.
package-cli:
    pnpm install --frozen-lockfile
    cargo build --release --locked -p chunk-cli
    python3 scripts/package-sdk.py

# Build the environment image with podman or docker, tagged `localhost/chunk-environment:<workspace version>`.
image: (_image "chunk-environment" "crates/chunk-environment")

# Build the gateway image, tagged `localhost/chunk-gateway:<workspace version>`.
gateway-image: (_image "chunk-gateway" "crates/chunk-proxy")

# Build the management image, dashboard included, tagged `localhost/chunk-management:<workspace version>`.
management-image: (_image "chunk-management" "packages/management")

# Build the remote JVM runner image on a Java `java` runtime, tagged `localhost/chunk-jvm:<workspace version>-java<java>`.
jvm-image java="25": (_image "chunk-jvm" "crates/chunk-jvm" ("-java" + java) "--build-arg" ("JAVA_VERSION=" + java))

_image name directory suffix="" *args="":
    #!/usr/bin/env bash
    set -euo pipefail
    engine=$(command -v podman || command -v docker)
    version=$(just _version)
    "$engine" build -f "{{ directory }}/Dockerfile" -t "localhost/{{ name }}:$version{{ suffix }}" {{ args }} \
        --build-arg VERSION="$version" --build-arg REVISION="$(git rev-parse HEAD)" .

_version:
    @python3 -c 'import tomllib; print(tomllib.load(open("Cargo.toml", "rb"))["workspace"]["package"]["version"])'

# Validate the self-hosting compose bundle against `.env.example` with placeholder secrets.
compose-check:
    #!/usr/bin/env bash
    set -euo pipefail
    env_dir=$(mktemp -d)
    trap 'rm -rf "$env_dir"' EXIT
    sed 's/=$/=compose-check/' deploy/compose/.env.example >"$env_dir/.env"
    if command -v docker >/dev/null; then compose=(docker compose); else compose=(podman compose); fi
    "${compose[@]}" --env-file "$env_dir/.env" -f deploy/compose/compose.yaml config --quiet

# Deploy examples/local to the compose bundle through management and play it through the gateway with offline bots.
managed-smoke *args: toolchain
    python3 scripts/managed-smoke.py {{ args }}

# Upgrade a throwaway install from one build to another under offline bots, who must stay connected.
upgrade-smoke: image gateway-image management-image jvm-image toolchain
    #!/usr/bin/env bash
    set -euo pipefail
    engine=$(command -v podman || command -v docker)
    version=$(just _version)
    for build in 1 2; do
        for image in environment gateway management; do
            "$engine" tag "localhost/chunk-$image:$version" "localhost/chunk-$image:$version-smoke.$build"
        done
        "$engine" tag "localhost/chunk-jvm:$version-java25" "localhost/chunk-jvm:$version-smoke.$build-java25"
        CHUNK_RELEASE_VERSION="$version-smoke.$build" cargo build -p chunk-cli
        cp target/debug/chunk "target/debug/chunk-smoke-$build"
    done
    python3 scripts/upgrade-smoke.py target/debug/chunk-smoke-{1,2}

# Run a managed core whose JVM runs in the chunk-jvm image under podman, from a release of the local example.
jvm-e2e: toolchain (jvm-image "25")
    rm -rf target/jvm-e2e
    target/debug/chunk build --frozen examples/local --output target/jvm-e2e
    CHUNK_E2E_IMAGE="localhost/chunk-jvm:$(just _version)-java25" \
        CHUNK_E2E_RELEASE="$(realpath target/jvm-e2e/*.tar.gz)" \
        cargo test -p chunk-environment --lib runner_image -- --ignored --nocapture
