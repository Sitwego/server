# ---------- BUILD STAGE ----------
ARG debian_ver=bookworm 
FROM debian:${debian_ver} AS chef
RUN apt-get update && apt-get install -y --no-install-recommends \
    build-essential \
    cmake \ 
    clang \
    gcc \
    ninja-build \
    curl \
    git \
    libssl-dev \
    pkg-config \
    ca-certificates \
    wget \
    libpq-dev \
    librdkafka-dev \
    && update-ca-certificates && \
    apt-get clean && rm -rf /var/lib/apt/lists/*

# Install Rust toolchain
#
# The channel is a dated nightly (see rust-toolchain.toml) because
# .cargo/config.toml passes `-Z threads=8`, which stable rejects.
#
# Anchored to the start of the line: a bare `grep 'channel'` also matches the
# explanatory comments in rust-toolchain.toml, which yields two lines and feeds
# garbage to --default-toolchain.
COPY rust-toolchain.toml ./
RUN curl --proto '=https' --tlsv1.2 -sSf https://sh.rustup.rs | \
    sh -s -- -y --profile minimal --default-toolchain $(grep -E '^[[:space:]]*channel' rust-toolchain.toml | sed 's/.*"\(.*\)".*/\1/')
ENV PATH="/root/.cargo/bin:${PATH}"

# Install cargo-chef
RUN cargo install cargo-chef

WORKDIR /usr/src/api

# ---------- PLANNER STAGE ----------
FROM chef AS planner
COPY . .
RUN cargo chef prepare --recipe-path recipe.json

# ---------- COOKER STAGE ----------
FROM chef AS builder

# Nightly build flags for the image.
#
# Defaulted rather than left empty for two reasons:
#
#  1. RUSTFLAGS as an env var *replaces* `build.rustflags` from
#     .cargo/config.toml, it does not append to it. An empty ENV RUSTFLAGS
#     still counts as set, so leaving this blank silently dropped the
#     `-Z threads=8` the config file asks for.
#  2. This ENV applies to both `cargo chef cook` and the `cargo build` below.
#     RUSTFLAGS is part of cargo's fingerprint, so if the two stages disagree
#     every cached dependency is rebuilt and cargo-chef buys us nothing. One
#     value set here keeps them identical.
#
# Override for a one-off build with --build-arg rust_flags="...", but keep
# `-Z threads=8` in the value unless you also drop it from .cargo/config.toml.
ARG rust_flags="-Z threads=8"
ENV RUSTFLAGS=$rust_flags
WORKDIR /usr/src/api

COPY --from=planner /usr/src/api/recipe.json recipe.json
# CHANGED: Added --release for consistency
RUN cargo chef cook --release --recipe-path recipe.json
COPY . .
 # ADDED: Strip binary to reduce size
RUN cargo build --bin api --release && \
    strip /usr/src/api/target/release/api

# ---------- RUNTIME STAGE ----------
FROM debian:${debian_ver}-slim AS runtime

LABEL maintainer="bizz.john@yahoo.com"
LABEL org.opencontainers.image.source="https://github.com/Sitwego/backend"

# Install runtime dependencies
RUN apt-get update && apt-get install -y --no-install-recommends \
    ca-certificates \
    libpq5 \
    librdkafka1 \
    libssl3 \
    curl \
    jq \
    && update-ca-certificates && \
    mkdir -p /app/data && \
    chown -R nobody:nogroup /app/data && \
    apt-get clean && rm -rf /var/lib/apt/lists/*

# Copy the binary
COPY --from=builder /usr/src/api/target/release/api /usr/local/bin/api
# COPY --from=builder /usr/src/api/.env /app/.env

# Copy migrations directory to expected path
COPY packages/api/migrations /usr/src/api/packages/api/migrations
RUN chown -R nobody:nogroup /usr/src/api/packages/api
# Run as non-root user
USER nobody:nogroup

# Feature flags, on by default in the image.
#
# Both fields are `#[serde(default)]` in the config, and `bool` defaults to
# false — so an image without these starts with discounts and driver payouts
# silently switched OFF, which looks like a code fault rather than a missing
# variable. Ordinary ENV, so `docker run -e`, compose and the orchestrator all
# still override them.
ENV PROMOTIONS_ENABLED=true \
    PAYOUTS_ENABLED=true

# Expose port and add health check
EXPOSE 8090
HEALTHCHECK --interval=30s --timeout=3s \
    CMD curl -f http://localhost:8090 || exit 1

ENTRYPOINT ["/usr/local/bin/api"]
