#![forbid(unsafe_code)]
//! Beginner-friendly `schema.toml` inference and annotated template generation (`silt init`).

use std::collections::{BTreeMap, BTreeSet};
use std::fmt::Write as _;
use std::fs::File;
use std::io::{BufRead, BufReader};
use std::path::Path;

use rusqlite::{Connection, OpenFlags};

use crate::tabular::{AUTO_ROW_ID_COLUMN, CellValue};
use crate::{BuildError, Result};

/// The line with which editors find the keys of `schema.toml`, for the version that writes the file.
macro_rules! schema_line {
    () => {
        concat!(
            "#:schema https://raw.githubusercontent.com/shiroemons/sqlite-silt/v",
            env!("CARGO_PKG_VERSION"),
            "/schemas/schema.toml.json\n"
        )
    };
}

/// Built-in starter templates for `silt init --template <name>`.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum SchemaTemplate {
    /// E-commerce product catalog search (title/brand/description + category/brand facets + price/sales boosts).
    Ec,
    /// Blog / news / knowledge-base article search.
    Blog,
    /// Technical documentation / FAQ search.
    Docs,
}

impl SchemaTemplate {
    /// Parses a template name (`"ec"`, `"blog"`, `"docs"`).
    ///
    /// # Errors
    /// Returns [`BuildError::InvalidSchema`] for unknown template names.
    pub fn parse(raw: &str) -> Result<Self> {
        match raw.trim().to_ascii_lowercase().as_str() {
            "ec" | "ecommerce" | "shop" | "catalog" => Ok(Self::Ec),
            "blog" | "article" | "articles" | "cms" => Ok(Self::Blog),
            "docs" | "doc" | "faq" | "wiki" => Ok(Self::Docs),
            other => Err(BuildError::InvalidSchema(format!(
                "unknown template `{other}` (expected one of: `ec`, `blog`, `docs`)"
            ))),
        }
    }

    /// Returns a fully commented, ready-to-use `schema.toml` starter template.
    #[must_use]
    pub const fn render_toml(self) -> &'static str {
        match self {
            Self::Ec => TEMPLATE_EC,
            Self::Blog => TEMPLATE_BLOG,
            Self::Docs => TEMPLATE_DOCS,
        }
    }
}

/// Summary of columns inferred from an existing SQLite table, JSONL, CSV, TSV, or Excel file.
#[derive(Debug, Clone, PartialEq)]
pub struct InferredSchema {
    /// Source table name (for SQLite sources) or format label for file sources.
    pub table_name: String,
    /// Integer primary key column mapped to Silt `external_id` (or `"_row"` for auto-incrementing row IDs).
    pub id_column: String,
    /// SQL `SELECT` query used when building from SQLite (empty for CSV/TSV/Excel sources).
    pub query: String,
    /// Optional explicit delimiter for CSV/TSV sources (e.g., `"\\t"` or `";"`).
    pub delimiter: Option<String>,
    /// Optional explicit worksheet name for Excel/ODS sources.
    pub sheet: Option<String>,
    /// Full-text searchable fields (`(name, bm25f_weight)`).
    pub text_fields: Vec<(String, f32)>,
    /// Categorical fields backed by Roaring Bitmaps (`(name, type)`).
    pub facet_fields: Vec<(String, String)>,
    /// Numeric columnar fields for range filters and boosts (`(name, type)`).
    pub fast_fields: Vec<(String, String)>,
    /// When `true`, emit `store = true` on text fields and populate `fields.stored`.
    pub include_stored: bool,
    /// Additional non-text columns to embed in `fields.stored` when `include_stored` is `true`.
    pub stored_fields: Vec<String>,
    /// Columns intentionally left in SQLite for live `JOIN` filtering (e.g., `stock`, `is_deleted`).
    pub live_sqlite_columns: Vec<String>,
    /// Columns skipped during inference with a short explanation.
    pub skipped_columns: Vec<(String, String)>,
}

impl InferredSchema {
    /// Enables or disables embedding stored display fields (`store = true` / `fields.stored`).
    #[must_use]
    pub fn with_stored(mut self, include_stored: bool) -> Self {
        self.include_stored = include_stored;
        if include_stored && self.stored_fields.is_empty() {
            let text_names: BTreeSet<&str> =
                self.text_fields.iter().map(|(n, _)| n.as_str()).collect();
            let mut extra = Vec::new();
            let mut seen = BTreeSet::new();
            for (name, _) in &self.facet_fields {
                if !text_names.contains(name.as_str()) && seen.insert(name.clone()) {
                    extra.push(name.clone());
                }
            }
            for (name, _) in &self.fast_fields {
                if !text_names.contains(name.as_str()) && seen.insert(name.clone()) {
                    extra.push(name.clone());
                }
            }
            self.stored_fields = extra;
        } else if !include_stored {
            self.stored_fields.clear();
        }
        self
    }

