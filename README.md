# Silt

Read-only, `mmap`-backed, typo-tolerant search engine and SQLite loadable extension written in Pure Rust.

Designed for **1M–10M short-to-medium documents** (Japanese + ASCII first), **p99 < 15ms**, and **RSS < 128MB** on low-cost VPS or lightweight containers (Docker / Cloud Run / Fly.io), without running a separate search daemon.

## Key Features

- **CQRS / Read-Only Architecture**: Offline CLI builds an immutable `.silt` snapshot; online queries `mmap` it with sub-millisecond startup and lock-free `Arc` hot reloads (`silt_reload`).
- **Typo Tolerance & Prefix Search**: `fst` vocabulary + Damerau-Levenshtein DFA (adjacent swaps = distance 1) with staged thresholds (`1–3: 0`, `4–7: 1`, `8+: 2`) and trailing-token prefix expansion.
- **Fast Filtering & Facets**: Portable Roaring Bitmaps (`and_cardinality`) instead of slow SQL `GROUP BY`, plus numeric Fast Field range filters.
- **BM25F + Block-Max WAND**: 128-doc bitpacked posting blocks with early block pruning.
- **Merchandising Built-In**: Synonyms, custom Fast Field boosts (`log1p` / `linear`), persisted rules (`boost` / `demote` / `exclude`), top-window diversity, query-time affinity, `pin` (`exclude > pin`), and full score `explain`.
- **SQLite Hybrid Queries**: Fetch top-K hits via `silt_hits()` and `JOIN` live SQLite tables for real-time stock, pricing, and visibility. Version-safe SQLite 3.3.7+ C-ABI (`libsilt.so` / `libsilt.dylib`) loads cleanly from Debian 12 (`3.40.1`) through modern SQLite (`3.54+`).
- **WebAssembly & SQLite Wasm**: Compile `silt-wasm` to `wasm32-unknown-unknown` and run the same `.silt` snapshots in browsers (`@sqlite.org/sqlite-wasm`, `sql.js`, `wa-sqlite`), Node.js, Deno, Bun, and Cloudflare Workers via `@shiroemons/silt-wasm`.
- **Container-First & Minimal**: Multi-arch `FROM scratch` GHCR artifact image (`ghcr.io/shiroemons/silt`) containing static musl `/usr/local/bin/silt` and glibc `/usr/local/lib/libsilt.so` ready for `gcr.io/distroless/cc-debian12:nonroot`.

## Quick Start (CLI)

Build an immutable `.silt` snapshot from SQLite (or `.jsonl`), verify its CRC32C checksum, and run a query:

```bash
# 1) Build the standalone CLI and SQLite loadable extension
cargo build --release -p silt-cli
just build-ext

# 2) Compile a SQLite database (or .jsonl file) into an immutable .silt snapshot
silt build --config docker/examples/schema.toml --source app.sqlite --out catalog.silt

# 3) Inspect metadata and verify full payload CRC32C checksum
silt inspect --verify catalog.silt

# 4) Execute a JSON query directly against the snapshot
silt query catalog.silt '{
  "q": "まぐかっぷ",
  "filter": { "category_id": [10], "price_yen": { "gte": 500, "lte": 5000 } },
  "facets": ["brand_id", "color_id"],
  "boost": { "sales_30d": 0.3 },
  "limit": 10,
  "explain": true
}'
```

## Try Runnable Examples

All runnable examples live under [`examples/`](examples/README.md) and share the same 12-item Japanese + English sample catalog:

```bash
just example-cli           # Standalone CLI: build -> inspect --verify -> query
just example-rust-engine   # Pure Rust silt-engine (zero SQLite)
just example-rust-sqlite   # Rust silt-rusqlite hybrid live-stock JOIN
just example-node          # Node.js built-in node:sqlite + libsilt (zero npm install)
just example-bun           # Bun built-in bun:sqlite + libsilt (zero npm install)
just example-wasm-node     # WebAssembly silt-wasm + node:sqlite (no native extension)
just example-wasm-browser  # Interactive browser UI + SQLite Wasm (http://127.0.0.1:4173)
```

## Language SDKs (Thin SQLite Adapters)

