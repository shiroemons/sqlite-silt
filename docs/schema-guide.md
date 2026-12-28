# Silt Schema & Getting Started Guide

A beginner-friendly guide to designing `schema.toml` and understanding how Silt maps your table columns into fast search indexes — no prior search-engine background required.

---

## 1. The 3-Step Mental Model

Silt compiles your data offline into a **single read-only `.silt` file**, then queries it at sub-millisecond speed:

```text
Your data (SQLite / JSON / JSONL / CSV / TSV / Excel .xlsx)
        │
        │  1) Optional: create schema.toml (`silt init`), or omit `--config` to auto-infer on `silt build`
        ▼
  silt build  ──▶  catalog.silt (immutable read-only search index)
                        │
                        │  2) Open via Native mmap, SQLite extension, or WebAssembly
                        ▼
             Search hits (doc_id, score) ──▶ Optional live SQLite JOIN (stock, live price)
```

**Why separate `.silt` from live SQLite?**
- Fields that you **search or filter on frequently** (titles, descriptions, categories, prices) are packed into `.silt` for millisecond typo-tolerant search and instant facet counts.
- Fields that **change constantly** (live `stock`, `is_published`, dynamic prices) remain in SQLite and are joined with the top-K `doc_id` hits at query time.

---

## 2. Fastest Way to Start: `silt init`

You do not need to write `schema.toml` from scratch. Point `silt init` at an existing SQLite database, JSON (an array of objects), JSONL, CSV, TSV, or Excel (`.xlsx`/`.xls`/`.ods`) file, or pick a starter template:

```bash
# Infer columns automatically from an existing SQLite database
silt init --source app.sqlite --table items --out schema.toml

# Infer columns from CSV, TSV, Excel (.xlsx/.xls/.ods), JSONL, or a JSON array (.json)
# Add `--store` to embed display attributes for `silt serve` and InstantSearch
silt init --source catalog.csv --store --out schema.toml
silt init --source places.tsv --store --out schema.toml
silt init --source catalog.xlsx --sheet Products --store --out schema.toml
silt init --source catalog.jsonl --out schema.toml

# Or start from a built-in template (ec | blog | docs)
silt init --template ec --out schema.toml
silt init --template blog --out schema.toml
silt init --template docs --out schema.toml
```

Then build and query immediately (you can also omit `--config` to auto-infer on the fly). By default, `silt build` encrypts the `.silt` snapshot with **XChaCha20-Poly1305** and writes a `0600` 256-bit key to `<out>.key`:

```bash
# With explicit schema.toml (writes catalog.silt + catalog.silt.key)
silt build --config schema.toml --source app.sqlite --out catalog.silt

# Or one-command zero-config import from CSV / TSV / Excel
silt build --source catalog.csv --store --out catalog.silt
silt build --source catalog.xlsx --sheet Products --store --out catalog.silt

# Passphrase mode (Argon2id, ideal for offline mobile apps) or plaintext opt-out (--no-encrypt)
# silt build --source catalog.csv --passphrase "my-secret" --out catalog.silt
# silt build --source catalog.csv --no-encrypt --out catalog.silt

silt query catalog.silt '{"q":"まぐかっぷ","facets":["category_id"],"limit":10}' --key-file catalog.silt.key

# On Windows PowerShell / cmd.exe (avoids inline JSON quote escaping; UTF-8 BOM supported):
# '{"q":"まぐかっぷ","facets":["category_id"],"limit":10}' | silt query catalog.silt - --key-file catalog.silt.key
# silt query catalog.silt --query-file query.json --key-file catalog.silt.key
```

Each build example above assumes a fresh key path. To rebuild with the same key, add `--key-file catalog.silt.key`. To rotate the key, choose a new path with `--key-out`. The builder refuses to overwrite a generated key or use the same path for the key and the index.

### Let Your Editor Help

The first line that `silt init` writes tells your editor which keys exist:

```toml
#:schema https://raw.githubusercontent.com/shiroemons/sqlite-silt/main/schemas/schema.toml.json
```

