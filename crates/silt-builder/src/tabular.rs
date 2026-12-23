#![forbid(unsafe_code)]
//! Tabular data importers and format dispatchers for `.csv`, `.tsv`, and spreadsheet files
//! (`.xlsx`, `.xls`, `.xlsb`, `.ods`).

use std::collections::{BTreeMap, HashMap};
use std::fs::File;
use std::io::BufReader;
use std::path::Path;

use calamine::{Data, Reader, open_workbook_auto};
use silt_engine::crypto::{SiltKey, encrypt_silt_bytes};
use silt_engine::{FastFieldKind, GeoPoint};

use crate::init::{
    InferredSchema, infer_schema_from_jsonl, infer_schema_from_sqlite,
    infer_schema_from_tabular_sample,
};
use crate::writer::{StagedFile, compile_documents, write_file_atomically};
use crate::{
    BuildDocument, BuildError, BuildHierarchicalField, BuildSchema, BuildStats, FacetFieldKind,
    FacetInput, FastFieldValue, GeoSource, HierarchicalSource, Result, SchemaConfig, compile_jsonl,
    compile_sqlite, parse_geo_point_from_str, parse_hierarchical_path_list, parse_int_list_str,
    parse_string_list_str, write_key_file_restricted,
};

/// Reserved `source.id_column` value that assigns 1-based sequential row numbers (`1, 2, 3, ...`)
/// as `external_id` for tabular or JSONL files without an integer primary key column.
pub const AUTO_ROW_ID_COLUMN: &str = "_row";

/// Maximum number of data rows inspected when inferring a starter schema from CSV/TSV/Excel.
const INFER_SAMPLE_ROWS: usize = 500;

/// Detected input source format for `silt init` and `silt build`.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum SourceFormat {
    /// SQLite database file (`.sqlite`, `.sqlite3`, `.db`, or default fallback).
    Sqlite,
    /// Newline-delimited JSON (`.jsonl`, `.ndjson`).
    Jsonl,
    /// Comma-separated values (`.csv`).
    Csv,
    /// Tab-separated values (`.tsv`, `.tab`).
    Tsv,
    /// Spreadsheet workbook (`.xlsx`, `.xls`, `.xlsb`, `.ods`).
    Spreadsheet,
}

impl SourceFormat {
    /// Detects the source format from a file path extension (case-insensitive).
    #[must_use]
    pub fn from_path(path: &Path) -> Self {
        let Some(ext) = path.extension().and_then(|e| e.to_str()) else {
            return Self::Sqlite;
        };
        match ext.to_ascii_lowercase().as_str() {
            "jsonl" | "ndjson" => Self::Jsonl,
            "csv" => Self::Csv,
            "tsv" | "tab" => Self::Tsv,
            "xlsx" | "xls" | "xlsb" | "ods" => Self::Spreadsheet,
            _ => Self::Sqlite,
        }
    }

    /// Returns a human-readable lowercase label for this format.
    #[must_use]
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::Sqlite => "sqlite",
            Self::Jsonl => "jsonl",
            Self::Csv => "csv",
            Self::Tsv => "tsv",
            Self::Spreadsheet => "spreadsheet",
        }
    }
}

/// Optional source extraction parameters shared by [`build_from_path`] and [`infer_schema_from_path`].
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct ImportOptions {
    /// SQLite table name to inspect (used by `infer_schema_from_path` on multi-table DBs).
    pub table: Option<String>,
    /// Worksheet name to read from `.xlsx` / `.xls` / `.xlsb` / `.ods` files (defaults to first sheet).
    pub sheet: Option<String>,
    /// Optional single-byte delimiter override for CSV/TSV files (e.g., `b','`, `b'\t'`, `b';'`).
    pub delimiter: Option<u8>,
    /// When `true` during schema inference, mark text fields `store = true` and include facet/fast
    /// fields in `fields.stored` so `silt serve` and `InstantSearch` can display attributes directly.
    pub store: bool,
}

/// Normalized cell value shared across CSV, TSV, and spreadsheet extractors.
#[derive(Debug, Clone, PartialEq)]
pub(crate) enum CellValue {
    Empty,
    Int(i64),
    Float(f64),
    Text(String),
    Bool(bool),
}

impl CellValue {
    pub(crate) fn from_csv_field(raw: &str) -> Self {
        if raw.trim().is_empty() {
            Self::Empty
        } else {
            Self::Text(raw.to_owned())
        }
    }

