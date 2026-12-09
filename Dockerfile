# ==============================================================================
# Multi-Stage Dockerfile for Draft VCS & DraftMultiverse Server ('dft server')
# ==============================================================================
# Security note: For reproducible production builds, pin both base images below
# to immutable SHA-256 digests (e.g. `FROM rust:slim-bookworm@sha256:<digest>`
# and `FROM debian:bookworm-slim@sha256:<digest>`).

# Stage 1: Build Environment (using modern Rust toolchain)
FROM rust:slim-bookworm AS builder

WORKDIR /usr/src/draft

# Install build dependencies
RUN apt-get update && apt-get install -y --no-install-recommends \
    pkg-config \
    && rm -rf /var/lib/apt/lists/*

# Copy workspace manifest and source trees
COPY Cargo.toml Cargo.lock SKILL.md ./
COPY crates ./crates
COPY scripts ./scripts

# Build release binaries
RUN cargo build --release -p daft-cli

# Stage 2: Minimal Production Runtime
# Pin to an explicit digest (`debian:bookworm-slim@sha256:...`) in production.
FROM debian:bookworm-slim

RUN apt-get update && apt-get install -y --no-install-recommends \
    ca-certificates \
    curl \
    git \
    && rm -rf /var/lib/apt/lists/*

# Create dedicated unprivileged service account and persistent data directory
RUN groupadd --system --gid 10001 dft \
    && useradd --system --uid 10001 --gid dft --home-dir /data --shell /usr/sbin/nologin dft \
    && mkdir -p /data \
    && chown -R dft:dft /data

# Install Draft binaries into system PATH
COPY --from=builder /usr/src/draft/target/release/dft /usr/local/bin/dft
RUN chmod 0755 /usr/local/bin/dft \
    && ln -s /usr/local/bin/dft /usr/local/bin/draft \
    && ln -s /usr/local/bin/dft /usr/local/bin/drf

WORKDIR /data

# Expose DraftMultiverse HTTP Port
EXPOSE 3333

# Environment defaults
# IMPORTANT: Always provide a strong `DFT_ADMIN_PASS` at runtime (e.g. via
# `docker run -e DFT_ADMIN_PASS=...` or secret manager) instead of relying on
# any built-in fallback credential. Never bake secrets into the image.
ENV DFT_HOST=0.0.0.0
ENV DFT_PORT=3333
ENV DFT_DATA_DIR=/data

# Run as non-root user
USER dft:dft

# Container healthcheck against the local DraftMultiverse HTTP health endpoint
HEALTHCHECK --interval=30s --timeout=5s --start-period=10s --retries=3 \
    CMD curl -fsS "http://127.0.0.1:${DFT_PORT:-3333}/api/health" || exit 1

# Default entrypoint: Run Multi-Workspace DraftMultiverse Server + Web UI
# Reads DFT_HOST, DFT_PORT, and DFT_DATA_DIR from the environment.
CMD ["dft", "server"]
