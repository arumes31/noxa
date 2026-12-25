# Go, Rust and rust-anything in one image, for running rust/tools/parity.sh locally:
#   docker build -t noxa-rust-tools rust/tools
#   docker run --rm -v "$PWD:/src" -w /src noxa-rust-tools rust/tools/parity.sh
FROM golang:1.27.5-bookworm
ENV RUSTUP_HOME=/usr/local/rustup CARGO_HOME=/usr/local/cargo PATH=/usr/local/cargo/bin:$PATH
RUN curl -sSf https://sh.rustup.rs | sh -s -- -y --profile minimal --default-toolchain 1.100.1 -c rustfmt -c clippy \
 && cargo install rust-anything --version 6.4.0 --locked \
 && rm -rf /usr/local/cargo/registry