    fn from_calamine(cell: &Data) -> Self {
        match cell {
            Data::Empty | Data::Error(_) => Self::Empty,
            Data::Int(v) => Self::Int(*v),
            Data::Float(v) => {
                if v.is_finite()
                    && v.fract() == 0.0
                    && *v >= -9_007_199_254_740_992.0
                    && *v <= 9_007_199_254_740_992.0
                {
                    #[expect(
                        clippy::cast_possible_truncation,
                        reason = "value is checked to be finite, integral, and within exact f64/i64 integer bounds"
                    )]
                    let as_int = *v as i64;
                    Self::Int(as_int)
                } else {
                    Self::Float(*v)
                }
            }
            Data::String(s) => {
                if s.trim().is_empty() {
                    Self::Empty
                } else {
                    Self::Text(s.clone())
                }
            }
            Data::Bool(b) => Self::Bool(*b),
            Data::DateTime(dt) => Self::Float(dt.as_f64()),
            Data::DateTimeIso(s) | Data::DurationIso(s) => Self::Text(s.clone()),
        }
    }

    pub(crate) fn as_i64(&self) -> Option<i64> {
        match self {
            Self::Int(v) => Some(*v),
            Self::Float(v) => {
                if v.is_finite()
                    && v.fract() == 0.0
                    && *v >= -9_007_199_254_740_992.0
                    && *v <= 9_007_199_254_740_992.0
                {
                    #[expect(
                        clippy::cast_possible_truncation,
                        reason = "value is checked to be finite, integral, and within exact f64/i64 integer bounds"
                    )]
                    let as_int = *v as i64;
                    Some(as_int)
                } else {
                    None
                }
            }
            Self::Text(s) => parse_trimmed_i64(s),
            Self::Bool(b) => Some(i64::from(*b)),
            Self::Empty => None,
        }
    }

    pub(crate) fn as_f64(&self) -> Option<f64> {
        match self {
            Self::Int(v) => Some(i64_to_f64(*v)),
            Self::Float(v) => v.is_finite().then_some(*v),
            Self::Text(s) => parse_trimmed_f64(s),
            Self::Bool(b) => Some(if *b { 1.0 } else { 0.0 }),
            Self::Empty => None,
        }
    }

    fn into_text_string(self) -> String {
        match self {
            Self::Empty => String::new(),
            Self::Int(v) => v.to_string(),
            Self::Float(v) => v.to_string(),
            Self::Text(s) => s,
            Self::Bool(b) => b.to_string(),
        }
    }

    fn as_text_string(&self) -> String {
        match self {
            Self::Empty => String::new(),
            Self::Int(v) => v.to_string(),
            Self::Float(v) => v.to_string(),
            Self::Text(s) => s.clone(),
            Self::Bool(b) => b.to_string(),
        }
    }

    fn to_facet_input(&self, kind: FacetFieldKind) -> FacetInput {
        match kind {
            FacetFieldKind::Integer => FacetInput::from(self.as_i64()),
            FacetFieldKind::IntegerArray => match self {
                Self::Empty => FacetInput::None,
                Self::Int(v) => FacetInput::Int(*v),
                Self::Float(_) => FacetInput::from(self.as_i64()),
                Self::Text(s) => FacetInput::Ints(parse_tabular_int_list(s)),
                Self::Bool(b) => FacetInput::Int(i64::from(*b)),
            },
            FacetFieldKind::String => match self {
                Self::Empty => FacetInput::None,
                Self::Text(s) => {
                    let trimmed = s.trim();
                    if trimmed.is_empty() {
                        FacetInput::None
                    } else {
                        FacetInput::Str(trimmed.to_owned())
                    }
                }
                other => FacetInput::Str(other.as_text_string()),
            },
            FacetFieldKind::StringArray => match self {
                Self::Empty => FacetInput::None,
                Self::Text(s) => FacetInput::Strs(parse_tabular_string_list(s)),
                other => FacetInput::Str(other.as_text_string()),
            },
        }
    }

    fn to_fast_value(&self, kind: FastFieldKind) -> FastFieldValue {
        match kind {
            FastFieldKind::I64 => FastFieldValue::I64(self.as_i64().unwrap_or(0)),
            FastFieldKind::U32 => {
                let raw = self.as_i64().unwrap_or(0);
                FastFieldValue::U32(u32::try_from(raw).unwrap_or(0))
            }
            FastFieldKind::F32 | FastFieldKind::F64 => {
                FastFieldValue::F64(self.as_f64().unwrap_or(0.0))
            }
        }
    }

    fn to_stored_json(&self, numeric_hint: Option<NumericHint>) -> Option<serde_json::Value> {
        match self {
            Self::Empty => None,
            Self::Int(v) => Some(serde_json::Value::from(*v)),
            Self::Float(v) => serde_json::Number::from_f64(*v).map(serde_json::Value::Number),
            Self::Bool(b) => Some(serde_json::Value::Bool(*b)),
            Self::Text(s) => {
                let trimmed = s.trim();
                if trimmed.is_empty() {
                    return None;
                }
                match numeric_hint {
                    Some(NumericHint::Integer) => {
                        if let Some(n) = parse_trimmed_i64(trimmed) {
                            return Some(serde_json::Value::from(n));
                        }
                    }
                    Some(NumericHint::Float) => {
                        if let Some(f) = parse_trimmed_f64(trimmed)
                            && let Some(num) = serde_json::Number::from_f64(f)
                        {
                            return Some(serde_json::Value::Number(num));
                        }
                    }
                    Some(NumericHint::StringArray) => {
                        let list = parse_tabular_string_list(trimmed);
                        return Some(serde_json::Value::Array(
                            list.into_iter().map(serde_json::Value::String).collect(),
                        ));
                    }
                    Some(NumericHint::IntegerArray) => {
                        let list = parse_tabular_int_list(trimmed);
                        return Some(serde_json::Value::Array(
                            list.into_iter().map(serde_json::Value::from).collect(),
                        ));
                    }
                    None => {}
                }
                Some(serde_json::Value::String(s.clone()))
            }
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum NumericHint {
    Integer,
    Float,
    StringArray,
    IntegerArray,
}

/// Parses a CLI or `schema.toml` delimiter string into a single ASCII byte.
///
/// Accepts `","`, `"\t"`, `"\\t"`, `"tab"`, `";"`, `"|"`, or any single ASCII character.
///
/// # Errors
/// Returns [`BuildError::InvalidSchema`] if the delimiter string is empty or not a single ASCII byte.
pub fn parse_delimiter_str(raw: &str) -> Result<u8> {
    if raw.eq_ignore_ascii_case("tab") || raw == "\\t" {
        return Ok(b'\t');
    }
    let bytes = raw.as_bytes();
    if bytes.len() == 1
        && let Some(&b) = bytes.first()
        && b.is_ascii()
    {
        return Ok(b);
    }
    Err(BuildError::InvalidSchema(format!(
        "invalid delimiter `{raw}` (expected a single ASCII character such as `,`, `;`, `|`, or `\\t`)"
    )))
}

/// Extracts documents from a `.csv` file and writes a `.silt` snapshot atomically.
///
/// # Errors
/// Returns [`BuildError`] on I/O, CSV parse errors, missing columns, or index build failures.
pub fn build_from_csv(
    config: &SchemaConfig,
    csv_path: impl AsRef<Path>,
    out_path: impl AsRef<Path>,
) -> Result<BuildStats> {
    build_from_delimited(config, csv_path, b',', out_path)
}

/// Extracts documents from a `.tsv` (tab-separated) file and writes a `.silt` snapshot atomically.
///
/// # Errors
/// Returns [`BuildError`] on I/O, TSV parse errors, missing columns, or index build failures.
pub fn build_from_tsv(
    config: &SchemaConfig,
    tsv_path: impl AsRef<Path>,
    out_path: impl AsRef<Path>,
) -> Result<BuildStats> {
    build_from_delimited(config, tsv_path, b'\t', out_path)
}

/// Extracts documents from a delimited text file (`.csv`, `.tsv`, or custom ASCII delimiter)
/// and writes a `.silt` snapshot atomically.
///
/// # Errors
/// Returns [`BuildError`] on I/O, parse errors, missing required columns, or index build failures.
pub fn build_from_delimited(
    config: &SchemaConfig,
    path: impl AsRef<Path>,
    delimiter: u8,
    out_path: impl AsRef<Path>,
) -> Result<BuildStats> {
    let (bytes, stats) = compile_delimited(config, path.as_ref(), delimiter)?;
    write_file_atomically(out_path.as_ref(), &bytes)?;
    Ok(stats)
}

fn compile_delimited(
    config: &SchemaConfig,
    path: &Path,
    delimiter: u8,
) -> Result<(Vec<u8>, BuildStats)> {
    let schema = BuildSchema::from_config(config)?;
    let file = File::open(path)?;
    let mut reader = csv::ReaderBuilder::new()
        .delimiter(delimiter)
        .has_headers(true)
        .flexible(true)
        .from_reader(BufReader::new(file));

    let raw_headers = reader.headers()?.clone();
    let headers = normalize_headers(raw_headers.iter());
    let plan = TabularColumnPlan::resolve(config, &schema, &headers)?;

    let mut record = csv::StringRecord::new();
    let mut row_num = 0_usize;
    let docs = std::iter::from_fn(|| {
        loop {
            match reader.read_record(&mut record) {
                Ok(true) if record.iter().all(|f| f.trim().is_empty()) => {}
                Ok(true) => {
                    row_num = row_num.saturating_add(1);
                    let cells: Vec<CellValue> =
                        record.iter().map(CellValue::from_csv_field).collect();
                    return Some(plan.extract_document(row_num, &cells));
                }
                Ok(false) => return None,
                Err(err) => return Some(Err(err.into())),
            }
        }
    });
    compile_documents(&schema, docs)
}

/// Extracts documents from an Excel / `OpenDocument` spreadsheet (`.xlsx`, `.xls`, `.xlsb`, `.ods`)
/// and writes a `.silt` snapshot atomically.
///
/// When `sheet` is `None`, reads the worksheet configured in `config.source.sheet`, or the first
/// worksheet in the workbook.
///
/// # Errors
/// Returns [`BuildError`] if the workbook cannot be opened, the sheet is missing, required columns
/// are missing, or index compilation fails.
pub fn build_from_xlsx(
    config: &SchemaConfig,
    xlsx_path: impl AsRef<Path>,
    sheet: Option<&str>,
    out_path: impl AsRef<Path>,
) -> Result<BuildStats> {
    let (bytes, stats) = compile_xlsx(config, xlsx_path.as_ref(), sheet)?;
    write_file_atomically(out_path.as_ref(), &bytes)?;
    Ok(stats)
}

fn compile_xlsx(
    config: &SchemaConfig,
    xlsx_path: &Path,
    sheet: Option<&str>,
) -> Result<(Vec<u8>, BuildStats)> {
    let schema = BuildSchema::from_config(config)?;
    let requested_sheet = sheet.or(config.source.sheet.as_deref());
    let (_sheet_name, headers, rows) = read_spreadsheet_rows(xlsx_path, requested_sheet)?;
    let plan = TabularColumnPlan::resolve(config, &schema, &headers)?;

    let docs = rows
        .into_iter()
        .enumerate()
        .map(|(idx, cells)| plan.extract_document(idx.saturating_add(1), &cells));
    compile_documents(&schema, docs)
}

/// Auto-detects the source format from `source_path` and compiles a `.silt` snapshot atomically.
///
/// Supports SQLite (`.sqlite`, `.db`), JSONL (`.jsonl`, `.ndjson`), CSV (`.csv`), TSV
/// (`.tsv`, `.tab`), and spreadsheets (`.xlsx`, `.xls`, `.xlsb`, `.ods`).
///
/// # Errors
/// Returns [`BuildError`] on format/option errors, extraction failures, or build errors.
pub fn build_from_path(
    config: &SchemaConfig,
    source_path: impl AsRef<Path>,
    options: &ImportOptions,
    out_path: impl AsRef<Path>,
) -> Result<BuildStats> {
    let (bytes, stats) = compile_path(config, source_path.as_ref(), options)?;
    write_file_atomically(out_path.as_ref(), &bytes)?;
    Ok(stats)
}

/// Compiles like [`build_from_path`] and encrypts in memory, so that plaintext never touches disk.
///
/// `key_out` receives the raw key of the new file. It is written once the encrypted index is on disk
/// and just before that replaces the file at `out_path`, so a failure leaves neither an index without
/// its key nor a new key next to an old index.
///
/// # Errors
/// Returns [`BuildError`] like [`build_from_path`], and if encryption fails or `key_out` cannot be
/// written.
pub fn build_from_path_encrypted(
    config: &SchemaConfig,
    source_path: impl AsRef<Path>,
    options: &ImportOptions,
    key: &SiltKey,
    key_out: Option<&Path>,
    out_path: impl AsRef<Path>,
) -> Result<BuildStats> {
    let (plain, mut stats) = compile_path(config, source_path.as_ref(), options)?;
    let encrypted = encrypt_silt_bytes(&plain, key)?;
    drop(plain);
    stats.file_bytes = u64::try_from(encrypted.len()).unwrap_or(u64::MAX);

    let staged = StagedFile::write(out_path.as_ref(), &encrypted)?;
    if let Some(key_out) = key_out {
        write_key_file_restricted(key_out, key)?;
    }
    staged.commit()?;
    Ok(stats)
}

fn compile_path(
    config: &SchemaConfig,
    path: &Path,
    options: &ImportOptions,
) -> Result<(Vec<u8>, BuildStats)> {
    let format = SourceFormat::from_path(path);
    match format {
        SourceFormat::Sqlite => compile_sqlite(config, path),
        SourceFormat::Jsonl => compile_jsonl(config, path),
        SourceFormat::Csv | SourceFormat::Tsv => {
            let delimiter = resolve_delimiter(format, options, config)?;
            compile_delimited(config, path, delimiter)
        }
        SourceFormat::Spreadsheet => {
            let sheet = options.sheet.as_deref().or(config.source.sheet.as_deref());
            compile_xlsx(config, path, sheet)
        }
    }
}

/// Inspects a `.csv` file and infers a starter [`InferredSchema`].
///
/// # Errors
/// Returns [`BuildError`] on I/O, CSV parse errors, or missing headers/text columns.
pub fn infer_schema_from_csv(csv_path: impl AsRef<Path>) -> Result<InferredSchema> {
    infer_schema_from_delimited(csv_path, b',')
}

/// Inspects a `.tsv` (tab-separated) file and infers a starter [`InferredSchema`].
///
/// # Errors
/// Returns [`BuildError`] on I/O, TSV parse errors, or missing headers/text columns.
pub fn infer_schema_from_tsv(tsv_path: impl AsRef<Path>) -> Result<InferredSchema> {
    infer_schema_from_delimited(tsv_path, b'\t')
}

/// Inspects up to the first 500 rows of a delimited text file and infers a starter [`InferredSchema`].
///
/// # Errors
/// Returns [`BuildError`] on I/O, parse errors, empty headers, or missing text columns.
pub fn infer_schema_from_delimited(
    path: impl AsRef<Path>,
    delimiter: u8,
) -> Result<InferredSchema> {
    let file = File::open(path.as_ref())?;
    let mut reader = csv::ReaderBuilder::new()
        .delimiter(delimiter)
        .has_headers(true)
        .flexible(true)
        .from_reader(BufReader::new(file));

    let raw_headers = reader.headers()?.clone();
    let headers = normalize_headers(raw_headers.iter());
    if headers.is_empty() {
        return Err(BuildError::InvalidSchema(
            "CSV/TSV file has no header row".to_owned(),
        ));
    }

    let mut sample_rows = Vec::new();
    let mut record = csv::StringRecord::new();
    while sample_rows.len() < INFER_SAMPLE_ROWS && reader.read_record(&mut record)? {
        if record.iter().all(|f| f.trim().is_empty()) {
            continue;
        }
        let cells: Vec<CellValue> = record.iter().map(CellValue::from_csv_field).collect();
        sample_rows.push(cells);
    }

    let default_delim = if SourceFormat::from_path(path.as_ref()) == SourceFormat::Tsv {
        b'\t'
    } else {
        b','
    };
    let explicit_delim = (delimiter != default_delim).then(|| format_delimiter(delimiter));

    infer_schema_from_tabular_sample("csv", &headers, &sample_rows, explicit_delim, None, false)
}

/// Inspects an Excel / `OpenDocument` spreadsheet (`.xlsx`, `.xls`, `.xlsb`, `.ods`) and infers a
/// starter [`InferredSchema`].
///
/// # Errors
/// Returns [`BuildError`] if the workbook/sheet cannot be opened or contains no indexable text columns.
pub fn infer_schema_from_xlsx(
    xlsx_path: impl AsRef<Path>,
    sheet: Option<&str>,
) -> Result<InferredSchema> {
    let (sheet_name, headers, rows) = read_spreadsheet_rows(xlsx_path.as_ref(), sheet)?;
    let sample_len = rows.len().min(INFER_SAMPLE_ROWS);
    let sample = rows.get(..sample_len).unwrap_or(&[]);
    let explicit_sheet = sheet.map(|_| sheet_name);

    infer_schema_from_tabular_sample("xlsx", &headers, sample, None, explicit_sheet, false)
}

/// Auto-detects the format of `source_path` and infers a starter [`InferredSchema`].
///
/// Supports SQLite, JSONL, CSV, TSV, and spreadsheets (`.xlsx`, `.xls`, `.xlsb`, `.ods`).
///
/// # Errors
/// Returns [`BuildError`] if the source cannot be inspected or yields no valid schema.
pub fn infer_schema_from_path(
    source_path: impl AsRef<Path>,
    options: &ImportOptions,
) -> Result<InferredSchema> {
    let path = source_path.as_ref();
    let format = SourceFormat::from_path(path);
    let inferred = match format {
        SourceFormat::Sqlite => infer_schema_from_sqlite(path, options.table.as_deref())?,
        SourceFormat::Jsonl => infer_schema_from_jsonl(path)?,
        SourceFormat::Csv => {
            let delim = options.delimiter.unwrap_or(b',');
            infer_schema_from_delimited(path, delim)?
        }
        SourceFormat::Tsv => {
            let delim = options.delimiter.unwrap_or(b'\t');
            infer_schema_from_delimited(path, delim)?
        }
        SourceFormat::Spreadsheet => infer_schema_from_xlsx(path, options.sheet.as_deref())?,
    };
    Ok(inferred.with_stored(options.store))
}

fn resolve_delimiter(
    format: SourceFormat,
    options: &ImportOptions,
    config: &SchemaConfig,
) -> Result<u8> {
    if let Some(delim) = options.delimiter {
        return Ok(delim);
    }
    if let Some(raw) = config.source.delimiter.as_deref() {
        return parse_delimiter_str(raw);
    }
    Ok(match format {
        SourceFormat::Tsv => b'\t',
        _ => b',',
    })
}

fn format_delimiter(delimiter: u8) -> String {
    if delimiter == b'\t' {
        "\\t".to_owned()
    } else {
        char::from(delimiter).to_string()
    }
}

fn read_spreadsheet_rows(
    path: &Path,
    requested_sheet: Option<&str>,
) -> Result<(String, Vec<String>, Vec<Vec<CellValue>>)> {
    let mut workbook = open_workbook_auto(path).map_err(|err| {
        BuildError::Spreadsheet(format!("failed to open `{}`: {err}", path.display()))
    })?;
    let sheet_names = workbook.sheet_names();
    if sheet_names.is_empty() {
        return Err(BuildError::Spreadsheet(format!(
            "workbook `{}` contains no worksheets",
            path.display()
        )));
    }

    let selected_sheet = match requested_sheet {
        Some(name) => {
            if !sheet_names.iter().any(|s| s == name) {
                return Err(BuildError::Spreadsheet(format!(
                    "worksheet `{name}` not found (available sheets: {})",
                    sheet_names.join(", ")
                )));
            }
            name.to_owned()
        }
        None => sheet_names
            .into_iter()
            .next()
            .ok_or_else(|| BuildError::Spreadsheet("workbook contains no worksheets".to_owned()))?,
    };

    let range = workbook.worksheet_range(&selected_sheet).map_err(|err| {
        BuildError::Spreadsheet(format!(
            "failed to read worksheet `{selected_sheet}`: {err}"
        ))
    })?;

    let mut iter = range.rows();
    let mut headers = Vec::new();
    for row in iter.by_ref() {
        if row.iter().all(is_empty_calamine_cell) {
            continue;
        }
        let raw_strs: Vec<String> = row
            .iter()
            .map(|cell| CellValue::from_calamine(cell).into_text_string())
            .collect();
        headers = normalize_headers(raw_strs.iter().map(String::as_str));
        break;
    }

    if headers.is_empty() {
        return Err(BuildError::InvalidSchema(format!(
            "worksheet `{selected_sheet}` has no header row"
        )));
    }

    let mut rows = Vec::new();
    for row in iter {
        if row.iter().all(is_empty_calamine_cell) {
            continue;
        }
        let cells: Vec<CellValue> = row.iter().map(CellValue::from_calamine).collect();
        rows.push(cells);
    }

    Ok((selected_sheet, headers, rows))
}

fn is_empty_calamine_cell(cell: &Data) -> bool {
    match cell {
        Data::Empty => true,
        Data::String(s) => s.trim().is_empty(),
        _ => false,
    }
}

fn normalize_headers<'a>(raw: impl Iterator<Item = &'a str>) -> Vec<String> {
    raw.enumerate()
        .map(|(idx, cell)| {
            let stripped = if idx == 0 {
                cell.strip_prefix('\u{feff}').unwrap_or(cell)
            } else {
                cell
            };
            stripped.trim().to_owned()
        })
        .collect()
}

#[derive(Debug)]
enum TabularHierSource {
    Columns(Vec<usize>),
    Path {
        col_idx: usize,
        source_separator: String,
    },
}

#[derive(Debug)]
enum TabularGeoSource {
    Object(usize),
    Columns { lat_idx: usize, lng_idx: usize },
}

#[derive(Debug)]
struct TabularColumnPlan {
    id_col: Option<usize>,
    id_col_name: String,
    text_cols: Vec<usize>,
    facet_cols: Vec<(usize, FacetFieldKind)>,
    hier_plans: Vec<(BuildHierarchicalField, TabularHierSource)>,
    total_facet_count: usize,
    fast_cols: Vec<(usize, FastFieldKind)>,
    geo_plan: Option<(TabularGeoSource, bool)>,
    stored_cols: Vec<(usize, String, Option<NumericHint>)>,
}

impl TabularColumnPlan {
    fn resolve(config: &SchemaConfig, schema: &BuildSchema, headers: &[String]) -> Result<Self> {
        let mut index_by_name: HashMap<&str, usize> = HashMap::with_capacity(headers.len());
        for (idx, name) in headers.iter().enumerate() {
            if !name.is_empty() {
                index_by_name.entry(name.as_str()).or_insert(idx);
            }
        }

        let id_col = if config.source.id_column == AUTO_ROW_ID_COLUMN {
            None
        } else {
            let idx = index_by_name
                .get(config.source.id_column.as_str())
                .copied()
                .ok_or_else(|| {
                    BuildError::InvalidSchema(format!(
                        "id_column `{}` not found in tabular headers (available: {})",
                        config.source.id_column,
                        headers.join(", ")
                    ))
                })?;
            Some(idx)
        };

        let mut text_cols = Vec::with_capacity(schema.text_fields.len());
        for tf in &schema.text_fields {
            let idx = index_by_name
                .get(tf.name.as_str())
                .copied()
                .ok_or_else(|| {
                    BuildError::InvalidSchema(format!(
                        "text field column `{}` not found in tabular headers (available: {})",
                        tf.name,
                        headers.join(", ")
                    ))
                })?;
            text_cols.push(idx);
        }

        let (facet_cols, mut hints) = resolve_tabular_explicit_facets(
            schema.explicit_facet_fields(),
            &index_by_name,
            headers,
        )?;
        let hier_plans = resolve_tabular_hierarchical_plans(schema, &index_by_name, headers)?;

        let mut fast_cols = Vec::with_capacity(schema.fast_fields.len());
        for col in &schema.fast_fields {
            let idx = index_by_name
                .get(col.name.as_str())
                .copied()
                .ok_or_else(|| {
                    BuildError::InvalidSchema(format!(
                        "fast field column `{}` not found in tabular headers (available: {})",
                        col.name,
                        headers.join(", ")
                    ))
                })?;
            fast_cols.push((idx, col.kind));
            let hint = match col.kind {
                FastFieldKind::I64 | FastFieldKind::U32 => NumericHint::Integer,
                FastFieldKind::F32 | FastFieldKind::F64 => NumericHint::Float,
            };
            hints.insert(col.name.as_str(), hint);
        }

        let geo_plan = resolve_tabular_geo_plan(schema, &index_by_name, headers)?;

        let mut stored_cols = Vec::with_capacity(schema.stored_fields.len());
        for name in &schema.stored_fields {
            if schema.is_synthesized_stored_field(name) {
                continue;
            }
            let idx = index_by_name.get(name.as_str()).copied().ok_or_else(|| {
                BuildError::InvalidSchema(format!(
                    "stored field column `{name}` not found in tabular headers (available: {})",
                    headers.join(", ")
                ))
            })?;
            let hint = hints.get(name.as_str()).copied();
            stored_cols.push((idx, name.clone(), hint));
        }

        Ok(Self {
            id_col,
            id_col_name: config.source.id_column.clone(),
            text_cols,
            facet_cols,
            hier_plans,
            total_facet_count: schema.facet_fields.len(),
            fast_cols,
            geo_plan,
            stored_cols,
        })
    }

    fn extract_document(&self, row_num: usize, cells: &[CellValue]) -> Result<BuildDocument> {
        let external_id = match self.id_col {
            Some(idx) => cells.get(idx).and_then(CellValue::as_i64).ok_or_else(|| {
                BuildError::InvalidSchema(format!(
                    "row {row_num} missing or non-integer id_column `{}`",
                    self.id_col_name
                ))
            })?,
            None => i64::try_from(row_num).map_err(|_| {
                BuildError::InvalidSchema("tabular row count exceeds i64::MAX".to_owned())
            })?,
        };

        let mut text_fields = Vec::with_capacity(self.text_cols.len());
        for &idx in &self.text_cols {
            let text = cells
                .get(idx)
                .map_or_else(String::new, CellValue::as_text_string);
            text_fields.push(text);
        }

        let mut facet_values = Vec::with_capacity(self.total_facet_count);
        for &(idx, kind) in &self.facet_cols {
            let val = cells
                .get(idx)
                .map_or(FacetInput::None, |cell| cell.to_facet_input(kind));
            facet_values.push(val);
        }

        let mut stored_fields = BTreeMap::new();
        for (idx, name, hint) in &self.stored_cols {
            if let Some(cell) = cells.get(*idx)
                && let Some(json_val) = cell.to_stored_json(*hint)
            {
                stored_fields.insert(name.clone(), json_val);
            }
        }

        for (hf, source) in &self.hier_plans {
            let levels = match source {
                TabularHierSource::Columns(indices) => {
                    let owned: Vec<Option<String>> = indices
                        .iter()
                        .map(|&idx| {
                            cells.get(idx).and_then(|c| {
                                let s = c.as_text_string();
                                let trimmed = s.trim();
                                if trimmed.is_empty() {
                                    None
                                } else {
                                    Some(trimmed.to_owned())
                                }
                            })
                        })
                        .collect();
                    let refs: Vec<Option<&str>> = owned.iter().map(Option::as_deref).collect();
                    hf.expand_column_values(&refs)
                }
                TabularHierSource::Path {
                    col_idx,
                    source_separator,
                } => {
                    let paths = cells
                        .get(*col_idx)
                        .map_or_default(|c| parse_hierarchical_path_list(&c.as_text_string()));
                    hf.expand_path_strings(&paths, source_separator)
                }
            };
            if hf.store
                && let Some(nested) = hf.build_stored_object(&levels)
            {
                stored_fields.insert(hf.name.clone(), nested);
            }
            facet_values.extend(levels);
        }

        let mut fast_values = Vec::with_capacity(self.fast_cols.len());
        for &(idx, kind) in &self.fast_cols {
            let val = cells.get(idx).map_or_else(
                || CellValue::Empty.to_fast_value(kind),
                |cell| cell.to_fast_value(kind),
            );
            fast_values.push(val);
        }

        let geo = extract_tabular_geo(self.geo_plan.as_ref(), cells, &mut stored_fields);

        Ok(BuildDocument {
            external_id,
            text_fields,
            facet_values,
            fast_values,
            stored_fields,
            geo,
        })
    }
}

fn resolve_tabular_geo_plan(
    schema: &BuildSchema,
    index_by_name: &HashMap<&str, usize>,
    headers: &[String],
) -> Result<Option<(TabularGeoSource, bool)>> {
    let Some(ref gf) = schema.geo_field else {
        return Ok(None);
    };
    let src = match &gf.source {
        GeoSource::Object(col) => {
            let idx = index_by_name.get(col.as_str()).copied().ok_or_else(|| {
                BuildError::InvalidSchema(format!(
                    "geo source column `{col}` not found in tabular headers (available: {})",
                    headers.join(", ")
                ))
            })?;
            TabularGeoSource::Object(idx)
        }
        GeoSource::Columns { lat, lng } => {
            let lat_idx = index_by_name.get(lat.as_str()).copied().ok_or_else(|| {
                BuildError::InvalidSchema(format!(
                    "geo lat column `{lat}` not found in tabular headers (available: {})",
                    headers.join(", ")
                ))
            })?;
            let lng_idx = index_by_name.get(lng.as_str()).copied().ok_or_else(|| {
                BuildError::InvalidSchema(format!(
                    "geo lng column `{lng}` not found in tabular headers (available: {})",
                    headers.join(", ")
                ))
            })?;
            TabularGeoSource::Columns { lat_idx, lng_idx }
        }
    };
    Ok(Some((src, gf.store)))
}

fn extract_tabular_geo(
    geo_plan: Option<&(TabularGeoSource, bool)>,
    cells: &[CellValue],
    stored_fields: &mut BTreeMap<String, serde_json::Value>,
) -> Option<GeoPoint> {
    let (src, store_geo) = geo_plan?;
    let pt = match src {
        TabularGeoSource::Object(idx) => cells
            .get(*idx)
            .and_then(|c| parse_geo_point_from_str(&c.as_text_string())),
        TabularGeoSource::Columns { lat_idx, lng_idx } => {
            let la = cells.get(*lat_idx).and_then(CellValue::as_f64)?;
            let lo = cells.get(*lng_idx).and_then(CellValue::as_f64)?;
            let p = GeoPoint::new(la, lo);
            p.is_valid().then_some(p)
        }
    };
    if *store_geo && let Some(p) = pt {
        stored_fields.insert(
            "_geoloc".to_owned(),
            serde_json::json!({ "lat": p.lat, "lng": p.lng }),
        );
    }
    pt
}

type ResolvedTabularFacets<'a> = (Vec<(usize, FacetFieldKind)>, HashMap<&'a str, NumericHint>);

