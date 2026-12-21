# Silt Ruby SDK (`silt-search`)

Thin Ruby SQLite adapter for [Silt](../../README.md). Works with the standard `sqlite3` gem as well as Rails / ActiveRecord (`ActiveRecord::Base.connection.raw_connection`).

## Usage (`sqlite3` gem)

```ruby
require "sqlite3"
require "silt"

db = SQLite3::Database.new("/data/app.sqlite", readonly: true)
db.results_as_hash = true

silt = Silt.load(db, library_path: "/usr/local/lib/libsilt.so")
silt.open("catalog", "/data/catalog.silt")

# Full JSON search with typo tolerance, filters, facets, and merchandising
res = silt.search(
  "catalog",
  q: "まぐかっぷ",
  filter: { category_id: [10], price_yen: { gte: 500, lte: 5000 } },
  facets: %w[brand_id color_id],
  limit: 20
)
puts "total_hits=#{res[:total_hits]} first=#{res[:hits].first[:external_id]}"

# Hybrid live-stock JOIN via silt_hits()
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

# Zero-downtime hot reload
silt.reload("catalog", "/data/catalog_v2.silt")
```

## Running Tests

```bash
ruby sdks/ruby/test/test_silt.rb
```
