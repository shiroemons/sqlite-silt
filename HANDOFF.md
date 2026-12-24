# Antigravity / Agent Handoff Guide

This repository has completed **all v1 milestones (M0–M4)** and shipped **`v0.12.0`** for **Silt**:
- Strict Rust workspace configuration (`Cargo.toml`, `clippy.toml`, `rustfmt.toml`, `deny.toml`, `justfile`, Rust `1.100.1`, Edition `2024`)
- Engineering constitution (`AGENTS.md`), LLM index (`llms.txt`), and specifications (`docs/architecture.md`, `docs/format-spec.md`, `docs/query-spec.md`, `docs/schema-guide.md`, `docs/security.md`, `docs/deployment.md`, `docs/milestones.md`, `docs/roadmap.md`)
- Hardened Dockerfiles (`Dockerfile`, `docker/examples/Dockerfile.distroless`, `docker/Dockerfile.e2e`) and CI/Release workflows (`.github/workflows/ci.yml`, `.github/workflows/release.yml`)
- **7-crate Rust workspace**: `silt-engine`, `silt-builder`, `silt-cli`, `silt-sqlite`, `silt-ffi`, `silt-wasm`, `silt-rusqlite` (`sdks/rust`)

## Completed Milestones (M0–M4) & Post-v1 Capabilities
- **M0 (Specs & Oracle)**:
  - Query / response / merchandising types (`crates/silt-engine/src/query.rs`) and `ja_en_default` normalizer, tokenizer, and Damerau-Levenshtein distance (`crates/silt-engine/src/text.rs`)
  - Deterministic O(1)-memory JA + ASCII synthetic e-commerce catalog generator for `10k` / `1m` presets (`crates/silt-engine/src/synth.rs`)
  - Brute-force Reference Engine oracle (`crates/silt-engine/src/reference.rs`), Golden Query Suite (`benchmarks/golden_queries.jsonl`), and oracle tests (`crates/silt-engine/tests/reference_oracle.rs`)
- **M1 (Core Index & BM25F)**:
  - `.silt` v1 Little-Endian binary format with 64B header, 16B footer, 8B alignment, 24B TOC, Castagnoli CRC32C, and Fast Field columns (`crates/silt-engine/src/format.rs`)
  - 128-doc block-compressed postings using delta encoding + bitpacking with per-block `max_block_score` (`crates/silt-engine/src/postings.rs`)
  - `mmap`-backed `Index` reader, FST vocabulary lookup, reusable `SearchScratch`, BM25F scoring, and untrusted/corrupted file hardening (`crates/silt-engine/src/index.rs`)
  - Parallel `.silt` v1 writer with atomic writes and SQLite / JSONL / CSV / TSV / Excel (`.xlsx`/`.xls`/`.ods`) extractors (`crates/silt-builder/src/writer.rs`, `crates/silt-builder/src/lib.rs`)
  - Full `silt init`, `silt build`, `silt inspect [--verify]`, `silt query`, `silt sample`, `silt serve`, and `silt bench` CLI commands (`crates/silt-cli/src/main.rs`, `crates/silt-cli/tests/cli_e2e.rs`)
- **M2 (Speed, Typo & Facets)**:
  - Zero-allocation FST `PrefixAutomaton` (`0.85`) and stack-allocated UTF-8 `DamerauLevenshteinAutomaton` (`1–3: 0`, `4–7: 1 / 0.70`, `8+: 2 / 0.50`) (`crates/silt-engine/src/automaton.rs`)
  - Portable `RoaringFacets` binary codec with lazy `OnceLock` bitmap caching and `and_cardinality` facet counts (`crates/silt-engine/src/facets.rs`)
  - Block-Max WAND Top-K pruning over 128-doc blocks with `AllowedBitmap` skipping (`crates/silt-engine/src/wand.rs`)
  - 1M streaming chunked parallel builder + 1M release benchmark passing all M2 targets (`build`: `3.83s <= 30s`, size: `0.21x <= 1.5x`, cold open: `0.13ms < 10ms`, simple+filter+3facets p99: `3.97ms < 10ms`, typo dist 1–2 p99: `2.34ms < 15ms`, query-only peak memory footprint: `7.0MB <= 128MB`)
