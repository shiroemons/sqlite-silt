#![forbid(unsafe_code)]
//! Silt standalone CLI (`build`, `query`, `inspect`, `serve`, `report`, `bench`).

use std::collections::BTreeMap;
use std::fs;
use std::io::{self, Read, Write};
use std::num::NonZeroUsize;
use std::path::{Path, PathBuf};
use std::process::Command as ProcessCommand;
use std::sync::Arc;
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

use anyhow::{Context as _, Result};
use clap::{Parser, Subcommand};

mod defaults;
mod events;
mod instantsearch;
mod report;
mod search_log;
mod serve;
mod timestamp;
use search_log::{LogTarget, SearchLog};
use serde_json::json;
use silt_builder::{
    BuildDocument, BuildSchema, CompiledIndex, ImportOptions, SchemaConfig, SchemaTemplate,
    SourceFormat, build_iter_to_file, default_key_path_for, encrypt_silt_file_atomically,
    export_synthetic_dataset_with_encryption, infer_schema_from_path, parse_delimiter_str,
};
use silt_engine::types::u64_to_f64;
use silt_engine::{
    CatalogPreset, CipherKind, ENCRYPTED_HEADER_SIZE, EncryptedHeader, FilterPredicate, Index,
    NumericRange, PageLimits, Query, SearchPolicy, SearchScratch, SiltKey, SyntheticCatalogIter,
    WandStats, encrypt_silt_bytes, is_encrypted_silt,
};

#[derive(Debug, Parser)]
#[command(name = "silt", version, about = "Read-only mmap search index CLI")]
struct Cli {
    #[command(subcommand)]
    command: Command,
}

/// Shared encryption/decryption key flags (`XChaCha20-Poly1305` + `HKDF-SHA256` / `Argon2id`).
#[derive(Debug, Clone, Default, clap::Args)]
struct KeyArgs {
    /// Path to a 32-byte raw or 64-char hex symmetric key file.
    #[arg(long)]
    key_file: Option<PathBuf>,
    /// 64-char hex symmetric key (or set `SILT_KEY` environment variable).
    #[arg(long)]
    key_hex: Option<String>,
    /// Passphrase stretched via Argon2id (or set `SILT_PASSPHRASE` environment variable).
    #[arg(long)]
    passphrase: Option<String>,
}

impl KeyArgs {
    fn resolve_optional(&self) -> Result<Option<SiltKey>> {
        if let Some(path) = &self.key_file {
            return Ok(Some(SiltKey::from_key_file(path)?));
        }
        if let Some(hex) = &self.key_hex {
            return Ok(Some(SiltKey::from_hex(hex)?));
        }
        if let Some(pass) = &self.passphrase {
            return Ok(Some(SiltKey::from_passphrase(pass.clone())?));
        }
        if let Ok(env_hex) = std::env::var("SILT_KEY")
            && !env_hex.trim().is_empty()
        {
            return Ok(Some(SiltKey::from_hex(&env_hex)?));
        }
        if let Ok(env_pass) = std::env::var("SILT_PASSPHRASE")
            && !env_pass.is_empty()
        {
            return Ok(Some(SiltKey::from_passphrase(env_pass)?));
        }
        Ok(None)
    }
}

#[derive(Debug, Subcommand)]
enum Command {
    /// Generate an annotated starter `schema.toml` from SQLite, JSON, JSONL, CSV, TSV, Excel, or a template.
    Init {
        /// Optional source file (`.sqlite`, `.db`, `.json`, `.jsonl`, `.csv`, `.tsv`, `.xlsx`, `.xls`, `.ods`).
        #[arg(long)]
        source: Option<PathBuf>,
        /// SQLite table name to inspect when `--source` is a SQLite database with multiple tables.
        #[arg(long)]
        table: Option<String>,
        /// Worksheet name to inspect when `--source` is an Excel/ODS file (defaults to first sheet).
        #[arg(long)]
        sheet: Option<String>,
        /// Custom delimiter for CSV/TSV files (e.g. `,`, `;`, `|`, `\t`, or `tab`).
        #[arg(long)]
        delimiter: Option<String>,
        /// Mark text fields `store = true` and populate `fields.stored` for `silt serve` / `InstantSearch`.
        #[arg(long)]
        store: bool,
        /// Starter template when `--source` is omitted (`ec`, `blog`, or `docs`).
        #[arg(long, default_value = "ec")]
        template: String,
        /// Destination `schema.toml` path (omit or pass `-` to print to stdout).
        #[arg(long)]
        out: Option<PathBuf>,
        /// Overwrite `--out` if it already exists.
        #[arg(long)]
        force: bool,
    },
    /// Compile SQLite, JSON, JSONL, CSV, TSV, or Excel (`.xlsx`/`.xls`/`.ods`) into an immutable `.silt` snapshot (encrypted by default).
    Build(Box<BuildArgs>),
    /// Execute a JSON query directly against a `.silt` snapshot.
    Query {
        /// Path to `.silt` file.
        index: PathBuf,
        /// Query JSON string, or `-` to read JSON from stdin (omit when using `--query-file`).
        query_json: Option<String>,
        /// Read query JSON from a UTF-8 file (or `-` for stdin; avoids shell quoting on Windows).
        #[arg(short = 'f', long)]
        query_file: Option<PathBuf>,
        /// Decryption key options for encrypted `.silt` snapshots.
        #[command(flatten)]
        key: KeyArgs,
    },
    /// Inspect `.silt` header metadata and optionally verify full payload checksum.
    Inspect {
        /// Path to `.silt` file.
        index: PathBuf,
        /// Verify checksums, stored document boundaries and term position offsets.
        #[arg(long)]
        verify: bool,
        /// Decryption key options for encrypted `.silt` snapshots.
        #[command(flatten)]
        key: KeyArgs,
    },
    /// Generate a deterministic synthetic Japanese + ASCII catalog (`.silt` + optional SQLite DB).
    Sample {
        /// Dataset size preset (`10k`, `50k`, `100k`, `1m`, or any positive integer).
        #[arg(long, default_value = "10k")]
        preset: String,
        /// Optional output SQLite database path containing the live `items` table.
        #[arg(long)]
        sqlite: Option<PathBuf>,
        /// Destination `.silt` index output path.
        #[arg(long)]
        out: PathBuf,
        /// Embed stored display fields (`title`, `brand_name`, `description`, `price_yen`) in `.silt`.
        #[arg(long)]
        store: bool,
        /// Encrypt the generated `.silt` sample (auto-generates `<out>.key` unless a key/passphrase is given).
        #[arg(long)]
        encrypt: bool,
        /// Optional encryption key or passphrase (implies `--encrypt`).
        #[command(flatten)]
        key: KeyArgs,
    },
    /// Start a lightweight HTTP search server & embedded playground UI (Meilisearch/Algolia-style).
    Serve(Box<ServeArgs>),
    /// Report what users searched for, found, and clicked, according to search logs (`silt serve --search-log`).
    Report(report::ReportArgs),
    /// Run latency, build-time, file-size, and RSS benchmarks.
    Bench(Box<BenchArgs>),
}

