# syntax=docker/dockerfile:1.10

# 1) Cross-build stage (pin @sha256 digest before production release)
FROM --platform=$BUILDPLATFORM rust:1.100.1-bookworm AS builder

ARG TARGETARCH
WORKDIR /src
SHELL ["/bin/bash", "-o", "pipefail", "-c"]

# Install cross-build prerequisites (pin zig & cargo-zigbuild hashes in CI release workflow)
# hadolint ignore=DL3008
RUN apt-get update && apt-get install -y --no-install-recommends \
      ca-certificates curl xz-utils binutils \
    && rm -rf /var/lib/apt/lists/* \
    && rustup target add \
      x86_64-unknown-linux-musl \
      aarch64-unknown-linux-musl \
      x86_64-unknown-linux-gnu \
      aarch64-unknown-linux-gnu

# Expect zig & cargo-zigbuild installed in builder toolchain layer or CI image
COPY rust-toolchain.toml Cargo.toml ./
COPY crates ./crates

# Build static musl CLI + glibc 2.28 compatible SQLite extension
RUN --mount=type=cache,target=/usr/local/cargo/registry     --mount=type=cache,target=/src/target     set -eu;     case "$TARGETARCH" in       amd64) MUSL="x86_64-unknown-linux-musl";  GNU="x86_64-unknown-linux-gnu.2.28" ;;       arm64) MUSL="aarch64-unknown-linux-musl"; GNU="aarch64-unknown-linux-gnu.2.28" ;;       *) echo "unsupported arch: $TARGETARCH" >&2; exit 1 ;;     esac;     cargo zigbuild --release --target "$MUSL" -p silt-cli;     cargo zigbuild --profile release-ext --target "$GNU" -p silt-sqlite;     install -D -m 0555 "target/${MUSL}/release/silt" /out/usr/local/bin/silt;     install -D -m 0555 "target/${GNU%%.*}/release-ext/libsilt.so" /out/usr/local/lib/libsilt.so

# Fail the build if unexpected dynamic libraries leak into libsilt.so
RUN set -eu;     deps="$(readelf -d /out/usr/local/lib/libsilt.so | grep NEEDED || true)";     echo "$deps";     if echo "$deps" | grep -Ev 'libc\.so\.6|libgcc_s\.so\.1|libm\.so\.6|libdl\.so\.2|libpthread\.so\.0|ld-linux'; then       echo "unexpected shared library dependency detected" >&2;       exit 1;     fi

# 2) Final minimal artifact image (zero OS, zero shell, minimal attack surface)
FROM scratch AS artifact
LABEL org.opencontainers.image.title="silt"       org.opencontainers.image.description="Read-only mmap search engine & SQLite extension"       org.opencontainers.image.licenses="MIT OR Apache-2.0"

COPY --from=builder --chown=0:0 --chmod=0555 /out/usr/local/bin/silt /usr/local/bin/silt
COPY --from=builder --chown=0:0 --chmod=0555 /out/usr/local/lib/libsilt.so /usr/local/lib/libsilt.so

USER 65532:65532
ENTRYPOINT ["/usr/local/bin/silt"]
