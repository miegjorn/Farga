FROM rust:1.90-slim AS builder
RUN apt-get update && apt-get install -y --no-install-recommends pkg-config libssl-dev && rm -rf /var/lib/apt/lists/*
WORKDIR /app
COPY . .
RUN cargo build --release --bin farga-server

FROM debian:bookworm-slim
RUN apt-get update && apt-get install -y --no-install-recommends ca-certificates curl && rm -rf /var/lib/apt/lists/*
COPY --from=builder /app/target/release/farga-server /usr/local/bin/farga-server
# Seed docs are copied to /app/docs; initContainer seeds PVC on first run.
COPY docs/ /app/docs/
# Self-consistent image-only defaults (the server's own defaults are relative paths).
# The Helm chart overrides both with /data/docs and /data/farga.db on the PVC.
WORKDIR /app
RUN mkdir -p /data
ENV FARGA_DOCS=/app/docs \
    FARGA_DB=/data/farga.db
EXPOSE 7500
ENTRYPOINT ["farga-server"]