- **M3 (Merchandising)**:
  - Shared merchandising schema types (`BoostNorm`, `RuleAction`, `MerchandisingRule`) persisted in `IndexMetadata` and built from `BuildSchema` / `SchemaConfig` (`crates/silt-engine/src/merchandising.rs`)
  - FST synonym expansion (`MatchKind::Synonym`, `decay = 0.60`), Fast Field `boost` (`log1p` / `linear`), query-time `affinity`, persisted rules (`boost` / `demote` / `exclude`), `exclude > pin` precedence, organic top-window `diversity`, `pin` + `pin_ignore_filters`, and full `explain` breakdown (`crates/silt-engine/src/index.rs`)
  - 100% differential agreement between `Index` and full `ReferenceEngine::search()` across `benchmarks/golden_queries.jsonl` and all M3 merchandising scenarios on 10K synthetic docs (`crates/silt-builder/tests/differential_m3.rs`)
- **M4 (SQLite Ext & Containers)**:
  - Version-safe SQLite 3.3.7+ C-ABI layer (`crates/silt-sqlite/src/ffi.rs`) with compile-time `offset_of!` layout tests, supporting Debian 12's SQLite `3.40.1` through `3.54+` without `rusqlite` feature conflicts
  - `#![forbid(unsafe_code)]` global `IndexRegistry` (`RwLock<HashMap<String, Arc<Index>>>`) with pre-validated zero-downtime `silt_reload*` (`crates/silt-sqlite/src/registry.rs`)
  - C-ABI entry point `sqlite3_silt_init`, scalar functions (`silt_open`, `silt_open_encrypted`, `silt_open_passphrase`, `silt_reload`, `silt_reload_encrypted`, `silt_reload_passphrase`, `silt_info`, `silt_close`, `silt_search`), and eponymous table-valued function `silt_hits(alias, query_json)` — every `extern "C"` callback protected by `ffi_panic_boundary` (`catch_unwind`) (`crates/silt-sqlite/src/lib.rs`, `crates/silt-sqlite/src/vtab.rs`)
  - Concurrent 8-thread search + 60-reload stress test and real `sqlite3` `.load` hybrid live-stock `JOIN` integration test (`crates/silt-sqlite/tests/extension_e2e.rs`)
  - Multi-arch `FROM scratch` artifact image (`Dockerfile`) with `readelf -d` static/glibc linkage audit, hardened Distroless CC example (`docker/examples/Dockerfile.distroless`), locked-down `--read-only --cap-drop=ALL --security-opt=no-new-privileges:true --user 65532:65532 --memory=128m` E2E verification (`docker/Dockerfile.e2e`, `docker/e2e_harness.c`), and GitHub Releases + GHCR multi-arch release CI (`.github/workflows/ci.yml`, `.github/workflows/release.yml`)
