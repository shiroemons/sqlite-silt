# Silt Query & Merchandising Specification (v1)

## SQL API (`silt-sqlite`)
- `silt_open(alias TEXT, path TEXT) -> TEXT` (JSON status; opens plaintext `mmap` or encrypted `.silt` when `SILT_KEY` / `SILT_PASSPHRASE` env var is set)
- `silt_open_encrypted(alias TEXT, path TEXT, key_hex TEXT) -> TEXT` (JSON status; decrypts `XChaCha20-Poly1305` + `HKDF-SHA256` with 64-char hex 32-byte key into `Zeroizing` RAM)
- `silt_open_passphrase(alias TEXT, path TEXT, passphrase TEXT) -> TEXT` (JSON status; decrypts `XChaCha20-Poly1305` + `Argon2id` into `Zeroizing` RAM)
- `silt_reload(alias TEXT, path TEXT) -> TEXT` (JSON status; atomic swap)
- `silt_reload_encrypted(alias TEXT, path TEXT, key_hex TEXT) -> TEXT` (JSON status; atomic swap for encrypted snapshot with 32-byte hex key)
- `silt_reload_passphrase(alias TEXT, path TEXT, passphrase TEXT) -> TEXT` (JSON status; atomic swap for encrypted snapshot with Argon2id passphrase)
- `silt_info(alias TEXT) -> TEXT` (JSON metadata including `encrypted: true|false`)
- `silt_close(alias TEXT) -> INTEGER` (`1` if closed, `0` if absent)
- `silt_search(alias TEXT, query_json TEXT) -> TEXT` (Full JSON response with hits, facets, explain)
- `silt_hits(alias TEXT, query_json TEXT)` (Table-valued function yielding `rank INTEGER, doc_id INTEGER, score REAL, pinned INTEGER`)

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
    "price_yen": { "gte": 500, "lte": 3000 }
  },
  "facets": ["category_id", "brand_id", "tags"],
  "facet_limit": 20,
  "sort": ["price_yen:asc", "_score:desc"],
  "boost": { "sales_30d": 0.3, "freshness": 0.1 },
  "affinity": { "brand_id:42": 1.25 },
  "diversity": { "field": "brand_id", "max_per_window": 2, "window": 10 },
  "pin": [90124],
  "exclude": [55102],
  "limit": 20,
  "offset": 0,
  "candidate_limit": 500,
  "explain": false,
  "attributes_to_retrieve": ["title", "price_yen"],
  "highlight": true,
  "highlight_pre_tag": "<mark>",
  "highlight_post_tag": "</mark>"
}
```

### Filter Predicates & String/Array Facets
- **Integer facets (`u32`, `i64`, `u32[]`, `i64[]`)**: Pass an integer array (e.g. `"category_id": [10, 12]`).
- **String facets (`string`, `string[]`)**: Pass a string array (e.g. `"tags": ["gift", "sale"]`). Dictionary-encoded string buckets include `"label"` alongside `"value"` and `"count"` in `response.facets`.
- **Numeric ranges**: Pass `{ "gte", "gt", "lte", "lt" }` against any Fast Field.

### Explicit Sorting (`sort`)
- Accepts an ordered list of compact `"<field>:asc"` / `"<field>:desc"` strings or `{ "field": "price_yen", "order": "asc" }` objects.
- Supported sort targets: any numeric Fast Field (e.g. `price_yen`, `sales_30d`) or `"_score"` (relevance + merchandising score).
- When `sort` is specified, matched documents are ordered by the declared clauses with deterministic `DocId` tie-breaking, while still applying `exclude`, `diversity`, and `pin`.

### Stored Attributes & Match Highlighting
- `attributes_to_retrieve`: Optional list of stored field names (or `["*"]` for all stored fields) returned in `hit.fields` when the `.silt` index was built with `store = true` or `fields.stored`.
- `highlight`: When `true`, highlights matched query terms (exact, prefix, typo, synonym, and Japanese kana/width-folded matches) in stored string fields inside `hit.highlights`, wrapped with `highlight_pre_tag` (default `"<em>"`) and `highlight_post_tag` (default `"</em>"`).

### Embedded HTTP API (`silt serve`)
Run `silt serve catalog.silt --alias catalog --port 7700` to expose a zero-dependency HTTP/1.1 API and embedded browser playground (`GET /`):
- `GET /health` — Server liveness & loaded alias count
- `GET /indexes` — List loaded aliases, doc/term counts, facets, hierarchical facets, fast fields, and stored fields
- `GET /indexes/:alias/info` — Index metadata (including `hierarchical_facets`) and section inventory
- `POST /indexes/:alias/search` — Accepts the Query JSON body above and returns `SearchResponse` + `processing_time_ms`
- `GET /indexes/:alias/search?q=...&limit=...&sort=...` — Convenience query-string search endpoint
- `POST /indexes/:alias/reload` — Zero-downtime hot reload (`{ "path": "/data/catalog_v2.silt" }`); **disabled by default** — requires `--allow-reload` (and optionally `--reload-dir <DIR>` and `--admin-key`)
- `POST /1/indexes/*/queries` — Algolia InstantSearch multi-search batch endpoint (max 32 requests per batch; supports URL-encoded `params` strings, JSON params objects, `hierarchicalMenu` & `breadcrumb` multi-level queries, disjunctive faceting, `facetFilters` with `\-` unescaping, `numericFilters`, `maxValuesPerFacet` clamped to policy `max_facet_limit`, `facets_stats`, `_highlightResult`, and virtual replica sort `<alias>:<field>:asc|desc`)
- `POST /1/indexes/:indexName/facets/:facetName/query` — Algolia InstantSearch `searchForFacetValues` endpoint (for `refinementList({ searchable: true })`)
- Security & anti-scraping flags: `--key-file`, `--key-hex` (`SILT_KEY`), `--passphrase` (`SILT_PASSPHRASE`), `--strict-public`, `--api-key` (`SILT_API_KEY`), `--admin-key` (`SILT_ADMIN_KEY`), `--max-limit`, `--max-offset`, `--allowed-attributes`, `--disable-explain`, `--disable-empty-query`, `--disable-playground`, `--disable-introspection`, `--cors-origin` (see [`docs/security.md`](security.md))

## Staged Typo Tolerance Defaults (Damerau-Levenshtein)
| Token Char Length | Max Edit Distance | Prefix Match |
| :--- | :--- | :--- |
| 1–3 chars | `0` (exact only) | Trailing query token only |
| 4–7 chars | `1` | Trailing query token only |
| 8+ chars | `2` | Trailing query token only |

Match kind decay multipliers:
- Exact: `1.00`
- Prefix: `0.85`
- Typo (dist 1): `0.70`
- Typo (dist 2): `0.50`
- Synonym: `0.60`

## Scoring & Merchandising Order
1. **Text Relevance**: `text_score = sum(BM25F(term) * match_decay)` (configurable per-field weights, default `k1 = 1.2`, `b = 0.75`).
2. **Re-ranking Score (Top-K)**:
   `final_score = text_score + business_boost + affinity_boost + rule_boost - rule_penalty`
   - Numeric Fast Fields used in `boost` apply `log1p(max(0, v))` normalization unless configured linear.
3. **Exclusion Priority**: `exclude` ALWAYS overrides `pin` and organic hits.
4. **Diversity Pass**: Applied to organic results within `window` slots before final pin insertion.
5. **Pinning Pass**: Valid pinned IDs (not in `exclude`, passing mandatory filters unless `pin_ignore_filters: true`) are placed at the top in declared order, deduplicated from organic hits.
6. **Explain Invariant**: When `explain: true`, the sum of components reported in `explain` MUST equal `hit.score` within floating-point tolerance (`1e-4`).