fn main() -> Result<()> {
    let cli = Cli::parse();
    let mut out = io::stdout().lock();

    match cli.command {
        Command::Init {
            source,
            table,
            sheet,
            delimiter,
            store,
            template,
            out: dest,
            force,
        } => {
            let options = build_import_options(table, sheet, delimiter.as_deref(), store)?;
            cmd_init(
                source.as_deref(),
                &options,
                &template,
                dest.as_deref(),
                force,
                &mut out,
            )?;
        }
        Command::Build(args) => cmd_build(*args, &mut out)?,
        Command::Query {
            index,
            query_json,
            query_file,
            key,
        } => {
            let resolved_query = {
                let mut stdin = io::stdin().lock();
                resolve_query_json_input(query_json.as_deref(), query_file.as_deref(), &mut stdin)?
            };
            cmd_query(&index, &resolved_query, &key, &mut out)?;
        }
        Command::Inspect { index, verify, key } => cmd_inspect(&index, verify, &key, &mut out)?,
        Command::Sample {
            preset,
            sqlite,
            out: dest,
            store,
            encrypt,
            key,
        } => cmd_sample(
            &preset,
            sqlite.as_deref(),
            &dest,
            store,
            encrypt,
            &key,
            &mut out,
        )?,
        Command::Serve(args) => {
            // The threads of the server could not write the search log to a locked standard output.
            drop(out);
            cmd_serve(*args)?;
        }
        Command::Report(args) => report::cmd_report(args, &mut out)?,
        Command::Bench(args) => cmd_bench(*args, &mut out)?,
    }

    Ok(())
}

/// Command-line override for the `kana_infix` schema setting (enabled by default).
#[derive(Debug, clap::Args)]
struct KanaInfixArgs {
    /// Match inside kana compounds (`カップ` -> `マグカップ`) even when the schema sets `kana_infix = false`.
    #[arg(long, conflicts_with = "no_kana_infix")]
    kana_infix: bool,
    /// Leave kana compounds out of the infix dictionary (`SectionKind::KanaInfix = 9`) for a smaller
    /// file. Readers up to v0.6.0 also need `--no-ascii-infix` and `--no-kanji-infix`.
    #[arg(long)]
    no_kana_infix: bool,
}

impl KanaInfixArgs {
    const fn resolve(&self, configured: bool) -> bool {
        (configured || self.kana_infix) && !self.no_kana_infix
    }
}

/// Command-line override for the `ascii_infix` schema setting (enabled by default).
#[derive(Debug, clap::Args)]
struct AsciiInfixArgs {
    /// Match inside ASCII words (`book` -> `macbook`) even when the schema sets `ascii_infix = false`.
    #[arg(long, conflicts_with = "no_ascii_infix")]
    ascii_infix: bool,
    /// Leave ASCII words out of the infix dictionary (`SectionKind::KanaInfix = 9`) for a smaller file.
    #[arg(long)]
    no_ascii_infix: bool,
}

impl AsciiInfixArgs {
    const fn resolve(&self, configured: bool) -> bool {
        (configured || self.ascii_infix) && !self.no_ascii_infix
    }
}

/// Command-line override for the `kanji_infix` schema setting (enabled by default).
#[derive(Debug, clap::Args)]
struct KanjiInfixArgs {
    /// Match three or more kanji inside kanji compounds (`美術館` -> `国立美術館`) even when the schema
    /// sets `kanji_infix = false`.
    #[arg(long, conflicts_with = "no_kanji_infix")]
    kanji_infix: bool,
    /// Leave kanji compounds out of the infix dictionary (`SectionKind::KanaInfix = 9`) for a smaller
    /// file.
    #[arg(long)]
    no_kanji_infix: bool,
}

impl KanjiInfixArgs {
    const fn resolve(&self, configured: bool) -> bool {
        (configured || self.kanji_infix) && !self.no_kanji_infix
    }
}

/// Command-line override for the `compress_stored` schema setting (enabled by default).
#[derive(Debug, clap::Args)]
struct CompressStoredArgs {
    /// Compress stored display fields even when the schema sets `compress_stored = false`.
    #[arg(long, conflicts_with = "no_compress_stored")]
    compress_stored: bool,
    /// Keep stored display fields uncompressed (`SectionKind::StoredDocs = 7`) for readers up to v0.7.1.
    #[arg(long)]
    no_compress_stored: bool,
}

impl CompressStoredArgs {
    const fn resolve(&self, configured: bool) -> bool {
        (configured || self.compress_stored) && !self.no_compress_stored
    }
}

#[derive(Debug, clap::Args)]
#[expect(
    clippy::struct_excessive_bools,
    reason = "each flag maps one-to-one to an independent `silt build` switch"
)]
struct BuildArgs {
    /// Path to `schema.toml` (optional: when omitted, schema is auto-inferred from `--source`).
    #[arg(long)]
    config: Option<PathBuf>,
    /// Path to source file (`.sqlite`, `.db`, `.json`, `.jsonl`, `.csv`, `.tsv`, `.xlsx`, `.xls`, `.ods`).
    #[arg(long)]
    source: PathBuf,
    /// Destination `.silt` output path (not needed with `--check`).
    #[arg(long, required_unless_present = "check")]
    out: Option<PathBuf>,
    /// Read the whole source and report mistakes, but write no files.
    #[arg(long)]
    check: bool,
    /// Fail and write no files if there is any warning.
    #[arg(long)]
    deny_warnings: bool,
    /// SQLite table name when `--config` is omitted on a multi-table database.
    #[arg(long)]
    table: Option<String>,
    /// Worksheet name override for `.xlsx` / `.xls` / `.ods` sources (defaults to first sheet).
    #[arg(long)]
    sheet: Option<String>,
    /// Delimiter override for `.csv` / `.tsv` sources (e.g. `,`, `;`, `|`, `\t`, or `tab`).
    #[arg(long)]
    delimiter: Option<String>,
    /// When `--config` is omitted, embed stored display fields (`store = true` / `fields.stored`).
    #[arg(long)]
    store: bool,
    /// Emit optional positional postings (`SectionKind::Positions = 8`), so that `macbook` finds `Mac Book`,
    /// and for exact `"phrase"` search.
    #[arg(long)]
    positions: bool,
    /// 語の管理表と整数列を小さくする。v0.25.0 以前の読み取り側には非対応。
    #[arg(
        long,
        help = "Use compact term tables and integer columns (requires a reader newer than v0.25.0)"
    )]
    compact: bool,
    /// Kana infix dictionary override.
    #[command(flatten)]
    kana_infix: KanaInfixArgs,
    /// ASCII infix dictionary override.
    #[command(flatten)]
    ascii_infix: AsciiInfixArgs,
    /// Kanji infix dictionary override.
    #[command(flatten)]
    kanji_infix: KanjiInfixArgs,
    /// Stored field compression override.
    #[command(flatten)]
    compress_stored: CompressStoredArgs,
    /// Disable default XChaCha20-Poly1305 encryption and write a plaintext `.silt` v1 file.
    #[arg(long)]
    no_encrypt: bool,
    /// New path for the generated key (defaults to `<out>.key`). Reuse an existing key with `--key-file`.
    #[arg(long)]
    key_out: Option<PathBuf>,
    /// Encryption key or passphrase (default: auto-generates a 256-bit key into `<out>.key`).
    #[command(flatten)]
    key: KeyArgs,
}

