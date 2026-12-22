#!/bin/sh
# Install the prebuilt `silt` CLI (and optionally the SQLite loadable extension)
# on macOS (Apple Silicon / Intel) and Linux (amd64 / arm64).
#
# Usage:
#   curl -fsSL https://raw.githubusercontent.com/shiroemons/sqlite-silt/main/scripts/install.sh | sh
#
# Optional environment variables:
#   SILT_VERSION      Release tag (e.g. v0.6.0) or "latest" (default: latest)
#   SILT_INSTALL_DIR  Destination bin directory (default: $HOME/.local/bin)
#   SILT_INSTALL_EXT  Set to "1" to also install libsilt.dylib / libsilt.so
#   SILT_LIB_DIR      Destination lib directory when SILT_INSTALL_EXT=1 (default: $HOME/.local/lib)
#   SILT_REPO         GitHub repository (default: shiroemons/sqlite-silt)
set -eu

REPO="${SILT_REPO:-shiroemons/sqlite-silt}"
VERSION="${SILT_VERSION:-latest}"
INSTALL_DIR="${SILT_INSTALL_DIR:-${HOME}/.local/bin}"
INSTALL_EXT="${SILT_INSTALL_EXT:-0}"
LIB_DIR="${SILT_LIB_DIR:-${HOME}/.local/lib}"

need_cmd() {
  if ! command -v "$1" >/dev/null 2>&1; then
    echo "error: required command '$1' not found" >&2
    exit 1
  fi
}

need_cmd curl
need_cmd tar
need_cmd mktemp

UNAME_S="$(uname -s)"
case "${UNAME_S}" in
  Darwin)
    OS="macos"
    EXT_FILE="libsilt.dylib"
    ;;
  Linux)
    OS="linux"
    EXT_FILE="libsilt.so"
    ;;
  *)
    echo "error: unsupported OS '${UNAME_S}'. On Windows, use scripts/install.ps1." >&2
    exit 1
    ;;
esac

UNAME_M="$(uname -m)"
case "${UNAME_M}" in
  arm64|aarch64)
    ARCH="arm64"
    ;;
  x86_64|amd64)
    ARCH="amd64"
    ;;
  *)
    echo "error: unsupported architecture '${UNAME_M}' (supported: arm64, amd64)" >&2
    exit 1
    ;;
esac

ARCHIVE="silt-${OS}-${ARCH}.tar.gz"
if [ "${VERSION}" = "latest" ]; then
  BASE_URL="https://github.com/${REPO}/releases/latest/download"
else
  case "${VERSION}" in
    v*) TAG="${VERSION}" ;;
    *)  TAG="v${VERSION}" ;;
  esac
  BASE_URL="https://github.com/${REPO}/releases/download/${TAG}"
fi

TMP_DIR="$(mktemp -d)"
trap 'rm -rf "${TMP_DIR}"' EXIT INT TERM

echo "Downloading ${ARCHIVE} (${VERSION})..."
curl -fL --retry 3 --retry-delay 2 -o "${TMP_DIR}/${ARCHIVE}" "${BASE_URL}/${ARCHIVE}"
curl -fL --retry 3 --retry-delay 2 -o "${TMP_DIR}/${ARCHIVE}.sha256" "${BASE_URL}/${ARCHIVE}.sha256"

echo "Verifying SHA256 checksum..."
EXPECTED_HASH="$(awk '{print $1}' "${TMP_DIR}/${ARCHIVE}.sha256" | tr 'A-F' 'a-f')"
if command -v sha256sum >/dev/null 2>&1; then
  ACTUAL_HASH="$(sha256sum "${TMP_DIR}/${ARCHIVE}" | awk '{print $1}' | tr 'A-F' 'a-f')"
elif command -v shasum >/dev/null 2>&1; then
  ACTUAL_HASH="$(shasum -a 256 "${TMP_DIR}/${ARCHIVE}" | awk '{print $1}' | tr 'A-F' 'a-f')"
else
  echo "error: neither sha256sum nor shasum is available to verify checksum" >&2
  exit 1
fi

if [ -z "${EXPECTED_HASH}" ] || [ "${EXPECTED_HASH}" != "${ACTUAL_HASH}" ]; then
  echo "error: SHA256 mismatch for ${ARCHIVE} (expected ${EXPECTED_HASH}, got ${ACTUAL_HASH})" >&2
  exit 1
fi

tar -xzf "${TMP_DIR}/${ARCHIVE}" -C "${TMP_DIR}"

mkdir -p "${INSTALL_DIR}"
cp "${TMP_DIR}/silt" "${INSTALL_DIR}/silt"
chmod 0755 "${INSTALL_DIR}/silt"
echo "Installed silt to ${INSTALL_DIR}/silt"

if [ "${INSTALL_EXT}" = "1" ] && [ -f "${TMP_DIR}/${EXT_FILE}" ]; then
  mkdir -p "${LIB_DIR}"
  cp "${TMP_DIR}/${EXT_FILE}" "${LIB_DIR}/${EXT_FILE}"
  chmod 0755 "${LIB_DIR}/${EXT_FILE}"
  echo "Installed ${EXT_FILE} to ${LIB_DIR}/${EXT_FILE}"
fi

"${INSTALL_DIR}/silt" --version

case ":${PATH}:" in
  *":${INSTALL_DIR}:"*) ;;
  *)
    echo ""
    echo "Add ${INSTALL_DIR} to your PATH to run 'silt' directly:"
    echo "  export PATH=\"${INSTALL_DIR}:\$PATH\""
    ;;
esac
