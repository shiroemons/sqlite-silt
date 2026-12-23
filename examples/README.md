# Silt Runnable Examples

Runnable examples covering real public open data (GeoNames Japan TSV & Japan Post UTF-8 CSV with **Algolia InstantSearch**), 10K–100K+ synthetic scale benchmarks, and language SDK demos built on the shared 12-item Japanese + English e-commerce catalog ([`data/catalog.jsonl`](data/catalog.jsonl)) and schema ([`docker/examples/schema.toml`](../docker/examples/schema.toml)). Every example highlights kana folding (`まぐかっぷ` <-> `マグカップ`), typo tolerance (`mabcook` -> `MacBook`, `shibyua` -> `Shibuya`), exact model-number matching (`WH-1000XM5`), Roaring Bitmap facets, and optional live-stock SQLite `JOIN`s.

## Quick Matrix

| Example | Dataset Size | Runtime / Mode | Command |
| :--- | :--- | :--- | :--- |
| **Static Browser Wasm Playground (`sqlite-silt-demo`)** | **~104,000 (GeoNames JP) + 50,000 (EC SQLite JOIN)** | Zero-backend static site (`http://127.0.0.1:4175`, Cloudflare Pages ready) combining InstantSearch `HierarchicalMenu`/`Breadcrumb` + `sql.js` live JOIN | `just example-playground-demo` |
| **Open Data + Algolia InstantSearch (GeoNames JP / Japan Post)** | **40 (sample) / ~104,000 (GeoNames TSV) / ~124,000 (Japan Post CSV)** | Real public open data + Algolia InstantSearch.js UI (`http://127.0.0.1:4174`) with `HierarchicalMenu`, `Breadcrumb`, HTTP & Wasm toggle | `just example-open-data` / `just example-open-data-full` / `just example-japan-post` |
| **HTTP Search Server & Playground (`silt serve`)** | **10,000 docs** (configurable: `50k` / `100k`) | Zero-dep HTTP API + browser playground (`http://127.0.0.1:7700`) with sort, facets & `<mark>` highlights | `just example-serve` (or `just example-serve 50k`) |
| **Scale Comparison (SQLite LIKE vs Native vs Wasm)** | **100,000 docs** (configurable: `50k` / `500k` / `1m`) | Side-by-side latency & speedup table | `just example-scale` (or `just example-scale 500k`) |
| **Wasm (Browser + SQLite Wasm)** | **10,000 docs** (configurable: `50k` / `100k`) | Interactive UI (`sql.js` + `silt-wasm` + LIKE bench) | `just example-wasm-browser` (or `just example-wasm-browser 50k`) |
| **Wasm (Node.js + SQLite)** | **50,000 docs** (configurable: `100k`) | `silt-wasm` + `node:sqlite` (`allowExtension: false`) | `just example-wasm-node` (or `just example-wasm-node 100k`) |
| **CLI (`init` / `build` / `inspect` / `query`)** | 12 docs (`catalog.jsonl`) | Standalone Rust CLI | `just example-cli` |
| **Rust (Pure `silt-engine`)** | 12 docs | Direct `mmap` (zero SQLite) | `just example-rust-engine` |
| **Rust (`silt-rusqlite`)** | 12 docs | Native SQLite `silt_hits()` JOIN | `just example-rust-sqlite` |
| **Node.js (`sdks/js`)** | 12 docs | Native `libsilt` + `node:sqlite` (zero `npm install`) | `just example-node` |
| **Bun (`sdks/js`)** | 12 docs | Native `libsilt` + `bun:sqlite` (zero `npm install`) | `just example-bun` |
| **Go (`sdks/go`)** | 12 docs | Native `libsilt` + `mattn/go-sqlite3` | `just example-go` |
| **Ruby (`sdks/ruby`)** | 12 docs | Native `libsilt` + `sqlite3` gem | `just example-ruby` |

## Directory Layout

- [`data/catalog.jsonl`](data/catalog.jsonl) — Shared 12-item Japanese/English sample catalog (includes out-of-stock items `101` and `109` to highlight live SQLite stock filtering)
- [`cli/run.sh`](cli/run.sh) & [`cli/sqlite_join.sql`](cli/sqlite_join.sql) — Standalone CLI and direct `sqlite3` `.load` SQL example
- [`../sdks/rust/examples/`](../sdks/rust/examples/) — `pure_engine.rs` (`silt-engine`) and `sqlite_join.rs` (`silt-rusqlite`)
- [`js/node-demo.mjs`](js/node-demo.mjs) & [`js/bun-demo.mjs`](js/bun-demo.mjs) — Node.js and Bun native extension demos using `sdks/js`
- [`go/main.go`](go/main.go) — Go `database/sql` (`mattn/go-sqlite3`) example using `sdks/go`
- [`ruby/demo.rb`](ruby/demo.rb) — Ruby `sqlite3` gem example using `sdks/ruby`
- [`wasm/`](wasm/README.md) — Node.js and interactive browser (`http://127.0.0.1:4173`) WebAssembly + SQLite Wasm demos
- [`sqlite-silt-demo/`](sqlite-silt-demo/README.md) — Self-contained static browser Wasm playground (`http://127.0.0.1:4175`, Cloudflare Pages ready) with InstantSearch `HierarchicalMenu` & `Breadcrumb` + `sql.js` live-stock JOIN
- [`open-data/`](open-data/README.md) — Public open-data (GeoNames Japan TSV & Japan Post UTF-8 CSV) + Algolia InstantSearch.js UI (`http://127.0.0.1:4174`)
