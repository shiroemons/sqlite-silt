#![forbid(unsafe_code)]
//! Offline `.silt` index builder, TOML schema definitions, and SQLite/JSON/JSONL/CSV/TSV/Excel extractors.

use std::collections::BTreeMap;
use std::path::Path;

use rusqlite::{Connection, OpenFlags, params};
use serde::{Deserialize, Serialize};
use silt_engine::reference::{DEFAULT_BM25_B, DEFAULT_BM25_K1};
use silt_engine::{
    BoostNorm, CatalogPreset, DEFAULT_HIERARCHICAL_SEPARATOR, FastFieldKind, GeoPoint,
    MerchandisingRule, RenderingContent, SearchDefaults, SiltKey, SyntheticCatalogIter,
};
use thiserror::Error;

mod checks;
mod compiled;
pub mod init;
mod json;
#[cfg(feature = "json-schema")]
pub mod json_schema;
mod strict;
pub mod tabular;
pub mod writer;

use checks::SourceCheck;
use strict::explain_parse_error;

pub use checks::BuildWarning;
pub use compiled::CompiledIndex;
pub use init::{InferredSchema, SchemaTemplate, infer_schema_from_jsonl, infer_schema_from_sqlite};
pub use tabular::{
    AUTO_ROW_ID_COLUMN, ImportOptions, SourceFormat, build_from_csv, build_from_delimited,
    build_from_path, build_from_path_encrypted, build_from_tsv, build_from_xlsx,
    infer_schema_from_csv, infer_schema_from_delimited, infer_schema_from_path,
    infer_schema_from_tsv, infer_schema_from_xlsx, parse_delimiter_str,
};
pub use writer::{
    BuildDocument, BuildFacetField, BuildFastField, BuildGeoField, BuildHierarchicalField,
    BuildSchema, BuildStats, BuildTextField, FacetFieldKind, FacetInput, FastFieldValue, GeoSource,
    HierarchicalSource, build_iter_to_bytes, build_iter_to_bytes_encrypted, build_iter_to_file,
    build_iter_to_file_encrypted, build_to_bytes, build_to_bytes_encrypted, build_to_file,
    build_to_file_encrypted, default_key_path_for, encrypt_silt_file_atomically,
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

/// Settings of an index (`schema.toml`).
#[derive(Debug, Clone, Serialize, Deserialize)]
#[cfg_attr(feature = "json-schema", derive(schemars::JsonSchema))]
#[serde(deny_unknown_fields)]
#[expect(
    clippy::struct_excessive_bools,
    reason = "each flag maps one-to-one to an independent `schema.toml` switch"
)]
pub struct SchemaConfig {
    /// Where the documents come from.
    pub source: SourceConfig,
    /// How text is split into words.
    pub tokenizer: TokenizerConfig,
    /// What to search in, filter by, sort by, and return.
    pub fields: FieldsConfig,
    /// Words that also find others, such as `"マグカップ" = ["mug"]`. These matches score less.
    /// Synonyms with several words need `store_positions = true`.
    #[serde(default)]
    pub synonyms: BTreeMap<String, Vec<String>>,
    /// Rules that boost, demote, or exclude documents, or that return data such as a banner.
    #[serde(default, deserialize_with = "strict::rules")]
    #[cfg_attr(feature = "json-schema", schemars(with = "Vec<strict::RuleDef>"))]
    pub rules: Vec<MerchandisingRule>,
    /// Facet or fast field with the groups of which `distinct` keeps only some hits.
    #[serde(default)]
    pub attribute_for_distinct: Option<String>,
    /// Order in which dynamic widgets of `InstantSearch` show facets and their values.
    #[serde(default, deserialize_with = "strict::rendering_content")]
    #[cfg_attr(
        feature = "json-schema",
        schemars(with = "Option<strict::RenderingContentDef>")
    )]
    pub rendering_content: Option<RenderingContent>,
    /// What the number of times a word occurs, and the length of fields, mean for the score (BM25).
    #[serde(default)]
    pub ranking: RankingConfig,
    /// Values for what queries leave out. Names and values are those of the query JSON.
    #[serde(
        default,
        deserialize_with = "strict::search_defaults",
        skip_serializing_if = "SearchDefaults::is_empty"
    )]
    #[cfg_attr(feature = "json-schema", schemars(with = "strict::SearchDefaultsDef"))]
    pub search: SearchDefaults,
    /// Whether to store the positions of words, so that a word also finds its parts next to each other
    /// (`macbook` finds `Mac Book`), and searches for an exact `"phrase"` are fast. The file is larger with
    /// this.
    #[serde(default)]
    pub store_positions: bool,
    /// 語の管理表と整数列を、値が収まる短い固定幅で保存する。v0.25.0 以前の読み取り側には非対応。
    #[serde(default)]
    pub compact: bool,
    /// Whether words also match inside kana compounds (`カップ` finds `マグカップ`). The file is smaller
    /// without this.
    #[serde(default = "enabled_by_default")]
    pub kana_infix: bool,
    /// Whether words also match inside ASCII words (`book` finds `MacBook`). The file is smaller without
    /// this.
    #[serde(default = "enabled_by_default")]
    pub ascii_infix: bool,
    /// Whether three or more kanji also match inside kanji compounds (`美術館` finds `国立美術館`). The
    /// file is smaller without this.
    #[serde(default = "enabled_by_default")]
    pub kanji_infix: bool,
    /// Whether to compress stored fields. Set this to `false` if Silt v0.7.1 or older has to open the
    /// file.
    #[serde(default = "enabled_by_default")]
    pub compress_stored: bool,
}

