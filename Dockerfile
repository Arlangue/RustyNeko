# Build a small headless-only binary for NAS deployment.
FROM rust:1-bookworm AS builder
WORKDIR /src
COPY Cargo.toml Cargo.lock ./
COPY native/Cargo.toml native/Cargo.toml
COPY native/src native/src
RUN cargo build --release --locked --no-default-features -p rustyneko

FROM debian:bookworm-slim AS runtime
RUN apt-get update && apt-get install -y --no-install-recommends ca-certificates \
    && rm -rf /var/lib/apt/lists/* \
    && groupadd --gid 10001 rustyneko \
    && useradd --uid 10001 --gid rustyneko --no-create-home --shell /usr/sbin/nologin rustyneko \
    && mkdir -p /config /downloads \
    && chown -R rustyneko:rustyneko /config /downloads
COPY --from=builder /src/target/release/rustyneko /usr/local/bin/rustyneko
ENV HAKUNEKO_DATA_DIR=/config \
    HAKUNEKO_DOWNLOAD_DIR=/downloads \
    HAKUNEKO_POLL_SECONDS=900 \
    HAKUNEKO_AUTO_DOWNLOAD=true \
    HAKUNEKO_EXPORT_CBZ=true \
    HAKUNEKO_REQUEST_DELAY_MS=1200 \
    RUST_LOG=info
VOLUME ["/config", "/downloads"]
USER 10001:10001
EXPOSE 8765
ENTRYPOINT ["/usr/local/bin/rustyneko"]
CMD ["headless", "--bind", "0.0.0.0:8765"]