    /// Renders an annotated `schema.toml` with explanations for each section.
    #[must_use]
    pub fn render_toml(&self) -> String {
        let mut out = String::with_capacity(2048);
        write_schema_header(
            &mut out,
            &self.query,
            &self.id_column,
            self.delimiter.as_deref(),
            self.sheet.as_deref(),
        );

        if self.include_stored && !self.stored_fields.is_empty() {
            let quoted: Vec<String> = self
                .stored_fields
                .iter()
                .map(|name| format!("\"{}\"", escape_toml_str(name)))
                .collect();
            let _ = writeln!(out, "[fields]");
            let _ = writeln!(out, "stored = [{}]", quoted.join(", "));
            let _ = writeln!(out);
        }

        let _ = writeln!(
            out,
            "# --- 1. Full-text searchable columns (keyword & typo search) ---"
        );
        for (name, weight) in &self.text_fields {
            let _ = writeln!(out, "[[fields.text]]");
            let _ = writeln!(out, "name = \"{}\"", escape_toml_str(name));
            let _ = writeln!(out, "weight = {weight:.1}");
            if self.include_stored {
                let _ = writeln!(out, "store = true");
            }
            let _ = writeln!(out);
        }

        if !self.facet_fields.is_empty() {
            let _ = writeln!(
                out,
                "# --- 2. Categorical columns (filter & facet counts) ---"
            );
            for (name, kind) in &self.facet_fields {
                let _ = writeln!(out, "[[fields.facet]]");
                let _ = writeln!(out, "name = \"{}\"", escape_toml_str(name));
                let _ = writeln!(out, "type = \"{kind}\"");
                let _ = writeln!(out);
            }
        }

        if !self.fast_fields.is_empty() {
            let _ = writeln!(
                out,
                "# --- 3. Numeric columns (range filters, sorting & score boosts) ---"
            );
            for (name, kind) in &self.fast_fields {
                let _ = writeln!(out, "[[fields.fast]]");
                let _ = writeln!(out, "name = \"{}\"", escape_toml_str(name));
                let _ = writeln!(out, "type = \"{kind}\"");
                let _ = writeln!(out);
            }
        }

        write_schema_footer(&mut out, &self.live_sqlite_columns, &self.skipped_columns);
        out
    }
}

fn write_schema_header(
    out: &mut String,
    query: &str,
    id_column: &str,
    delimiter: Option<&str>,
    sheet: Option<&str>,
) {
    let _ = writeln!(
        out,
        "{}# Silt schema configuration (generated by `silt init`)",
        schema_line!()
    );
    let _ = writeln!(out, "# Guide: docs/schema-guide.md");
    let _ = writeln!(out, "#");
    let _ = writeln!(out, "# How columns map to Silt:");
    let _ = writeln!(
        out,
        "#   [[fields.text]]  -> Full-text search & typo tolerance (higher `weight` ranks higher)"
    );
    let _ = writeln!(
        out,
        "#   [[fields.facet]] -> Exact filtering & instant facet counts (integers, strings, arrays)"
    );
    let _ = writeln!(
        out,
        "#   [[fields.fast]]  -> Numeric range filters (gte/lte), sorting & popularity boosts"
    );
    let _ = writeln!(
        out,
        "#   (Keep frequently changing columns like `stock` in SQLite and JOIN via `silt_hits()`)"
    );
    let _ = writeln!(out);
    let _ = writeln!(out, "[source]");
    if !query.trim().is_empty() {
        let _ = writeln!(out, "query = \"{}\"", escape_toml_str(query));
    }
    let _ = writeln!(out, "id_column = \"{}\"", escape_toml_str(id_column));
    if let Some(delim) = delimiter {
        let _ = writeln!(out, "delimiter = \"{}\"", escape_toml_str(delim));
    }
    if let Some(sheet_name) = sheet {
        let _ = writeln!(out, "sheet = \"{}\"", escape_toml_str(sheet_name));
    }
    let _ = writeln!(out);
    let _ = writeln!(out, "[tokenizer]");
    let _ = writeln!(
        out,
        "# `ja_en_default`: NFKC + katakana->hiragana folding + ASCII/model-number + CJK 2-gram"
    );
    let _ = writeln!(out, "preset = \"ja_en_default\"");
    let _ = writeln!(out);
}

fn write_schema_footer(
    out: &mut String,
    live_sqlite_columns: &[String],
    skipped_columns: &[(String, String)],
) {
    if !live_sqlite_columns.is_empty() {
        let _ = writeln!(
            out,
            "# --- Columns intentionally left in SQLite (join live via `silt_hits()`) ---"
        );
        for col in live_sqlite_columns {
            let _ = writeln!(
                out,
                "# - {} (volatile/visibility state; filter in SQL WHERE after JOIN)",
                comment_text(col)
            );
        }
        let _ = writeln!(out);
    }

    if !skipped_columns.is_empty() {
        let _ = writeln!(out, "# --- Skipped columns ---");
        for (col, reason) in skipped_columns {
            let _ = writeln!(out, "# - {}: {reason}", comment_text(col));
        }
        let _ = writeln!(out);
    }

    let _ = writeln!(
        out,
        "# Optional: defaults for what queries leave out (names and values as in the query JSON)"
    );
    let _ = writeln!(out, "# [search]");
    let _ = writeln!(out, "# limit = 24");
    let _ = writeln!(out, "# match_all_terms = true");
    let _ = writeln!(out);
    let _ = writeln!(
        out,
        "# Optional: synonyms (uncomment to expand query terms with 0.6x decay)"
    );
    let _ = writeln!(out, "# [synonyms]");
    let _ = writeln!(out, "# \"マグカップ\" = [\"コーヒーカップ\", \"mug\"]");
    let _ = writeln!(out);
    let _ = writeln!(
        out,
        "# Optional: default merchandising rules (boost / demote / exclude)"
    );
    let _ = writeln!(out, "# [[rules]]");
    let _ = writeln!(out, "# id = \"boost-mugs\"");
    let _ = writeln!(out, "# when_query_contains = \"マグカップ\"");
    let _ = writeln!(out, "# external_ids = [1001, 1002]");
    let _ = writeln!(out, "# action = {{ boost = 0.5 }}");
}

