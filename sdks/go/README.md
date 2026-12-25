# Silt Go SDK (`github.com/shiroemons/sqlite-silt/sdks/go`)

Zero-dependency `database/sql` adapter for [Silt](../../README.md). Works with any SQLite driver that supports loadable extensions (such as `github.com/mattn/go-sqlite3`).

> **No SQL required**: Standard search, filtering, sorting, facets, stored attributes, highlighting, and hot reloads use typed Go methods (even against `:memory:`). You only write SQL if you opt in to a live-table `JOIN` (`QueryJoin`).

## Quick Start (No SQL Required)

```go
package main

import (
	"context"
	"database/sql"
	"fmt"
	"log"

	sqlite3 "github.com/mattn/go-sqlite3"
	silt "github.com/shiroemons/sqlite-silt/sdks/go"
)

func main() {
	libPath, err := silt.ResolveLibraryPath("") // or "/usr/local/lib/libsilt.so"
	if err != nil {
		log.Fatal(err)
	}

	sql.Register("sqlite3_silt", &sqlite3.SQLiteDriver{
		ConnectHook: func(conn *sqlite3.SQLiteConn) error {
			return conn.LoadExtension(libPath, silt.EntryPoint)
		},
	})

	// Use ":memory:" when you don't need to join against an existing SQLite file.
	db, err := sql.Open("sqlite3_silt", ":memory:")
	if err != nil {
		log.Fatal(err)
	}
	defer db.Close()

	client, err := silt.NewClient(db)
	if err != nil {
		log.Fatal(err)
	}

	ctx := context.Background()
	// Plaintext (`--no-encrypt`), or encrypted `.silt` when `SILT_KEY` / `SILT_PASSPHRASE` is set:
	if _, err := client.Open(ctx, "catalog", "/data/catalog.silt"); err != nil {
		log.Fatal(err)
	}
	// Or explicitly decrypt XChaCha20-Poly1305 `.silt` snapshots:
	//   client.OpenEncrypted(ctx, "catalog", "/data/catalog.silt", os.Getenv("SILT_KEY"))
	//   client.OpenWithPassphrase(ctx, "catalog", "/data/catalog.silt", os.Getenv("SILT_PASSPHRASE"))
	// Hot-reload variants: `Reload`, `ReloadEncrypted`, `ReloadWithPassphrase`.

	res, err := client.Search(ctx, "catalog", silt.Query{
		Q: "まぐかっぷ",
		Filter: map[string]silt.FilterPredicate{
			"category":  silt.FilterInStrings("キッチン・食器"),
			"price_yen": silt.FilterRange(silt.NumericRange{Gte: silt.Float64Ptr(500), Lte: silt.Float64Ptr(5000)}),
		},
		Sort:                 []string{"price_yen:asc"},
		Facets:               []string{"category", "brand", "color"},
		AttributesToRetrieve: []string{"title", "price_yen"},
		Highlight:            true,
		Limit:                20,
	})
	if err != nil {
		log.Fatal(err)
	}
	fmt.Printf("total_hits=%d first=%d\n", res.TotalHits, res.Hits[0].ExternalID)
}
```

`Query` leaves out fields with their zero value, so the defaults of the index (`[search]` in `schema.toml`) apply to them. To replace a default by a zero value, pass the query as JSON to `SearchJSON` or `HitsJSON`:

```go
res, err := client.SearchJSON(ctx, "catalog", `{"q": "まぐかっぷ", "highlight": false}`)
```

## Optional: Live SQLite `JOIN` (e.g. Real-Time Stock)

To filter or enrich hits with live SQLite columns, open your SQLite file (e.g. `"file:/data/app.sqlite?mode=ro"`) and call `QueryJoin`:

```go
rows, err := client.QueryJoin(
	ctx,
	"catalog",
	silt.Query{Q: "まぐかっぷ", Limit: 50},
	`SELECT h.rank, i.id, i.title, i.stock
	 FROM silt_hits(?, ?) AS h
	 JOIN items AS i ON i.id = h.doc_id
	 WHERE i.stock > ? AND i.is_deleted = 0
	 ORDER BY h.rank ASC
	 LIMIT 20`,
	0,
)
if err != nil {
	log.Fatal(err)
}
defer rows.Close()
```

## Queries From Clients

If your server passes on queries that come from a client, limit them with a search policy:

```go
policy := silt.SearchPolicy{
	Preset:            silt.PresetStrictPublic,
	AllowedAttributes: []string{"title", "category", "price_yen"},
	MaxLimit:          silt.IntPtr(24),
}
res, err := client.SearchJSONWithPolicy(ctx, "catalog", queryFromClient, policy)
```

`SearchWithPolicy`, `HitsWithPolicy`, `HitsJSONWithPolicy`, `QueryJoinWithPolicy`, and `InfoWithPolicy` take a policy, too. The SQL of `QueryJoinWithPolicy` has to use `silt_hits(?, ?, ?)`. An empty `SearchPolicy{}` is the default policy, under which every attribute is public. The [configuration guide](../../docs/configuration.md) explains policies.

## Search Log

With `Query.LogRecord`, the response has a `LogRecord` that describes the search for your logger. The [search log guide](../../docs/search-log.md#your-own-backend) shows how to use it.

## Running Tests

```bash
cd sdks/go && go test -v ./...
```