/// Values that the scores of an index depend on. Queries cannot change them, because the index contains
/// the largest score of every block of postings.
#[derive(Debug, Clone, Copy, PartialEq, Serialize, Deserialize)]
#[cfg_attr(feature = "json-schema", derive(schemars::JsonSchema))]
#[serde(default, deny_unknown_fields)]
pub struct RankingConfig {
    /// How much more a document scores that contains a word more often, from `0` (not at all) to `10`.
    #[cfg_attr(
        feature = "json-schema",
        schemars(range(min = 0.0, max = RankingConfig::MAX_BM25_K1))
    )]
    pub bm25_k1: f64,
    /// How much less long fields score than short ones, from `0` (the same) to `1`.
    #[cfg_attr(feature = "json-schema", schemars(range(min = 0.0, max = 1.0)))]
    pub bm25_b: f64,
}

impl Default for RankingConfig {
    fn default() -> Self {
        Self {
            bm25_k1: DEFAULT_BM25_K1,
            bm25_b: DEFAULT_BM25_B,
        }
    }
}

impl RankingConfig {
    /// Largest `bm25_k1`. The index stores at most 256 as the largest score of a block of postings, and
    /// no word can score more up to this value.
    const MAX_BM25_K1: f64 = 10.0;

    fn validate(self) -> Result<()> {
        for (key, value, max) in [
            ("bm25_k1", self.bm25_k1, Self::MAX_BM25_K1),
            ("bm25_b", self.bm25_b, 1.0),
        ] {
            if !(0.0..=max).contains(&value) {
                return Err(BuildError::InvalidSchema(format!(
                    "`{key}` in [ranking] must be from 0 to {max} (got {value})"
                )));
            }
        }
        Ok(())
    }
}

const fn enabled_by_default() -> bool {
    true
}

/// Source database or tabular file extraction configuration.
#[derive(Debug, Clone, Serialize, Deserialize)]
#[cfg_attr(feature = "json-schema", derive(schemars::JsonSchema))]
#[serde(deny_unknown_fields)]
pub struct SourceConfig {
    /// `SELECT` statement that returns the documents of a SQLite database. Other sources do not need it.
    #[serde(default)]
    pub query: String,
    /// Column with the integer ID of a document, or `"_row"` to number the rows from 1.
    pub id_column: String,
    /// Character between the values of a CSV or TSV file, such as `";"`. Default: by the file name.
    #[serde(default)]
    pub delimiter: Option<String>,
    /// Sheet of an Excel or ODS file. Default: the first one.
    #[serde(default)]
    pub sheet: Option<String>,
}

/// Tokenizer selection configuration.
#[derive(Debug, Clone, Serialize, Deserialize)]
#[cfg_attr(feature = "json-schema", derive(schemars::JsonSchema))]
#[serde(deny_unknown_fields)]
pub struct TokenizerConfig {
    /// Name of the preset. There is only `"ja_en_default"`, for Japanese and English.
    #[cfg_attr(
        feature = "json-schema",
        schemars(schema_with = "json_schema::tokenizer_preset")
    )]
    pub preset: String,
}

/// Grouped field declarations.
#[derive(Debug, Clone, Default, Serialize, Deserialize)]
#[cfg_attr(feature = "json-schema", derive(schemars::JsonSchema))]
#[serde(deny_unknown_fields)]
#[cfg_attr(feature = "json-schema", schemars(transform = json_schema::require_text))]
pub struct FieldsConfig {
    /// Columns to search in.
    #[serde(default)]
    #[cfg_attr(feature = "json-schema", schemars(length(min = 1)))]
    pub text: Vec<TextFieldConfig>,
    /// Columns to filter by and to count the values of, such as a category.
    #[serde(default)]
    #[cfg_attr(
        feature = "json-schema",
        schemars(schema_with = "json_schema::facet_fields")
    )]
    pub facet: Vec<TypedFieldConfig>,
    /// Trees of facets, such as region > prefecture > city, with the names `<name>.lvl0`, `<name>.lvl1`, ...
    #[serde(default)]
    pub hierarchical: Vec<HierarchicalFieldConfig>,
    /// Columns with numbers to sort by, to filter by range, and to boost by.
    #[serde(default)]
    #[cfg_attr(
        feature = "json-schema",
        schemars(schema_with = "json_schema::fast_fields")
    )]
    pub fast: Vec<TypedFieldConfig>,
    /// Column or columns with the coordinates for searches by distance or area.
    #[serde(default)]
    pub geo: Option<GeoFieldConfig>,
    /// Columns that hits can return although they are not text fields with `store = true`.
    #[serde(default)]
    pub stored: Vec<String>,
}

/// Configuration for geographic coordinates (`[fields.geo]`).
///
/// Supports either:
/// - `source = "_geoloc"` (default): JSON object `{ "lat": ..., "lng": ... }` or `"lat, lng"` string.
/// - `lat = "lat"`, `lng = "lng"`: separate numeric columns.
#[derive(Debug, Clone, Default, Serialize, Deserialize)]
#[cfg_attr(feature = "json-schema", derive(schemars::JsonSchema))]
#[serde(deny_unknown_fields)]
#[cfg_attr(feature = "json-schema", schemars(transform = json_schema::add_geo_aliases))]
pub struct GeoFieldConfig {
    /// Column with `{ "lat": ..., "lng": ... }` or `"lat, lng"`. Default: `"_geoloc"`.
    #[serde(default)]
    pub source: Option<String>,
    /// Column with the latitude, if it has a column of its own. Needs `lng`.
    #[serde(default, alias = "lat_column")]
    pub lat: Option<String>,
    /// Column with the longitude, if it has a column of its own. Needs `lat`.
    #[serde(default, alias = "lng_column")]
    pub lng: Option<String>,
    /// Whether hits can return the coordinates, as `_geoloc`.
    #[serde(default)]
    pub store: bool,
}

