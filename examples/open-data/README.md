# Public Open-Data + Algolia InstantSearch Example

This example demonstrates three Silt capabilities working together:

1. **Direct `.tsv` / `.csv` (and `.xlsx`) import** via `silt build`
2. **Real publicly available Japanese + English open data** from the Web:
   - **GeoNames Japan** ([`JP.zip`](https://download.geonames.org/export/dump/JP.zip), ~95,000+ places, UTF-8 TSV, CC BY 4.0)
   - **Japan Post UTF-8 Postal Codes** ([`utf_ken_all.zip`](https://www.post.japanpost.jp/service/search/zipcode/download/utf/zip/utf_ken_all.zip), ~124,000+ Japanese addresses, UTF-8 CSV)
3. **[Algolia InstantSearch.js](https://github.com/algolia/instantsearch) UI** powered by [`@shiroemons/silt-instantsearch`](../../sdks/instantsearch/README.md) — supporting **both HTTP (`silt serve`) and 100% client-side Browser WebAssembly (`silt-wasm`)**!

---

## Quick Start

### 1. Instant Start (Bundled GeoNames Japan Sample — Offline Ready)

```bash
just example-open-data
# Open http://127.0.0.1:4174/
```

Try searching `ふじさん`, `shibyua` (typo tolerance!), `温泉 -北海道` (`advancedSyntax` exclusion!), `"Mount Fuji"` (exact phrase via `SectionKind::Positions`), `東京 の 駅 を` (`removeStopWords`), or drilling down through **`geoSearch` nearby hubs** (Tokyo / Osaka / Sapporo / Fukuoka with live distance badges), **`HierarchicalMenu` & `Breadcrumb`** (`地方 > 都道府県 > 種別` for GeoNames Japan, `都道府県 > 市区町村` for Japan Post), searchable `refinementList`, `標高` range filter, and `sortBy` + `relevantSort` (`places:population:desc` / `places:elevation_m:desc` / `places:_geo:asc`).

### 2. Full Live GeoNames Japan Dataset (~95,000+ Places, TSV)

Downloads [`https://download.geonames.org/export/dump/JP.zip`](https://download.geonames.org/export/dump/JP.zip), builds `target/open-data/places_jp.silt` via `silt build`, and launches the InstantSearch UI:

```bash
just example-open-data-full
# Open http://127.0.0.1:4174/
```

### 3. Full Live Japan Post UTF-8 Postal Codes (~124,000+ Addresses, CSV)

Downloads [`https://www.post.japanpost.jp/service/search/zipcode/download/utf/zip/utf_ken_all.zip`](https://www.post.japanpost.jp/service/search/zipcode/download/utf/zip/utf_ken_all.zip), builds `target/open-data/japan_post.silt` via `silt build`, and launches the InstantSearch UI:

```bash
just example-japan-post
# Open http://127.0.0.1:4174/
```

### 4. Try Importing Your Own `.csv`, `.tsv`, or `.xlsx` in One Command

You don't even need to write a `schema.toml` by hand:

```bash
# Auto-infer schema & embed display attributes directly from CSV, TSV, or Excel (.xlsx/.xls/.ods)
silt build --source my_data.csv --store --out my_data.silt
silt build --source my_data.tsv --store --out my_data.silt
silt build --source my_workbook.xlsx --sheet Sheet1 --store --out my_data.silt

# Serve with both built-in Playground UI and Algolia InstantSearch API (/1/indexes/*/queries)
# (`silt build` encrypts by default and writes `my_data.silt.key`)
silt serve my_data.silt --key-file my_data.silt.key --alias my_data --port 7700
```

---

## Data Sources & Attribution

- **GeoNames Japan** (`JP.zip`, `data/sample_jp_places.tsv`): Creative Commons Attribution 4.0 International (**CC BY 4.0**) — [GeoNames](https://www.geonames.org/).
- **Japan Post Postal Code Data** (`utf_ken_all.zip`): Public UTF-8 postal code data published by [Japan Post (日本郵便)](https://www.post.japanpost.jp/service/search/zipcode/download/utf-zip.html).
