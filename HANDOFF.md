# Antigravity / Agent Handoff Guide

This repository has completed **M0 (Specs & Oracle)**, **M1 (Core Index & BM25F)**, and **M2 (Speed, Typo & Facets)** for **Silt**:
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
  - 1M streaming chunked parallel builder + 10K M2 differential tests (`crates/silt-builder/tests/differential_m2.rs`)
  - 1M release benchmark passing all M2 targets (`build`: `3.80s <= 30s`, size: `0.21x <= 1.5x`, cold open: `0.08–0.16ms < 10ms`, simple+filter+3facets p99: `4.01ms < 10ms`, typo dist 1–2 p99: `3.49ms < 15ms`, query-only peak memory footprint: `7.0MB <= 128MB`)

## Verify Toolchain & Guardrails

```bash
just check
```

*(Runs `cargo fmt --check`, `cargo clippy --workspace --all-targets --all-features -- -D warnings`, `cargo nextest run` for workspace + isolated `silt-sqlite`, `cargo deny check`, and `RUSTDOCFLAGS="-D warnings" cargo doc`.)*

## Suggested Next Prompt for Antigravity (M3)

> `AGENTS.md` と `docs/` 配下の仕様書 4 本（`architecture.md`, `format-spec.md`, `query-spec.md`, `milestones.md`）をすべて読んでから作業を開始してください。
>
> まず現在のワークスペースで `just check` が通ることを確認し、続けて **M3（Merchandising）** を実装してください：
> - `IndexMetadata` / `BuildSchema` への **シノニム辞書**（`MatchKind::Synonym`, `decay = 0.60`）・**デフォルトルール**（`boost` / `demote` / `exclude`）・Fast Field ブースト正規化設定（`log1p` / `linear`）の永続化と `silt-engine` での読み込み
> - Top-K 候補に対する **Re-ranking & Merchandising パイプライン**（`docs/query-spec.md` の適用順を厳守）：
>   1. Fast Field `boost`（デフォルト `log1p(max(0, v))`、設定時 `linear`）
>   2. クエリ時ユーザー `affinity`（`"field:value" -> additive boost`）
>   3. ルールによる `rule_boost` / `rule_penalty` / `exclude`
>   4. `exclude` 最優先（`pin` およびオーガニック結果を必ず上書き）
>   5. オーガニック上位ウィンドウに対する `diversity` パス（`field`, `max_per_window`, `window`）
>   6. `pin` 挿入（宣言順・オーガニックからの重複排除・`pin_ignore_filters` 対応）
>   7. `explain: true` の完全出力（`text_score + business_boost + affinity_boost + rule_boost - rule_penalty == hit.score` を `1e-4` 以内で保証）
> - `ReferenceEngine::search()`（フル機能オラクル）に対する 10K 疑似カタログでの全機能差分テスト、および `benchmarks/golden_queries.jsonl` 全クエリの `Index` vs `ReferenceEngine` 100% 一致検証
>
> すべての変更で `AGENTS.md` の Rust ガードレール（`unwrap`/`expect`/`panic`/unchecked indexing 禁止、`unsafe` 隔離、Newtype 徹底）を厳守し、完了時に `just check` が警告ゼロで通ることを検証してください。
>
> 機能ごとに英語でコミットしてください。