fn resolve_tabular_explicit_facets<'a>(
    explicit_facets: &'a [crate::BuildFacetField],
    index_by_name: &HashMap<&str, usize>,
    headers: &[String],
) -> Result<ResolvedTabularFacets<'a>> {
    let mut facet_cols = Vec::with_capacity(explicit_facets.len());
    let mut hints: HashMap<&'a str, NumericHint> = HashMap::new();
    for ff in explicit_facets {
        let idx = index_by_name
            .get(ff.name.as_str())
            .copied()
            .ok_or_else(|| {
                BuildError::InvalidSchema(format!(
                    "facet field column `{}` not found in tabular headers (available: {})",
                    ff.name,
                    headers.join(", ")
                ))
            })?;
        facet_cols.push((idx, ff.kind));
        let hint = match ff.kind {
            FacetFieldKind::Integer => Some(NumericHint::Integer),
            FacetFieldKind::IntegerArray => Some(NumericHint::IntegerArray),
            FacetFieldKind::String => None,
            FacetFieldKind::StringArray => Some(NumericHint::StringArray),
        };
        if let Some(h) = hint {
            hints.insert(ff.name.as_str(), h);
        }
    }
    Ok((facet_cols, hints))
}

fn resolve_tabular_hierarchical_plans(
    schema: &BuildSchema,
    index_by_name: &HashMap<&str, usize>,
    headers: &[String],
) -> Result<Vec<(BuildHierarchicalField, TabularHierSource)>> {
    let mut hier_plans = Vec::with_capacity(schema.hierarchical_fields.len());
    for hf in &schema.hierarchical_fields {
        let resolved = match &hf.source {
            HierarchicalSource::Columns(cols) => {
                let mut indices = Vec::with_capacity(cols.len());
                for col in cols {
                    let idx = index_by_name.get(col.as_str()).copied().ok_or_else(|| {
                        BuildError::InvalidSchema(format!(
                            "hierarchical `{}` column `{col}` not found in tabular headers (available: {})",
                            hf.name,
                            headers.join(", ")
                        ))
                    })?;
                    indices.push(idx);
                }
                TabularHierSource::Columns(indices)
            }
            HierarchicalSource::Path {
                column,
                source_separator,
            } => {
                let idx = index_by_name.get(column.as_str()).copied().ok_or_else(|| {
                    BuildError::InvalidSchema(format!(
                        "hierarchical `{}` source column `{column}` not found in tabular headers (available: {})",
                        hf.name,
                        headers.join(", ")
                    ))
                })?;
                TabularHierSource::Path {
                    col_idx: idx,
                    source_separator: source_separator.clone(),
                }
            }
        };
        hier_plans.push((hf.clone(), resolved));
    }
    Ok(hier_plans)
}

