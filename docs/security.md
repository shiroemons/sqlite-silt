# Silt Security & Data Protection Guide

This document describes Silt's security architecture, its honest threat model regarding **internal data extraction**, and the concrete controls built into `silt-engine`, `silt serve`, `silt-sqlite`, and `silt-ffi` (iOS, iPadOS, macOS, and Android).

---

## 1. Honest Threat Model: Can Internal Data Be Extracted?

Understanding where the `.silt` file lives determines what an attacker can extract:

### A. `.silt` File Format on Disk (Plaintext Structured Binary)
A `.silt` file is a **read-only, unencrypted binary index** designed for zero-copy `mmap` speed:
- **Metadata section**: JSON schema, field names, `facet_dictionaries`, synonyms, and merchandising rules.
- **Vocabulary (FST)**: Every normalized search term present in the corpus.
- **Postings / Roaring Bitmaps / Fast Fields**: Document IDs, term frequencies, facet memberships, and numeric columns.
- **Optional `StoredDocs` (omitted by default)**: Raw JSON display attributes when `store = true` or `fields.stored` is configured.

**Consequence**: Anyone who has direct filesystem read access to a `.silt` file (including anyone who unpacks an iOS `.ipa`, macOS `.app`, Android `.apk`/`.aab`, or downloads a public `.silt` file in a browser Wasm app) **can inspect its terms, fast fields, and any stored fields**. Client-side static encryption with a key embedded inside an app binary only raises the bar against casual inspection — it cannot stop a determined reverse engineer with a debugger or Frida.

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
- **Directory confinement**: `--reload-dir <DIR>` canonicalizes paths and rejects any `../` traversal or out-of-root target with `403 Forbidden`.
- **Constant-time API key verification**: `--api-key` / `SILT_API_KEY` (and separate `--admin-key` / `SILT_ADMIN_KEY` for reloads) accept `Authorization: Bearer`, `X-API-Key`, and `x-algolia-api-key` using constant-time comparison.
- **No wildcard CORS by default**: `Access-Control-Allow-Origin` is omitted unless explicitly configured via `--cors-origin`.
- **Security headers**: `X-Content-Type-Options: nosniff`, `X-Frame-Options: DENY`, `Referrer-Policy: no-referrer`, and `Cache-Control: no-store` on JSON responses.
- **Bounded resources**: 8 KB max header line length, 1 MB max body size, max 16 requests per Algolia batch, and bounded concurrent connections (`503 Service Unavailable` under saturation).

### SQLite Extension Path Confinement (`silt-sqlite`)
Set `SILT_ALLOWED_DIR=/data` in the container environment (or construct `IndexRegistry::with_allowed_dir("/data")`) so `silt_open(alias, path)` and `silt_reload(alias, path)` canonicalize paths and fail closed if any path escapes `/data`.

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
| **Per-user private offline search** (user's own notes, messages, history) | Build or download the user's `.silt` snapshot into app-private storage protected by OS encryption (**iOS**: `Application Support` + `URLFileProtection.complete` + `isExcludedFromBackup = true`; **Android**: `context.filesDir` mode `0600`). For extra at-rest defense, encrypt the file with **CryptoKit + Keychain** (Apple) or **Android Keystore AES-GCM**, decrypt in memory, and open via `SiltIndex(data:verify: true)` / `SiltIndex.openBytes(bytes, verify = true)` so plaintext never touches flash storage. |
| **Public offline catalog** (open data, product catalog, dictionary, docs) | Bundle or download `.silt` and open directly via O(1) `mmap` (`SiltIndex(fileURL:)` / `SiltIndex.openFile(...)`). Omit `StoredDocs` (default) if display rows live in an encrypted local DB (e.g. SQLCipher) or server API, and join by `external_id`. |
