# sqlite-silt

Read-only, `mmap`-backed, typo-tolerant search engine and SQLite extension written in Pure Rust — built for **Japanese + English** catalogs (10K–5M docs), **sub-15ms p99**, and **low-memory containers / WebAssembly** without a separate search daemon.

## How Silt Works (30-Second Overview)

```text
SQLite / JSONL / CSV / TSV / Excel (.xlsx) ──(schema.toml or auto)──▶ `silt build` ──▶ catalog.silt
                                                        │
                     ┌──────────────────────────────────┼──────────────────────────────────┐
                     ▼                                  ▼                                  ▼
             HTTP (`silt serve`)            SDKs (`silt.search(...)`)              WebAssembly (`silt-wasm`)
       InstantSearch, API & Playground      No SQL needed (Rust/JS/Go/Ruby)         Browser / Edge / Workers
                                                        │
                                                        ▼ (Optional)
                                          Live SQLite `JOIN` (real-time stock)
```

- **No SQL required for search**: Query via JSON (`silt.search({...})` or `silt serve` HTTP API) with Japanese kana folding, matching inside kana compounds (`カップ` -> `マグカップ`), typo tolerance, boolean `filters` AST & `optionalFilters`, integer/string/array & hierarchical facets (`HierarchicalMenu`), `distinct` variant grouping, `geoSearch` (radius / bbox / polygon / distance sort), `advancedSyntax` (`"exact phrase"` & `-term`), `relevantSort` (`relevancyStrictness`), EN/JA `removeStopWords` / `ignorePlurals`, explicit sorting (`price_yen:asc`), stored attributes, match highlighting & snippets (`_highlightResult` / `_snippetResult`), merchandising rules, and `_rankingInfo` / `explain`.
- **Optional live SQLite `JOIN`**: Keep volatile columns (like real-time `stock`) in SQLite and join them with top-K hits only when needed.
- **New to Silt?** Read the step-by-step **[Schema & Getting Started Guide (`docs/schema-guide.md`)](docs/schema-guide.md)** first.

## Install `silt` CLI (macOS / Windows / Linux)

```bash
# macOS (Apple Silicon & Intel) / Linux (amd64 & arm64) — prebuilt binary
curl -fsSL https://raw.githubusercontent.com/shiroemons/sqlite-silt/main/scripts/install.sh | sh

# Or install from crates.io on any platform (requires Rust 1.100+)
cargo install silt-cli
```

```powershell
# Windows (x64 & ARM64) PowerShell — self-contained static-CRT binary
irm https://raw.githubusercontent.com/shiroemons/sqlite-silt/main/scripts/install.ps1 | iex
```

