# Silt Roadmap

This document tracks planned search capabilities for **Silt** (`silt-engine`, `silt serve`, and `@shiroemons/silt-instantsearch`), with a focus on achieving comprehensive **Algolia InstantSearch** (`instantsearch.js`, `react-instantsearch`, `vue-instantsearch`) search-side feature parity while preserving Silt's read-only CQRS, low-memory `mmap` / WebAssembly, and sub-15ms p99 latency guarantees.

> **Scope**: Search, filtering, faceting, highlighting, ranking, and response wire-protocol parity only. Real-time write/update/delete APIs remain out of scope by design (see [`docs/architecture.md`](architecture.md) and [`AGENTS.md`](../AGENTS.md)).

---

## InstantSearch.js Search Feature Parity

### Already Implemented (Baseline)

| Category | Supported Widgets / Parameters | Notes |
| :--- | :--- | :--- |
| **Full-text search** | `searchBox` (`query`) | NFKC, full/half-width & katakana-to-hiragana folding, per-query `restrictSearchableAttributes`, `typoTolerance` (`true`/`false`/`"min"`/`"strict"`), `minWordSizefor1Typo`/`2Typos`, `disableTypoToleranceOnAttributes`, `queryType` (`prefixLast`/`prefixAll`/`prefixNone`), multi-term `AND` + `removeWordsIfNoResults` + `optionalWords`, `enableSynonyms` |
| **Results & paging** | `hits`, `infiniteHits`, `pagination`, `hitsPerPage`, `stats` | `page`, `hitsPerPage`, policy-capped `nbPages` (`paginationLimitedTo`), direct `offset` + `length`, `nbHits`, `processingTimeMS`, `attributesToRetrieve` (including `-field` exclusions), `distinct` (`true`\|`1`\|`N` + `attributeForDistinct`) |
| **Highlighting & snippets** | `highlight` (`_highlightResult`), `snippet` (`_snippetResult`) | `attributesToHighlight`, `attributesToSnippet` (`field:N`) + `snippetEllipsisText`, top-level strings, `string[]`, nested objects, per-field `matchedWords` / `matchLevel` (`full`/`partial`/`none`) / `fullyHighlighted`, HTML escaping safety, `highlightPreTag`, `highlightPostTag` |
| **Facets & trees** | `refinementList` (`or` & `and` + `searchable`), `menu`, `menuSelect`, `toggleRefinement`, `hierarchicalMenu`, `breadcrumb`, `currentRefinements`, `clearRefinements`, `ratingMenu`, `dynamicWidgets` | Roaring Bitmap integer/string/array facets, `[[fields.hierarchical]]` (`*.lvl0`, `*.lvl1`, ...), negated `-field:value`, `tagFilters`, `filters` boolean AST, `optionalFilters` / `sumOrFiltersScores`, `sortFacetValuesBy` (`count`/`alpha`), `ratingFacets` cumulative `>= N`, `renderingContent.facetOrdering`, full-bucket `searchForFacetValues` + v5 `type: "facet"` batch |
| **Numeric ranges** | `rangeInput`, `rangeSlider`, `numericMenu` | `numericFilters` (`>=`, `<=`, `>`, `<`, `=`, `!=`, `min to max`, nested `OR`) and query-scoped dynamic `facets_stats` (`min`/`max`/`avg`/`sum`) |
| **Rules & diagnostics** | `queryRuleCustomData`, `queryRuleContext` | `ruleContexts`, `enableRules`, `userData`, `appliedRules`, `getRankingInfo` (`_rankingInfo`), `clickAnalytics` (`queryID`) |
| **Sorting** | `sortBy` | Virtual replica syntax `<alias>:<field>:asc\|desc` mapped to `Query.sort` |
| **Multi- & single-index** | `index` widget, direct HTTP | `POST /1/indexes/*/queries` batch endpoint (up to 32 requests) and `POST /1/indexes/:indexName/query` |

---

### Phase 1: Filter, Facet & Protocol Correctness (High Priority) — Completed

Eliminate behavioral gaps in widgets that already run against Silt today:

- [x] **Conjunctive (`AND`) and negated (`NOT`) `facetFilters`**
  - Preserve nested array semantics (`[["a:1", "a:2"], "b:3"]` as `(a:1 OR a:2) AND b:3`, and `["tags:a", "tags:b"]` as `tags:a AND tags:b`) so `refinementList({ operator: "and" })` works accurately instead of collapsing into `OR`.
  - Support `-field:value` exclusions via Roaring Bitmap difference (`andnot`) rather than ignoring leading `-`.
- [x] **Algolia `filters` boolean expression parser, `tagFilters`, and `optionalFilters`**
  - Parse `configure({ filters: "brand:Apple AND NOT status:sold AND (price < 5000 OR sale:true)" })` into an AST evaluated over Roaring Bitmaps and Fast Fields.
  - Support `tagFilters` (`_tags`) and `optionalFilters` / `sumOrFiltersScores` (mapped to score boosts in `silt-engine`).
- [x] **Complete `numericFilters` operators**
  - Support `!=` exclusion and nested `OR` numeric ranges (used by multi-interval `numericMenu` / custom filters).
- [x] **Query-scoped dynamic `facets_stats`**
  - Compute `min`, `max`, `avg`, and `sum` over the **matched document set** (instead of static index-wide `fast_field_bounds()` with placeholder `avg`/`sum`) so `rangeSlider` bounds adapt dynamically to active queries and filters.
