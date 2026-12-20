# Silt Query & Merchandising Specification (v1)

## SQL API (`silt-sqlite`)
- `silt_open(alias TEXT, path TEXT) -> TEXT` (JSON status)
- `silt_reload(alias TEXT, path TEXT) -> TEXT` (JSON status)
- `silt_info(alias TEXT) -> TEXT` (JSON metadata)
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
    "price_yen": { "gte": 500, "lte": 3000 }
  },
  "facets": ["category_id", "brand_id"],
  "facet_limit": 20,
  "boost": { "sales_30d": 0.3, "freshness": 0.1 },
  "affinity": { "brand_id:42": 1.25 },
  "diversity": { "field": "brand_id", "max_per_window": 2, "window": 10 },
  "pin": [90124],
  "exclude": [55102],
  "limit": 20,
  "offset": 0,
  "candidate_limit": 500,
  "explain": false
}
```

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