- **Post-M4 Additions (`v0.2.0`–`v0.12.0`)**:
  - **Default AEAD Encryption (`SILTENC\0` v1)**: Pure-Rust `XChaCha20-Poly1305` 64 KiB STREAM envelope with `HKDF-SHA256` (`<out>.key`) and `Argon2id` (`--passphrase`) + `Zeroizing` RAM scrubbing (`crates/silt-engine/src/crypto.rs`)
  - **Security & `SearchPolicy` Guardrails**: Anti-scraping pagination/facet/filter caps, limits on parameters that multiply the work per document, attribute allowlists (`allowed_attributes`, `allowed_query_attributes`) for everything a query can name, `SearchPolicy::strict_public()`, `silt serve` API/admin keys, `--reload-dir`, `--cors-origin`, and SQLite `SILT_ALLOWED_DIR` (`docs/security.md`)
  - **StoredDocs, Highlighting, String/Array & Hierarchical Facets, Explicit Sort**: Optional `StoredDocs` (section kind `7`), kana/width-aware token highlighting (`crates/silt-engine/src/highlight.rs`), dictionary-encoded `string` / `string[]` facets, `[[fields.hierarchical]]` (`*.lvl0`, `*.lvl1`, ...), and explicit numeric / `_score` sorting
  - **Embedded HTTP Server & Algolia InstantSearch Adapter**: `silt serve` (`crates/silt-cli/src/serve.rs`, `crates/silt-cli/src/instantsearch.rs`) with `POST /1/indexes/*/queries`, `POST /1/indexes/:index/facets/:facet/query`, embedded playground UI, and `@shiroemons/silt-instantsearch` (`sdks/instantsearch`) supporting HTTP, in-browser Wasm, and Node/Bun SSR
  - **WebAssembly & Native Mobile/Desktop SDKs**: `silt-wasm` (`@shiroemons/silt-wasm`), `silt-ffi` (`include/silt.h` + JNI), SwiftPM (`sdks/swift`), Android (`sdks/android`), JS/TS (`sdks/js`), Go (`sdks/go`), Ruby (`sdks/ruby`), Rust (`sdks/rust`), plus static Wasm playground (`examples/sqlite-silt-demo`) and open-data InstantSearch demos (`examples/open-data`)
  - **InstantSearch Parity — Phase 1 (Filter, Facet & Protocol Correctness)**:
    - Composable boolean filter AST (`crates/silt-engine/src/filter.rs`), Algolia `filters` parser (`AND`/`OR`/`NOT`/parentheses/`TO`/bare `_tags`), nested `facetFilters` (`AND` + `-field:value` `andnot` difference), `tagFilters`, `numericFilters` (`!=` + nested `OR`), and `optionalFilters` / `sumOrFiltersScores` with `explain.optional_filter_boost`
    - Query-scoped dynamic `facets_stats` (`min`/`max`/`avg`/`sum` over matched docs via `Query::facet_stats`) and `IndexInfo::fast_fields`
    - Full-bucket `searchForFacetValues` (`Query::facet_query` filtering before `facet_limit`) and Algolia v5 unified batch `type: "facet"` requests across HTTP / Wasm / Local
    - Policy-capped `nbPages` (`SearchPolicy::max_total_window`), direct `offset` + `length` paging, `-field` exclusions in `attributes_to_retrieve`, `attributes_to_highlight` (with dot paths), and structured `_highlightResult` (`string`, `string[]`, nested objects, accurate `matchedWords`, `matchLevel`, `fullyHighlighted`, HTML escaping)
    - Verified via `ReferenceEngine` differential tests (`crates/silt-builder/tests/differential_phase1.rs`) and tri-mode HTTP / Wasm / Local E2E parity tests (`sdks/instantsearch/test/instantsearch.test.mjs`)
  - **InstantSearch Parity — Phase 2 (Core Missing Widgets & Query Controls)**:
    - `snippet` widget (`_snippetResult`) with `attributesToSnippet` (`field:N`, `string[]`, nested paths), HTML-escaped `snippetEllipsisText`, Japanese + ASCII match-centered token windows, and `SearchPolicy::allowed_attributes` enforcement (`crates/silt-engine/src/highlight.rs`)
    - Attribute-based `distinct` deduplication (`true` / `1` / `N` / `{ field, max_per_group }` + `attribute_for_distinct` schema default / query override) keeping `total_hits`, `facets`, `facets_stats`, and `rating_facets` 100% consistent over deduplicated docs
    - Per-query BM25F field masks (`restrict_searchable_attributes`, `disable_typo_tolerance_on_attributes`), typo controls (`typo_tolerance`: `true`/`false`/`"min"`/`"strict"`, `min_word_size_for_1_typo`, `min_word_size_for_2_typos`), prefix policy (`query_type`: `prefixLast`/`prefixAll`/`prefixNone`), multi-token `AND` matching with `remove_words_if_no_results` (`none`/`lastWords`/`firstWords`/`allOptional`), `optional_words`, and `enable_synonyms`
    - Facet ordering (`sort_facet_values_by`: `"count"` / `"alpha"` with insertion-order-preserving HTTP JSON serialization), cumulative `>= N` `rating_facets` (+ synthesized per-star buckets for InstantSearch `ratingMenu`), and `rendering_content.facetOrdering` for `dynamicWidgets`
    - Rules & diagnostics: `rule_contexts` / `enable_rules`, `MerchandisingRule::{id, contexts, user_data}` + `RuleAction::None`, response `user_data` (`userData`) & `applied_rules` (`appliedRules`), `get_ranking_info` (`_rankingInfo`), CSPRNG `click_analytics` (`query_id` / `queryID`), and single-index `POST /1/indexes/:indexName/query` in `silt serve`
    - All `.silt` v1 metadata additions are 100% backward-compatible; verified via `ReferenceEngine` differential tests (`crates/silt-builder/tests/differential_phase2.rs`) and tri-mode HTTP / Wasm / Local parity tests (`sdks/instantsearch/test/instantsearch.test.mjs`)
  - **InstantSearch Parity — Phase 3 (Engine & `.silt` Format Extensions)**:
    - **`geoSearch` & spatial filtering (`crates/silt-engine/src/geo.rs`)**: Columnar `__geo_lat` / `__geo_lng` `F64` Fast Fields (`[fields.geo]` in `schema.toml`, `f64::NAN` when absent), `aroundLatLng`, `aroundRadius` (meters / `"all"`), `aroundPrecision` (fixed / step ranges), `minimumAroundRadius`, `insideBoundingBox`, `insidePolygon`, explicit `_geo:asc`/`_geo:desc` + implicit distance ranking, and `_rankingInfo.geoDistance` / `geoPrecision` / `matchedGeoLocation`
    - **`advancedSyntax` & positional postings (`crates/silt-engine/src/positions.rs`)**: `-term` & `-"phrase"` exclusions (preserving hyphenated model numbers like `WH-1000XM5`), optional bitpacked `SectionKind::Positions = 8` (8-byte aligned, Little-Endian, CRC32C protected; enabled via `store_positions = true` or `silt build --positions`) for exact `"phrase"` search, with automatic safe fallback (`StoredDocs` verification or exact co-occurrence) on legacy `.silt` v1 files
    - **`relevantSort`**: `relevancyStrictness` (`0..=100`) relevance-threshold pruning on virtual-replica sorted queries with `appliedRelevancyStrictness` on responses and full consistency across `nbHits`, `facets`, `facets_stats`, and `distinct`
    - **Language-aware query processing (`crates/silt-engine/src/language.rs`)**: Per-query / per-locale `removeStopWords` and `ignorePlurals` (`queryLanguages`) for English (`en`) and Japanese (`ja`) stop-word removal, singular/plural forms, and Japanese kana/kanji orthographic variants (`ー`長音, ヴァ行, `々`, `達`/`たち`/`ども`)
    - Verified via `ReferenceEngine` differential & v1 backward-compatibility tests (`crates/silt-builder/tests/differential_phase3.rs`) and HTTP / Wasm / Local tri-mode parity tests (`sdks/instantsearch/test/instantsearch.test.mjs`)
  - **Kana Compound Infix Search & Wide Expansion Optimization (`v0.7.0`)**: `SectionKind::KanaInfix = 9` suffix dictionary (opt-in in `v0.7.x`, on by default since `v0.8.0`; disable with `kana_infix = false` / `silt build --no-kana-infix`, `MatchKind::Infix`, partial highlighting, lazy CRC32C) and doc-id windowed scoring for wide term expansions (`>= 32` terms)
  - **Query Pipeline Performance & Compressed Stored Fields (`v0.8.0`)**: Windowed dense scoring, per-document facet value columns, full-column range scans, cached edit-distance rows, exact candidate selection for multi-key sorts, shared posting lists, and `SectionKind::CompressedStoredDocs = 10` (LZ4 blocks with a shared dictionary; on by default, disable with `compress_stored = false` / `silt build --no-compress-stored` for readers up to `v0.7.1`), plus HTTP keep-alive in `silt serve`
  - **ASCII Word Infix Search (`v0.9.0`)**: `book` finds `MacBook` through the same `SectionKind::KanaInfix = 9` section (on by default; disable with `ascii_infix = false` / `silt build --no-ascii-infix`). Suffixes are grouped under short keys of at most 128 suffixes to keep the section small, and readers from `v0.7.0` on still open the file. Verified by `crates/silt-builder/tests/differential_ascii_infix.rs`
  - **Closest Match First & Faster Expansions (`v0.9.0`)**: A term never counts as rarer than a closer match of the same token, so the searched word ranks above rare lookalikes (`crates/silt-builder/tests/differential_rarity.rs`). The typo walk looks up only the characters that can follow, rare terms are visited only in the window that holds them, and sorted searches with `relevancy_strictness` re-rank only matches that can be returned
  - **Faster Search, Filters, Facets & Geo (`v0.10.0`)**: Results are ordered and explained only for the hits a response needs, posting lists and positions are decoded in groups, and numeric columns, geo filters, exclusions, statistics, and ratings are read in bulk. Common Japanese and English characters are normalized without Unicode tables, and searching the values of a facet reuses one buffer. `silt build` reads rows as a stream, keeps positions in a flat list, and frees each section once it is copied into the file image, which lowers peak memory by about 40%. The files it writes stay byte-for-byte the same
  - **Security Hardening (`v0.10.0`)**: Encrypted builds never write plaintext to disk and keep the old index when they fail (`build_from_path_encrypted`), false counts in a `Positions` section cannot exhaust memory, `silt serve` limits how long a request may take to arrive and refuses keyless reloads from other websites, and views and triggers cannot call `silt_open*`, `silt_reload*`, or `silt_close` (`docs/security.md`)
  - **Complete InstantSearch Pages (`v0.10.1`)**: The InstantSearch adapter and the `silt serve` Algolia endpoints collect as many candidates as the pagination window holds, so every page that `nbPages` counts has results. `--max-offset` raises `max_candidate_limit` when it is smaller than the window
  - **Search Policy Hardening (`v0.11.0`)**: `allowed_attributes` covers everything a query can name, and responses, index information, and `rendering_content` leave out all other attributes. `allowed_query_attributes` lists attributes that queries may use although hits leave them out. `max_sorts`, `max_boosts`, `max_polygon_vertices`, and a limit on the stored texts read for phrases stop small requests that kept a server busy for seconds. A retried query checks each document and looks up each word only once, and `silt serve` gives up a batch of searches after 5 seconds. An unknown key in a policy JSON is an error (`docs/security.md`, `docs/query-spec.md`)
  - **Bounded Memory & Exact Integers (`v0.12.0`)**: A search keeps only the candidates that its response can still need (`crates/silt-engine/src/index/candidates.rs`). Searches, request bodies, and responses of more than 1 MB share a `MemoryBudget` (`crates/silt-engine/src/budget.rs`, `silt serve --memory-budget`), so 120 heavy searches at once no longer exhaust a small server: they wait for each other, and return `503` after 5 seconds. `i64` and `u32` columns are compared as integers in filters and `distinct`, and numeric bounds in JSON can be strings (`Number` in `crates/silt-engine/src/types.rs`). Verified by `crates/silt-builder/tests/memory_budget.rs` and `crates/silt-builder/tests/differential_numbers.rs`

