# `@shiroemons/silt-instantsearch`

Zero-dependency [Algolia InstantSearch](https://github.com/algolia/instantsearch) (`instantsearch.js`, `react-instantsearch`, `vue-instantsearch`) adapter for **Silt**.

Works in three modes using the exact same InstantSearch widgets:

1. **HTTP Mode (`createSiltHttpSearchClient`)**: Connects to `silt serve` via `POST /1/indexes/*/queries` (single round-trip per disjunctive facet batch).
2. **In-Browser WebAssembly Mode (`createSiltWasmSearchClient`)**: Connects directly to `@shiroemons/silt-wasm` (`SiltWasm` or `SiltSingleIndex`) — **100% client-side with zero backend server**.
3. **Native Local SSR Mode (`createSiltLocalSearchClient`)**: Connects to `@shiroemons/silt` (`SiltClient`) in Node.js / Bun for SSR.

---

## Install Status

> **Note (`v0.2.0`)**: Not yet published to npm. Install from a local clone or import `src/index.mjs` directly (zero runtime dependencies):
>
> ```bash
> npm install /path/to/sqlite-silt/sdks/instantsearch
> ```

---

## 1. Quick Example — InstantSearch.js + `silt serve` (HTTP)

First build and serve any CSV, TSV, Excel, JSONL, or SQLite dataset with `--store`:

```bash
# `silt build` encrypts by default (writes `places.silt.key`)
silt build --source places.tsv --store --out places.silt
silt serve places.silt --key-file places.silt.key --alias places --port 7700 --api-key "$SILT_API_KEY" --strict-public
```

Then connect InstantSearch.js:

```js
import instantsearch from "instantsearch.js";
import {
  searchBox,
  hits,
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
import { InstantSearch, SearchBox, Hits, RefinementList, Pagination } from "react-instantsearch";
import { createSiltHttpSearchClient } from "@shiroemons/silt-instantsearch";

const searchClient = createSiltHttpSearchClient({ url: "http://127.0.0.1:7700" });

export function App() {
  return (
    <InstantSearch indexName="places" searchClient={searchClient}>
      <SearchBox />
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

## Supported InstantSearch Widgets & Silt Mapping

| InstantSearch Widget / Feature | Algolia Parameter | Silt Mapping |
| :--- | :--- | :--- |
| `searchBox` | `query` | `q` (NFKC + kana folding + typo tolerance + prefix) |
| `refinementList` / `menu` | `facets`, `facetFilters` (including disjunctive batches) | Roaring Bitmap `facets` & `filter` (`string` / `integer` / arrays) |
| `refinementList({ searchable: true })` | `searchForFacetValues` (`facetQuery`) | `POST /1/indexes/:index/facets/:facet/query` (kana-folded substring match) |
| `rangeSlider` / `rangeInput` / `numericMenu` | `numericFilters`, `facets_stats` | Fast Field `NumericRange` (`gte`/`gt`/`lte`/`lt`) + `fast_field_bounds()` |
| `sortBy` | Virtual replica `indexName` (`"<alias>:<field>:asc\|desc"`) | Explicit `sort: ["<field>:asc\|desc"]` (no duplicate index files needed) |
| `hits` + `Highlight` | `attributesToRetrieve`, `highlightPreTag` / `highlightPostTag` | `StoredDocs` (`hit.fields` + `hit._highlightResult`) |
| `pagination` / `hitsPerPage` / `stats` | `page`, `hitsPerPage`, `nbHits`, `processingTimeMS` | `offset`, `limit`, `total_hits`, elapsed timing |

---

## Live Demo & Tests

- **Runnable Open-Data Demo**: See [`examples/open-data/README.md`](../../examples/open-data/README.md) (`just example-open-data` / `just example-open-data-full`).
- **Run Adapter E2E Tests**: `node --test sdks/instantsearch/test/instantsearch.test.mjs` (also included in `just test-sdks`).