Rather than hand-writing `.load` and JSON SQL strings, use the thin adapter SDK for your language under [`sdks/`](sdks/). Each SDK auto-resolves `libsilt.{so,dylib}` (`SILT_LIB_PATH`, `/usr/local/lib`, or local `target/`), provides typed `open` / `search` / `hits` / `reload` / `close` APIs, and supports live SQLite hybrid `JOIN`s.

### JavaScript / TypeScript — Node.js & Bun ([`sdks/js`](sdks/js/README.md))

Zero runtime dependencies — supports **Node.js 22, 24, and 26** built-in `node:sqlite`, `better-sqlite3`, and **Bun (`bun:sqlite`)**:

```ts
import { DatabaseSync } from "node:sqlite";
import { loadSilt } from "@shiroemons/silt";

const db = new DatabaseSync("/data/app.sqlite", { allowExtension: true });
const silt = loadSilt(db); // or { libraryPath: "/usr/local/lib/libsilt.so" }

silt.open("catalog", "/data/catalog.silt");

const res = silt.search("catalog", {
  q: "まぐかっぷ",
  filter: { category_id: [10], price_yen: { gte: 500, lte: 5000 } },
  facets: ["brand_id", "color_id"],
  limit: 20,
});

// Hybrid live-stock JOIN via silt_hits()
const inStock = silt.queryJoin(
  "catalog",
  { q: "まぐかっぷ", limit: 50 },
  `SELECT h.rank, i.id, i.title, i.stock
   FROM silt_hits(?, ?) AS h
   JOIN items AS i ON i.id = h.doc_id
   WHERE i.stock > ? AND i.is_deleted = 0
   ORDER BY h.rank ASC
   LIMIT 20`,
  [0],
);
```

#### Bun (`bun:sqlite`)

`@shiroemons/silt` ([`sdks/js`](sdks/js/README.md)) works directly with Bun's built-in `bun:sqlite`. On Linux (Docker / Cloud Run / Fly.io), extension loading works out of the box; on macOS, point Bun at Homebrew's `libsqlite3` once before opening a database:

```ts
import { Database } from "bun:sqlite";
import { loadSilt } from "@shiroemons/silt";

// Required on macOS only (Apple's system libsqlite3 disables loadExtension); not needed on Linux.
if (process.platform === "darwin") {
  Database.setCustomSQLite("/opt/homebrew/opt/sqlite/lib/libsqlite3.dylib");
}

const db = new Database("/data/app.sqlite", { readonly: true });
const silt = loadSilt(db);
silt.open("catalog", "/data/catalog.silt");

const res = silt.search("catalog", {
  q: "まぐかっぷ",
  filter: { category_id: [10], price_yen: { gte: 500, lte: 5000 } },
  facets: ["brand_id", "color_id"],
  limit: 20,
});
```

### Go ([`sdks/go`](sdks/go/README.md))

Zero-dependency `database/sql` adapter (works with `mattn/go-sqlite3`, etc.):

```go
libPath, _ := silt.ResolveLibraryPath("")
sql.Register("sqlite3_silt", &sqlite3.SQLiteDriver{
	ConnectHook: func(conn *sqlite3.SQLiteConn) error {
		return conn.LoadExtension(libPath, silt.EntryPoint)
	},
})

db, _ := sql.Open("sqlite3_silt", "file:/data/app.sqlite?mode=ro&immutable=1")
client, _ := silt.NewClient(db)
_, _ = client.Open(ctx, "catalog", "/data/catalog.silt")

res, _ := client.Search(ctx, "catalog", silt.Query{
	Q: "まぐかっぷ",
	Filter: map[string]silt.FilterPredicate{
		"category_id": silt.FilterIn(10),
		"price_yen":   silt.FilterRange(silt.NumericRange{Gte: silt.Float64Ptr(500), Lte: silt.Float64Ptr(5000)}),
	},
	Facets: []string{"brand_id"},
	Limit:  20,
})
```

### Ruby ([`sdks/ruby`](sdks/ruby/README.md))

Works with the `sqlite3` gem and Rails / ActiveRecord (`ActiveRecord::Base.connection.raw_connection`):

```ruby
require "sqlite3"
require "silt"

db = SQLite3::Database.new("/data/app.sqlite", readonly: true)
silt = Silt.load(db)
silt.open("catalog", "/data/catalog.silt")

res = silt.search(
  "catalog",
  q: "まぐかっぷ",
  filter: { category_id: [10], price_yen: { gte: 500, lte: 5000 } },
  facets: %w[brand_id color_id],
  limit: 20
)
```