## Roadmap Status (`docs/roadmap.md`)

All three InstantSearch.js read-only search parity phases in [`docs/roadmap.md`](docs/roadmap.md) are complete:
- **Phase 1 (Completed)**: Filter, Facet & Protocol Correctness — all 7 items verified across HTTP / Wasm / Local
- **Phase 2 (Completed)**: Core Missing Widgets & Query Controls — all 6 groups verified across HTTP / Wasm / Local
- **Phase 3 (Completed)**: Engine & `.silt` Format Extensions — `geoSearch`, `advancedSyntax` (+ optional `Positions` section), `relevantSort`, and EN/JA `removeStopWords` / `ignorePlurals` verified across `ReferenceEngine` differential tests, `.silt` v1 backward-compatibility tests, and HTTP / Wasm / Local tri-mode parity tests

## Verify Toolchain, Guardrails & Containers

```bash
just check        # fmt, clippy (-D warnings), nextest (--workspace --all-features), cargo-deny, rustdoc -D warnings
just test-sdks    # JS/TS, InstantSearch, Go, Ruby, Rust SDK tests
just test-wasm    # Build silt-wasm + SQLite Wasm adapter E2E tests
just test-docker  # FROM scratch build/verify + locked-down distroless/cc-debian12:nonroot E2E
just bench-1m     # 1M synthetic benchmark
just bench-5m     # 5M stretch benchmark
```

