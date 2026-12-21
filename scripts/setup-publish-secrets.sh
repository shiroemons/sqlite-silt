#!/usr/bin/env bash
# Manage crates.io, npm, and RubyGems publish tokens via 1Password CLI (`op`)
# and sync them directly into GitHub Actions secrets (`gh secret set`) without
# ever printing secret values to stdout or storing them in the repository.
#
# Usage:
#   scripts/setup-publish-secrets.sh status   # Check 1Password items & GitHub secrets
#   scripts/setup-publish-secrets.sh init     # Prompt (hidden) to store tokens in 1Password, then sync
#   scripts/setup-publish-secrets.sh sync     # Pipe tokens from 1Password directly to GitHub Secrets
#   scripts/setup-publish-secrets.sh trigger  # Dispatch release.yml with publish_packages=true
set -euo pipefail

OP_ACCOUNT="${OP_ACCOUNT:-my.1password.com}"
OP_VAULT="${OP_VAULT:-Personal}"
GH_REPO="${GH_REPO:-shiroemons/sqlite-silt}"

ITEM_CRATES="${OP_ITEM_CRATES:-crates.io API Token (sqlite-silt)}"
ITEM_NPM="${OP_ITEM_NPM:-npm Access Token (sqlite-silt)}"
ITEM_RUBYGEMS="${OP_ITEM_RUBYGEMS:-RubyGems API Key (sqlite-silt)}"

require_cmd() {
  if ! command -v "$1" >/dev/null 2>&1; then
    echo "error: required command '$1' not found in PATH" >&2
    exit 1
  fi
}

op_item_exists() {
  local title="$1"
  op item get "$title" --vault "$OP_VAULT" --account "$OP_ACCOUNT" --format=json >/dev/null 2>&1
}

op_read_credential() {
  local title="$1"
  op item get "$title" --vault "$OP_VAULT" --account "$OP_ACCOUNT" --fields label=credential --reveal 2>/dev/null | tr -d '\r\n'
}

op_credential_present() {
  local title="$1"
  local val
  val="$(op_read_credential "$title" || true)"
  [ -n "$val" ]
}

op_create_or_update_token() {
  local title="$1"
  local url="$2"
  local label="$3"

  if op_credential_present "$title"; then
    echo "  [exists] 1Password item '${title}' already has a credential (skipping prompt)"
    return 0
  fi

  echo ""
  echo ">>> ${label}"
  echo "    Token page: ${url}"
  printf "    Paste token (hidden; leave empty to skip): "
  local token=""
  IFS= read -rs token
  echo ""

  if [ -z "$token" ]; then
    echo "  [skipped] ${label}"
    return 0
  fi

  if op_item_exists "$title"; then
    # Update existing placeholder item without exposing the token in argv.
    op item get "$title" --vault "$OP_VAULT" --account "$OP_ACCOUNT" --format=json \
      | SECRET_TOKEN="$token" python3 -c '
import json, os, sys
item = json.load(sys.stdin)
updated = False
for field in item.get("fields", []):
    if field.get("id") == "credential" or field.get("label") == "credential":
        field["value"] = os.environ["SECRET_TOKEN"]
        updated = True
        break
if not updated:
    item.setdefault("fields", []).append(
        {"id": "credential", "type": "CONCEALED", "label": "credential", "value": os.environ["SECRET_TOKEN"]}
    )
json.dump(item, sys.stdout)
' | op item edit "$title" --vault "$OP_VAULT" --account "$OP_ACCOUNT" - >/dev/null
  else
    # Pass token via environment variable into python stdin -> `op item create -`
    # so the secret never appears in argv (`ps`) or shell history.
    SECRET_TOKEN="$token" ITEM_TITLE="$title" ITEM_URL="$url" python3 -c '
import json, os, sys
template = {
    "title": os.environ["ITEM_TITLE"],
    "category": "API_CREDENTIAL",
    "urls": [{"primary": True, "href": os.environ["ITEM_URL"]}],
    "fields": [
        {"id": "credential", "type": "CONCEALED", "label": "credential", "value": os.environ["SECRET_TOKEN"]}
    ],
}
json.dump(template, sys.stdout)
' | op item create --vault "$OP_VAULT" --account "$OP_ACCOUNT" - >/dev/null
  fi

  unset token
  echo "  [saved] 1Password item '${title}' in vault '${OP_VAULT}'"
}

