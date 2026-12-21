# `@shiroemons/silt-instantsearch`

Zero-dependency [Algolia InstantSearch](https://github.com/algolia/instantsearch) (`instantsearch.js`, `react-instantsearch`, `vue-instantsearch`) adapter for **Silt**.

Works in three modes using the exact same InstantSearch widgets (`searchBox`, `hits`, `refinementList` with `searchable: true`, `rangeSlider`, `rangeInput`, `numericMenu`, `sortBy`, `stats`, `pagination`, `currentRefinements`, `highlight`):

1. **HTTP Mode (`createSiltHttpSearchClient`)**: Connects to `silt serve` via `POST /1/indexes/*/queries` (single round-trip per disjunctive batch).
2. **In-Browser WebAssembly Mode (`createSiltWasmSearchClient`)**: Connects directly to `@shiroemons/silt-wasm` (`SiltWasm` or `SiltSingleIndex`) — **100% client-side with zero backend server**.
3. **Native Local SSR Mode (`createSiltLocalSearchClient`)**: Connects to `@shiroemons/silt` (`SiltClient`) in Node.js / Bun.

## Quick Example (HTTP Mode with `silt serve`)

```js
import instantsearch from "instantsearch.js";
import { searchBox, hits, refinementList, sortBy, pagination } from "instantsearch.js/es/widgets";
import { createSiltHttpSearchClient } from "@shiroemons/silt-instantsearch";

const searchClient = createSiltHttpSearchClient({
  url: "http://127.0.0.1:7700",
});

const search = instantsearch({
  indexName: "places",
  searchClient,
});

search.addWidgets([
  searchBox({ container: "#searchbox" }),
  refinementList({ container: "#prefecture", attribute: "prefecture", searchable: true }),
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

## Quick Example (100% In-Browser WebAssembly Mode)

```js
import { initSiltWasm, SiltWasm } from "@shiroemons/silt-wasm";
import { createSiltWasmSearchClient } from "@shiroemons/silt-instantsearch";

await initSiltWasm();
const silt = new SiltWasm();
await silt.openUrl("places", "/data/places.silt");

const searchClient = createSiltWasmSearchClient(silt);
// Pass `searchClient` straight into `instantsearch({ indexName: "places", searchClient })`!
```

## Virtual Replica Sorting (`sortBy`)

InstantSearch's `sortBy` widget switches `indexName` to choose sort order. Silt supports virtual replica names formatted as `<alias>:<fast_field>:asc` or `<alias>:<fast_field>:desc` (for example `"places:population:desc"`), translating them directly into Silt `sort: ["population:desc"]` without building duplicate index files.
