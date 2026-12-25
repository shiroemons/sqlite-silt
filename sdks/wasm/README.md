# `@shiroemons/silt-wasm`

WebAssembly build and SQLite Wasm integration adapters for **Silt** — works in **browsers** (`@sqlite.org/sqlite-wasm`, `sql.js`, `wa-sqlite`), **Node.js**, **Deno**, **Bun**, and **Cloudflare Workers**.

## Why a Separate Wasm Bridge?

Browser and edge SQLite Wasm distributions cannot `dlopen` native `.so`/`.dylib` loadable extensions.
`@shiroemons/silt-wasm` runs the full Pure-Rust `silt-engine` (FST typo tolerance, Roaring Bitmap facets, Block-Max WAND, merchandising, explain) in WebAssembly and bridges it into any SQLite Wasm database via:

1. **JS-registered SQL scalar functions** (`silt_search`, `silt_hits_json`, `silt_info`, `silt_close`), plus
2. **Standard SQLite JSON1 CTE (`json_each(...)`)** so you can run hybrid live-table `JOIN`s without recompiling SQLite Wasm.

> **Memory Note**: Unlike native `mmap`, WebAssembly loads the `.silt` snapshot into linear memory (`Uint8Array` -> `Vec<u8>`). For browser workloads, aim for snapshots in the **1 MB–50 MB** range (or split catalogs by category/shard).

## Building & Installing the Wasm Package

### 1. Build `sdks/wasm/pkg` from this repository

```bash
# One-time setup: add the wasm32 target and matching wasm-bindgen CLI
rustup target add wasm32-unknown-unknown
cargo install --locked wasm-bindgen-cli --version 0.2.130

# Compile crates/silt-wasm and generate sdks/wasm/pkg/{silt_wasm.js, silt_wasm_bg.wasm, silt_wasm.d.ts}
just build-wasm

# Run the Wasm + SQLite adapter E2E test suite
just test-wasm
```

### 2. Build a `.silt` index snapshot

Wasm reads the exact same portable Little-Endian `.silt` file produced by `silt build`:

```bash
cargo run --release -p silt-cli -- build \
  --config docker/examples/schema.toml \
  --source app.sqlite \
  --out catalog.silt
```

### 3. Install in your JS/TS project

```bash
npm install @shiroemons/silt-wasm
```

> **No SQL or SQLite required**: You can run `@shiroemons/silt-wasm` completely standalone (`silt.search({...})`) in browsers, Node.js, Deno, Bun, and Cloudflare Workers. The SQLite Wasm bridge below is completely optional (only needed for live-table `JOIN`s).

## Quick Start: Standalone (No SQL / No SQLite)

### Browser (loads `.wasm` and `.silt` over HTTP / static assets)

```ts
import { initSiltWasm, SiltWasm } from "@shiroemons/silt-wasm";

// Browser: loads silt_wasm_bg.wasm relative to the package
await initSiltWasm();

const silt = new SiltWasm();
await silt.openUrl("catalog", "/indexes/catalog.silt");
// For XChaCha20-Poly1305 encrypted `.silt` snapshots (decrypted inside Wasm linear memory):
//   await silt.openUrlWithKey("catalog", "/indexes/catalog.silt", keyBytes32);
//   await silt.openUrlWithPassphrase("catalog", "/indexes/catalog.silt", passphrase);

const res = silt.search("catalog", {
  q: "まぐかっぷ",
  filter: { category: ["キッチン・食器"], price_yen: { gte: 500, lte: 5000 } },
  sort: ["price_yen:asc"],
  facets: ["category", "brand", "color"],
  attributes_to_retrieve: ["title", "price_yen"],
  highlight: true,
  limit: 20,
});
console.log(res.hits, res.facets);

// Release Wasm linear memory when done
silt.free();
```

### Node.js / Deno / Bun (loads `.wasm` and `.silt` from disk — no SQLite)

```ts
import fs from "node:fs";
import { initSiltWasm, SiltWasm } from "@shiroemons/silt-wasm";

const wasmBytes = fs.readFileSync("./node_modules/@shiroemons/silt-wasm/pkg/silt_wasm_bg.wasm");
await initSiltWasm(wasmBytes);

const silt = new SiltWasm();
silt.openBytes("catalog", fs.readFileSync("./catalog.silt"));
// Or for encrypted snapshots:
//   silt.openBytesWithKey("catalog", fs.readFileSync("./catalog.silt"), keyBytes32);
//   silt.openBytesWithPassphrase("catalog", fs.readFileSync("./catalog.silt"), passphrase);

const res = silt.search("catalog", {
  q: "まぐかっぷ",
  sort: ["price_yen:asc"],
  facets: ["category", "color"],
  highlight: true,
  limit: 20,
});
console.log(res.hits);
```

## Optional: SQLite Wasm Integration (Live-Table `JOIN`)

### 1. Official `@sqlite.org/sqlite-wasm` (`oo1.DB`)

