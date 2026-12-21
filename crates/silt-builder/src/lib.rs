#![forbid(unsafe_code)]
//! Offline `.silt` index builder, TOML schema definitions, and SQLite/JSONL/CSV/TSV/Excel extractors.

use std::collections::BTreeMap;
use std::fs::File;
use std::io::{BufRead, BufReader};
use std::path::Path;

use rusqlite::{Connection, OpenFlags, params};
use serde::{Deserialize, Serialize};
use silt_engine::{
    BoostNorm, CatalogPreset, FastFieldKind, MerchandisingRule, SyntheticCatalogIter,
};
use thiserror::Error;

pub mod init;
pub mod tabular;
pub mod writer;

pub use init::{InferredSchema, SchemaTemplate, infer_schema_from_jsonl, infer_schema_from_sqlite};
pub use tabular::{
    AUTO_ROW_ID_COLUMN, ImportOptions, SourceFormat, build_from_csv, build_from_delimited,
    build_from_path, build_from_tsv, build_from_xlsx, infer_schema_from_csv,
    infer_schema_from_delimited, infer_schema_from_path, infer_schema_from_tsv,
    infer_schema_from_xlsx, parse_delimiter_str,
};
pub use writer::{
    BuildDocument, BuildFacetField, BuildFastField, BuildSchema, BuildStats, BuildTextField,
    FacetFieldKind, FacetInput, FastFieldValue, build_iter_to_bytes, build_iter_to_bytes_encrypted,
    build_iter_to_file, build_iter_to_file_encrypted, build_to_bytes, build_to_bytes_encrypted,
    build_to_file, build_to_file_encrypted, default_key_path_for, encrypt_silt_file_atomically,
    write_key_file_restricted,
};

/// Convenience result alias for `silt-builder`.
pub type Result<T> = std::result::Result<T, BuildError>;