### Rust ([`sdks/rust`](sdks/rust/README.md) or direct `silt-engine`)

Use `silt-engine` directly when you don't need SQLite, or `silt-rusqlite` for live hybrid `JOIN`s:

```rust
// Option A: Pure Rust (zero SQLite, zero C)
use silt_engine::{Index, Query};
let index = Index::open("/data/catalog.silt")?;
let res = index.search(&Query { q: "まぐかっぷ".to_owned(), limit: 20, ..Query::default() })?;

// Option B: SQLite hybrid JOIN via silt-rusqlite
use rusqlite::Connection;
use silt_rusqlite::SiltConnectionExt;
let conn = Connection::open("/data/app.sqlite")?;
let silt = conn.load_silt(None)?;
silt.open("catalog", "/data/catalog.silt")?;
let hits = silt.hits("catalog", &Query { q: "まぐかっぷ".to_owned(), limit: 20, ..Query::default() })?;
```

### WebAssembly & SQLite Wasm ([`sdks/wasm`](sdks/wasm/README.md))

Run the exact same `.silt` snapshot files in **browsers** (`@sqlite.org/sqlite-wasm`, `sql.js`, `wa-sqlite`), **Node.js**, **Deno**, **Bun**, or **Cloudflare Workers** — no native `.so`/`.dylib` extension loader required.

> **Why a JS/Wasm bridge instead of `.load libsilt.so`?**
> Standard SQLite Wasm builds cannot `dlopen` native shared libraries. `@shiroemons/silt-wasm` runs `silt-engine` directly in WebAssembly and registers `silt_search` / `silt_hits_json` / `silt_info` / `silt_close` on your SQLite Wasm handle, then uses SQLite's built-in `json_each(...)` CTE to perform live-table hybrid `JOIN`s without recompiling SQLite.

#### 1. Build the Wasm package and a `.silt` snapshot

```bash
# One-time toolchain setup
rustup target add wasm32-unknown-unknown
cargo install --locked wasm-bindgen-cli --version 0.2.130

# Generates sdks/wasm/pkg/{silt_wasm.js, silt_wasm_bg.wasm, silt_wasm.d.ts}
just build-wasm

# Verify with the bundled Wasm + SQLite E2E test suite
just test-wasm

# Build a .silt snapshot (identical format to native Silt; serve it as a static asset or load from disk)
cargo run --release -p silt-cli -- build \
  --config docker/examples/schema.toml \
  --source app.sqlite \
  --out public/indexes/catalog.silt
```

To use the locally built package from another JS/TS project (before publishing to npm):

```bash
npm install /path/to/silt/sdks/wasm
# or in package.json: "@shiroemons/silt-wasm": "file:../silt/sdks/wasm"
```

#### 2. Browser standalone (no SQLite required)

```ts
import { initSiltWasm, SiltWasm } from "@shiroemons/silt-wasm";

await initSiltWasm(); // loads silt_wasm_bg.wasm relative to the package

const silt = new SiltWasm();
await silt.openUrl("catalog", "/indexes/catalog.silt");

const res = silt.search("catalog", {
  q: "まぐかっぷ",
  filter: { category_id: [10], price_yen: { gte: 500, lte: 5000 } },
  facets: ["brand_id", "color_id"],
  limit: 20,
});
console.log(res.hits, res.facets);

silt.free(); // release Wasm linear memory when done
```

#### 3. Browser + SQLite Wasm (`@sqlite.org/sqlite-wasm` / `sql.js` / `wa-sqlite`)

```ts
import sqlite3InitModule from "@sqlite.org/sqlite-wasm";
import { initSiltWasm, SiltWasm, registerWithSqliteWasm } from "@shiroemons/silt-wasm";

await initSiltWasm();
const silt = new SiltWasm();
await silt.openUrl("catalog", "/indexes/catalog.silt");

const sqlite3 = await sqlite3InitModule();
const db = new sqlite3.oo1.DB("/app.sqlite", "r");
const adapter = registerWithSqliteWasm(db, silt); // for sql.js, use registerWithSqlJs(db, silt)

// Hybrid live-stock JOIN via JS-registered `silt_hits_json()` + SQLite `json_each()`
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

For **async SQLite** (`wa-sqlite`, `@sqlite.org/sqlite-wasm` Worker1 Promiser, Cloudflare D1) where synchronous JS callbacks cannot be registered, use `searchAndJoinAsync` (no custom SQL functions needed).

#### 4. Node.js / Bun / Deno / Cloudflare Workers

```ts
import fs from "node:fs";
import { DatabaseSync } from "node:sqlite";
import { initSiltWasm, SiltWasm, registerWithSqliteSync } from "@shiroemons/silt-wasm";