fn parse_trimmed_i64(raw: &str) -> Option<i64> {
    let trimmed = raw.trim();
    if trimmed.is_empty() {
        return None;
    }
    trimmed.parse::<i64>().ok()
}

fn parse_trimmed_f64(raw: &str) -> Option<f64> {
    let trimmed = raw.trim();
    if trimmed.is_empty() {
        return None;
    }
    trimmed.parse::<f64>().ok().filter(|v| v.is_finite())
}

fn parse_tabular_string_list(raw: &str) -> Vec<String> {
    let trimmed = raw.trim();
    if trimmed.is_empty() {
        return Vec::new();
    }
    if trimmed.starts_with('[') {
        return parse_string_list_str(trimmed);
    }
    let sep = if trimmed.contains('|') {
        '|'
    } else if trimmed.contains(';') {
        ';'
    } else {
        ','
    };
    trimmed
        .split(sep)
        .map(|s| s.trim().to_owned())
        .filter(|s| !s.is_empty())
        .collect()
}

fn parse_tabular_int_list(raw: &str) -> Vec<i64> {
    let trimmed = raw.trim();
    if trimmed.is_empty() {
        return Vec::new();
    }
    if trimmed.starts_with('[') {
        return parse_int_list_str(trimmed);
    }
    let sep = if trimmed.contains('|') {
        '|'
    } else if trimmed.contains(';') {
        ';'
    } else {
        ','
    };
    trimmed
        .split(sep)
        .filter_map(|s| s.trim().parse::<i64>().ok())
        .collect()
}

fn i64_to_f64(value: i64) -> f64 {
    i32::try_from(value).map_or_else(
        |_| {
            #[expect(
                clippy::cast_precision_loss,
                reason = "tabular numeric f64 representation tolerates rounding above 2^53"
            )]
            let v = value as f64;
            v
        },
        f64::from,
    )
}
