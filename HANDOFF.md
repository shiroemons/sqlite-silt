# Antigravity / Agent Handoff Guide

This repository has completed **M0 (Specs & Oracle)**, **M1 (Core Index & BM25F)**, **M2 (Speed, Typo & Facets)**, and **M3 (Merchandising)** for **Silt**:
- Strict Rust workspace configuration (`Cargo.toml`, `clippy.toml`, `rustfmt.toml`, `deny.toml`, `justfile`, Rust `1.100.1`)
- Engineering constitution (`AGENTS.md`) and core specifications (`docs/architecture.md`, `docs/format-spec.md`, `docs/query-spec.md`, `docs/milestones.md`)
- Hardened Dockerfiles (`Dockerfile`, `docker/examples/Dockerfile.distroless`) and CI workflow (`.github/workflows/ci.yml`)
- 4-crate workspace (`silt-engine`, `silt-builder`, `silt-cli`, `silt-sqlite`)
- **M0 (Specs & Oracle)**:
  - Query / response / merchandising types (`crates/silt-engine/src/query.rs`) and `ja_en_default` normalizer, tokenizer, and Damerau-Levenshtein distance (`crates/silt-engine/src/text.rs`)
  - Deterministic O(1)-memory JA + ASCII synthetic e-commerce catalog generator for `10k` / `1m` presets (`crates/silt-engine/src/synth.rs`)
  - Brute-force Reference Engine oracle (`crates/silt-engine/src/reference.rs`), Golden Query Suite (`benchmarks/golden_queries.jsonl`), and oracle tests (`crates/silt-engine/tests/reference_oracle.rs`)
- **M1 (Core Index & BM25F)**:
  - `.silt` v1 Little-Endian binary format with 64B header, 16B footer, 8B alignment, 24B TOC, Castagnoli CRC32C, and Fast Field columns (`crates/silt-engine/src/format.rs`)
  - 128-doc block-compressed postings using delta encoding + bitpacking with per-block `max_block_score` (`crates/silt-engine/src/postings.rs`)
  - `mmap`-backed `Index` reader, FST vocabulary lookup, reusable `SearchScratch`, BM25F scoring, and untrusted/corrupted file hardening (`crates/silt-engine/src/index.rs`)
  - Parallel `.silt` v1 writer with atomic writes and SQLite / JSONL extractors (`crates/silt-builder/src/writer.rs`, `crates/silt-builder/src/lib.rs`)
  - Full `silt build`, `silt inspect [--verify]`, and `silt query` CLI commands (`crates/silt-cli/src/main.rs`, `crates/silt-cli/tests/cli_e2e.rs`)
- **M2 (Speed, Typo & Facets)**:
  - Zero-allocation FST `PrefixAutomaton` (`0.85`) and stack-allocated UTF-8 `DamerauLevenshteinAutomaton` (`1–3: 0`, `4–7: 1 / 0.70`, `8+: 2 / 0.50`) (`crates/silt-engine/src/automaton.rs`)
  - Portable `RoaringFacets` binary codec with lazy `OnceLock` bitmap caching and `and_cardinality` facet counts (`crates/silt-engine/src/facets.rs`)
  - Block-Max WAND Top-K pruning over 128-doc blocks with `AllowedBitmap` skipping (`crates/silt-engine/src/wand.rs`)
  - 1M streaming chunked parallel builder + 1M release benchmark passing all M2 targets (`build`: `3.80s <= 30s`, size: `0.21x <= 1.5x`, cold open: `0.08–0.16ms < 10ms`, simple+filter+3facets p99: `4.01ms < 10ms`, typo dist 1–2 p99: `3.49ms < 15ms`, query-only peak memory footprint: `7.0MB <= 128MB`)
- **M3 (Merchandising)**:
  - Shared merchandising schema types (`BoostNorm`, `RuleAction`, `MerchandisingRule`) persisted in `IndexMetadata` and built from `BuildSchema` / `SchemaConfig` (`crates/silt-engine/src/merchandising.rs`)
  - FST synonym expansion (`MatchKind::Synonym`, `decay = 0.60`), Fast Field `boost` (`log1p` / `linear`), query-time `affinity`, persisted rules (`boost` / `demote` / `exclude`), `exclude > pin` precedence, organic top-window `diversity`, `pin` + `pin_ignore_filters`, and full `explain` breakdown (`crates/silt-engine/src/index.rs`)
  - 100% differential agreement between `Index` and full `ReferenceEngine::search()` across `benchmarks/golden_queries.jsonl` and all M3 merchandising scenarios on 10K synthetic docs (`crates/silt-builder/tests/differential_m3.rs`)

## Verify Toolchain & Guardrails

```bash
just check
```

*(Runs `cargo fmt --check`, `cargo clippy --workspace --all-targets --all-features -- -D warnings`, `cargo nextest run` for workspace + isolated `silt-sqlite`, `cargo deny check`, and `RUSTDOCFLAGS="-D warnings" cargo doc`.)*

## Suggested Next Prompt for Antigravity (M4)

> `AGENTS.md` と `docs/` 配下の仕様書 4 本（`architecture.md`, `format-spec.md`, `query-spec.md`, `milestones.md`）をすべて読んでから作業を開始してください。
>
> まず現在のワークスペースで `just check` が通ることを確認し、続けて **M4（SQLite Ext & Containers）** を実装してください：
> - `silt-sqlite` の C-ABI SQLite ロード可能拡張本実装（`sqlite3_silt_init`）：
>   - グローバルレジストリ `RwLock<HashMap<String, Arc<Index>>>` と、新 `.silt` 検証後の短時間 write lock スワップによる無停止 `silt_reload`
>   - スカラ関数：`silt_open(alias, path)`, `silt_reload(alias, path)`, `silt_info(alias)`, `silt_close(alias)`, `silt_search(alias, query_json)`
>   - テーブル値関数（Virtual Table）：`silt_hits(alias, query_json)`（`rank INTEGER, doc_id INTEGER, score REAL, pinned INTEGER` を返し、`items` テーブルとのライブ在庫 JOIN が動くこと）
>   - すべての `extern "C"` / SQLite コールバックを `ffi_panic_boundary`（`catch_unwind`）で保護し、`unsafe` ブロックには `#[expect(unsafe_code, reason = "...")]` と `// SAFETY:` コメントを徹底
> - 並行 `silt_search` + `silt_reload` ストレステスト、および実 SQLite（`load_extension`）経由のハイブリッド JOIN 結合テスト
> - `Dockerfile` / `docker/examples/Dockerfile.distroless` の整備、ロックダウンコンテナ（`--read-only --cap-drop=ALL --security-opt=no-new-privileges:true --user 65532:65532 --memory=128m`）E2E 検証、および GitHub Releases & GHCR マルチアーチ配布用 CI ワークフロー追加
>
> すべての変更で `AGENTS.md` の Rust ガードレール（`unwrap`/`expect`/`panic`/unchecked indexing 禁止、`unsafe` 隔離、Newtype 徹底）を厳守し、完了時に `just check` が警告ゼロで通ることを検証してください。
>
> 機能ごとに英語でコミットしてください。
