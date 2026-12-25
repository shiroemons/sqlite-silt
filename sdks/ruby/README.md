# Silt Ruby SDK (`silt-search`)

Thin Ruby adapter for [Silt](../../README.md). Works with the standard `sqlite3` gem as well as Rails / ActiveRecord (`ActiveRecord::Base.connection.raw_connection`).

> **No SQL required**: Standard search, filtering, sorting, facets, stored attributes, highlighting, and hot reloads use Ruby methods (even with `SQLite3::Database.new(":memory:")`). You only write SQL if you opt in to a live-table `JOIN` (`query_join`).

## Install

```bash
gem install silt-search
```

Or in your `Gemfile`:

```ruby
gem "silt-search", "~> 0.4"
```

## Quick Start (No SQL Required)

```ruby
require "sqlite3"
require "silt"

# Pass ":memory:" when you don't need to join against an existing SQLite file.
db = SQLite3::Database.new(":memory:")
db.results_as_hash = true

silt = Silt.load(db) # auto-resolves SILT_LIB_PATH or /usr/local/lib/libsilt.so
# Plaintext (`--no-encrypt`), or encrypted `.silt` when `SILT_KEY` / `SILT_PASSPHRASE` is set:
silt.open("catalog", "/data/catalog.silt")

# Or explicitly decrypt XChaCha20-Poly1305 `.silt` snapshots (default output of `silt build`):
# silt.open_encrypted("catalog", "/data/catalog.silt", ENV.fetch("SILT_KEY"))
# silt.open_with_passphrase("catalog", "/data/catalog.silt", ENV.fetch("SILT_PASSPHRASE"))

res = silt.search(
  "catalog",
  q: "まぐかっぷ",
  filter: { category: ["キッチン・食器"], price_yen: { gte: 500, lte: 5000 } },
  sort: ["price_yen:asc"],
  facets: %w[category brand color],
  attributes_to_retrieve: %w[title price_yen],
  highlight: true,
  limit: 20
)
puts "total_hits=#{res[:total_hits]} first=#{res[:hits].first[:external_id]}"

# Zero-downtime hot reload (also `reload_encrypted` / `reload_with_passphrase`)
silt.reload("catalog", "/data/catalog_v2.silt")
```

## Optional: Live SQLite `JOIN` (e.g. Real-Time Stock)

Open your SQLite file instead of `:memory:` and use `query_join` only when joining against volatile SQLite columns:

```ruby
db = SQLite3::Database.new("/data/app.sqlite", readonly: true)
db.results_as_hash = true
silt = Silt.load(db)
silt.open("catalog", "/data/catalog.silt")

rows = silt.query_join(
  "catalog",
  <<~SQL,
    SELECT h.rank, i.id, i.title, i.stock
    FROM silt_hits(?, ?) AS h
    JOIN items AS i ON i.id = h.doc_id
    WHERE i.stock > ? AND i.is_deleted = 0
    ORDER BY h.rank ASC
    LIMIT 20
  SQL
  params: [0],
  q: "まぐかっぷ",
  limit: 50
)
```

## Queries From Clients

If your server passes on queries that come from a client, limit them with a search policy:

```ruby
policy = { preset: "strict-public", allowed_attributes: %w[title category price_yen] }
res = silt.search_with_policy("catalog", query_from_client, policy)
```

`hits_with_policy`, `query_join_with_policy`, and `info_with_policy` take a policy, too. The SQL of `query_join_with_policy` has to use `silt_hits(?, ?, ?)`. The [configuration guide](../../docs/configuration.md) explains policies.

## Search Log

With `log_record: true` in the query, the response has a `log_record` that describes the search for your logger. The [search log guide](../../docs/search-log.md#your-own-backend) shows how to use it.

## Running Tests

```bash
ruby sdks/ruby/test/test_silt.rb
```