#[derive(Debug, clap::Args)]
#[expect(
    clippy::struct_excessive_bools,
    reason = "CLI security flags map one-to-one to independent serve hardening switches"
)]
struct ServeArgs {
    /// Path to `.silt` snapshot to serve.
    index: PathBuf,
    /// Index alias exposed under `/indexes/<alias>/search`.
    #[arg(long, default_value = "default")]
    alias: String,
    /// Bind host address.
    #[arg(long, default_value = "127.0.0.1")]
    host: String,
    /// Bind TCP port.
    #[arg(long, default_value_t = 7700)]
    port: u16,
    /// Decryption key or passphrase for encrypted `.silt` snapshots.
    #[command(flatten)]
    key: KeyArgs,
    /// Require an API key (`Authorization: Bearer`, `X-API-Key`, or `x-algolia-api-key`) for API calls.
    #[arg(long)]
    api_key: Option<String>,
    /// Optional separate admin key required for `POST /indexes/:alias/reload`.
    #[arg(long)]
    admin_key: Option<String>,
    /// Explicitly enable `POST /indexes/:alias/reload` (disabled by default).
    #[arg(long)]
    allow_reload: bool,
    /// Confine `POST /indexes/:alias/reload` paths strictly to this directory.
    #[arg(long)]
    reload_dir: Option<PathBuf>,
    /// Optional `Access-Control-Allow-Origin` header value (omitted by default).
    #[arg(long)]
    cors_origin: Option<String>,
    /// Enable hardened internet-facing search policy (caps limit/offset, disables empty-query dump, explain, custom highlight tags).
    #[arg(long)]
    strict_public: bool,
    /// Maximum hits returned per request (`SearchPolicy::max_limit`).
    #[arg(long)]
    max_limit: Option<usize>,
    /// Maximum pagination offset / window (`SearchPolicy::max_offset` and `max_total_window`; raises `max_candidate_limit` when it is smaller).
    #[arg(long)]
    max_offset: Option<usize>,
    /// Maximum values returned per facet (`SearchPolicy::max_facet_limit`, default: 100, or 50 with `--strict-public`). `InstantSearch` requests for more get this many, and all others are refused.
    #[arg(long)]
    max_facet_limit: Option<usize>,
    /// Memory in MB for everything that needs more than 1 MB: large searches, requests, and responses share it (default: 96 per CPU). Those that need more than is left wait, and get `503 Service Unavailable` after 5 seconds.
    #[arg(long, value_name = "MB")]
    memory_budget: Option<NonZeroUsize>,
    /// Comma-separated attributes that clients may see. Queries that use any other attribute are refused, and responses never name one (default: every attribute is public).
    #[arg(long)]
    allowed_attributes: Option<String>,
    /// Comma-separated attributes that queries may use too, although hits leave them out. Facets, statistics, and scores still tell their values, so never list a secret one.
    #[arg(long, requires = "allowed_attributes")]
    allowed_query_attributes: Option<String>,
    /// Disable `explain: true` score internals in search responses.
    #[arg(long)]
    disable_explain: bool,
    /// Block empty browse-all queries (`q == ""`).
    #[arg(long)]
    disable_empty_query: bool,
    /// Allow empty queries in spite of `--strict-public`. `InstantSearch` sends one to fill its first page.
    #[arg(long, conflicts_with = "disable_empty_query")]
    allow_empty_query: bool,
    /// Disable the embedded HTML playground (`GET /`).
    #[arg(long)]
    disable_playground: bool,
    /// Disable metadata introspection (`GET /indexes` and `GET /indexes/:alias/info`).
    #[arg(long)]
    disable_introspection: bool,
    /// Append one line of JSON for every search to this file, or write it to standard output with `-` (falls back to `SILT_SEARCH_LOG`; default: no log). The lines have what users searched for, so treat them as personal data.
    #[arg(long, value_name = "FILE")]
    search_log: Option<PathBuf>,
}

fn cmd_serve(args: ServeArgs) -> Result<()> {
    let base_policy = if args.strict_public {
        SearchPolicy::strict_public()
    } else {
        SearchPolicy::default()
    };
    let mut search_policy = base_policy.with_page_limits(PageLimits {
        max_limit: args.max_limit,
        max_offset: args.max_offset,
        ..PageLimits::default()
    });
    if let Some(max_facet_limit) = args.max_facet_limit {
        search_policy.max_facet_limit = max_facet_limit;
    }
    if args.disable_explain {
        search_policy.allow_explain = false;
    }
    if args.disable_empty_query {
        search_policy.allow_empty_query = false;
    }
    if args.allow_empty_query {
        search_policy.allow_empty_query = true;
    }
    let parse_names = |list: String| -> Vec<String> {
        let names = list.split(',').map(|name| name.trim().to_owned());
        names.filter(|name| !name.is_empty()).collect()
    };
    search_policy.allowed_attributes = args.allowed_attributes.map(parse_names);
    search_policy.allowed_query_attributes = args.allowed_query_attributes.map(parse_names);
    let api_key_resolved = args.api_key.or_else(|| {
        std::env::var("SILT_API_KEY")
            .ok()
            .filter(|v| !v.trim().is_empty())
    });
    let admin_key_resolved = args.admin_key.or_else(|| {
        std::env::var("SILT_ADMIN_KEY")
            .ok()
            .filter(|v| !v.trim().is_empty())
    });
    let decryption_key = args.key.resolve_optional()?.map(Arc::new);
    let mut config = serve::ServeConfig {
        api_key: api_key_resolved,
        admin_key: admin_key_resolved,
        allow_reload: args.allow_reload,
        reload_dir: args.reload_dir,
        cors_origin: args.cors_origin,
        disable_playground: args.disable_playground,
        disable_introspection: args.disable_introspection,
        search_policy,
        decryption_key,
        ..serve::ServeConfig::default()
    };
    let search_log = args.search_log.or_else(|| {
        std::env::var_os("SILT_SEARCH_LOG")
            .filter(|path| !path.is_empty())
            .map(PathBuf::from)
    });
    let search_log = search_log.map(LogTarget::from);
    if let Some(megabytes) = args.memory_budget {
        config.memory_budget = megabytes.get().saturating_mul(1024 * 1024);
    }
    // Whoever reads the log from the standard output gets nothing else there.
    let mut out: Box<dyn Write> = if search_log == Some(LogTarget::Stdout) {
        Box::new(io::stderr())
    } else {
        Box::new(io::stdout())
    };
    if let Some(target) = &search_log {
        config.search_log = Some(Arc::new(SearchLog::open(target)?));
        writeln!(out, "Writing the search log to {target}")?;
    }
    serve::run_server(
        &args.index,
        &args.alias,
        &args.host,
        args.port,
        config,
        &mut out,
    )
}

