# Silt Runnable Examples

Every example below uses the same 12-item Japanese + English e-commerce catalog ([`data/catalog.jsonl`](data/catalog.jsonl)) and schema ([`docker/examples/schema.toml`](../docker/examples/schema.toml)), demonstrating kana folding (`まぐかっぷ` <-> `マグカップ`), typo tolerance (`mabcook` -> `MacBook`), exact model-number matching (`WH-1000XM5`), Roaring Bitmap facets, score `explain`, and hybrid live-stock SQLite `JOIN`s.

## Quick Matrix

| Example | Runtime / Mode | Command |
| :--- | :--- | :--- |
| **CLI (`build` / `inspect` / `query`)** | Standalone Rust CLI | `just example-cli` |
| **Rust (Pure `silt-engine`)** | Direct `mmap` (zero SQLite) | `just example-rust-engine` |
| **Rust (`silt-rusqlite`)** | Native SQLite `silt_hits()` JOIN | `just example-rust-sqlite` |
| **Node.js (`sdks/js`)** | Native `libsilt` + `node:sqlite` (zero `npm install`) | `just example-node` |
| **Bun (`sdks/js`)** | Native `libsilt` + `bun:sqlite` (zero `npm install`) | `just example-bun` |
| **Go (`sdks/go`)** | Native `libsilt` + `mattn/go-sqlite3` | `just example-go` |
| **Ruby (`sdks/ruby`)** | Native `libsilt` + `sqlite3` gem | `just example-ruby` |
| **Wasm (Node.js + SQLite)** | `silt-wasm` + `node:sqlite` (`allowExtension: false`) | `just example-wasm-node` |
| **Wasm (Browser + SQLite Wasm)** | Interactive UI (`sql.js` + `silt-wasm`) | `just example-wasm-browser` |

## Directory Layout

- [`data/catalog.jsonl`](data/catalog.jsonl) — Shared 12-item Japanese/English sample catalog (includes out-of-stock items `101` and `109` to highlight live SQLite stock filtering)
- [`cli/run.sh`](cli/run.sh) & [`cli/sqlite_join.sql`](cli/sqlite_join.sql) — Standalone CLI and direct `sqlite3` `.load` SQL example
- [`../sdks/rust/examples/`](../sdks/rust/examples/) — `pure_engine.rs` (`silt-engine`) and `sqlite_join.rs` (`silt-rusqlite`)
- [`js/node-demo.mjs`](js/node-demo.mjs) & [`js/bun-demo.mjs`](js/bun-demo.mjs) — Node.js and Bun native extension demos using `sdks/js`
- [`go/main.go`](go/main.go) — Go `database/sql` (`mattn/go-sqlite3`) example using `sdks/go`
- [`ruby/demo.rb`](ruby/demo.rb) — Ruby `sqlite3` gem example using `sdks/ruby`
- [`wasm/`](wasm/README.md) — Node.js and interactive browser (`http://127.0.0.1:4173`) WebAssembly + SQLite Wasm demos
