# syntax=docker/dockerfile:1.7

# Build the headless service for Linux containers.
# Base images are pinned by digest on 2026-12-07. Refresh them with Dependabot
# or `docker buildx imagetools inspect` when a new toolchain/base is needed.
FROM rust:1-bookworm@sha256:e8e9a26557403bec5a37ba8b0c3f57ec0992f984ade7dee820071ab418a86b85 AS builder
WORKDIR /src
# Dependency-warming layer: manifests, build script and assets plus a throwaway
# `main.rs`, so editing `native/src` no longer invalidates the compiled
# dependency graph kept in the BuildKit cache mounts below.
COPY Cargo.toml Cargo.lock ./
COPY native/Cargo.toml native/Cargo.toml
COPY native/build.rs native/build.rs
COPY native/assets native/assets
RUN mkdir -p native/src && printf 'fn main() {}\n' > native/src/main.rs
RUN --mount=type=cache,target=/usr/local/cargo/registry \
    --mount=type=cache,target=/src/target \
    cargo build --release --locked --no-default-features -p rustyneko

# Real sources: only the crate itself is recompiled and relinked against the
# dependencies prepared above.
COPY native/src native/src
# Docker preserves source mtimes from the build context. Touch the real sources
# so Cargo cannot mistake them for older than the stub build and skip relinking.
RUN find native/src -type f -exec touch {} +
# The `/src/target` cache mount masks `target/` inside this layer, so the binary
# is staged in `/out` during the same RUN and the runtime stage copies it from
# there.
RUN --mount=type=cache,target=/usr/local/cargo/registry \
    --mount=type=cache,target=/src/target \
    cargo build --release --locked --no-default-features -p rustyneko \
    && mkdir -p /out \
    && cp target/release/rustyneko /out/rustyneko

FROM debian:bookworm-slim@sha256:e67eeead736ff7bbe258ef088bff683635c561b1fcfefad0806c1df4ab49ce0e AS runtime
RUN apt-get update && apt-get install -y --no-install-recommends ca-certificates curl \
    && rm -rf /var/lib/apt/lists/* \
    && groupadd --gid 10001 rustyneko \
    && useradd --uid 10001 --gid rustyneko --no-create-home --shell /usr/sbin/nologin rustyneko \
    && mkdir -p /config /downloads \
    && chown -R rustyneko:rustyneko /config /downloads
COPY --from=builder /out/rustyneko /usr/local/bin/rustyneko
ENV RUSTYNEKO_DATA_DIR=/config \
    RUSTYNEKO_DOWNLOAD_DIR=/downloads \
    RUSTYNEKO_POLL_SECONDS=21600 \
    RUSTYNEKO_AUTO_DOWNLOAD=false \
    RUSTYNEKO_EXPORT_CBZ=true \
    RUSTYNEKO_REQUEST_DELAY_MS=1200 \
    RUSTYNEKO_WEEBCENTRAL_DELAY_MS=2500 \
    RUSTYNEKO_MANGADEX_DELAY_MS=1600 \
    RUSTYNEKO_MANGAPILL_DELAY_MS=1200 \
    RUSTYNEKO_MANGADOT_DELAY_MS=1200 \
    RUST_LOG=info
VOLUME ["/config", "/downloads"]
USER 10001:10001
EXPOSE 8765
# /healthz is public and does not require the optional API token.
HEALTHCHECK --interval=30s --timeout=5s --start-period=15s --retries=3 \
    CMD ["curl", "--noproxy", "*", "-fsS", "http://127.0.0.1:8765/healthz"]
ENTRYPOINT ["/usr/local/bin/rustyneko"]
CMD ["headless", "--bind", "0.0.0.0:8765"]
