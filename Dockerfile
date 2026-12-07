# Build the headless service for Linux containers.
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
ENV RUSTYNEKO_DATA_DIR=/config \
    RUSTYNEKO_DOWNLOAD_DIR=/downloads \
    RUSTYNEKO_POLL_SECONDS=21600 \
    RUSTYNEKO_AUTO_DOWNLOAD=false \
    RUSTYNEKO_EXPORT_CBZ=true \
    RUSTYNEKO_REQUEST_DELAY_MS=1200 \
    RUSTYNEKO_WEEBCENTRAL_DELAY_MS=2500 \
    RUSTYNEKO_MANGADEX_DELAY_MS=1600 \
    RUSTYNEKO_MANGAPILL_DELAY_MS=1200 \
    RUSTYNEKO_KAGANE_DELAY_MS=20000 \
    RUSTYNEKO_MANGADOT_DELAY_MS=1200 \
    RUST_LOG=info
VOLUME ["/config", "/downloads"]
USER 10001:10001
EXPOSE 8765
ENTRYPOINT ["/usr/local/bin/rustyneko"]
CMD ["headless", "--bind", "0.0.0.0:8765"]