- [x] **`searchForFacetValues` completeness & Algolia v5 unified batch format**
  - Search across all non-zero facet buckets for the target facet rather than truncating at `policy.max_facet_limit` (default 100) before substring filtering.
  - Handle Algolia v5 / modern InstantSearch `search()` batch items with `type: "facet"` alongside `type: "default"`.
- [x] **Policy-aligned pagination (`paginationLimitedTo` & `offset`/`length`)**
  - Cap reported `nbPages` against `SearchPolicy.max_total_window` so `pagination` does not link to pages that return `400 Bad Request`.
  - Support direct `offset` + `length` pagination parameters in addition to `page` + `hitsPerPage`.
- [x] **`_highlightResult` & attribute retrieval parity**
  - Respect `attributesToHighlight` and `attributesToRetrieve` exclusions (`-field`).
  - Generate `_highlightResult` entries for stored string arrays (`string[]`) and nested objects (not only top-level strings).
  - Report accurate per-field `matchedWords` and distinguish `matchLevel: "partial"` vs `"full"` (plus `fullyHighlighted` and HTML escaping safety).

---

### Phase 2: Core Missing Widgets & Query Controls (Medium Priority) — Completed

Add widely used InstantSearch widgets and `configure` search parameters without breaking the `.silt` v1 binary format:

- [x] **`snippet` widget (`_snippetResult`)**
  - Implement `attributesToSnippet` (e.g. `["description:20"]`) and `snippetEllipsisText` over short-to-medium stored fields, emitting `_snippetResult`.
- [x] **`distinct` (deduplication / variant grouping)**
  - Add attribute-based deduplication (`distinct: true | 1 | N`) in `silt-engine` with accurate `nbHits` / facet interaction, distinct from top-window `diversity`.
- [x] **Per-query searchable field restriction (`restrictSearchableAttributes`)**
  - Allow restricting BM25F matching and scoring to a subset of indexed `[[fields.text]]` per query.
- [x] **Per-query matching & typo controls (`configure`)**
  - `typoTolerance` (`true` / `false` / `"min"` / `"strict"`), `minWordSizefor1Typo`, `minWordSizefor2Typos`, `disableTypoToleranceOnAttributes`.
  - `queryType` (`"prefixLast"` / `"prefixAll"` / `"prefixNone"`).
  - Multi-term `AND` matching mode with `removeWordsIfNoResults` (`"none"` / `"lastWords"` / `"firstWords"` / `"allOptional"`) and `optionalWords`.
  - `enableSynonyms` toggle per query.
- [x] **Facet ordering, `ratingMenu`, and `dynamicWidgets`**
  - Support `sortFacetValuesBy` (`"count"` | `"alpha"`).
  - Support numeric facet aggregation for `ratingMenu` (cumulative `>= N` star counts from Fast Fields or integer facets).
  - Emit `renderingContent.facetOrdering` for `dynamicWidgets`.
- [x] **Rules response integration & diagnostics**
  - Support `ruleContexts` and `enableRules` on requests, and return `userData` (for `queryRuleCustomData` / `queryRuleContext` banners) and `appliedRules` on responses.
  - Support `getRankingInfo` (`_rankingInfo`) and `clickAnalytics` (`queryID` generation).
  - Support single-index `POST /1/indexes/:indexName/query` in `silt serve` for legacy/direct Algolia HTTP callers.

---

### Phase 3: Engine & `.silt` Format Extensions (Future)

Features requiring new index sections or binary format additions (`.silt` v1.x / v2):

- [ ] **`geoSearch` widget & spatial filtering**
  - Store `_geoloc` coordinates in columnar Fast Fields (or compact spatial cells).
  - Implement `aroundLatLng`, `aroundRadius`, `aroundPrecision`, `minimumAroundRadius`, `insideBoundingBox`, `insidePolygon`, distance sorting, and `_rankingInfo.geoDistance`.
- [ ] **`advancedSyntax` (phrase search & query exclusions)**
  - Add `-term` exclusion queries in `silt-engine`.
  - Evaluate optional positional postings section for exact `"phrase search"` without penalizing indexes that omit positions.
- [ ] **`relevantSort`**
  - Support `relevancyStrictness` / `appliedRelevancyStrictness` on virtual replica sorted queries.
- [ ] **Language-aware query processing**
  - Configurable `removeStopWords` and `ignorePlurals` per query/locale.

---

### Out of Scope / Non-Goals

Consistent with [`AGENTS.md`](../AGENTS.md) and [`docs/architecture.md`](architecture.md):

- **Write / mutation APIs**: Real-time `saveObjects` / `partialUpdateObjects` / `deleteObjects` or SQLite WAL synchronization (indexes are compiled offline via `silt build` and swapped atomically via `reload`).
- **Long-document snippet optimization**: Full-text extraction over tens of KB per document.
- **ML Recommend APIs**: `relatedProducts`, `frequentlyBoughtTogether`, `trendingItems`, `trendingFacets`, `lookingSimilar`.
- **LLM / dense vector widgets**: `chat`, `answers`, or built-in embedding inference.

---

## Verification Bar for Roadmap Items

Every roadmap item that touches `silt-engine` or the InstantSearch adapter must satisfy:

1. **Differential Oracle Parity**: Brute-force `ReferenceEngine` agreement on hits, scores (`1e-5` tolerance), facet counts, and `facets_stats`.
2. **Tri-Mode Consistency**: Identical behavior across `silt serve` HTTP (`crates/silt-cli/src/instantsearch.rs`), in-browser Wasm (`createSiltWasmSearchClient`), and local SSR (`createSiltLocalSearchClient`).
3. **Quality Gate**: `just check` and `just test-sdks` pass with zero warnings and zero `unsafe` violations.
