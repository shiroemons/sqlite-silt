# Silt

Read-only, `mmap`-backed, typo-tolerant search engine and SQLite loadable extension written in Pure Rust.

Designed for **1M–10M short-to-medium documents** (Japanese + ASCII first), **p99 < 15ms**, and **RSS < 128MB** on low-cost VPS or lightweight containers (Docker / Cloud Run / Fly.io), without running a separate search daemon.

## Key Features (v1 Target)

- **CQRS / Read-Only Architecture**: Offline CLI builds an immutable `.silt` snapshot; online queries `mmap` it with zero-copy startup (< 10ms) and lock-free `Arc` hot reloads (`silt_reload`).
- **Typo Tolerance & Prefix Search**: `fst` vocabulary + Damerau-Levenshtein DFA (adjacent swaps = distance 1) with staged thresholds.
- **Fast Filtering & Facets**: Roaring Bitmaps (`and_cardinality`) instead of slow SQL `GROUP BY`.
- **BM25F + Block-Max WAND**: 128-doc bitpacked posting blocks with early block pruning.
- **Merchandising Built-In**: Synonyms, custom business boosts, rules (pin / exclude / boost / demote), top-window diversity, query-time affinity, and full score `explain`.
- **SQLite Hybrid Queries**: Fetch top-K hits via `silt_hits()` and `JOIN` live SQLite tables for real-time stock, pricing, and visibility.
- **Container-First & Minimal**: `FROM scratch` artifact image (`silt` static musl CLI + `libsilt.so` glibc 2.28 extension) ready for `distroless/cc-debian12:nonroot`.

## Workspace Structure

```text
silt/
├── crates/
│   ├── silt-engine/   # Pure Rust search core (zero SQLite dependency)
│   ├── silt-builder/  # Offline .silt index builder (rayon parallel)
│   ├── silt-cli/      # Standalone CLI (build / query / inspect / bench)
│   └── silt-sqlite/   # Thin C-ABI SQLite loadable extension (cdylib)
├── docs/              # Architecture, binary format, query spec, milestones
├── docker/examples/   # Distroless Cloud Run / Fly.io template & schema
└── benchmarks/        # Synthetic catalog generator & golden queries
```

## Quick Start

```bash
# Run full guardrail checks (fmt, clippy, nextest, cargo-deny, rustdoc)
just check

# Inspect CLI help
cargo run -p silt-cli -- --help
```

## Documentation

- [`AGENTS.md`](AGENTS.md) — Engineering guardrails & AI coding rules
- [`HANDOFF.md`](HANDOFF.md) — Workspace onboarding & next-step prompt
- [`docs/architecture.md`](docs/architecture.md) — System design, Non-Goals, container patterns
- [`docs/format-spec.md`](docs/format-spec.md) — `.silt` binary format v1 specification
- [`docs/query-spec.md`](docs/query-spec.md) — SQL API, JSON query schema, scoring & merchandising
- [`docs/milestones.md`](docs/milestones.md) — M0–M4 milestones & benchmark targets

## License

Dual-licensed under either [MIT](LICENSE-MIT) or [Apache-2.0](LICENSE-APACHE), at your option.