// Pass raw .wasm bytes explicitly in server/CLI JS runtimes
await initSiltWasm(fs.readFileSync("./node_modules/@shiroemons/silt-wasm/pkg/silt_wasm_bg.wasm"));

const silt = new SiltWasm();
silt.openBytes("catalog", fs.readFileSync("./catalog.silt"));

const db = new DatabaseSync("./app.sqlite"); // allowExtension is NOT needed
const adapter = registerWithSqliteSync(db, silt);
const rows = adapter.queryJoin(
  "catalog",
  { q: "まぐかっぷ", limit: 20 },
  `SELECT h.rank, i.id, i.title FROM silt_hits AS h JOIN items AS i ON i.id = h.doc_id ORDER BY h.rank ASC`,
);
```

> **Memory guideline**: Unlike native `mmap`, Wasm loads the `.silt` file into linear memory (`Uint8Array`). For browser apps, keep snapshots in the **1 MB–50 MB** range (or shard by category) and call `silt.free()` / `silt.close(alias)` when unloading. See [`sdks/wasm/README.md`](sdks/wasm/README.md) for `sql.js`, `wa-sqlite`, and Cloudflare Workers examples.

## Direct SQLite SQL API

You can also load `libsilt.so` / `libsilt.dylib` directly from the `sqlite3` CLI or any SQLite client:

```sql
-- Load the extension (use target/release-ext/libsilt.dylib on macOS)
.load /usr/local/lib/libsilt.so sqlite3_silt_init

-- Open an immutable .silt snapshot under an alias (O(1) mmap)
SELECT silt_open('catalog', '/data/catalog.silt');

-- Full JSON search response (hits, total_hits, facet counts, optional explain)
SELECT silt_search('catalog', '{"q":"まぐかっぷ","facets":["category_id"],"limit":20}');

-- Hybrid live-stock JOIN using the silt_hits table-valued function
SELECT h.rank, i.id, i.title, i.stock, h.score
FROM silt_hits('catalog', '{"q":"まぐかっぷ","limit":50}') AS h
JOIN items AS i ON i.id = h.doc_id
WHERE i.stock > 0 AND i.is_deleted = 0
ORDER BY h.rank ASC
LIMIT 20;

-- Zero-downtime hot reload after swapping in a new snapshot
SELECT silt_reload('catalog', '/data/catalog_v2.silt');

-- Inspect or close
SELECT silt_info('catalog');
SELECT silt_close('catalog');
```

## Docker / Distroless Deployment

Copy `silt` and `libsilt.so` from the multi-arch `FROM scratch` artifact image (`ghcr.io/shiroemons/silt:v0.1`) into a locked-down `gcr.io/distroless/cc-debian12:nonroot` container — see [docker/examples/Dockerfile.distroless](docker/examples/Dockerfile.distroless):

```dockerfile
# syntax=docker/dockerfile:1.10
FROM ghcr.io/shiroemons/silt:v0.1 AS silt

FROM scratch AS index-builder
COPY --from=silt /usr/local/bin/silt /silt
COPY schema.toml app.sqlite /work/
RUN ["/silt", "build", "--config", "/work/schema.toml", "--source", "/work/app.sqlite", "--out", "/work/catalog.silt"]
RUN ["/silt", "inspect", "--verify", "/work/catalog.silt"]

