//! Pure-Rust `silt-engine` example (zero SQLite, zero C).
//!
//! Builds an in-memory `.silt` snapshot from `examples/data/catalog.jsonl` and demonstrates
//! Japanese kana folding, typo tolerance (`mabcook`), Roaring Bitmap facets, and score `explain`.
//!
//! Run:
//! ```bash
//! cargo run -p silt-rusqlite --example pure_engine
//! ```

#![forbid(unsafe_code)]

use std::io::{self, Write};
use std::path::PathBuf;

use silt_builder::{SchemaConfig, build_from_jsonl};
use silt_engine::{Index, Query};

fn main() -> Result<(), Box<dyn std::error::Error>> {
    let manifest_dir = PathBuf::from(env!("CARGO_MANIFEST_DIR"));
    let repo_root = manifest_dir
        .parent()
        .and_then(|p| p.parent())
        .ok_or("could not resolve repository root")?;

    let schema_path = repo_root.join("docker/examples/schema.toml");
    let jsonl_path = repo_root.join("examples/data/catalog.jsonl");
    let out_path = std::env::temp_dir().join("silt_example_pure_engine.silt");

    let config = SchemaConfig::from_toml_file(&schema_path)?;
    let stats = build_from_jsonl(&config, &jsonl_path, &out_path)?;

    let index = Index::open(&out_path)?;
    index.verify_payload()?;

    let mut out = io::stdout().lock();
    writeln!(
        out,
        "Opened .silt snapshot via mmap: docs={} terms={} bytes={}",
        index.doc_count(),
        index.term_count(),
        stats.file_bytes
    )?;

    writeln!(
        out,
        "\n=== 1. Japanese kana folding + Roaring facets: q=\"まぐかっぷ\" ==="
    )?;
    let q1 = Query {
        q: "まぐかっぷ".to_owned(),
        facets: vec!["category_id".to_owned(), "brand_id".to_owned()],
        limit: 10,
        ..Query::default()
    };
    let res1 = index.search(&q1)?;
    writeln!(out, "total_hits={}", res1.total_hits)?;
    for hit in &res1.hits {
        writeln!(out, "  doc_id={} score={:.4}", hit.external_id, hit.score)?;
    }
    writeln!(out, "facets={:?}", res1.facets)?;

    writeln!(
        out,
        "\n=== 2. Typo tolerance (\"mabcook\") with score explain ==="
    )?;
    let q2 = Query {
        q: "mabcook".to_owned(),
        limit: 5,
        explain: true,
        ..Query::default()
    };
    let res2 = index.search(&q2)?;
    for hit in &res2.hits {
        writeln!(out, "  doc_id={} score={:.4}", hit.external_id, hit.score)?;
        if let Some(explain) = &hit.explain {
            for term in &explain.terms {
                writeln!(
                    out,
                    "    matched=`{}` kind={:?} bm25f={:.4} contribution={:.4}",
                    term.matched_term, term.match_kind, term.bm25f, term.contribution
                )?;
            }
        }
    }

    let _ = std::fs::remove_file(&out_path);
    Ok(())
}
