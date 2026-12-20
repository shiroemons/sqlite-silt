#![forbid(unsafe_code)]
//! Silt standalone CLI (`build`, `query`, `inspect`, `bench`).

use std::io::{self, Write};
use std::path::PathBuf;

use anyhow::Result;
use clap::{Parser, Subcommand};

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
        /// Path to source SQLite database.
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
    /// Run latency and RSS benchmarks.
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
        } => {
            writeln!(
                out,
                "silt build (M1 stub): config={} source={} out={}",
                config.display(),
                source.display(),
                dest.display()
            )?;
        }
        Command::Query { index, query_json } => {
            writeln!(
                out,
                "silt query (M1 stub): index={} query={query_json}",
                index.display()
            )?;
        }
        Command::Inspect { index, verify } => {
            writeln!(
                out,
                "silt inspect (M1 stub): index={} verify={verify}",
                index.display()
            )?;
        }
        Command::Bench { preset } => {
            writeln!(out, "silt bench (M0/M2 stub): preset={preset}")?;
        }
    }

    Ok(())
}
