# Static 100%-Browser Wasm Playground (`examples/sqlite-silt-demo`)

A self-contained interactive playground that searches without a backend, built for static hosting (Cloudflare Workers, GitHub Pages, Netlify) and combining two demos in one page:

1. **Tab 1 — Algolia InstantSearch.js × `silt-wasm`** (`@shiroemons/silt-instantsearch`):
   - Runs Japanese kana folding, **kana and kanji compound infix search** (`SectionKind::KanaInfix`, e.g. `パーク` -> `モビリティパーク`, `国際空港` -> `成田国際空港`), **words that are separated differently** (`skytree` -> `Tokyo Sky Tree`), typo tolerance (`shibyua` -> `渋谷`), **`geoSearch` nearby radius & distance badges** (Tokyo / Osaka / Kyoto / Sapporo / Hakata hubs), **`advancedSyntax`** (`"exact phrase"` & `-term` exclusions via `SectionKind::Positions`), **`relevantSort`** (`relevancyStrictness`), EN/JA **`removeStopWords` & `ignorePlurals`**, **`HierarchicalMenu` & `Breadcrumb`** (`地方 > 都道府県 > 種別`), searchable `RefinementList`, `RangeInput`, and `SortBy` 100% inside the browser over a `.silt` snapshot.
2. **Tab 2 — SQLite Wasm (`sql.js`) × `silt-wasm` Live-Stock JOIN**:
   - Searches a 50,000-item EC catalog in `silt-wasm` (with `kana_infix`, `ascii_infix`, and `kanji_infix` enabled, e.g. `カップ` -> `マグカップ`, `book` -> `MacBook`, `長財布` -> `本革長財布`; `mac book` also finds `MacBook`) and joins top-K `doc_id` hits with an in-browser SQLite database (`app.sqlite.gz`), with live out-of-stock toggling and side-by-side `SQLite LIKE` latency comparison.

---

## Local Preview

```bash
just example-playground-demo
# Open http://127.0.0.1:4175/
```

To rebuild all static assets (`data/` & `sdk/`) with the full GeoNames Japan dataset (~104,000 places) + 50,000-item EC catalog (`.gz`-only binary assets staying under Cloudflare's 25 MiB per-file limit). Both indexes are built with [`--compact`](../../docs/format-spec.md#compact-tables), so they need `silt-wasm` v0.26.0 or later. Together they are 17% smaller once decompressed, and 4% smaller to download, than without it:

```bash
just build-wasm
cargo build --release -p silt-cli
node examples/sqlite-silt-demo/prepare.mjs --download --force
```

---

## Search Log

The page searches in the browser, but it tells what visitors look for: it sends the searched texts and the number of hits to `/search-log`, and [`worker.mjs`](worker.mjs) writes them to Workers Logs. Only people with access to the Cloudflare account can read them. Visitors see a note about this, with a switch that turns it off. The [guide to search logs on Cloudflare](../../docs/search-log-cloudflare.md) explains how this works and how to read the log.

The local preview uses the same `worker.mjs`, so the log appears in your terminal once you leave the page or switch to another tab.

---

## Deploy to Cloudflare Workers

`data/` and `sdk/` are gitignored generated artifacts populated by `prepare.mjs` (emitting `.gz`-only binary assets decompressed in-browser via `DecompressionStream("gzip")` so every static file stays under Cloudflare's 25 MiB per-file limit). `.assetsignore` keeps the sources and docs in this folder (such as `README.md`, `prepare.mjs`, and `worker.mjs`) off the site, so list any new file that visitors should not get there. Rebuild the assets with `prepare.mjs`, check the upload with a dry run, and deploy from this folder with the settings in `wrangler.jsonc`:

```bash
node prepare.mjs
npx wrangler deploy --dry-run
npx wrangler deploy
```
