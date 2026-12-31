# syntax=docker/dockerfile:1.24.0@sha256:87999aa3d42bdc6bea60565083ee17e86d1f3339802f543c0d03998580f9cb89
# =============================================================================
# noxa - voice/video server
# =============================================================================
# Multi-stage build:
#   1. mobile       - builds the standalone PWA into /out/web/app
#   2. rust-sysroot - target-arch musl headers/libs for cross-compilation
#   3. builder      - compiles stripped Rust server and operator binaries
#   4. notices      - licence texts of the Rust crates in those binaries
#   5. speech*      - sherpa-onnx TTS CLI, Supertonic 3 model, private glibc
#   6. runtime      - minimal Alpine 3.25 image running as a non-root user
# =============================================================================

# -----------------------------------------------------------------------------
# Mobile web app stage: builds mobile/ into /out/web/app (served under /app/)
# -----------------------------------------------------------------------------
FROM --platform=$BUILDPLATFORM node:24.12.0-alpine3.22@sha256:4f4a059445c5a6ef2b9d169d9afde176301263178141fc05ba657dab1c84f9a7 AS mobile

WORKDIR /src/mobile
COPY mobile/package.json mobile/package-lock.json ./
RUN --mount=type=cache,target=/root/.npm npm ci --no-audit --no-fund
COPY mobile/ ./
# Modules shared with the desktop frontend.
COPY shared/ /src/shared/
# Shared, hash-checked protocol core used by the standalone PWA adapter.
COPY internal/e2ee/ratchet/core.wasm internal/e2ee/ratchet/THIRD_PARTY_LICENSES.txt /src/internal/e2ee/ratchet/
# Third-party notices of the encrypted-media worker and the app bundle (vite.config.js).
COPY tools/media-e2ee-notices.mjs tools/frontend-notices.mjs /src/tools/
RUN npx vite build --outDir /out/web/app && npx vite build -c vite.sw.config.js --outDir /out/web/app

# -----------------------------------------------------------------------------
# Target-architecture musl sysroot for cross-compiling C dependencies
# (aws-lc-sys) without running rustc under QEMU emulation.
# -----------------------------------------------------------------------------
FROM alpine:3.25@sha256:deacde40308b959536d03736c06b3d40e090189155a25fe244ec5c606cf9dc2e AS rust-sysroot
RUN apk add --no-cache musl-dev libgcc libgcc-static

# -----------------------------------------------------------------------------
# Rust builder stage (pinned to rust/rust-toolchain.toml 1.100.1 on Alpine 3.25)
# -----------------------------------------------------------------------------
FROM --platform=$BUILDPLATFORM rust:1.100.1-alpine@sha256:1906bb6dd3d6de828a5b0707f06fb35c1f1de4e79c3bceb0193df54e7caa6d32 AS builder

ARG BUILDARCH
ARG TARGETARCH

# Version metadata is normally injected via --build-arg by Make/CI. A direct
# Docker build has no .git directory, so the build falls back to a deterministic
# hash of the copied source tree computed by noxa-cmd-version.
ARG NOXA_VERSION=""
ARG NOXA_COMMIT=""
ARG NOXA_DIRTY="false"
ARG NOXA_BUILD_DATE=""
ARG NOXA_UPDATE_REPO="arumes31/noxa"

RUN set -eu; \
    apk add --no-cache cmake make perl; \
    if [ "${TARGETARCH}" != "${BUILDARCH}" ]; then \
      apk add --no-cache clang lld llvm; \
      case "${TARGETARCH}" in \
        amd64) rustup target add x86_64-unknown-linux-musl ;; \
        arm64) rustup target add aarch64-unknown-linux-musl ;; \
        *) echo "unsupported TARGETARCH: ${TARGETARCH}" >&2; exit 1 ;; \
      esac; \
    fi

COPY --from=rust-sysroot /usr/include /sysroot/usr/include
COPY --from=rust-sysroot /usr/lib /sysroot/usr/lib
COPY --from=rust-sysroot /lib /sysroot/lib

WORKDIR /src