Prebuilt archives (`silt-macos-arm64.tar.gz`, `silt-macos-amd64.tar.gz`, `silt-windows-amd64.zip`, `silt-windows-arm64.zip`, `silt-linux-amd64.tar.gz`, `silt-linux-arm64.tar.gz`) are published on [GitHub Releases](https://github.com/shiroemons/sqlite-silt/releases).

## Quick Start (3 Commands)

```bash
# 1) Generate a starter schema.toml from SQLite, JSONL, CSV, TSV, Excel (.xlsx), or template (ec | blog | docs)
silt init --source examples/data/catalog.jsonl --out schema.toml

# 2) Compile into an encrypted-by-default .silt snapshot (XChaCha20-Poly1305; writes catalog.silt.key, or pass --passphrase / --no-encrypt)
silt build --config schema.toml --source examples/data/catalog.jsonl --out catalog.silt
# One-command CSV/TSV/Excel import:
# silt build --source data.xlsx --store --out catalog.silt

# 3) Run a Japanese + typo-tolerant query with facet counts (or start `silt serve catalog.silt --key-file catalog.silt.key`)
silt query catalog.silt '{"q":"まぐかっぷ","facets":["category_id"],"limit":10}' --key-file catalog.silt.key
# Windows PowerShell / cmd.exe (avoids inline JSON quoting):
# '{"q":"まぐかっぷ","facets":["category_id"],"limit":10}' | silt query catalog.silt - --key-file catalog.silt.key
# silt query catalog.silt --query-file query.json --key-file catalog.silt.key
```

## Try Runnable Examples

Run any example in one command — including **10K–100K+ synthetic datasets** comparing SQLite `LIKE`, Native `libsilt`, and WebAssembly `silt-wasm`. See [`examples/README.md`](examples/README.md) for full details.

```bash
just example-open-data        # Public open data (GeoNames Japan TSV) + Algolia InstantSearch UI (http://127.0.0.1:4174)
just example-open-data-full   # Downloads full ~95,000-row GeoNames Japan TSV + Algolia InstantSearch UI
just example-japan-post       # Downloads full ~124,000-row Japan Post UTF-8 CSV + Algolia InstantSearch UI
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

**No SQL is required** to search, filter, sort, facet, or highlight in any SDK — SQL is only used if you opt in to a live-table `JOIN` (e.g. `WHERE stock > 0`).

> **Distribution (`v0.7.1`)**: Published on **crates.io** (`silt-engine`, `silt-builder`, `silt-cli`, `silt-rusqlite`, `silt-sqlite`, `silt-ffi`, `silt-wasm`), **npm** (`@shiroemons/silt`, `@shiroemons/silt-wasm`, `@shiroemons/silt-instantsearch`), **RubyGems** (`silt-search`), and **GitHub Releases / GHCR** (prebuilt `silt` CLI & SQLite extensions for Linux, macOS, and Windows). See [`docs/deployment.md`](docs/deployment.md#sdk-distribution--install-status) for install commands and [`sdks/`](sdks/) for per-language guides.

| Runtime / Language | SDK Guide | SQL Needed? | Notes |
| :--- | :--- | :--- | :--- |
| **Swift (iOS / iPadOS / macOS)** | [`sdks/swift/README.md`](sdks/swift/README.md) | No (zero SQLite) | Native `SiltFFI.xcframework` via `silt-ffi` (`mmap` or in-memory `Data`) |
| **Android (Kotlin / Java JNI)** | [`sdks/android/README.md`](sdks/android/README.md) | No (zero SQLite) | 16 KB page-aligned `libsilt_ffi.so` via zero-dep JNI (`mmap` or `ByteArray`) |
| **JavaScript / TypeScript (Node.js & Bun)** | [`sdks/js/README.md`](sdks/js/README.md) | No (`:memory:` OK) | `silt.search({...})` over `node:sqlite`, `bun:sqlite`, `better-sqlite3` |
| **WebAssembly & SQLite Wasm** | [`sdks/wasm/README.md`](sdks/wasm/README.md) | No (zero SQLite) | Standalone in Browser/Node/Deno/Bun/Workers; optional SQLite Wasm `JOIN` |
| **Go** | [`sdks/go/README.md`](sdks/go/README.md) | No (`:memory:` OK) | Typed `client.Search(...)` over `database/sql` (`mattn/go-sqlite3`, etc.) |
| **Ruby** | [`sdks/ruby/README.md`](sdks/ruby/README.md) | No (`:memory:` OK) | `silt.search(...)` for `sqlite3` gem & ActiveRecord |
| **Rust** | [`sdks/rust/README.md`](sdks/rust/README.md) | No (zero SQLite) | Direct `silt-engine` (zero SQLite) or `silt-rusqlite` optional `JOIN` |
| **Algolia InstantSearch (`sdks/instantsearch`)** | [`sdks/instantsearch/README.md`](sdks/instantsearch/README.md) | No (zero SQLite) | Full `instantsearch.js` / React / Vue InstantSearch search parity (`HierarchicalMenu`, `RefinementList`, `RangeSlider`, `RatingMenu`, `GeoSearch`, `RelevantSort`, `Snippet`, `DynamicWidgets`, `QueryRuleCustomData`) via `silt serve` HTTP, browser `silt-wasm`, or local SSR |
| **HTTP (`silt serve`)** | [`docs/query-spec.md`](docs/query-spec.md#embedded-http-api-silt-serve) | No (zero SQLite) | Any language via `POST /indexes/:alias/search`, `POST /1/indexes/*/queries` & Playground UI |

## Benchmarks (100K, 1M & 5M Docs — Plaintext `mmap` & XChaCha20-Poly1305 Encrypted)

Measured on Apple Silicon (`--release`, deterministic JA + ASCII synthetic e-commerce catalog ~450–500B/doc, 3 text fields, 4 Roaring facets, 4 numeric Fast Fields, warm OS page cache):

| Metric | 1M Target | 1M Plaintext (`mmap`) | 1M Encrypted (`XChaCha20`) | 5M Stretch (`mmap`) |
| :--- | :--- | :--- | :--- | :--- |
| `silt build` | <= 30s | **3.83s** | **3.98s** (+151ms encrypt, `597 MiB/s`) | **19.89s** |
| `.silt` file size (vs raw) | <= 1.5x | **94.8 MB (0.21x)** | **94.8 MB (+23 KB / +0.025%)** | **473.6 MB (0.21x)** |
| Cold `silt_open` | < 10ms (`mmap`) | **0.13ms** (O(1) `mmap`) | **172ms** (`HKDF`, `525 MiB/s`) / **187ms** (`Argon2id`) | **0.08–0.48ms** |
| Simple + filter + 3 facets (p99) | < 10ms | **3.97ms** (p50 3.54ms) | **3.81ms** (p50 3.47ms) | **19.38ms** (p50 18.08ms) |
| Typo dist 1–2 (p99) | < 15ms | **2.34ms** (p50 1.90ms) | **2.09ms** (p50 1.77ms) | **10.15ms** (p50 9.04ms) |
| Query-only Memory Footprint | <= 128MB | **7.0 MB** private (`mmap`) | **~90.4 MB** (`Zeroizing` RAM) | **25.5 MB** private (`mmap`) |

- **100K mobile-sized encrypted snapshot (9.1 MiB)**: Cold open + AEAD decrypt takes **17.7 ms** (`HKDF-SHA256`) / **29.3 ms** (`Argon2id`), with **0.38 ms p99** filter+facet queries and **0.26 ms p99** typo queries.
- Reproduce locally: `just bench-encrypted 1m`, `just bench-encrypted 100k`, `just bench-1m`, `just bench-5m`, or `just example-scale 100k` (SQLite `LIKE` vs Native vs Wasm). See [`benchmarks/README.md`](benchmarks/README.md) for the full breakdown.

## Documentation

- **[`docs/schema-guide.md`](docs/schema-guide.md)** — Beginner guide: how Silt works, `silt init`, `schema.toml` reference & query mapping
- **[`docs/security.md`](docs/security.md)** — Threat model, anti-scraping `SearchPolicy`, `silt serve` hardening, and mobile/macOS data protection
- **[`docs/deployment.md`](docs/deployment.md)** — Direct SQLite SQL API, Docker / Distroless deployment, SDK install status
- **[`examples/README.md`](examples/README.md)** — Runnable examples: public open data + Algolia InstantSearch, CLI, Rust, Node, Bun, Go, Ruby, and Wasm
- **[`docs/query-spec.md`](docs/query-spec.md)** — Query JSON schema, typo thresholds, scoring & merchandising rules
- **[`docs/architecture.md`](docs/architecture.md)** — System architecture, reload safety, container & Wasm patterns
- **[`docs/format-spec.md`](docs/format-spec.md)** — `.silt` binary format v1 specification
- **[`docs/milestones.md`](docs/milestones.md)** — Verification harness & benchmark targets
- **[`docs/roadmap.md`](docs/roadmap.md)** — Planned search features & InstantSearch.js parity roadmap
- **[`AGENTS.md`](AGENTS.md)** — Engineering guardrails & quality gate (`just check`)
- **[`llms.txt`](llms.txt)** — LLM-friendly index of documentation, SDK guides, and specifications (`llmstxt.org`)

## Development

```bash
just check        # fmt, clippy -D warnings, nextest, cargo-deny, rustdoc -D warnings
just test-sdks    # JS/TS, InstantSearch, Go, Ruby, Rust SDK tests
just test-wasm    # Build silt-wasm + SQLite Wasm adapter E2E tests
just test-docker  # Locked-down distroless/cc container E2E test
```

`just check` loads the built extension into a real `sqlite3` CLI, so it needs one with `.load` support. The one bundled with macOS lacks it: run `brew install sqlite`.

## License

Dual-licensed under either [MIT](LICENSE-MIT) or [Apache-2.0](LICENSE-APACHE), at your option.
