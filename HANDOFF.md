# Antigravity / Agent Handoff Guide

This repository has completed **all v1 milestones (M0–M4)** and shipped **`v0.4.0`** for **Silt**:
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
- **Post-M4 Additions (`v0.2.0`–`v0.4.0`)**:
  - **Default AEAD Encryption (`SILTENC\0` v1)**: Pure-Rust `XChaCha20-Poly1305` 64 KiB STREAM envelope with `HKDF-SHA256` (`<out>.key`) and `Argon2id` (`--passphrase`) + `Zeroizing` RAM scrubbing (`crates/silt-engine/src/crypto.rs`)
  - **Security & `SearchPolicy` Guardrails**: Anti-scraping pagination/facet/filter caps, `SearchPolicy::strict_public()`, `silt serve` API/admin keys, `--reload-dir`, `--cors-origin`, and SQLite `SILT_ALLOWED_DIR` (`docs/security.md`)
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

## Next Planned Work (`docs/roadmap.md`)

Full search-side parity roadmap for **Algolia InstantSearch.js** (read-only search capabilities only; no real-time write APIs) is tracked in [`docs/roadmap.md`](docs/roadmap.md):
- **Phase 1 (Completed)**: Filter, Facet & Protocol Correctness — all 7 items implemented and verified across `silt-engine`, `silt serve`, and `@shiroemons/silt-instantsearch` (HTTP / Wasm / Local)
- **Phase 2 (Completed)**: Core Missing Widgets & Query Controls — all 6 groups (`snippet`, `distinct`, `restrictSearchableAttributes`, typo/prefix/`AND`/`removeWords`/`optionalWords`/`enableSynonyms`, `sortFacetValuesBy`/`ratingMenu`/`dynamicWidgets`, `ruleContexts`/`userData`/`appliedRules`/`_rankingInfo`/`queryID`/`POST /1/indexes/:indexName/query`) implemented and verified across HTTP / Wasm / Local
- **Phase 3 (Next — Engine & `.silt` Format Extensions)**:
  - `geoSearch` (`_geoloc`, `aroundLatLng`, `aroundRadius`, `aroundPrecision`, `minimumAroundRadius`, `insideBoundingBox`, `insidePolygon`, distance sort, `_rankingInfo.geoDistance`)
  - `advancedSyntax` (`-term` query exclusions and optional positional postings for exact `"phrase search"`)
  - `relevantSort` (`relevancyStrictness` / `appliedRelevancyStrictness` on virtual replica sorted queries)
  - Language-aware query processing (`removeStopWords` and `ignorePlurals`)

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

- **Latest Release (`v0.4.0`)**: Published on **crates.io** (`silt-engine`, `silt-builder`, `silt-cli`, `silt-rusqlite`, `silt-sqlite`, `silt-ffi`, `silt-wasm`), **npm** (`@shiroemons/silt`, `@shiroemons/silt-wasm`, `@shiroemons/silt-instantsearch`), **RubyGems** (`silt-search`), and **GitHub Releases / GHCR** (`ghcr.io/shiroemons/sqlite-silt`). Remember the **English GitHub Release Notes** rule in `AGENTS.md` after every tagged release.
- **5M-Document Stretch Benchmark (All Targets Passed)**:
  - `silt build` (5M docs): **`19.89s`** (`<= 3m`)
  - `.silt` file size: **`473.6 MB`** vs raw `2.26 GB` (**`0.209x`** `<= 1.5x`)
  - Cold `silt_open`: **`0.08–0.48ms`** (`< 20ms`)
  - Simple query + filter + 3 facets: p50 **`18.08ms`**, p99 **`19.38ms`** (`< 20ms`)
  - Typo query (dist 1–2): p50 **`9.04ms`**, p99 **`10.15ms`** (`< 25ms`)
  - Query-only peak memory footprint: **`25.5 MB`** (`<= 256MB`)
- **Fuzzing Harness (`fuzz/` & `crates/silt-builder/tests/fuzz_regression.rs`)**:
  - `cargo-fuzz` targets `silt_binary_open` and `query_json_decode` (`just fuzz-binary`, `just fuzz-query`) plus stable-Rust deterministic mutation & `proptest` regression suite running under `just check`.

## Suggested Next Prompt for Antigravity (InstantSearch Parity — Phase 3)

> `AGENTS.md` と `docs/` 配下の仕様書・ロードマップ（`roadmap.md`, `query-spec.md`, `architecture.md`, `format-spec.md`）を読んでから作業を開始してください。
>
> まず現在のワークスペースで `just check` と `just test-sdks` が通ることを確認し、続けて **`docs/roadmap.md` の Phase 3（Engine & `.silt` Format Extensions）** を既存の `.silt` v1 ファイルとの後方互換性（新セクションはオプショナル、Little-Endian・8 バイトアラインメント・CRC32C 保護維持）を保ちつつ、`silt-engine`・`silt-builder`・`crates/silt-cli/src/instantsearch.rs`・`sdks/instantsearch/src/index.mjs`（HTTP / Wasm / Local 三環境）で一貫実装してください：
> - **`geoSearch` ウィジェットと空間フィルタ・距離ソート**:
>   - `_geoloc`（`lat` / `lng`）を Fast Field（またはコンパクトな空間列）として格納し、既存インデックスとの互換性を保つこと
>   - `aroundLatLng`、`aroundRadius`（数値 / `"all"`）、`aroundPrecision`、`minimumAroundRadius`、`insideBoundingBox`、`insidePolygon`、距離ソート、および `_rankingInfo.geoDistance` / `_rankingInfo.matchedGeoLocation` を実装すること
> - **`advancedSyntax`（フレーズ検索・除外語 `-term`）**:
>   - `silt-engine` で `-term` 除外クエリをサポートすること
>   - オプショナルな位置情報（positional postings）セクションまたは既存フォーマット拡張により `"exact phrase"` 検索を実現し、位置情報を持たない既存 `.silt` インデックスでも安全にフォールバック・動作すること
> - **`relevantSort`（`relevancyStrictness`）**:
>   - 仮想レプリカのソート付きクエリで `relevancyStrictness`（0–100）による関連度しきい値フィルタとレスポンスの `appliedRelevancyStrictness` を実装すること
> - **言語依存クエリ処理（`removeStopWords` / `ignorePlurals`）**:
>   - クエリ／ロケール単位で設定可能なストップワード除去と英語・日本語向けの単複形・表記揺れ正規化（`removeStopWords`, `ignorePlurals`）を実装すること
> - **検証とドキュメント同期**:
>   - `ReferenceEngine` との Differential Test で hits / scores（`1e-5` 許容）/ facets / `facets_stats` / `_rankingInfo` が 100% 一致すること
>   - 既存の `.silt` v1 インデックスがそのまま開けて検索できる後方互換テストを含めること
>   - HTTP (`silt serve`)・Wasm (`createSiltWasmSearchClient`)・Local (`createSiltLocalSearchClient`) の三環境テストを追加すること
>   - 完了した項目を `docs/roadmap.md`（チェックボックス）・`docs/format-spec.md`・`docs/query-spec.md`・`HANDOFF.md` へ反映すること
>
> すべての変更で `AGENTS.md` の Rust ガードレール（`unwrap`/`expect`/`panic`/unchecked indexing 禁止、`unsafe` 隔離、Newtype 徹底）を厳守し、完了時に `just check` と `just test-sdks` が警告ゼロで通ることを検証してください。
>
> 機能ごとに英語でコミットしてください。
