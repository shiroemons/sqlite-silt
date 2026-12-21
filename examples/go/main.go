// Runnable Go (`database/sql` + `mattn/go-sqlite3`) + native Silt SQLite extension example.
//
// Run:
//
//	cargo build -p silt-sqlite -p silt-cli
//	cd examples/go && go mod tidy && go run .
package main

import (
	"bufio"
	"context"
	"database/sql"
	"encoding/json"
	"fmt"
	"log"
	"os"
	"os/exec"
	"path/filepath"

	sqlite3 "github.com/mattn/go-sqlite3"
	silt "github.com/shiroemons/sqlite-silt/sdks/go"
)

type sampleItem struct {
	ID          int64   `json:"id"`
	Title       string  `json:"title"`
	BrandName   string  `json:"brand_name"`
	Description string  `json:"description"`
	CategoryID  int64   `json:"category_id"`
	BrandID     int64   `json:"brand_id"`
	PriceYen    int64   `json:"price_yen"`
	Sales30d    float64 `json:"sales_30d"`
	Stock       int64   `json:"stock"`
	IsDeleted   int64   `json:"is_deleted"`
}

func findSiltCLI(repoRoot string) (string, error) {
	for _, profile := range []string{"release", "debug"} {
		candidate := filepath.Join(repoRoot, "target", profile, "silt")
		if _, err := os.Stat(candidate); err == nil {
			return candidate, nil
		}
	}
	return "", fmt.Errorf("silt CLI not found; run `cargo build -p silt-cli -p silt-sqlite` first")
}

func loadSampleItems(jsonlPath string) ([]sampleItem, error) {
	f, err := os.Open(jsonlPath)
	if err != nil {
		return nil, err
	}
	defer f.Close()

	var items []sampleItem
	sc := bufio.NewScanner(f)
	for sc.Scan() {
		line := sc.Bytes()
		if len(line) == 0 {
			continue
		}
		var item sampleItem
		if err := json.Unmarshal(line, &item); err != nil {
			return nil, err
		}
		items = append(items, item)
	}
	return items, sc.Err()
}

func main() {
	repoRoot, err := filepath.Abs(filepath.Join("..", ".."))
	if err != nil {
		log.Fatal(err)
	}

	siltBin, err := findSiltCLI(repoRoot)
	if err != nil {
		log.Fatal(err)
	}

	libPath, err := silt.ResolveLibraryPath("")
	if err != nil {
		log.Fatal(err)
	}

	tmpDir, err := os.MkdirTemp("", "silt-go-example-*")
	if err != nil {
		log.Fatal(err)
	}
	defer os.RemoveAll(tmpDir)

	dbPath := filepath.Join(tmpDir, "app.sqlite")
	indexPath := filepath.Join(tmpDir, "catalog.silt")
	schemaPath := filepath.Join(repoRoot, "docker", "examples", "schema.toml")
	jsonlPath := filepath.Join(repoRoot, "examples", "data", "catalog.jsonl")

	items, err := loadSampleItems(jsonlPath)
	if err != nil {
		log.Fatal(err)
	}

	sql.Register("sqlite3_silt_example", &sqlite3.SQLiteDriver{
		ConnectHook: func(conn *sqlite3.SQLiteConn) error {
			return conn.LoadExtension(libPath, silt.EntryPoint)
		},
	})

	db, err := sql.Open("sqlite3_silt_example", dbPath)
	if err != nil {
		log.Fatal(err)
	}
	defer db.Close()

	_, err = db.Exec(`
		CREATE TABLE items (
			id INTEGER PRIMARY KEY,
			title TEXT NOT NULL,
			brand_name TEXT NOT NULL,
			description TEXT NOT NULL,
			category_id INTEGER NOT NULL,
			brand_id INTEGER NOT NULL,
			price_yen INTEGER NOT NULL,
			sales_30d REAL NOT NULL,
			stock INTEGER NOT NULL,
			is_deleted INTEGER NOT NULL DEFAULT 0
		);
	`)
	if err != nil {
		log.Fatal(err)
	}

	stmt, err := db.Prepare(`
		INSERT INTO items (
			id, title, brand_name, description,
			category_id, brand_id, price_yen, sales_30d, stock, is_deleted
		) VALUES (?, ?, ?, ?, ?, ?, ?, ?, ?, ?)
	`)
	if err != nil {
		log.Fatal(err)
	}
	for _, it := range items {
		if _, err := stmt.Exec(
			it.ID, it.Title, it.BrandName, it.Description,
			it.CategoryID, it.BrandID, it.PriceYen, it.Sales30d, it.Stock, it.IsDeleted,
		); err != nil {
			log.Fatal(err)
		}
	}
	_ = stmt.Close()

	cmd := exec.Command(siltBin, "build", "--no-encrypt", "--config", schemaPath, "--source", dbPath, "--out", indexPath)
	cmd.Stdout = os.Stdout
	cmd.Stderr = os.Stderr
	if err := cmd.Run(); err != nil {
		log.Fatalf("silt build failed: %v", err)
	}

	client, err := silt.NewClient(db)
	if err != nil {
		log.Fatal(err)
	}

	ctx := context.Background()
	opened, err := client.Open(ctx, "catalog", indexPath)
	if err != nil {
		log.Fatal(err)
	}
	fmt.Printf("Opened native libsilt v%s | docs=%d terms=%d\n", opened.ExtensionVersion, opened.DocCount, opened.TermCount)

	res, err := client.Search(ctx, "catalog", silt.Query{
		Q:      "まぐかっぷ",
		Facets: []string{"category_id"},
		Limit:  10,
	})
	if err != nil {
		log.Fatal(err)
	}
	fmt.Printf("\n=== 1. Japanese kana folding + facets: total_hits=%d ===\n", res.TotalHits)
	for _, h := range res.Hits {
		fmt.Printf("  doc_id=%d score=%.4f\n", h.ExternalID, h.Score)
	}

	rows, err := client.QueryJoin(
		ctx,
		"catalog",
		silt.Query{Q: "まぐかっぷ", Limit: 20},
		`SELECT h.rank, i.id, i.title, i.brand_name, i.price_yen, i.stock, h.score
		 FROM silt_hits(?, ?) AS h
		 JOIN items AS i ON i.id = h.doc_id
		 WHERE i.stock > ? AND i.is_deleted = 0
		 ORDER BY h.rank ASC`,
		0,
	)
	if err != nil {
		log.Fatal(err)
	}
	defer rows.Close()

	fmt.Println("\n=== 2. Hybrid live-stock JOIN (stock > 0) ===")
	for rows.Next() {
		var rank, id, price, stock int64
		var title, brand string
		var score float64
		if err := rows.Scan(&rank, &id, &title, &brand, &price, &stock, &score); err != nil {
			log.Fatal(err)
		}
		fmt.Printf("  #%d [id=%d] %s (%s) ¥%d | stock=%d | score=%.4f\n", rank, id, title, brand, price, stock, score)
	}

	_, _ = client.Close(ctx, "catalog")
}
