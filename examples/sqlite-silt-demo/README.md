# Static 100%-Browser Wasm Playground (`examples/sqlite-silt-demo`)

A self-contained, zero-backend interactive playground built for static hosting (Cloudflare Pages, GitHub Pages, Netlify) combining two demos in one page:

1. **Tab 1 — Algolia InstantSearch.js × `silt-wasm`** (`@shiroemons/silt-instantsearch`):
   - Runs Japanese kana folding, typo tolerance (`shibyua` -> `渋谷`), **`HierarchicalMenu` & `Breadcrumb`** (`地方 > 都道府県 > 種別`), searchable `RefinementList`, `RangeInput`, and `SortBy` 100% inside the browser over a `.silt` snapshot.
2. **Tab 2 — SQLite Wasm (`sql.js`) × `silt-wasm` Live-Stock JOIN**:
   - Searches a 10,000-item EC catalog in `silt-wasm` and joins top-K `doc_id` hits with an in-browser SQLite database (`app.sqlite`), with live out-of-stock toggling and side-by-side `SQLite LIKE` latency comparison.

---

## Local Preview

```bash
just example-playground-demo
# Open http://127.0.0.1:4175/
```

To rebuild all static assets (`data/` & `sdk/`) with the full 15,000-place GeoNames Japan dataset:

```bash
just build-wasm
cargo build --release -p silt-cli
node examples/sqlite-silt-demo/prepare.mjs --download --force
```

---

## Deploy to Cloudflare Workers Static Assets

`data/` and `sdk/` are gitignored generated artifacts populated by `prepare.mjs` (including pre-compressed `.gz` siblings for `.silt` / `.sqlite` so CDNs transfer ~2.7 MB instead of 10.3 MB, decompressed in-browser via `DecompressionStream`). After running `prepare.mjs`, stage the static files (`index.html`, `_headers`, `data/`, `sdk/`) and deploy with `cf deploy`:

```bash
node examples/sqlite-silt-demo/prepare.mjs
cf deploy examples/sqlite-silt-demo
```
