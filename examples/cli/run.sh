#!/usr/bin/env bash
set -euo pipefail

ROOT_DIR="$(cd "$(dirname "$0")/../.." && pwd)"
SILT_BIN="${SILT_BIN:-}"

if [[ -z "$SILT_BIN" ]]; then
  if [[ -x "$ROOT_DIR/target/release/silt" ]]; then
    SILT_BIN="$ROOT_DIR/target/release/silt"
  elif [[ -x "$ROOT_DIR/target/debug/silt" ]]; then
    SILT_BIN="$ROOT_DIR/target/debug/silt"
  else
    echo "Building silt CLI..."
    cargo build -p silt-cli --manifest-path "$ROOT_DIR/Cargo.toml"
    SILT_BIN="$ROOT_DIR/target/debug/silt"
  fi
fi

TMP_DIR="$(mktemp -d)"
trap 'rm -rf "$TMP_DIR"' EXIT
INDEX_PATH="$TMP_DIR/catalog.silt"

echo "=== 1. Build encrypted-by-default .silt snapshot from examples/data/catalog.jsonl ==="
"$SILT_BIN" build \
  --config "$ROOT_DIR/docker/examples/schema.toml" \
  --source "$ROOT_DIR/examples/data/catalog.jsonl" \
  --out "$INDEX_PATH"

KEY_PATH="${INDEX_PATH}.key"

echo ""
echo "=== 2. Inspect metadata and verify full AEAD + CRC32C checksum ==="
"$SILT_BIN" inspect --verify --key-file "$KEY_PATH" "$INDEX_PATH"

echo ""
echo '=== 3. Japanese kana folding + facets + price range: q="まぐかっぷ" ==='
"$SILT_BIN" query --key-file "$KEY_PATH" "$INDEX_PATH" '{
  "q": "まぐかっぷ",
  "filter": { "price_yen": { "lte": 4000 } },
  "facets": ["category_id", "brand_id"],
  "limit": 10
}'

echo ""
echo '=== 4. Typo tolerance ("mabcook") with score explain ==='
"$SILT_BIN" query --key-file "$KEY_PATH" "$INDEX_PATH" '{
  "q": "mabcook",
  "limit": 5,
  "explain": true
}'

echo ""
echo '=== 5. Exact model number ("WH-1000XM5") ==='
"$SILT_BIN" query --key-file "$KEY_PATH" "$INDEX_PATH" '{
  "q": "WH-1000XM5",
  "limit": 5
}'