fn build_import_options(
    table: Option<String>,
    sheet: Option<String>,
    delimiter: Option<&str>,
    store: bool,
) -> Result<ImportOptions> {
    let parsed_delim = delimiter.map(parse_delimiter_str).transpose()?;
    Ok(ImportOptions {
        table,
        sheet,
        delimiter: parsed_delim,
        store,
    })
}

fn cmd_init(
    source: Option<&Path>,
    options: &ImportOptions,
    template_raw: &str,
    dest: Option<&Path>,
    force: bool,
    out: &mut impl Write,
) -> Result<()> {
    let toml_content = if let Some(src) = source {
        let inferred = infer_schema_from_path(src, options)?;
        inferred.render_toml()
    } else {
        let template = SchemaTemplate::parse(template_raw)?;
        template.render_toml().to_owned()
    };

    match dest {
        Some(path) if path != Path::new("-") => {
            if path.exists() && !force {
                anyhow::bail!(
                    "{} already exists (pass `--force` to overwrite)",
                    path.display()
                );
            }
            if let Some(parent) = path.parent()
                && !parent.as_os_str().is_empty()
            {
                fs::create_dir_all(parent)?;
            }
            fs::write(path, &toml_content)?;
            let next_source =
                source.map_or_else(|| "app.sqlite".to_owned(), |p| p.display().to_string());
            writeln!(out, "Wrote starter schema to {}", path.display())?;
            writeln!(out, "Next step:")?;
            writeln!(
                out,
                "  silt build --config {} --source {} --out catalog.silt",
                path.display(),
                next_source
            )?;
        }
        _ => {
            write!(out, "{toml_content}")?;
        }
    }

    Ok(())
}

fn check_build_output(args: &BuildArgs) -> Result<()> {
    let Some(path) = args.out.as_deref().filter(|_| !args.check) else {
        return Ok(());
    };
    if !path.try_exists()? {
        return Ok(());
    }
    let output = fs::canonicalize(path)?;
    for input in [
        Some(&args.source),
        args.config.as_ref(),
        args.key.key_file.as_ref(),
    ]
    .into_iter()
    .flatten()
    {
        if input.try_exists()? && fs::canonicalize(input)? == output {
            anyhow::bail!("--out would replace an input file: {}", input.display());
        }
    }
    Ok(())
}

fn cmd_build(args: BuildArgs, out: &mut impl Write) -> Result<()> {
    let start = Instant::now();
    check_build_output(&args)?;
    let options = build_import_options(
        args.table,
        args.sheet,
        args.delimiter.as_deref(),
        args.store,
    )?;
    let (mut config, auto_inferred) = if let Some(path) = args.config.as_deref() {
        let cfg = SchemaConfig::from_toml_file(path)
            .and_then(|cfg| BuildSchema::from_config(&cfg).map(|_| cfg))
            .with_context(|| path.display().to_string())?;
        (cfg, false)
    } else {
        let inferred = infer_schema_from_path(&args.source, &options)?;
        let cfg = SchemaConfig::from_toml_str(&inferred.render_toml())?;
        (cfg, true)
    };
    if args.positions {
        config.store_positions = true;
    }
    config.kana_infix = args.kana_infix.resolve(config.kana_infix);
    config.ascii_infix = args.ascii_infix.resolve(config.ascii_infix);
    config.kanji_infix = args.kanji_infix.resolve(config.kanji_infix);
    config.compress_stored = args.compress_stored.resolve(config.compress_stored);
    config.compact |= args.compact;

    // `--out` can only be missing with `--check`, which writes nothing.
    let dest = args.out.filter(|_| !args.check);

    // A key that cannot be used has to stop the build before it replaces anything.
    let encryption = if args.no_encrypt {
        None
    } else if let Some(explicit) = args.key.resolve_optional()? {
        Some((explicit, None))
    } else if let Some(dest) = &dest {
        let key_dest = args.key_out.unwrap_or_else(|| default_key_path_for(dest));
        Some((SiltKey::generate_random()?, Some(key_dest)))
    } else {
        None
    };

    let index = CompiledIndex::from_path(&config, &args.source, &options)?;
    let warnings: Vec<String> = index.warnings().iter().map(ToString::to_string).collect();
    let mut stderr = io::stderr().lock();
    for warning in &warnings {
        writeln!(stderr, "warning: {warning}")?;
    }
    if args.deny_warnings && !warnings.is_empty() {
        anyhow::bail!("nothing was written because of the warnings (`--deny-warnings`)");
    }

    let format = SourceFormat::from_path(&args.source);
    let Some(dest) = dest else {
        let stats = index.stats();
        let report = json!({
            "status": "ok",
            "checked_only": true,
            "format": format.as_str(),
            "auto_inferred_schema": auto_inferred,
            "doc_count": stats.doc_count,
            "term_count": stats.term_count,
            "warnings": warnings,
            "elapsed_ms": elapsed_ms(start),
        });
        writeln!(out, "{}", serde_json::to_string_pretty(&report)?)?;
        return Ok(());
    };
    let stats = match &encryption {
        None => index.write(&dest)?,
        Some((key, key_out)) => index.write_encrypted(key, key_out.as_deref(), &dest)?,
    };

    let key_file = encryption
        .as_ref()
        .and_then(|(_, key_out)| key_out.as_ref())
        .map(|path| path.display().to_string());

    let report = json!({
        "status": "ok",
        "format": format.as_str(),
        "auto_inferred_schema": auto_inferred,
        "out": dest.display().to_string(),
        "doc_count": stats.doc_count,
        "term_count": stats.term_count,
        "file_bytes": stats.file_bytes,
        "encrypted": encryption.is_some(),
        "cipher": encryption.as_ref().map(|_| CipherKind::XChaCha20Poly1305.as_str()),
        "kdf": encryption.as_ref().map(|(key, _)| key.kdf_kind().as_str()),
        "key_file": key_file,
        "warnings": warnings,
        "elapsed_ms": elapsed_ms(start),
    });
    writeln!(out, "{}", serde_json::to_string_pretty(&report)?)?;
    Ok(())
}

fn elapsed_ms(start: Instant) -> u64 {
    u64::try_from(start.elapsed().as_millis()).unwrap_or(u64::MAX)
}

fn open_index_with_optional_key(index_path: &Path, key_args: &KeyArgs) -> Result<Index> {
    let key = key_args.resolve_optional()?;
    let index = match key.as_ref() {
        Some(k) => Index::open_with_key(index_path, k)?,
        None => Index::open(index_path)?,
    };
    Ok(index)
}