/// Inspects an existing SQLite database and infers a starter [`InferredSchema`].
///
/// If `table` is `None` and the database has exactly one user table, that table is selected
/// automatically; otherwise an error lists available table names.
///
/// # Errors
/// Returns [`BuildError`] if the database cannot be opened, no suitable table/columns exist, or
/// multiple tables exist without `table` specified.
pub fn infer_schema_from_sqlite(
    sqlite_path: impl AsRef<Path>,
    table: Option<&str>,
) -> Result<InferredSchema> {
    let flags = OpenFlags::SQLITE_OPEN_READ_ONLY | OpenFlags::SQLITE_OPEN_NO_MUTEX;
    let conn = Connection::open_with_flags(sqlite_path, flags)?;

    let tables = list_user_tables(&conn)?;
    if tables.is_empty() {
        return Err(BuildError::InvalidSchema(
            "no user tables found in SQLite database".to_owned(),
        ));
    }

    let selected_table = match table {
        Some(name) => {
            if !tables.iter().any(|t| t == name) {
                return Err(BuildError::InvalidSchema(format!(
                    "table `{name}` not found in SQLite database (available tables: {})",
                    tables.join(", ")
                )));
            }
            name.to_owned()
        }
        None => {
            if tables.len() == 1 {
                tables
                    .into_iter()
                    .next()
                    .ok_or_else(|| BuildError::InvalidSchema("no tables found".to_owned()))?
            } else {
                return Err(BuildError::InvalidSchema(format!(
                    "multiple tables found ({}); pass `--table <name>` to select one",
                    tables.join(", ")
                )));
            }
        }
    };

    let pragma_sql = format!(
        "PRAGMA table_info(\"{}\")",
        selected_table.replace('"', "\"\"")
    );
    let mut stmt = conn.prepare(&pragma_sql)?;
    let mut rows = stmt.query([])?;

    let mut cols = Vec::new();
    while let Some(row) = rows.next()? {
        let name: String = row.get(1)?;
        let decl_type: String = row.get(2)?;
        let pk: i64 = row.get(5)?;
        cols.push(RawColumn {
            name,
            kind: classify_sql_type(&decl_type),
            is_pk: pk > 0,
        });
    }

    build_inferred_schema(&selected_table, &cols)
}