## Release & Post-v1 Verification

- **Latest Release (`v0.12.0`)**: Published on **crates.io** (`silt-engine`, `silt-builder`, `silt-cli`, `silt-rusqlite`, `silt-sqlite`, `silt-ffi`, `silt-wasm`), **npm** (`@shiroemons/silt`, `@shiroemons/silt-wasm`, `@shiroemons/silt-instantsearch`), **RubyGems** (`silt-search`), and **GitHub Releases / GHCR** (prebuilt Linux/macOS/Windows CLI & SQLite extensions, `ghcr.io/shiroemons/sqlite-silt`). Remember the **English GitHub Release Notes** rule in `AGENTS.md` after every tagged release.
- **5M-Document Stretch Benchmark (All Targets Passed, measured with `v0.10.0`)**:
  - `silt build` (5M docs): **`17.95s`** (`<= 3m`)
  - `.silt` file size: **`330.4 MB`** vs raw `2.26 GB` (**`0.146x`** `<= 1.5x`)
  - Cold `silt_open`: **`0.07–0.08ms`** (`< 20ms`)
  - Simple query + filter + 3 facets: p50 **`7.51ms`**, p99 **`8.84ms`** (`< 20ms`)
  - Typo query (dist 1–2): p50 **`3.17ms`**, p99 **`4.65ms`** (`< 25ms`)
  - Query-only peak memory footprint: **`31.9 MB`** (`<= 256MB`)
- **Fuzzing Harness (`fuzz/` & `crates/silt-builder/tests/fuzz_regression.rs`)**:
  - `cargo-fuzz` targets `silt_binary_open` and `query_json_decode` (`just fuzz-binary`, `just fuzz-query`) plus stable-Rust deterministic mutation & `proptest` regression suite running under `just check`.
