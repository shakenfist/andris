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

# Rust under /build, because the container runs as the invoking user and
# HOME has to be a path that exists for every uid. Only CARGO_HOME itself is
# made writable by them, for the .package-cache lock cargo takes beside the
# registry mounted into it. The toolchain stays 0755 and root-owned: a build
# that could rewrite rustc is a weaker base than the read-only checkout and
# --network none that build.sh compiles under.
RUN mkdir -p /build
ENV CARGO_HOME=/build/.cargo
ENV RUSTUP_HOME=/build/.rustup
RUN curl --proto '=https' --tlsv1.2 -sSf https://sh.rustup.rs | \
    sh -s -- -y --default-toolchain 1.89.0 --profile minimal \
    --component rustfmt --component clippy \
    && chmod 0777 /build/.cargo
ENV PATH="/build/.cargo/bin:${PATH}"

RUN rustc --version && cargo --version && pkg-config --modversion libpipewire-0.3 libspa-0.2