```ts
import sqlite3InitModule from "@sqlite.org/sqlite-wasm";
import { initSiltWasm, SiltWasm, registerWithSqliteWasm } from "@shiroemons/silt-wasm";

await initSiltWasm();
const sqlite3 = await sqlite3InitModule();
const db = new sqlite3.oo1.DB("/app.sqlite", "r");

const silt = new SiltWasm();
await silt.openUrl("catalog", "/indexes/catalog.silt");
// For XChaCha20-Poly1305 encrypted `.silt` snapshots (decrypted inside Wasm linear memory):
//   await silt.openUrlWithKey("catalog", "/indexes/catalog.silt", keyBytes32);
//   await silt.openUrlWithPassphrase("catalog", "/indexes/catalog.silt", passphrase);

const adapter = registerWithSqliteWasm(db, silt);

// Hybrid live-stock JOIN (no custom SQLite C build required!)
const rows = adapter.queryJoin(
  "catalog",
  { q: "まぐかっぷ", filter: { category_id: [10] }, limit: 50 },
  `SELECT h.rank, i.id, i.title, i.stock, h.score
   FROM silt_hits AS h
   JOIN items AS i ON i.id = h.doc_id
   WHERE i.stock > ? AND i.is_deleted = 0
   ORDER BY h.rank ASC
   LIMIT 20`,
  [0],
);
```

### 2. `sql.js`

```ts
import initSqlJs from "sql.js";
import { initSiltWasm, SiltWasm, registerWithSqlJs } from "@shiroemons/silt-wasm";

await initSiltWasm();
const SQL = await initSqlJs();
const db = new SQL.Database(sqliteBytes);

const silt = new SiltWasm();
silt.openBytes("catalog", siltBytes);

const adapter = registerWithSqlJs(db, silt);
const rows = adapter.queryJoin(
  "catalog",
  { q: "まぐかっぷ", limit: 20 },
  `SELECT h.rank, i.id, i.title
   FROM silt_hits AS h
   JOIN items AS i ON i.id = h.doc_id
   ORDER BY h.rank ASC`,
);
```

### 3. Async SQLite (`wa-sqlite`, `@sqlite.org/sqlite-wasm` Worker1 Promiser, Cloudflare D1)

When your SQLite handle is asynchronous or runs in a separate Web Worker where synchronous JS callbacks cannot be registered, use `searchAndJoinAsync`:

```ts
import { searchAndJoinAsync } from "@shiroemons/silt-wasm";

const rows = await searchAndJoinAsync(
  silt,
  "catalog",
  { q: "まぐかっぷ", limit: 50 },
  `SELECT h.rank, i.id, i.title, i.stock
   FROM silt_hits AS h
   JOIN items AS i ON i.id = h.doc_id
   WHERE i.stock > ?
   ORDER BY h.rank ASC`,
  async (sql, params) => {
    // Pass directly to wa-sqlite, sqlite-wasm worker1 promiser, or Cloudflare D1
    const { results } = await env.DB.prepare(sql).bind(...params).all();
    return results;
  },
  { extraParams: [0] },
);
```

### 4. Cloudflare Workers (Synchronous Static Wasm Import)

```ts
import wasmModule from "@shiroemons/silt-wasm/pkg/silt_wasm_bg.wasm";
import * as pkg from "@shiroemons/silt-wasm/pkg";
import { initSiltWasmSync, SiltWasm } from "@shiroemons/silt-wasm";

initSiltWasmSync(wasmModule, pkg);
const silt = new SiltWasm();
```

## Queries From Clients

If a Worker or another server passes on queries that come from a client, limit them with a search policy:

```ts
const policy = { preset: "strict-public", allowed_attributes: ["title", "category", "price_yen"] };
const res = silt.searchWithPolicy("catalog", queryFromClient, policy);
```

`hitsWithPolicy`, `infoWithPolicy`, `queryJoinWithPolicy` of the SQLite adapters, and `searchAndJoinWithPolicyAsync` take a policy, too. In a browser a policy protects nothing, because users have the whole file. The [configuration guide](../../docs/configuration.md) explains policies.

## Search Log

With `log_record: true` in the query, the response has a `log_record` that describes the search. The search log guide shows how to keep it in a [Cloudflare Worker](../../docs/search-log.md#cloudflare-workers) or send it from a [browser](../../docs/search-log.md#browser).

## API Summary

- `initSiltWasm(moduleOrPath?, options?)` / `initSiltWasmSync(wasmModule, pkg)`
- `SiltWasm`: `openBytes`, `openBytesWithKey`, `openBytesWithPassphrase`, `openUrl`, `openUrlWithKey`, `openUrlWithPassphrase`, `reloadBytes`, `reloadBytesWithKey`, `reloadBytesWithPassphrase`, `reloadUrl`, `reloadUrlWithKey`, `reloadUrlWithPassphrase`, `info`, `verifyPayload`, `close`, `has`, `aliases`, `search`, `hits`, `searchRaw`, `hitsRaw`, `searchWithPolicy`, `hitsWithPolicy`, `infoWithPolicy` (each also with `Raw`), `free`
- `SiltSingleIndex`: `fromBytes`, `fromBytesWithKey`, `fromBytesWithPassphrase`, `fromUrl`, `fromUrlWithKey`, `fromUrlWithPassphrase`, `isEncrypted`, `docCount`, `termCount`, `info`, `verifyPayload`, `search`, `hits`, `searchWithPolicy`, `hitsWithPolicy`, `infoWithPolicy`, `free`
- SQLite Wasm helpers (`@shiroemons/silt-wasm/sqlite`): `registerWithSqliteWasm`, `registerWithSqlJs`, `registerWithSqliteSync`, `searchAndJoinAsync`, `searchAndJoinWithPolicyAsync`, `buildHitsJoinSql`, `SILT_HITS_CTE_SQL`, `SILT_HITS_PARAM_CTE_SQL`