# Copy only what the Rust server/operator workspace needs: VERSION (repo root
# marker alongside rust/Cargo.toml for noxa-cmd-version fallback), SQL
# migrations embedded by noxa-store/build.rs, and the rust/ workspace itself.
COPY VERSION ./
COPY internal/store/migrations ./internal/store/migrations
COPY rust ./rust

RUN --mount=type=cache,id=noxa-cargo-registry-${TARGETARCH},sharing=locked,target=/usr/local/cargo/registry \
    --mount=type=cache,id=noxa-cargo-git-${TARGETARCH},sharing=locked,target=/usr/local/cargo/git \
    --mount=type=cache,id=noxa-cargo-target-${TARGETARCH},sharing=locked,target=/cargo-target \
    set -eu; \
    case "${TARGETARCH}" in \
      amd64) RUST_TARGET="x86_64-unknown-linux-musl"; CLANG_TARGET="x86_64-alpine-linux-musl" ;; \
      arm64) RUST_TARGET="aarch64-unknown-linux-musl"; CLANG_TARGET="aarch64-alpine-linux-musl" ;; \
      *) echo "unsupported TARGETARCH: ${TARGETARCH}" >&2; exit 1 ;; \
    esac; \
    export CARGO_TARGET_DIR=/cargo-target; \
    export RUSTUP_TOOLCHAIN="${RUST_VERSION}"; \
    cd /src/rust; \
    if [ -z "${NOXA_VERSION}" ]; then \
      cargo build --release --locked -p noxa-cmd-version; \
      NOXA_VERSION="$(/cargo-target/release/noxa-cmd-version -root /src -format version)"; \
    fi; \
    export NOXA_VERSION NOXA_COMMIT NOXA_DIRTY NOXA_BUILD_DATE NOXA_UPDATE_REPO; \
    export CARGO_PROFILE_RELEASE_STRIP=symbols; \
    if [ "${TARGETARCH}" != "${BUILDARCH}" ]; then \
      TARGET_ENV="$(printf '%s' "${RUST_TARGET}" | tr '-' '_')"; \
      TARGET_UPPER="$(printf '%s' "${TARGET_ENV}" | tr 'a-z' 'A-Z')"; \
      export "CC_${TARGET_ENV}=clang"; \
      export "CXX_${TARGET_ENV}=clang++"; \
      export "AR_${TARGET_ENV}=llvm-ar"; \
      export "CFLAGS_${TARGET_ENV}=--target=${CLANG_TARGET} --sysroot=/sysroot"; \
      export "CXXFLAGS_${TARGET_ENV}=--target=${CLANG_TARGET} --sysroot=/sysroot"; \
      export "CARGO_TARGET_${TARGET_UPPER}_LINKER=clang"; \
      export "CARGO_TARGET_${TARGET_UPPER}_RUSTFLAGS=-C target-feature=+crt-static -C link-arg=--target=${CLANG_TARGET} -C link-arg=--sysroot=/sysroot -C link-arg=-fuse-ld=lld"; \
    else \
      export RUSTFLAGS="-C target-feature=+crt-static"; \
    fi; \
    cargo build --release --locked --target "${RUST_TARGET}" \
      -p noxa-cmd-server --bin noxa-server \
      -p noxa-cmd-migrate --bin noxa-migrate \
      -p noxa-cmd-adduser --bin noxa-adduser \
      -p noxa-cmd-role-setup --bin noxa-role-setup; \
    mkdir -p /out; \
    cp "/cargo-target/${RUST_TARGET}/release/noxa-server" /out/noxa; \
    cp "/cargo-target/${RUST_TARGET}/release/noxa-migrate" /out/migrate; \
    cp "/cargo-target/${RUST_TARGET}/release/noxa-adduser" /out/adduser; \
    cp "/cargo-target/${RUST_TARGET}/release/noxa-role-setup" /out/role-setup

