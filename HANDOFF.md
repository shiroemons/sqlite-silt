# Antigravity / Agent Handoff Guide

This repository contains the complete **M0 baseline** for **Silt**:
- Strict Rust workspace configuration (`Cargo.toml`, `clippy.toml`, `rustfmt.toml`, `deny.toml`, `justfile`)
- Engineering constitution (`AGENTS.md`)
- Core specifications (`docs/architecture.md`, `docs/format-spec.md`, `docs/query-spec.md`, `docs/milestones.md`)
- Hardened Dockerfiles (`Dockerfile`, `docker/examples/Dockerfile.distroless`)
- CI workflow (`.github/workflows/ci.yml`)
- Compilable 4-crate skeleton (`silt-engine`, `silt-builder`, `silt-cli`, `silt-sqlite`)

## First Steps After Opening This Workspace

1. Initialize Git (if not already initialized):
   ```bash
   git init -b main
   git add .
   git commit -m "chore: initialize silt workspace, guardrails, and M0 specs"
   ```
2. Verify toolchain & guardrails:
   ```bash
   just check
   ```
   *(Requires `cargo-nextest`, `cargo-deny`, and `just` installed locally.)*

## Suggested First Prompt for Antigravity

> `AGENTS.md` と `docs/` 配下の仕様書 4 本（`architecture.md`, `format-spec.md`, `query-spec.md`, `milestones.md`）をすべて読んでから作業を開始してください。
>
> まず現在のワークスペースで `just check` が通ることを確認し、続けて **M0 の残り（決定論的な日本語＋英数ECカタログ疑似データ生成器 1万件/100万件 と、圧縮・枝刈りなしの総当たり正解器 Reference Engine）** を実装してください。
>
> すべての変更で `AGENTS.md` の Rust ガードレール（`unwrap`/`expect`/`panic`/unchecked indexing 禁止、`unsafe` 隔離、Newtype 徹底）を厳守し、完了時に `just check` が警告ゼロで通ることを検証してください。
