# Silt

Read-only, `mmap`-backed, typo-tolerant search engine and SQLite extension written in Pure Rust — built for **Japanese + English** catalogs (10K–5M docs), **sub-15ms p99**, and **low-memory containers / WebAssembly** without a separate search daemon.

## How Silt Works (30-Second Overview)

```text
SQLite / JSONL ──(schema.toml)──▶ `silt build` ──▶ catalog.silt (immutable read-only index)
                                                        │
                         Native `mmap` (libsilt.so) ────┴──── WebAssembly (silt-wasm)
                                    │                                    │
                       `silt_hits()` JOIN live SQLite      `json_each()` JOIN SQLite Wasm
```

- **Searchable text, categories, and prices** are compiled offline into a compact `.silt` file (Japanese kana folding, typo tolerance, integer/string/array Roaring Bitmap facets, explicit Fast Field sorting, optional stored attributes & match highlighting, BM25F + Block-Max WAND, merchandising, score `explain`).
- **Frequently changing fields** (like live `stock` or visibility) stay in SQLite and are joined with top-K hits at query time — or serve any `.silt` file directly over HTTP with `silt serve` and its built-in browser playground.
- **New to Silt?** Read the step-by-step **[Schema & Getting Started Guide (`docs/schema-guide.md`)](docs/schema-guide.md)** first.

## Quick Start (3 Commands)

```bash
# 1) Generate a starter schema.toml from your existing SQLite DB, JSONL, or template (ec | blog | docs)
cargo run --release -p silt-cli -- init --source examples/data/catalog.jsonl --out schema.toml

# 2) Compile into a single immutable .silt snapshot
cargo run --release -p silt-cli -- build --config schema.toml --source examples/data/catalog.jsonl --out catalog.silt

# 3) Run a Japanese + typo-tolerant query with facet counts (or start `silt serve catalog.silt`)
cargo run --release -p silt-cli -- query catalog.silt '{"q":"まぐかっぷ","facets":["category_id"],"limit":10}'
```

## Try Runnable Examples

Run any example in one command — including **10K–100K+ synthetic datasets** comparing SQLite `LIKE`, Native `libsilt`, and WebAssembly `silt-wasm`. See [`examples/README.md`](examples/README.md) for full details.

```bash
just example-serve            # 10,000 docs: zero-dep HTTP API + embedded playground UI (http://127.0.0.1:7700)
just example-scale            # 100,000 docs: SQLite LIKE vs Native mmap vs Wasm latency table
just example-wasm-browser     # 10,000 docs: interactive browser UI + SQLite Wasm (http://127.0.0.1:4173)
just example-wasm-node        # 50,000 docs: silt-wasm + node:sqlite hybrid JOIN
just example-cli              # Standalone CLI: build -> inspect --verify -> query
just example-node             # Node.js built-in node:sqlite + native libsilt (zero npm install)
just example-bun              # Bun built-in bun:sqlite + native libsilt (zero npm install)
just example-rust-sqlite      # Rust silt-rusqlite hybrid live-stock JOIN
```

## Language SDKs & Distribution Status

> **Note (`v0.1.0`)**: Binary releases (`silt` CLI & Linux `libsilt.so`) are published via GitHub Releases / GHCR; **npm, RubyGems, and crates.io packages are not published yet**. See [`docs/deployment.md`](docs/deployment.md#sdk-distribution--install-status) for current install methods and [`sdks/`](sdks/) for per-language guides.

| Runtime / Language | SDK Guide | Notes |
| :--- | :--- | :--- |
| **JavaScript / TypeScript (Node.js & Bun)** | [`sdks/js/README.md`](sdks/js/README.md) | Zero-dep thin adapter for `node:sqlite`, `bun:sqlite`, `better-sqlite3` |
| **WebAssembly & SQLite Wasm** | [`sdks/wasm/README.md`](sdks/wasm/README.md) | Browser (`@sqlite.org/sqlite-wasm`, `sql.js`, `wa-sqlite`), Node, Deno, Bun, Cloudflare Workers |
| **Go** | [`sdks/go/README.md`](sdks/go/README.md) | Zero-dep `database/sql` adapter (`mattn/go-sqlite3`, etc.) |
| **Ruby** | [`sdks/ruby/README.md`](sdks/ruby/README.md) | `silt-search` gemspec for `sqlite3` gem & ActiveRecord |
| **Rust** | [`sdks/rust/README.md`](sdks/rust/README.md) | Direct `silt-engine` (zero SQLite) or `silt-rusqlite` hybrid `JOIN` |

## Benchmarks (1M & 5M Docs)

Measured on Apple Silicon (`--release`, deterministic JA + ASCII synthetic e-commerce catalog ~450–500B/doc, 3 text fields, 4 Roaring facets, 4 numeric Fast Fields, warm OS page cache):

| Metric | 1M Target | 1M Measured | 5M Stretch Target | 5M Measured |
| :--- | :--- | :--- | :--- | :--- |
| `silt build` | <= 30s | **3.80s** | <= 3m (180s) | **19.89s** |
| `.silt` file size (vs raw) | <= 1.5x | **94.8 MB (0.21x)** | <= 1.5x | **473.6 MB (0.21x)** |
| Cold `silt_open` (O(1) `mmap`) | < 10ms | **0.08–0.16ms** | < 20ms | **0.08–0.48ms** |
| Simple + filter + 3 facets (p99) | < 10ms | **4.01ms** | < 20ms | **19.38ms** (p50 18.08ms) |
| Typo dist 1–2 (p99) | < 15ms | **3.49ms** | < 25ms | **10.15ms** (p50 9.04ms) |
| Query-only Peak Memory Footprint | <= 128MB | **7.0 MB** | <= 256MB | **25.5 MB** |

Reproduce locally: `just bench-1m` / `just bench-5m` (or `just example-scale 100k` for SQLite `LIKE` vs Native vs Wasm).

## Documentation

- **[`docs/schema-guide.md`](docs/schema-guide.md)** — Beginner guide: how Silt works, `silt init`, `schema.toml` reference & query mapping
- **[`docs/deployment.md`](docs/deployment.md)** — Direct SQLite SQL API, Docker / Distroless deployment, SDK install status
- **[`examples/README.md`](examples/README.md)** — Runnable examples across CLI, Rust, Node, Bun, Go, Ruby, and Wasm (12 to 1M docs)
- **[`docs/query-spec.md`](docs/query-spec.md)** — Query JSON schema, typo thresholds, scoring & merchandising rules
- **[`docs/architecture.md`](docs/architecture.md)** — System architecture, reload safety, container & Wasm patterns
- **[`docs/format-spec.md`](docs/format-spec.md)** — `.silt` binary format v1 specification
- **[`docs/milestones.md`](docs/milestones.md)** — Verification harness & benchmark targets
- **[`AGENTS.md`](AGENTS.md)** — Engineering guardrails & quality gate (`just check`)

## Development

```bash
just check        # fmt, clippy -D warnings, nextest, cargo-deny, rustdoc -D warnings
just test-sdks    # JS/TS, Go, Ruby, Rust SDK tests
just test-wasm    # Build silt-wasm + SQLite Wasm adapter E2E tests
just test-docker  # Locked-down distroless/cc container E2E test
```

## License

Dual-licensed under either [MIT](LICENSE-MIT) or [Apache-2.0](LICENSE-APACHE), at your option.
