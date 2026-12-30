# The environment image: core machines run its default command, function runners `chunk-runner` and cells
# `chunk-cell`.
# Build from the repository root: `just image`.
ARG RUST_VERSION=1.98.1

FROM docker.io/library/rust:${RUST_VERSION}-trixie AS build
ARG RUST_VERSION
# rusqlite generates its SQLite bindings with libclang.
RUN apt-get update \
    && apt-get install -y --no-install-recommends libclang-dev \
    && rm -rf /var/lib/apt/lists/*
WORKDIR /src
COPY . .
RUN grep -qx "channel = \"$RUST_VERSION\"" rust-toolchain.toml \
    || { echo "RUST_VERSION $RUST_VERSION does not match rust-toolchain.toml" >&2; exit 1; }
# The target cache outlives any one source tree and cargo judges freshness by mtime, so the workspace's sources
# are touched to always rebuild its own crates.
RUN --mount=type=cache,target=/usr/local/cargo/registry \
    --mount=type=cache,target=/usr/local/cargo/git \
    --mount=type=cache,target=/src/target,sharing=locked \
    find crates proto -type f -exec touch {} + \
    && cargo build --release --locked -p chunk-environment -p chunk-runner -p chunk-cell \
    && cp target/release/chunk-environment target/release/chunk-runner target/release/chunk-cell /usr/local/bin/ \
    && mkdir /data
RUN --mount=type=cache,target=/usr/local/cargo/registry \
    --mount=type=cache,target=/usr/local/cargo/git \
    python3 scripts/rust-notices.py --package chunk-environment --package chunk-runner --package chunk-cell \
    > THIRD_PARTY_LICENSES

FROM gcr.io/distroless/cc-debian13:nonroot
ARG VERSION
ARG REVISION
LABEL org.opencontainers.image.title="chunk-environment" \
      org.opencontainers.image.description="Environment process running core, the function runner and the cell agent" \
      org.opencontainers.image.source="https://github.com/chunkzero/chunk" \
      org.opencontainers.image.licenses="FSL-1.1-MIT" \
      org.opencontainers.image.version="${VERSION}" \
      org.opencontainers.image.revision="${REVISION}"
COPY --from=build /src/LICENSE.md /src/THIRD_PARTY_LICENSES /usr/share/licenses/chunk/
COPY --from=build /usr/local/bin/chunk-environment /usr/local/bin/chunk-runner /usr/local/bin/chunk-cell \
    /usr/local/bin/
COPY --from=build --chown=65532:65532 /data /data
ENV CHUNK_STATE=/data
VOLUME /data
# Core's network listener as management binds it, and the function runner's port. Control binds loopback.
EXPOSE 7070 25570
CMD ["/usr/local/bin/chunk-environment"]
