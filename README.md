# Silt

Read-only, `mmap`-backed, typo-tolerant search engine and SQLite loadable extension written in Pure Rust.

Designed for **1M–10M short-to-medium documents** (Japanese + ASCII first), **p99 < 15ms**, and **RSS < 128MB** on low-cost VPS or lightweight containers (Docker / Cloud Run / Fly.io), without running a separate search daemon.

## Key Features

- **CQRS / Read-Only Architecture**: Offline CLI builds an immutable `.silt` snapshot; online queries `mmap` it with zero-copy startup (< 10ms) and lock-free `Arc` hot reloads (`silt_reload`).
- **Typo Tolerance & Prefix Search**: `fst` vocabulary + Damerau-Levenshtein DFA (adjacent swaps = distance 1) with staged thresholds (`1–3: 0`, `4–7: 1`, `8+: 2`) and trailing-token prefix expansion.
- **Fast Filtering & Facets**: Portable Roaring Bitmaps (`and_cardinality`) instead of slow SQL `GROUP BY`, plus numeric Fast Field range filters.
- **BM25F + Block-Max WAND**: 128-doc bitpacked posting blocks with early block pruning.
- **Merchandising Built-In**: Synonyms, custom Fast Field boosts (`log1p` / `linear`), persisted rules (`boost` / `demote` / `exclude`), top-window diversity, query-time affinity, `pin` (`exclude > pin`), and full score `explain`.
- **SQLite Hybrid Queries**: Fetch top-K hits via `silt_hits()` and `JOIN` live SQLite tables for real-time stock, pricing, and visibility. Version-safe SQLite 3.3.7+ C-ABI (`libsilt.so` / `libsilt.dylib`) loads cleanly on Debian 12 (`3.40.1`) through modern SQLite (`3.54+`).
- **Container-First & Minimal**: Multi-arch `FROM scratch` GHCR artifact image (`ghcr.io/shiroemons/silt`) containing static musl `/usr/local/bin/silt` and glibc `/usr/local/lib/libsilt.so` ready for `gcr.io/distroless/cc-debian12:nonroot`.

## Workspace Structure

```text
silt/
├── crates/
│   ├── silt-engine/   # Pure Rust search core (zero SQLite dependency)
│   ├── silt-builder/  # Offline .silt index builder (rayon parallel)
│   ├── silt-cli/      # Standalone CLI (build / query / inspect / bench)
│   └── silt-sqlite/   # Thin C-ABI SQLite loadable extension (cdylib)
├── docs/              # Architecture, binary format, query spec, milestones
├── docker/            # Distroless Cloud Run / Fly.io example & locked-down E2E harness
└── benchmarks/        # Golden query suite
```

## Quick Start

### 1. CLI (`build`, `inspect`, `query`, `bench`)

```bash
# Build CLI and SQLite extension
cargo build --release -p silt-cli
cargo build --profile release-ext -p silt-sqlite

# Compile a SQLite database (or .jsonl file) into an immutable .silt snapshot
silt build --config docker/examples/schema.toml --source app.sqlite --out catalog.silt

# Inspect header metadata and verify full CRC32C payload checksum
silt inspect --verify catalog.silt

# Execute a JSON query directly against the snapshot
silt query catalog.silt '{"q":"まぐかっぷ","filters":{"category_id":[10]},"facets":["brand_id"],"limit":10}'

# Run 1M-document synthetic benchmark
just bench-1m
```

### 2. SQLite `.load` & Live-Stock Hybrid `JOIN`

```bash
# Build libsilt.dylib (macOS) / libsilt.so (Linux)
just build-ext
```

```sql
-- Load the extension (use target/release-ext/libsilt.dylib on macOS)
.load /usr/local/lib/libsilt.so sqlite3_silt_init

-- Open an immutable .silt snapshot under an alias (O(1) mmap)
SELECT silt_open('catalog', '/data/catalog.silt');

-- Full JSON search response (hits, total_hits, facet counts, optional explain)
SELECT silt_search('catalog', '{"q":"まぐかっぷ","facets":["category_id"],"limit":20}');

-- Hybrid live-stock JOIN using the silt_hits table-valued function
SELECT h.rank, i.id, i.title, i.stock, h.score
FROM silt_hits('catalog', '{"q":"まぐかっぷ","limit":50}') AS h
JOIN items AS i ON i.id = h.doc_id
WHERE i.stock > 0 AND i.is_deleted = 0
ORDER BY h.rank ASC
LIMIT 20;

-- Zero-downtime hot reload after swapping in a new snapshot
SELECT silt_reload('catalog', '/data/catalog_v2.silt');

-- Inspect or close
SELECT silt_info('catalog');
SELECT silt_close('catalog');
```

### 3. Docker Distroless Deployment

Copy `silt` and `libsilt.so` from the multi-arch `FROM scratch` artifact image (`ghcr.io/shiroemons/silt:v0.1`) into a locked-down `gcr.io/distroless/cc-debian12:nonroot` container — see [docker/examples/Dockerfile.distroless](docker/examples/Dockerfile.distroless):

```dockerfile
# syntax=docker/dockerfile:1.10
FROM ghcr.io/shiroemons/silt:v0.1 AS silt

FROM scratch AS index-builder
COPY --from=silt /usr/local/bin/silt /silt
COPY schema.toml app.sqlite /work/
RUN ["/silt", "build", "--config", "/work/schema.toml", "--source", "/work/app.sqlite", "--out", "/work/catalog.silt"]
RUN ["/silt", "inspect", "--verify", "/work/catalog.silt"]

FROM gcr.io/distroless/cc-debian12:nonroot
USER 0:0
WORKDIR /data
WORKDIR /
COPY --from=silt          --chown=0:0 --chmod=0555 /usr/local/lib/libsilt.so /usr/local/lib/libsilt.so
COPY --from=index-builder --chown=0:0 --chmod=0444 /work/app.sqlite          /data/app.sqlite
COPY --from=index-builder --chown=0:0 --chmod=0444 /work/catalog.silt        /data/catalog.silt
COPY                      --chown=0:0 --chmod=0555 ./my-app                  /usr/local/bin/my-app
USER 65532:65532
ENTRYPOINT ["/usr/local/bin/my-app"]
```

Run the locked-down container E2E test locally:

```bash
just test-docker
```

## Verification & Quality Gates

```bash
# Full guardrail suite (fmt, clippy -D warnings, nextest, cargo-deny, rustdoc -D warnings)
just check
```

## Documentation

- [`AGENTS.md`](AGENTS.md) — Engineering guardrails & AI coding rules
- [`HANDOFF.md`](HANDOFF.md) — Workspace onboarding & milestone summary
- [`docs/architecture.md`](docs/architecture.md) — System design, Non-Goals, container patterns
- [`docs/format-spec.md`](docs/format-spec.md) — `.silt` binary format v1 specification
- [`docs/query-spec.md`](docs/query-spec.md) — SQL API, JSON query schema, scoring & merchandising
- [`docs/milestones.md`](docs/milestones.md) — M0–M4 milestones & benchmark targets

## License

Dual-licensed under either [MIT](LICENSE-MIT) or [Apache-2.0](LICENSE-APACHE), at your option.
