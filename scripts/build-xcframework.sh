#!/usr/bin/env bash
# Build an Apple universal XCFramework (`sdks/swift/Artifacts/SiltFFI.xcframework`)
# covering iOS / iPadOS devices, iOS / iPadOS Simulator (arm64 + x86_64), and macOS (arm64 + x86_64).
#
# Prerequisites (macOS with full Xcode installed):
#   rustup target add aarch64-apple-ios aarch64-apple-ios-sim x86_64-apple-ios \
#                     aarch64-apple-darwin x86_64-apple-darwin
set -euo pipefail

ROOT_DIR="$(cd "$(dirname "${BASH_SOURCE[0]}")/.." && pwd)"
OUT_DIR="${ROOT_DIR}/sdks/swift/Artifacts"
XCFRAMEWORK_PATH="${OUT_DIR}/SiltFFI.xcframework"
HEADER_DIR="${ROOT_DIR}/crates/silt-ffi/include"
PROFILE="release-ext"

TARGETS=(
  "aarch64-apple-ios"
  "aarch64-apple-ios-sim"
  "x86_64-apple-ios"
  "aarch64-apple-darwin"
  "x86_64-apple-darwin"
)

echo "==> Checking Rust targets..."
INSTALLED="$(rustup target list --installed)"
for t in "${TARGETS[@]}"; do
  if ! echo "${INSTALLED}" | grep -qx "${t}"; then
    echo "Installing missing Rust target: ${t}"
    rustup target add "${t}"
  fi
done

echo "==> Building static libraries for iOS, iOS Simulator, and macOS..."
for t in "${TARGETS[@]}"; do
  echo "  -> cargo build -p silt-ffi --no-default-features --features mmap --profile ${PROFILE} --target ${t}"
  cargo build \
    --manifest-path "${ROOT_DIR}/Cargo.toml" \
    -p silt-ffi \
    --no-default-features \
    --features mmap \
    --profile "${PROFILE}" \
    --target "${t}"
done

TMP_DIR="$(mktemp -d)"
trap 'rm -rf "${TMP_DIR}"' EXIT

mkdir -p "${TMP_DIR}/ios-sim" "${TMP_DIR}/macos" "${OUT_DIR}"

echo "==> Creating universal (fat) static libraries with lipo..."
lipo -create \
  "${ROOT_DIR}/target/aarch64-apple-ios-sim/${PROFILE}/libsilt_ffi.a" \
  "${ROOT_DIR}/target/x86_64-apple-ios/${PROFILE}/libsilt_ffi.a" \
  -output "${TMP_DIR}/ios-sim/libsilt_ffi.a"

lipo -create \
  "${ROOT_DIR}/target/aarch64-apple-darwin/${PROFILE}/libsilt_ffi.a" \
  "${ROOT_DIR}/target/x86_64-apple-darwin/${PROFILE}/libsilt_ffi.a" \
  -output "${TMP_DIR}/macos/libsilt_ffi.a"

echo "==> Syncing C header into Swift package..."
cp "${HEADER_DIR}/silt.h" "${ROOT_DIR}/sdks/swift/Sources/CSilt/include/silt.h"

echo "==> Packaging ${XCFRAMEWORK_PATH}..."
rm -rf "${XCFRAMEWORK_PATH}"
xcodebuild -create-xcframework \
  -library "${ROOT_DIR}/target/aarch64-apple-ios/${PROFILE}/libsilt_ffi.a" \
  -headers "${HEADER_DIR}" \
  -library "${TMP_DIR}/ios-sim/libsilt_ffi.a" \
  -headers "${HEADER_DIR}" \
  -library "${TMP_DIR}/macos/libsilt_ffi.a" \
  -headers "${HEADER_DIR}" \
  -output "${XCFRAMEWORK_PATH}"

echo "Done: ${XCFRAMEWORK_PATH}"
