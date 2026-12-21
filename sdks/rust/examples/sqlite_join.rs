//! Runnable Rust `silt-rusqlite` example demonstrating hybrid live-stock SQL `JOIN`s.
//!
//! Builds a SQLite database and `.silt` snapshot from `examples/data/catalog.jsonl`, loads
//! `libsilt.{dylib,so}` into `rusqlite::Connection`, and executes `silt_hits()` joined with
//! live `items.stock`.
//!
//! Run:
//! ```bash
//! cargo build -p silt-sqlite
//! cargo run -p silt-rusqlite --example sqlite_join
//! ```

#![forbid(unsafe_code)]

use std::io::{self, Write};
use std::path::PathBuf;

use rusqlite::{Connection, params};
use silt_builder::{SchemaConfig, build_from_sqlite};
use silt_engine::Query;
use silt_rusqlite::SiltConnectionExt;

fn seed_items_table(
    conn: &Connection,
    jsonl_path: &std::path::Path,
) -> Result<(), Box<dyn std::error::Error>> {
    conn.execute_batch(
        "CREATE TABLE items (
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
        );",
    )?;

    let raw = std::fs::read_to_string(jsonl_path)?;
    for line in raw.lines().filter(|l| !l.trim().is_empty()) {
        let item: serde_json::Value = serde_json::from_str(line)?;
        conn.execute(
            "INSERT INTO items VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, ?9, ?10)",
            params![
                item.get("id")
                    .and_then(serde_json::Value::as_i64)
                    .unwrap_or(0),
                item.get("title")
                    .and_then(serde_json::Value::as_str)
                    .unwrap_or(""),
                item.get("brand_name")
                    .and_then(serde_json::Value::as_str)
                    .unwrap_or(""),
                item.get("description")
                    .and_then(serde_json::Value::as_str)
                    .unwrap_or(""),
                item.get("category_id")
                    .and_then(serde_json::Value::as_i64)
                    .unwrap_or(0),
                item.get("brand_id")
                    .and_then(serde_json::Value::as_i64)
                    .unwrap_or(0),
                item.get("price_yen")
                    .and_then(serde_json::Value::as_i64)
                    .unwrap_or(0),
                item.get("sales_30d")
                    .and_then(serde_json::Value::as_f64)
                    .unwrap_or(0.0),
                item.get("stock")
                    .and_then(serde_json::Value::as_i64)
                    .unwrap_or(0),
                item.get("is_deleted")
                    .and_then(serde_json::Value::as_i64)
                    .unwrap_or(0),
            ],
        )?;
    }
    Ok(())
}

fn main() -> Result<(), Box<dyn std::error::Error>> {
    let manifest_dir = PathBuf::from(env!("CARGO_MANIFEST_DIR"));
    let repo_root = manifest_dir
        .parent()
        .and_then(|p| p.parent())
        .ok_or("could not resolve repository root")?;

    let schema_path = repo_root.join("docker/examples/schema.toml");
    let jsonl_path = repo_root.join("examples/data/catalog.jsonl");

    let db_path = std::env::temp_dir().join("silt_example_rusqlite.sqlite");
    let index_path = std::env::temp_dir().join("silt_example_rusqlite.silt");
    let _ = std::fs::remove_file(&db_path);
    let _ = std::fs::remove_file(&index_path);

    let conn = Connection::open(&db_path)?;
    seed_items_table(&conn, &jsonl_path)?;

    let config = SchemaConfig::from_toml_file(&schema_path)?;
    build_from_sqlite(&config, &db_path, &index_path)?;

    let silt = conn.load_silt(None)?;
    let opened = silt.open("catalog", index_path.to_string_lossy().as_ref())?;

    let mut out = io::stdout().lock();
    writeln!(
        out,
        "Loaded libsilt v{} | docs={} terms={}",
        opened.extension_version, opened.doc_count, opened.term_count
    )?;

    let query = Query {
        q: "まぐかっぷ".to_owned(),
        limit: 20,
        ..Query::default()
    };
    let q_json = serde_json::to_string(&query)?;

    writeln!(
        out,
        "\n=== Hybrid live-stock JOIN via silt_hits() (stock > 0) ==="
    )?;
    let mut stmt = silt.connection().prepare(
        "SELECT h.rank, i.id, i.title, i.brand_name, i.price_yen, i.stock, h.score
         FROM silt_hits(?1, ?2) AS h
         JOIN items AS i ON i.id = h.doc_id
         WHERE i.stock > 0 AND i.is_deleted = 0
         ORDER BY h.rank ASC",
    )?;

    let rows = stmt.query_map(params!["catalog", q_json], |r| {
        Ok((
            r.get::<_, i64>(0)?,
            r.get::<_, i64>(1)?,
            r.get::<_, String>(2)?,
            r.get::<_, String>(3)?,
            r.get::<_, i64>(4)?,
            r.get::<_, i64>(5)?,
            r.get::<_, f64>(6)?,
        ))
    })?;

    for row in rows {
        let (rank, id, title, brand, price, stock, score) = row?;
        writeln!(
            out,
            "  #{rank} [id={id}] {title} ({brand}) ¥{price} | stock={stock} | score={score:.4}"
        )?;
    }

    silt.close("catalog")?;
    drop(stmt);
    drop(conn);
    let _ = std::fs::remove_file(&db_path);
    let _ = std::fs::remove_file(&index_path);
    Ok(())
}