Editors that use [Taplo](https://taplo.tamasfe.dev/) for TOML, such as VS Code with the *Even Better TOML* extension, then suggest keys and values, explain them, and mark mistakes while you type. `silt init` links to the file of its own version instead of `main`. Add the line above to a `schema.toml` that you already have.

The editor does not know your data. Whether the columns exist, for example, only `silt build --check` tells you.

---

## 3. Classifying Your Columns (5 Buckets)

Map every column in your source table to one of five roles:

| Role | `schema.toml` Section | Example Columns | What It Enables at Query Time |
| :--- | :--- | :--- | :--- |
| **1. Searchable text** | `[[fields.text]]` | `title`, `brand_name`, `description`, `body` | Full-text search, Japanese kana/width folding, typo tolerance, trailing prefix search. Higher `weight` ranks matches higher |
| **2. Categorical filters & facets** | `[[fields.facet]]` / `[[fields.hierarchical]]` | `category_id`, `brand_id`, `category`, `tags`, `area` (`region > prefecture > category`) | Instant exact filtering (`filter: {"category": ["kitchen"]}`), facet counts, and Algolia InstantSearch `hierarchicalMenu` / `breadcrumb` trees (`<name>.lvl0`, `<name>.lvl1`, ...) |
| **3. Numeric ranges, sorting & boosts** | `[[fields.fast]]` / `[fields.geo]` | `price_yen`, `sales_30d`, `rating`, `_geoloc` (`lat`/`lng`) | Range filters (`gte`/`lte`/`ne`), explicit sorting (`sort: ["price_yen:asc"]`), business boosts, dynamic `facets_stats`, and `geoSearch` (radius / bbox / polygon / `_geo` sort) |
| **4. Optional stored display fields** | `store = true` / `fields.stored` | `title`, `description`, `price_yen` | Return fields directly in `hit.fields` (`attributes_to_retrieve`) and enable match highlighting (`highlight: true`) without a SQLite JOIN |
| **5. Live / volatile columns** | **Omit** (keep in SQLite) | `stock`, `is_published`, `image_url`, `updated_at` | Joined live via `silt_hits()` in SQLite (`WHERE i.stock > 0`) without rebuilding `.silt` |

> **Tip**: Stored fields are completely opt-in. Omit `store = true` / `fields.stored` when you already JOIN against SQLite so `.silt` stays minimal.
>
> Stored fields are compressed by default, which has made real catalogs 35-40% smaller. Set `compress_stored = false` (or pass `silt build --no-compress-stored`) when Silt v0.7.1 or older must open the file.

### ASCII substring search

Enable `ascii_substring` on any text field where a fragment of three or more characters should match inside a normalized ASCII term. It works for product codes, order numbers, and ordinary words. For example, `ART` finds `carton`. Choose fields carefully to avoid unintended matches in titles and prices.

For a column named `product_code`, include it in the source query and keep the values as text to preserve leading zeros.

```toml
[[fields.text]]
name = "product_code"
weight = 1.0
ascii_substring = true
store = true

[search]
disable_typo_tolerance_on_attributes = ["product_code"]
```

The field setting works independently of the top-level `ascii_infix` rules for English words. `store` is optional and lets you display highlights. The optional `[search]` entry prevents a one-digit difference in a whole code from matching as a typo. If you already have a `[search]` table, add the key there.

Upgrade readers before rebuilding. Readers up to v0.24.1 reject the new section. After rebuilding, `silt inspect --verify` shows `"ascii_substring": true` on the selected field. Existing query JSON works unchanged. For example, `{"q":"00XM","highlight":true}` highlights `WH-10<em>00XM</em>5`. See the [matching rules and limits](query-spec.md#ascii-substring-search).

---

## 4. Mapping `schema.toml` to Query JSON

| Definition in `schema.toml` | How You Use It in Query JSON |
| :--- | :--- |
| `[[fields.text]] name = "title", weight = 3.0, store = true` | `{"q": "まぐかっぷ", "attributes_to_retrieve": ["title"], "highlight": true}` |
| `ascii_substring = true` in the `product_code` text field (default `false`) | `{"q": "XM5", "restrict_searchable_attributes": ["product_code"]}` finds `WH-1000XM5` |
| `[[fields.facet]] name = "category_id", type = "u32"` | `{"filter": {"category_id": [10, 20]}, "facets": ["category_id"]}` |
| `[[fields.facet]] name = "tags", type = "string[]"` | `{"filter": {"tags": ["gift", "sale"]}, "facets": ["tags"]}` |
| `[[fields.hierarchical]] name = "area", columns = ["region", "prefecture", "category"]` | `{"filter": {"area.lvl1": ["関東 > 東京都"]}, "facets": ["area.lvl0", "area.lvl1", "area.lvl2"]}` (and InstantSearch `hierarchicalMenu`) |
| `[[fields.facet]] name = "brand_id", type = "u32"` | `{"diversity": {"field": "brand_id", "max_per_window": 2, "window": 10}}` |
| `[[fields.fast]] name = "price_yen", type = "i64"` | `{"filter": {"price_yen": {"gte": 500, "lte": 5000}}, "sort": ["price_yen:asc"]}` |
| `[[fields.fast]] name = "sales_30d", type = "f32"` | `{"boost": {"sales_30d": 0.3}}` |
| `[fields.geo] lat = "latitude", lng = "longitude", store = true` | `{"around_lat_lng": "35.6812, 139.7671", "around_radius": 10000, "get_ranking_info": true}` |
| `store_positions = true` (or `silt build --positions`) | `{"q": "macbook"}` (also finds [`Mac Book`](query-spec.md#words-that-are-separated-differently-spacing), as `5kg` finds `5 kg`) and `{"q": "\"coffee mug\" -budget", "advanced_syntax": true}` (exact phrase matching) |
| `kana_infix` (default `true`; `false` or `silt build --no-kana-infix` disables it) | `{"q": "カップ"}` (also finds `マグカップ` and `コーヒーカップ`) |
| `ascii_infix` (default `true`; `false` or `silt build --no-ascii-infix` disables it) | `{"q": "book"}` (also finds `MacBook` and `Notebook`, as `hdr` finds `4K-HDR`) |
| `kanji_infix` (default `true`; `false` or `silt build --no-kanji-infix` disables it) | `{"q": "美術館"}` (also finds `国立美術館`) |
| `attribute_for_distinct = "product_group"` | `{"q": "coffee", "distinct": true}` (variant deduplication with consistent `facets`) |
| `[search] limit = 24, highlight = true` | `{"q": "coffee"}` (same as `{"q": "coffee", "limit": 24, "highlight": true}`). See [all keys that can have a default](query-spec.md#defaults-of-the-index-search) |
| `[source] id_column = "id"` | Unique integer returned as `external_id` / `silt_hits.doc_id` and used in `pin` / `exclude`. Both `build` and `build --check` reject duplicate IDs. |

---

## 5. Full `schema.toml` Reference

To reduce the file size, set `compact = true` above the first table or pass `silt build --compact`. Update every reader first. Versions through v0.25.0 reject the [compact sections](format-spec.md#compact-tables). The option keeps all search features and numeric precision. It saves the most space when many words occur in few documents or integer columns contain small nonnegative values. It works independently of `compress_stored` and encryption. Compare the sizes in `silt inspect --verify` and the latencies of your own queries before deploying.

A key that does not exist stops the build. The error shows its line and the keys that exist there.

`silt build` also compares the schema with the data. It stops if a column or a preset can never work, and prints a warning for what may be a mistake, such as a column that no row has or a price that is not a number:

```bash
# Read all data and report mistakes, but write no files
silt build --config schema.toml --source catalog.jsonl --check

# Fail on any warning and keep the previous index, for example in CI
silt build --config schema.toml --source catalog.jsonl --out catalog.silt --deny-warnings
```

Facet warnings report the number of affected rows and the first such row in each column. JSON and JSONL require a string for a single string facet and an integer for a single integer facet. A nonempty CSV, TSV or spreadsheet cell that cannot be read as an integer also triggers a warning for an integer facet. These invalid values are left out of the facet.

For array facets, a `u32[]` value of `[1, "bad", 3.5]` indexes only `1`. The same checks apply to lists encoded as text. Missing columns in individual rows, null fields and empty lists are allowed.

```toml
# [Optional] Default grouping attribute for `distinct: true | N` deduplication
# attribute_for_distinct = "product_group"
# compact = true
# [Optional] Emit SectionKind::Positions (8) so that `macbook` finds `Mac Book`, and for fast exact `"phrase search"`
# (`advanced_syntax`). Default: false. The file gets larger.
# store_positions = true
# [Optional] Match inside kana compounds (`カップ` finds `マグカップ`) via SectionKind::KanaInfix (9). Default: true.
# Set to false for a smaller file.
# kana_infix = false
# [Optional] Match inside ASCII words (`book` finds `MacBook`, `hdr` finds `4K-HDR`) via the same section. Default: true.
# Set to false for a smaller file. It adds the most to data with many different English or romanized words.
# ascii_infix = false
# [Optional] Match three or more kanji inside kanji compounds (`美術館` finds `国立美術館`) via the same section.
# Default: true. Set to false for a smaller file. Two kanji match inside compounds in any case.
# Silt v0.6.0 and older only open files with kana_infix, ascii_infix, and kanji_infix set to false.
# kanji_infix = false
# [Optional] Compress stored display fields via SectionKind::CompressedStoredDocs (10). Default: true.
# Set to false when Silt v0.7.1 or older must open the file.
# compress_stored = false

# [Required] Source extraction settings
[source]
# SQL SELECT streamed during `silt build` (required for SQLite; optional for JSON/JSONL/CSV/TSV/Excel)
query = "SELECT id, title, brand_name, description, category_id, brand_id, price_yen, sales_30d FROM items WHERE is_deleted = 0"
# Unique 64-bit integer primary key column (or "_row" to auto-assign 1-based row numbers for all but SQLite)
id_column = "id"
# Optional CSV/TSV delimiter override (e.g. ",", ";", "|", "\t")
# delimiter = ","
# Optional Excel/ODS worksheet name (defaults to the first sheet)
# sheet = "Products"

# [Required] Tokenizer configuration
[tokenizer]
# "ja_en_default": NFKC, full/half-width folding, katakana->hiragana folding,
# ASCII/model-number protection, and 2-grams for runs of three or more kanji.
preset = "ja_en_default"

# [Required: 1..=16] Full-text searchable columns
[[fields.text]]
name = "title"
weight = 3.0
store = true  # Optional: store raw value in .silt for attributes_to_retrieve & highlighting

[[fields.text]]
name = "description"
weight = 1.0
store = true

# [Optional] Additional non-text columns to embed for attributes_to_retrieve
[fields]
stored = ["price_yen"]

# [Optional] Categorical facet fields backed by Roaring Bitmaps
# Supported types: "u32", "i64", "u32[]", "i64[]", "string", "string[]"
[[fields.facet]]
name = "category_id"
type = "u32"

[[fields.facet]]
name = "tags"
type = "string[]"

# [Optional] Hierarchical facet trees compiled into `<name>.lvl0`, `<name>.lvl1`, ... Roaring string facets
# Works with Algolia InstantSearch `hierarchicalMenu` & `breadcrumb` and the `silt serve` Playground UI.
# Choose EITHER `columns` (ordered level columns) OR `source` (single delimited path or JSON array of paths):
[[fields.hierarchical]]
name = "area"
columns = ["region", "prefecture", "category"]
separator = " > "     # Output delimiter (default: " > ")
# store = false       # Optional: store synthesized `{ "lvl0": ..., "lvl1": ... }` object in StoredDocs

# Alternative path-splitting form:
# [[fields.hierarchical]]
# name = "categories"
# source = "category_path"    # e.g. "家電 / キッチン / マグカップ" or ["家電 / キッチン", "ギフト / 食器"]
# source_separator = "/"      # Input path delimiter (defaults to `separator`)
# separator = " > "
# max_depth = 4               # Maximum levels to generate (1..=16, default: 4)

# [Optional] Dense numeric Fast Fields for range filters, sorting, and boosts
# Supported types: "u32", "i64", "f32", "f64"
[[fields.fast]]
name = "price_yen"
type = "i64"

[[fields.fast]]
name = "sales_30d"
type = "f32"
boost_norm = "log1p"  # Optional: "log1p" (default) or "linear"

# [Optional] Geographic coordinates stored in __geo_lat / __geo_lng F64 Fast Fields
# Choose EITHER `source = "_geoloc"` OR separate `lat` / `lng` columns (`lat_column`/`lng_column` aliases accepted):
# [fields.geo]
# lat = "latitude"
# lng = "longitude"
# store = true        # Optional: embed `_geoloc: { "lat": ..., "lng": ... }` in StoredDocs

# [Optional] Facet ordering metadata for Algolia InstantSearch `dynamicWidgets`
# [rendering_content.facetOrdering.facets]
# order = ["category_id", "tags"]

# [Optional] What queries get for the parameters that they leave out. Names and values are those of the query JSON.
[search]
limit = 24                                        # Default: 20
attributes_to_retrieve = ["title", "price_yen"]   # Default: none
# match_all_terms = true
# highlight = true
# disable_typo_tolerance_on_attributes = ["title"]
# boost = { sales_30d = 0.3 }

# [Optional] How the number of times a word occurs, and the length of fields, change the score (BM25)
# [ranking]
# bm25_k1 = 1.2   # 0..=10. With 0, a word counts the same however often it occurs in a document
# bm25_b = 0.75   # 0..=1. With 0, a word counts the same in long and short fields

# [Optional] Synonyms, which rank below the words of the query. They work in one direction only.
# Synonyms with several words need `store_positions = true`
[synonyms]
"マグカップ" = ["コーヒーカップ", "mug"]
"tv" = ["television", "tele vision"]
"tele vision" = ["tv"]

# [Optional] Default merchandising rules. `action` is { boost = N }, { demote = N }, "exclude", or "none"
[[rules]]
id = "boost-mugs"
when_query_contains = "マグカップ"  # Optional: without it, the rule applies to every query
external_ids = [1001, 1002]
action = { boost = 0.5 }
# contexts = ["campaign"]            # Optional: only for queries with one of these `rule_contexts`
# user_data = { banner = "mug-week" }  # Optional: returned in the `user_data` of the response
```

---

## 6. Common Questions

- **What if my CSV/TSV/Excel file has no integer ID column?**
  - Set `id_column = "_row"` in `[source]` (which `silt init` selects automatically when no unique integer ID column is found). Silt assigns 1-based row numbers (`1, 2, 3, ...`) as `external_id`.
- **How do I import multi-sheet `.xlsx` or custom-delimited CSV files?**
  - Pass `--sheet <SheetName>` for Excel/ODS workbooks (or set `sheet = "..."` in `[source]`), and `--delimiter ";"` (or `"\t"`) for custom delimiters. UTF-8 BOM headers are stripped automatically.
- **Can I use UUID strings as `id_column`?**
  - `id_column` must be a 64-bit integer (such as SQLite's `INTEGER PRIMARY KEY` or `rowid`). If your table uses UUIDs, index the integer `rowid` (or a surrogate integer ID) and join back to your UUID column in SQLite.
- **How do I set up hierarchical category menus (`HierarchicalMenu` / `Breadcrumb`)?**
  - Add a `[[fields.hierarchical]]` block in `schema.toml` using either `columns = ["region", "prefecture", "category"]` or `source = "category_path"` (with optional `source_separator = "/"` and `max_depth = 3`). Silt compiles `<name>.lvl0`, `<name>.lvl1`, ... into standard Roaring Bitmap string facets and records `hierarchical_facets` metadata in `.silt` so Algolia InstantSearch `hierarchicalMenu`/`breadcrumb` and the built-in `silt serve` Playground render nested category trees automatically.
  - Already have Algolia-formatted JSONL (`{"categories": {"lvl0": "...", "lvl1": "..."}}`) or flat `categories.lvl0` / `categories.lvl1` CSV columns? `silt init` and `silt build` detect and index them automatically with dotted-path lookup.
- **How do I use values inside of objects and lists?**
  - In JSON and JSONL sources, write the path with dots: `maker.name` for `{"maker": {"name": "Kinto"}}`. It goes through lists as well, so `parts.name` finds `cup` and `lid` in `{"parts": [{"name": "cup"}, {"name": "lid"}]}`.
  - Every text of a list can be found with `[[fields.text]]`, but no phrase goes on from one to the next if the index has positions (`store_positions = true`) or stores the column. For facets, use the type `string[]` or `u32[]`. A `[[fields.fast]]` column needs a single number.
  - `stored = ["parts"]` returns and highlights the list as it is in the source, and `stored = ["parts.name"]` returns only the names.
  - `silt init` leaves these columns out, except for `lvl0`, `lvl1`, and so on. Add them to `schema.toml` yourself.
- **How do I pass `string[]` tag arrays from SQLite?**
  - Store them as a JSON array string (`'["gift","sale"]'`) or comma-separated text (`'gift, sale'`); `silt build` parses both formats automatically.
- **Why did my query return 0 hits?**
  - Run `silt build` with `--check` first. It warns about columns that no row has.
  - Run `silt inspect --verify catalog.silt --key-file catalog.silt.key` (omit `--key-file` for `--no-encrypt` indexes) to confirm `doc_count` and indexed fields, and add `"explain": true` to your query JSON to inspect exact token matches and score components.
- **How do I update the index when catalog data changes?**
  - Build to a new versioned filename (`catalog_v2.silt`) and call `SELECT silt_reload_encrypted('catalog', '/data/catalog_v2.silt', '<64-char-hex-key>')` (or `silt_reload` with `SILT_KEY` / plaintext `--no-encrypt`) for a lock-free, zero-downtime swap.
- **Can I test queries visually in a browser or connect Algolia InstantSearch?**
  - Yes! Run `silt serve catalog.silt --key-file catalog.silt.key --alias catalog --port 7700` (or `just example-serve` to launch a 10,000-doc demo) and open `http://127.0.0.1:7700/` for the built-in zero-dependency playground UI with facets, sorting, `<mark>` highlighting, and score `explain`.
  - For **[Algolia InstantSearch](https://github.com/algolia/instantsearch)** (`instantsearch.js`, `react-instantsearch`, `vue-instantsearch`), `silt serve` natively exposes `POST /1/indexes/*/queries` and `POST /1/indexes/:index/facets/:facet/query`, and [`@shiroemons/silt-instantsearch`](../sdks/instantsearch/README.md) connects either to `silt serve` (HTTP) or directly to `silt-wasm` in the browser. Try `just example-open-data` to see it live!
