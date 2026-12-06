# syntax=docker/dockerfile:1.7
#
# Coterie production image.
#
# Three stages:
#   1. css-builder  — downloads Tailwind CLI and produces static/style.css
#   2. rust-builder — compiles the release binary, with a dependency
#                     caching layer so day-to-day rebuilds skip the
#                     dependency compile (Rust's slow part)
#   3. runtime      — debian-slim with ca-certificates, non-root user,
#                     binary + static assets only
#
# Build:   docker build -t coterie:latest .
# Run:     docker run --rm -p 8080:8080 \
#            --env-file .env \
#            -v coterie-data:/data \
#            coterie:latest
#
# The container expects:
#   - a writable volume mounted at /data (SQLite file + uploads)
#   - .env (or equivalent envs) with COTERIE__* settings
# It does NOT do TLS — put Caddy / a load balancer in front.

# ---------------------------------------------------------------------
# Stage 1: Tailwind CSS
# ---------------------------------------------------------------------
FROM alpine:3.20 AS css-builder
ARG TAILWIND_VERSION=3.4.17
# SHA-256 of the v3.4.17 binaries, from the sha256sums.txt published with
# that release. Change them together with TAILWIND_VERSION (and the
# copies in the Makefile).
ARG TAILWIND_SHA256_AMD64=7d24f7fa191d2193b78cd5f5a42a6093e14409521908529f42d80b11fde1f1d4
ARG TAILWIND_SHA256_ARM64=69b1378b8133192d7d2feb12a116fa12d035594f58db3eff215879e4ad8cf39b
ARG TARGETARCH

RUN apk add --no-cache curl ca-certificates

# Map docker buildx TARGETARCH to Tailwind's release naming.
# linux/amd64 → linux-x64; linux/arm64 → linux-arm64.
RUN set -eux; \
    case "$TARGETARCH" in \
        amd64) TW_ARCH=linux-x64; TW_SHA256="$TAILWIND_SHA256_AMD64" ;; \
        arm64) TW_ARCH=linux-arm64; TW_SHA256="$TAILWIND_SHA256_ARM64" ;; \
        *) echo "Unsupported TARGETARCH: $TARGETARCH" >&2; exit 1 ;; \
    esac; \
    curl -fsSL -o /usr/local/bin/tailwindcss \
        "https://github.com/tailwindlabs/tailwindcss/releases/download/v${TAILWIND_VERSION}/tailwindcss-${TW_ARCH}"; \
    echo "${TW_SHA256}  /usr/local/bin/tailwindcss" | sha256sum -c -; \
    chmod +x /usr/local/bin/tailwindcss

WORKDIR /work
COPY tailwind.config.js ./
COPY static/input.css static/input.css
COPY templates ./templates
RUN tailwindcss -i static/input.css -o static/style.css --minify

# ---------------------------------------------------------------------
# Stage 2: Rust build
# ---------------------------------------------------------------------
# Cargo.lock pins crates that need edition 2024 and declare rust-version
# up to 1.89, so the toolchain has to be at least that. `--locked` means
# the lockfile is not rewritten to suit an older compiler; raise this
# when a dependency update raises the floor.
FROM rust:1.99-bookworm AS rust-builder

# Coterie is fully rustls (sqlx, reqwest, lettre, async-stripe all
# configured to use rustls + ring). No system OpenSSL link, so the
# build needs nothing beyond what the base image already provides.
# pkg-config still useful for future deps that probe for system libs.
RUN apt-get update \
    && apt-get install -y --no-install-recommends pkg-config \
    && rm -rf /var/lib/apt/lists/*

WORKDIR /build

# --- Dependency cache layer ---
# Copy ONLY manifest + lockfile, fabricate the source tree the manifest
# refers to, build it. This produces a layer with all crates.io deps
# compiled. Subsequent rebuilds reuse it as long as Cargo.toml /
# Cargo.lock don't change.
COPY Cargo.toml Cargo.lock ./
# The manifest is a workspace and deploy/coterie-provision is a member:
# cargo refuses to load the workspace — to build anything in it — unless
# every member's manifest is there, and a file exists for each target
# that manifest declares. Only the manifest is copied. Nothing from that
# crate is compiled into the image (`--bin coterie` builds the root
# package only), so its targets are stubbed like the root's, and editing
# its sources does not rebuild this layer. The member's stubs stay for
# the real build below, which loads the same workspace.
COPY deploy/coterie-provision/Cargo.toml ./deploy/coterie-provision/Cargo.toml
# One stub per target the manifests name: the root's [lib] and [[bin]]s,
# the member's [lib], [[bin]] and each [[test]].
RUN mkdir -p src/bin deploy/coterie-provision/src deploy/coterie-provision/tests \
    && echo "fn main() {}" > src/main.rs \
    && echo "" > src/lib.rs \
    && echo "fn main() {}" > src/bin/seed.rs \
    && echo "fn main() {}" > src/bin/create_admin.rs \
    && echo "fn main() {}" > deploy/coterie-provision/src/main.rs \
    && echo "" > deploy/coterie-provision/src/lib.rs \
    && for t in $(sed -n '/^\[\[test\]\]/,/^$/s/^name = "\(.*\)"$/\1/p' \
           deploy/coterie-provision/Cargo.toml); do \
           echo "" > "deploy/coterie-provision/tests/$t.rs"; \
       done \
    && cargo build --release --locked --bin coterie \
    && rm -rf src

# --- Real build ---
COPY src ./src
COPY migrations ./migrations
COPY templates ./templates
# Touch entrypoints so cargo doesn't think they're stale-but-cached
RUN touch src/main.rs src/lib.rs src/bin/seed.rs \
    && cargo build --release --locked --bin coterie

# ---------------------------------------------------------------------
# Stage 3: Runtime
# ---------------------------------------------------------------------
FROM debian:bookworm-slim AS runtime

RUN apt-get update \
    && apt-get install -y --no-install-recommends \
        ca-certificates \
        tini \
    && rm -rf /var/lib/apt/lists/* \
    && groupadd --system --gid 10001 coterie \
    && useradd --system --uid 10001 --gid coterie --no-create-home \
        --home-dir /app --shell /usr/sbin/nologin coterie \
    && mkdir -p /app /data \
    && chown coterie:coterie /data

WORKDIR /app

# /app is root's, as /opt/coterie is on a host install: the server reads
# its binary and assets and writes only to /data.
COPY --from=rust-builder /build/target/release/coterie /app/coterie
# The whole static tree (static/js and the rest), then the stylesheet
# built above over it. The css-builder stage holds only input.css and
# style.css, so copying its static/ alone ships an image with no
# JavaScript. .dockerignore keeps a host-built style.css out of the
# context.
COPY static /app/static
COPY --from=css-builder /work/static/style.css /app/static/style.css

USER coterie

# Default data directory inside the container. The startup code
# auto-detects this via /.dockerenv / CONTAINER, but pin it explicitly
# so behaviour matches whether the host uses /.dockerenv or not (e.g.
# Podman rootless writes a different sentinel).
ENV CONTAINER=1
ENV COTERIE__SERVER__DATA_DIR=/data
ENV COTERIE__SERVER__HOST=0.0.0.0

VOLUME ["/data"]
EXPOSE 8080

# tini reaps zombies and forwards signals so SIGTERM from the
# orchestrator gets a graceful shutdown instead of a kill -9.
ENTRYPOINT ["/usr/bin/tini", "--", "/app/coterie"]
