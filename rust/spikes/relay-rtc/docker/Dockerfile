# Test environment for the relay spike: Node + Chromium system libraries
# (Playwright image), Go for the baseline, Rust for the relay.
FROM golang:1.27.5-bookworm AS go
FROM mcr.microsoft.com/playwright:v1.65.2-noble
COPY --from=go /usr/local/go /usr/local/go
RUN apt-get update && apt-get install -y --no-install-recommends build-essential pkg-config curl ca-certificates rsync && rm -rf /var/lib/apt/lists/*
ENV RUSTUP_HOME=/opt/rustup CARGO_HOME=/opt/cargo
RUN curl -sSf https://sh.rustup.rs | sh -s -- -y --profile minimal --default-toolchain stable
ENV PATH=/opt/cargo/bin:/usr/local/go/bin:$PATH GOPATH=/go GOCACHE=/go/cache GOFLAGS=-buildvcs=false CARGO_TARGET_DIR=/cargo-target