sync_one_secret() {
  local title="$1"
  local secret_name="$2"

  if ! op_item_exists "$title"; then
    echo "  [missing] 1Password item '${title}' -> ${secret_name} not synced"
    return 1
  fi

  if ! op_credential_present "$title"; then
    echo "  [empty]   1Password item '${title}' has an empty credential -> ${secret_name} not synced"
    return 1
  fi

  op_read_credential "$title" \
    | gh secret set "$secret_name" --repo "$GH_REPO"
  echo "  [synced]  ${secret_name} <- 1Password '${OP_VAULT}/${title}'"
  return 0
}

cmd_status() {
  require_cmd op
  require_cmd gh

  echo "=== 1Password (${OP_ACCOUNT} / vault: ${OP_VAULT}) ==="
  for entry in \
    "${ITEM_CRATES}|CARGO_REGISTRY_TOKEN" \
    "${ITEM_NPM}|NPM_TOKEN" \
    "${ITEM_RUBYGEMS}|RUBYGEMS_API_KEY"
  do
    local title="${entry%%|*}"
    local secret_name="${entry##*|}"
    if op_credential_present "$title"; then
      echo "  [ready]   ${title} (-> ${secret_name})"
    elif op_item_exists "$title"; then
      echo "  [empty]   ${title} (placeholder created; paste token into 'credential')"
    else
      echo "  [missing] ${title} (-> ${secret_name})"
    fi
  done

  echo ""
  echo "=== GitHub Actions Secrets (${GH_REPO}) ==="
  gh secret list --repo "$GH_REPO"
}

cmd_init() {
  require_cmd op
  require_cmd gh
  require_cmd python3

  echo "Initializing publish tokens in 1Password (vault: ${OP_VAULT})..."
  op_create_or_update_token \
    "$ITEM_CRATES" \
    "https://crates.io/settings/tokens/new" \
    "crates.io API Token (scopes: publish-new, publish-update)"
  op_create_or_update_token \
    "$ITEM_NPM" \
    "https://www.npmjs.com/settings/~/tokens" \
    "npm Granular Access Token (Read & Write for @shiroemons/*, bypass 2FA for CI)"
  op_create_or_update_token \
    "$ITEM_RUBYGEMS" \
    "https://rubygems.org/profile/api_keys/new" \
    "RubyGems API Key (scope: Push rubygem)"

  echo ""
  cmd_sync
}

cmd_sync() {
  require_cmd op
  require_cmd gh

  echo "Syncing tokens from 1Password (${OP_VAULT}) to GitHub Secrets (${GH_REPO})..."
  local missing=0
  sync_one_secret "$ITEM_CRATES" "CARGO_REGISTRY_TOKEN" || missing=$((missing + 1))
  sync_one_secret "$ITEM_NPM" "NPM_TOKEN" || missing=$((missing + 1))
  sync_one_secret "$ITEM_RUBYGEMS" "RUBYGEMS_API_KEY" || missing=$((missing + 1))

  if [ "$missing" -gt 0 ]; then
    echo ""
    echo "${missing} secret(s) missing in 1Password. Run 'scripts/setup-publish-secrets.sh init' to add them." >&2
    exit 1
  fi
}

cmd_trigger() {
  require_cmd gh
  echo "Triggering release.yml (publish_packages=true) on ${GH_REPO}..."
  gh workflow run release.yml --repo "$GH_REPO" -f publish_packages=true
  echo "Triggered. Track progress with: gh run list --repo ${GH_REPO} --workflow release.yml --limit 3"
}

case "${1:-status}" in
  status)  cmd_status ;;
  init)    cmd_init ;;
  sync)    cmd_sync ;;
  trigger) cmd_trigger ;;
  *)
    echo "Usage: $0 {status|init|sync|trigger}" >&2
    exit 2
    ;;
esac
