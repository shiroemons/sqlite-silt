#!/usr/bin/env bash
# Build Android JNI shared libraries (`libsilt_ffi.so`) for arm64-v8a, armeabi-v7a, and x86_64
# into `sdks/android/src/main/jniLibs/<abi>/libsilt_ffi.so`.
#
# Enforces 16 KB ELF page alignment (`-Wl,-z,max-page-size=16384`) for Android 15+ / Google Play.
#
# Prerequisites:
#   - Android NDK r27+ (`ANDROID_NDK_HOME` set)
#   - `cargo install cargo-ndk`
#   - `rustup target add aarch64-linux-android armv7-linux-androideabi x86_64-linux-android`
set -euo pipefail

ROOT_DIR="$(cd "$(dirname "${BASH_SOURCE[0]}")/.." && pwd)"
JNI_LIBS_DIR="${ROOT_DIR}/sdks/android/src/main/jniLibs"
ANDROID_PLATFORM="${ANDROID_PLATFORM:-24}"
PROFILE="release-ext"

if ! command -v cargo-ndk >/dev/null 2>&1; then
  echo "error: cargo-ndk is required (install via: cargo install cargo-ndk)" >&2
  exit 1
fi

TARGETS=(
  "aarch64-linux-android"
  "armv7-linux-androideabi"
  "x86_64-linux-android"
)

INSTALLED="$(rustup target list --installed)"
for t in "${TARGETS[@]}"; do
  if ! echo "${INSTALLED}" | grep -qx "${t}"; then
    echo "Installing missing Rust target: ${t}"
    rustup target add "${t}"
  fi
done

mkdir -p "${JNI_LIBS_DIR}"

echo "==> Building Android JNI libraries (API ${ANDROID_PLATFORM}, 16 KB page-aligned)..."
RUSTFLAGS="${RUSTFLAGS:-} -C link-arg=-Wl,-z,max-page-size=16384" \
cargo ndk \
  --manifest-path "${ROOT_DIR}/Cargo.toml" \
  -p "${ANDROID_PLATFORM}" \
  -t arm64-v8a \
  -t armeabi-v7a \
  -t x86_64 \
  -o "${JNI_LIBS_DIR}" \
  build \
  --package silt-ffi \
  --profile "${PROFILE}"

echo "Done: ${JNI_LIBS_DIR}"
find "${JNI_LIBS_DIR}" -name 'libsilt_ffi.so' -exec ls -lh {} +
