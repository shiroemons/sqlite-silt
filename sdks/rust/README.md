# Silt Rust SDK (`silt-rusqlite` & `silt-engine`)

## Install

```bash
# Pure-Rust embedded engine (no SQLite, no C dependency)
cargo add silt-engine

# Optional: offline .silt index builder or SQLite JOIN adapter
cargo add silt-builder
cargo add silt-rusqlite

# Standalone CLI (`silt`)
cargo install silt-cli
```

Rust applications have two ways to embed Silt:

1. **Direct pure-Rust (`silt-engine`) — No SQL, zero SQLite dependency, zero C**:

```rust
use silt_engine::{Index, Query, SiltKey, SortSpec};

// Encrypted `.silt` (default `silt build` output — XChaCha20-Poly1305 + HKDF-SHA256 / Argon2id):
let key = SiltKey::from_key_file("/data/catalog.silt.key")?;
// Or: let key = SiltKey::from_passphrase("my-secret".to_owned())?;
let index = Index::open_with_key("/data/catalog.silt", &key)?;
// For plaintext (`--no-encrypt`) mmap snapshots: `Index::open("/data/catalog.silt")?`

let res = index.search(&Query {
    q: "まぐかっぷ".to_owned(),
    sort: vec![SortSpec::parse("price_yen:asc")?],
    facets: vec!["category".to_owned(), "color".to_owned()],
    highlight: true,
    limit: 20,
    ..Query::default()
})?;
```

2. **Optional: SQLite hybrid live-stock `JOIN` (`silt-rusqlite`)** — loads `libsilt.so` / `libsilt.dylib` into `rusqlite::Connection` when you want live-table SQL `JOIN`s via `silt_hits()`:

```rust
use rusqlite::{Connection, params};
use silt_engine::Query;
use silt_rusqlite::SiltConnectionExt;

let conn = Connection::open("/data/app.sqlite")?;
let silt = conn.load_silt(None)?; // resolves SILT_LIB_PATH / /usr/local/lib/libsilt.so

silt.open("catalog", "/data/catalog.silt")?;
// Encrypted snapshots also support:
//   silt.open_encrypted("catalog", "/data/catalog.silt", &key_hex)?;
//   silt.open_with_passphrase("catalog", "/data/catalog.silt", &passphrase)?;
//   silt.reload_encrypted / silt.reload_with_passphrase

let query = Query {
    q: "まぐかっぷ".to_owned(),
    limit: 50,
    ..Query::default()
};
let res = silt.search("catalog", &query)?;

// If the index has defaults (`[search]` in schema.toml), start from them instead of `Query::default()`:
//   Query { q: "まぐかっぷ".to_owned(), ..silt.default_query("catalog")? }
// Without SQLite, use `index.default_query()`, or `index.query_from_json(json)`.

// Live-stock JOIN via silt_hits()
let q_json = serde_json::to_string(&query)?;
let mut stmt = silt.connection().prepare(
    "SELECT h.rank, i.id, i.title, i.stock
     FROM silt_hits(?1, ?2) AS h
     JOIN items AS i ON i.id = h.doc_id
     WHERE i.stock > 0
     ORDER BY h.rank ASC
     LIMIT 20",
)?;
let rows = stmt.query_map(params!["catalog", q_json], |r| {
    Ok((r.get::<_, i64>(0)?, r.get::<_, i64>(1)?, r.get::<_, String>(2)?, r.get::<_, i64>(3)?))
})?;
```

## Queries From Clients

If your server passes on queries that come from a client, limit them with a search policy:

```rust
use silt_engine::SearchPolicy;

let policy = SearchPolicy::strict_public()
    .with_allowed_attributes(vec!["title".to_owned(), "price_yen".to_owned()]);

// Without SQLite, from the JSON of the client:
let query = index.query_from_json_with_policy(&query_from_client, &policy)?;
let res = index.search_with_policy(&query, &policy)?;

// With `silt-rusqlite`:
let query = Query { q: "まぐかっぷ".to_owned(), ..silt.default_query_with_policy("catalog", &policy)? };
let res = silt.search_with_policy("catalog", &query, &policy)?;
```

`hits_with_policy` and `info_with_policy` take a policy, too. In your own SQL, pass it to `silt_hits` as the third argument. The [configuration guide](../../docs/configuration.md) explains policies.

## Running Tests

```bash
cargo build -p silt-sqlite
cargo nextest run -p silt-rusqlite
```
