# syntax=docker/dockerfile:1
# The spike's own build image. It is deliberately separate from
# .devcontainer/: the PipeWire crate needs C headers and libclang at
# build time, and nothing that builds andris may acquire them.
FROM debian:trixie

# pkg-config, libpipewire and libspa serve libspa-sys's system-deps
# probe; clang and libclang serve its bindgen. curl and ca-certificates
# are for rustup only.
RUN apt-get update && apt-get install -y --no-install-recommends \
    build-essential \
    pkg-config \
    curl \
    ca-certificates \
    libpipewire-0.3-dev \
    libspa-0.2-dev \
    clang \
    libclang-dev \
    && rm -rf /var/lib/apt/lists/*

# Rust under /build, world-writable, so the container can run as the
# invoking user and still write the cargo cache mounted beneath it.
RUN mkdir -p /build && chmod 777 /build
ENV CARGO_HOME=/build/.cargo
ENV RUSTUP_HOME=/build/.rustup
RUN umask 0000 && curl --proto '=https' --tlsv1.2 -sSf https://sh.rustup.rs | \
    sh -s -- -y --default-toolchain 1.89.0 --profile minimal \
    --component rustfmt --component clippy
ENV PATH="/build/.cargo/bin:${PATH}"

RUN rustc --version && cargo --version && pkg-config --modversion libpipewire-0.3 libspa-0.2