/// Errors returned during offline index compilation.
#[derive(Debug, Error)]
pub enum BuildError {
    /// Underlying filesystem I/O error.
    #[error("I/O error: {0}")]
    Io(#[from] std::io::Error),

    /// Invalid TOML schema configuration.
    #[error("schema parse error: {0}")]
    SchemaParse(#[from] toml::de::Error),

    /// Source SQLite query failure.
    #[error("sqlite source error: {0}")]
    Sqlite(#[from] rusqlite::Error),

    /// JSON serialization or JSONL source parse error.
    #[error("JSON error: {0}")]
    Json(#[from] serde_json::Error),

    /// CSV or TSV source parse error.
    #[error("CSV/TSV parse error: {0}")]
    Csv(#[from] csv::Error),

    /// Excel or `OpenDocument` spreadsheet read error.
    #[error("spreadsheet error: {0}")]
    Spreadsheet(String),

    /// FST construction error.
    #[error("FST build error: {0}")]
    Fst(#[from] fst::Error),

    /// Engine format or posting encoding error.
    #[error("silt-engine error: {0}")]
    Engine(#[from] silt_engine::SiltError),

    /// Schema validation or source column mapping error.
    #[error("invalid schema: {0}")]
    InvalidSchema(String),
}

/// Top-level `schema.toml` configuration.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct SchemaConfig {
    /// Source extraction configuration.
    pub source: SourceConfig,
    /// Tokenizer preset configuration.
    pub tokenizer: TokenizerConfig,
    /// Indexed text, facet, and fast fields.
    pub fields: FieldsConfig,
    /// Optional synonym dictionary (`term -> synonyms`, normalized during build).
    #[serde(default)]
    pub synonyms: BTreeMap<String, Vec<String>>,
    /// Optional default merchandising rules (`boost`, `demote`, `exclude`).
    #[serde(default)]
    pub rules: Vec<MerchandisingRule>,
}

/// Source database or tabular file extraction configuration.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct SourceConfig {
    /// SQL `SELECT` query used to stream documents from SQLite (optional for JSONL/CSV/TSV/Excel).
    #[serde(default)]
    pub query: String,
    /// Name of the integer primary ID column (or `"_row"` for auto-assigned 1-based row numbers).
    pub id_column: String,
    /// Optional single-character delimiter override for CSV/TSV sources (e.g. `","`, `"\t"`, `";"`).
    #[serde(default)]
    pub delimiter: Option<String>,
    /// Optional worksheet name for Excel/ODS workbooks (defaults to the first sheet).
    #[serde(default)]
    pub sheet: Option<String>,
}

/// Tokenizer selection configuration.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct TokenizerConfig {
    /// Preset identifier (e.g., `"ja_en_default"`).
    pub preset: String,
}

/// Grouped field declarations.
#[derive(Debug, Clone, Default, Serialize, Deserialize)]
pub struct FieldsConfig {
    /// Full-text searchable fields with BM25F weights.
    #[serde(default)]
    pub text: Vec<TextFieldConfig>,
    /// Categorical fields backed by Roaring Bitmaps.
    #[serde(default)]
    pub facet: Vec<TypedFieldConfig>,
    /// Columnar fast fields for range filters and business boosts.
    #[serde(default)]
    pub fast: Vec<TypedFieldConfig>,
    /// Additional non-text columns to store for retrieval (`attributes_to_retrieve`).
    #[serde(default)]
    pub stored: Vec<String>,
}

/// Configuration for a searchable text field.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct TextFieldConfig {
    /// Column name.
    pub name: String,
    /// Relative BM25F field weight.
    pub weight: f32,
    /// When `true`, store this field in the `.silt` `StoredDocs` section for retrieval & highlighting.
    #[serde(default)]
    pub store: bool,
}

/// Configuration for a typed facet or fast field.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct TypedFieldConfig {
    /// Column name.
    pub name: String,
    /// Field scalar type (`"u32"`, `"i64"`, `"f32"`, `"f64"`).
    #[serde(rename = "type")]
    pub kind: String,
    /// Optional boost normalization mode for Fast Fields (`"log1p"` default or `"linear"`).
    #[serde(default)]
    pub boost_norm: Option<BoostNorm>,
}

impl SchemaConfig {
    /// Parses a TOML string into a validated [`SchemaConfig`].
    ///
    /// # Errors
    /// Returns [`BuildError::SchemaParse`] on TOML syntax errors or
    /// [`BuildError::InvalidSchema`] if required fields are empty.
    pub fn from_toml_str(input: &str) -> Result<Self> {
        let cfg: Self = toml::from_str(input)?;
        if cfg.source.id_column.trim().is_empty() {
            return Err(BuildError::InvalidSchema(
                "source.id_column must not be empty".to_owned(),
            ));
        }
        if let Some(delim) = cfg.source.delimiter.as_deref() {
            let _ = parse_delimiter_str(delim)?;
        }
        if cfg.fields.text.is_empty() {
            return Err(BuildError::InvalidSchema(
                "at least one fields.text entry is required".to_owned(),
            ));
        }
        Ok(cfg)
    }

    /// Reads and parses a `schema.toml` file from disk.
    ///
    /// # Errors
    /// Returns [`BuildError::Io`], [`BuildError::SchemaParse`], or [`BuildError::InvalidSchema`].
    pub fn from_toml_file(path: impl AsRef<Path>) -> Result<Self> {
        let raw = std::fs::read_to_string(path)?;
        Self::from_toml_str(&raw)
    }
}

/// Extracts rows from a SQLite database using `config.source.query` and writes a `.silt` file atomically.
///
/// # Errors
/// Returns [`BuildError`] if the SQLite database cannot be queried, required columns are missing,
/// or index compilation/writing fails.
pub fn build_from_sqlite(
    config: &SchemaConfig,
    sqlite_path: impl AsRef<Path>,
    out_path: impl AsRef<Path>,
) -> Result<BuildStats> {
    if config.source.query.trim().is_empty() {
        return Err(BuildError::InvalidSchema(
            "source.query must not be empty for SQLite sources".to_owned(),
        ));
    }
    let schema = BuildSchema::from_config(config)?;
    let flags = OpenFlags::SQLITE_OPEN_READ_ONLY | OpenFlags::SQLITE_OPEN_NO_MUTEX;
    let conn = Connection::open_with_flags(sqlite_path, flags)?;
    let mut stmt = conn.prepare(&config.source.query)?;

    let id_col_idx = stmt.column_index(&config.source.id_column).map_err(|_| {
        BuildError::InvalidSchema(format!(
            "id_column `{}` not found in source.query result",
            config.source.id_column
        ))
    })?;

    let mut text_col_indices = Vec::with_capacity(schema.text_fields.len());
    for tf in &schema.text_fields {
        let idx = stmt.column_index(&tf.name).map_err(|_| {
            BuildError::InvalidSchema(format!(
                "text field column `{}` not found in source.query result",
                tf.name
            ))
        })?;
        text_col_indices.push(idx);
    }

    let mut facet_col_indices = Vec::with_capacity(schema.facet_fields.len());
    for ff in &schema.facet_fields {
        let idx = stmt.column_index(&ff.name).map_err(|_| {
            BuildError::InvalidSchema(format!(
                "facet field column `{}` not found in source.query result",
                ff.name
            ))
        })?;
        facet_col_indices.push((idx, ff.kind));
    }

    let mut fast_col_indices = Vec::with_capacity(schema.fast_fields.len());
    for col in &schema.fast_fields {
        let idx = stmt.column_index(&col.name).map_err(|_| {
            BuildError::InvalidSchema(format!(
                "fast field column `{}` not found in source.query result",
                col.name
            ))
        })?;
        fast_col_indices.push((idx, col.kind));
    }

    let mut stored_col_indices = Vec::with_capacity(schema.stored_fields.len());
    for name in &schema.stored_fields {
        let idx = stmt.column_index(name).map_err(|_| {
            BuildError::InvalidSchema(format!(
                "stored field column `{name}` not found in source.query result"
            ))
        })?;
        stored_col_indices.push((idx, name.clone()));
    }

    let mut rows = stmt.query([])?;
    let mut docs = Vec::new();

    while let Some(row) = rows.next()? {
        let external_id: i64 = row.get(id_col_idx)?;
        let mut text_fields = Vec::with_capacity(text_col_indices.len());
        for &col_idx in &text_col_indices {
            let val: Option<String> = row.get(col_idx)?;
            text_fields.push(val.unwrap_or_default());
        }
        let mut facet_values = Vec::with_capacity(facet_col_indices.len());
        for &(col_idx, kind) in &facet_col_indices {
            facet_values.push(read_sqlite_facet_input(row, col_idx, kind)?);
        }
        let mut fast_values = Vec::with_capacity(fast_col_indices.len());
        for &(col_idx, kind) in &fast_col_indices {
            let val = match kind {
                FastFieldKind::I64 => {
                    FastFieldValue::I64(row.get::<_, Option<i64>>(col_idx)?.unwrap_or(0))
                }
                FastFieldKind::U32 => {
                    let raw = row.get::<_, Option<i64>>(col_idx)?.unwrap_or(0);
                    FastFieldValue::U32(u32::try_from(raw).unwrap_or(0))
                }
                FastFieldKind::F32 | FastFieldKind::F64 => {
                    FastFieldValue::F64(row.get::<_, Option<f64>>(col_idx)?.unwrap_or(0.0))
                }
            };
            fast_values.push(val);
        }
        let mut stored_fields = BTreeMap::new();
        for (col_idx, name) in &stored_col_indices {
            if let Some(val) = read_sqlite_json_value(row, *col_idx)? {
                stored_fields.insert(name.clone(), val);
            }
        }
        docs.push(BuildDocument {
            external_id,
            text_fields,
            facet_values,
            fast_values,
            stored_fields,
        });
    }

    build_to_file(&schema, &docs, out_path)
}

/// Extracts documents from a JSONL file and writes a `.silt` file atomically.
///
/// # Errors
/// Returns [`BuildError`] on I/O, JSON syntax, missing integer `id_column`, or build errors.
pub fn build_from_jsonl(
    config: &SchemaConfig,
    jsonl_path: impl AsRef<Path>,
    out_path: impl AsRef<Path>,
) -> Result<BuildStats> {
    let schema = BuildSchema::from_config(config)?;
    let file = File::open(jsonl_path)?;
    let reader = BufReader::new(file);
    let mut docs = Vec::new();

    let mut row_num = 0_usize;
    for (line_idx, line_res) in reader.lines().enumerate() {
        let line = line_res?;
        if line.trim().is_empty() {
            continue;
        }
        row_num = row_num.saturating_add(1);
        let value: serde_json::Value = serde_json::from_str(&line)?;
        let obj = value.as_object().ok_or_else(|| {
            BuildError::InvalidSchema(format!(
                "JSONL line {} is not a JSON object",
                line_idx.saturating_add(1)
            ))
        })?;

        let external_id = if config.source.id_column == AUTO_ROW_ID_COLUMN {
            i64::try_from(row_num).map_err(|_| {
                BuildError::InvalidSchema("JSONL row count exceeds i64::MAX".to_owned())
            })?
        } else {
            obj.get(&config.source.id_column)
                .and_then(serde_json::Value::as_i64)
                .ok_or_else(|| {
                    BuildError::InvalidSchema(format!(
                        "JSONL line {} missing integer id_column `{}`",
                        line_idx.saturating_add(1),
                        config.source.id_column
                    ))
                })?
        };

        let mut text_fields = Vec::with_capacity(schema.text_fields.len());
        for tf in &schema.text_fields {
            let text = obj
                .get(&tf.name)
                .and_then(serde_json::Value::as_str)
                .unwrap_or("")
                .to_owned();
            text_fields.push(text);
        }

        let mut facet_values = Vec::with_capacity(schema.facet_fields.len());
        for ff in &schema.facet_fields {
            facet_values.push(extract_json_facet_input(obj.get(&ff.name), ff.kind));
        }

        let mut fast_values = Vec::with_capacity(schema.fast_fields.len());
        for col in &schema.fast_fields {
            let raw = obj.get(&col.name);
            let val = match col.kind {
                FastFieldKind::I64 => {
                    FastFieldValue::I64(raw.and_then(serde_json::Value::as_i64).unwrap_or(0))
                }
                FastFieldKind::U32 => {
                    let n = raw.and_then(serde_json::Value::as_u64).unwrap_or(0);
                    FastFieldValue::U32(u32::try_from(n).unwrap_or(u32::MAX))
                }
                FastFieldKind::F32 | FastFieldKind::F64 => {
                    FastFieldValue::F64(raw.and_then(serde_json::Value::as_f64).unwrap_or(0.0))
                }
            };
            fast_values.push(val);
        }

        let mut stored_fields = BTreeMap::new();
        for name in &schema.stored_fields {
            if let Some(val) = obj.get(name)
                && !val.is_null()
            {
                stored_fields.insert(name.clone(), val.clone());
            }
        }

        docs.push(BuildDocument {
            external_id,
            text_fields,
            facet_values,
            fast_values,
            stored_fields,
        });
    }

    build_to_file(&schema, &docs, out_path)
}

fn read_sqlite_json_value(
    row: &rusqlite::Row<'_>,
    col_idx: usize,
) -> Result<Option<serde_json::Value>> {
    match row.get_ref(col_idx)? {
        rusqlite::types::ValueRef::Null | rusqlite::types::ValueRef::Blob(_) => Ok(None),
        rusqlite::types::ValueRef::Integer(v) => Ok(Some(serde_json::Value::from(v))),
        rusqlite::types::ValueRef::Real(v) => {
            Ok(serde_json::Number::from_f64(v).map(serde_json::Value::Number))
        }
        rusqlite::types::ValueRef::Text(bytes) => {
            let s = std::str::from_utf8(bytes).unwrap_or("");
            Ok(Some(serde_json::Value::String(s.to_owned())))
        }
    }
}

fn read_sqlite_facet_input(
    row: &rusqlite::Row<'_>,
    col_idx: usize,
    kind: FacetFieldKind,
) -> Result<FacetInput> {
    match kind {
        FacetFieldKind::Integer => Ok(FacetInput::from(row.get::<_, Option<i64>>(col_idx)?)),
        FacetFieldKind::IntegerArray => match row.get_ref(col_idx)? {
            rusqlite::types::ValueRef::Integer(v) => Ok(FacetInput::Int(v)),
            rusqlite::types::ValueRef::Text(bytes) => {
                let raw = std::str::from_utf8(bytes).unwrap_or("");
                Ok(FacetInput::Ints(parse_int_list_str(raw)))
            }
            _ => Ok(FacetInput::None),
        },
        FacetFieldKind::String => {
            let val: Option<String> = row.get(col_idx)?;
            Ok(val.map_or(FacetInput::None, FacetInput::Str))
        }
        FacetFieldKind::StringArray => {
            let val: Option<String> = row.get(col_idx)?;
            Ok(val.map_or(FacetInput::None, |raw| {
                FacetInput::Strs(parse_string_list_str(&raw))
            }))
        }
    }
}

fn extract_json_facet_input(val: Option<&serde_json::Value>, kind: FacetFieldKind) -> FacetInput {
    let Some(v) = val else {
        return FacetInput::None;
    };
    match kind {
        FacetFieldKind::Integer => FacetInput::from(v.as_i64()),
        FacetFieldKind::IntegerArray => match v {
            serde_json::Value::Number(n) => FacetInput::from(n.as_i64()),
            serde_json::Value::Array(arr) => {
                FacetInput::Ints(arr.iter().filter_map(serde_json::Value::as_i64).collect())
            }
            serde_json::Value::String(s) => FacetInput::Ints(parse_int_list_str(s)),
            _ => FacetInput::None,
        },
        FacetFieldKind::String => v
            .as_str()
            .map_or(FacetInput::None, |s| FacetInput::Str(s.to_owned())),
        FacetFieldKind::StringArray => match v {
            serde_json::Value::Array(arr) => FacetInput::Strs(
                arr.iter()
                    .filter_map(serde_json::Value::as_str)
                    .map(str::to_owned)
                    .collect(),
            ),
            serde_json::Value::String(s) => FacetInput::Strs(parse_string_list_str(s)),
            _ => FacetInput::None,
        },
    }
}

pub(crate) fn parse_string_list_str(raw: &str) -> Vec<String> {
    let trimmed = raw.trim();
    if trimmed.is_empty() {
        return Vec::new();
    }
    if trimmed.starts_with('[')
        && let Ok(parsed) = serde_json::from_str::<Vec<String>>(trimmed)
    {
        return parsed;
    }
    trimmed
        .split(',')
        .map(|s| s.trim().to_owned())
        .filter(|s| !s.is_empty())
        .collect()
}

pub(crate) fn parse_int_list_str(raw: &str) -> Vec<i64> {
    let trimmed = raw.trim();
    if trimmed.is_empty() {
        return Vec::new();
    }
    if trimmed.starts_with('[')
        && let Ok(parsed) = serde_json::from_str::<Vec<i64>>(trimmed)
    {
        return parsed;
    }
    trimmed
        .split(',')
        .filter_map(|s| s.trim().parse::<i64>().ok())
        .collect()
}

/// Exports a deterministic Japanese + ASCII synthetic e-commerce dataset of size `preset`.
///
/// Writes the `.silt` snapshot to `silt_out_path` and optionally populates a live SQLite
/// database (`items` table with realistic live `stock` values) at `sqlite_out_path`.
///
/// # Errors
/// Returns [`BuildError`] if SQLite creation/insertion or `.silt` compilation fails.
pub fn export_synthetic_dataset(
    preset: CatalogPreset,
    sqlite_out_path: Option<&Path>,
    silt_out_path: impl AsRef<Path>,
) -> Result<BuildStats> {
    export_synthetic_dataset_with_options(preset, sqlite_out_path, silt_out_path, false)
}

/// Exports a synthetic dataset with optional stored fields (`title`, `brand_name`, `description`,
/// `price_yen`) embedded in the `.silt` file for standalone retrieval and highlighting.
///
/// # Errors
/// Returns [`BuildError`] if SQLite creation/insertion or `.silt` compilation fails.
pub fn export_synthetic_dataset_with_options(
    preset: CatalogPreset,
    sqlite_out_path: Option<&Path>,
    silt_out_path: impl AsRef<Path>,
    include_stored: bool,
) -> Result<BuildStats> {
    if let Some(db_path) = sqlite_out_path {
        write_synthetic_sqlite(preset, db_path)?;
    }
    if include_stored {
        let docs_iter = SyntheticCatalogIter::with_default_seed(preset)
            .map(|item| BuildDocument::from_synthetic_with_stored(&item));
        build_iter_to_file(
            &BuildSchema::default_ec_catalog_with_stored(),
            docs_iter,
            silt_out_path,
        )
    } else {
        let docs_iter = SyntheticCatalogIter::with_default_seed(preset)
            .map(|item| BuildDocument::from_synthetic(&item));
        build_iter_to_file(&BuildSchema::default_ec_catalog(), docs_iter, silt_out_path)
    }
}

fn write_synthetic_sqlite(preset: CatalogPreset, db_path: &Path) -> Result<()> {
    if let Some(parent) = db_path.parent()
        && !parent.as_os_str().is_empty()
    {
        std::fs::create_dir_all(parent)?;
    }
    if db_path.exists() {
        std::fs::remove_file(db_path)?;
    }

    let mut conn = Connection::open(db_path)?;
    conn.execute_batch(
        "PRAGMA synchronous = OFF;
         PRAGMA journal_mode = MEMORY;
         PRAGMA temp_store = MEMORY;
         CREATE TABLE items (
             id INTEGER PRIMARY KEY,
             title TEXT NOT NULL,
             brand_name TEXT NOT NULL,
             description TEXT NOT NULL,
             category_id INTEGER NOT NULL,
             brand_id INTEGER NOT NULL,
             color_id INTEGER NOT NULL,
             condition_id INTEGER NOT NULL,
             price_yen INTEGER NOT NULL,
             sales_30d REAL NOT NULL,
             freshness REAL NOT NULL,
             rating_x10 INTEGER NOT NULL,
             stock INTEGER NOT NULL,
             is_deleted INTEGER NOT NULL DEFAULT 0
         );",
    )?;

    let tx = conn.transaction()?;
    {
        let mut stmt = tx.prepare(
            "INSERT INTO items (
                id, title, brand_name, description,
                category_id, brand_id, color_id, condition_id,
                price_yen, sales_30d, freshness, rating_x10,
                stock, is_deleted
            ) VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, ?9, ?10, ?11, ?12, ?13, 0)",
        )?;
        for item in SyntheticCatalogIter::with_default_seed(preset) {
            let raw_id = item.doc_id.as_u32();
            // Deterministically mark ~14% of items out-of-stock for live-JOIN demos.
            let stock = if raw_id % 7 == 0 {
                0_i64
            } else {
                i64::from((raw_id % 50).saturating_add(1))
            };
            stmt.execute(params![
                item.external_id,
                item.title,
                item.brand_name,
                item.description,
                i64::from(item.category_id),
                i64::from(item.brand_id),
                i64::from(item.color_id),
                i64::from(item.condition_id),
                item.price_yen,
                f64::from(item.sales_30d),
                f64::from(item.freshness),
                i64::from(item.rating_x10),
                stock,
            ])?;
        }
    }
    tx.commit()?;
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parses_sample_schema_toml() {
        let raw = include_str!("../../../docker/examples/schema.toml");
        let parsed = SchemaConfig::from_toml_str(raw).unwrap();
        assert_eq!(parsed.source.id_column, "id");
        assert_eq!(parsed.fields.text.len(), 3);
        assert_eq!(parsed.fields.facet.len(), 2);
        assert_eq!(parsed.fields.fast.len(), 2);
    }
}