/// Inspects up to the first 200 lines of a JSONL file and infers a starter [`InferredSchema`].
///
/// # Errors
/// Returns [`BuildError`] on I/O, JSON syntax, or missing integer ID / text columns.
pub fn infer_schema_from_jsonl(jsonl_path: impl AsRef<Path>) -> Result<InferredSchema> {
    let file = File::open(jsonl_path)?;
    let reader = BufReader::new(file);

    let mut key_order: Vec<String> = Vec::new();
    let mut seen_keys: BTreeSet<String> = BTreeSet::new();
    let mut observed: BTreeMap<String, JsonKindTracker> = BTreeMap::new();
    let mut sample_count = 0_usize;

    for (line_idx, line_res) in reader.lines().enumerate() {
        let raw_line = line_res?;
        let line = if line_idx == 0 {
            raw_line.strip_prefix('\u{feff}').unwrap_or(&raw_line)
        } else {
            &raw_line
        };
        if line.trim().is_empty() {
            continue;
        }
        let val: serde_json::Value = serde_json::from_str(line)?;
        let obj = val.as_object().ok_or_else(|| {
            BuildError::InvalidSchema(format!(
                "JSONL line {} is not a JSON object",
                line_idx.saturating_add(1)
            ))
        })?;
        for (k, v) in obj {
            // Flatten Algolia-style nested hierarchical objects (`categories: { lvl0, lvl1, ... }`)
            if let serde_json::Value::Object(nested) = v
                && nested.keys().any(|nk| is_hierarchical_level_suffix(nk))
            {
                for (nk, nv) in nested {
                    if is_hierarchical_level_suffix(nk) {
                        let dotted = format!("{k}.{nk}");
                        if seen_keys.insert(dotted.clone()) {
                            key_order.push(dotted.clone());
                        }
                        observed.entry(dotted).or_default().observe(nv);
                    }
                }
                continue;
            }
            if seen_keys.insert(k.clone()) {
                key_order.push(k.clone());
            }
            observed.entry(k.clone()).or_default().observe(v);
        }
        sample_count = sample_count.saturating_add(1);
        if sample_count >= 200 {
            break;
        }
    }

    if sample_count == 0 {
        return Err(BuildError::InvalidSchema(
            "JSONL file contains no JSON objects".to_owned(),
        ));
    }

    let mut cols = Vec::with_capacity(key_order.len());
    for name in key_order {
        let tracker = observed.get(&name).copied().unwrap_or_default();
        let is_pk = name.eq_ignore_ascii_case("id") || name.eq_ignore_ascii_case("doc_id");
        cols.push(RawColumn {
            name,
            kind: tracker.to_col_kind(),
            is_pk,
        });
    }

    build_inferred_schema("items", &cols)
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum ColKind {
    Text,
    StringArray,
    Integer,
    Float,
    Other,
}

#[derive(Debug, Clone)]
struct RawColumn {
    name: String,
    kind: ColKind,
    is_pk: bool,
}

const JSON_KIND_STRING: u8 = 1 << 0;
const JSON_KIND_STRING_ARRAY: u8 = 1 << 1;
const JSON_KIND_INT: u8 = 1 << 2;
const JSON_KIND_FLOAT: u8 = 1 << 3;

#[derive(Debug, Clone, Copy, Default)]
struct JsonKindTracker {
    flags: u8,
}

impl JsonKindTracker {
    fn observe(&mut self, val: &serde_json::Value) {
        match val {
            serde_json::Value::String(_) => self.flags |= JSON_KIND_STRING,
            serde_json::Value::Array(arr) => {
                if arr.iter().any(serde_json::Value::is_string) {
                    self.flags |= JSON_KIND_STRING_ARRAY;
                }
            }
            serde_json::Value::Number(n) => {
                if n.is_i64() || n.is_u64() {
                    self.flags |= JSON_KIND_INT;
                } else {
                    self.flags |= JSON_KIND_FLOAT;
                }
            }
            serde_json::Value::Null | serde_json::Value::Bool(_) | serde_json::Value::Object(_) => {
            }
        }
    }

    const fn to_col_kind(self) -> ColKind {
        if (self.flags & JSON_KIND_STRING_ARRAY) != 0 {
            ColKind::StringArray
        } else if (self.flags & JSON_KIND_STRING) != 0 {
            ColKind::Text
        } else if (self.flags & JSON_KIND_FLOAT) != 0 {
            ColKind::Float
        } else if (self.flags & JSON_KIND_INT) != 0 {
            ColKind::Integer
        } else {
            ColKind::Other
        }
    }
}

fn list_user_tables(conn: &Connection) -> Result<Vec<String>> {
    let mut stmt = conn.prepare(
        "SELECT name FROM sqlite_master WHERE type = 'table' AND name NOT LIKE 'sqlite_%' ORDER BY name ASC",
    )?;
    let mut rows = stmt.query([])?;
    let mut names = Vec::new();
    while let Some(row) = rows.next()? {
        names.push(row.get::<_, String>(0)?);
    }
    Ok(names)
}

fn classify_sql_type(raw_type: &str) -> ColKind {
    let upper = raw_type.trim().to_ascii_uppercase();
    if upper.contains("INT") {
        ColKind::Integer
    } else if upper.contains("REAL") || upper.contains("FLOA") || upper.contains("DOUB") {
        ColKind::Float
    } else if upper.contains("CHAR")
        || upper.contains("CLOB")
        || upper.contains("TEXT")
        || upper.is_empty()
    {
        ColKind::Text
    } else {
        ColKind::Other
    }
}

fn pick_id_column(cols: &[RawColumn]) -> Result<String> {
    cols.iter()
        .find(|c| c.is_pk && c.kind == ColKind::Integer)
        .or_else(|| {
            cols.iter().find(|c| {
                c.kind == ColKind::Integer
                    && (c.name.eq_ignore_ascii_case("id") || c.name.eq_ignore_ascii_case("doc_id"))
            })
        })
        .or_else(|| cols.iter().find(|c| c.kind == ColKind::Integer))
        .map(|c| c.name.clone())
        .ok_or_else(|| {
            BuildError::InvalidSchema(
                "could not find an integer ID column (Silt requires an integer primary ID column)"
                    .to_owned(),
            )
        })
}

fn build_inferred_schema(table_name: &str, cols: &[RawColumn]) -> Result<InferredSchema> {
    let id_column = pick_id_column(cols)?;

    let mut text_fields = Vec::new();
    let mut facet_fields = Vec::new();
    let mut fast_fields = Vec::new();
    let mut live_sqlite_columns = Vec::new();
    let mut skipped_columns = Vec::new();
    let mut has_is_deleted = false;

    for col in cols {
        if col.name == id_column {
            continue;
        }
        let lower = col.name.to_ascii_lowercase();
        if lower == "is_deleted" {
            has_is_deleted = true;
            live_sqlite_columns.push(col.name.clone());
            continue;
        }
        if is_live_volatile_column(&lower) {
            live_sqlite_columns.push(col.name.clone());
            continue;
        }

        match col.kind {
            ColKind::Text => {
                if is_hierarchical_level_column(&col.name) {
                    facet_fields.push((col.name.clone(), "string".to_owned()));
                } else if lower.ends_with("_url") || lower == "url" || lower == "image_url" {
                    skipped_columns.push((
                        col.name.clone(),
                        "URL/asset path (fetch from SQLite after JOIN instead of indexing)"
                            .to_owned(),
                    ));
                } else {
                    text_fields.push((col.name.clone(), infer_text_weight(&lower)));
                }
            }
            ColKind::StringArray => {
                facet_fields.push((col.name.clone(), "string[]".to_owned()));
            }
            ColKind::Integer => {
                if is_likely_facet_column(&lower) {
                    facet_fields.push((col.name.clone(), "u32".to_owned()));
                } else {
                    fast_fields.push((col.name.clone(), "i64".to_owned()));
                }
            }
            ColKind::Float => {
                fast_fields.push((col.name.clone(), "f32".to_owned()));
            }
            ColKind::Other => {
                skipped_columns.push((
                    col.name.clone(),
                    "non-scalar or binary type (not indexed)".to_owned(),
                ));
            }
        }
    }

    if text_fields.is_empty() {
        return Err(BuildError::InvalidSchema(
            "could not find any TEXT columns to index (at least one [[fields.text]] is required)"
                .to_owned(),
        ));
    }

    let columns: Vec<String> = std::iter::once(&id_column)
        .chain(text_fields.iter().map(|(name, _)| name))
        .chain(facet_fields.iter().map(|(name, _)| name))
        .chain(fast_fields.iter().map(|(name, _)| name))
        .map(|name| sql_identifier(name))
        .collect();
    let where_clause = if has_is_deleted {
        " WHERE is_deleted = 0"
    } else {
        ""
    };
    let query = format!(
        "SELECT {} FROM {}{where_clause}",
        columns.join(", "),
        sql_identifier(table_name)
    );

    Ok(InferredSchema {
        table_name: table_name.to_owned(),
        id_column,
        query,
        delimiter: None,
        sheet: None,
        text_fields,
        facet_fields,
        fast_fields,
        include_stored: false,
        stored_fields: Vec::new(),
        live_sqlite_columns,
        skipped_columns,
    })
}

#[derive(Debug, Default)]
struct TabularColProfile {
    non_empty: usize,
    all_int: bool,
    all_float: bool,
    saw_decimal: bool,
    unique_ints: BTreeSet<i64>,
    unique_strings: BTreeSet<String>,
    max_string_len: usize,
}

impl TabularColProfile {
    fn is_complete_unique_int(&self, sample_rows: usize) -> bool {
        self.all_int
            && self.non_empty == sample_rows
            && self.non_empty > 0
            && self.unique_ints.len() == self.non_empty
    }
}

fn profile_tabular_columns(col_count: usize, rows: &[Vec<CellValue>]) -> Vec<TabularColProfile> {
    let mut profiles: Vec<TabularColProfile> = (0..col_count)
        .map(|_| TabularColProfile {
            non_empty: 0,
            all_int: true,
            all_float: true,
            saw_decimal: false,
            unique_ints: BTreeSet::new(),
            unique_strings: BTreeSet::new(),
            max_string_len: 0,
        })
        .collect();

    for row in rows {
        for (col_idx, profile) in profiles.iter_mut().enumerate() {
            let Some(cell) = row.get(col_idx) else {
                continue;
            };
            observe_tabular_cell(profile, cell);
        }
    }
    profiles
}

fn observe_tabular_cell(profile: &mut TabularColProfile, cell: &CellValue) {
    if matches!(cell, CellValue::Empty) {
        return;
    }
    profile.non_empty = profile.non_empty.saturating_add(1);

    match cell {
        CellValue::Int(v) => {
            if profile.unique_ints.len() <= 512 {
                profile.unique_ints.insert(*v);
            }
        }
        CellValue::Float(v) => {
            profile.all_int = false;
            if v.is_finite() {
                profile.saw_decimal = true;
            } else {
                profile.all_float = false;
            }
        }
        CellValue::Bool(_) => {
            profile.all_int = false;
            profile.all_float = false;
            if profile.unique_strings.len() <= 64 {
                profile.unique_strings.insert(format!("{cell:?}"));
            }
        }
        CellValue::Text(s) => {
            let trimmed = s.trim();
            profile.max_string_len = profile.max_string_len.max(trimmed.chars().count());
            if profile.unique_strings.len() <= 64 {
                profile.unique_strings.insert(trimmed.to_owned());
            }
            if let Ok(v) = trimmed.parse::<i64>() {
                if profile.unique_ints.len() <= 512 {
                    profile.unique_ints.insert(v);
                }
            } else if trimmed.parse::<f64>().is_ok_and(f64::is_finite) {
                profile.all_int = false;
                profile.saw_decimal = true;
            } else {
                profile.all_int = false;
                profile.all_float = false;
            }
        }
        CellValue::Empty => {}
    }
}

/// Infers a starter [`InferredSchema`] from sampled tabular headers and rows (CSV/TSV/Excel).
///
/// Automatically detects an integer primary ID column (falling back to `"_row"` if absent),
/// classifies low-cardinality string columns as `string` facets, and infers `i64`/`f32` fast fields.
pub(crate) fn infer_schema_from_tabular_sample(
    source_label: &str,
    headers: &[String],
    rows: &[Vec<CellValue>],
    delimiter: Option<String>,
    sheet: Option<String>,
    include_stored: bool,
) -> Result<InferredSchema> {
    let profiles = profile_tabular_columns(headers.len(), rows);

    let id_column = pick_tabular_id_column(headers, &profiles, rows.len());

    let mut text_fields = Vec::new();
    let mut facet_fields = Vec::new();
    let mut fast_fields = Vec::new();
    let mut live_sqlite_columns = Vec::new();
    let mut skipped_columns = Vec::new();

    for (idx, name) in headers.iter().enumerate() {
        if name.is_empty() || name == &id_column {
            continue;
        }
        let Some(profile) = profiles.get(idx) else {
            continue;
        };
        let lower = name.to_ascii_lowercase();
        if is_live_volatile_column(&lower) || lower == "is_deleted" {
            live_sqlite_columns.push(name.clone());
            continue;
        }
        if profile.non_empty == 0 {
            text_fields.push((name.clone(), infer_text_weight(&lower)));
            continue;
        }

        if profile.all_int {
            if is_likely_facet_column(&lower) {
                facet_fields.push((name.clone(), "u32".to_owned()));
            } else {
                fast_fields.push((name.clone(), "i64".to_owned()));
            }
        } else if profile.all_float && profile.saw_decimal {
            fast_fields.push((name.clone(), "f32".to_owned()));
        } else if lower.ends_with("_url") || lower == "url" || lower == "image_url" {
            skipped_columns.push((
                name.clone(),
                "URL/asset path (add to fields.stored to display without indexing)".to_owned(),
            ));
        } else if is_hierarchical_level_column(name) {
            facet_fields.push((name.clone(), "string".to_owned()));
        } else {
            let is_low_cardinality = rows.len() >= 3
                && profile.unique_strings.len() <= 50
                && profile.unique_strings.len() < profile.non_empty
                && profile.max_string_len <= 48;
            let is_named_string_facet = is_likely_string_facet_column(&lower, name);

            if is_named_string_facet || is_low_cardinality {
                facet_fields.push((name.clone(), "string".to_owned()));
            }
            text_fields.push((name.clone(), infer_text_weight(&lower)));
        }
    }

    if text_fields.is_empty() {
        if let Some((first_facet, _)) = facet_fields.first() {
            text_fields.push((first_facet.clone(), 2.0));
        } else {
            return Err(BuildError::InvalidSchema(
                "could not find any text columns to index (at least one [[fields.text]] is required)"
                    .to_owned(),
            ));
        }
    }

    let inferred = InferredSchema {
        table_name: source_label.to_owned(),
        id_column,
        query: String::new(),
        delimiter,
        sheet,
        text_fields,
        facet_fields,
        fast_fields,
        include_stored: false,
        stored_fields: Vec::new(),
        live_sqlite_columns,
        skipped_columns,
    };
    Ok(inferred.with_stored(include_stored))
}

fn pick_tabular_id_column(
    headers: &[String],
    profiles: &[TabularColProfile],
    sample_rows: usize,
) -> String {
    // 1. Prefer explicit integer ID columns (`id`, `doc_id`, `geonameid`, `item_id`).
    for (idx, name) in headers.iter().enumerate() {
        if let Some(p) = profiles.get(idx)
            && p.is_complete_unique_int(sample_rows)
            && is_id_column_name(name)
        {
            return name.clone();
        }
    }
    // 2. Otherwise fall back to synthetic 1-based row numbers (`_row`), which never fails on
    // real-world CSV/TSV/Excel open datasets without an integer primary key.
    AUTO_ROW_ID_COLUMN.to_owned()
}

fn is_id_column_name(name: &str) -> bool {
    let lower = name.trim().to_ascii_lowercase();
    matches!(
        lower.as_str(),
        "id" | "doc_id" | "geonameid" | "item_id" | "product_id" | "record_id" | "object_id"
    )
}

fn is_hierarchical_level_suffix(key: &str) -> bool {
    key.strip_prefix("lvl")
        .is_some_and(|digits| !digits.is_empty() && digits.bytes().all(|b| b.is_ascii_digit()))
}

fn is_hierarchical_level_column(name: &str) -> bool {
    name.rsplit_once('.').is_some_and(|(prefix, suffix)| {
        !prefix.trim().is_empty() && is_hierarchical_level_suffix(suffix)
    })
}

fn is_likely_string_facet_column(lower: &str, original: &str) -> bool {
    is_hierarchical_level_column(original)
        || matches!(
            lower,
            "category"
                | "brand"
                | "status"
                | "kind"
                | "type"
                | "color"
                | "condition"
                | "lang"
                | "language"
                | "prefecture"
                | "region"
                | "country"
                | "city"
                | "genre"
                | "department"
                | "feature_class"
                | "feature_code"
        )
        || matches!(
            original.trim(),
            "都道府県" | "都道府県名" | "カテゴリ" | "カテゴリー" | "種別" | "分類" | "地域"
        )
}

fn is_live_volatile_column(lower: &str) -> bool {
    matches!(
        lower,
        "stock"
            | "inventory"
            | "quantity"
            | "is_published"
            | "is_active"
            | "deleted_at"
            | "updated_at"
    )
}

fn is_likely_facet_column(lower: &str) -> bool {
    lower.ends_with("_id")
        || matches!(
            lower,
            "category" | "brand" | "status" | "kind" | "type" | "color" | "condition" | "lang"
        )
}

fn infer_text_weight(lower: &str) -> f32 {
    if lower == "title" || lower == "name" || lower == "subject" || lower == "heading" {
        3.0
    } else if lower.contains("brand")
        || lower.contains("tag")
        || lower.contains("keyword")
        || lower.contains("author")
        || lower.contains("summary")
    {
        2.0
    } else {
        1.0
    }
}

/// Escapes `s` for a basic TOML string. Spreadsheet headers often contain line breaks, which TOML does
/// not accept there.
fn escape_toml_str(s: &str) -> String {
    let mut out = String::with_capacity(s.len());
    for ch in s.chars() {
        match ch {
            '\\' => out.push_str("\\\\"),
            '"' => out.push_str("\\\""),
            '\t' => out.push_str("\\t"),
            '\n' => out.push_str("\\n"),
            '\r' => out.push_str("\\r"),
            ch if ch.is_control() => {
                let _ = write!(out, "\\u{:04X}", u32::from(ch));
            }
            ch => out.push(ch),
        }
    }
    out
}

/// Keeps `s` on its comment line, so that a column name cannot add settings to the file.
fn comment_text(s: &str) -> String {
    s.replace(char::is_control, " ")
}

/// Quotes `name` for SQL unless it is a plain identifier.
fn sql_identifier(name: &str) -> String {
    let is_plain = name
        .bytes()
        .all(|b| b.is_ascii_alphanumeric() || b == b'_' || !b.is_ascii())
        && !name.starts_with(|ch: char| ch.is_ascii_digit())
        && !name.is_empty();
    if is_plain && !SQL_KEYWORDS.contains(&name.to_ascii_uppercase().as_str()) {
        name.to_owned()
    } else {
        format!("\"{}\"", name.replace('"', "\"\""))
    }
}

/// Every keyword of SQLite. Without quotes, a column with such a name is a syntax error, or reads
/// something else, as `current_date` does.
const SQL_KEYWORDS: &[&str] = &[
    "ABORT",
    "ACTION",
    "ADD",
    "AFTER",
    "ALL",
    "ALTER",
    "ALWAYS",
    "ANALYZE",
    "AND",
    "AS",
    "ASC",
    "ATTACH",
    "AUTOINCREMENT",
    "BEFORE",
    "BEGIN",
    "BETWEEN",
    "BY",
    "CASCADE",
    "CASE",
    "CAST",
    "CHECK",
    "COLLATE",
    "COLUMN",
    "COMMIT",
    "CONFLICT",
    "CONSTRAINT",
    "CREATE",
    "CROSS",
    "CURRENT",
    "CURRENT_DATE",
    "CURRENT_TIME",
    "CURRENT_TIMESTAMP",
    "DATABASE",
    "DEFAULT",
    "DEFERRABLE",
    "DEFERRED",
    "DELETE",
    "DESC",
    "DETACH",
    "DISTINCT",
    "DO",
    "DROP",
    "EACH",
    "ELSE",
    "END",
    "ESCAPE",
    "EXCEPT",
    "EXCLUDE",
    "EXCLUSIVE",
    "EXISTS",
    "EXPLAIN",
    "FAIL",
    "FALSE",
    "FILTER",
    "FIRST",
    "FOLLOWING",
    "FOR",
    "FOREIGN",
    "FROM",
    "FULL",
    "GENERATED",
    "GLOB",
    "GROUP",
    "GROUPS",
    "HAVING",
    "IF",
    "IGNORE",
    "IMMEDIATE",
    "IN",
    "INDEX",
    "INDEXED",
    "INITIALLY",
    "INNER",
    "INSERT",
    "INSTEAD",
    "INTERSECT",
    "INTO",
    "IS",
    "ISNULL",
    "JOIN",
    "KEY",
    "LAST",
    "LEFT",
    "LIKE",
    "LIMIT",
    "MATCH",
    "MATERIALIZED",
    "NATURAL",
    "NO",
    "NOT",
    "NOTHING",
    "NOTNULL",
    "NULL",
    "NULLS",
    "OF",
    "OFFSET",
    "ON",
    "OR",
    "ORDER",
    "OTHERS",
    "OUTER",
    "OVER",
    "PARTITION",
    "PLAN",
    "PRAGMA",
    "PRECEDING",
    "PRIMARY",
    "QUERY",
    "RAISE",
    "RANGE",
    "RECURSIVE",
    "REFERENCES",
    "REGEXP",
    "REINDEX",
    "RELEASE",
    "RENAME",
    "REPLACE",
    "RESTRICT",
    "RETURNING",
    "RIGHT",
    "ROLLBACK",
    "ROW",
    "ROWS",
    "SAVEPOINT",
    "SELECT",
    "SET",
    "TABLE",
    "TEMP",
    "TEMPORARY",
    "THEN",
    "TIES",
    "TO",
    "TRANSACTION",
    "TRIGGER",
    "TRUE",
    "UNBOUNDED",
    "UNION",
    "UNIQUE",
    "UPDATE",
    "USING",
    "VACUUM",
    "VALUES",
    "VIEW",
    "VIRTUAL",
    "WHEN",
    "WHERE",
    "WINDOW",
    "WITH",
    "WITHOUT",
];

const TEMPLATE_EC: &str = concat!(
    schema_line!(),
    r#"# Silt schema template: E-Commerce Product Search
# Guide: docs/schema-guide.md
#
# Next steps:
#   1) Adjust [source] and [[fields.*]] to match your SQLite table or JSONL file
#   2) silt build --config schema.toml --source app.sqlite --out catalog.silt
#   3) silt query catalog.silt '{"q":"まぐかっぷ","facets":["category_id"],"limit":10}'

[source]
# Columns streamed during `silt build` (keep volatile columns like `stock` in SQLite for live JOINs)
query = "SELECT id, title, brand_name, description, category_id, brand_id, price_yen, sales_30d FROM items WHERE is_deleted = 0"
id_column = "id"

[tokenizer]
preset = "ja_en_default"

# --- 1. Full-text searchable columns (keyword + typo search) ---
[[fields.text]]
name = "title"
weight = 3.0

[[fields.text]]
name = "brand_name"
weight = 2.0

[[fields.text]]
name = "description"
weight = 1.0

# --- 2. Categorical integer columns (exact filter + Roaring facet counts) ---
[[fields.facet]]
name = "category_id"
type = "u32"

[[fields.facet]]
name = "brand_id"
type = "u32"

# --- 3. Numeric columns (range filter gte/lte + score boosts) ---
[[fields.fast]]
name = "price_yen"
type = "i64"

[[fields.fast]]
name = "sales_30d"
type = "f32"
boost_norm = "log1p"

# Optional synonyms (0.6x decay weight)
[synonyms]
"マグカップ" = ["コーヒーカップ", "mug"]
"#
);

const TEMPLATE_BLOG: &str = concat!(
    schema_line!(),
    r#"# Silt schema template: Blog / News / Knowledge Base Search
# Guide: docs/schema-guide.md
#
# Next steps:
#   1) Adjust [source] and [[fields.*]] to match your articles table or JSONL file
#   2) silt build --config schema.toml --source blog.sqlite --out articles.silt
#   3) silt query articles.silt '{"q":"rust sqlite","facets":["category_id"],"limit":10}'

[source]
query = "SELECT id, title, summary, body, category_id, author_id, published_at, views_30d FROM articles WHERE is_published = 1"
id_column = "id"

[tokenizer]
preset = "ja_en_default"

[[fields.text]]
name = "title"
weight = 3.5

[[fields.text]]
name = "summary"
weight = 2.0

[[fields.text]]
name = "body"
weight = 1.0

[[fields.facet]]
name = "category_id"
type = "u32"

[[fields.facet]]
name = "author_id"
type = "u32"

[[fields.fast]]
name = "published_at"
type = "i64"

[[fields.fast]]
name = "views_30d"
type = "f32"
boost_norm = "log1p"
"#
);

const TEMPLATE_DOCS: &str = concat!(
    schema_line!(),
    r#"# Silt schema template: Technical Documentation / FAQ Search
# Guide: docs/schema-guide.md
#
# Next steps:
#   1) Adjust [source] and [[fields.*]] to match your docs/FAQ table or JSONL file
#   2) silt build --config schema.toml --source docs.sqlite --out docs.silt
#   3) silt query docs.silt '{"q":"認証 エラー","facets":["section_id"],"limit":10}'

[source]
query = "SELECT id, title, headings, content, section_id, priority FROM docs"
id_column = "id"

[tokenizer]
preset = "ja_en_default"

[[fields.text]]
name = "title"
weight = 4.0

[[fields.text]]
name = "headings"
weight = 2.5

[[fields.text]]
name = "content"
weight = 1.0

[[fields.facet]]
name = "section_id"
type = "u32"

[[fields.fast]]
name = "priority"
type = "f32"
boost_norm = "linear"
"#
);

#[cfg(test)]
mod tests {
    use super::*;
    use crate::{SchemaConfig, build_from_jsonl, build_from_sqlite, export_synthetic_dataset};
    use silt_engine::{CatalogPreset, Index, Query};

    #[test]
    fn all_templates_parse_as_valid_schema_config() {
        for template in [
            SchemaTemplate::Ec,
            SchemaTemplate::Blog,
            SchemaTemplate::Docs,
        ] {
            let parsed = SchemaConfig::from_toml_str(template.render_toml());
            assert!(parsed.is_ok(), "template {template:?} failed to parse");
        }
    }

    #[test]
    fn infers_schema_from_jsonl_and_builds_searchable_index() -> std::result::Result<(), String> {
        let jsonl_path =
            Path::new(env!("CARGO_MANIFEST_DIR")).join("../../examples/data/catalog.jsonl");
        let inferred = infer_schema_from_jsonl(&jsonl_path).map_err(|e| e.to_string())?;
        assert_eq!(inferred.id_column, "id");
        assert!(inferred.live_sqlite_columns.iter().any(|c| c == "stock"));
        assert!(
            inferred
                .live_sqlite_columns
                .iter()
                .any(|c| c == "is_deleted")
        );

        let toml_str = inferred.render_toml();
        let cfg = SchemaConfig::from_toml_str(&toml_str).map_err(|e| e.to_string())?;
        let out_silt = std::env::temp_dir().join("silt_test_init_jsonl.silt");
        build_from_jsonl(&cfg, &jsonl_path, &out_silt).map_err(|e| e.to_string())?;

        let idx = Index::open(&out_silt).map_err(|e| e.to_string())?;
        let res = idx
            .search(&Query {
                q: "まぐかっぷ".to_owned(),
                limit: 10,
                ..Query::default()
            })
            .map_err(|e| e.to_string())?;
        assert!(res.total_hits >= 2);
        drop(idx);
        let _ = std::fs::remove_file(&out_silt);
        Ok(())
    }

    #[test]
    fn infers_schema_from_jsonl_with_utf8_bom_and_crlf() -> std::result::Result<(), String> {
        let jsonl_path =
            std::env::temp_dir().join(format!("silt_test_init_bom_{}.jsonl", std::process::id()));
        std::fs::write(
            &jsonl_path,
            "\u{feff}{\"id\":1,\"title\":\"Coffee Mug\",\"price_yen\":1800}\r\n{\"id\":2,\"title\":\"Tea Pot\",\"price_yen\":2400}\r\n",
        )
        .map_err(|e| e.to_string())?;

        let inferred = infer_schema_from_jsonl(&jsonl_path).map_err(|e| e.to_string())?;
        assert_eq!(inferred.id_column, "id");
        assert!(inferred.text_fields.iter().any(|(n, _)| n == "title"));

        let _ = std::fs::remove_file(&jsonl_path);
        Ok(())
    }

    #[test]
    fn infers_schema_from_sqlite_and_builds_searchable_index() -> std::result::Result<(), String> {
        let db_path = std::env::temp_dir().join("silt_test_init_sqlite.sqlite");
        let tmp_silt = std::env::temp_dir().join("silt_test_init_seed.silt");
        let built_silt = std::env::temp_dir().join("silt_test_init_built.silt");

        export_synthetic_dataset(CatalogPreset::Custom(50), Some(&db_path), &tmp_silt)
            .map_err(|e| e.to_string())?;

        let inferred = infer_schema_from_sqlite(&db_path, None).map_err(|e| e.to_string())?;
        assert_eq!(inferred.table_name, "items");
        assert_eq!(inferred.id_column, "id");
        assert!(inferred.query.contains("WHERE is_deleted = 0"));

        let cfg =
            SchemaConfig::from_toml_str(&inferred.render_toml()).map_err(|e| e.to_string())?;
        build_from_sqlite(&cfg, &db_path, &built_silt).map_err(|e| e.to_string())?;

        let idx = Index::open(&built_silt).map_err(|e| e.to_string())?;
        assert_eq!(idx.doc_count(), 50);
        drop(idx);

        let _ = std::fs::remove_file(&db_path);
        let _ = std::fs::remove_file(&tmp_silt);
        let _ = std::fs::remove_file(&built_silt);
        Ok(())
    }

    #[test]
    fn sqlite_names_that_need_quotes_are_read_from_their_columns()
    -> std::result::Result<(), Box<dyn std::error::Error>> {
        let db_path = std::env::temp_dir().join(format!(
            "silt_infer_quoted_names_{}.sqlite",
            std::process::id()
        ));
        let _ = std::fs::remove_file(&db_path);
        let conn = Connection::open(&db_path)?;
        conn.execute_batch(
            r#"CREATE TABLE "order" (id INTEGER PRIMARY KEY, title TEXT, "group" TEXT,
                   "current_date" TEXT, "full name" TEXT, "a""b" TEXT, 商品名 TEXT);
               INSERT INTO "order" VALUES (1, 't', 'g', 'd', 'f', 'q', 'n');"#,
        )?;
        // Windows cannot delete the file at the end of the test while a connection is open.
        drop(conn);
        let inferred = infer_schema_from_sqlite(&db_path, None)?;
        assert_eq!(
            inferred.query,
            r#"SELECT id, title, "group", "current_date", "full name", "a""b", 商品名 FROM "order""#
        );
        let config = SchemaConfig::from_toml_str(&inferred.render_toml())?;
        let compiled = crate::compile_sqlite(&config, &db_path)?;
        assert_eq!(compiled.stats().doc_count, 1);
        let index = Index::from_bytes(compiled.bytes)?;
        for word in ["t", "g", "d", "f", "q", "n"] {
            let query = Query::from_json_str(&format!(r#"{{"q":"{word}","typo":false}}"#))?;
            assert_eq!(index.search(&query)?.total_hits, 1, "{word}");
        }
        std::fs::remove_file(&db_path)?;
        Ok(())
    }

    #[test]
    fn control_characters_in_names_stay_inside_their_value() -> Result<()> {
        let name = "line\nbreak\t\"\\\r\u{1}";
        let mut out = String::new();
        write_schema_header(&mut out, "", name, None, None);
        write_schema_footer(
            &mut out,
            &["stock\nid_column = \"x\"".to_owned()],
            &[("a\r\nb".to_owned(), "reason".to_owned())],
        );
        let parsed: toml::Table =
            toml::from_str(&out).map_err(|err| BuildError::InvalidSchema(err.to_string()))?;
        let id_column = parsed
            .get("source")
            .and_then(|source| source.get("id_column"))
            .and_then(toml::Value::as_str);
        assert_eq!(id_column, Some(name));
        Ok(())
    }
}
