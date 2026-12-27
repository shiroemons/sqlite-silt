# Silt Query & Merchandising Specification (v1)

## SQL API (`silt-sqlite`)
- `silt_open(alias TEXT, path TEXT) -> TEXT` (JSON status; opens plaintext `mmap` or encrypted `.silt` when `SILT_KEY` / `SILT_PASSPHRASE` env var is set)
- `silt_open_encrypted(alias TEXT, path TEXT, key_hex TEXT) -> TEXT` (JSON status; decrypts `XChaCha20-Poly1305` + `HKDF-SHA256` with 64-char hex 32-byte key into `Zeroizing` RAM)
- `silt_open_passphrase(alias TEXT, path TEXT, passphrase TEXT) -> TEXT` (JSON status; decrypts `XChaCha20-Poly1305` + `Argon2id` into `Zeroizing` RAM)
- `silt_reload(alias TEXT, path TEXT) -> TEXT` (JSON status; atomic swap)
- `silt_reload_encrypted(alias TEXT, path TEXT, key_hex TEXT) -> TEXT` (JSON status; atomic swap for encrypted snapshot with 32-byte hex key)
- `silt_reload_passphrase(alias TEXT, path TEXT, passphrase TEXT) -> TEXT` (JSON status; atomic swap for encrypted snapshot with Argon2id passphrase)
- `silt_info(alias TEXT) -> TEXT` (JSON metadata including `encrypted: true|false`), or `silt_info(alias TEXT, policy_json TEXT) -> TEXT` for what callers under a [search policy](#search-policy-searchpolicy) may know, with all limits of the policy in `policy`
- `silt_close(alias TEXT) -> INTEGER` (`1` if closed, `0` if absent)
- `silt_search(alias TEXT, query_json TEXT [, policy_json TEXT]) -> TEXT` (Full JSON response with hits, facets, explain)
- `silt_hits(alias TEXT, query_json TEXT [, policy_json TEXT])` (Table-valued function yielding `rank INTEGER, doc_id INTEGER, score REAL, pinned INTEGER`)

`silt_open*`, `silt_reload*`, and `silt_close` have side effects, so SQLite 3.30+ rejects them in views and triggers (`unsafe use of silt_open()`). Call them directly instead. `silt_hits` works in views, and `silt_search` and `silt_info` do unless `PRAGMA trusted_schema` is off.

### Example: Hybrid Live-Stock JOIN
```sql
SELECT i.id, i.name, i.live_price, i.stock, h.score, h.rank
FROM silt_hits('catalog', '{
  "q": "まぐかっぷ",
  "filter": { "category_id": [10] },
  "limit": 200
}') AS h
JOIN items AS i ON i.id = h.doc_id
WHERE i.stock > 0 AND i.is_published = 1
ORDER BY h.rank ASC
LIMIT 20;
```

## Query JSON Schema
```json
{
  "q": "まぐかっぷ 陶器",
  "filter": {
    "category_id": [10, 12],
    "tags": ["gift", "sale"],
    "price_yen": { "gte": 500, "lte": 3000, "ne": 1800 }
  },
  "filters": "brand:Apple AND NOT status:sold AND (price_yen < 5000 OR sale:true)",
  "filter_expr": {
    "op": "and",
    "filters": [
      { "op": "facet", "field": "tags", "value": "gift" },
      { "op": "not", "filter": { "op": "facet", "field": "status", "value": "sold" } }
    ]
  },
  "optional_filters": [
    { "filters": [{ "field": "brand", "value": "Apple", "score": 2.0, "negate": false }] }
  ],
  "sum_or_filters_scores": false,
  "facets": ["category_id", "brand_id", "tags"],
  "facet_stats": ["price_yen"],
  "facet_limit": 20,
  "facet_query": null,
  "sort_facet_values_by": "count",
  "rating_facets": [{ "field": "rating", "max": 5 }],
  "sort": ["price_yen:asc", "_score:desc"],
  "boost": { "sales_30d": 0.3, "freshness": 0.1 },
  "affinity": { "brand_id:42": 1.25 },
  "diversity": { "field": "brand_id", "max_per_window": 2, "window": 10 },
  "distinct": 1,
  "attribute_for_distinct": "product_group",
  "pin": [90124],
  "exclude": [55102],
  "limit": 20,
  "offset": 0,
  "candidate_limit": 500,
  "explain": false,
  "attributes_to_retrieve": ["*", "-secret"],
  "attributes_to_highlight": ["title", "tags", "author.bio"],
  "highlight": true,
  "highlight_pre_tag": "<mark>",
  "highlight_post_tag": "</mark>",
  "attributes_to_snippet": ["description:20", "author.bio:12"],
  "snippet_ellipsis_text": "…",
  "restrict_searchable_attributes": ["title", "description"],
  "typo_tolerance": true,
  "min_word_size_for_1_typo": 4,
  "min_word_size_for_2_typos": 8,
  "disable_typo_tolerance_on_attributes": ["sku"],
  "query_type": "prefixLast",
  "match_all_terms": false,
  "remove_words_if_no_results": "lastWords",
  "optional_words": ["陶器"],
  "enable_synonyms": true,
  "enable_rules": true,
  "rule_contexts": ["homepage"],
  "get_ranking_info": false,
  "click_analytics": false,
  "log_record": false,
  "around_lat_lng": "35.6812, 139.7671",
  "around_radius": 10000,
  "around_precision": 500,
  "minimum_around_radius": null,
  "inside_bounding_box": [[35.75, 139.85, 35.60, 139.65]],
  "inside_polygon": [[34.5, 135.3, 34.5, 136.0, 35.2, 136.0, 35.2, 135.3]],
  "advanced_syntax": false,
  "relevancy_strictness": null,
  "remove_stop_words": false,
  "ignore_plurals": false,
  "query_languages": ["en", "ja"]
}
```

### Defaults of the Index (`[search]`)
An index can have its own defaults for what a query leaves out. Set them in `[search]` of `schema.toml` and build the index. Then the SQL functions, `silt query`, `silt serve`, Wasm, and the C ABI all use them for queries written as JSON.

```toml
[search]
limit = 24
match_all_terms = true
highlight = true
attributes_to_retrieve = ["title", "price_yen"]
boost = { sales_30d = 0.3 }
```

Names and values are those of the query JSON. These keys can have a default:
- Counts: `limit`, `candidate_limit`, `facet_limit`, `sort_facet_values_by`
- Returned attributes: `attributes_to_retrieve`, `highlight`, `attributes_to_highlight`, `attributes_to_snippet`
- Matching: `match_all_terms`, `query_type`, `remove_words_if_no_results`
- Typos: `typo_tolerance`, `min_word_size_for_1_typo`, `min_word_size_for_2_typos`, `disable_typo_tolerance_on_attributes`
- Languages: `remove_stop_words`, `ignore_plurals`, `query_languages`
- Ranking and grouping: `boost`, `relevancy_strictness`, `distinct`

A query that has a key replaces the default as a whole. `boost`, for example, is not merged. `null` counts as left out where a query may have it: in the three lists of returned attributes, the two word sizes, `remove_words_if_no_results`, `relevancy_strictness`, and `distinct`. To search without a default:

| Default | In the query |
| :--- | :--- |
| `boost` | `"boost": {}` |
| `distinct` | `"distinct": false` |
| `attributes_to_retrieve` | `"attributes_to_retrieve": []` |
| `attributes_to_snippet` | `"attributes_to_snippet": []` |
| `remove_words_if_no_results` | `"match_all_terms": false`, because `"none"` still needs all words |

- `distinct` is a number or a boolean here. The attribute belongs into `attribute_for_distinct` at the top of `schema.toml`.
- `boost` only reorders the `candidate_limit` best matches, and an empty `q` has the first documents of the index as candidates. Use `sort` to rank all matches by a number.
- Indexes with `[search]` open in older versions, which ignore it. If a later version wrote a value that this one does not know, only that default has no effect. `ignored_search_defaults` in the index information names it.
- InstantSearch takes what a request leaves out from `[search]`, and only then from its own defaults: 20 hits per page, 20 values per facet, hits with all words, and all stored attributes with highlights. The candidates always fill every page, even if `candidate_limit` is smaller.
- In Rust, `Index::query_from_json` and `Index::default_query` return queries with the defaults, and so does `SiltConn::default_query` of `silt-rusqlite`. A `Query` made in another way has none of them.
- In Go, `Query` cannot say `false`, `0`, or an empty list. Use `SearchJSON` or `HitsJSON` to replace a default by one of them.

### Filter Predicates, Boolean AST, Optional Filters & Dynamic Facet Stats

Unknown keys in numeric ranges reject the entire query, including when a valid bound is also present. For equality, use `"filters": "price = 100"` or `"filter": {"price": {"gte": 100, "lte": 100}}`. The range object does not accept `eq`.

- **Integer facets (`u32`, `i64`, `u32[]`, `i64[]`)**: Pass an integer array (e.g. `"category_id": [10, 12]`).
- **String facets (`string`, `string[]`)**: Pass a string array (e.g. `"tags": ["gift", "sale"]`). Dictionary-encoded string buckets include `"label"` alongside `"value"` and `"count"` in `response.facets`.
- **Numeric ranges**: Pass `{ "gte", "gt", "lte", "lt", "ne" }` against any Fast Field. `i64` and `u32` columns are compared exactly, also for IDs of more than 53 bits. JavaScript rounds such integers, so a bound can be a string (`{ "gte": "9007199254740993" }`). The range types of the Go and Swift SDKs have `f64` bounds, which round them too: use `filters` there (`"product_id = 9007199254740993"`).
- **Composite boolean filters (`filter_expr` & `filters`)**: Express arbitrary `AND` / `OR` / `NOT` / parentheses trees over Roaring Bitmaps (`andnot` difference for `NOT`) and numeric Fast Fields (`=`, `!=`, `<`, `<=`, `>`, `>=`, `min TO max`). Both `filter_expr` (JSON AST) and `filters` (Algolia boolean string syntax, including bare `_tags` terms) are combined with `filter` via logical `AND`.
- **Soft-boost filters (`optional_filters` & `sum_or_filters_scores`)**: Each outer group adds its score to `final_score` (and `explain.optional_filter_boost`); within an `OR` group, matching clauses contribute either the maximum score (`sum_or_filters_scores: false`, default) or the sum of all matching scores (`sum_or_filters_scores: true`). Negated clauses (`negate: true`) boost documents that do not match.
- **Query-scoped `facet_stats`**: Pass numeric Fast Field names (or `["*"]`) to compute exact `min`, `max`, `avg`, and `sum` over the matched and filtered document set in `response.facets_stats`. These are `f64` numbers, which round integers of more than 53 bits.
- **Full-bucket `facet_query`**: Filters all facet buckets by normalized substring match (NFKC + lowercase + Katakana-to-Hiragana) **before** truncating to `facet_limit`.
- **Facet value ordering (`sort_facet_values_by`)**: `"count"` (default, count descending with deterministic value tie-break) or `"alpha"` (lexicographical label/value ascending) applied **before** `facet_limit` truncation.
- **Cumulative rating aggregation (`rating_facets`)**: Computes cumulative `>= 1`, `>= 2`, …, `>= max` (default `5`, cap `20`) counts over numeric Fast Fields or integer facets in `response.rating_facets` for InstantSearch `ratingMenu` (the InstantSearch adapters also synthesize non-cumulative per-star buckets in `facets[field]` for Fast Fields). For integer arrays, a document counts once per threshold reached by its highest value.
- **`rendering_content` (`facetOrdering`)**: Optional `[rendering_content.facetOrdering]` metadata persisted in `.silt` v1 `Metadata` JSON (exposed in `IndexInfo` and `SearchResponse`) for InstantSearch `dynamicWidgets`.

### Deduplication (`distinct`), Matching & Typo Controls
- **`distinct` & `attribute_for_distinct`**: Attribute-based deduplication / variant grouping (`distinct: true | false | 1 | N` or `{ "field": "...", "max_per_group": N }`), separate from top-window `diversity`. Uses `attribute_for_distinct` (query override or top-level `schema.toml` default) over a Roaring facet or Fast Field, keeping up to `N` highest-ranked hits per group and computing `total_hits`, `facets`, `facets_stats`, and `rating_facets` strictly over the deduplicated document set.
- **`restrict_searchable_attributes`**: Restricts BM25F matching and scoring to a subset of indexed `[[fields.text]]` per query (pass `["*"]` or omit for all text fields).
- **Typo controls**:
  - `typo_tolerance`: `true` (default), `false` (exact/prefix/synonym only, and words only with [the same separators](#words-that-are-separated-differently-spacing)), `"min"` (keep lowest typo-distance tier that yields hits), or `"strict"` (keep only hits with the minimum total typo distance).
  - `min_word_size_for_1_typo` (default `4`) and `min_word_size_for_2_typos` (default `8`).
  - `disable_typo_tolerance_on_attributes`: Indexed text fields where `Typo1`/`Typo2` matches are suppressed (e.g. SKU / code columns).
- **Prefix, multi-token `AND`, fallback & synonyms**:
  - `query_type`: `"prefixLast"` (default), `"prefixAll"`, or `"prefixNone"`. Any number of kanji match [inside kanji compounds](#matching-inside-kanji-compounds-infix) with every setting. Three or more kana match [inside kana compounds](#matching-inside-kana-compounds-infix) at every position of the query, but with `"prefixNone"` only up to its end or a `の`. Whole words of a longer term, such as `usb` of `USB-C`, match at every position with every setting.
  - `match_all_terms`: When `true` (enabled by default in the InstantSearch adapters; `false` by default on direct Silt `Query` for v1 compatibility), all non-optional query tokens must match (`AND`).
  - `remove_words_if_no_results`: Fallback strategy when an `AND` query matches zero documents (`"none"`, `"lastWords"`, `"firstWords"`, `"allOptional"`).
  - `optional_words`: Query tokens treated as optional even when `match_all_terms: true`.
  - `enable_synonyms`: Set to `false` to disable [index synonyms](#synonyms-synonym) for a query (default `true`).

### Rules Response, Ranking Diagnostics, Click Analytics & Log Records

JSON hits retain the numeric `external_id` and include an exact decimal `external_id_str` for IDs outside JavaScript's safe integer range (±9,007,199,254,740,991). Use `hit.external_id_str ?? String(hit.external_id)` for stable object keys. InstantSearch clients do this for `objectID`.

- **`enable_rules` & `rule_contexts`**: Index rules (`[[rules]]` in `schema.toml`) support optional `id`, `contexts`, `action` (`boost` / `demote` / `exclude` / `none`), and arbitrary JSON `user_data`. Rules declaring `contexts` fire only when at least one context matches `query.rule_contexts`. Setting `enable_rules: false` skips all index rules (still respecting `query.exclude`).
- **Response `user_data` & `applied_rules`**: Matching rules return their `user_data` payloads in `response.user_data` (Algolia `userData` for `queryRuleCustomData`) and rule identifiers in `response.applied_rules` (Algolia `appliedRules: [{ objectID }]`).
- **`get_ranking_info` (`_rankingInfo`)**: When `true` (requires `SearchPolicy::allow_explain`), populates `hit.ranking_info` (`nbTypos`, `firstMatchedWord`, `nbExactWords`, `words`, `filters`, `promoted`, `score`, plus `geoDistance`, `geoPrecision`, and `matchedGeoLocation` when geographic query parameters are active).
- **`click_analytics` (`query_id` / `queryID`)**: When `true`, generates a unique 32-character lowercase hexadecimal CSPRNG `query_id` on `SearchResponse`.
- **`log_record`**: When `true`, adds `log_record` to `SearchResponse`: one flat JSON object that describes the search for a [search log](search-log.md), so that every way to run Silt writes the same log. The engine does not write it anywhere.
  - `event` is always `"search"`.
  - `query` is `q` as typed. `query_normalized` is the form that the index compares, so `マグカップ`, `ﾏｸﾞｶｯﾌﾟ`, and `まぐかっぷ` count as one text.
  - `query_id` is there with `click_analytics: true`.
  - `total_hits`, `offset`, `limit`, and `applied_rules` are as in the query and the response. `hit_ids` has the external IDs of up to 100 returned hits as strings.
  - `filters` has `filter`, `filter_expr`, and `filters` of the query as one text in the syntax of `filters`. `sort` has the sort clauses, separated by commas.
  - `silt_version` is the version of Silt that searched, such as `0.21.0`. Versions up to v0.20.0 do not write it.
  - Texts end after 1,024 bytes, and empty values are left out. Locations and `affinity` are never in it.

### Geographic Search (`geoSearch`), Spatial Filtering & Distance Sorting
- **Schema configuration**: Add `[fields.geo]` (`source = "_geoloc"` or `lat` / `lng` columns, optional `store = true`) in `schema.toml` to persist coordinates in `__geo_lat` / `__geo_lng` `F64` Fast Fields.
- **Radius & precision**:
  - `around_lat_lng`: Center point (`"lat, lng"` string or `{ "lat": ..., "lng": ... }` object). When `sort` is omitted, hits rank by quantized Haversine distance ascending (ties broken by `_score DESC, doc_id ASC`).
  - `around_radius`: Non-negative integer distance in meters, or `"all"` (keeps all documents, sorting missing-coordinate documents last).
  - `around_precision`: Quantization step in meters (integer >= 1) or ordered `[{ "from": <m>, "value": <step> }]` step ranges (defaults to `1` meter).
  - `minimum_around_radius`: Minimum search radius floor in meters when `around_lat_lng` is set and `around_radius` is omitted (expands dynamically to cover at least `limit` nearby hits when needed). The expanded radius also decides which `pin` IDs pass this filter.
- **Bounding boxes & polygons**:
  - `inside_bounding_box`: One or more `[lat1, lng1, lat2, lng2]` boxes combined with logical `OR` (overrides `around_radius` / `minimum_around_radius` filtering when present).
  - `inside_polygon`: One or more `[lat1, lng1, lat2, lng2, lat3, lng3, ...]` polygons (>= 3 vertices, ray-casting + boundary-inclusive) combined with logical `OR`.
- **Explicit distance sorting**: Pass `"_geo:asc"` or `"_geo:desc"` in `sort` (or virtual replica `<alias>:_geo:asc|desc` in InstantSearch).

### Advanced Query Syntax (`advanced_syntax`), Relevant Sort (`relevancy_strictness`) & Language Processing
- **`advanced_syntax`**:
  - `-term`: Excludes documents matching the normalized term in allowed text fields while preserving internal hyphens in model numbers (e.g. `WH-1000XM5`).
  - `"exact phrase"` & `-"excluded phrase"`: Matches consecutive token positions within the same text field using the optional `Positions` section (`SectionKind::Positions = 8`, built with `store_positions = true` or `silt build --positions`). Single quoted tokens disable prefix, typo, synonym, and plural expansion. On legacy `.silt` v1 files without `Positions`, phrase queries safely fall back to `StoredDocs` verification (when all allowed text fields are stored) or exact token co-occurrence.
- **`relevancy_strictness` & `applied_relevancy_strictness`**:
  - Integer `0..=100` applied on virtual-replica sorted queries (non-empty `sort` whose primary clause is not `_score` or `_geo`). Filters candidates to `text_score >= max_text_score * (strictness / 100.0)` before sorting and facet/stat/distinct aggregation, returning `applied_relevancy_strictness` (`appliedRelevancyStrictness`) on the response (`Some(0)` on browse-all queries, `None` when no virtual-replica sort is active).
- **`remove_stop_words`, `ignore_plurals` & `query_languages`**:
  - `remove_stop_words`: `false` (default), `true` (applies `query_languages` or `["en", "ja"]`), `["en"]`, `["ja"]`, or comma-separated string. Strips unquoted stop words while preserving quoted phrase terms and never turning a pure stop-word query into browse-all.
  - `ignore_plurals`: `false` (default), `true`, or language list (`["en", "ja"]`). Expands English regular/irregular singular-plural forms (`mug`/`mugs`, `box`/`boxes`, `knife`/`knives`, `child`/`children`, etc.) and Japanese orthographic/plural variants (trailing `ー`長音 `サーバー`/`サーバ`, ヴァ行 `ヴァイオリン`/`バイオリン`, `々` `人々`/`人人`, `達`/`たち`/`ども`) at exact-match decay (`1.00`).

### Explicit Sorting (`sort`)
- Accepts an ordered list of compact `"<field>:asc"` / `"<field>:desc"` strings or `{ "field": "price_yen", "order": "asc" }` objects.
- Supported sort targets: any numeric Fast Field (e.g. `price_yen`, `sales_30d`), `"_geo"` (when `around_lat_lng` is set), or `"_score"` (relevance + merchandising score).
- When `sort` is specified, matched documents are ordered by the declared clauses, then by score (descending) and `DocId` (ascending), while still applying `exclude`, `diversity`, and `pin`.
- `candidate_limit` keeps the first documents **in sort order**. With a leading Fast Field or `"_geo"` clause every match competes for a place, including its boosted score when earlier clauses tie. With a leading `"_score"` clause the candidates are chosen by text relevance, as without `sort`, and boosts, affinity, optional filters, and rules re-rank only those. Pages past the candidates are empty even when `total_hits` is larger, so set `candidate_limit` to at least the deepest `offset + limit` you link to, and keep it the same on every page. The InstantSearch endpoints and `@shiroemons/silt-instantsearch` do this for the pages that `nbPages` counts.

### Stored Attributes, Match Highlighting & Snippets
- `attributes_to_retrieve`: Optional list of stored field names (`["*"]` for all stored fields; prefix entries with `"-field"` to exclude specific attributes, e.g. `["*", "-secret"]`) returned in `hit.fields` when the `.silt` index was built with `store = true` or `fields.stored`.
- `attributes_to_highlight`: Optional list of stored field names or dot paths (e.g. `["title", "tags", "author.bio"]`, `["*"]`, `[]`, or `"-field"` exclusions) controlling which fields are highlighted.
- `highlight`: When `true`, highlights matched query terms (exact, spacing, prefix, infix, typo, synonym, and Japanese kana/width-folded matches) in `hit.highlights` (flat top-level strings) and `hit.highlight_result` (structured Algolia-compatible `_highlightResult` tree supporting strings, `string[]`, and nested objects with per-field `matchedWords`, `matchLevel` (`"full"` / `"partial"` / `"none"`), `fullyHighlighted`, and HTML escaping safety), wrapped with `highlight_pre_tag` (default `"<em>"`) and `highlight_post_tag` (default `"</em>"`).
  - Highlights and snippets compute `matchLevel` from distinct normalized query terms. Repeating a term leaves the level unchanged. `fullyHighlighted` describes whether the highlight covers all words in the field.
- `attributes_to_snippet` & `snippet_ellipsis_text`: Extracts match-centered token windows (e.g. `["description:20", "author.bio:12"]`, default 10 words when `:N` is omitted) from short-to-medium stored fields into `hit.snippet_result` (Algolia `_snippetResult`) with HTML-escaped text and ellipsis (default `"…"`) and `SearchPolicy::allowed_attributes` enforcement.
- Searches that go through a `SearchPolicy`, such as those of `silt serve`, accept at most 64 bytes each for `highlight_pre_tag`, `highlight_post_tag`, and `snippet_ellipsis_text`.

### Search Policy (`SearchPolicy`)
A policy limits what a query may ask for. `silt serve` applies one to every query, which the flags below set, and answers a query beyond a limit with `400 Bad Request`. In SQL and in every SDK, pass the policy to the functions that take one. The [configuration guide](configuration.md#limit-what-callers-may-search-for) lists them with examples. Functions without a policy limit nothing.

In a policy written as JSON, omitted keys have the value of its `preset`, and unknown keys are an error. `"preset": "default"` has the first column of values, also without a `preset`, and `"preset": "strict-public"` the second. A strict policy also needs `allowed_attributes`, or `"allow_all_attributes": true` if everything in the index is public.

| Key | `default` | `strict-public` | Limits |
| :--- | ---: | ---: | :--- |
| `max_query_bytes` | 1,024 | 256 | Bytes in `q` and `facet_query`. `filters` may have four times as many, but at least 1,024 |
| `max_query_tokens` | 32 | 16 | Tokens in `q`, entries in `optional_words` |
| `max_limit` | 100 | 50 | `limit` |
| `max_offset` | 1,000 | 500 | `offset` |
| `max_total_window` | 1,000 | 500 | `offset + limit` |
| `max_candidate_limit` | 2,000 | 1,000 | `candidate_limit`, including `0` for no limit |
| `max_facet_limit` | 100 | 50 | `facet_limit` |
| `max_facets` | 20 | 10 | Entries each in `facets`, `facet_stats`, and `rating_facets`. `"*"` counts as every attribute it stands for |
| `max_filters` | 32 | 16 | Entries each in `filter`, `optional_filters`, and `rule_contexts` |
| `max_filter_values` | 128 | 64 | Values per entry of `filter`. Numeric comparisons in `filters` and `filter_expr` together |
| `max_pin_ids` | 100 | 20 | `pin` |
| `max_exclude_ids` | 100 | 50 | `exclude` |
| `max_sorts` | 8 | 4 | `sort` |
| `max_boosts` | 128 | 32 | Entries in `boost` and `affinity` and clauses in `optional_filters`, together |
| `max_polygon_vertices` | 1,024 | 256 | Vertices in `inside_polygon`, together |
| `allow_empty_query` | `true` | `false` | Queries without a word to search for: `""`, `"-"`, or only `-term` exclusions |
| `allow_explain` | `true` | `false` | `explain`, `get_ranking_info` |
| `allow_custom_highlight_tags` | `true` | `false` | `highlight_pre_tag`, `highlight_post_tag` |
| `allowed_attributes` | all | all | Attributes that callers may see. Queries that use any other attribute fail |
| `allowed_query_attributes` | none | none | More attributes that queries may use, although hits leave them out |

Limits that a policy leaves out follow those that it has, as in `silt serve`: `max_total_window` is `max_offset` if the policy has that, but never less than `max_limit`, and `max_candidate_limit` is at least `max_total_window`. In Swift, Kotlin, and the C ABI, this needs a `preset`.

Every policy also has these limits:
- `filters` and `filter_expr` together may have `max_filters * max_filter_values` predicates, and as many `AND`, `OR`, and `NOT` nodes.
- `attributes_to_retrieve`, `attributes_to_highlight`, and `attributes_to_snippet` may have 256 entries each, `around_precision` 32 ranges.
- `min_word_size_for_1_typo` must be at least 2, and `min_word_size_for_2_typos` at least 3. Shorter words would match most of the vocabulary.
- If the index has no positions but stores its text fields, a search reads the stored text of every document that contains all words of a phrase. It may read `100 * max_candidate_limit` texts for all of its phrases together, and fails if it needs more. Excluded phrases count as well: in documents that match the words and filters of the query, or in the whole index if the query only excludes. So do excluded words that are split into several, such as `-東京タワー`. Build the index with `store_positions = true` to find phrases without reading any text.

What a query leaves out is never too large for a policy: the defaults of the index, and the built-in ones, are lowered to `max_limit` (or `max_total_window`), `max_facet_limit`, and `max_candidate_limit`. With `silt serve --max-limit 10`, a query without `limit` gets 10 hits.
- Then a query with an `offset` also needs a `limit`. Otherwise its pages would be shorter than the caller expects, and the hits in between would be missing from all of them.
- A limit of `0` lowers nothing, so queries that ask for no hits have to say so.
- Defaults have to use attributes that the policy allows. If they do not, every query that relies on them fails. `SearchDefaults::check_with_policy` tells you before the first search. `silt serve` checks this when it starts and before every reload, and does not serve such an index.
- The index information has the defaults that apply under the policy.
- `silt serve` prints a warning for every default that it lowers. It and `silt inspect` also print one for defaults that only a later version knows.

The [security guide](security.md#engine-level-anti-scraping--anti-dos-searchpolicy) explains what the attribute lists protect and what they do not.

### Embedded HTTP API (`silt serve`)
Run `silt serve catalog.silt --alias catalog --port 7700` to expose a zero-dependency HTTP/1.1 API and embedded browser playground (`GET /`):
- `GET /health` — Server liveness & loaded alias count
- `GET /indexes` — List loaded aliases, doc/term counts, facets, hierarchical facets, fast fields, and stored fields
- `GET /indexes/:alias/info` — Index metadata (including `hierarchical_facets` and `fast_fields`) and section inventory. With `--allowed-attributes`, this and `GET /indexes` leave out every attribute that queries may not use, and values that depend on all attributes are `0` or empty: `term_count`, `file_bytes`, `schema_hash_hex`, and `sections`
- `POST /indexes/:alias/search` — Accepts the Query JSON body above and returns `SearchResponse` + `processing_time_ms`
- `GET /indexes/:alias/search?q=...&limit=...&sort=...` — Convenience query-string search endpoint. Accepts only `q`, `limit`, `offset`, `facets`, `sort`, `attributes_to_retrieve` (alias `attributes`), `highlight`, `explain`, and `analytics`; list values are comma-separated. Any other parameter (e.g. `filter`) returns `400 Bad Request` instead of being ignored — use `POST` for filters and all other options
- `POST /indexes/:alias/reload` — Zero-downtime hot reload (`{ "path": "/data/catalog_v2.silt" }`); **disabled by default** — requires `--allow-reload` (and optionally `--reload-dir <DIR>` and `--admin-key`). Without an admin or API key, requests from pages of another origin return `403 Forbidden`, except for the `--cors-origin`
- `POST /1/indexes/*/queries` — Algolia InstantSearch multi-search batch endpoint (max 32 requests per batch, and `503 Service Unavailable` if some of them have not started after 5 seconds; supports URL-encoded `params` strings, JSON params objects, Algolia v5 `type: "facet"` batch requests, `hierarchicalMenu` & `breadcrumb`, `facetFilters` / `tagFilters` / `filters` / `numericFilters` / `optionalFilters` / `sumOrFiltersScores`, `distinct` & `attributeForDistinct`, `restrictSearchableAttributes`, `typoTolerance` / `minWordSizefor1Typo` / `minWordSizefor2Typos` / `disableTypoToleranceOnAttributes`, `queryType` / `removeWordsIfNoResults` / `optionalWords` / `enableSynonyms`, `advancedSyntax` (`"phrase"`, `-term`, `-"phrase"`), `removeStopWords` / `ignorePlurals` / `queryLanguages`, `aroundLatLng` / `aroundRadius` / `aroundPrecision` / `minimumAroundRadius` / `insideBoundingBox` / `insidePolygon`, `relevancyStrictness` (`appliedRelevancyStrictness`), `sortFacetValuesBy`, `ratingFacets`, `renderingContent.facetOrdering`, `ruleContexts` / `enableRules` / `userData` / `appliedRules`, `getRankingInfo` (`_rankingInfo` including `geoDistance`/`geoPrecision`/`matchedGeoLocation`), `clickAnalytics` (`queryID`), `attributesToHighlight` / `attributesToSnippet` (`_highlightResult` / `_snippetResult`), `-field` exclusions, query-scoped `facets_stats`, policy-capped `nbPages` + `offset`/`length`, and virtual replica sort `<alias>:<field>:asc|desc` including `_geo`)
- `POST /1/indexes/:indexName/query` — Algolia single-index search endpoint accepting the same parameters and returning a single result payload directly
- `POST /1/indexes/:indexName/facets/:facetName/query` — Algolia InstantSearch `searchForFacetValues` endpoint scanning all facet buckets before truncating to `maxFacetHits` (for `refinementList({ searchable: true })`)
- `POST /1/events` — Clicks, conversions, and views for the `--search-log`, in the format of the Algolia Insights API, so `search-insights` and the `insights` option of InstantSearch only need this server as `host`. Without `--search-log`, it returns `404 Not Found`
  - A line has `event` (`click`, `conversion`, or `view`), `event_name`, `event_subtype`, `index`, `query_id`, `object_ids`, `positions`, `filters`, `value`, `currency`, `client_time`, and `user_token`, as far as the event has them. `query_id` is the one of the search that found the objects. A purchase with objects from several searches has the first one there and all of them in `query_ids`
  - A request has up to 1,000 events. If one is not valid, none is logged, and the answer is `422` with the reason
  - The API key can also be in the URL as `X-Algolia-API-Key`, because browsers send these requests with `sendBeacon`, which has no headers
  - `authenticatedUserToken` is ignored, and so are the events with which InstantSearch reports its own widgets
- Connections stay open for further requests (HTTP/1.1 keep-alive; HTTP/1.0 clients opt in with `Connection: keep-alive`). Request bodies need a `Content-Length`; `Transfer-Encoding: chunked` returns `501 Not Implemented`. A request has to arrive completely within 30 seconds, and the client has as long to receive the response
- A request that needs more memory than others leave waits for up to 5 seconds, and then returns `503 Service Unavailable`. Those that need less than 1 MB, as nearly all do, never wait. The [security guide](security.md#hardened-http-server-silt-serve) explains the `--memory-budget`
- `--search-log <FILE>` appends one line of JSON for every search, and `--search-log -` writes the lines to standard output, where the startup messages then make way for them. The environment variable `SILT_SEARCH_LOG` does the same if the flag is not there. Without either, there is no log
  - A line has the keys of [`log_record`](#rules-response-ranking-diagnostics-click-analytics--log-records) and `time` (UTC), `severity`, `index`, `status`, and `duration_ms`. A search that failed has an `error` instead of `total_hits` and `duration_ms`. If the query could not be read, `query` is empty. `silt_version` is only in the log: a response with `log_record` does not have it, because anybody who may search can ask for one
  - `user_token` comes from the Algolia parameter `userToken`, or from the header `X-User-Token` or `X-Algolia-UserToken`. A token with characters that Algolia does not allow, such as those of an e-mail address, is left out. There is never an IP address in the log
  - `tags` are the `analyticsTags` of InstantSearch. `trace_id` comes from the header `traceparent` or `X-Cloud-Trace-Context`
  - Searches with `analytics: false` are not logged. InstantSearch sets it for the additional searches with which it counts facet values. For `/indexes/:alias/search`, it is `?analytics=false` in the URL, with `GET` and `POST`, and the playground uses that. Searches in facet values, requests without a valid API key, and requests that the server was too busy to read are not logged either
- Security & anti-scraping flags: `--key-file`, `--key-hex` (`SILT_KEY`), `--passphrase` (`SILT_PASSPHRASE`), `--strict-public`, `--api-key` (`SILT_API_KEY`), `--admin-key` (`SILT_ADMIN_KEY`), `--max-limit`, `--max-offset`, `--max-facet-limit`, `--memory-budget`, `--allowed-attributes`, `--allowed-query-attributes`, `--disable-explain`, `--disable-empty-query`, `--allow-empty-query`, `--disable-playground`, `--disable-introspection`, `--cors-origin` (see [`docs/security.md`](security.md))

### Search Log Report (`silt report`)
The [search log guide](search-log.md) shows how to get a log in every environment, and what to do about the results. `silt report <LOG>...` reads the logs of `silt serve --search-log` (`-` for standard input) and prints what users searched for, found, and clicked, in total, by day, and by query.

- `--query <TEXT>` shows one query in any of its spellings: its numbers by day, the clicked `object_ids` with their average position, and the next searches
- `--since` and `--until` take a day (`2026-12-18`, both inclusive), a time (`2026-12-18T10:00:00+09:00`), or a duration before now (`7d`, `24h`). They select searches. A click or conversion counts for its search, even if it came later
- `--utc-offset <OFFSET>` (`+09:00`, default `Z`) decides when a day starts, for `--since`, `--until`, and the numbers by day
- `--index <ALIAS>` keeps to one index, `--top <N>` sets the length of the lists (default `20`), and `--json` prints JSON

The report counts like this:

- **Searches**: All requests that a user sends while typing are one search, with the text and the hits of the last one. The user is still typing if the next request comes within 4 seconds. The same text with another page, filter, or order within 30 minutes also belongs to the same search. This needs the `user_token`; without one, every request for a first page is a search, and the report has a note about it. A search belongs to the day on which it started
- **Queries** are counted by `query_normalized`, so `ﾏｸﾞｶｯﾌﾟ` and `マグカップ` are the same one, and are shown in their most frequent spelling
- **No-results rate**: Share of the searches with a text that found nothing
- **Click-through rate** and **conversion rate**: Share of the searches with a `query_id` that led to at least one `click` or `conversion`. Searches without `click_analytics` have no ID and are left out
- **Clicks** are those on hits. Clicks on filters do not count
- **Average click position**: Mean of all `positions` in the clicks, from 1 on
- **Queries with few clicks**: Queries that found something, but with less than half of the click-through rate of all searches. Those with the most searches without a click come first
- **Searched next**: The next search of the same user within 30 minutes, if they clicked nothing and searched for something else
- Lines that are not from a search log are skipped and counted. Failed requests are only counted as errors

## Staged Typo Tolerance Defaults (Damerau-Levenshtein)
| Token Char Length | Max Edit Distance | Prefix Match |
| :--- | :--- | :--- |
| 1–3 chars | `0` (exact only) | Trailing query token only |
| 4–7 chars | `1` | Trailing query token only |
| 8+ chars | `2` | Trailing query token only |

Three or more kana, and any number of kanji, also match as a prefix before the trailing token, because their runs have no word boundaries ([kana](#matching-inside-kana-compounds-infix), [kanji](#matching-inside-kanji-compounds-infix)). Every token also matches the start of a longer term that [ends a word there](#whole-words-in-a-longer-term-prefix-infix).

Match kind decay multipliers:
- Exact: `1.00`
- Spacing (same word with [other separators](#words-that-are-separated-differently-spacing) or [other characters](#words-that-are-written-differently-spacing)): `0.90`
- Prefix: `0.85`
- Infix (inside a kana or kanji compound or an ASCII word): `0.75`
- Typo (dist 1): `0.70`
- Typo (dist 2): `0.50`
- Synonym: `0.60`

### Rarity of Partial Matches
BM25F gives rare terms a higher score. A longer word or a typo is often rarer than the word that was searched, so on their own the multipliers above would not keep `saori-machi` below `machi`:
- A term counts as at least as common as every closer match of the same query token: `df = max(df(term), df(closer matches))`. From closest to furthest, matches are exact (including the forms added by `ignore_plurals`), spacing, prefix, infix, and typos of distance 1 and 2.
- Documents with the word itself therefore rank first when they are otherwise alike, followed by longer words that start with it. While `ohar` is typed, `ohara` stays ahead of `koharu`. Field weights, term frequency, and field length still apply, so a short title with `macbook` can outrank a long one with `book`.
- Terms that match equally closely are compared by their own rarity, and synonyms always keep theirs.
- `relevancy_strictness` measures the distance to the best score, so sorted searches keep more documents than in v0.8.0 and older. There, a few rare lookalikes could set the best score so high that documents with the word itself were left out.
- The rule applies at query time, so existing indexes do not need to be rebuilt. v0.8.0 and older rank partial matches by their own rarity.

### Matching Inside Kana Compounds (`Infix`)
Kana runs have no word boundaries, so `マグカップ` is one term. Indexes match it from the middle as well as from its first character (`カップ` -> `マグカップ`, `ヘッドホン` -> `ワイヤレスヘッドホン`) unless they are built with `kana_infix = false` (or `silt build --no-kana-infix`):
- Applies to all-kana query tokens of 3 or more characters. Two kana are found [next to a `の`](#whole-words-in-a-longer-term-prefix-infix). Suffixes starting with small kana, `ー`, or `ん` and terms longer than 64 characters are not covered.
- A token matches at the start, in the middle, and at the end of a compound, wherever it stands in the query: `カップ 陶器` and `陶器 カップ` both find `マグカップホルダー 陶器`. With `"query_type": "prefixNone"`, it only matches the end, or what is in front of a `の`.
- This rule applies at query time, so existing indexes do not need to be rebuilt. In v0.18.0 and older, tokens before the last one match only the end unless `query_type` is `"prefixAll"`.
- Typos inside a compound (`ヘッドポン`) are tried only when the token has no other match, and are reported as `Typo1` / `Typo2`.
- Quoted tokens and `-term` exclusions stay exact. `highlight` marks only the matched part (`マグ<em>カップ</em>`).
- Scores of documents matched in other ways do not change, because suffixes are kept outside the vocabulary and postings.

### Matching Inside ASCII Words (`Infix`)
Closed and hyphenated compounds such as `MacBook` and `T-shirt` are one term as well. Indexes match them from the middle (`book` -> `macbook`, `shirt` -> `t-shirt`) unless they are built with `ascii_infix = false` (or `silt build --no-ascii-infix`):
- Applies to query tokens that start with 4 or more letters `a`–`z`; digits, `-`, and `_` may follow (`book4-pro` finds `galaxybook4-pro`). Shorter fragments are mostly accidental (`red` in `wired`), so these and tokens that start with a digit are only found [behind a hyphen or underscore](#whole-words-in-a-longer-term-prefix-infix).
- Terms longer than 31 characters are not covered, which leaves out UUIDs and hex digests.
- Any token matches the end of a word (`book air` finds `macbook` and `macbook-pro`). Tokens with prefix matching enabled by `query_type` also match in the middle (`book` finds `notebooks`). By default this is only the last one, because spaces show where English words end.
- Typos are not looked up inside words (`bokk` does not find `macbook`). Whole words keep their usual typo tolerance.
- Quoted tokens and `-term` exclusions stay exact, `highlight` marks only the matched part (`Mac<em>Book</em>`), and scores of documents matched in other ways do not change.
- The settings for kana, ASCII, and kanji are independent. Indexes built with v0.8.0 or older need to be rebuilt to match inside ASCII words.

### ASCII Substring Search

Set [`ascii_substring = true` on a text field](schema-guide.md#ascii-substring-search) and rebuild to match contiguous fragments inside its normalized ASCII terms. This is off by default and independent of `ascii_infix` and `--no-ascii-infix`. It applies to ordinary words such as `carton` (matched by `art`) as well as codes such as `R-007529` (matched by `007`).

- Each unquoted positive token of at least three normalized ASCII characters can match after the first character of a term, including at the end. `XM5`, `Ｘｍ５`, `00XM`, `1000`, and `H-10` all find `WH-1000XM5`. The rule applies to every token, even with `"query_type": "prefixNone"`.
- Exact matches, matches at the start, and shorter inputs such as `XM` keep their usual rules. Quoted terms and exclusions in advanced syntax stay exact. No typo variants of a fragment are generated. Whole terms still have their configured typo tolerance.
- The usual tokenizer keeps internal `-` and `_`. A fragment must occur in a single indexed term. It cannot join separate tokens or array elements. Removing the hyphen from a query does not remove it from the indexed model number.
- `restrict_searchable_attributes` and zero field weights still apply. A term in an ordinary field can match by the ordinary rules only. Repeated occurrences of a fragment do not multiply the score. The closest match wins per term and field, using the existing [rarity adjustment](#rarity-of-partial-matches). `explain` reports `infix` with the full term and a multiplier of 0.75. Highlights and snippets mark the matching part in the original spelling.
- A query token can expand to at most 32,768 matching (field, term) pairs through this dictionary, counted before document filtering or pagination. Above that, the query returns an error asking for a longer fragment. Specifying fewer fields also helps. One term appearing in many documents counts once per field.
- Building fails if an ASCII term in an enabled field exceeds 65,535 bytes after normalization.

### Matching Inside Kanji Compounds (`Infix`)
Kanji runs have no word boundaries either. A run of 3 or more kanji is indexed as a whole and as 2-grams, so one or two kanji match anywhere inside it (`財布` -> `本革長財布`, `鍋` -> `土鍋`). Indexes match longer tokens inside a run as well (`美術館` -> `国立美術館`, `長財布` -> `本革長財布`) unless they are built with `kanji_infix = false` (or `silt build --no-kanji-infix`):
- The setting applies to query tokens of 3 or more characters that are all kanji. In runs longer than 64 characters, they match only at the start. Suffixes starting with `々` are not covered.
- A token matches anywhere in a run, wherever it stands in the query and whatever `query_type` says (`美術館 前売券` finds `国立美術館別館`), because one or two kanji do so too. At the start of a run it is a prefix match, and an infix match everywhere else.
- The characters can belong to different words: `京都市` also matches inside `東京都市大学`. Documents with the word itself rank first when they are otherwise alike.
- Typos are not looked up inside a run. Whole runs keep their usual typo tolerance.
- Quoted tokens and `-term` exclusions stay exact: `"美術館"` does not find `国立美術館`, and `-美術館` does not exclude it. For two kanji, the 2-grams count as exact. A single quoted kanji only finds the kanji that stands alone.
- `highlight` marks only the matched part (`国立<em>美術館</em>`), and scores of documents matched in other ways do not change.
- A single kanji is part of many words, so without `match_all_terms`, `東京 駅` finds every document with `駅` somewhere. Documents with both words still rank first.
- Indexes built with v0.17.0 or older need to be rebuilt to match three or more kanji inside a run. Until then, they find them only at the start, with prefix matching enabled by `query_type`. A single kanji matches inside a run in all existing indexes, but v0.21.0 and older find it only at the start.

### Whole Words in a Longer Term (`Prefix`, `Infix`)
Tokens before the last one do not match as a prefix, because `car` would find `cardboard`. Some longer terms show where a word in them ends, though. Such a word matches wherever it stands in the query (`usb cable` finds `USB-C cable`):

| Term | Its words | Not found by |
| :--- | :--- | :--- |
| `4K-HDR10-monitor` | `4k`, `4k-hdr`, `hdr`, `hdr10`, `monitor` | `mon`, `10` |
| `iPhone15Pro` | `iphone`, `iphone15` | `15`, `pro` |
| `くまのぬいぐるみ` | `くま`, `ぬいぐるみ` | `ぬい` |
| `ねこのえさ` | `ねこ`, `えさ` | `こ` |

- A word ends in front of a hyphen or underscore, where letters meet digits, and in front of a `の` behind kana. It starts at the start of the term, behind a hyphen or underscore, and behind a `の` that has two or more kana in front of it (`しし` does not find `いのしし`). Between letters and digits a word ends but does not start, because `15` or `pro` alone say little about `iPhone15Pro`.
- Applies to query tokens of 2 or more characters that are kana, or ASCII with a letter. Numbers do not match inside longer ones (`1234` does not find `03-1234`).
- A word at the start of the term counts as `Prefix`, and any other as `Infix`, so documents with the word on its own rank first. `highlight` marks only the word (`4K-<em>HDR</em>10`).
- The last token may still be typed. With prefix matching enabled by `query_type`, it also matches the start of a word behind a hyphen, an underscore, or a `の` (`monitor hd` finds `4K-HDR`).
- Applies with every `query_type`. Quoted tokens and `-term` exclusions stay exact.
- Words that are not at the start of a term are left out if the index is built with `ascii_infix = false` or `kana_infix = false`, and in terms that are [too long](#matching-inside-ascii-words-infix) for that.
- Indexes built with v0.22.0 or older need to be rebuilt to find words behind a hyphen or underscore that do not start with 4 letters (`hdr`, `300ml`). All others are found in existing indexes as well.

### Words That Are Separated Differently (`Spacing`)
Whether a compound is one word, several, or has a hyphen differs from one title to the next. A query also finds the other spellings (`macbook` -> `Mac Book`, `wi fi` -> `Wi-Fi`, `山田太郎` -> `山田 太郎`):

| | Query | Finds | Needs positions |
| :--- | :--- | :--- | :--- |
| **Split**: one word of the query is two or three in the document | `macbookpro`, `ワイヤレスヘッドホン` | `Mac Book Pro`, `ワイヤレス・ヘッドホン` | Yes |
| **Join**: two or three neighboring words of the query are one in the document | `mac book`, `wi fi` | `MacBook`, `wifi`, `Wi-Fi` | No |

- Splitting needs an index that is built with `store_positions = true` (or `silt build --positions`), because the parts have to follow each other in the same text field. Without positions, all documents with the parts anywhere would match, so no word is split. Existing indexes with positions do not need to be rebuilt.
- Words of 4 or more characters are split, or of 2 or more if they are all kanji. Shorter ones are only split between a number and the letters next to it (`5kg` finds `5 kg`, `ps5` finds `PS 5`), but not behind a single letter (`a4`). All words that are joined have to be of the same script: ASCII letters and digits, kana, or kanji. Other text is separated between scripts anyway.
- Two digits are never split or joined, because `xc90 2020` and `xc902020` are different numbers. Numbers with a hyphen in the query or the document still match (`03-1234` finds `03 1234`).
- While a word is typed, its last part matches the start of longer words from 2 characters on (`macbo` finds `Mac Book`), wherever `query_type` allows prefix matches. This is left out for a part that more than 4,096 terms, or terms with more than 262,144 documents in total, start with. A longer part brings it back.
- Joined words also match as a prefix from 4 characters on (2 for kanji) and inside of compounds, like a single word does.
- A word that differs in nothing but its separators counts as `Spacing`, which ranks below the same spelling and above longer words. If the last part or the joined word is only the start of a word, it counts as `Prefix`. `explain` shows the parts with spaces (`"matched_term": "mac book"`), and `highlight` marks each of them (`<em>Mac</em> <em>Book</em>`).
- Neither counts as a typo, so `"typo_tolerance": "min"` and `"strict"` treat them like the same spelling, and `disable_typo_tolerance_on_attributes` does not apply. `"typo_tolerance": false` turns both off.
- Quoted tokens and `-term` exclusions stay exact. Split and joined words match without typos, synonyms, and `ignore_plurals`.

### Words That Are Written Differently (`Spacing`)
The same word can also have other characters. `silt build` indexes the words of the first column a second time as in the third one, which finds all of them. A query in any of the forms finds the others (`渡辺`, `渡邊`, and `渡邉` find each other), except for the last row: `ペン` finds `万年筆とペン`, but `とペン` does not find `ペン`.

| Documents | Example | Also indexed as |
| :--- | :--- | :--- |
| Old and rare forms of kanji | `渡邊`, `髙島屋`, `齋藤` | `渡辺`, `高島屋`, `斎藤` |
| Whole numbers from 1 to 99 next to kanji | `第2章`, `12月` | `第二章`, `十二月` |
| Kanji of a word with one kana in between, and the kana at its end | `取り扱い説明書`, `問い合わせ` | `取扱説明書`, `問合` |
| Single letters with periods | `U.S.B.` | `usb` |
| Two or more katakana next to hiragana | `万年筆とペン` | `ぺん` |

- Old forms are the 302 of `kJapaneseNewVariant` in the Unicode Han Database and 69 others that are common in names and in print. Different characters with the same reading stay apart (`斎藤` and `斉藤`), and so do different readings of a word (`靴下` and `くつした`). Use [synonyms](#synonyms-synonym) for those.
- The parts of such a word have to follow each other without anything in between, in documents and in queries: `受付け` finds `受付`, but `東京 もり` does not find `東京` alone.
- The kana between two kanji are left out only if they are an ending more often than a particle: `山の上` does not match `山上`. Neither does a counter such as `一ケ月` match `一月`.
- Numbers with a separator (`1.5倍`, `1,500円`) and those from 100 on are only indexed as they are. A number with kanji on both sides is one word with both (`5丁目12番` is `五丁目` and `丁目十二番`). Because `12枚` is also `十二枚`, the single kanji `十` finds it as well.
- A query in the form of the third column is an exact match for all of these documents. A query in another form is one for the documents that have the same, and a `Spacing` match for the others. `"typo_tolerance": false` and quotes leave out the latter, so `"渡邊 商店"` only finds this spelling, but `"渡辺 商店"` finds both.
- `highlight` marks what the document says (`渡辺` marks `<em>渡邊</em>`, and `usb` marks `<em>U.S.B.</em>`).
- The second form has the position of the last word that it stands for, so phrases and split words go on behind it. It does not count for the length of the text, so documents with such words do not rank lower for others.
- Indexes built with v0.21.0 or older need to be rebuilt. Until then, a query with an old form, a number, or the kana finds documents that are written like the third column. Older versions open the new indexes and find the forms in the third column.

### Synonyms (`Synonym`)
The `[synonyms]` of `schema.toml` also find documents with other words. `"tv" = ["television", "tele vision"]` lets `tv` find both, but not the other way round. They count as `Synonym`, which ranks below the words of the query:
- A synonym with several words matches documents that have them one after the other in the same text field. This needs an index with `store_positions = true` (or `silt build --positions`). Without positions, all documents with the words anywhere would match, so such a synonym finds nothing and `silt build` warns about it.
- A term with several words (`"tele vision" = ["tv"]`) applies where the query has these words next to each other in this order. It does not need positions. The other words of the query still have to match with `match_all_terms`. `remove_stop_words` takes its words out of the query first, so `"bank of america" = ["bofa"]` then does not apply.
- Text is split into words like a query. `sonyカメラ` therefore is two words, and `wi-fi` is one.
- Synonyms match only as a whole: not with typos, while they are typed, inside of compounds, or [with other separators](#words-that-are-separated-differently-spacing). List every spelling that documents have. A synonym in a [common form](#words-that-are-written-differently-spacing) finds the other ones as well (`"watanabe" = ["渡辺"]` finds `渡邊`).
- `highlight` marks each word of a synonym, and `explain` shows them with spaces (`"matched_term": "tele vision"`).
- Quoted tokens, `-term` exclusions, and queries with `"enable_synonyms": false` do not use synonyms.
- In v0.19.0 and older, neither synonyms nor terms with several words find anything. Indexes from these versions do not need a rebuild, except for terms whose words are not separated by exactly one space (`"sonyカメラ" = ["camera"]`).

## Scoring & Merchandising Order
1. **Text Relevance**: `text_score = sum(BM25F(term) * match_decay)` (configurable per-field weights, and `k1` and `b` from `[ranking]` in `schema.toml`, which are `1.2` and `0.75` by default). A field with weight `0` adds no score, so a document whose query terms match only there is not a hit. Quoted phrases and exclusions still look at it.
2. **Re-ranking Score (Top-K)**:
   `final_score = text_score + business_boost + affinity_boost + optional_filter_boost + rule_boost - rule_penalty`
   - Numeric Fast Fields used in `boost` apply `log1p(max(0, v))` normalization unless configured linear.
3. **Exclusion Priority**: `exclude` ALWAYS overrides `pin` and organic hits.
4. **Diversity Pass**: Applied to organic results within `window` slots before final pin insertion.
5. **Pinning Pass**: Valid pinned IDs (not in `exclude`, passing mandatory filters unless `pin_ignore_filters: true`) are placed at the top in declared order, deduplicated from organic hits.
6. **Explain Invariant**: When `explain: true`, the sum of components reported in `explain` MUST equal `hit.score` within floating-point tolerance (`1e-4`).
