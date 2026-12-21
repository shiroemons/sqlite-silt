# Silt WebAssembly Runnable Examples

Zero-`npm install` runnable examples demonstrating **Silt WebAssembly (`silt-wasm`)** paired with **SQLite** in both **Node.js** and the **browser**.

## Prerequisites

```bash
# One-time setup (skip if already installed)
rustup target add wasm32-unknown-unknown
cargo install --locked wasm-bindgen-cli --version 0.2.130
```

## 1. Node.js + `node:sqlite` Hybrid JOIN Example

Runs `silt-wasm` alongside Node.js's built-in `node:sqlite` (`allowExtension: false` — zero native `.so`/`.dylib` loading):

```bash
just example-wasm-node
```

What it demonstrates:
1. Japanese kana folding (`まぐかっぷ` matching `マグカップ`) + Roaring Bitmap facet counts.
2. Typo tolerance (`mabcook` -> `MacBook`) and exact model-number matching (`WH-1000XM5`) with `explain: true`.
3. Hybrid live-stock SQL `JOIN` (`silt_hits` CTE via `json_each(silt_hits_json(?, ?))` joined against live `items` table with `stock > 0`).
4. Real-time `UPDATE items SET stock = 0` in SQLite immediately filtering results without rebuilding `.silt`.

## 2. Interactive Browser + SQLite Wasm (`sql.js`) Demo

Starts a zero-dependency local dev server and opens an interactive search UI:

```bash
just example-wasm-browser
# Then open http://127.0.0.1:4173 in your browser
```

What it demonstrates:
- Loads `silt_wasm_bg.wasm` and `/data/catalog.silt` directly in the browser.
- Loads `/data/app.sqlite` into **SQLite Wasm (`sql.js`)** and bridges it with `registerWithSqlJs(db, silt)`.
- Includes one-click sample queries, Roaring Bitmap category facets, price range filters, score `explain` inspection, and live **"SQLite で在庫 0 にする"** buttons that execute `UPDATE items SET stock = 0` in browser SQLite and immediately reflect in search results without rebuilding `.silt`.
- Automatically falls back to standalone Wasm mode when offline.
