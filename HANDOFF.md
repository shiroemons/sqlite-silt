# Antigravity / Agent Handoff Guide

This repository has completed **all v1 milestones** (**M0–M4**) for **Silt**:
- Strict Rust workspace configuration (`Cargo.toml`, `clippy.toml`, `rustfmt.toml`, `deny.toml`, `justfile`, Rust `1.100.1`)
- Engineering constitution (`AGENTS.md`) and core specifications (`docs/architecture.md`, `docs/format-spec.md`, `docs/query-spec.md`, `docs/milestones.md`)
- Hardened Dockerfiles (`Dockerfile`, `docker/examples/Dockerfile.distroless`, `docker/Dockerfile.e2e`) and CI/Release workflows (`.github/workflows/ci.yml`, `.github/workflows/release.yml`)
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
- **M4 (SQLite Ext & Containers)**:
  - Version-safe SQLite 3.3.7+ C-ABI layer (`crates/silt-sqlite/src/ffi.rs`) with compile-time `offset_of!` layout tests, supporting Debian 12's SQLite `3.40.1` through `3.54+` without `rusqlite` feature conflicts
  - `#![forbid(unsafe_code)]` global `IndexRegistry` (`RwLock<HashMap<String, Arc<Index>>>`) with pre-validated zero-downtime `silt_reload` (`crates/silt-sqlite/src/registry.rs`)
  - C-ABI entry point `sqlite3_silt_init`, 5 scalar functions (`silt_open`, `silt_reload`, `silt_info`, `silt_close`, `silt_search`), and eponymous table-valued function `silt_hits(alias, query_json)` — every `extern "C"` callback protected by `ffi_panic_boundary` (`catch_unwind`) (`crates/silt-sqlite/src/lib.rs`, `crates/silt-sqlite/src/vtab.rs`)
  - Concurrent 8-thread search + 60-reload stress test and real `sqlite3` `.load` hybrid live-stock `JOIN` integration test (`crates/silt-sqlite/tests/extension_e2e.rs`)
  - Multi-arch `FROM scratch` artifact image (`Dockerfile`) with `readelf -d` static/glibc linkage audit, hardened Distroless CC example (`docker/examples/Dockerfile.distroless`), locked-down `--read-only --cap-drop=ALL --security-opt=no-new-privileges:true --user 65532:65532 --memory=128m` E2E verification (`docker/Dockerfile.e2e`, `docker/e2e_harness.c`), and GitHub Releases + GHCR multi-arch release CI (`.github/workflows/ci.yml`, `.github/workflows/release.yml`)

## Verify Toolchain, Guardrails & Containers

```bash
just check        # fmt, clippy (-D warnings), nextest (--workspace --all-features), cargo-deny, rustdoc (-D warnings)
just test-docker  # FROM scratch build/verify + locked-down distroless/cc-debian12:nonroot E2E
```

## Next Steps (Release & Post-v1)

- **Cut `v0.1.0` Release**:
  1. Update placeholder repository metadata in `Cargo.toml` (`repository = "https://github.com/shiroemons/silt"`) and `README.md` with quickstart examples (CLI, SQLite `.load`, Docker Distroless).
  2. Push an annotated tag `v0.1.0` to trigger `.github/workflows/release.yml` (publishes `linux-amd64` / `linux-arm64` tarballs + SHA256 to GitHub Releases and multi-arch `FROM scratch` image to `ghcr.io/shiroemons/silt`).
- **Post-v1 Hardening & Stretch Targets**:
  - Run 5M-document stretch benchmark (`p99 < 20ms`, `typo p99 < 25ms`, `RSS <= 256MB`, `build <= 3m`).
  - Add `cargo-fuzz` harness for untrusted `.silt` binary parsing and query JSON decoding.