fn resolve_query_json_input(
    query_json: Option<&str>,
    query_file: Option<&Path>,
    stdin: &mut impl Read,
) -> Result<String> {
    if query_json.is_some() && query_file.is_some() {
        anyhow::bail!("cannot specify both positional <QUERY_JSON> and `--query-file`");
    }

    let raw = match (query_json, query_file) {
        (Some("-"), None) => read_utf8_reader(stdin)?,
        (None, Some(path)) if path == Path::new("-") => read_utf8_reader(stdin)?,
        (None, Some(path)) => fs::read_to_string(path)?,
        (Some(inline), None) => inline.to_owned(),
        _ => {
            anyhow::bail!(
                "missing query JSON: pass an inline JSON string, `-` to read from stdin, or `--query-file <PATH>`"
            );
        }
    };

    Ok(raw.strip_prefix('\u{feff}').unwrap_or(&raw).to_owned())
}

fn read_utf8_reader(reader: &mut impl Read) -> Result<String> {
    let mut buf = String::new();
    reader.read_to_string(&mut buf)?;
    Ok(buf)
}

fn cmd_query(
    index_path: &Path,
    query_json: &str,
    key_args: &KeyArgs,
    out: &mut impl Write,
) -> Result<()> {
    let index = open_index_with_optional_key(index_path, key_args)?;
    let query = index.query_from_json(query_json)?;
    let response = index.search(&query)?;
    writeln!(out, "{}", serde_json::to_string_pretty(&response)?)?;
    Ok(())
}

/// Returns the length of the file at `path` and its first bytes, enough to tell how it is encrypted.
fn read_envelope_start(path: &Path) -> Result<(u64, Vec<u8>)> {
    let file = fs::File::open(path)?;
    let file_len = file.metadata()?.len();
    let mut start = Vec::with_capacity(ENCRYPTED_HEADER_SIZE);
    file.take(ENCRYPTED_HEADER_SIZE as u64)
        .read_to_end(&mut start)?;
    Ok((file_len, start))
}

fn cmd_inspect(
    index_path: &Path,
    verify: bool,
    key_args: &KeyArgs,
    out: &mut impl Write,
) -> Result<()> {
    let key = key_args.resolve_optional()?;
    if key.is_none() {
        let (file_bytes, start) = read_envelope_start(index_path)?;
        if is_encrypted_silt(&start) {
            let hdr = EncryptedHeader::decode(&start)?;
            hdr.check_file_len(file_bytes)?;
            if verify {
                anyhow::bail!(
                    "encrypted .silt requires --key-file, --key-hex (SILT_KEY), or --passphrase (SILT_PASSPHRASE) to verify payload"
                );
            }
            let report = json!({
                "verified": false,
                "encrypted": true,
                "envelope": {
                    "version": hdr.envelope_version,
                    "cipher": hdr.cipher.as_str(),
                    "kdf": hdr.kdf.as_str(),
                    "chunk_size": hdr.chunk_size,
                    "plaintext_len": hdr.plaintext_len,
                    "file_bytes": file_bytes,
                }
            });
            writeln!(out, "{}", serde_json::to_string_pretty(&report)?)?;
            return Ok(());
        }
    }

    let index = match key.as_ref() {
        Some(k) => Index::open_with_key(index_path, k)?,
        None => Index::open(index_path)?,
    };
    if verify {
        index.verify_payload()?;
    }
    defaults::warn_about_defaults(&index, None, &mut io::stderr().lock())?;
    let info = index.info();
    let report = json!({
        "verified": verify,
        "encrypted": index.is_encrypted(),
        "info": info,
    });
    writeln!(out, "{}", serde_json::to_string_pretty(&report)?)?;
    Ok(())
}

fn cmd_sample(
    preset_raw: &str,
    sqlite_path: Option<&Path>,
    dest: &Path,
    include_stored: bool,
    encrypt: bool,
    key_args: &KeyArgs,
    out: &mut impl Write,
) -> Result<()> {
    let start = Instant::now();
    let preset = CatalogPreset::parse(preset_raw)?;
    let mut key = key_args.resolve_optional()?;
    if let Some(input) = &key_args.key_file {
        let input = fs::canonicalize(input)?;
        for path in std::iter::once(dest).chain(sqlite_path) {
            if path.try_exists()? && fs::canonicalize(path)? == input {
                anyhow::bail!("sample output would replace the input key file");
            }
        }
    }
    let key_file_written = if encrypt && key.is_none() {
        key = Some(SiltKey::generate_random()?);
        Some(default_key_path_for(dest))
    } else {
        None
    };
    let encrypted = key.is_some();
    let stats = export_synthetic_dataset_with_encryption(
        preset,
        sqlite_path,
        dest,
        include_stored,
        key.as_ref().map(|key| (key, key_file_written.as_deref())),
    )?;

    let elapsed_ms = elapsed_ms(start);
    let sqlite_bytes = sqlite_path
        .and_then(|p| fs::metadata(p).ok())
        .map(|m| m.len());

    let report = json!({
        "status": "ok",
        "preset": preset_raw,
        "doc_count": stats.doc_count,
        "term_count": stats.term_count,
        "silt_out": dest.display().to_string(),
        "silt_bytes": stats.file_bytes,
        "encrypted": encrypted,
        "key_file": key_file_written,
        "sqlite_out": sqlite_path.map(|p| p.display().to_string()),
        "sqlite_bytes": sqlite_bytes,
        "elapsed_ms": elapsed_ms,
    });
    writeln!(out, "{}", serde_json::to_string_pretty(&report)?)?;
    Ok(())
}

#[derive(Debug, clap::Args)]
struct BenchArgs {
    /// Synthetic dataset preset (e.g., `10k`, `100k`, `1m`, `5m`).
    #[arg(long, default_value = "10k")]
    preset: String,
    /// Existing `.silt` file to benchmark read-only. An encrypted file also needs its key or passphrase.
    #[arg(long)]
    index: Option<PathBuf>,
    /// Optional path to keep the generated index. Encryption requires an explicit key.
    #[arg(long, conflicts_with = "index")]
    save_index: Option<PathBuf>,
    #[arg(
        long,
        conflicts_with = "index",
        help = "Build the benchmark index with compact term tables and integer columns"
    )]
    compact: bool,
    /// Number of measured iterations per query class.
    #[arg(long, default_value_t = 100)]
    iterations: usize,
    /// Kana infix dictionary override for the generated benchmark index.
    #[command(flatten)]
    kana_infix: KanaInfixArgs,
    /// ASCII infix dictionary override for the generated benchmark index.
    #[command(flatten)]
    ascii_infix: AsciiInfixArgs,
    /// Kanji infix dictionary override for the generated benchmark index.
    #[command(flatten)]
    kanji_infix: KanjiInfixArgs,
    /// Encrypt the generated benchmark index with XChaCha20-Poly1305 before benchmarking.
    #[arg(long, conflicts_with = "index")]
    encrypt: bool,
    /// Benchmark plaintext `mmap` side-by-side with XChaCha20-Poly1305 (HKDF-SHA256 & Argon2id).
    #[arg(long)]
    compare_encrypted: bool,
    /// Optional key or passphrase (for `--index`, `--encrypt`, or `--compare-encrypted`).
    #[command(flatten)]
    key: KeyArgs,
}

