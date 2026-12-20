# Antigravity / Agent Handoff Guide

This repository has completed **M0 (Specs & Oracle)** for **Silt**:
- Strict Rust workspace configuration (`Cargo.toml`, `clippy.toml`, `rustfmt.toml`, `deny.toml`, `justfile`, Rust `1.100.1`)
- Engineering constitution (`AGENTS.md`) and core specifications (`docs/architecture.md`, `docs/format-spec.md`, `docs/query-spec.md`, `docs/milestones.md`)
- Hardened Dockerfiles (`Dockerfile`, `docker/examples/Dockerfile.distroless`) and CI workflow (`.github/workflows/ci.yml`)
- 4-crate workspace (`silt-engine`, `silt-builder`, `silt-cli`, `silt-sqlite`)
- Query / response / merchandising types (`crates/silt-engine/src/query.rs`) and `ja_en_default` normalizer, tokenizer, and Damerau-Levenshtein distance (`crates/silt-engine/src/text.rs`)
- Deterministic O(1)-memory JA + ASCII synthetic e-commerce catalog generator for `10k` / `1m` presets (`crates/silt-engine/src/synth.rs`, wired into `silt bench --preset 10k|1m`)
- Uncompressed, unpruned brute-force Reference Engine oracle (`crates/silt-engine/src/reference.rs`)
- Golden Query Suite (`benchmarks/golden_queries.jsonl`) and integration tests (`crates/silt-engine/tests/reference_oracle.rs`)

## Verify Toolchain & Guardrails

```bash
just check
```

*(Runs `cargo fmt --check`, `cargo clippy --workspace --all-targets --all-features -- -D warnings`, `cargo nextest run`, `cargo deny check`, and `RUSTDOCFLAGS="-D warnings" cargo doc`.)*

## Suggested Next Prompt for Antigravity (M1)

> `AGENTS.md` と `docs/` 配下の仕様書 4 本（`architecture.md`, `format-spec.md`, `query-spec.md`, `milestones.md`）をすべて読んでから作業を開始してください。
>
> まず現在のワークスペースで `just check` が通ることを確認し、続けて **M1（Core Index & BM25F）** を実装してください：
> - `docs/format-spec.md` 準拠の `.silt` v1 バイナリ Writer（`silt-builder`）および `mmap` Reader（`silt-engine`：64B ヘッダ・16B フッタ・8B アライメント・TOC・CRC32C 検証・不正/切り詰めファイル耐性）
> - FST 語彙（`fst::Map`）と 128-doc ブロック圧縮ポスティング（delta / bitpacking）
> - `silt-engine` での BM25F 検索実装と、`ReferenceEngine` に対する 10K 疑似カタログでの差分テスト（ヒット・スコア `1e-5` 許容差の完全一致）
> - `silt-cli` の `silt build` / `silt inspect [--verify]` / `silt query` 本実装
>
> すべての変更で `AGENTS.md` の Rust ガードレール（`unwrap`/`expect`/`panic`/unchecked indexing 禁止、`unsafe` 隔離、Newtype 徹底）を厳守し、完了時に `just check` が警告ゼロで通ることを検証してください。