fn default_hierarchical_separator() -> String {
    DEFAULT_HIERARCHICAL_SEPARATOR.to_owned()
}

/// Configuration for a hierarchical facet tree (`[[fields.hierarchical]]`).
///
/// Supports two source forms (mutually exclusive):
/// - `columns = ["region", "prefecture", "category"]`: composes cumulative paths from ordered columns.
/// - `source = "category_path"`: splits a single delimited path column (or JSON array of paths) into levels.
#[derive(Debug, Clone, Serialize, Deserialize)]
#[cfg_attr(feature = "json-schema", derive(schemars::JsonSchema))]
#[serde(deny_unknown_fields)]
pub struct HierarchicalFieldConfig {
    /// Name of the tree. Its levels are the facets `<name>.lvl0`, `<name>.lvl1`, and so on.
    pub name: String,
    /// Columns with one level each, from the top. Use either this or `source`.
    #[serde(default)]
    pub columns: Vec<String>,
    /// Column with whole paths, such as `"Kitchen > Cups"`. Use either this or `columns`.
    #[serde(default)]
    pub source: Option<String>,
    /// What separates the levels in the `source` column. Default: the `separator`.
    #[serde(default)]
    pub source_separator: Option<String>,
    /// What separates the levels in the values of the facets. Default: `" > "`, as in `InstantSearch`.
    #[serde(default = "default_hierarchical_separator")]
    pub separator: String,
    /// How many levels the tree has at most. Default: the number of `columns`, or 4 with `source`.
    #[serde(default)]
    #[cfg_attr(feature = "json-schema", schemars(range(min = 1, max = 16)))]
    pub max_depth: Option<usize>,
    /// Whether hits can return the levels, as `{ "lvl0": ..., "lvl1": ... }`.
    #[serde(default)]
    pub store: bool,
}

/// Configuration for a searchable text field.
#[derive(Debug, Clone, Serialize, Deserialize)]
#[cfg_attr(feature = "json-schema", derive(schemars::JsonSchema))]
#[serde(deny_unknown_fields)]
pub struct TextFieldConfig {
    /// Column name.
    pub name: String,
    /// How much matches in this column count compared with the others. With `0` they do not count.
    #[cfg_attr(feature = "json-schema", schemars(range(min = 0.0)))]
    pub weight: f32,
    /// Whether hits can return this column, with highlights.
    #[serde(default)]
    pub store: bool,
    /// Match contiguous fragments of at least three characters inside normalized ASCII terms in this field.
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub ascii_substring: bool,
}

/// Configuration for a typed facet or fast field.
#[derive(Debug, Clone, Serialize, Deserialize)]
#[cfg_attr(feature = "json-schema", derive(schemars::JsonSchema))]
#[serde(deny_unknown_fields)]
pub struct TypedFieldConfig {
    /// Column name.
    pub name: String,
    /// Type of the values. Facets have integers and strings, and fast fields have numbers.
    #[serde(rename = "type")]
    pub kind: String,
    /// How `boost` uses the number: `"log1p"` (default) dampens large ones, and `"linear"` does not.
    #[serde(default)]
    #[cfg_attr(
        feature = "json-schema",
        schemars(schema_with = "json_schema::boost_norm")
    )]
    pub boost_norm: Option<BoostNorm>,
}