fn cmd_bench(args: BenchArgs, out: &mut impl Write) -> Result<()> {
    let iterations = args.iterations.max(1);
    let provided_key = args.key.resolve_optional()?;
    let has_existing_index = args.index.is_some();
    let keep_saved_index = args.save_index.is_some();

    if args.compare_encrypted && (has_existing_index || args.encrypt) {
        anyhow::bail!("`--compare-encrypted` cannot be combined with `--index` or `--encrypt`");
    }
    if keep_saved_index && args.encrypt && provided_key.is_none() {
        anyhow::bail!("provide a key or passphrase to keep an encrypted index with --save-index");
    }
    if let (Some(dest), Some(key)) = (&args.save_index, &args.key.key_file)
        && dest.try_exists()?
        && fs::canonicalize(dest)? == fs::canonicalize(key)?
    {
        anyhow::bail!("--save-index would replace the key file");
    }

    let (index_path, cleanup_temp, build_summary, plain_bytes) = if let Some(path) = args.index {
        let size = fs::metadata(&path).map_or(0, |m| m.len());
        (path, false, None, size)
    } else {
        let preset = CatalogPreset::parse(&args.preset)?;
        let dest = args.save_index.unwrap_or_else(temp_bench_path);
        let mut raw_bytes = 0_u64;
        let build_start = Instant::now();
        let docs_iter = SyntheticCatalogIter::with_default_seed(preset).map(|item| {
            raw_bytes =
                raw_bytes.saturating_add(u64::try_from(item.approx_byte_len()).unwrap_or(0));
            BuildDocument::from_synthetic(&item)
        });
        let mut schema = BuildSchema::default_ec_catalog();
        schema.compact = args.compact;
        schema.kana_infix = args.kana_infix.resolve(schema.kana_infix);
        schema.ascii_infix = args.ascii_infix.resolve(schema.ascii_infix);
        schema.kanji_infix = args.kanji_infix.resolve(schema.kanji_infix);
        let stats = build_iter_to_file(&schema, docs_iter, &dest)?;
        let build_ms = duration_ms(build_start.elapsed());
        let size_ratio = if raw_bytes > 0 {
            u64_to_f64(stats.file_bytes) / u64_to_f64(raw_bytes)
        } else {
            0.0
        };
        let summary = json!({
            "doc_count": stats.doc_count,
            "term_count": stats.term_count,
            "raw_bytes": raw_bytes,
            "silt_bytes": stats.file_bytes,
            "size_ratio": (size_ratio * 1000.0).round() / 1000.0,
            "build_ms": build_ms,
        });
        (dest, !keep_saved_index, Some(summary), stats.file_bytes)
    };

    let result = if args.compare_encrypted {
        run_compare_encrypted_bench(
            &args.preset,
            &index_path,
            plain_bytes,
            build_summary.as_ref(),
            iterations,
            out,
        )
    } else {
        let encrypt_generated = !has_existing_index && (args.encrypt || provided_key.is_some());
        run_single_bench(
            (!has_existing_index).then_some(args.preset.as_str()),
            &index_path,
            plain_bytes,
            build_summary.as_ref(),
            iterations,
            encrypt_generated,
            provided_key,
            out,
        )
    };

    if cleanup_temp {
        let _ = fs::remove_file(&index_path);
    }
    result
}

#[expect(
    clippy::too_many_arguments,
    reason = "CLI benchmark dispatcher passes parsed options cleanly without extra wrapper boilerplate"
)]
fn run_single_bench(
    preset_raw: Option<&str>,
    index_path: &Path,
    plain_bytes: u64,
    build_summary: Option<&serde_json::Value>,
    iterations: usize,
    encrypt_generated: bool,
    provided_key: Option<SiltKey>,
    out: &mut impl Write,
) -> Result<()> {
    let (active_key, encrypt_ms, encrypt_mb_per_s, enc_overhead) = if encrypt_generated {
        let key = match provided_key {
            Some(k) => k,
            None => SiltKey::generate_random()?,
        };
        let enc_start = Instant::now();
        let enc_bytes = encrypt_silt_file_atomically(index_path, &key)?;
        let elapsed = enc_start.elapsed();
        let enc_ms = duration_ms(elapsed);
        let enc_mb_s = throughput_mb_per_s(plain_bytes, elapsed);
        let overhead = enc_bytes.saturating_sub(plain_bytes);
        (
            Some(key),
            Some(enc_ms),
            Some(enc_mb_s),
            Some((enc_bytes, overhead)),
        )
    } else {
        (provided_key, None, None, None)
    };

    let open_start = Instant::now();
    let index = match &active_key {
        Some(key) => Index::open_with_key(index_path, key)?,
        None => Index::open(index_path)?,
    };
    let open_elapsed = open_start.elapsed();
    let cold_open_ms = duration_ms(open_elapsed);
    let (simple, typo) = measure_bench_suites(&index, iterations)?;
    let rss_mb = current_process_rss_mb();

    let kdf_name = active_key.as_ref().map(|k| match k {
        SiltKey::RawKey(_) => "hkdf-sha256",
        SiltKey::Passphrase(_) => "argon2id",
    });
    let file_bytes = fs::metadata(index_path).map_or(0, |m| m.len());
    let decrypt_mb_per_s = if index.is_encrypted() {
        Some(throughput_mb_per_s(file_bytes, open_elapsed))
    } else {
        None
    };

    let report = json!({
        "preset": preset_raw,
        "doc_count": index.doc_count(),
        "term_count": index.term_count(),
        "encrypted": index.is_encrypted(),
        "kdf": kdf_name,
        "file_bytes": file_bytes,
        "build": build_summary,
        "encrypt_ms": encrypt_ms,
        "encrypt_mb_per_s": encrypt_mb_per_s,
        "overhead_bytes": enc_overhead.map(|(_, o)| o),
        "cold_open_ms": cold_open_ms,
        "decrypt_mb_per_s": decrypt_mb_per_s,
        "simple_filter_3facets": simple,
        "typo_dist_1_2": typo,
        "process_rss_mb": rss_mb,
    });
    writeln!(out, "{}", serde_json::to_string_pretty(&report)?)?;
    Ok(())
}

