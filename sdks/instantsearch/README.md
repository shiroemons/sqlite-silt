# `@shiroemons/silt-instantsearch`

Zero-dependency [Algolia InstantSearch](https://github.com/algolia/instantsearch) (`instantsearch.js`, `react-instantsearch`, `vue-instantsearch`) adapter for **Silt**.

Works in three modes using the exact same InstantSearch widgets:

1. **HTTP Mode (`createSiltHttpSearchClient`)**: Connects to `silt serve` via `POST /1/indexes/*/queries` (single round-trip per disjunctive facet batch).
2. **In-Browser WebAssembly Mode (`createSiltWasmSearchClient`)**: Connects directly to `@shiroemons/silt-wasm` (`SiltWasm` or `SiltSingleIndex`) — **100% client-side with zero backend server**.
3. **Native Local SSR Mode (`createSiltLocalSearchClient`)**: Connects to `@shiroemons/silt` (`SiltClient`) in Node.js / Bun for SSR.

---

## Install

```bash
npm install @shiroemons/silt-instantsearch
```

---

## 1. Quick Example — InstantSearch.js + `silt serve` (HTTP)

First build and serve any CSV, TSV, Excel, JSON, JSONL, or SQLite dataset with `--store`:

```bash
# `silt build` encrypts by default (writes `places.silt.key`)
silt build --source places.tsv --store --out places.silt
silt serve places.silt --key-file places.silt.key --alias places --port 7700 --api-key "$SILT_API_KEY" --strict-public --allow-empty-query
```

`--strict-public` alone refuses the empty query that InstantSearch sends to fill its first page, so `--allow-empty-query` is needed, too.

Then connect InstantSearch.js:

```js
import instantsearch from "instantsearch.js";
import {
  searchBox,
  hits,
  hierarchicalMenu,
  breadcrumb,
  refinementList,
  rangeInput,
  sortBy,
  pagination,
} from "instantsearch.js/es/widgets";
import { createSiltHttpSearchClient } from "@shiroemons/silt-instantsearch";

const searchClient = createSiltHttpSearchClient({
  url: "http://127.0.0.1:7700",
  apiKey: process.env.SILT_API_KEY, // optional; sent as `x-algolia-api-key`
});

const search = instantsearch({
  indexName: "places",
  searchClient,
});

search.addWidgets([
  searchBox({ container: "#searchbox" }),
  hierarchicalMenu({
    container: "#area-tree",
    attributes: ["area.lvl0", "area.lvl1", "area.lvl2"],
    separator: " > ",
    showMore: true,
  }),
  breadcrumb({
    container: "#breadcrumb",
    attributes: ["area.lvl0", "area.lvl1", "area.lvl2"],
  }),
  refinementList({ container: "#prefecture", attribute: "prefecture", searchable: true }),
  rangeInput({ container: "#elevation", attribute: "elevation_m" }),
  sortBy({
    container: "#sort-by",
    items: [
      { label: "Relevance", value: "places" },
      { label: "Population (High to Low)", value: "places:population:desc" },
      { label: "Elevation (High to Low)", value: "places:elevation_m:desc" },
    ],
  }),
  hits({ container: "#hits" }),
  pagination({ container: "#pagination" }),
]);

search.start();
```

---

## 2. React InstantSearch (`react-instantsearch`)

```jsx
import {
  InstantSearch,
  SearchBox,
  HierarchicalMenu,
  Breadcrumb,
  Hits,
  RefinementList,
  Pagination,
} from "react-instantsearch";
import { createSiltHttpSearchClient } from "@shiroemons/silt-instantsearch";

const searchClient = createSiltHttpSearchClient({ url: "http://127.0.0.1:7700" });

export function App() {
  return (
    <InstantSearch indexName="places" searchClient={searchClient}>
      <SearchBox />
      <Breadcrumb attributes={["area.lvl0", "area.lvl1", "area.lvl2"]} />
      <HierarchicalMenu attributes={["area.lvl0", "area.lvl1", "area.lvl2"]} showMore />
      <RefinementList attribute="prefecture" searchable />
      <Hits />
      <Pagination />
    </InstantSearch>
  );
}
```

---

## 3. 100% In-Browser WebAssembly Mode (Zero Server)

```js
import { initSiltWasm, SiltWasm } from "@shiroemons/silt-wasm";
import { createSiltWasmSearchClient } from "@shiroemons/silt-instantsearch";

await initSiltWasm();
const silt = new SiltWasm();
await silt.openUrl("places", "/data/places.silt");
// Encrypted `.silt` snapshots are also supported via `openUrlWithKey` / `openUrlWithPassphrase`.

const searchClient = createSiltWasmSearchClient(silt);
// Pass `searchClient` straight into `instantsearch({ indexName: "places", searchClient })`!
```

---

## 4. Node.js / Bun SSR Mode (`createSiltLocalSearchClient`)

```js
import { DatabaseSync } from "node:sqlite";
import { loadSilt } from "@shiroemons/silt";
import { createSiltLocalSearchClient } from "@shiroemons/silt-instantsearch";

const db = new DatabaseSync(":memory:", { allowExtension: true });
const silt = loadSilt(db);
silt.open("places", "./places.silt");

const searchClient = createSiltLocalSearchClient(silt, { aliases: ["places"] });
```

---

## 5. Indexing Data for `HierarchicalMenu` & `Breadcrumb`

Silt supports three ways to build hierarchical facets (`<name>.lvl0`, `<name>.lvl1`, ...) in `.silt` snapshots:

1. **Compose from ordered columns in `schema.toml`** (SQLite, CSV, TSV, Excel, JSON, JSONL):
   ```toml
   [[fields.hierarchical]]
   name = "area"
   columns = ["region", "prefecture", "category"]
   separator = " > "
   ```
2. **Split a delimited path column (or JSON array of paths)**:
   ```toml
   [[fields.hierarchical]]
   name = "categories"
   source = "category_path"      # e.g. "家電 / キッチン / マグカップ" or ["家電 / キッチン", "ギフト / 食器"]
   source_separator = "/"
   separator = " > "
   max_depth = 3
   ```
3. **Import Algolia-formatted nested JSONL directly** (`{"categories": {"lvl0": "...", "lvl1": "..."}}`):
   `silt init` and `silt build` automatically detect nested `lvl0`/`lvl1`/`lvl2` objects and flat `*.lvl0`/`*.lvl1` columns.

For custom UIs outside InstantSearch, this package also exports zero-dependency helpers:

```js
import {
  getHierarchicalFacets,
  buildHierarchicalTree,
  getHierarchicalBreadcrumb,
} from "@shiroemons/silt-instantsearch";

const defs = getHierarchicalFacets(silt.info("places"));
const tree = buildHierarchicalTree(result.facets, {
  attributes: defs[0].attributes,
  separator: defs[0].separator,
  currentPath: "関東 > 東京都",
});
const crumbs = getHierarchicalBreadcrumb("関東 > 東京都 > 施設・駅・寺社");
```

---

## Supported InstantSearch Widgets & Silt Mapping

| InstantSearch Widget / Feature | Algolia Parameter | Silt Mapping |
| :--- | :--- | :--- |
| `searchBox` | `query` | `q` (NFKC + kana folding + staged typo tolerance + prefix + multi-term `AND` + `removeWordsIfNoResults` + `optionalWords`) |
| `configure` (matching & language) | `restrictSearchableAttributes`, `typoTolerance` (`true`/`false`/`"min"`/`"strict"`), `minWordSizefor1Typo`/`2Typos`, `disableTypoToleranceOnAttributes`, `queryType`, `enableSynonyms`, `advancedSyntax` (`"exact phrase"`, `-term`, `-"phrase"`), `removeStopWords`, `ignorePlurals`, `queryLanguages` | Direct `silt-engine` matching controls, optional `Positions` section (`silt build --positions`) with v1 fallback, and EN/JA stop-word / plural / orthographic expansion |
| `hierarchicalMenu` / `breadcrumb` | Multi-level `facets` (`*.lvl0`, `*.lvl1`, ...), `facetFilters`, `hitsPerPage: 0`, `rootPath`, `showParentLevel`, `showMore` | `[[fields.hierarchical]]` Roaring Bitmap string facets + `IndexInfo.hierarchical_facets` metadata |
| `refinementList` / `menu` / `toggleRefinement` | `facets`, nested `AND`/`OR`/`-NOT` `facetFilters`, `tagFilters`, `filters` boolean AST, `optionalFilters` / `sumOrFiltersScores`, `sortFacetValuesBy` (`count`/`alpha`) | Roaring Bitmap `facets`, `filter_expr` / `filters` AST, soft-boost `optional_filters` |
| `refinementList({ searchable: true })` | `searchForFacetValues` (`facetQuery`) & v5 `type: "facet"` batch | Full-bucket kana-folded substring match before `maxFacetHits` truncation |
| `rangeSlider` / `rangeInput` / `numericMenu` | `numericFilters` (`>=`, `<=`, `>`, `<`, `=`, `!=`, `min to max`, nested `OR`), query-scoped `facets_stats` | Fast Field `NumericRange` / `FilterExpr` + dynamic `facets_stats` (`min`/`max`/`avg`/`sum`) |
| `ratingMenu` / `dynamicWidgets` | `ratingFacets`, `renderingContent.facetOrdering` | Cumulative `>= N` `rating_facets` + persisted `[rendering_content.facetOrdering]` |
| `geoSearch` | `aroundLatLng`, `aroundRadius` (meters / `"all"`), `aroundPrecision`, `minimumAroundRadius`, `insideBoundingBox`, `insidePolygon`, `<alias>:_geo:asc\|desc`, `_rankingInfo.geoDistance` / `matchedGeoLocation` | Columnar `__geo_lat` / `__geo_lng` `F64` Fast Fields (`[fields.geo]` in `schema.toml`) |
| `sortBy` / `relevantSort` | Virtual replica `indexName` (`"<alias>:<field>:asc\|desc"`), `relevancyStrictness` / `appliedRelevancyStrictness` | Explicit `sort` + relevance-threshold pruning (no duplicate index files needed) |
| `hits` + `Highlight` + `Snippet` | `attributesToRetrieve` (`-field` exclusions), `attributesToHighlight`, `attributesToSnippet` (`field:N`), `snippetEllipsisText`, `distinct` / `attributeForDistinct` | `StoredDocs` (`hit.fields`, `_highlightResult`, `_snippetResult`, attribute deduplication) |
| `queryRuleCustomData` / `queryRuleContext` / diagnostics | `ruleContexts`, `enableRules`, `userData`, `appliedRules`, `getRankingInfo` (`_rankingInfo`), `clickAnalytics` (`queryID`) | Persisted `[[rules]]` evaluation, per-hit ranking diagnostics, CSPRNG `queryID` |
| `pagination` / `infiniteHits` / `hitsPerPage` / `stats` | `page`, `hitsPerPage`, policy-capped `nbPages`, `offset` + `length`, `nbHits`, `processingTimeMS` | `offset`, `limit`, `candidate_limit`, `total_hits`, `SearchPolicy::max_total_window` |

### Defaults

Requests leave out most parameters. Set your own defaults in `[search]` of `schema.toml`, for example `limit = 24` for `hitsPerPage`. They apply in all three modes. The [query specification](../../docs/query-spec.md#defaults-of-the-index-search) lists the keys. Without them, a request gets 20 hits per page, 20 values per facet, only hits that have all words, and all stored attributes with highlights.

### HTML in Highlights

Highlights and snippets come HTML-escaped, so you can insert them into a page as they are. InstantSearch widgets escape them on their own by default (`escapeHTML`), and ask for that with the tags `__ais-highlight__` and `__/ais-highlight__`. Only for these two tags, the values are plain text. Escape them if you send these tags yourself. A policy that refuses custom tags, such as `--strict-public`, still allows these two.

### Limits for the Requests of Clients

`silt serve` limits requests with its options, such as `--strict-public`. If your own server answers InstantSearch with one of the other two clients, pass a `policy` instead. It refuses the same requests, and answers all others in the same way:

```js
const searchClient = createSiltLocalSearchClient(silt, {
  aliases: ["places"],
  policy: {
    preset: "strict-public",
    allow_empty_query: true,
    allowed_attributes: ["name", "prefecture", "area", "population"],
  },
});
```

InstantSearch sends an empty query to fill its first page, so `allow_empty_query` is needed. A policy protects an index only on a server: in a browser, users have the whole file. The [configuration guide](../../docs/configuration.md) explains policies.

### Search Log & Click Analytics

With `silt serve --search-log`, the server logs searches and events itself. Send the events of InstantSearch there:

```js
const search = instantsearch({
  indexName: "places",
  searchClient,
  insights: {
    insightsInitParams: {
      appId: "silt", // any text
      apiKey: "<the search API key, or any text if the server has none>",
      host: "https://search.example.com", // without it, the events go to Algolia
    },
  },
});
```

If the page has another origin than the server, start it with `--cors-origin`.

In browsers, the client also sends a random `userToken` with searches that have none, such as without `insights`. Only with it can the log tell that `m`, `mu`, and `mug` were one search. The token is not stored, and changes with every page load. `userToken: false` switches it off, and `userToken: "<ID>"` sets one of your own, which must not be the ID of an account. On a server, there is no token by default, because one client searches for many users.

The other two clients pass a record of every search to `onSearch`, with the same keys as a line in the log of the server. `parseInsightsEvents` does the same for events. What happens with the records is up to you, because this package sends nothing anywhere:

```js
import { createSiltWasmSearchClient, parseInsightsEvents } from "@shiroemons/silt-instantsearch";

// Search on a server, such as in a Cloudflare Worker:
const searchClient = createSiltWasmSearchClient(silt, {
  onSearch: (record) => console.log(record), // JSON.stringify(record) in Node.js
});

// `POST /1/events` of the same server:
async function handleEvents(request) {
  try {
    for (const record of parseInsightsEvents(await request.json(), silt.aliases())) {
      console.log(record);
    }
    return Response.json({ status: 200, message: "OK" });
  } catch (err) {
    return Response.json({ status: 422, message: err.message }, { status: 422 });
  }
}
```

If the search runs in the browser, there is no such server. `onEvent` then gets the events:

```js
insights: {
  insightsClient: null, // does not load `search-insights`
  onEvent({ eventType, payload }) {
    if (eventType === "view") return;
    const events = [{ eventType, ...payload }];
    for (const record of parseInsightsEvents({ events }, silt.aliases())) keep(record);
  },
},
```

The [search log guide](../../docs/search-log.md) shows where to keep the records, and [another one](../../docs/search-log-cloudflare.md) has complete Workers for Cloudflare. Searches have a `query_id` only with `clickAnalytics`, which `insights` switches on. Searches with `analytics: false` have no record. InstantSearch sets it for the additional searches with which it counts facet values.

---

## Live Demo & Tests

- **Runnable Open-Data Demo**: See [`examples/open-data/README.md`](../../examples/open-data/README.md) (`just example-open-data` / `just example-open-data-full`).
- **Run Adapter E2E Tests**: `node --test sdks/instantsearch/test/instantsearch.test.mjs` (also included in `just test-sdks`).