# -----------------------------------------------------------------------------
# Notices stage: licence texts of all third-party crates. The server has every
# crate of the operator binaries. Only manifests go in, so that its layer stays
# cached until a dependency changes; Cargo wants a source file beside each.
# -----------------------------------------------------------------------------
FROM --platform=$BUILDPLATFORM rust:1.100.1-alpine@sha256:1906bb6dd3d6de828a5b0707f06fb35c1f1de4e79c3bceb0193df54e7caa6d32 AS notices
RUN apk add --no-cache curl
WORKDIR /src
COPY --parents rust/Cargo.toml rust/Cargo.lock rust/crates/*/Cargo.toml rust/tools/notices.sh rust/tools/notices ./
RUN set -eu; \
    for crate in rust/crates/*; do mkdir "$crate/src"; touch "$crate/src/lib.rs" "$crate/src/main.rs"; done; \
    sh rust/tools/notices.sh noxa-cmd-server /out/THIRD_PARTY_LICENSES.txt \
      x86_64-unknown-linux-musl aarch64-unknown-linux-musl

# -----------------------------------------------------------------------------
# Speech engine stage: the sherpa-onnx TTS CLI and the Supertonic 3 int8 model
# for spoken names (noxa-speechnames), pinned in tools/voices/ST13.json.
# -----------------------------------------------------------------------------
FROM --platform=$BUILDPLATFORM alpine:3.25@sha256:deacde40308b959536d03736c06b3d40e090189155a25fe244ec5c606cf9dc2e AS speech
ARG TARGETARCH
RUN apk add --no-cache curl jq bzip2
COPY tools/voices/ST13.json /tmp/ST13.json
RUN set -eu; cd /tmp; \
    curl -fsSL -o runtime.tar.bz2 "$(jq -er ".runtime.server_archives.$TARGETARCH.url" ST13.json)"; \
    echo "$(jq -er ".runtime.server_archives.$TARGETARCH.sha256" ST13.json)  runtime.tar.bz2" | sha256sum -c -; \
    curl -fsSL -o model.tar.bz2 "$(jq -er .model.archive_url ST13.json)"; \
    echo "$(jq -er .model.archive_sha256 ST13.json)  model.tar.bz2" | sha256sum -c -; \
    mkdir -p runtime model /out/lib /out/model; \
    tar -xjf runtime.tar.bz2 -C runtime --strip-components=1; \
    tar -xjf model.tar.bz2 -C model --strip-components=1; \
    cp runtime/bin/sherpa-onnx-offline-tts /out/; \
    cp runtime/lib/libonnxruntime.so /out/lib/; \
    jq -er '.model.files | to_entries[] | .value + "  model/" + .key' ST13.json | sha256sum -c -; \
    for file in $(jq -er '.model.files | keys[]' ST13.json); do cp "model/$file" /out/model/; done; \
    cp model/LICENSE /out/model/LICENSE-MIT

# The sherpa-onnx CLI is built for glibc; the runtime image is musl. Its glibc
# and C++ runtime come from this pinned Debian image and are used only by
# docker/speech/tts.sh through the explicit loader. The stage only copies
# files, so the arm64 build stays cheap under emulation.
FROM debian:bookworm-slim@sha256:8fc23199a66929a35c183c2592c022cd5a99f07fd512fc0e1b9cee4b7329fe2c AS speech-glibc
RUN set -eu; triplet=$(uname -m)-linux-gnu; mkdir -p /out/lib; \
    case "$(uname -m)" in x86_64) loader=/lib64/ld-linux-x86-64.so.2 ;; aarch64) loader=/lib/ld-linux-aarch64.so.1 ;; *) exit 1 ;; esac; \
    cp -L "$loader" /out/lib/ld.so; \
    for lib in libc.so.6 libm.so.6 libdl.so.2 libpthread.so.0 librt.so.1 libgcc_s.so.1; do cp -L "/lib/$triplet/$lib" /out/lib/; done; \
    cp -L "/usr/lib/$triplet/libstdc++.so.6" /out/lib/; \
    for pkg in libc6 libgcc-s1 libstdc++6; do cp "/usr/share/doc/$pkg/copyright" "/out/lib/COPYRIGHT-$pkg"; done

# -----------------------------------------------------------------------------
# Runtime stage
# -----------------------------------------------------------------------------
FROM alpine:3.25@sha256:deacde40308b959536d03736c06b3d40e090189155a25fe244ec5c606cf9dc2e AS runtime

# ca-certificates: required for outbound TLS (e.g. HTTPS clients, webhooks).
# tzdata:         required for proper timezone handling in logs/scheduling.
# wget:           used by the HEALTHCHECK below.
# Require the patched OpenSSL libraries even when the pinned base contains older
# packages. Keep upgrades scoped to these libraries and their package dependencies.
# The FFmpeg floor (security release 8.1.4) also keeps a cached layer from
# shipping an older build.
RUN apk add --no-cache --upgrade ca-certificates tzdata wget 'ffmpeg>=8.1.4-r0' \
    'libcrypto3>=3.5.8-r0' 'libssl3>=3.5.8-r0' \
    'busybox>=1.38.0-r13' 'busybox-binsh>=1.38.0-r13' 'ssl_client>=1.38.0-r13'

# Create a non-root user/group with a fixed UID for predictable permissions.
# uid 10001 avoids clashes with common alpine system users.
RUN addgroup -S -g 10001 noxa \
    && adduser  -S -G noxa -u 10001 -h /home/noxa noxa

# Data directories for uploaded files, avatars/icons, and recordings. The
# compose stack mounts a named volume at /data; creating it here (owned by
# the runtime user) makes fresh volumes initialize with the right ownership
# even with read_only rootfs + cap_drop.
RUN mkdir -p /data/files /data/recordings \
    && chown -R 10001:10001 /data

# Copy the compiled binaries from the builder stage.
COPY --from=builder --chown=10001:10001 /out/noxa /out/noxa
COPY --from=builder --chown=10001:10001 /out/adduser /out/role-setup /out/migrate /out/
COPY --from=notices /out/THIRD_PARTY_LICENSES.txt /out/
# The mobile web app; web.app_dir defaults to ./web/app relative to /.
COPY --from=mobile --chown=10001:10001 /out/web/app /web/app
# Spoken names engine (read-only; clips are written under /data).
COPY --from=speech /out /opt/noxa-speech
COPY --from=speech-glibc /out/lib /opt/noxa-speech/lib
COPY --chmod=0555 docker/speech/tts.sh /opt/noxa-speech/tts
COPY docker/speech/*-LICENSE.txt /opt/noxa-speech/licenses/
COPY --chmod=0555 --chown=10001:10001 scripts/secret-env.sh /usr/local/lib/noxa/secret-env.sh
COPY --chmod=0555 --chown=10001:10001 scripts/noxa-entrypoint.sh /usr/local/bin/noxa-entrypoint.sh

# Drop privileges: run as the non-root noxa user.
USER 10001:10001

# Expose the service ports:
#   12333/tcp  - TLS control channel
#   12333/udp  - control channel over QUIC
#   12334/udp  - UDP keepalive/media support
#   12335/tcp  - ServerQuery admin/bot text protocol
#   12336/tcp  - file transfer (token-authorized)
#   12337/tcp  - health/readiness HTTP endpoint (/healthz, /readyz)
#   12338/tcp  - gRPC signaling/control (loopback-only by default)
#   12339/tcp  - ServerQuery over SSH (disabled by default)
#   12342/tcp  - mobile web app and WebSocket control (web.enabled; behind HTTPS)
EXPOSE 12333/tcp 12333/udp 12334/udp 12335/tcp 12336/tcp 12337/tcp 12338/tcp 12339/tcp 12342/tcp

# Liveness probe against the health endpoint. The HTTPS retry covers
# health_tls_enabled: the self-signed control certificate cannot be verified
# here, and a loopback probe needs no peer authentication.
HEALTHCHECK --interval=30s --timeout=5s --start-period=10s --retries=3 \
    CMD ["/bin/sh", "-c", "wget -qO- http://127.0.0.1:12337/healthz || wget -qO- --no-check-certificate https://127.0.0.1:12337/healthz"]

STOPSIGNAL SIGTERM

ENTRYPOINT ["/usr/local/bin/noxa-entrypoint.sh"]
CMD ["/out/noxa"]
