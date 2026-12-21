# syntax=docker/dockerfile:1.10

# 1) Native multi-arch builder stage (run via `docker buildx` for linux/amd64, linux/arm64)
FROM rust:1.100.1-bookworm AS builder

ARG TARGETARCH
WORKDIR /src
SHELL ["/bin/bash", "-euo", "pipefail", "-c"]

# hadolint ignore=DL3008
RUN apt-get update && apt-get install -y --no-install-recommends \
      musl-tools binutils \
    && rm -rf /var/lib/apt/lists/* \
    && case "${TARGETARCH:-amd64}" in \
         amd64) MUSL_TARGET="x86_64-unknown-linux-musl" ;; \
         arm64) MUSL_TARGET="aarch64-unknown-linux-musl" ;; \
         *) echo "unsupported TARGETARCH=${TARGETARCH}" >&2; exit 1 ;; \
       esac \
    && rustup target add "${MUSL_TARGET}"

COPY rust-toolchain.toml Cargo.toml Cargo.lock ./
COPY crates ./crates
COPY sdks/rust ./sdks/rust

# Build static musl CLI (`silt`) + glibc cdylib SQLite extension (`libsilt.so`)
RUN --mount=type=cache,target=/usr/local/cargo/registry \
    --mount=type=cache,target=/src/target \
    case "${TARGETARCH:-amd64}" in \
      amd64) MUSL_TARGET="x86_64-unknown-linux-musl" ;; \
      arm64) MUSL_TARGET="aarch64-unknown-linux-musl" ;; \
      *) echo "unsupported TARGETARCH=${TARGETARCH}" >&2; exit 1 ;; \
    esac \
    && CC_x86_64_unknown_linux_musl=musl-gcc \
       CC_aarch64_unknown_linux_musl=musl-gcc \
       cargo build --release --locked --target "${MUSL_TARGET}" -p silt-cli \
    && cargo build --profile release-ext --locked -p silt-sqlite \
    && install -D -m 0555 "target/${MUSL_TARGET}/release/silt" /out/usr/local/bin/silt \
    && install -D -m 0555 "target/release-ext/libsilt.so" /out/usr/local/lib/libsilt.so

# Verify static CLI has zero dynamic dependencies and libsilt.so only links allowed glibc libs
RUN file_needed="$(readelf -d /out/usr/local/bin/silt | grep NEEDED || true)" \
    && if [ -n "${file_needed}" ]; then \
         echo "silt CLI is not statically linked: ${file_needed}" >&2; \
         exit 1; \
       fi \
    && deps="$(readelf -d /out/usr/local/lib/libsilt.so | grep NEEDED || true)" \
    && echo "${deps}" \
    && if echo "${deps}" | grep -Ev 'libc\.so\.6|libgcc_s\.so\.1|libm\.so\.6|libdl\.so\.2|libpthread\.so\.0|ld-linux'; then \
         echo "unexpected shared library dependency detected in libsilt.so" >&2; \
         exit 1; \
       fi

# 2) Final minimal artifact image (zero OS, zero shell, minimal attack surface)
FROM scratch AS artifact
LABEL org.opencontainers.image.title="silt" \
      org.opencontainers.image.description="Read-only mmap search engine & SQLite extension" \
      org.opencontainers.image.licenses="MIT OR Apache-2.0" \
      org.opencontainers.image.source="https://github.com/shiroemons/sqlite-silt"

COPY --from=builder --chown=0:0 --chmod=0555 /out/usr/local/bin/silt /usr/local/bin/silt
COPY --from=builder --chown=0:0 --chmod=0555 /out/usr/local/lib/libsilt.so /usr/local/lib/libsilt.so

USER 65532:65532
ENTRYPOINT ["/usr/local/bin/silt"]
