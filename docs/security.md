# Silt Security & Data Protection Guide

This document describes Silt's security architecture, its honest threat model regarding **internal data extraction**, and the concrete controls built into `silt-engine`, `silt serve`, `silt-sqlite`, and `silt-ffi` (iOS, iPadOS, macOS, and Android).

---

## 1. Honest Threat Model: Can Internal Data Be Extracted?

Understanding where the `.silt` file lives determines what an attacker can extract:

### A. `.silt` File Encryption by Default (`SILTENC\0` v1)
Starting with encrypted-by-default `silt build`, every generated `.silt` file is wrapped in an authenticated **`XChaCha20-Poly1305` (64 KiB STREAM)** envelope (`SILTENC\0` v1):
- **32-byte raw key mode (default, HKDF-SHA256)**: `silt build` automatically generates a fresh CSPRNG 256-bit key into `<out>.key` (`0600` permissions) unless `--key-file` / `--key-hex` / `SILT_KEY` is provided.
- **Rebuilding**: Generated keys require a new file. Reuse a saved key with `--key-file` or choose a fresh `--key-out` path. If replacing the index fails, the builder removes the newly generated key.
- **Sample data**: Use distinct paths for `sample --sqlite`, `--out`, and the key. With `sample --encrypt`, the index is encrypted in memory and a generated `<out>.key` must be new. The optional SQLite database contains plaintext sample records.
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
3. **Attributes that are not meant for the public** (a filter, sort order, or boost on a purchase price tells its value even if no hit contains it).
4. **Unauthenticated reload / arbitrary file probing** (`POST /indexes/:alias/reload` with arbitrary paths).
5. **Cross-origin browser requests** (wildcard CORS exposing local or internal search endpoints).
6. **Resource exhaustion (DoS)** (oversized headers, unbounded connection threads, huge query strings or Algolia batches, small queries that take a lot of work per document).

