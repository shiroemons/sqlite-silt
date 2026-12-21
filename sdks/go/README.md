# Silt Go SDK (`github.com/shiroemons/silt/sdks/go`)

Zero-dependency `database/sql` adapter for [Silt](../../README.md). Works with any SQLite driver that supports loadable extensions (such as `github.com/mattn/go-sqlite3`).

## Usage (`mattn/go-sqlite3`)

```go
package main

import (
	"context"
	"database/sql"
	"fmt"
	"log"

	sqlite3 "github.com/mattn/go-sqlite3"
	silt "github.com/shiroemons/silt/sdks/go"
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

	db, err := sql.Open("sqlite3_silt", "file:/data/app.sqlite?mode=ro&immutable=1")
	if err != nil {
		log.Fatal(err)
	}
	defer db.Close()

	client, err := silt.NewClient(db)
	if err != nil {
		log.Fatal(err)
	}

	ctx := context.Background()
	if _, err := client.Open(ctx, "catalog", "/data/catalog.silt"); err != nil {
		log.Fatal(err)
	}

	// Typed JSON search with filters & facets
	res, err := client.Search(ctx, "catalog", silt.Query{
		Q: "まぐかっぷ",
		Filter: map[string]silt.FilterPredicate{
			"category_id": silt.FilterIn(10),
			"price_yen":   silt.FilterRange(silt.NumericRange{Gte: silt.Float64Ptr(500), Lte: silt.Float64Ptr(5000)}),
		},
		Facets: []string{"brand_id", "color_id"},
		Limit:  20,
	})
	if err != nil {
		log.Fatal(err)
	}
	fmt.Printf("total_hits=%d first=%d\n", res.TotalHits, res.Hits[0].ExternalID)

	// Hybrid live-stock JOIN via silt_hits()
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
}
```

## Running Tests

```bash
cd sdks/go && go test -v ./...
```