FROM gcr.io/distroless/cc-debian12:nonroot
USER 0:0
WORKDIR /data
WORKDIR /
COPY --from=silt          --chown=0:0 --chmod=0555 /usr/local/lib/libsilt.so /usr/local/lib/libsilt.so
COPY --from=index-builder --chown=0:0 --chmod=0444 /work/app.sqlite          /data/app.sqlite
COPY --from=index-builder --chown=0:0 --chmod=0444 /work/catalog.silt        /data/catalog.silt
COPY                      --chown=0:0 --chmod=0555 ./my-app                  /usr/local/bin/my-app
USER 65532:65532
ENTRYPOINT ["/usr/local/bin/my-app"]
```

## Benchmarks

Measured on Apple Silicon (`--release`, deterministic JA + ASCII synthetic e-commerce catalog ~450–500B/doc, 3 text fields, 4 Roaring facets, 4 numeric Fast Fields, warm OS page cache):

| Metric | 1M Target | 1M Measured | 5M Stretch Target | 5M Measured |
| :--- | :--- | :--- | :--- | :--- |
| `silt build` | <= 30s | **3.80s** | <= 3m (180s) | **19.89s** |
| `.silt` file size (vs raw) | <= 1.5x | **94.8 MB (0.21x)** | <= 1.5x | **473.6 MB (0.21x)** |
| Cold `silt_open` (O(1) `mmap`) | < 10ms | **0.08–0.16ms** | < 20ms | **0.08–0.48ms** |
| Simple + filter + 3 facets (p99) | < 10ms | **4.01ms** | < 20ms | **19.38ms** (p50 18.08ms) |
| Typo dist 1–2 (p99) | < 15ms | **3.49ms** | < 25ms | **10.15ms** (p50 9.04ms) |
| Query-only Peak Memory Footprint | <= 128MB | **7.0 MB** | <= 256MB | **25.5 MB** |

Reproduce locally:

```bash
just bench-1m   # 1,000,000 documents
just bench-5m   # 5,000,000 documents
```

## Development & Verification

```bash
# Full Rust guardrail suite (fmt, clippy -D warnings, nextest, cargo-deny, rustdoc -D warnings)
just check

# Run all language SDK test suites (Node.js, Go, Ruby, Rust)
just test-sdks

# Build WebAssembly package and run SQLite Wasm adapter E2E tests
just build-wasm
just test-wasm

# Build & run locked-down distroless/cc container E2E test (--read-only --cap-drop=ALL --memory=128m)
just test-docker

# Run cargo-fuzz targets (requires Rust nightly + `cargo install cargo-fuzz`)
just fuzz-binary 60
just fuzz-query 60
```

## Workspace Structure

```text
silt/
├── crates/
│   ├── silt-engine/   # Pure Rust search core (zero SQLite dependency, Wasm-ready)
│   ├── silt-builder/  # Offline .silt index builder (rayon parallel)
│   ├── silt-cli/      # Standalone CLI (build / query / inspect / bench)
│   ├── silt-sqlite/   # Thin C-ABI SQLite loadable extension (cdylib)
│   └── silt-wasm/     # WebAssembly (`wasm-bindgen`) bindings
├── sdks/
│   ├── js/            # Node.js / Bun / TypeScript thin SQLite adapter (`@shiroemons/silt`)
│   ├── go/            # Go `database/sql` thin adapter (`mattn/go-sqlite3`, etc.)
│   ├── ruby/          # Ruby `sqlite3` / ActiveRecord thin adapter gem
│   ├── rust/          # Rust `rusqlite` adapter (`silt-rusqlite`) + Cargo examples
│   └── wasm/          # Browser / Edge / SQLite Wasm JS/TS SDK (`@shiroemons/silt-wasm`)
├── examples/          # Runnable CLI, Node, Bun, Go, Ruby, and Wasm (Node + browser) demos
├── fuzz/              # `cargo-fuzz` targets (`silt_binary_open`, `query_json_decode`)
├── docs/              # Architecture, binary format, query spec, milestones
├── docker/            # Distroless Cloud Run / Fly.io example & locked-down E2E harness
└── benchmarks/        # Golden query suite
```

## Documentation

- [`AGENTS.md`](AGENTS.md) — Engineering guardrails & AI coding rules
- [`HANDOFF.md`](HANDOFF.md) — Workspace onboarding & milestone summary
- [`docs/architecture.md`](docs/architecture.md) — System design, Non-Goals, container patterns
- [`docs/format-spec.md`](docs/format-spec.md) — `.silt` binary format v1 specification
- [`docs/query-spec.md`](docs/query-spec.md) — SQL API, JSON query schema, scoring & merchandising
- [`docs/milestones.md`](docs/milestones.md) — M0–M4 milestones & benchmark targets

## License

Dual-licensed under either [MIT](LICENSE-MIT) or [Apache-2.0](LICENSE-APACHE), at your option.
