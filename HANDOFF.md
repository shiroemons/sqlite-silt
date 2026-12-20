# Antigravity / Agent Handoff Guide

This repository has completed **M0 (Specs & Oracle)** and **M1 (Core Index & BM25F)** for **Silt**:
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
  - 10K BM25F differential tests against `ReferenceEngine`, `proptest` corruption fuzzing, and SQLite/JSONL E2E tests (`crates/silt-builder/tests/differential_m1.rs`)

## Verify Toolchain & Guardrails

```bash
just check
```

*(Runs `cargo fmt --check`, `cargo clippy --workspace --all-targets --all-features -- -D warnings`, `cargo nextest run` for workspace + isolated `silt-sqlite`, `cargo deny check`, and `RUSTDOCFLAGS="-D warnings" cargo doc`.)*

## Suggested Next Prompt for Antigravity (M2)

> `AGENTS.md` と `docs/` 配下の仕様書 4 本（`architecture.md`, `format-spec.md`, `query-spec.md`, `milestones.md`）をすべて読んでから作業を開始してください。
>
> まず現在のワークスペースで `just check` が通ることを確認し、続けて **M2（Speed, Typo & Facets）** を実装してください：
> - FST 語彙に対する **末尾トークン Prefix 検索**（`decay = 0.85`）および **段階的 Damerau-Levenshtein DFA**（1–3文字: 0 / 4–7文字: 1 `0.70` / 8文字以上: 2 `0.50`）
> - `RoaringFacets` セクションのエンコード／デコード（ポータブル Roaring Bitmap によるファセットフィルタ・`and_cardinality` 高速ファセット集計）と数値 Fast Field レンジフィルタ（`gte`/`gt`/`lte`/`lt`）
> - 128-doc ブロックの `max_block_score` を活用した **Block-Max WAND** 枝刈りによる Top-K 候補抽出
> - `ReferenceEngine` に対する 10K 疑似カタログでの差分テスト（Typo / Prefix / フィルタ / ファセット集計 / WAND 枝刈り有効時でヒット・スコア `1e-5`・ファセット件数 100% 一致）
> - `silt bench --preset 1m` での 1M ドキュメント計測（ビルド時間・ファイルサイズ・cold open・p99 レイテンシ・RSS）と目標達成確認
>
> すべての変更で `AGENTS.md` の Rust ガードレール（`unwrap`/`expect`/`panic`/unchecked indexing 禁止、`unsafe` 隔離、Newtype 徹底）を厳守し、完了時に `just check` が警告ゼロで通ることを検証してください。
>
> 機能ごとに英語でコミットしてください。
