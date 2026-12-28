# Silt Architecture

## Overview
Silt separates **offline index compilation** from **online read-only querying** (CQRS).

1. **Build Phase (`silt build`)**: Reads source rows from SQLite, JSON, JSONL, CSV, TSV, or Excel/OpenDocument (`.xlsx`/`.xls`/`.ods`) via `schema.toml` (or auto-inferred schema), builds normalized tokens, FST vocabulary, block-compressed postings, Roaring bitmaps, Fast Fields, and default rules, and writes a single immutable `.silt` file atomically.
2. **Query Phase (`silt-sqlite` / `silt-engine`)**: Maps `.silt` read-only via `mmap`, executes typo-tolerant search + facet counts + merchandising in milliseconds, and optionally joins top-K `doc_id`s with live SQLite tables for dynamic fields (stock, live price, visibility).

With [compact tables](format-spec.md#compact-tables), the builder can shrink the per-term records and choose a smaller width for each integer column. The reader resolves those widths when opening the file. It reads a field length by document ID in both layouts. For a term occurring once in a field, it precomputes that field's normalized, weighted frequency for lengths 0 through 63. This costs 512 bytes per field. Longer fields and repeated occurrences use the same formula at query time.

## Non-Goals (v1)
- Real-time SQLite `INSERT`/`UPDATE`/`DELETE` transactional synchronization or WAL integration.
- Long-document full-text snippet/highlighting optimization (tens of KB per document).
- Built-in LLM inference or dense vector search.
- Distributed clustering, replication, or management Web GUI.

## Concurrency & Zero-Downtime Reload
- `silt-sqlite` maintains a global registry: `RwLock<HashMap<String, Arc<Index>>>`.
- `silt_open(alias, path)` validates the file header/checksums, maps it, and stores `Arc<Index>`.
- `silt_reload(alias, path)` opens and validates the new `.silt` file first; only upon full validation does it swap the `Arc<Index>` pointer under a brief write lock.
- In-flight queries continue reading the previous `Arc<Index>` safely until completion, after which the old mapping is automatically dropped (`munmap`).
- Searches that run at the same time can share a `MemoryBudget` (`SearchScratch::with_memory_budget`), as they do in `silt serve`. Most need far less than the 1 MiB that everybody may use. Others need a few bytes for every term that starts with a single letter, for every `distinct` group, or for every value of a facet. They find out from the index how many that can be, and reserve this memory before they use it.
  - Whoever needs more than is left waits, and those who need less go first. A search fails with `SiltError::Busy` if this takes too long.
  - The search that came first never waits, and its memory does not count. So they cannot block each other, even though they learn step by step how much they need. All of them together need at most the budget and what the largest one needs.

## Query Pipeline (6 Stages)
1. **Normalize & Tokenize**: NFKC, lowercase, full/half-width folding, Katakana-to-Hiragana folding, ASCII/alphanumeric protection, splitting by character class, and 2-grams for runs of three or more kanji. There is no dictionary or morphological analyzer. Words that are often written with other characters (`渡邊`, `第2章`, `取り扱い`, `U.S.B.`) are indexed a second time in a common form, at the same position.
2. **Term Expansion (FST)**: Exact match, trailing-token prefix match, optional matching inside kana compounds, ASCII words, and kanji compounds, the same words with other separators or characters, staged Damerau-Levenshtein DFA (distance 0/1/2), and synonym expansion with decay weights. The FST walk asks the DFA before it decodes a node, and the DFA remembers its transitions per query character. Once the edits are used up, only a few characters of the query can follow, so the walk looks those up instead of going through every child of a node. Term IDs follow term order, so a prefix is resolved to one range of IDs. A word that documents write as several (`macbook` as `Mac Book`) is no term of the index. If the index has positions, the search puts together the posting list that this term would have, and all later stages treat it like any other term.
   - A field with [`ascii_substring`](query-spec.md#ascii-substring-search) has a separate mapping from three-byte fragments to term IDs. The search picks the shortest candidate list for each enabled field and checks the full fragment in each original term. Field masks keep matches local to the selected fields even when other columns share the same posting list.
3. **Filter & Facet (Roaring Bitmap)**: Build `AllowedBitmap` via bitmap AND/OR. Wide numeric ranges scan the whole Fast Field column instead of reading it per document. Facet counts use `and_cardinality`; once a field has been counted often enough to pay for it, a value-per-document column replaces the bitmap intersections. It takes 1 byte per document for up to 255 values, 2 for up to 65,535, and otherwise 4, which is less than that many bitmaps would take. All columns of 1 or 2 bytes together take 32 MiB per index at most, and so do those of 4. Fields with several values per document have no column. If few documents match, those of each value are looked up among them instead of comparing two lists.
4. **Candidate Retrieval (BM25F + Block-Max WAND)**: Retrieve top-K (default 500–1,000) candidates while skipping 128-doc blocks that cannot beat the current K-th threshold. There are four ways to visit documents, with identical hits and scores:
   - **Document at a time** for sparse queries and for `explain`. Tokens that expand to 32 or more terms are scored in doc-id windows, so cost follows the postings read instead of `documents * terms`.
   - **Window at a time** when at least 4,096 candidates, and one per 64 documents, are expected. Each token adds its scores for a whole window to a flat array, strongest token first; weaker tokens are only looked up for documents that can still reach the threshold. The terms of a token that expands to 32 or more wait until a window reaches their first document, so thousands of rare terms are not checked again for every window.
   - **Rarest token first** for a mix of rare tokens and one that expands to 32 or more terms, such as 谷駅 and 市 in 市ヶ谷駅. The documents of the rarest tokens are scored alone, in a single pass over all posting lists. If the last one to keep scores higher than the other tokens can together, no other document has to be looked at. Otherwise its score is the threshold that one of the two ways above starts with. The search only tries this if a single pass is less work than decoding the blocks of the frequent terms again for every window. It scores documents in the same way if a filter or `match_all_terms` allows only few, or if a sort by something else than the score has selected them already.
   - **Strongest terms first** for several tokens of which windows would decode many blocks again, such as 市 and 山. To reach a score, a document needs a term that is strong enough for every token that the others cannot make up for. The search guesses a high score, lists the documents that have such terms as one bit each, and scores only those. If enough of them reach the guess, no other document has to be looked at. Otherwise the last one to keep tells how much a document has to score at least, which leads to the next guess. The search may spend up to 30% of the work that windows are expected to need on this. If no guess turns out to be right by then, windows start with the highest score that enough documents are known to reach.
   - In all of them, a term never counts as rarer than a closer match of the same token (exact, then other separators, prefix, infix, and typos). The maximum scores stored per term and block are based on the term's own rarity, so the cursor scales these bounds down by the same ratio and skipping stays as effective.
   - Every document can be a candidate: with `distinct`, with `candidate_limit: 0`, or when many of them tie in a sort. They are passed on one at a time, in 16 bytes each, and compared by reading the sort columns directly. A search only holds on to those that the response can still depend on: the requested page, or the first ones of every `distinct` group. Its memory therefore grows with the page and the number of groups, not with the matches.
   - A `distinct` search with more than 32,768 matches counts the documents of every group first, which tells how many hits there are. Then it retrieves a few times as many of the first documents as the page needs, drops those that their group has no room for, and tries again with more if too few are left. It scores all matches in one pass instead if it counts facets, stats, or ratings, which depend on the best document of every group, if something besides the text changes scores, or if more than an eighth of the matches would have to be retrieved.
5. **Merchandising & Re-ranking (Top-K only)**: Combine BM25F, typo factor, Fast Fields business metrics, query-time user affinity, and rules (boost/demote/exclude).
6. **Diversity, Pinning & Explain**: Enforce top-window slot diversity (e.g., max N per brand), insert pinned IDs, and optionally emit full score breakdown (`explain`).

## Container Deployment Patterns

### Pattern 1: Immutable Image-Baked (Recommended for Cloud Run / Scale-to-Zero)
- Run `silt build` and `silt inspect --verify` during CI/CD or a `FROM scratch` Docker build stage.
- Bundle `app.sqlite` (opened with `file:/data/app.sqlite?mode=ro&immutable=1`), `catalog.silt`, and `libsilt.so` inside a `gcr.io/distroless/cc-debian12:nonroot` image with `0444`/`0555` permissions owned by `0:0`.
- No external search infrastructure is required. Deployments can roll back atomically by image digest or tag. The cold open target is under 10 ms. Measure it on the deployed catalog, especially when a facet has many distinct values.
- For metadata of 1 MiB or more, native builds on multiple CPUs can check the schema hash and facet directory on one worker while the caller indexes string labels. Both checks finish before the index becomes available. WebAssembly, single-CPU environments and processes unable to start a worker run the same checks sequentially.

### Pattern 2: Local Volume + Hot Reload (Recommended for Fly.io Volumes / VPS)
- Mount a local NVMe volume (e.g., `/data`) and pull new `.silt` snapshots from object storage (GCS / R2 / S3) to a new versioned filename.
- Call `SELECT silt_reload('catalog', '/data/catalog_v43.silt')` for lock-free `Arc<Index>` swap.
- Avoid `mmap` directly over network FUSE mounts (e.g., GCS FUSE) to prevent page-fault network latency spikes.

### Why `distroless/cc` (not `distroless/base`)
`silt-sqlite` is compiled with `panic = "unwind"` so every C FFI entry point can safely trap panics via `std::panic::catch_unwind`. On Linux glibc, Rust unwinding requires `libgcc_s.so.1`, which is included in `distroless/cc-debian12:nonroot`.

## WebAssembly & SQLite Wasm Pattern
- `silt-engine` gates `memmap2` behind the default `mmap` feature (`#[cfg(all(feature = "mmap", not(target_family = "wasm")))]`), allowing `Index::from_bytes(Vec<u8>)` to compile cleanly to `wasm32-unknown-unknown` with zero `unsafe`.
- `silt-wasm` wraps `silt-engine` via `wasm-bindgen`, exposing `SiltIndex` and `SiltRegistry` (matching `silt-sqlite`'s `open`/`reload`/`info`/`close`/`search`/`hits` semantics) while reusing internal `SearchScratch` buffers.
- Because standard SQLite Wasm builds (`@sqlite.org/sqlite-wasm`, `sql.js`, `wa-sqlite`) do not support dynamic `.so`/`.dylib` loading (`dlopen`), `@shiroemons/silt-wasm` bridges Silt into SQLite Wasm via JS-registered SQL scalar functions (`silt_search`, `silt_hits_json`, `silt_info`, `silt_close`) and standard SQLite JSON1 `json_each(...)` CTEs for hybrid live-table `JOIN`s (plus a driver-agnostic async `searchAndJoinAsync` path for Worker/D1 SQLite).
- Note that Wasm loads the `.silt` snapshot into linear memory rather than OS `mmap` page cache, so browser deployments should size or shard `.silt` snapshots to fit comfortably in browser memory (typically 1 MB–50 MB).

## Native Mobile (iOS / iPadOS / Android) & macOS Embedding (`silt-ffi`)
- Apple's system `libsqlite3` (iOS, iPadOS, macOS) and Android's framework `SQLiteDatabase` disable `sqlite3_load_extension`, so native mobile and macOS apps embed Silt directly without SQLite via `crates/silt-ffi`.
- `crates/silt-ffi` compiles to both `staticlib` (`libsilt_ffi.a` for Apple `SiltFFI.xcframework` via `scripts/build-xcframework.sh`) and `cdylib` (`libsilt_ffi.so` for Android `arm64-v8a` / `armeabi-v7a` / `x86_64` with 16 KB ELF page alignment via `scripts/build-android.sh`).
- Core logic (`silt-ffi/src/core.rs`) enforces `#![forbid(unsafe_code)]` and reuses thread-local `SearchScratch` buffers over thread-safe `Arc<Index>` snapshots.
- Thin `cabi.rs` (`include/silt.h`) and zero-dependency `jni.rs` (`io.siltsearch.SiltNative`, passing standard UTF-8 `ByteArray`s to avoid ART CheckJNI Modified UTF-8 aborts) trap all panics via `std::panic::catch_unwind`.
- Both `sdks/swift` (iOS 15+, iPadOS 15+, macOS 13+) and `sdks/android` (Android API 24+) support `mmap` file opening as well as in-memory `Data`/`ByteArray` opening for encrypted-at-rest snapshots decrypted via Keychain/CryptoKit or Android Keystore. See [`docs/security.md`](security.md) for data-protection guidance.
