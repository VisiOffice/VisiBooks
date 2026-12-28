# syntax=docker/dockerfile:1

FROM rust:1-bookworm AS builder
WORKDIR /src

COPY Cargo.toml Cargo.lock ./
COPY crates ./crates

RUN --mount=type=cache,id=visibooks-cargo-registry,target=/usr/local/cargo/registry \
    --mount=type=cache,id=visibooks-cargo-git,target=/usr/local/cargo/git \
    --mount=type=cache,id=visibooks-target,target=/src/target \
    cargo build --release --locked -p visibooks-server -p visibooks-import-rails && \
    install -Dm755 /src/target/release/visibooks /out/visibooks-server && \
    install -Dm755 /src/target/release/visibooks-import-rails /out/visibooks-import-rails

FROM debian:bookworm-slim AS runtime

# ca-certificates: TLS roots for OIDC sign-in and optional outbound HTTPS
# curl: Docker HEALTHCHECK against /health
# poppler-utils: pdftotext and pdfinfo for receipt PDF text extraction
RUN apt-get update && \
    apt-get install -y --no-install-recommends \
      ca-certificates \
      curl \
      poppler-utils && \
    rm -rf /var/lib/apt/lists/*

RUN groupadd --system --gid 10001 visibooks && \
    useradd --system --uid 10001 --gid visibooks --home-dir /var/lib/visibooks --create-home --shell /usr/sbin/nologin visibooks && \
    mkdir -p /var/lib/visibooks/blobs && \
    chown -R visibooks:visibooks /var/lib/visibooks

COPY --from=builder /out/visibooks-server /usr/local/bin/visibooks-server
COPY --from=builder /out/visibooks-import-rails /usr/local/bin/visibooks-import-rails
RUN ln -s /usr/local/bin/visibooks-server /usr/local/bin/visibooks

USER visibooks:visibooks
WORKDIR /var/lib/visibooks

ENV BIND=0.0.0.0:8090 \
    RUST_LOG=info \
    VISIBOOKS_LOG_FORMAT=json \
    VISIBOOKS_OUTBOUND=off \
    VISIBOOKS_STORAGE_BACKEND=local \
    VISIBOOKS_STORAGE_DIR=/var/lib/visibooks/blobs

EXPOSE 8090

HEALTHCHECK --interval=15s --timeout=5s --start-period=15s --retries=3 \
    CMD ["curl", "-fsS", "http://127.0.0.1:8090/health"]

CMD ["visibooks-server"]