fn run_compare_encrypted_bench(
    preset_raw: &str,
    plain_path: &Path,
    plain_bytes: u64,
    build_summary: Option<&serde_json::Value>,
    iterations: usize,
    out: &mut impl Write,
) -> Result<()> {
    let plain_open_start = Instant::now();
    let plain_index = Index::open(plain_path)?;
    let plain_cold_open_ms = duration_ms(plain_open_start.elapsed());
    let doc_count = plain_index.doc_count();
    let term_count = plain_index.term_count();
    let (plain_simple, plain_typo) = measure_bench_suites(&plain_index, iterations)?;
    let plain_rss_mb = current_process_rss_mb();
    drop(plain_index);

    let plain_buf = fs::read(plain_path)?;
    let hkdf_key = SiltKey::generate_random()?;
    let hkdf_report = bench_encrypted_variant(
        &plain_buf,
        plain_bytes,
        &hkdf_key,
        "hkdf-sha256",
        iterations,
    )?;

    let argon2_key = SiltKey::from_passphrase("silt-benchmark-passphrase-2026".to_owned())?;
    let argon2_report =
        bench_encrypted_variant(&plain_buf, plain_bytes, &argon2_key, "argon2id", iterations)?;
    drop(plain_buf);

    let report = json!({
        "preset": preset_raw,
        "doc_count": doc_count,
        "term_count": term_count,
        "build": build_summary,
        "plaintext_mmap": {
            "silt_bytes": plain_bytes,
            "cold_open_ms": plain_cold_open_ms,
            "simple_filter_3facets": plain_simple,
            "typo_dist_1_2": plain_typo,
            "process_rss_mb": plain_rss_mb,
        },
        "encrypted_hkdf_sha256": hkdf_report,
        "encrypted_argon2id": argon2_report,
    });
    writeln!(out, "{}", serde_json::to_string_pretty(&report)?)?;
    Ok(())
}

fn bench_encrypted_variant(
    plain_buf: &[u8],
    plain_bytes: u64,
    key: &SiltKey,
    kdf_label: &str,
    iterations: usize,
) -> Result<serde_json::Value> {
    let enc_path = temp_bench_path();
    let enc_start = Instant::now();
    let encrypted = encrypt_silt_bytes(plain_buf, key)?;
    let enc_elapsed = enc_start.elapsed();
    let enc_bytes = u64::try_from(encrypted.len()).unwrap_or(0);
    fs::write(&enc_path, &encrypted)?;
    drop(encrypted);

    let open_start = Instant::now();
    let open_result = Index::open_with_key(&enc_path, key);
    let open_elapsed = open_start.elapsed();
    let _ = fs::remove_file(&enc_path);
    let index = open_result?;

    let (simple, typo) = measure_bench_suites(&index, iterations)?;
    let rss_mb = current_process_rss_mb();
    drop(index);

    let overhead_bytes = enc_bytes.saturating_sub(plain_bytes);
    let overhead_pct = if plain_bytes > 0 {
        ((u64_to_f64(overhead_bytes) / u64_to_f64(plain_bytes)) * 100.0 * 10_000.0).round()
            / 10_000.0
    } else {
        0.0
    };

    Ok(json!({
        "cipher": "xchacha20-poly1305",
        "kdf": kdf_label,
        "silt_bytes": enc_bytes,
        "overhead_bytes": overhead_bytes,
        "overhead_pct": overhead_pct,
        "encrypt_ms": duration_ms(enc_elapsed),
        "encrypt_mb_per_s": throughput_mb_per_s(plain_bytes, enc_elapsed),
        "cold_open_ms": duration_ms(open_elapsed),
        "decrypt_mb_per_s": throughput_mb_per_s(enc_bytes, open_elapsed),
        "simple_filter_3facets": simple,
        "typo_dist_1_2": typo,
        "process_rss_mb": rss_mb,
    }))
}

fn measure_bench_suites(
    index: &Index,
    iterations: usize,
) -> Result<(serde_json::Value, serde_json::Value)> {
    let simple_query = build_simple_bench_query();
    let typo_queries = build_typo_bench_queries();
    let mut scratch = SearchScratch::new();
    let (simple_p50_ms, simple_p99_ms, simple_wand) =
        measure_query_latencies(index, &[simple_query], iterations, &mut scratch)?;
    let (typo_p50_ms, typo_p99_ms, typo_wand) =
        measure_query_latencies(index, &typo_queries, iterations, &mut scratch)?;

    let simple = json!({
        "p50_ms": simple_p50_ms,
        "p99_ms": simple_p99_ms,
        "total_blocks_skipped": simple_wand.blocks_skipped,
        "total_blocks_decoded": simple_wand.blocks_decoded,
    });
    let typo = json!({
        "p50_ms": typo_p50_ms,
        "p99_ms": typo_p99_ms,
        "total_blocks_skipped": typo_wand.blocks_skipped,
        "total_blocks_decoded": typo_wand.blocks_decoded,
    });
    Ok((simple, typo))
}

fn throughput_mb_per_s(bytes: u64, elapsed: Duration) -> f64 {
    let secs = elapsed.as_secs_f64();
    if secs <= 0.0 {
        return 0.0;
    }
    let mib = u64_to_f64(bytes) / (1024.0 * 1024.0);
    (mib / secs * 10.0).round() / 10.0
}

fn build_simple_bench_query() -> Query {
    let mut filter = BTreeMap::new();
    filter.insert("category_id".to_owned(), FilterPredicate::In(vec![10]));
    filter.insert(
        "price_yen".to_owned(),
        FilterPredicate::Range(NumericRange {
            gte: Some(500.into()),
            lte: Some(5_000.into()),
            ..NumericRange::default()
        }),
    );
    Query {
        q: "まぐかっぷ 陶器".to_owned(),
        filter,
        facets: vec![
            "category_id".to_owned(),
            "brand_id".to_owned(),
            "color_id".to_owned(),
        ],
        limit: 20,
        ..Query::default()
    }
}

fn build_typo_bench_queries() -> Vec<Query> {
    ["mabcook", "まぐかっぶ", "wh-1000mx5"]
        .into_iter()
        .map(|q| Query {
            q: q.to_owned(),
            limit: 20,
            ..Query::default()
        })
        .collect()
}

fn measure_query_latencies(
    index: &Index,
    queries: &[Query],
    iterations: usize,
    scratch: &mut SearchScratch,
) -> Result<(f64, f64, WandStats)> {
    // Warmup OS page cache & lazy facet bitmap cache.
    for _ in 0..10 {
        for q in queries {
            let _ = index.search_with_stats(q, scratch)?;
        }
    }

    let mut samples_us = Vec::with_capacity(iterations);
    let mut agg_stats = WandStats::default();
    let q_count = queries.len().max(1);

    for iter_idx in 0..iterations {
        let Some(q) = queries.get(iter_idx.checked_rem(q_count).unwrap_or(0)) else {
            continue;
        };
        let t0 = Instant::now();
        let (_resp, stats) = index.search_with_stats(q, scratch)?;
        let elapsed_us = u64::try_from(t0.elapsed().as_micros()).unwrap_or(u64::MAX);
        samples_us.push(elapsed_us);
        agg_stats.blocks_skipped = agg_stats
            .blocks_skipped
            .saturating_add(stats.blocks_skipped);
        agg_stats.blocks_decoded = agg_stats
            .blocks_decoded
            .saturating_add(stats.blocks_decoded);
        agg_stats.docs_scored = agg_stats.docs_scored.saturating_add(stats.docs_scored);
    }

    samples_us.sort_unstable();
    let p50 = percentile_ms(&samples_us, 50);
    let p99 = percentile_ms(&samples_us, 99);
    Ok((p50, p99, agg_stats))
}

