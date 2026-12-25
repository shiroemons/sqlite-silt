# Silt Node.js / Bun / TypeScript SDK (`@shiroemons/silt`)

Zero-dependency thin adapter for [Silt](../../README.md). Works with:
- **Node.js 22, 24, and 26 built-in `node:sqlite`** (`DatabaseSync` with `{ allowExtension: true }`)
- **Bun built-in `bun:sqlite`** (`Database`)
- **`better-sqlite3`**

> **No SQL required**: Standard search, filtering, sorting, facets, stored attributes, highlighting, and hot reloads are called directly as typed JS/TS methods (even with an `:memory:` SQLite handle). You only write SQL if you opt in to a live-table `JOIN` (below).

## Install

```bash
npm install @shiroemons/silt
```

## Quick Start (No SQL Required)

### Node.js (`node:sqlite`)

```ts
import { DatabaseSync } from "node:sqlite";
import { loadSilt } from "@shiroemons/silt";

// Pass ":memory:" when you don't need to join against an existing SQLite database.
const db = new DatabaseSync(":memory:", { allowExtension: true });
const silt = loadSilt(db); // auto-resolves SILT_LIB_PATH or /usr/local/lib/libsilt.so

// Open plaintext (`--no-encrypt`) or encrypted `.silt` via `SILT_KEY` / `SILT_PASSPHRASE` env var:
silt.open("catalog", "/data/catalog.silt");

// Or explicitly decrypt XChaCha20-Poly1305 `.silt` snapshots (default output of `silt build`):
// Mode A (32-byte key / 64-char hex or Uint8Array, HKDF-SHA256):
// silt.openEncrypted("catalog", "/data/catalog.silt", process.env.SILT_KEY!);
// Mode B (passphrase, Argon2id):
// silt.openWithPassphrase("catalog", "/data/catalog.silt", process.env.SILT_PASSPHRASE!);

const res = silt.search("catalog", {
  q: "まぐかっぷ",
  filter: {
    category: ["キッチン・食器"],
    price_yen: { gte: 500, lte: 5000 },
  },
  sort: ["price_yen:asc"],
  facets: ["category", "brand", "color"],
  attributes_to_retrieve: ["title", "price_yen"],
  highlight: true,
  limit: 20,
});

// Zero-downtime hot reload (also `reloadEncrypted` / `reloadWithPassphrase`)
silt.reload("catalog", "/data/catalog_v2.silt");
```

### Bun (`bun:sqlite`)

On Linux (Docker / Cloud Run / Fly.io), Bun's bundled SQLite supports dynamic extension loading out of the box. On macOS, call `Database.setCustomSQLite` once with Homebrew's `libsqlite3` before opening a database:

```ts
import { Database } from "bun:sqlite";
import { loadSilt } from "@shiroemons/silt";

if (process.platform === "darwin") {
  Database.setCustomSQLite("/opt/homebrew/opt/sqlite/lib/libsqlite3.dylib");
}

const db = new Database(":memory:");
const silt = loadSilt(db);
silt.open("catalog", "/data/catalog.silt");

const res = silt.search("catalog", {
  q: "まぐかっぷ",
  sort: ["price_yen:asc"],
  facets: ["category", "color"],
  highlight: true,
  limit: 20,
});
```

### `better-sqlite3`

```ts
import Database from "better-sqlite3";
import { loadSilt } from "@shiroemons/silt";

const db = new Database(":memory:");
const silt = loadSilt(db);
silt.open("catalog", "/data/catalog.silt");
const res = silt.search("catalog", { q: "mabcook", limit: 10 });
```

## Optional: Live SQLite `JOIN` (e.g. Real-Time Stock)

If you also store frequently changing columns (such as live `stock` or `is_published`) in a SQLite file, open that database instead of `:memory:` and use `queryJoin` to join top-K Silt hits with your live table:

```ts
const db = new DatabaseSync("/data/app.sqlite", { allowExtension: true });
const silt = loadSilt(db);
silt.open("catalog", "/data/catalog.silt");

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
```

## Queries From Clients

If your server passes on queries that come from a client, limit them with a search policy:

```ts
const policy = { preset: "strict-public", allowed_attributes: ["title", "category", "price_yen"] };
const res = silt.searchWithPolicy("catalog", queryFromClient, policy);
```

`hitsWithPolicy`, `queryJoinWithPolicy`, and `infoWithPolicy` take a policy, too. The SQL of `queryJoinWithPolicy` has to use `silt_hits(?, ?, ?)`. The [configuration guide](../../docs/configuration.md) explains policies.

## Search Log

With `log_record: true` in the query, the response has a `log_record` that describes the search for your logger. The [search log guide](../../docs/search-log.md#your-own-backend) shows how to use it.

## Running Tests

```bash
cargo build -p silt-sqlite -p silt-cli
npm --prefix sdks/js test
```
