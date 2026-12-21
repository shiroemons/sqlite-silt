# Silt Node.js / TypeScript SDK (`@shiroemons/silt`)

Zero-dependency thin SQLite adapter for [Silt](../../README.md). Works with both:
- **Node.js 22, 24, and 26 built-in `node:sqlite`** (`DatabaseSync` with `{ allowExtension: true }`)
- **`better-sqlite3`**

## Usage (`node:sqlite`)

```ts
import { DatabaseSync } from "node:sqlite";
import { loadSilt } from "@shiroemons/silt";

const db = new DatabaseSync("/data/app.sqlite", { allowExtension: true });
const silt = loadSilt(db, { libraryPath: "/usr/local/lib/libsilt.so" });

silt.open("catalog", "/data/catalog.silt");

// Full search with typo tolerance, filters, facets, and merchandising
const res = silt.search("catalog", {
  q: "まぐかっぷ",
  filter: { category_id: [10], price_yen: { gte: 500, lte: 5000 } },
  facets: ["brand_id", "color_id"],
  limit: 20,
});

// Hybrid live-stock JOIN via silt_hits()
const inStock = silt.queryJoin<{ id: number; title: string; stock: number; rank: number }>(
  "catalog",
  { q: "まぐかっぷ", limit: 50 },
  `SELECT h.rank, i.id, i.title, i.stock
   FROM silt_hits(?, ?) AS h
   JOIN items AS i ON i.id = h.doc_id
   WHERE i.stock > 0 AND i.is_deleted = 0
   ORDER BY h.rank ASC
   LIMIT 20`,
);

// Zero-downtime hot reload
silt.reload("catalog", "/data/catalog_v2.silt");
```

## Usage (`better-sqlite3`)

```ts
import Database from "better-sqlite3";
import { loadSilt } from "@shiroemons/silt";

const db = new Database("/data/app.sqlite", { readonly: true });
const silt = loadSilt(db);
silt.open("catalog", "/data/catalog.silt");
const res = silt.search("catalog", { q: "mabcook", limit: 10 });
```

## Running Tests

```bash
cargo build -p silt-sqlite -p silt-cli
npm --prefix sdks/node test
```