impl SchemaConfig {
    /// Parses a TOML string into a validated [`SchemaConfig`].
    ///
    /// # Errors
    /// Returns [`BuildError::SchemaParse`] on TOML syntax errors and unknown keys, or
    /// [`BuildError::InvalidSchema`] if required fields are empty or a key is misspelled.
    pub fn from_toml_str(input: &str) -> Result<Self> {
        let stripped = input.strip_prefix('\u{feff}').unwrap_or(input);
        let cfg: Self = toml::from_str(stripped).map_err(explain_parse_error)?;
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

enum SqliteHierSource {
    Columns(Vec<usize>),
    Path {
        col_idx: usize,
        source_separator: String,
    },
}

enum SqliteGeoSource {
    Object(usize),
    Columns { lat_idx: usize, lng_idx: usize },
}

struct SqliteColumnPlan {
    id_col_idx: usize,
    text_col_indices: Vec<usize>,
    facet_col_indices: Vec<(usize, FacetFieldKind)>,
    hier_col_plans: Vec<(BuildHierarchicalField, SqliteHierSource)>,
    fast_col_indices: Vec<(usize, FastFieldKind)>,
    geo_plan: Option<(SqliteGeoSource, bool)>,
    stored_col_indices: Vec<(usize, String)>,
}

impl SqliteColumnPlan {
    fn resolve(
        stmt: &rusqlite::Statement<'_>,
        config: &SchemaConfig,
        schema: &BuildSchema,
    ) -> Result<Self> {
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

        let explicit_facets = schema.explicit_facet_fields();
        let mut facet_col_indices = Vec::with_capacity(explicit_facets.len());
        for ff in explicit_facets {
            let idx = stmt.column_index(&ff.name).map_err(|_| {
                BuildError::InvalidSchema(format!(
                    "facet field column `{}` not found in source.query result",
                    ff.name
                ))
            })?;
            facet_col_indices.push((idx, ff.kind));
        }

        let mut hier_col_plans = Vec::with_capacity(schema.hierarchical_fields.len());
        for hf in &schema.hierarchical_fields {
            let resolved = match &hf.source {
                HierarchicalSource::Columns(cols) => {
                    let mut indices = Vec::with_capacity(cols.len());
                    for col in cols {
                        let idx = stmt.column_index(col).map_err(|_| {
                            BuildError::InvalidSchema(format!(
                                "hierarchical `{}` column `{col}` not found in source.query result",
                                hf.name
                            ))
                        })?;
                        indices.push(idx);
                    }
                    SqliteHierSource::Columns(indices)
                }
                HierarchicalSource::Path {
                    column,
                    source_separator,
                } => {
                    let idx = stmt.column_index(column).map_err(|_| {
                        BuildError::InvalidSchema(format!(
                            "hierarchical `{}` source column `{column}` not found in source.query result",
                            hf.name
                        ))
                    })?;
                    SqliteHierSource::Path {
                        col_idx: idx,
                        source_separator: source_separator.clone(),
                    }
                }
            };
            hier_col_plans.push((hf.clone(), resolved));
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

        let geo_plan = resolve_sqlite_geo_plan(stmt, schema)?;

        let mut stored_col_indices = Vec::with_capacity(schema.stored_fields.len());
        for name in &schema.stored_fields {
            if schema.is_synthesized_stored_field(name) {
                continue;
            }
            let idx = stmt.column_index(name).map_err(|_| {
                BuildError::InvalidSchema(format!(
                    "stored field column `{name}` not found in source.query result"
                ))
            })?;
            stored_col_indices.push((idx, name.clone()));
        }

        Ok(Self {
            id_col_idx,
            text_col_indices,
            facet_col_indices,
            hier_col_plans,
            fast_col_indices,
            geo_plan,
            stored_col_indices,
        })
    }

    fn extract_row(
        &self,
        row: &rusqlite::Row<'_>,
        row_num: usize,
        total_facets: usize,
        check: &mut SourceCheck<'_>,
    ) -> Result<BuildDocument> {
        let external_id: i64 = row.get(self.id_col_idx)?;
        let mut text_fields = Vec::with_capacity(self.text_col_indices.len());
        for &col_idx in &self.text_col_indices {
            let val: Option<String> = row.get(col_idx)?;
            text_fields.push(val.unwrap_or_default());
        }
        let mut facet_values = Vec::with_capacity(total_facets);
        for (idx, &(col_idx, kind)) in self.facet_col_indices.iter().enumerate() {
            let (value, fits) = read_sqlite_facet_input(row, col_idx, kind)?;
            if !fits {
                check.see_facet_misfit(idx, row_num);
            }
            facet_values.push(value);
        }
        let mut stored_fields = BTreeMap::new();
        for (col_idx, name) in &self.stored_col_indices {
            if let Some(val) = read_sqlite_json_value(row, *col_idx)? {
                stored_fields.insert(name.clone(), val);
            }
        }
        for (hf, plan) in &self.hier_col_plans {
            let levels = match plan {
                SqliteHierSource::Columns(indices) => {
                    let mut owned = Vec::with_capacity(indices.len());
                    for &col_idx in indices {
                        owned.push(read_sqlite_optional_string(row, col_idx)?);
                    }
                    let refs: Vec<Option<&str>> = owned.iter().map(Option::as_deref).collect();
                    hf.expand_column_values(&refs)
                }
                SqliteHierSource::Path {
                    col_idx,
                    source_separator,
                } => {
                    let paths = read_sqlite_optional_string(row, *col_idx)?
                        .map_or_default(|raw| parse_hierarchical_path_list(&raw));
                    hf.expand_path_strings(&paths, source_separator)
                }
            };
            if hf.store
                && let Some(obj) = hf.build_stored_object(&levels)
            {
                stored_fields.insert(hf.name.clone(), obj);
            }
            facet_values.extend(levels);
        }
        let mut fast_values = Vec::with_capacity(self.fast_col_indices.len());
        for (idx, &(col_idx, kind)) in self.fast_col_indices.iter().enumerate() {
            let val = match kind {
                FastFieldKind::I64 => {
                    FastFieldValue::I64(row.get::<_, Option<i64>>(col_idx)?.unwrap_or(0))
                }
                FastFieldKind::U32 => {
                    let raw = row.get::<_, Option<i64>>(col_idx)?.unwrap_or(0);
                    FastFieldValue::U32(u32::try_from(raw).unwrap_or_else(|_| {
                        check.see_misfit(idx, row_num);
                        0
                    }))
                }
                FastFieldKind::F32 | FastFieldKind::F64 => {
                    FastFieldValue::F64(row.get::<_, Option<f64>>(col_idx)?.unwrap_or(0.0))
                }
            };
            fast_values.push(val);
        }
        let geo = if let Some((ref src, store_geo)) = self.geo_plan {
            let pt = match src {
                SqliteGeoSource::Object(col_idx) => read_sqlite_optional_string(row, *col_idx)?
                    .and_then(|raw| parse_geo_point_from_str(&raw)),
                SqliteGeoSource::Columns { lat_idx, lng_idx } => {
                    let lat = row.get::<_, Option<f64>>(*lat_idx)?;
                    let lng = row.get::<_, Option<f64>>(*lng_idx)?;
                    match (lat, lng) {
                        (Some(la), Some(lo)) => {
                            let pt = GeoPoint::new(la, lo);
                            pt.is_valid().then_some(pt)
                        }
                        _ => None,
                    }
                }
            };
            if store_geo && let Some(pt) = pt {
                stored_fields.insert(
                    "_geoloc".to_owned(),
                    serde_json::json!({ "lat": pt.lat, "lng": pt.lng }),
                );
            }
            pt
        } else {
            None
        };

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
    let index = compile_sqlite(config, sqlite_path.as_ref())?;
    index.write(out_path)
}

pub(crate) fn compile_sqlite(config: &SchemaConfig, sqlite_path: &Path) -> Result<CompiledIndex> {
    if config.source.query.trim().is_empty() {
        return Err(BuildError::InvalidSchema(
            "source.query must not be empty for SQLite sources".to_owned(),
        ));
    }
    let schema = BuildSchema::from_config(config)?;
    let flags = OpenFlags::SQLITE_OPEN_READ_ONLY | OpenFlags::SQLITE_OPEN_NO_MUTEX;
    let conn = Connection::open_with_flags(sqlite_path, flags)?;
    let mut stmt = conn.prepare(&config.source.query)?;
    let plan = SqliteColumnPlan::resolve(&stmt, config, &schema)?;

    let mut rows = stmt.query([])?;
    let mut row_num = 0_usize;
    CompiledIndex::from_documents(&schema, SourceCheck::of_table(&schema), |check| {
        let row = match rows.next() {
            Ok(row) => row?,
            Err(err) => return Some(Err(err.into())),
        };
        row_num = row_num.saturating_add(1);
        Some(plan.extract_row(row, row_num, schema.facet_fields.len(), check))
    })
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
    let index = compile_jsonl(config, jsonl_path.as_ref())?;
    index.write(out_path)
}

pub(crate) fn compile_jsonl(config: &SchemaConfig, path: &Path) -> Result<CompiledIndex> {
    compile_objects(config, json::read_lines(path)?)
}

/// Compiles a file that is a JSON array of objects.
pub(crate) fn compile_json_array(config: &SchemaConfig, path: &Path) -> Result<CompiledIndex> {
    compile_objects(config, json::read_array(path)?)
}

fn compile_objects(
    config: &SchemaConfig,
    mut objects: impl Iterator<Item = json::ObjectResult>,
) -> Result<CompiledIndex> {
    let schema = BuildSchema::from_config(config)?;
    let id_column = &config.source.id_column;
    let mut row_num = 0_usize;
    CompiledIndex::from_documents(&schema, SourceCheck::of_objects(&schema), |check| {
        let (place, object) = match objects.next()? {
            Ok(found) => found,
            Err(err) => return Some(Err(err)),
        };
        row_num = row_num.saturating_add(1);
        check.see_object(&object);
        Some(extract_json_document(
            &object, &schema, id_column, place, row_num, check,
        ))
    })
}

fn extract_json_document(
    obj: &serde_json::Map<String, serde_json::Value>,
    schema: &BuildSchema,
    id_column: &str,
    place: json::Place,
    row_num: usize,
    check: &mut SourceCheck<'_>,
) -> Result<BuildDocument> {
    let external_id = if id_column == AUTO_ROW_ID_COLUMN {
        i64::try_from(row_num)
            .map_err(|_| BuildError::InvalidSchema("row count exceeds i64::MAX".to_owned()))?
    } else {
        obj.get(id_column)
            .and_then(serde_json::Value::as_i64)
            .ok_or_else(|| {
                BuildError::InvalidSchema(format!(
                    "{place} missing integer id_column `{id_column}`"
                ))
            })?
    };

    let mut text_fields = Vec::with_capacity(schema.text_fields.len());
    for tf in &schema.text_fields {
        let text =
            json::look_up(obj, &tf.name).map_or_else(String::new, |value| json::text_of(&value));
        text_fields.push(text);
    }

    let mut facet_values = Vec::with_capacity(schema.facet_fields.len());
    for (idx, ff) in schema.explicit_facet_fields().iter().enumerate() {
        let raw = json::look_up(obj, &ff.name);
        let (value, fits) = extract_json_facet_input(raw.as_deref(), ff.kind);
        if !fits {
            if matches!(ff.kind, FacetFieldKind::Integer | FacetFieldKind::String)
                && !raw.as_deref().is_some_and(serde_json::Value::is_array)
            {
                check.see_scalar_misfit(idx, row_num);
            } else {
                check.see_facet_misfit(idx, row_num);
            }
        }
        facet_values.push(value);
    }

    let mut fast_values = Vec::with_capacity(schema.fast_fields.len());
    for (idx, col) in schema.fast_fields.iter().enumerate() {
        let raw = json::look_up(obj, &col.name).filter(|raw| !raw.is_null());
        let (val, fits) = extract_json_fast_value(raw.as_deref(), col.kind);
        if raw.is_some() && !fits {
            check.see_misfit(idx, row_num);
        }
        fast_values.push(val);
    }

    let mut stored_fields = BTreeMap::new();
    for name in &schema.stored_fields {
        if schema.is_synthesized_stored_field(name) {
            continue;
        }
        if let Some(val) = json::look_up(obj, name)
            && !val.is_null()
        {
            stored_fields.insert(name.clone(), val.into_owned());
        }
    }

    for hf in &schema.hierarchical_fields {
        let levels = match &hf.source {
            HierarchicalSource::Columns(cols) => {
                let owned: Vec<Option<String>> = cols
                    .iter()
                    .map(|c| {
                        json::look_up(obj, c)
                            .and_then(|value| json_value_as_string(&value))
                            .filter(|s| !s.trim().is_empty())
                    })
                    .collect();
                let refs: Vec<Option<&str>> = owned.iter().map(Option::as_deref).collect();
                hf.expand_column_values(&refs)
            }
            HierarchicalSource::Path {
                column,
                source_separator,
            } => {
                let paths = extract_json_path_list(json::look_up(obj, column).as_deref());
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

    let geo = extract_jsonl_geo(obj, schema.geo_field.as_ref(), &mut stored_fields);

    Ok(BuildDocument {
        external_id,
        text_fields,
        facet_values,
        fast_values,
        stored_fields,
        geo,
    })
}

/// Returns what a fast field has for `raw`, and whether that is the number in `raw`.
fn extract_json_fast_value(
    raw: Option<&serde_json::Value>,
    kind: FastFieldKind,
) -> (FastFieldValue, bool) {
    match kind {
        FastFieldKind::I64 => {
            let number = raw.and_then(serde_json::Value::as_i64);
            (FastFieldValue::I64(number.unwrap_or(0)), number.is_some())
        }
        FastFieldKind::U32 => {
            let number = raw.and_then(serde_json::Value::as_u64);
            let small = u32::try_from(number.unwrap_or(0));
            let fits = number.is_some() && small.is_ok();
            (FastFieldValue::U32(small.unwrap_or(u32::MAX)), fits)
        }
        FastFieldKind::F32 | FastFieldKind::F64 => {
            let number = raw.and_then(serde_json::Value::as_f64);
            (FastFieldValue::F64(number.unwrap_or(0.0)), number.is_some())
        }
    }
}

fn resolve_sqlite_geo_plan(
    stmt: &rusqlite::Statement<'_>,
    schema: &BuildSchema,
) -> Result<Option<(SqliteGeoSource, bool)>> {
    let Some(ref gf) = schema.geo_field else {
        return Ok(None);
    };
    let src = match &gf.source {
        GeoSource::Object(col) => {
            let idx = stmt.column_index(col).map_err(|_| {
                BuildError::InvalidSchema(format!(
                    "geo source column `{col}` not found in source.query result"
                ))
            })?;
            SqliteGeoSource::Object(idx)
        }
        GeoSource::Columns { lat, lng } => {
            let lat_idx = stmt.column_index(lat).map_err(|_| {
                BuildError::InvalidSchema(format!(
                    "geo lat column `{lat}` not found in source.query result"
                ))
            })?;
            let lng_idx = stmt.column_index(lng).map_err(|_| {
                BuildError::InvalidSchema(format!(
                    "geo lng column `{lng}` not found in source.query result"
                ))
            })?;
            SqliteGeoSource::Columns { lat_idx, lng_idx }
        }
    };
    Ok(Some((src, gf.store)))
}

fn extract_jsonl_geo(
    obj: &serde_json::Map<String, serde_json::Value>,
    geo_field: Option<&BuildGeoField>,
    stored_fields: &mut BTreeMap<String, serde_json::Value>,
) -> Option<GeoPoint> {
    let gf = geo_field?;
    let pt = match &gf.source {
        GeoSource::Object(col) => {
            json::look_up(obj, col).and_then(|value| parse_geo_point_from_json(&value))
        }
        GeoSource::Columns { lat, lng } => {
            let la = json::look_up(obj, lat).and_then(|value| value.as_f64())?;
            let lo = json::look_up(obj, lng).and_then(|value| value.as_f64())?;
            let p = GeoPoint::new(la, lo);
            p.is_valid().then_some(p)
        }
    };
    if gf.store
        && let Some(p) = pt
    {
        stored_fields.insert(
            "_geoloc".to_owned(),
            serde_json::json!({ "lat": p.lat, "lng": p.lng }),
        );
    }
    pt
}

pub(crate) fn parse_geo_point_from_json(val: &serde_json::Value) -> Option<GeoPoint> {
    match val {
        serde_json::Value::Object(map) => {
            let lat = map.get("lat").and_then(serde_json::Value::as_f64)?;
            let lng = map
                .get("lng")
                .or_else(|| map.get("lon"))
                .and_then(serde_json::Value::as_f64)?;
            let pt = GeoPoint::new(lat, lng);
            pt.is_valid().then_some(pt)
        }
        serde_json::Value::String(s) => parse_geo_point_from_str(s),
        _ => None,
    }
}

pub(crate) fn parse_geo_point_from_str(raw: &str) -> Option<GeoPoint> {
    let trimmed = raw.trim();
    if trimmed.is_empty() {
        return None;
    }
    if trimmed.starts_with('{')
        && let Ok(val) = serde_json::from_str::<serde_json::Value>(trimmed)
    {
        return parse_geo_point_from_json(&val);
    }
    GeoPoint::parse(trimmed).ok()
}

fn json_value_as_string(val: &serde_json::Value) -> Option<String> {
    match val {
        serde_json::Value::String(s) => Some(s.clone()),
        serde_json::Value::Number(n) => Some(n.to_string()),
        serde_json::Value::Bool(b) => Some(b.to_string()),
        _ => None,
    }
}

fn extract_json_path_list(val: Option<&serde_json::Value>) -> Vec<String> {
    let Some(v) = val else {
        return Vec::new();
    };
    match v {
        serde_json::Value::String(s) => parse_hierarchical_path_list(s),
        serde_json::Value::Array(arr) => arr
            .iter()
            .filter_map(serde_json::Value::as_str)
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .map(str::to_owned)
            .collect(),
        _ => Vec::new(),
    }
}

pub(crate) fn parse_hierarchical_path_list(raw: &str) -> Vec<String> {
    let trimmed = raw.trim();
    if trimmed.is_empty() {
        return Vec::new();
    }
    if trimmed.starts_with('[')
        && let Ok(parsed) = serde_json::from_str::<Vec<String>>(trimmed)
    {
        return parsed
            .into_iter()
            .map(|s| s.trim().to_owned())
            .filter(|s| !s.is_empty())
            .collect();
    }
    vec![trimmed.to_owned()]
}

fn read_sqlite_optional_string(row: &rusqlite::Row<'_>, col_idx: usize) -> Result<Option<String>> {
    match row.get_ref(col_idx)? {
        rusqlite::types::ValueRef::Null | rusqlite::types::ValueRef::Blob(_) => Ok(None),
        rusqlite::types::ValueRef::Integer(v) => Ok(Some(v.to_string())),
        rusqlite::types::ValueRef::Real(v) => Ok(Some(v.to_string())),
        rusqlite::types::ValueRef::Text(bytes) => {
            let s = std::str::from_utf8(bytes).unwrap_or("").trim();
            if s.is_empty() {
                Ok(None)
            } else {
                Ok(Some(s.to_owned()))
            }
        }
    }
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
) -> Result<(FacetInput, bool)> {
    match kind {
        FacetFieldKind::Integer => {
            Ok((FacetInput::from(row.get::<_, Option<i64>>(col_idx)?), true))
        }
        FacetFieldKind::IntegerArray => match row.get_ref(col_idx)? {
            rusqlite::types::ValueRef::Integer(v) => Ok((FacetInput::Int(v), true)),
            rusqlite::types::ValueRef::Text(bytes) => {
                let Ok(raw) = std::str::from_utf8(bytes) else {
                    return Ok((FacetInput::None, false));
                };
                Ok(parse_int_list_str(raw, ','))
            }
            rusqlite::types::ValueRef::Null => Ok((FacetInput::None, true)),
            _ => Ok((FacetInput::None, false)),
        },
        FacetFieldKind::String => {
            let val: Option<String> = row.get(col_idx)?;
            Ok((val.map_or(FacetInput::None, FacetInput::Str), true))
        }
        FacetFieldKind::StringArray => {
            let val: Option<String> = row.get(col_idx)?;
            Ok(val.map_or((FacetInput::None, true), |raw| {
                parse_string_list_str(&raw, ',')
            }))
        }
    }
}

fn extract_json_facet_input(
    val: Option<&serde_json::Value>,
    kind: FacetFieldKind,
) -> (FacetInput, bool) {
    let Some(v) = val.filter(|v| !v.is_null()) else {
        return (FacetInput::None, true);
    };
    match kind {
        FacetFieldKind::Integer => (FacetInput::from(v.as_i64()), v.is_i64()),
        FacetFieldKind::IntegerArray => match v {
            serde_json::Value::Number(n) => (FacetInput::from(n.as_i64()), n.is_i64()),
            serde_json::Value::Array(arr) => int_facet_values(arr),
            serde_json::Value::String(s) => parse_int_list_str(s, ','),
            _ => (FacetInput::None, false),
        },
        FacetFieldKind::String => (
            v.as_str()
                .map_or(FacetInput::None, |s| FacetInput::Str(s.to_owned())),
            v.is_string(),
        ),
        FacetFieldKind::StringArray => match v {
            serde_json::Value::Array(arr) => string_facet_values(arr),
            serde_json::Value::String(s) => parse_string_list_str(s, ','),
            _ => (FacetInput::None, false),
        },
    }
}

fn string_facet_values(arr: &[serde_json::Value]) -> (FacetInput, bool) {
    let values: Vec<_> = arr
        .iter()
        .filter_map(serde_json::Value::as_str)
        .map(str::to_owned)
        .collect();
    let fits = values.len() == arr.len();
    (FacetInput::Strs(values), fits)
}

fn int_facet_values(arr: &[serde_json::Value]) -> (FacetInput, bool) {
    let values: Vec<_> = arr.iter().filter_map(serde_json::Value::as_i64).collect();
    let fits = values.len() == arr.len();
    (FacetInput::Ints(values), fits)
}

fn parse_string_list_str(raw: &str, separator: char) -> (FacetInput, bool) {
    let trimmed = raw.trim();
    if trimmed.starts_with('[') {
        // 不正な JSON を区切り文字で分解すると、引用符や括弧までラベルになる。
        return serde_json::from_str::<Vec<serde_json::Value>>(trimmed)
            .map_or((FacetInput::None, false), |values| {
                string_facet_values(&values)
            });
    }
    let values = trimmed
        .split(separator)
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .map(str::to_owned)
        .collect();
    (FacetInput::Strs(values), true)
}

fn parse_int_list_str(raw: &str, separator: char) -> (FacetInput, bool) {
    let trimmed = raw.trim();
    if trimmed.is_empty() {
        return (FacetInput::Ints(Vec::new()), true);
    }
    let (body, mut fits) = if let Some(list) = trimmed.strip_prefix('[') {
        if let Ok(values) = serde_json::from_str::<Vec<serde_json::Value>>(trimmed) {
            return int_facet_values(&values);
        }
        // 壊れた数値リストでも、独立して整数と解釈できる要素を残す。
        (list.strip_suffix(']').unwrap_or(list), false)
    } else {
        (trimmed, true)
    };
    let values = body
        .split(separator)
        .filter_map(|part| {
            let number = part.trim().parse::<i64>().ok();
            fits &= number.is_some();
            number
        })
        .collect();
    (FacetInput::Ints(values), fits)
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
    export_synthetic_dataset_with_encryption(
        preset,
        sqlite_out_path,
        silt_out_path.as_ref(),
        include_stored,
        None,
    )
}

/// Writes a sample index and, optionally, a SQLite database with the same records.
///
/// `encryption` holds the key and, for a generated key that has to be saved, the path of a new file for it.
///
/// # Errors
/// Returns an error if output paths collide, or if generating, encrypting, or writing the data fails.
pub fn export_synthetic_dataset_with_encryption(
    preset: CatalogPreset,
    sqlite_out_path: Option<&Path>,
    silt_out_path: &Path,
    include_stored: bool,
    encryption: Option<(&SiltKey, Option<&Path>)>,
) -> Result<BuildStats> {
    let key_out = encryption.and_then(|(_, path)| path);
    let database = sqlite_out_path
        .map(|path| {
            let staged = writer::StagedFile::write(path, &[])?;
            check_sample_paths(path, silt_out_path, key_out)?;
            write_synthetic_sqlite(preset, staged.path())?;
            Ok::<_, BuildError>(staged)
        })
        .transpose()?;
    let schema = if include_stored {
        BuildSchema::default_ec_catalog_with_stored()
    } else {
        BuildSchema::default_ec_catalog()
    };
    let documents = SyntheticCatalogIter::with_default_seed(preset).map(|item| {
        if include_stored {
            BuildDocument::from_synthetic_with_stored(&item)
        } else {
            BuildDocument::from_synthetic(&item)
        }
    });
    let (bytes, stats) = if let Some((key, _)) = encryption {
        build_iter_to_bytes_encrypted(&schema, documents, key)?
    } else {
        build_iter_to_bytes(&schema, documents)?
    };
    let staged = writer::StagedFile::write(silt_out_path, &bytes)?;
    if let Some((key, Some(path))) = encryption {
        staged.commit_with_key(path, key)?;
    } else {
        staged.commit()?;
    }
    if let Some(database) = database {
        database.commit()?;
    }
    Ok(stats)
}

fn check_sample_paths(database: &Path, index: &Path, key: Option<&Path>) -> Result<()> {
    use std::fs;

    // 新しいファイルも一時的に名前を確保し、大文字小文字や親ディレクトリの別名を
    // ファイルシステム自身に解決させる。既存のデータベースは変更しない。
    let reserved = match fs::File::create_new(database) {
        Ok(_) => true,
        Err(err) if err.kind() == std::io::ErrorKind::AlreadyExists && database.is_file() => false,
        Err(err) => return Err(err.into()),
    };
    let result = (|| {
        let db = fs::canonicalize(database)?;
        for path in std::iter::once(index).chain(key) {
            if path.try_exists()? && fs::canonicalize(path)? == db {
                return Err(BuildError::InvalidSchema(
                    "SQLite, index and key paths must be distinct".to_owned(),
                ));
            }
        }
        Ok(())
    })();
    if reserved {
        fs::remove_file(database)?;
    }
    result
}

fn write_synthetic_sqlite(preset: CatalogPreset, db_path: &Path) -> Result<()> {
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

    #[test]
    fn parses_schema_toml_with_utf8_bom_and_crlf() -> Result<()> {
        let raw = include_str!("../../../docker/examples/schema.toml");
        let with_bom = format!(
            "\u{feff}{}",
            raw.replace("\r\n", "\n").replace('\n', "\r\n")
        );
        let parsed = SchemaConfig::from_toml_str(&with_bom)?;
        assert_eq!(parsed.source.id_column, "id");
        assert_eq!(parsed.fields.text.len(), 3);
        Ok(())
    }

    #[test]
    fn builds_jsonl_with_utf8_bom_and_crlf_and_overwrites_atomically() -> Result<()> {
        let dir = std::env::temp_dir().join(format!("silt_bom_jsonl_{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir)?;
        let jsonl_path = dir.join("items.jsonl");
        let out_silt = dir.join("catalog.silt");

        std::fs::write(
            &jsonl_path,
            "\u{feff}{\"id\":1,\"title\":\"美濃焼 マグカップ\"}\r\n{\"id\":2,\"title\":\"陶器 ティーポット\"}\r\n",
        )?;

        let cfg = SchemaConfig::from_toml_str(
            "\u{feff}[source]\r\nid_column = \"id\"\r\n[tokenizer]\r\npreset = \"ja_en_default\"\r\n[[fields.text]]\r\nname = \"title\"\r\nweight = 2.0\r\n",
        )?;

        let first = build_from_jsonl(&cfg, &jsonl_path, &out_silt)?;
        assert_eq!(first.doc_count, 2);

        // Overwriting an existing `.silt` file atomically must succeed and leave no `.tmp` files.
        let second = build_from_jsonl(&cfg, &jsonl_path, &out_silt)?;
        assert_eq!(second.doc_count, 2);

        let leftover_tmp = std::fs::read_dir(&dir)?
            .filter_map(std::result::Result::ok)
            .any(|e| e.file_name().to_string_lossy().contains(".tmp."));
        assert!(!leftover_tmp, "atomic build left behind a temporary file");

        let _ = std::fs::remove_dir_all(&dir);
        Ok(())
    }
}
