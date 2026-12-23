# Silt Security & Data Protection Guide

This document describes Silt's security architecture, its honest threat model regarding **internal data extraction**, and the concrete controls built into `silt-engine`, `silt serve`, `silt-sqlite`, and `silt-ffi` (iOS, iPadOS, macOS, and Android).

---

## 1. Honest Threat Model: Can Internal Data Be Extracted?

Understanding where the `.silt` file lives determines what an attacker can extract:

### A. `.silt` File Encryption by Default (`SILTENC\0` v1)
Starting with encrypted-by-default `silt build`, every generated `.silt` file is wrapped in an authenticated **`XChaCha20-Poly1305` (64 KiB STREAM)** envelope (`SILTENC\0` v1):
- **32-byte raw key mode (default, HKDF-SHA256)**: `silt build` automatically generates a fresh CSPRNG 256-bit key into `<out>.key` (`0600` permissions) unless `--key-file` / `--key-hex` / `SILT_KEY` is provided.
- **Passphrase mode (Argon2id)**: `silt build --passphrase ...` derives the key using OWASP baseline Argon2id (`m = 19 MiB, t = 2, p = 1`).
- **No plaintext on disk during the build**: `silt build` encrypts in memory and writes only the encrypted file. It replaces an existing index in one step, after everything has succeeded, so a failed build or a wrong key leaves the old file in place.
- **Plaintext opt-out**: Pass `--no-encrypt` to emit a plaintext `SILTIDX\0` v1 file for large server-side `mmap` deployments where OS-level disk encryption (LUKS / Cloud KMS) is used.
- **Zeroize on Close**: Decrypted index payloads live strictly in RAM inside `zeroize::Zeroizing<Vec<u8>>` — plaintext never touches disk and is wiped from memory when `close()` / `drop` runs.

**Important Security Boundary for App-Bundled `.silt` Files**:
- **Mode 1 (Recommended — High Security)**: Bundle the encrypted `.silt` file in the iOS/Android/macOS app, and **fetch the 32-byte key from your authenticated server on first login, storing it in iOS Keychain / Android Keystore**. Because no key exists anywhere inside `.ipa` / `.apk` / `.app`, unpacking the app binary yields zero plaintext; once cached in Keychain/Keystore, search works 100% offline.
- **Mode 2 (Fully Offline)**: Bundle the encrypted `.silt` and unlock with an offline key or Argon2id passphrase. This stops casual unpacking, `strings`, backup theft, and tampering (1-bit tamper fails Poly1305 authentication), though any fully offline app with an embedded static key remains theoretically inspectable via runtime memory debuggers (Frida/lldb). Keep highly confidential columns out of `StoredDocs`.

### B. External API / Network Access (`silt serve`)
When `.silt` stays on a backend server (Docker / Cloud Run / Fly.io / VPS) behind `silt serve`, external attackers **never touch the `.silt` file**. Instead, their primary extraction vectors are:
1. **Bulk scraping** (`{"q": "", "limit": 10000000}` or deep pagination `offset: 0, 100, 200, ...`).
2. **Metadata / dictionary enumeration** (`GET /indexes`, `GET /indexes/:alias/info`, `explain: true`).
3. **Unauthenticated reload / arbitrary file probing** (`POST /indexes/:alias/reload` with arbitrary paths).
4. **Cross-origin browser requests** (wildcard CORS exposing local or internal search endpoints).
5. **Resource exhaustion (DoS)** (oversized headers, unbounded connection threads, huge query strings or Algolia batches).

Silt provides built-in defenses against every one of these server-side vectors.

---

## 2. Built-in Security Controls

### Engine-Level Anti-Scraping & Anti-DoS (`SearchPolicy`)
`silt_engine::SearchPolicy` (invoked via `Index::search_with_policy` / `search_with_policy_and_scratch`, `silt serve`, and `silt-ffi`) enforces strict bounds before query execution:
- **`max_limit` / `max_offset` / `max_total_window`**: Caps page size and total reachable pagination depth (e.g. `max_total_window = 500` in `SearchPolicy::strict_public()`), stopping single-request dumps and deep-pagination scraping.
- **`allow_empty_query = false`**: Blocks browse-all `q: ""` extraction queries.
- **`allow_explain = false`**: Prevents leaking internal BM25F weights, synonyms, and merchandising rules.
- **`allowed_attributes`**: Restricts `attributes_to_retrieve` to an explicit public allowlist; `"*"` expands strictly to the allowlist and unlisted fields are rejected.
- **`allow_custom_highlight_tags = false`**: Prevents callers from injecting arbitrary HTML tags (`<script>`, etc.) through `highlight_pre_tag` / `highlight_post_tag`.
- **Short highlight tags**: `highlight_pre_tag`, `highlight_post_tag`, and `snippet_ellipsis_text` can be at most 64 bytes each, so a small request cannot inflate the response. In `silt serve`, the limit also covers the tags of facet value searches.
- **`max_query_bytes`, `max_query_tokens`, `max_facets`, `max_filters`, `max_filter_values`, `max_pin_ids`, `max_exclude_ids`**: Prevents CPU and memory amplification DoS.

### Hardened HTTP Server (`silt serve`)
Recommended production flags for internet-facing deployments:

```bash
SILT_API_KEY="your-search-key" \
SILT_ADMIN_KEY="your-separate-admin-key" \
silt serve /data/catalog.silt \
  --alias catalog \
  --host 0.0.0.0 \
  --port 7700 \
  --strict-public \
  --allowed-attributes "title,price_yen,category" \
  --disable-playground \
  --disable-introspection \
  --cors-origin "https://app.example.com" \
  --allow-reload \
  --reload-dir /data
```

Key protections in `silt serve`:
- **Reload disabled by default**: `POST /indexes/:alias/reload` returns `403 Forbidden` unless `--allow-reload` is passed.
- **No reload from other websites**: Without an admin or API key, a reload request whose `Origin` is neither the server itself nor the `--cors-origin` is rejected with `403 Forbidden`, so a page open in a browser on the same machine cannot swap the index.
- **Directory confinement**: `--reload-dir <DIR>` canonicalizes paths and rejects any `../` traversal or out-of-root target with `403 Forbidden`.
- **Constant-time API key verification**: `--api-key` / `SILT_API_KEY` (and separate `--admin-key` / `SILT_ADMIN_KEY` for reloads) accept `Authorization: Bearer`, `X-API-Key`, and `x-algolia-api-key` using constant-time comparison.
- **No wildcard CORS by default**: `Access-Control-Allow-Origin` is omitted unless explicitly configured via `--cors-origin`.
- **Security headers**: `X-Content-Type-Options: nosniff`, `X-Frame-Options: DENY`, `Referrer-Policy: no-referrer`, and `Cache-Control: no-store` on JSON responses.
- **Bounded resources**: 8 KB max header line length, max 64 header lines, 1 MB max body size, max 32 requests per Algolia batch, and bounded concurrent connections (`503 Service Unavailable` under saturation).
- **Bounded keep-alive**: A connection is closed after 5 seconds without data and after 1,000 requests. Once half of the connection slots are in use, every response closes its connection, so idle clients cannot keep others out.
- **Bounded request time**: A request has to arrive completely within 30 seconds, so a client that sends a few bytes at a time cannot keep a connection slot.
- **Unambiguous request framing**: Requests that a proxy could read differently are rejected and end the connection: `Transfer-Encoding` (`501`), conflicting or non-numeric `Content-Length` (`400`), whitespace around header names (`400`), and too many header lines (`431`).

### SQLite Extension Path Confinement (`silt-sqlite`)
Set `SILT_ALLOWED_DIR=/data` in the container environment (or construct `IndexRegistry::with_allowed_dir("/data")`) so `silt_open(alias, path)` and `silt_reload(alias, path)` canonicalize paths and fail closed if any path escapes `/data`.

The functions that open, reload, or close an index can only be called directly (`SQLITE_DIRECTONLY`, SQLite 3.30+). Views and triggers cannot call them, so reading from an untrusted database file does not open files. `silt_hits` still works in views, and so do `silt_search` and `silt_info` unless `PRAGMA trusted_schema` is off.

### Memory Safety & Untrusted Binary Defense
- `#![forbid(unsafe_code)]` across `silt-builder`, `silt-cli`, `silt-wasm`, `silt-ffi/src/core.rs`, and all of `silt-engine` except `src/mmap.rs`.
- Zero `unwrap()`, `expect()`, `panic!()`, or unchecked slice indexing across library/FFI code.
- Every C-ABI and JNI boundary wraps execution in `std::panic::catch_unwind`.
- Strict header/footer CRC32C, TOC alignment/bounds checks, and `cargo-fuzz` targets ensure corrupted or hostile `.silt` files return structured errors instead of panicking or triggering UB.

---

## 3. Data Protection Guide for Mobile (iOS/iPadOS/Android) & macOS Apps

Choose the architecture matching your data sensitivity:

| Data Classification | Recommended Architecture |
| :--- | :--- |
| **Confidential / Proprietary / Paid-only data** (must not be extractable) | **Keep `.silt` on a server** behind `silt serve --strict-public --api-key ... --disable-introspection --disable-playground` (or an authenticated backend using `silt-engine` / `silt-sqlite` with `SearchPolicy::strict_public()`). Never ship confidential `.silt` files in the app bundle. |
| **Per-user private or bundled offline search** | Encrypt `.silt` (default in `silt build`) with **XChaCha20-Poly1305**. **Mode 1 (Recommended)**: bundle/download the encrypted `.silt`, fetch the 32-byte key after login and store it in **iOS Keychain / Android Keystore**, then open via `SiltIndex(fileURL: url, key: keyData, verify: true)` / `SiltIndex.openFile(file, key, verify = true)` (HKDF-SHA256, zeroized RAM on `close()`). **Mode 2 (Offline Passphrase)**: open via `SiltIndex(fileURL: url, passphrase: ..., verify: true)` / `SiltIndex.openFile(file, passphrase, verify = true)` (Argon2id). |
| **Public offline catalog** (open data, product catalog, dictionary, docs) | Bundle or download `.silt` and open directly via O(1) `mmap` (`SiltIndex(fileURL:)` / `SiltIndex.openFile(...)`). Omit `StoredDocs` (default) if display rows live in an encrypted local DB (e.g. SQLCipher) or server API, and join by `external_id`. |
