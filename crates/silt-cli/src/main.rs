#![forbid(unsafe_code)]
//! Silt standalone CLI (`build`, `query`, `inspect`, `bench`).

use std::io::{self, Write};
use std::path::{Path, PathBuf};
use std::time::Instant;

use anyhow::Result;
use clap::{Parser, Subcommand};
use serde_json::json;
use silt_builder::{SchemaConfig, build_from_jsonl, build_from_sqlite};
use silt_engine::{
    CatalogPreset, Index, Query, ReferenceDocument, ReferenceEngine, ReferenceSchema,
    SyntheticCatalogIter,
};

#[derive(Debug, Parser)]
#[command(name = "silt", version, about = "Read-only mmap search index CLI")]
struct Cli {
    #[command(subcommand)]
    command: Command,
}

#[derive(Debug, Subcommand)]
enum Command {
    /// Compile a SQLite database (or JSONL) into an immutable `.silt` snapshot.
    Build {
        /// Path to `schema.toml`.
        #[arg(long)]
        config: PathBuf,
        /// Path to source SQLite database (or `.jsonl` file).
        #[arg(long)]
        source: PathBuf,
        /// Destination `.silt` output path.
        #[arg(long)]
        out: PathBuf,
    },
    /// Execute a JSON query directly against a `.silt` snapshot.
    Query {
        /// Path to `.silt` file.
        index: PathBuf,
        /// Query JSON string.
        query_json: String,
    },
    /// Inspect `.silt` header metadata and optionally verify full payload checksum.
    Inspect {
        /// Path to `.silt` file.
        index: PathBuf,
        /// Verify full payload CRC32C checksum.
        #[arg(long)]
        verify: bool,
    },
    /// Run latency and synthetic catalog benchmarks.
    Bench {
        /// Synthetic dataset preset (e.g., `10k`, `1m`).
        #[arg(long, default_value = "10k")]
        preset: String,
    },
}

fn main() -> Result<()> {
    let cli = Cli::parse();
    let mut out = io::stdout().lock();

    match cli.command {
        Command::Build {
            config,
            source,
            out: dest,
        } => cmd_build(&config, &source, &dest, &mut out)?,
        Command::Query { index, query_json } => cmd_query(&index, &query_json, &mut out)?,
        Command::Inspect { index, verify } => cmd_inspect(&index, verify, &mut out)?,
        Command::Bench { preset } => cmd_bench(&preset, &mut out)?,
    }

    Ok(())
}

fn cmd_build(config_path: &Path, source: &Path, dest: &Path, out: &mut impl Write) -> Result<()> {
    let start = Instant::now();
    let config = SchemaConfig::from_toml_file(config_path)?;
    let is_jsonl = source
        .extension()
        .and_then(|ext| ext.to_str())
        .is_some_and(|ext| ext.eq_ignore_ascii_case("jsonl"));

    let stats = if is_jsonl {
        build_from_jsonl(&config, source, dest)?
    } else {
        build_from_sqlite(&config, source, dest)?
    };
    let elapsed_ms = u64::try_from(start.elapsed().as_millis()).unwrap_or(u64::MAX);

    let report = json!({
        "status": "ok",
        "out": dest.display().to_string(),
        "doc_count": stats.doc_count,
        "term_count": stats.term_count,
        "file_bytes": stats.file_bytes,
        "elapsed_ms": elapsed_ms,
    });
    writeln!(out, "{}", serde_json::to_string_pretty(&report)?)?;
    Ok(())
}

fn cmd_query(index_path: &Path, query_json: &str, out: &mut impl Write) -> Result<()> {
    let index = Index::open(index_path)?;
    let query = Query::from_json_str(query_json)?;
    let response = index.search(&query)?;
    writeln!(out, "{}", serde_json::to_string_pretty(&response)?)?;
    Ok(())
}

fn cmd_inspect(index_path: &Path, verify: bool, out: &mut impl Write) -> Result<()> {
    let index = Index::open(index_path)?;
    if verify {
        index.verify_payload()?;
    }
    let info = index.info();
    let report = json!({
        "verified": verify,
        "info": info,
    });
    writeln!(out, "{}", serde_json::to_string_pretty(&report)?)?;
    Ok(())
}

fn cmd_bench(preset: &str, out: &mut impl Write) -> Result<()> {
    let parsed_preset = CatalogPreset::parse(preset)?;
    let gen_start = Instant::now();
    let mut count = 0_u64;
    let mut total_bytes = 0_u64;

    if parsed_preset.doc_count() <= 10_000 {
        let mut docs = Vec::with_capacity(usize::try_from(parsed_preset.doc_count()).unwrap_or(0));
        for item in SyntheticCatalogIter::with_default_seed(parsed_preset) {
            count = count.saturating_add(1);
            total_bytes =
                total_bytes.saturating_add(u64::try_from(item.approx_byte_len()).unwrap_or(0));
            docs.push(ReferenceDocument::from_synthetic(&item));
        }
        let gen_ms = gen_start.elapsed().as_millis();
        let avg_bytes = total_bytes.checked_div(count).unwrap_or(0);
        writeln!(
            out,
            "generated {count} synthetic items ({avg_bytes} B avg) in {gen_ms} ms"
        )?;

        let engine = ReferenceEngine::new(ReferenceSchema::default_ec_catalog(), docs);
        let sample = Query {
            q: "まぐかっぷ 陶器".to_owned(),
            facets: vec!["category_id".to_owned(), "brand_id".to_owned()],
            explain: true,
            ..Query::default()
        };
        let q_start = Instant::now();
        let resp = engine.search(&sample)?;
        let q_ms = q_start.elapsed().as_millis();
        writeln!(
            out,
            "reference oracle: vocab={} total_hits={} top_hits={} elapsed={} ms",
            engine.vocab_size(),
            resp.total_hits,
            resp.hits.len(),
            q_ms
        )?;
    } else {
        for item in SyntheticCatalogIter::with_default_seed(parsed_preset) {
            count = count.saturating_add(1);
            total_bytes =
                total_bytes.saturating_add(u64::try_from(item.approx_byte_len()).unwrap_or(0));
        }
        let gen_ms = gen_start.elapsed().as_millis();
        let avg_bytes = total_bytes.checked_div(count).unwrap_or(0);
        writeln!(
            out,
            "streamed {count} synthetic items ({avg_bytes} B avg) in {gen_ms} ms"
        )?;
    }
    Ok(())
}