fn percentile_ms(sorted_us: &[u64], pct: usize) -> f64 {
    if sorted_us.is_empty() {
        return 0.0;
    }
    let idx = sorted_us.len().saturating_mul(pct).saturating_add(99) / 100;
    let clamped = idx.saturating_sub(1).min(sorted_us.len().saturating_sub(1));
    let us = sorted_us.get(clamped).copied().unwrap_or(0);
    (u64_to_f64(us) / 1000.0 * 1000.0).round() / 1000.0
}

fn duration_ms(dur: Duration) -> f64 {
    let us = u64::try_from(dur.as_micros()).unwrap_or(u64::MAX);
    (u64_to_f64(us) / 1000.0 * 1000.0).round() / 1000.0
}

fn current_process_rss_mb() -> Option<f64> {
    #[cfg(target_os = "linux")]
    if let Ok(status) = fs::read_to_string("/proc/self/status") {
        for line in status.lines() {
            if let Some(rest) = line.strip_prefix("RssAnon:")
                && let Some(kb_str) = rest.split_whitespace().next()
                && let Ok(kb) = kb_str.parse::<u64>()
            {
                return Some((u64_to_f64(kb) / 1024.0 * 100.0).round() / 100.0);
            }
        }
    }

    #[cfg(unix)]
    {
        let pid = std::process::id().to_string();
        let output = ProcessCommand::new("ps")
            .args(["-o", "rss=", "-p", &pid])
            .output()
            .ok()?;
        let text = String::from_utf8(output.stdout).ok()?;
        let kb = text.trim().parse::<u64>().ok()?;
        Some((u64_to_f64(kb) / 1024.0 * 100.0).round() / 100.0)
    }

    #[cfg(target_os = "windows")]
    {
        let filter = format!("PID eq {}", std::process::id());
        let output = ProcessCommand::new("tasklist")
            .args(["/FI", &filter, "/FO", "CSV", "/NH"])
            .output()
            .ok()?;
        if !output.status.success() {
            return None;
        }
        let text = String::from_utf8_lossy(&output.stdout);
        let kb = parse_tasklist_csv_rss_kb(&text)?;
        Some((u64_to_f64(kb) / 1024.0 * 100.0).round() / 100.0)
    }

    #[cfg(not(any(unix, target_os = "windows")))]
    {
        None
    }
}

/// Parses the 5th CSV column (`Mem Usage`, reported in KiB) from `tasklist /FO CSV /NH`.
#[cfg(any(target_os = "windows", test))]
fn parse_tasklist_csv_rss_kb(output: &str) -> Option<u64> {
    for line in output.lines() {
        let trimmed = line.trim();
        if !trimmed.starts_with('"') {
            continue;
        }
        // `tasklist /FO CSV /NH` emits 5 double-quoted fields:
        // "Image Name","PID","Session Name","Session#","Mem Usage"
        let mem_field = trimmed
            .strip_prefix('"')?
            .strip_suffix('"')?
            .split("\",\"")
            .nth(4)?;
        let digits: String = mem_field.chars().filter(char::is_ascii_digit).collect();
        if digits.is_empty() {
            return None;
        }
        return digits.parse::<u64>().ok();
    }
    None
}

fn temp_bench_path() -> PathBuf {
    let nanos = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map_or(0, |d| d.as_nanos());
    let pid = std::process::id();
    std::env::temp_dir().join(format!("silt_bench_{pid}_{nanos}.silt"))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parses_windows_tasklist_csv_memory_across_locales() {
        assert_eq!(
            parse_tasklist_csv_rss_kb("\"silt.exe\",\"4242\",\"Console\",\"1\",\"18,432 K\"\r\n"),
            Some(18_432)
        );
        assert_eq!(
            parse_tasklist_csv_rss_kb("\"silt.exe\",\"4242\",\"Console\",\"1\",\"18.432 K\"\r\n"),
            Some(18_432)
        );
        assert_eq!(
            parse_tasklist_csv_rss_kb(
                "\"silt.exe\",\"4242\",\"Console\",\"1\",\"18\u{a0}432 Ko\"\r\n"
            ),
            Some(18_432)
        );
        assert_eq!(
            parse_tasklist_csv_rss_kb(
                "INFO: No tasks are running which match the specified criteria.\r\n"
            ),
            None
        );
        assert_eq!(parse_tasklist_csv_rss_kb(""), None);
    }

    #[test]
    fn attributes_for_queries_alone_are_an_error_because_every_other_one_is_public() {
        let parses = |lists: &[&str]| {
            let args = ["silt", "serve", "catalog.silt"].iter().chain(lists);
            Cli::try_parse_from(args).is_ok()
        };
        assert!(parses(&[]));
        assert!(parses(&["--allowed-attributes", "title"]));
        assert!(!parses(&["--allowed-query-attributes", "sales"]));
        assert!(parses(&[
            "--allowed-query-attributes",
            "sales",
            "--allowed-attributes",
            "title"
        ]));
    }

    #[test]
    fn resolves_query_json_from_inline_stdin_and_file_with_bom() -> Result<()> {
        let mut empty_stdin = io::Cursor::new(Vec::<u8>::new());
        assert_eq!(
            resolve_query_json_input(Some(r#"{"q":"mug"}"#), None, &mut empty_stdin)?,
            r#"{"q":"mug"}"#
        );

        let mut bom_stdin = io::Cursor::new("\u{feff}{\"q\":\"まぐかっぷ\"}\r\n".as_bytes());
        assert_eq!(
            resolve_query_json_input(Some("-"), None, &mut bom_stdin)?.trim(),
            r#"{"q":"まぐかっぷ"}"#
        );

        let mut dash_file_stdin = io::Cursor::new(br#"{"q":"tea"}"#);
        assert_eq!(
            resolve_query_json_input(None, Some(Path::new("-")), &mut dash_file_stdin)?,
            r#"{"q":"tea"}"#
        );

        let query_path =
            std::env::temp_dir().join(format!("silt_cli_query_input_{}.json", std::process::id()));
        fs::write(&query_path, "\u{feff}{\"q\":\"陶器\",\"limit\":5}\r\n")?;
        let from_file = resolve_query_json_input(None, Some(&query_path), &mut empty_stdin)?;
        let _ = fs::remove_file(&query_path);
        assert_eq!(from_file.trim(), r#"{"q":"陶器","limit":5}"#);

        assert!(resolve_query_json_input(None, None, &mut empty_stdin).is_err());
        assert!(resolve_query_json_input(Some("{}"), Some(&query_path), &mut empty_stdin).is_err());
        Ok(())
    }
}