Silt provides built-in defenses against every one of these server-side vectors. They have limits, which [What a `SearchPolicy` Cannot Do](#what-a-searchpolicy-cannot-do) lists.

---

## 2. Built-in Security Controls

### Engine-Level Anti-Scraping & Anti-DoS (`SearchPolicy`)
`silt_engine::SearchPolicy` enforces strict bounds before query execution. `silt serve` applies one to every request. In SQL and in the SDKs, call the functions that take a policy, which the [configuration guide](configuration.md#limit-what-callers-may-search-for) lists. It has these limits:
- **`max_limit` / `max_offset` / `max_total_window`**: Caps page size and total reachable pagination depth (e.g. `max_total_window = 500` in `SearchPolicy::strict_public()`), stopping single-request dumps and deep-pagination scraping.
- **`allow_empty_query = false`**: Blocks browse-all extraction queries: `q: ""` and every other query without a word to search for, such as `"-"` or only `-term` exclusions. InstantSearch sends such a query to fill its first page. `silt serve --strict-public --allow-empty-query` allows it and keeps all other limits.
- **`allow_explain = false`**: Prevents leaking internal BM25F weights, synonyms, and merchandising rules.
- **`allowed_attributes`**: Lists the attributes that callers may see. **Without it every attribute is public, even in `SearchPolicy::strict_public()`.**
  - Any other attribute is refused wherever a query can name one: to return or highlight it, in filters, facets, statistics, sorting, boosts, and `distinct`, as a searched attribute, and as `_geoloc` in geographic search. The message is the same as for an attribute that does not exist.
  - What the index adds by itself leaves these attributes out as well: `rendering_content`, index information, the matched words in `explain`, and the coordinates in the ranking information. If the index groups by such an attribute by default, `"distinct": true` has no effect.
  - In the index information, `term_count` and `file_bytes` are 0, and `schema_hash_hex` and `sections` are empty. They depend on all attributes, so anyone could build an index from a guess about the hidden ones and compare.
  - Search defaults of the index (`[search]`) may only use these attributes. `silt serve` does not start with any other index, and refuses to reload one. The caller of the reload only learns that the policy refuses the defaults, and the standard error of the server has the reason. An app that opens indexes itself should call `SearchDefaults::check_with_policy`, because the errors of searches would name the attribute.
  - An entry also covers what is nested in it (`author` covers `author.name`, and `area` covers `area.lvl0`). For hits to contain a nested value, list the stored field that holds it: `author.name` alone only lets queries use this part of `author`.
  - `"*"` stands for the listed attributes in `facet_stats`, `attributes_to_retrieve`, `attributes_to_highlight`, `attributes_to_snippet`, and the `facets` of an InstantSearch request. In `restrict_searchable_attributes` it still means every text field.
- **`allowed_query_attributes`**: Lists attributes that queries may use in addition, although hits leave them out. This keeps hits short, for example without the popularity they are sorted by. It does not keep a secret: facets, statistics, scores, and the order of hits tell the values.
- **`allow_custom_highlight_tags = false`**: Prevents callers from injecting arbitrary HTML tags (`<script>`, etc.) through `highlight_pre_tag` / `highlight_post_tag`. InstantSearch requests can still ask for `__ais-highlight__` and `__/ais-highlight__`, which are not HTML. For these two tags, highlights and snippets are plain text, because the widgets escape them.
- **Short highlight tags**: `highlight_pre_tag`, `highlight_post_tag`, and `snippet_ellipsis_text` can be at most 64 bytes each, so a small request cannot inflate the response. In `silt serve`, the limit also covers the tags of facet value searches.
- **`max_query_bytes`, `max_query_tokens`, `max_candidate_limit`, `max_facets`, `max_filters`, `max_filter_values`, `max_pin_ids`, `max_exclude_ids`, `max_sorts`, `max_boosts`, `max_polygon_vertices`**: Prevents CPU and memory amplification DoS. The [query specification](query-spec.md#search-policy-searchpolicy) lists what each of them limits and its default.

Functions without a policy, such as `silt_search(alias, query)` or `search` of an SDK, limit nothing. Whoever writes the query JSON there can read every attribute and ask for any number of hits. If a query comes from a client, pass a policy, or build the query in your own code. `fastFieldBounds` of `silt-wasm` takes no policy, and tells the smallest and largest value of every numeric field, so do not pass on its result.

### What a `SearchPolicy` Cannot Do
Leave data out of the index if one of these would expose it:
- **Hide the words of a text field**: A search looks into every `[[fields.text]]` field, so it tells which documents contain a word even if the field is not in `allowed_attributes`.
- **Hide documents**: Callers choose the filters, `pin` returns any document by its ID, and `enable_rules: false` turns off `exclude` rules.
- **Hide the ID and `user_data` of a rule**: Every query that triggers the rule gets them, and a caller can send any `rule_contexts`.
- **Limit the request rate**: `silt serve` finishes every search it starts. It gives up an InstantSearch request with several searches if some of them have not started after 5 seconds. Limit the rate in the reverse proxy or gateway in front of it.
- **Limit what all searches need together**: `silt serve` does this with a [memory budget](#hardened-http-server-silt-serve). A program that embeds `silt-engine` can do the same: create the `SearchScratch` of every search with the same `MemoryBudget`.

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

List every attribute that your search page shows, filters, or sorts by in `--allowed-attributes`. Those that hits do not need can go into `--allowed-query-attributes` instead. Requests that use any other attribute return `400 Bad Request`.

Key protections in `silt serve`:
- **Reload disabled by default**: `POST /indexes/:alias/reload` returns `403 Forbidden` unless `--allow-reload` is passed. Set an admin key together with it: without one, the search key also reloads the index, and visitors of a web page can read that key.
- **No reload from other websites**: Without an admin or API key, a reload request whose `Origin` is neither the server itself nor the `--cors-origin` is rejected with `403 Forbidden`, so a page open in a browser on the same machine cannot swap the index.
- **Directory confinement**: `--reload-dir <DIR>` canonicalizes paths and rejects any `../` traversal or out-of-root target with `403 Forbidden`.
- **Constant-time API key verification**: `--api-key` / `SILT_API_KEY` (and separate `--admin-key` / `SILT_ADMIN_KEY` for reloads) accept `Authorization: Bearer`, `X-API-Key`, and `x-algolia-api-key` using constant-time comparison.
- **No wildcard CORS by default**: `Access-Control-Allow-Origin` is omitted unless explicitly configured via `--cors-origin`.
- **Security headers**: `X-Content-Type-Options: nosniff`, `X-Frame-Options: DENY`, `Referrer-Policy: no-referrer`, and `Cache-Control: no-store` on JSON responses.
- **Bounded resources**: 8 KB max header line length, max 64 header lines, 1 MB max body size, max 32 requests per Algolia batch and 5 seconds to start them all, and bounded concurrent connections (`503 Service Unavailable` under saturation).
- **Bounded memory**: Everything that needs more than 1 MB shares a budget of 96 MB per CPU (`--memory-budget <MB>`): searches that have to remember many documents or words, request bodies of more than 10 KB, and responses of more than 1 MB. If too little of it is left, they wait up to 5 seconds for others to finish and then return `503 Service Unavailable`. All other requests go on meanwhile. For the memory limit of a container, add to the budget:
  - the largest search and the largest request, because the one that came first does not count. `distinct` by an attribute that has another value in every document takes about 40 MB per 1M documents, and a request body of 1 MB can take 120 MB.
  - what the index always needs. This is a few MB for most, but a facet with another value in every document takes about 110 MB per 1M documents. If the IDs in the source are not in ascending order, the first `pin` or `exclude` adds about 36 MB per 1M documents.
  - 2 MB for each of the up to 128 connections. If hits have long texts, add the size of a large response instead, because it only waits once it is complete: 100 hits with 9 KB of text each take 19 MB if all of it is highlighted. `--strict-public` or a lower `--max-limit` keeps responses small.
- **Bounded keep-alive**: A connection is closed after 5 seconds without data and after 1,000 requests. Once half of the connection slots are in use, every response closes its connection, so idle clients cannot keep others out.
- **Bounded transfer time**: A request has to arrive completely within 30 seconds, and the client has as long to receive the response. After that, the connection is closed, even in the middle of a response. So nobody can keep a connection slot or the memory of a large response by sending or receiving a few bytes at a time.
- **Unambiguous request framing**: Requests that a proxy could read differently are rejected and end the connection: `Transfer-Encoding` (`501`), conflicting or non-numeric `Content-Length` (`400`), whitespace around header names (`400`), and too many header lines (`431`).
- **No log of searches by default**: What users search for can be personal data, so `silt serve` only writes it down with `--search-log` or the environment variable `SILT_SEARCH_LOG`. The log never has IP addresses or locations, and on Linux and macOS only its owner can read a new log file. A user token that could be a name or an e-mail address is left out. The log does have the text of every query, so decide who may read it and when it is deleted. The [search log guide](search-log.md#privacy) says more.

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
| **Confidential / Proprietary / Paid-only data** (must not be extractable) | **Keep `.silt` on a server** behind `silt serve --strict-public --allowed-attributes ... --api-key ... --disable-introspection --disable-playground` (or an authenticated backend using `silt-engine` with `SearchPolicy::strict_public()` and `with_allowed_attributes(...)`). Never ship confidential `.silt` files in the app bundle. |
| **Per-user private or bundled offline search** | Encrypt `.silt` (default in `silt build`) with **XChaCha20-Poly1305**. **Mode 1 (Recommended)**: bundle/download the encrypted `.silt`, fetch the 32-byte key after login and store it in **iOS Keychain / Android Keystore**, then open via `SiltIndex(fileURL: url, key: keyData, verify: true)` / `SiltIndex.openFile(file, key, verify = true)` (HKDF-SHA256, zeroized RAM on `close()`). **Mode 2 (Offline Passphrase)**: open via `SiltIndex(fileURL: url, passphrase: ..., verify: true)` / `SiltIndex.openFile(file, passphrase, verify = true)` (Argon2id). |
| **Public offline catalog** (open data, product catalog, dictionary, docs) | Bundle or download `.silt` and open directly via O(1) `mmap` (`SiltIndex(fileURL:)` / `SiltIndex.openFile(...)`). Omit `StoredDocs` (default) if display rows live in an encrypted local DB (e.g. SQLCipher) or server API, and join by `external_id`. |
