#![forbid(unsafe_code)]
//! Offline `.silt` v1 binary compiler with chunked parallel tokenization, portable Roaring
//! Bitmap facets, columnar Fast Fields, and atomic file writes.

use std::collections::hash_map::{DefaultHasher, Entry};
use std::collections::{BTreeMap, BTreeSet, HashMap, HashSet};
use std::fs::{self, File, OpenOptions};
use std::hash::Hasher;
use std::io::Write;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU64, Ordering};

use fst::MapBuilder;
use rayon::prelude::*;
use roaring::RoaringBitmap;
use serde::{Deserialize, Serialize};
use silt_engine::ascii_substring;
use silt_engine::crypto::{SiltKey, encrypt_silt_bytes};
use silt_engine::facets::encode_facet_store;
use silt_engine::format::terms::TermTableWriter;
use silt_engine::format::{
    DEFAULT_HIERARCHICAL_SEPARATOR, EXTERNAL_ID_COLUMN, FacetFieldMeta, FastFieldKind,
    FastFieldMeta, FileFooter, FileHeader, HierarchicalFacetMeta, IndexMetadata, RenderingContent,
    SectionKind, TermTableEntry, TextFieldMeta, TocEntry, align_up_8, compute_schema_hash, crc32c,
    field_length_column_name, quantize_max_score_q16,
};
use silt_engine::geo::{GEO_LAT_COLUMN, GEO_LNG_COLUMN, GeoPoint};
use silt_engine::infix::{InfixScripts, encode_infix_section};
use silt_engine::merchandising::{BoostNorm, MerchandisingRule};
use silt_engine::positions::{TermPositions, encode_positions_section};
use silt_engine::postings::{PostingInput, encode_posting_list};
use silt_engine::reference::{DEFAULT_BM25_B, DEFAULT_BM25_K1};
use silt_engine::text::{normalize_text, tokenize_document_field, tokenize_query};
use silt_engine::types::{i64_to_f64, u64_to_f64};
use silt_engine::{ByteOffset, DocId, FieldId, HEADER_SIZE, SearchDefaults, SyntheticItem};

mod stored;

use self::stored::StoredJson;
use crate::checks::check_names;
use crate::{BuildError, Result, SchemaConfig};

/// Batch size for chunked parallel tokenization (bounds peak string memory on 1M+ builds).
const TOKENIZE_BATCH_SIZE: usize = 16_384;

/// Single text field definition used during offline index compilation.
#[derive(Debug, Clone, PartialEq)]
pub struct BuildTextField {
    /// Zero-based field identifier (`0..16`).
    pub id: FieldId,
    /// Schema field name.
    pub name: String,
    /// Relative BM25F field weight.
    pub weight: f64,
    /// Whether to index substrings of ASCII terms in this field.
    pub ascii_substring: bool,
}

/// Facet column value kind configured in `[[fields.facet]]`.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum FacetFieldKind {
    /// Single integer category ID (`"u32"` or `"i64"`).
    Integer,
    /// Multi-value integer array (`"u32[]"` or `"i64[]"`).
    IntegerArray,
    /// Single string label dictionary-encoded to integer IDs (`"string"` / `"str"`).
    String,
    /// Multi-value string tag array dictionary-encoded to integer IDs (`"string[]"` / `"tags"`).
    StringArray,
}

impl FacetFieldKind {
    /// Returns `true` when this facet stores dictionary-encoded string labels.
    #[must_use]
    pub const fn is_string(self) -> bool {
        matches!(self, Self::String | Self::StringArray)
    }
}

/// Facet value(s) supplied for a single facet field of a [`BuildDocument`].
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum FacetInput {
    /// Missing / null value.
    None,
    /// Single integer category ID.
    Int(i64),
    /// Multiple integer category IDs (e.g., multi-category membership).
    Ints(Vec<i64>),
    /// Single string label (e.g., `"kitchen"`).
    Str(String),
    /// Multiple string labels (e.g., `["gift", "sale"]`).
    Strs(Vec<String>),
}

impl From<Option<i64>> for FacetInput {
    fn from(value: Option<i64>) -> Self {
        value.map_or(Self::None, Self::Int)
    }
}

/// Single categorical facet field definition backed by Roaring Bitmaps.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct BuildFacetField {
    /// Zero-based facet field identifier.
    pub id: FieldId,
    /// Schema field name (e.g., `"category_id"`, `"category"`, `"tags"`).
    pub name: String,
    /// Value encoding kind (integer, integer array, string, or string array).
    pub kind: FacetFieldKind,
}

/// Single numeric Fast Field definition stored as a dense Little-Endian column.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct BuildFastField {
    /// Schema field name (e.g., `"price_yen"`).
    pub name: String,
    /// Scalar binary element type.
    pub kind: FastFieldKind,
}

/// Scalar numeric value for a Fast Field column in [`BuildDocument`].
#[derive(Debug, Clone, Copy, PartialEq)]
pub enum FastFieldValue {
    /// Signed 64-bit integer.
    I64(i64),
    /// Unsigned 32-bit integer.
    U32(u32),
    /// IEEE-754 32-bit float.
    F32(f32),
    /// IEEE-754 64-bit float.
    F64(f64),
}

impl FastFieldValue {
    fn encode_as(self, field: &BuildFastField, external_id: i64, out: &mut Vec<u8>) -> Result<()> {
        let invalid_float = || {
            BuildError::InvalidSchema(format!(
                "fast field `{}` for external_id {external_id} is not finite as {:?}",
                field.name, field.kind
            ))
        };
        match (self, field.kind) {
            (Self::F32(v), _) if !v.is_finite() => return Err(invalid_float()),
            (Self::F64(v), _) if !v.is_finite() => return Err(invalid_float()),
            (Self::I64(v), FastFieldKind::I64) => out.extend_from_slice(&v.to_le_bytes()),
            (Self::U32(v), FastFieldKind::I64) => {
                out.extend_from_slice(&i64::from(v).to_le_bytes());
            }
            (Self::U32(v), FastFieldKind::U32) => out.extend_from_slice(&v.to_le_bytes()),
            (Self::I64(v), FastFieldKind::U32) => {
                let clamped = u32::try_from(v).unwrap_or(0);
                out.extend_from_slice(&clamped.to_le_bytes());
            }
            (Self::F32(v), FastFieldKind::F32) => out.extend_from_slice(&v.to_le_bytes()),
            (Self::F64(v), FastFieldKind::F64) => out.extend_from_slice(&v.to_le_bytes()),
            (Self::F32(v), FastFieldKind::F64) => {
                out.extend_from_slice(&f64::from(v).to_le_bytes());
            }
            (Self::I64(v), FastFieldKind::F64) => {
                out.extend_from_slice(&i64_to_f64(v).to_le_bytes());
            }
            (Self::U32(v), FastFieldKind::F64) => {
                out.extend_from_slice(&f64::from(v).to_le_bytes());
            }
            (Self::F64(v), FastFieldKind::F32) => {
                #[expect(
                    clippy::cast_possible_truncation,
                    reason = "explicit schema-configured f32 fast field narrowing"
                )]
                let narrow = v as f32;
                if !narrow.is_finite() {
                    return Err(invalid_float());
                }
                out.extend_from_slice(&narrow.to_le_bytes());
            }
            (Self::I64(v), FastFieldKind::F32) => {
                #[expect(
                    clippy::cast_precision_loss,
                    reason = "explicit schema-configured f32 fast field conversion from i64"
                )]
                let narrow = v as f32;
                out.extend_from_slice(&narrow.to_le_bytes());
            }
            (Self::U32(v), FastFieldKind::F32) => {
                #[expect(
                    clippy::cast_precision_loss,
                    reason = "explicit schema-configured f32 fast field conversion from u32"
                )]
                let narrow = v as f32;
                out.extend_from_slice(&narrow.to_le_bytes());
            }
            (Self::F32(_) | Self::F64(_), FastFieldKind::I64) => {
                out.extend_from_slice(&0_i64.to_le_bytes());
            }
            (Self::F32(_) | Self::F64(_), FastFieldKind::U32) => {
                out.extend_from_slice(&0_u32.to_le_bytes());
            }
        }
        Ok(())
    }
}

/// Source extraction strategy for a compiled [`BuildHierarchicalField`].
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum HierarchicalSource {
    /// Ordered source columns forming each hierarchy level (e.g., `["region", "prefecture", "category"]`).
    Columns(Vec<String>),
    /// Single source column containing a delimited path string (or array of path strings).
    Path {
        /// Source column name.
        column: String,
        /// Input delimiter used to split each path string into level segments.
        source_separator: String,
    },
}

/// Compiled hierarchical facet definition attached to [`BuildSchema`].
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct BuildHierarchicalField {
    /// Logical hierarchy name (e.g., `"categories"`, `"area"`).
    pub name: String,
    /// Source extraction strategy (`columns` or delimited `source` path).
    pub source: HierarchicalSource,
    /// Output hierarchy delimiter stored in facet values (default `" > "`).
    pub separator: String,
    /// Number of generated level facets (`<name>.lvl0` .. `<name>.lvl{depth - 1}`).
    pub depth: usize,
    /// Starting index inside [`BuildSchema::facet_fields`] for `<name>.lvl0`.
    pub facet_start_idx: usize,
    /// When `true`, also store `{ "lvl0": ..., "lvl1": ... }` under `<name>` in `StoredDocs`.
    pub store: bool,
}

impl BuildHierarchicalField {
    /// Expands ordered per-level column strings (e.g. `["関東", "東京都", "駅"]`) into
    /// cumulative Algolia-compatible [`FacetInput`] values for `lvl0..lvl{depth-1}`.
    ///
    /// Stops at the first missing or empty level so child levels never exist without a parent.
    #[must_use]
    pub fn expand_column_values(&self, level_values: &[Option<&str>]) -> Vec<FacetInput> {
        let mut out = vec![FacetInput::None; self.depth];
        let mut cumulative = String::new();
        for lvl in 0..self.depth {
            let raw = level_values
                .get(lvl)
                .and_then(|opt| *opt)
                .map_or("", str::trim);
            if raw.is_empty() {
                break;
            }
            if lvl > 0 {
                cumulative.push_str(&self.separator);
            }
            cumulative.push_str(raw);
            if let Some(slot) = out.get_mut(lvl) {
                *slot = FacetInput::Str(cumulative.clone());
            }
        }
        out
    }

    /// Expands one or more delimited path strings (e.g. `"Electronics / Phones / Smartphones"`)
    /// into cumulative [`FacetInput`] values across `lvl0..lvl{depth-1}`, deduplicated per level.
    #[must_use]
    pub fn expand_path_strings(&self, raw_paths: &[String], source_sep: &str) -> Vec<FacetInput> {
        let mut per_level: Vec<Vec<String>> = vec![Vec::new(); self.depth];
        let mut per_level_seen: Vec<BTreeSet<String>> = vec![BTreeSet::new(); self.depth];

        for raw in raw_paths {
            let mut cumulative = String::new();
            let mut lvl = 0_usize;
            for seg in raw.split(source_sep) {
                let trimmed = seg.trim();
                if trimmed.is_empty() {
                    continue;
                }
                if lvl >= self.depth {
                    break;
                }
                if lvl > 0 {
                    cumulative.push_str(&self.separator);
                }
                cumulative.push_str(trimmed);
                if let (Some(seen), Some(list)) =
                    (per_level_seen.get_mut(lvl), per_level.get_mut(lvl))
                    && seen.insert(cumulative.clone())
                {
                    list.push(cumulative.clone());
                }
                lvl = lvl.saturating_add(1);
            }
        }

        per_level
            .into_iter()
            .map(|mut list| match list.len() {
                0 => FacetInput::None,
                1 => list.pop().map_or(FacetInput::None, FacetInput::Str),
                _ => FacetInput::Strs(list),
            })
            .collect()
    }

    /// Builds an Algolia-style nested JSON object (`{ "lvl0": ..., "lvl1": ... }`) from expanded
    /// level inputs when [`Self::store`] is `true`. Returns `None` if all levels are empty.
    #[must_use]
    pub fn build_stored_object(&self, level_inputs: &[FacetInput]) -> Option<serde_json::Value> {
        let mut obj = serde_json::Map::new();
        for (lvl, input) in level_inputs.iter().enumerate().take(self.depth) {
            let key = format!("lvl{lvl}");
            match input {
                FacetInput::Str(s) => {
                    obj.insert(key, serde_json::Value::String(s.clone()));
                }
                FacetInput::Strs(list) if !list.is_empty() => {
                    obj.insert(
                        key,
                        serde_json::Value::Array(
                            list.iter()
                                .cloned()
                                .map(serde_json::Value::String)
                                .collect(),
                        ),
                    );
                }
                _ => {}
            }
        }
        if obj.is_empty() {
            None
        } else {
            Some(serde_json::Value::Object(obj))
        }
    }
}

/// Source extraction strategy for a compiled [`BuildGeoField`].
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum GeoSource {
    /// Single JSON object / string column (e.g., `"_geoloc"` with `{ "lat": ..., "lng": ... }`).
    Object(String),
    /// Separate latitude and longitude columns (e.g., `lat` and `lng`).
    Columns {
        /// Latitude column name.
        lat: String,
        /// Longitude column name.
        lng: String,
    },
}

/// Compiled geographic `_geoloc` field definition attached to [`BuildSchema`].
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct BuildGeoField {
    /// Source extraction strategy (`source` object column or `lat`/`lng` columns).
    pub source: GeoSource,
    /// When `true`, store synthesized `_geoloc: { "lat": ..., "lng": ... }` in `StoredDocs`.
    pub store: bool,
}

/// Validated build-time schema for compiling `.silt` v1 snapshots.
#[derive(Debug, Clone, PartialEq)]
#[expect(
    clippy::struct_excessive_bools,
    reason = "each flag maps one-to-one to an independent `schema.toml` switch"
)]
pub struct BuildSchema {
    /// Tokenizer preset identifier (e.g., `"ja_en_default"`).
    pub tokenizer_preset: String,
    /// BM25F `k1` parameter.
    pub bm25_k1: f64,
    /// BM25F `b` parameter.
    pub bm25_b: f64,
    /// Ordered text fields (`FieldId(0)..FieldId(n)`).
    pub text_fields: Vec<BuildTextField>,
    /// Ordered categorical facet fields backed by Roaring Bitmaps (explicit facets followed by
    /// generated hierarchical level facets `<name>.lvl0`, `<name>.lvl1`, ...).
    pub facet_fields: Vec<BuildFacetField>,
    /// Number of leading entries in [`Self::facet_fields`] declared explicitly in `[[fields.facet]]`.
    pub explicit_facet_count: usize,
    /// Compiled `[[fields.hierarchical]]` definitions that populate generated level facets.
    pub hierarchical_fields: Vec<BuildHierarchicalField>,
    /// Hierarchical facet metadata persisted into `.silt` [`IndexMetadata::hierarchical_facets`].
    pub hierarchical_facets: Vec<HierarchicalFacetMeta>,
    /// Ordered numeric Fast Fields stored as dense columns.
    pub fast_fields: Vec<BuildFastField>,
    /// Boost normalization mode per Fast Field (defaults to [`BoostNorm::Log1p`]).
    pub fast_field_norms: BTreeMap<String, BoostNorm>,
    /// Optional geographic coordinate configuration (`[fields.geo]`).
    pub geo_field: Option<BuildGeoField>,
    /// Synonyms of a term as in `schema.toml`. The build normalizes them.
    pub synonyms: BTreeMap<String, Vec<String>>,
    /// Default merchandising rules persisted into `.silt` metadata.
    pub rules: Vec<MerchandisingRule>,
    /// Field names stored in the optional `StoredDocs` section (`attributes_to_retrieve` / `highlight`).
    pub stored_fields: Vec<String>,
    /// Optional default attribute name used by `Query::distinct` (facet or Fast Field name).
    pub attribute_for_distinct: Option<String>,
    /// Optional `renderingContent` metadata persisted into `.silt` metadata.
    pub rendering_content: Option<RenderingContent>,
    /// Values for what queries leave out, persisted into `.silt` metadata.
    pub search_defaults: SearchDefaults,
    /// When `true`, emit optional positional postings (`SectionKind::Positions = 8`) for fast
    /// exact `"phrase"` search (`advancedSyntax`).
    pub store_positions: bool,
    /// 語の管理表を小さくできる場合に限り、短い固定幅で保存する。
    pub compact: bool,
    /// When `true`, emit the kana infix dictionary (`SectionKind::KanaInfix = 9`) so queries match
    /// inside kana compounds (`カップ` -> `マグカップ`). Vocabularies without kana compounds omit it.
    pub kana_infix: bool,
    /// When `true`, the same section also matches inside ASCII words (`book` -> `macbook`).
    pub ascii_infix: bool,
    /// When `true`, the same section also matches three or more kanji inside kanji compounds
    /// (`美術館` -> `国立美術館`).
    pub kanji_infix: bool,
    /// When `true`, write stored fields in LZ4 blocks (`SectionKind::CompressedStoredDocs = 10`)
    /// instead of the plain `SectionKind::StoredDocs = 7` that readers up to v0.7.1 need.
    pub compress_stored: bool,
}

impl BuildSchema {
    /// Returns the slice of explicitly declared `[[fields.facet]]` entries (excluding derived
    /// hierarchical level facets).
    #[must_use]
    pub fn explicit_facet_fields(&self) -> &[BuildFacetField] {
        self.facet_fields
            .get(..self.explicit_facet_count)
            .unwrap_or(&[])
    }

    /// Returns `true` when `name` is a synthesized stored object produced by a
    /// `[[fields.hierarchical]]` or `[fields.geo]` entry with `store = true`.
    #[must_use]
    pub fn is_synthesized_stored_field(&self, name: &str) -> bool {
        if self.geo_field.as_ref().is_some_and(|g| g.store) && name == "_geoloc" {
            return true;
        }
        self.hierarchical_fields
            .iter()
            .any(|hf| hf.store && hf.name == name)
    }

    /// Converts a parsed [`SchemaConfig`] into a validated [`BuildSchema`].
    ///
    /// # Errors
    /// Returns [`BuildError::InvalidSchema`] if fields exceed limits, contain duplicates,
    /// or specify invalid types/weights.
    pub fn from_config(config: &SchemaConfig) -> Result<Self> {
        if config.fields.text.is_empty() || config.fields.text.len() > 16 {
            return Err(BuildError::InvalidSchema(format!(
                "fields.text must have between 1 and 16 entries (got {})",
                config.fields.text.len()
            )));
        }

        let mut text_fields = Vec::with_capacity(config.fields.text.len());
        let mut seen_text = HashSet::with_capacity(config.fields.text.len());

        for (idx, tf) in config.fields.text.iter().enumerate() {
            let weight = f64::from(tf.weight);
            if !weight.is_finite() || weight < 0.0 {
                return Err(BuildError::InvalidSchema(format!(
                    "invalid weight for text field `{}`",
                    tf.name
                )));
            }
            if !seen_text.insert(tf.name.as_str()) {
                return Err(BuildError::InvalidSchema(format!(
                    "duplicate text field `{}`",
                    tf.name
                )));
            }
            let id_u16 = u16::try_from(idx).map_err(|_| {
                BuildError::InvalidSchema("text field index exceeds u16".to_owned())
            })?;
            text_fields.push(BuildTextField {
                id: FieldId(id_u16),
                name: tf.name.clone(),
                weight,
                ascii_substring: tf.ascii_substring,
            });
        }

        let mut facet_fields = Vec::with_capacity(config.fields.facet.len());
        let mut seen_facets: HashSet<String> = HashSet::with_capacity(config.fields.facet.len());
        for ff in &config.fields.facet {
            if !seen_facets.insert(ff.name.clone()) {
                return Err(BuildError::InvalidSchema(format!(
                    "duplicate facet field `{}`",
                    ff.name
                )));
            }
            let id_u16 = u16::try_from(facet_fields.len()).map_err(|_| {
                BuildError::InvalidSchema("facet field index exceeds u16".to_owned())
            })?;
            let kind = parse_facet_field_kind(&ff.kind, &ff.name)?;
            facet_fields.push(BuildFacetField {
                id: FieldId(id_u16),
                name: ff.name.clone(),
                kind,
            });
        }
        let explicit_facet_count = facet_fields.len();

        let (hierarchical_fields, hierarchical_facets) = compile_hierarchical_fields(
            &config.fields.hierarchical,
            explicit_facet_count,
            &mut facet_fields,
            &mut seen_facets,
        )?;

        let (fast_fields, fast_field_norms) = compile_fast_fields(&config.fields.fast)?;
        let geo_field = config
            .fields
            .geo
            .as_ref()
            .map(compile_geo_field)
            .transpose()?;

        config.ranking.validate()?;

        for rule in &config.rules {
            rule.validate()?;
        }

        let stored_fields = collect_stored_field_names(config);

        let schema = Self {
            tokenizer_preset: config.tokenizer.preset.clone(),
            bm25_k1: config.ranking.bm25_k1,
            bm25_b: config.ranking.bm25_b,
            text_fields,
            facet_fields,
            explicit_facet_count,
            hierarchical_fields,
            hierarchical_facets,
            fast_fields,
            fast_field_norms,
            geo_field,
            synonyms: config.synonyms.clone(),
            rules: config.rules.clone(),
            stored_fields,
            attribute_for_distinct: config.attribute_for_distinct.clone(),
            rendering_content: config.rendering_content.clone(),
            search_defaults: config.search.clone(),
            store_positions: config.store_positions,
            kana_infix: config.kana_infix,
            compact: config.compact,
            ascii_infix: config.ascii_infix,
            kanji_infix: config.kanji_infix,
            compress_stored: config.compress_stored,
        };
        check_names(config, &schema)?;
        Ok(schema)
    }

    /// Returns the default EC catalog build schema matching [`SyntheticItem`] and
    /// [`silt_engine::ReferenceSchema::default_ec_catalog`].
    #[must_use]
    pub fn default_ec_catalog() -> Self {
        let mut synonyms = BTreeMap::new();
        synonyms.insert(normalize_text("まぐかっぷ"), vec![normalize_text("かっぷ")]);
        synonyms.insert(
            normalize_text("ノートパソコン"),
            vec![normalize_text("ラップトップ"), normalize_text("macbook")],
        );

        let mut fast_field_norms = BTreeMap::new();
        fast_field_norms.insert("freshness".to_owned(), BoostNorm::Linear);

        Self {
            tokenizer_preset: "ja_en_default".to_owned(),
            bm25_k1: DEFAULT_BM25_K1,
            bm25_b: DEFAULT_BM25_B,
            text_fields: vec![
                BuildTextField {
                    id: FieldId(0),
                    name: "title".to_owned(),
                    weight: 3.0,
                    ascii_substring: false,
                },
                BuildTextField {
                    id: FieldId(1),
                    name: "brand_name".to_owned(),
                    weight: 2.0,
                    ascii_substring: false,
                },
                BuildTextField {
                    id: FieldId(2),
                    name: "description".to_owned(),
                    weight: 1.0,
                    ascii_substring: false,
                },
            ],
            facet_fields: vec![
                BuildFacetField {
                    id: FieldId(0),
                    name: "category_id".to_owned(),
                    kind: FacetFieldKind::Integer,
                },
                BuildFacetField {
                    id: FieldId(1),
                    name: "brand_id".to_owned(),
                    kind: FacetFieldKind::Integer,
                },
                BuildFacetField {
                    id: FieldId(2),
                    name: "color_id".to_owned(),
                    kind: FacetFieldKind::Integer,
                },
                BuildFacetField {
                    id: FieldId(3),
                    name: "condition_id".to_owned(),
                    kind: FacetFieldKind::Integer,
                },
            ],
            explicit_facet_count: 4,
            hierarchical_fields: Vec::new(),
            hierarchical_facets: Vec::new(),
            fast_fields: vec![
                BuildFastField {
                    name: "price_yen".to_owned(),
                    kind: FastFieldKind::I64,
                },
                BuildFastField {
                    name: "sales_30d".to_owned(),
                    kind: FastFieldKind::F32,
                },
                BuildFastField {
                    name: "freshness".to_owned(),
                    kind: FastFieldKind::F32,
                },
                BuildFastField {
                    name: "rating_x10".to_owned(),
                    kind: FastFieldKind::U32,
                },
            ],
            fast_field_norms,
            geo_field: None,
            synonyms,
            rules: Vec::new(),
            stored_fields: Vec::new(),
            attribute_for_distinct: None,
            rendering_content: None,
            search_defaults: SearchDefaults::default(),
            store_positions: false,
            kana_infix: true,
            compact: false,
            ascii_infix: true,
            kanji_infix: true,
            compress_stored: true,
        }
    }

    /// Returns [`Self::default_ec_catalog`] configured for standalone search & playground UIs:
    /// human-readable string facets (`category`, `brand`, `color`, `condition`) and stored
    /// display fields (`title`, `brand_name`, `category`, `color`, `condition`, `description`,
    /// `price_yen`) for `attributes_to_retrieve` and highlighting.
    #[must_use]
    pub fn default_ec_catalog_with_stored() -> Self {
        let mut schema = Self::default_ec_catalog();
        schema.facet_fields = vec![
            BuildFacetField {
                id: FieldId(0),
                name: "category".to_owned(),
                kind: FacetFieldKind::String,
            },
            BuildFacetField {
                id: FieldId(1),
                name: "brand".to_owned(),
                kind: FacetFieldKind::String,
            },
            BuildFacetField {
                id: FieldId(2),
                name: "color".to_owned(),
                kind: FacetFieldKind::String,
            },
            BuildFacetField {
                id: FieldId(3),
                name: "condition".to_owned(),
                kind: FacetFieldKind::String,
            },
        ];
        schema.stored_fields = vec![
            "title".to_owned(),
            "brand_name".to_owned(),
            "category".to_owned(),
            "color".to_owned(),
            "condition".to_owned(),
            "description".to_owned(),
            "price_yen".to_owned(),
        ];
        schema
    }
}

/// Input document fed into the offline `.silt` builder.
#[derive(Debug, Clone, PartialEq)]
pub struct BuildDocument {
    /// External primary key from the source system.
    pub external_id: i64,
    /// Raw text values aligned positionally with [`BuildSchema::text_fields`].
    pub text_fields: Vec<String>,
    /// Categorical facet value(s) aligned positionally with [`BuildSchema::facet_fields`].
    pub facet_values: Vec<FacetInput>,
    /// Numeric fast field values aligned positionally with [`BuildSchema::fast_fields`].
    pub fast_values: Vec<FastFieldValue>,
    /// Optional stored field key-value map persisted when [`BuildSchema::stored_fields`] is non-empty.
    pub stored_fields: BTreeMap<String, serde_json::Value>,
    /// Optional geographic coordinates (`_geoloc`) persisted in `__geo_lat` / `__geo_lng` columns.
    pub geo: Option<GeoPoint>,
}

impl BuildDocument {
    /// Converts a [`SyntheticItem`] into a [`BuildDocument`] matching
    /// [`BuildSchema::default_ec_catalog`].
    #[must_use]
    pub fn from_synthetic(item: &SyntheticItem) -> Self {
        Self {
            external_id: item.external_id,
            text_fields: vec![
                item.title.clone(),
                item.brand_name.clone(),
                item.description.clone(),
            ],
            facet_values: vec![
                FacetInput::Int(i64::from(item.category_id)),
                FacetInput::Int(i64::from(item.brand_id)),
                FacetInput::Int(i64::from(item.color_id)),
                FacetInput::Int(i64::from(item.condition_id)),
            ],
            fast_values: vec![
                FastFieldValue::I64(item.price_yen),
                FastFieldValue::F32(item.sales_30d),
                FastFieldValue::F32(item.freshness),
                FastFieldValue::U32(item.rating_x10),
            ],
            stored_fields: BTreeMap::new(),
            geo: None,
        }
    }

    /// Converts a [`SyntheticItem`] into a [`BuildDocument`] with human-readable string facets
    /// and stored display fields matching [`BuildSchema::default_ec_catalog_with_stored`].
    #[must_use]
    pub fn from_synthetic_with_stored(item: &SyntheticItem) -> Self {
        let mut doc = Self::from_synthetic(item);
        let category = item.category_label().to_owned();
        let color = item.color_label().to_owned();
        let condition = item.condition_label().to_owned();
        doc.facet_values = vec![
            FacetInput::Str(category.clone()),
            FacetInput::Str(item.brand_name.clone()),
            FacetInput::Str(color.clone()),
            FacetInput::Str(condition.clone()),
        ];
        doc.stored_fields.insert(
            "title".to_owned(),
            serde_json::Value::String(item.title.clone()),
        );
        doc.stored_fields.insert(
            "brand_name".to_owned(),
            serde_json::Value::String(item.brand_name.clone()),
        );
        doc.stored_fields
            .insert("category".to_owned(), serde_json::Value::String(category));
        doc.stored_fields
            .insert("color".to_owned(), serde_json::Value::String(color));
        doc.stored_fields
            .insert("condition".to_owned(), serde_json::Value::String(condition));
        doc.stored_fields.insert(
            "description".to_owned(),
            serde_json::Value::String(item.description.clone()),
        );
        doc.stored_fields.insert(
            "price_yen".to_owned(),
            serde_json::Value::from(item.price_yen),
        );
        doc
    }
}

/// Summary statistics returned after compiling a `.silt` snapshot.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub struct BuildStats {
    /// Total indexed documents.
    pub doc_count: u32,
    /// Total unique normalized vocabulary terms.
    pub term_count: u32,
    /// Total written `.silt` file size in bytes.
    pub file_bytes: u64,
}

/// Compact flat-vector inverted posting accumulator for a single vocabulary term.
#[derive(Default)]
struct TermPostingsAcc {
    doc_ids: Vec<DocId>,
    field_masks: Vec<u16>,
    field_tfs: Vec<u32>,
    /// Optional per-`(doc_id, field_id)` positions populated only when `store_positions` is `true`.
    positions: TermPositions,
}

/// Posting of one term and optional positions per field produced for a single document.
#[derive(Default)]
struct TokenizedTermPosting {
    mask: u16,
    tfs: Vec<u32>,
    /// For each field in `mask` the number of positions followed by the positions.
    positions: Vec<u32>,
    /// Where the last field starts in `positions`.
    last_field: usize,
}

/// Per-document tokenized result for one parallel batch (raw strings already dropped).
struct TokenizedBatchDoc {
    field_lengths: Vec<u32>,
    term_postings: Vec<(String, TokenizedTermPosting)>,
}

/// Streaming index accumulator holding compact columnar arrays, Roaring bitmaps, and flat postings.
struct BuildAccumulator {
    doc_count: u32,
    external_ids: Vec<i64>,
    field_lengths: Vec<Vec<u32>>,
    field_len_totals: Vec<u64>,
    facet_bitmaps: BTreeMap<FieldId, BTreeMap<i64, RoaringBitmap>>,
    string_facet_bitmaps: BTreeMap<FieldId, BTreeMap<String, RoaringBitmap>>,
    fast_buffers: Vec<Vec<u8>>,
    has_geo: bool,
    geo_lats: Vec<f64>,
    geo_lngs: Vec<f64>,
    stored: StoredJson,
    inverted: HashMap<String, TermPostingsAcc>,
}

impl BuildAccumulator {
    fn new(schema: &BuildSchema) -> Self {
        let field_count = schema.text_fields.len();
        let mut facet_bitmaps = BTreeMap::new();
        let mut string_facet_bitmaps = BTreeMap::new();
        for ff in &schema.facet_fields {
            facet_bitmaps.insert(ff.id, BTreeMap::new());
            if ff.kind.is_string() {
                string_facet_bitmaps.insert(ff.id, BTreeMap::new());
            }
        }
        let fast_buffers = vec![Vec::new(); schema.fast_fields.len()];
        Self {
            doc_count: 0,
            external_ids: Vec::new(),
            field_lengths: vec![Vec::new(); field_count],
            field_len_totals: vec![0_u64; field_count],
            facet_bitmaps,
            string_facet_bitmaps,
            fast_buffers,
            has_geo: schema.geo_field.is_some(),
            geo_lats: Vec::new(),
            geo_lngs: Vec::new(),
            stored: StoredJson::default(),
            inverted: HashMap::new(),
        }
    }

    fn ingest_batch(&mut self, schema: &BuildSchema, batch: &[BuildDocument]) -> Result<()> {
        let field_count = schema.text_fields.len();
        let store_positions = schema.store_positions;
        let tokenized: Vec<TokenizedBatchDoc> = batch
            .par_iter()
            .map(|doc| tokenize_doc(doc, field_count, store_positions))
            .collect();

        for (doc, tdoc) in batch.iter().zip(tokenized) {
            let doc_id_u32 = self.doc_count;
            self.doc_count = self.doc_count.checked_add(1).ok_or_else(|| {
                BuildError::InvalidSchema("document count exceeds u32::MAX".to_owned())
            })?;
            let doc_id = DocId(doc_id_u32);

            self.external_ids.push(doc.external_id);

            for (field_idx, &len) in tdoc.field_lengths.iter().enumerate() {
                if let Some(col) = self.field_lengths.get_mut(field_idx) {
                    col.push(len);
                }
                if let Some(tot) = self.field_len_totals.get_mut(field_idx) {
                    *tot = tot.saturating_add(u64::from(len));
                }
            }

            for (idx, ff) in schema.facet_fields.iter().enumerate() {
                let Some(input) = doc.facet_values.get(idx) else {
                    continue;
                };
                match input {
                    FacetInput::None => {}
                    FacetInput::Int(val) => {
                        if let Some(val_map) = self.facet_bitmaps.get_mut(&ff.id) {
                            let _ = val_map.entry(*val).or_default().insert(doc_id_u32);
                        }
                    }
                    FacetInput::Ints(vals) => {
                        if let Some(val_map) = self.facet_bitmaps.get_mut(&ff.id) {
                            for &val in vals {
                                let _ = val_map.entry(val).or_default().insert(doc_id_u32);
                            }
                        }
                    }
                    FacetInput::Str(label) => {
                        let trimmed = label.trim();
                        if !trimmed.is_empty()
                            && let Some(str_map) = self.string_facet_bitmaps.get_mut(&ff.id)
                        {
                            let _ = str_map
                                .entry(trimmed.to_owned())
                                .or_default()
                                .insert(doc_id_u32);
                        }
                    }
                    FacetInput::Strs(labels) => {
                        if let Some(str_map) = self.string_facet_bitmaps.get_mut(&ff.id) {
                            for label in labels {
                                let trimmed = label.trim();
                                if !trimmed.is_empty() {
                                    let _ = str_map
                                        .entry(trimmed.to_owned())
                                        .or_default()
                                        .insert(doc_id_u32);
                                }
                            }
                        }
                    }
                }
            }

            for (idx, col_spec) in schema.fast_fields.iter().enumerate() {
                if let Some(buf) = self.fast_buffers.get_mut(idx) {
                    let val = doc
                        .fast_values
                        .get(idx)
                        .copied()
                        .unwrap_or(FastFieldValue::I64(0));
                    val.encode_as(col_spec, doc.external_id, buf)?;
                }
            }

            self.ingest_doc_geo(doc_id_u32, doc.geo);

            if !schema.stored_fields.is_empty() {
                self.stored.push(&doc.stored_fields)?;
            }

            self.ingest_term_postings(doc_id, tdoc.term_postings)?;
        }

        Ok(())
    }

    fn ingest_term_postings(
        &mut self,
        doc_id: DocId,
        term_postings: Vec<(String, TokenizedTermPosting)>,
    ) -> Result<()> {
        for (term, posting) in term_postings {
            let acc = self.inverted.entry(term).or_default();
            acc.doc_ids.push(doc_id);
            acc.field_masks.push(posting.mask);
            acc.field_tfs.extend_from_slice(&posting.tfs);
            let mut rest = posting.positions.as_slice();
            for field_idx in (0..16_u16).filter(|idx| posting.mask >> idx & 1 == 1) {
                let Some((positions, next)) = rest.split_first().and_then(|(&count, tail)| {
                    tail.split_at_checked(usize::try_from(count).unwrap_or(usize::MAX))
                }) else {
                    break;
                };
                acc.positions.push(doc_id, FieldId(field_idx), positions)?;
                rest = next;
            }
        }
        Ok(())
    }

    fn ingest_doc_geo(&mut self, doc_id_u32: u32, geo: Option<GeoPoint>) {
        let valid_geo = geo.filter(|pt| pt.is_valid());
        if valid_geo.is_some() && !self.has_geo {
            self.has_geo = true;
            let prior = usize::try_from(doc_id_u32).unwrap_or(0);
            self.geo_lats.resize(prior, f64::NAN);
            self.geo_lngs.resize(prior, f64::NAN);
        }
        if self.has_geo {
            if let Some(pt) = valid_geo {
                self.geo_lats.push(pt.lat);
                self.geo_lngs.push(pt.lng);
            } else {
                self.geo_lats.push(f64::NAN);
                self.geo_lngs.push(f64::NAN);
            }
        }
    }
}

/// Compiles a slice of [`BuildDocument`]s into an in-memory `.silt` v1 binary image.
///
/// # Errors
/// Returns [`BuildError`] if schema/document invariants fail or encoding fails.
pub fn build_to_bytes(
    schema: &BuildSchema,
    documents: &[BuildDocument],
) -> Result<(Vec<u8>, BuildStats)> {
    build_iter_to_bytes(schema, documents.iter().cloned())
}

/// Compiles a streaming iterator of [`BuildDocument`]s into an in-memory `.silt` v1 binary image,
/// tokenizing in bounded parallel batches so 1M+ catalogs stay fast and memory-efficient.
///
/// # Errors
/// Returns [`BuildError`] if schema/document invariants fail or encoding fails.
pub fn build_iter_to_bytes(
    schema: &BuildSchema,
    documents: impl IntoIterator<Item = BuildDocument>,
) -> Result<(Vec<u8>, BuildStats)> {
    compile_documents(schema, documents.into_iter().map(Ok))
}

// DocId 順の列を先に確定し、重複検査には使い終えた入力バッファを再利用する。
fn encode_external_ids(ids: &mut [i64]) -> Result<(Vec<u8>, bool)> {
    let mut bytes = Vec::with_capacity(size_of_val(ids));
    for id in ids.iter() {
        bytes.extend_from_slice(&id.to_le_bytes());
    }
    if ids.windows(2).all(|pair| pair.first() < pair.get(1)) {
        return Ok((bytes, true));
    }
    let encoded = bytes.as_chunks::<8>().0;
    if let Some(id) = duplicate_external_id(ids, encoded)? {
        let mut rows = encoded.iter().enumerate().filter_map(|(row, &value)| {
            (i64::from_le_bytes(value) == id).then_some(row.saturating_add(1))
        });
        let message = match (rows.next(), rows.next()) {
            (Some(first), Some(second)) => {
                format!("duplicate external ID {id} in documents {first} and {second}")
            }
            _ => format!("duplicate external ID {id}"),
        };
        return Err(BuildError::InvalidSchema(message));
    }
    Ok((bytes, false))
}

fn duplicate_external_id(ids: &mut [i64], encoded: &[[u8; 8]]) -> Result<Option<i64>> {
    // 連番に近い ID は範囲内の各値を 1 ビットで管理する。範囲の広い ID でも
    // 入力バッファより大きな領域を確保しない。
    let min = ids.iter().copied().min().unwrap_or_default();
    let max = ids.iter().copied().max().unwrap_or_default();
    if let Ok(last) = usize::try_from(max.abs_diff(min) / 64)
        && let Some(bits) = ids.get_mut(..=last)
    {
        bits.fill(0);
        for &bytes in encoded {
            let id = i64::from_le_bytes(bytes);
            let offset = id.abs_diff(min);
            let word = usize::try_from(offset / 64)
                .ok()
                .and_then(|i| bits.get_mut(i))
                .ok_or_else(|| {
                    BuildError::InvalidSchema("external ID outside observed range".to_owned())
                })?;
            let bit = 1_i64 << (offset % 64);
            if *word & bit != 0 {
                return Ok(Some(id));
            }
            *word |= bit;
        }
        return Ok(None);
    }
    ids.sort_unstable();
    Ok(ids
        .windows(2)
        .find(|pair| pair.first() == pair.get(1))
        .and_then(|pair| pair.first().copied()))
}

/// Compiles documents while they are read from their source, which never holds more than one batch of
/// them in memory. Stops at the first document that cannot be read.
pub(crate) fn compile_documents(
    schema: &BuildSchema,
    documents: impl IntoIterator<Item = Result<BuildDocument>>,
) -> Result<(Vec<u8>, BuildStats)> {
    if schema.text_fields.is_empty() || schema.text_fields.len() > 16 {
        return Err(BuildError::InvalidSchema(
            "BuildSchema must define 1..=16 text fields".to_owned(),
        ));
    }

    let mut acc = BuildAccumulator::new(schema);
    let mut batch = Vec::with_capacity(TOKENIZE_BATCH_SIZE);

    for doc in documents {
        batch.push(doc?);
        if batch.len() >= TOKENIZE_BATCH_SIZE {
            acc.ingest_batch(schema, &batch)?;
            batch.clear();
        }
    }
    if !batch.is_empty() {
        acc.ingest_batch(schema, &batch)?;
    }
    drop(batch);

    let (external_ids, external_ids_sorted) =
        encode_external_ids(&mut std::mem::take(&mut acc.external_ids))?;
    let doc_count = acc.doc_count;
    let text_field_metas = build_text_field_metas(schema, &acc.field_len_totals, doc_count);

    let facet_field_metas: Vec<FacetFieldMeta> = schema
        .facet_fields
        .iter()
        .map(|ff| FacetFieldMeta {
            id: ff.id,
            name: ff.name.clone(),
        })
        .collect();

    let facet_dictionaries = finalize_string_facets(schema, &mut acc)?;
    let facets_bytes = encode_facet_store(&acc.facet_bitmaps)?;
    // 未圧縮の保存データを解放してから残りの高速列を連結し、ピークメモリを抑える。
    let stored_docs = (!schema.stored_fields.is_empty())
        .then(|| std::mem::take(&mut acc.stored).encode(schema.compress_stored))
        .transpose()?;
    let (fast_fields_bytes, fast_field_metas) = encode_fast_fields(schema, &acc, external_ids)?;

    let term_count = u32::try_from(acc.inverted.len())
        .map_err(|_| BuildError::InvalidSchema("vocabulary exceeds u32::MAX".to_owned()))?;
    let vocab = encode_vocab_and_postings_parallel(
        schema,
        &text_field_metas,
        &acc.field_lengths,
        acc.inverted,
        doc_count,
    )?;

    let normalized_synonyms = normalize_synonym_map(&schema.synonyms);
    for rule in &schema.rules {
        rule.validate()?;
    }

    let metadata = IndexMetadata {
        tokenizer_preset: schema.tokenizer_preset.clone(),
        bm25_k1: schema.bm25_k1,
        bm25_b: schema.bm25_b,
        text_fields: text_field_metas,
        facet_fields: facet_field_metas,
        facet_dictionaries,
        hierarchical_facets: schema.hierarchical_facets.clone(),
        fast_fields: fast_field_metas,
        external_ids_sorted,
        fast_field_norms: schema.fast_field_norms.clone(),
        synonyms: normalized_synonyms,
        rules: schema.rules.clone(),
        stored_fields: schema.stored_fields.clone(),
        attribute_for_distinct: schema.attribute_for_distinct.clone(),
        rendering_content: schema.rendering_content.clone(),
        // Kana is implied, so indexes with only kana suffixes keep the metadata of older versions.
        infix_scripts: vocab
            .infix
            .as_ref()
            .map(|(scripts, _)| *scripts)
            .filter(|scripts| *scripts != InfixScripts::KANA),
        search_defaults: schema.search_defaults.to_metadata()?,
    };
    let metadata_bytes = serde_json::to_vec(&metadata)?;
    let schema_hash = compute_schema_hash(&metadata_bytes);

    let mut sections = vec![
        (SectionKind::Metadata, metadata_bytes),
        (SectionKind::Vocabulary, vocab.dictionary),
        vocab.term_table,
        (SectionKind::Postings, vocab.postings),
        (SectionKind::RoaringFacets, facets_bytes),
        (SectionKind::FastFields, fast_fields_bytes),
    ];
    sections.extend(stored_docs);
    sections.extend(vocab.positions.map(|data| (SectionKind::Positions, data)));
    sections.extend(vocab.infix.map(|(_, data)| (SectionKind::KanaInfix, data)));
    sections.extend(
        vocab
            .ascii_substring
            .map(|data| (SectionKind::AsciiSubstring, data)),
    );
    let buf = assemble_file_image(doc_count, term_count, schema_hash, sections)?;

    let file_bytes = u64::try_from(buf.len()).unwrap_or(u64::MAX);
    Ok((
        buf,
        BuildStats {
            doc_count,
            term_count,
            file_bytes,
        },
    ))
}

/// Compiles `documents` and writes the resulting `.silt` file atomically to `out_path`.
///
/// # Errors
/// Returns [`BuildError`] if compilation or filesystem I/O fails.
pub fn build_to_file(
    schema: &BuildSchema,
    documents: &[BuildDocument],
    out_path: impl AsRef<Path>,
) -> Result<BuildStats> {
    build_iter_to_file(schema, documents.iter().cloned(), out_path)
}

/// Compiles a streaming iterator of [`BuildDocument`]s and writes the `.silt` file atomically.
///
/// # Errors
/// Returns [`BuildError`] if compilation or filesystem I/O fails.
pub fn build_iter_to_file(
    schema: &BuildSchema,
    documents: impl IntoIterator<Item = BuildDocument>,
    out_path: impl AsRef<Path>,
) -> Result<BuildStats> {
    let (bytes, stats) = build_iter_to_bytes(schema, documents)?;
    write_file_atomically(out_path.as_ref(), &bytes)?;
    Ok(stats)
}

/// Compiles `documents` and encrypts the `.silt` payload into a `SILTENC\0` v1 STREAM envelope.
///
/// # Errors
/// Returns [`BuildError`] if compilation or AEAD encryption fails.
pub fn build_to_bytes_encrypted(
    schema: &BuildSchema,
    documents: &[BuildDocument],
    key: &SiltKey,
) -> Result<(Vec<u8>, BuildStats)> {
    build_iter_to_bytes_encrypted(schema, documents.iter().cloned(), key)
}

/// Compiles a streaming iterator of [`BuildDocument`]s and encrypts the resulting `.silt` bytes.
///
/// # Errors
/// Returns [`BuildError`] if compilation or AEAD encryption fails.
pub fn build_iter_to_bytes_encrypted(
    schema: &BuildSchema,
    documents: impl IntoIterator<Item = BuildDocument>,
    key: &SiltKey,
) -> Result<(Vec<u8>, BuildStats)> {
    let (plain, mut stats) = build_iter_to_bytes(schema, documents)?;
    let encrypted = encrypt_silt_bytes(&plain, key)?;
    stats.file_bytes = u64::try_from(encrypted.len()).unwrap_or(u64::MAX);
    Ok((encrypted, stats))
}

/// Compiles `documents`, encrypts them in memory, and writes the `SILTENC\0` file atomically
/// (plaintext never touches disk).
///
/// # Errors
/// Returns [`BuildError`] if compilation, encryption, or filesystem I/O fails.
pub fn build_to_file_encrypted(
    schema: &BuildSchema,
    documents: &[BuildDocument],
    key: &SiltKey,
    out_path: impl AsRef<Path>,
) -> Result<BuildStats> {
    build_iter_to_file_encrypted(schema, documents.iter().cloned(), key, out_path)
}

/// Compiles a streaming iterator of [`BuildDocument`]s, encrypts in memory, and writes atomically.
///
/// # Errors
/// Returns [`BuildError`] if compilation, encryption, or filesystem I/O fails.
pub fn build_iter_to_file_encrypted(
    schema: &BuildSchema,
    documents: impl IntoIterator<Item = BuildDocument>,
    key: &SiltKey,
    out_path: impl AsRef<Path>,
) -> Result<BuildStats> {
    let (encrypted, stats) = build_iter_to_bytes_encrypted(schema, documents, key)?;
    write_file_atomically(out_path.as_ref(), &encrypted)?;
    Ok(stats)
}

/// Encrypts an existing plaintext `.silt` file at `path` into a `SILTENC\0` envelope atomically.
///
/// # Errors
/// Returns [`BuildError`] if reading, encryption, or atomic replacement fails.
pub fn encrypt_silt_file_atomically(path: impl AsRef<Path>, key: &SiltKey) -> Result<u64> {
    let target = path.as_ref();
    let plain = fs::read(target)?;
    let encrypted = encrypt_silt_bytes(&plain, key)?;
    let len = u64::try_from(encrypted.len()).unwrap_or(u64::MAX);
    write_file_atomically(target, &encrypted)?;
    Ok(len)
}

/// Returns the default sidecar key path (`<index_path>.key`) for an encrypted `.silt` file.
#[must_use]
pub fn default_key_path_for(index_path: &Path) -> PathBuf {
    let mut os = index_path.as_os_str().to_os_string();
    os.push(".key");
    PathBuf::from(os)
}

/// Writes a 64-character hex symmetric key file with owner-only (`0600`) permissions on Unix.
///
/// On Windows, the key file inherits the parent directory's NTFS ACL (for private keys, store
/// inside a user-only directory such as `%USERPROFILE%` or restrict access with `icacls`).
///
/// # Errors
/// Returns [`BuildError`] if `key` is not a raw 32-byte key or filesystem I/O fails.
pub fn write_key_file_restricted(path: impl AsRef<Path>, key: &SiltKey) -> Result<()> {
    let hex = key.to_hex().ok_or_else(missing_raw_key)?;
    let file = open_key_file(
        path.as_ref(),
        OpenOptions::new().create(true).truncate(true),
    )?;
    write_key_contents(file, &hex)
}

fn missing_raw_key() -> BuildError {
    BuildError::InvalidSchema("cannot write key file for passphrase-based SiltKey".to_owned())
}

fn open_key_file(dest: &Path, opts: &mut OpenOptions) -> std::io::Result<File> {
    if let Some(parent) = dest.parent()
        && !parent.as_os_str().is_empty()
    {
        fs::create_dir_all(parent)?;
    }
    #[cfg(unix)]
    {
        use std::os::unix::fs::OpenOptionsExt;
        opts.mode(0o600);
    }
    opts.write(true).open(dest)
}

fn write_key_contents(mut file: File, hex: &str) -> Result<()> {
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        file.set_permissions(fs::Permissions::from_mode(0o600))?;
    }
    file.write_all(hex.as_bytes())?;
    file.write_all(b"\n")?;
    file.sync_all()?;
    Ok(())
}

fn build_text_field_metas(
    schema: &BuildSchema,
    field_len_totals: &[u64],
    doc_count: u32,
) -> Vec<TextFieldMeta> {
    let doc_count_f64 = f64::from(doc_count).max(1.0);
    schema
        .text_fields
        .iter()
        .enumerate()
        .map(|(idx, tf)| {
            let total = field_len_totals.get(idx).copied().unwrap_or(0);
            TextFieldMeta {
                id: tf.id,
                name: tf.name.clone(),
                weight: tf.weight,
                avg_length: u64_to_f64(total) / doc_count_f64,
                ascii_substring: tf.ascii_substring,
            }
        })
        .collect()
}

fn compile_hierarchical_fields(
    configs: &[crate::HierarchicalFieldConfig],
    explicit_facet_count: usize,
    facet_fields: &mut Vec<BuildFacetField>,
    seen_facets: &mut HashSet<String>,
) -> Result<(Vec<BuildHierarchicalField>, Vec<HierarchicalFacetMeta>)> {
    let mut hierarchical_fields = Vec::with_capacity(configs.len());
    let mut hierarchical_facets = Vec::with_capacity(configs.len());
    let mut seen_hier_names: HashSet<String> = HashSet::with_capacity(configs.len());

    for hc in configs {
        let name = hc.name.trim();
        if name.is_empty() {
            return Err(BuildError::InvalidSchema(
                "fields.hierarchical.name must not be empty".to_owned(),
            ));
        }
        if !seen_hier_names.insert(name.to_owned()) {
            return Err(BuildError::InvalidSchema(format!(
                "duplicate hierarchical field `{name}`"
            )));
        }
        if hc.separator.is_empty() {
            return Err(BuildError::InvalidSchema(format!(
                "hierarchical field `{name}` separator must not be empty"
            )));
        }
        let (source, depth) = parse_hierarchical_source(name, hc)?;
        let facet_start_idx = facet_fields.len();
        let mut attributes = Vec::with_capacity(depth);
        for lvl in 0..depth {
            let attr = format!("{name}.lvl{lvl}");
            if !seen_facets.insert(attr.clone()) {
                return Err(BuildError::InvalidSchema(format!(
                    "hierarchical field `{name}` generated facet `{attr}` collides with an existing facet field"
                )));
            }
            let id_u16 = u16::try_from(facet_fields.len()).map_err(|_| {
                BuildError::InvalidSchema("facet field index exceeds u16".to_owned())
            })?;
            facet_fields.push(BuildFacetField {
                id: FieldId(id_u16),
                name: attr.clone(),
                kind: FacetFieldKind::StringArray,
            });
            attributes.push(attr);
        }

        hierarchical_fields.push(BuildHierarchicalField {
            name: name.to_owned(),
            source,
            separator: hc.separator.clone(),
            depth,
            facet_start_idx,
            store: hc.store,
        });
        hierarchical_facets.push(HierarchicalFacetMeta {
            name: name.to_owned(),
            attributes,
            separator: hc.separator.clone(),
        });
    }

    for detected in detect_explicit_hierarchical_facets(
        facet_fields.get(..explicit_facet_count).unwrap_or(&[]),
        &seen_hier_names,
    ) {
        hierarchical_facets.push(detected);
    }

    Ok((hierarchical_fields, hierarchical_facets))
}

fn parse_hierarchical_source(
    name: &str,
    hc: &crate::HierarchicalFieldConfig,
) -> Result<(HierarchicalSource, usize)> {
    let has_cols = !hc.columns.is_empty();
    let src_col = hc
        .source
        .as_deref()
        .map(str::trim)
        .filter(|s| !s.is_empty());
    if has_cols == src_col.is_some() {
        return Err(BuildError::InvalidSchema(format!(
            "hierarchical field `{name}` must specify exactly one of `columns` or `source`"
        )));
    }
    if has_cols {
        let mut cols = Vec::with_capacity(hc.columns.len());
        for c in &hc.columns {
            let trimmed = c.trim();
            if trimmed.is_empty() {
                return Err(BuildError::InvalidSchema(format!(
                    "hierarchical field `{name}` contains an empty column name"
                )));
            }
            cols.push(trimmed.to_owned());
        }
        let depth = match hc.max_depth {
            Some(0) => {
                return Err(BuildError::InvalidSchema(format!(
                    "hierarchical field `{name}` max_depth must be >= 1"
                )));
            }
            Some(max_d) => max_d.min(cols.len()),
            None => cols.len(),
        };
        if depth == 0 || depth > 16 {
            return Err(BuildError::InvalidSchema(format!(
                "hierarchical field `{name}` depth must be in 1..=16 (got {depth})"
            )));
        }
        cols.truncate(depth);
        return Ok((HierarchicalSource::Columns(cols), depth));
    }

    let column = src_col.unwrap_or("").to_owned();
    let source_separator = match &hc.source_separator {
        Some(sep) if sep.is_empty() => {
            return Err(BuildError::InvalidSchema(format!(
                "hierarchical field `{name}` source_separator must not be empty"
            )));
        }
        Some(sep) => sep.clone(),
        None => hc.separator.clone(),
    };
    let depth = hc.max_depth.unwrap_or(4);
    if depth == 0 || depth > 16 {
        return Err(BuildError::InvalidSchema(format!(
            "hierarchical field `{name}` max_depth must be in 1..=16 (got {depth})"
        )));
    }
    Ok((
        HierarchicalSource::Path {
            column,
            source_separator,
        },
        depth,
    ))
}

fn collect_stored_field_names(config: &SchemaConfig) -> Vec<String> {
    let mut stored_fields = Vec::new();
    let mut seen_stored = HashSet::new();
    for tf in &config.fields.text {
        if tf.store && seen_stored.insert(tf.name.as_str()) {
            stored_fields.push(tf.name.clone());
        }
    }
    for name in &config.fields.stored {
        if seen_stored.insert(name.as_str()) {
            stored_fields.push(name.clone());
        }
    }
    for hc in &config.fields.hierarchical {
        let name = hc.name.trim();
        if hc.store && !name.is_empty() && seen_stored.insert(name) {
            stored_fields.push(name.to_owned());
        }
    }
    if config.fields.geo.as_ref().is_some_and(|g| g.store) && seen_stored.insert("_geoloc") {
        stored_fields.push("_geoloc".to_owned());
    }
    stored_fields
}

fn compile_fast_fields(
    configs: &[crate::TypedFieldConfig],
) -> Result<(Vec<BuildFastField>, BTreeMap<String, BoostNorm>)> {
    let mut fast_fields = Vec::with_capacity(configs.len());
    let mut fast_field_norms = BTreeMap::new();
    let mut seen_fast = HashSet::with_capacity(configs.len());
    for col in configs {
        if !seen_fast.insert(col.name.as_str()) {
            return Err(BuildError::InvalidSchema(format!(
                "duplicate fast field `{}`",
                col.name
            )));
        }
        let kind = parse_fast_field_kind(&col.kind, &col.name)?;
        if let Some(norm) = col.boost_norm {
            fast_field_norms.insert(col.name.clone(), norm);
        }
        fast_fields.push(BuildFastField {
            name: col.name.clone(),
            kind,
        });
    }
    Ok((fast_fields, fast_field_norms))
}

fn compile_geo_field(cfg: &crate::GeoFieldConfig) -> Result<BuildGeoField> {
    let lat_col = cfg.lat.as_deref().map(str::trim).filter(|s| !s.is_empty());
    let lng_col = cfg.lng.as_deref().map(str::trim).filter(|s| !s.is_empty());
    let src_col = cfg
        .source
        .as_deref()
        .map(str::trim)
        .filter(|s| !s.is_empty());

    match (lat_col, lng_col, src_col) {
        (Some(lat), Some(lng), None) => Ok(BuildGeoField {
            source: GeoSource::Columns {
                lat: lat.to_owned(),
                lng: lng.to_owned(),
            },
            store: cfg.store,
        }),
        (Some(_), None, _) | (None, Some(_), _) => Err(BuildError::InvalidSchema(
            "fields.geo requires both `lat` and `lng` when specifying separate columns".to_owned(),
        )),
        (Some(_), Some(_), Some(_)) => Err(BuildError::InvalidSchema(
            "fields.geo cannot specify both `source` and `lat`/`lng`".to_owned(),
        )),
        (None, None, Some(src)) => Ok(BuildGeoField {
            source: GeoSource::Object(src.to_owned()),
            store: cfg.store,
        }),
        (None, None, None) => Ok(BuildGeoField {
            source: GeoSource::Object("_geoloc".to_owned()),
            store: cfg.store,
        }),
    }
}

/// Detects contiguous Algolia-style `<prefix>.lvl0`, `<prefix>.lvl1`, ... string facet chains
/// (depth >= 2) declared directly in `[[fields.facet]]`.
fn detect_explicit_hierarchical_facets(
    explicit_facets: &[BuildFacetField],
    already_defined: &HashSet<String>,
) -> Vec<HierarchicalFacetMeta> {
    let mut grouped: BTreeMap<String, BTreeMap<usize, String>> = BTreeMap::new();
    for ff in explicit_facets {
        if !ff.kind.is_string() {
            continue;
        }
        let Some((prefix, suffix)) = ff.name.rsplit_once(".lvl") else {
            continue;
        };
        if prefix.trim().is_empty() || already_defined.contains(prefix) {
            continue;
        }
        let Ok(level) = suffix.parse::<usize>() else {
            continue;
        };
        grouped
            .entry(prefix.to_owned())
            .or_default()
            .insert(level, ff.name.clone());
    }

    let mut out = Vec::new();
    for (name, levels) in grouped {
        let mut attrs = Vec::new();
        for lvl in 0..16 {
            let Some(attr) = levels.get(&lvl) else {
                break;
            };
            attrs.push(attr.clone());
        }
        if attrs.len() >= 2 {
            out.push(HierarchicalFacetMeta {
                name,
                attributes: attrs,
                separator: DEFAULT_HIERARCHICAL_SEPARATOR.to_owned(),
            });
        }
    }
    out
}

/// Brings synonyms into the form in which a search compares them: normalized words with single spaces.
///
/// Terms that a search cannot tell apart share their synonyms.
fn normalize_synonym_map(
    synonyms: &BTreeMap<String, Vec<String>>,
) -> BTreeMap<String, Vec<String>> {
    let mut out: BTreeMap<String, Vec<String>> = BTreeMap::new();
    for (term, list) in synonyms {
        let term = tokenize_query(term).join(" ");
        let list = list.iter().map(|synonym| tokenize_query(synonym).join(" "));
        let mut list = list.filter(|synonym| !synonym.is_empty()).peekable();
        if term.is_empty() || list.peek().is_none() {
            continue;
        }
        let known = out.entry(term).or_default();
        for synonym in list {
            if !known.contains(&synonym) {
                known.push(synonym);
            }
        }
    }
    out
}

pub(crate) fn parse_facet_field_kind(raw: &str, name: &str) -> Result<FacetFieldKind> {
    match raw.trim().to_ascii_lowercase().as_str() {
        "u32" | "i64" | "int" | "integer" => Ok(FacetFieldKind::Integer),
        "u32[]" | "i64[]" | "int[]" | "integer[]" => Ok(FacetFieldKind::IntegerArray),
        "string" | "str" | "text" => Ok(FacetFieldKind::String),
        "string[]" | "str[]" | "tags" => Ok(FacetFieldKind::StringArray),
        other => Err(BuildError::InvalidSchema(format!(
            "unsupported facet field type `{other}` for `{name}` (expected u32, i64, u32[], i64[], string, or string[])"
        ))),
    }
}

fn finalize_string_facets(
    schema: &BuildSchema,
    acc: &mut BuildAccumulator,
) -> Result<BTreeMap<String, Vec<String>>> {
    let mut dictionaries = BTreeMap::new();
    for ff in &schema.facet_fields {
        if !ff.kind.is_string() {
            continue;
        }
        let Some(str_map) = acc.string_facet_bitmaps.remove(&ff.id) else {
            continue;
        };
        let mut dict = Vec::with_capacity(str_map.len());
        let val_map = acc.facet_bitmaps.entry(ff.id).or_default();
        for (idx, (label, bm)) in str_map.into_iter().enumerate() {
            let id_i64 = i64::try_from(idx).map_err(|_| {
                BuildError::InvalidSchema("string facet cardinality exceeds i64".to_owned())
            })?;
            dict.push(label);
            val_map.insert(id_i64, bm);
        }
        dictionaries.insert(ff.name.clone(), dict);
    }
    Ok(dictionaries)
}

pub(crate) fn parse_fast_field_kind(raw: &str, name: &str) -> Result<FastFieldKind> {
    match raw.trim().to_ascii_lowercase().as_str() {
        "i64" => Ok(FastFieldKind::I64),
        "u32" => Ok(FastFieldKind::U32),
        "f32" => Ok(FastFieldKind::F32),
        "f64" => Ok(FastFieldKind::F64),
        other => Err(BuildError::InvalidSchema(format!(
            "unsupported fast field type `{other}` for `{name}` (expected i64, u32, f32, or f64)"
        ))),
    }
}

fn tokenize_doc(
    doc: &BuildDocument,
    field_count: usize,
    store_positions: bool,
) -> TokenizedBatchDoc {
    let mut field_lengths = vec![0_u32; field_count];
    let mut per_term: HashMap<String, TokenizedTermPosting> = HashMap::new();

    let fields = field_lengths.iter_mut().zip(&doc.text_fields);
    for (field_idx, (length, raw)) in (0_u16..).zip(fields) {
        let bit = 1_u16.checked_shl(u32::from(field_idx)).unwrap_or(0);
        let text = tokenize_document_field(raw);
        *length = text.length;
        for (term, position) in text.tokens {
            // The fields come one after the other, so the last entries belong to this one.
            let posting = per_term.entry(term).or_default();
            if posting.mask & bit == 0 {
                posting.mask |= bit;
                posting.tfs.push(0);
                if store_positions {
                    posting.last_field = posting.positions.len();
                    posting.positions.push(0);
                }
            }
            if let Some(tf) = posting.tfs.last_mut() {
                *tf = tf.saturating_add(1);
            }
            // The 2-grams of a run share its position, which is stored once.
            if store_positions {
                let field = posting.positions.get_mut(posting.last_field..);
                if let Some([count, positions @ ..]) = field
                    && positions.last() != Some(&position)
                {
                    *count = count.saturating_add(1);
                    posting.positions.push(position);
                }
            }
        }
    }

    TokenizedBatchDoc {
        field_lengths,
        term_postings: per_term.into_iter().collect(),
    }
}

fn encode_fast_fields(
    schema: &BuildSchema,
    acc: &BuildAccumulator,
    mut bytes: Vec<u8>,
) -> Result<(Vec<u8>, Vec<FastFieldMeta>)> {
    let total_cols = schema
        .text_fields
        .len()
        .saturating_add(schema.fast_fields.len())
        .saturating_add(1);
    let mut metas = Vec::with_capacity(total_cols);

    // 1. __external_id (i64)
    metas.push(FastFieldMeta {
        name: EXTERNAL_ID_COLUMN.to_owned(),
        kind: FastFieldKind::I64,
        offset: ByteOffset(0),
        len: u64::try_from(bytes.len())
            .map_err(|_| BuildError::InvalidSchema("external ID column exceeds u64".to_owned()))?,
    });

    // 2. Per-text-field document token lengths (__dl_<field_id>, u32)
    for (field_idx, tf) in schema.text_fields.iter().enumerate() {
        let dl_offset = pad_to_8(&mut bytes)?;
        if let Some(col) = acc.field_lengths.get(field_idx) {
            for &len in col {
                bytes.extend_from_slice(&len.to_le_bytes());
            }
        }
        let dl_len = u64::try_from(bytes.len())
            .unwrap_or(0)
            .saturating_sub(dl_offset.as_u64());
        metas.push(FastFieldMeta {
            name: field_length_column_name(tf.id),
            kind: FastFieldKind::U32,
            offset: dl_offset,
            len: dl_len,
        });
    }

    // 3. Schema-declared numeric Fast Fields
    for (idx, col_spec) in schema.fast_fields.iter().enumerate() {
        let col_offset = pad_to_8(&mut bytes)?;
        if let Some(raw) = acc.fast_buffers.get(idx) {
            bytes.extend_from_slice(raw);
        }
        let col_len = u64::try_from(bytes.len())
            .unwrap_or(0)
            .saturating_sub(col_offset.as_u64());
        metas.push(FastFieldMeta {
            name: col_spec.name.clone(),
            kind: col_spec.kind,
            offset: col_offset,
            len: col_len,
        });
    }

    // 4. Optional geographic coordinate columns (`__geo_lat`, `__geo_lng`, IEEE-754 f64 LE)
    if acc.has_geo {
        let lat_offset = pad_to_8(&mut bytes)?;
        for &lat in &acc.geo_lats {
            bytes.extend_from_slice(&lat.to_le_bytes());
        }
        let lat_len = u64::try_from(bytes.len())
            .unwrap_or(0)
            .saturating_sub(lat_offset.as_u64());
        metas.push(FastFieldMeta {
            name: GEO_LAT_COLUMN.to_owned(),
            kind: FastFieldKind::F64,
            offset: lat_offset,
            len: lat_len,
        });

        let lng_offset = pad_to_8(&mut bytes)?;
        for &lng in &acc.geo_lngs {
            bytes.extend_from_slice(&lng.to_le_bytes());
        }
        let lng_len = u64::try_from(bytes.len())
            .unwrap_or(0)
            .saturating_sub(lng_offset.as_u64());
        metas.push(FastFieldMeta {
            name: GEO_LNG_COLUMN.to_owned(),
            kind: FastFieldKind::F64,
            offset: lng_offset,
            len: lng_len,
        });
    }

    Ok((bytes, metas))
}

struct EncodedTermPostings {
    term: String,
    df: u32,
    encoded: Vec<u8>,
    encoded_positions: Vec<u8>,
    block_count: u32,
    max_score_q16: u16,
}

/// Postings section under construction, in which terms with equal posting lists share one.
///
/// Words that always occur together have equal lists. Besides fixed phrases, these are the words of a
/// unique name, and words that occur once make up most of a large vocabulary.
struct SharedPostings {
    bytes: Vec<u8>,
    /// Offset of the first list with a given hash.
    offsets: HashMap<u64, ByteOffset>,
}

impl SharedPostings {
    fn with_capacity(bytes: usize) -> Self {
        Self {
            bytes: Vec::with_capacity(bytes),
            offsets: HashMap::new(),
        }
    }

    /// Returns the offset of `list`, which is appended unless the section already contains it.
    fn append(&mut self, list: &[u8]) -> Result<ByteOffset> {
        let end =
            ByteOffset(u64::try_from(self.bytes.len()).map_err(|_| {
                BuildError::InvalidSchema("postings section exceeds u64".to_owned())
            })?);
        let mut hasher = DefaultHasher::new();
        hasher.write(list);
        match self.offsets.entry(hasher.finish()) {
            Entry::Occupied(known) => {
                let start = usize::try_from(known.get().as_u64()).unwrap_or(usize::MAX);
                let stored = self.bytes.get(start..start.saturating_add(list.len()));
                if stored == Some(list) {
                    return Ok(*known.get());
                }
            }
            Entry::Vacant(new) => {
                new.insert(end);
            }
        }
        self.bytes.extend_from_slice(list);
        Ok(end)
    }
}

struct VocabPostingsOutput {
    dictionary: Vec<u8>,
    term_table: (SectionKind, Vec<u8>),
    postings: Vec<u8>,
    positions: Option<Vec<u8>>,
    infix: Option<(InfixScripts, Vec<u8>)>,
    ascii_substring: Option<Vec<u8>>,
}

fn encode_vocab_and_postings_parallel(
    schema: &BuildSchema,
    text_field_metas: &[TextFieldMeta],
    field_lengths: &[Vec<u32>],
    inverted: HashMap<String, TermPostingsAcc>,
    doc_count: u32,
) -> Result<VocabPostingsOutput> {
    let mut sorted_terms: Vec<(String, TermPostingsAcc)> = inverted.into_iter().collect();
    sorted_terms.sort_unstable_by(|a, b| a.0.cmp(&b.0));

    // The field masks are still available in vocabulary order before posting compression.
    let substring_mask = ascii_substring::field_mask(text_field_metas)?;
    let ascii_substring = if substring_mask == 0 {
        None
    } else {
        let terms = sorted_terms.iter().map(|(term, postings)| {
            let mask = postings
                .field_masks
                .iter()
                .fold(0_u16, |acc, mask| acc | mask);
            (term.as_str(), mask & substring_mask)
        });
        Some(ascii_substring::encode(terms)?)
    };

    let n = f64::from(doc_count);
    let k1 = schema.bm25_k1;
    let b = schema.bm25_b;
    let store_positions = schema.store_positions;

    let encoded_terms = encode_terms_parallel(
        sorted_terms,
        text_field_metas,
        field_lengths,
        n,
        k1,
        b,
        store_positions,
    )?;

    // Readers up to v0.6.0 reject the section, so indexes that cannot use it (no term has a suffix)
    // omit it and stay byte-for-byte identical to indexes built with the options disabled.
    let has_suffixes = |scripts: InfixScripts| {
        encoded_terms
            .iter()
            .any(|t| scripts.suffixes(&t.term).next().is_some())
    };
    let infix_scripts = InfixScripts {
        kana: schema.kana_infix && has_suffixes(InfixScripts::KANA),
        ascii: schema.ascii_infix && has_suffixes(InfixScripts::ASCII),
        kanji: schema.kanji_infix && has_suffixes(InfixScripts::KANJI),
    };
    let infix = if infix_scripts == InfixScripts::NONE {
        None
    } else {
        let terms = encoded_terms.iter().map(|t| t.term.as_str());
        Some((infix_scripts, encode_infix_section(terms, infix_scripts)?))
    };

    let mut fst_builder = MapBuilder::memory();
    let compact = schema.compact
        && encoded_terms
            .iter()
            .any(|item| u8::try_from(item.df).is_ok() && u8::try_from(item.encoded.len()).is_ok());
    let mut term_table = TermTableWriter::new(encoded_terms.len(), compact)?;
    let total_posting_bytes: usize = encoded_terms.iter().map(|t| t.encoded.len()).sum();
    let mut postings = SharedPostings::with_capacity(total_posting_bytes);
    let mut per_term_positions = if store_positions {
        Vec::with_capacity(encoded_terms.len())
    } else {
        Vec::new()
    };

    for (term_idx, item) in encoded_terms.into_iter().enumerate() {
        let term_id_u64 = u64::try_from(term_idx)
            .map_err(|_| BuildError::InvalidSchema("TermId exceeds u64".to_owned()))?;
        fst_builder.insert(item.term.as_bytes(), term_id_u64)?;

        let posting_len = u32::try_from(item.encoded.len()).map_err(|_| {
            BuildError::InvalidSchema("single term posting list exceeds u32".to_owned())
        })?;
        let posting_offset = postings.append(&item.encoded)?;
        if store_positions {
            per_term_positions.push(item.encoded_positions);
        }

        let entry = TermTableEntry {
            df: item.df,
            posting_len,
            posting_offset,
            max_score_q16: item.max_score_q16,
            reserved: 0,
            block_count: item.block_count,
        };
        term_table.push(entry)?;
    }

    let vocab_bytes = fst_builder.into_inner()?;
    let positions_bytes = if store_positions {
        Some(encode_positions_section(&per_term_positions)?)
    } else {
        None
    };
    Ok(VocabPostingsOutput {
        dictionary: vocab_bytes,
        term_table: term_table.finish(),
        postings: postings.bytes,
        positions: positions_bytes,
        infix,
        ascii_substring,
    })
}

fn encode_terms_parallel(
    sorted_terms: Vec<(String, TermPostingsAcc)>,
    text_field_metas: &[TextFieldMeta],
    field_lengths: &[Vec<u32>],
    n: f64,
    k1: f64,
    b: f64,
    store_positions: bool,
) -> Result<Vec<EncodedTermPostings>> {
    sorted_terms
        .into_par_iter()
        .map(|(term, acc)| {
            let df = u32::try_from(acc.doc_ids.len())
                .map_err(|_| BuildError::InvalidSchema("posting df exceeds u32".to_owned()))?;
            let df_f64 = f64::from(df);
            let idf = ((n - df_f64 + 0.5) / (df_f64 + 0.5)).ln_1p();

            let mut inputs = Vec::with_capacity(acc.doc_ids.len());
            let mut tf_cursor = 0_usize;
            for (&doc_id, &field_mask) in acc.doc_ids.iter().zip(acc.field_masks.iter()) {
                let tf_count = usize::try_from(field_mask.count_ones()).unwrap_or(0);
                let tfs_slice = acc
                    .field_tfs
                    .get(tf_cursor..tf_cursor.saturating_add(tf_count))
                    .unwrap_or(&[]);
                tf_cursor = tf_cursor.saturating_add(tf_count);

                let score = compute_posting_bm25f(
                    field_lengths,
                    text_field_metas,
                    doc_id,
                    field_mask,
                    tfs_slice,
                    idf,
                    k1,
                    b,
                );
                inputs.push(PostingInput {
                    doc_id,
                    field_mask,
                    field_tfs: tfs_slice.to_vec(),
                    score,
                });
            }

            let (encoded, block_count, max_score) = encode_posting_list(&inputs)?;
            let encoded_positions = if store_positions {
                acc.positions.encode()
            } else {
                Vec::new()
            };
            Ok(EncodedTermPostings {
                term,
                df,
                encoded,
                encoded_positions,
                block_count,
                max_score_q16: quantize_max_score_q16(max_score),
            })
        })
        .collect()
}

#[expect(
    clippy::too_many_arguments,
    reason = "exact BM25F scoring requires corpus stats and field descriptors for max_block_score calculation"
)]
fn compute_posting_bm25f(
    field_lengths: &[Vec<u32>],
    text_field_metas: &[TextFieldMeta],
    doc_id: DocId,
    field_mask: u16,
    field_tfs: &[u32],
    idf: f64,
    k1: f64,
    b: f64,
) -> f64 {
    let mut weighted_tf = 0.0_f64;
    let mut remaining = field_mask;
    let mut tf_idx = 0_usize;

    while remaining != 0 {
        let bit = usize::try_from(remaining.trailing_zeros()).unwrap_or(0);
        remaining &= remaining.saturating_sub(1);
        let tf = field_tfs.get(tf_idx).copied().unwrap_or(0);
        tf_idx = tf_idx.saturating_add(1);

        if let Some(meta) = text_field_metas.get(bit)
            && meta.avg_length > 0.0
        {
            let dl_u32 = field_lengths
                .get(bit)
                .and_then(|col| col.get(doc_id.as_usize()))
                .copied()
                .unwrap_or(0);
            let norm = b.mul_add(f64::from(dl_u32) / meta.avg_length, 1.0 - b);
            if norm > 0.0 {
                weighted_tf += meta.weight * f64::from(tf) / norm;
            }
        }
    }

    if weighted_tf <= 0.0 {
        return 0.0;
    }
    idf * ((weighted_tf * (k1 + 1.0)) / (weighted_tf + k1))
}

/// Joins the encoded sections into one file image, and frees each of them as soon as it is copied.
fn assemble_file_image(
    doc_count: u32,
    term_count: u32,
    schema_hash: [u8; 16],
    sections: Vec<(SectionKind, Vec<u8>)>,
) -> Result<Vec<u8>> {
    let mut buf = vec![0_u8; HEADER_SIZE];
    let mut toc = Vec::with_capacity(sections.len());
    for (kind, payload) in sections {
        append_section(&mut buf, &mut toc, kind, &payload)?;
    }

    let toc_offset = pad_to_8(&mut buf)?;
    for entry in &toc {
        buf.extend_from_slice(&entry.encode());
    }
    let toc_len = u64::try_from(buf.len())
        .unwrap_or(0)
        .saturating_sub(toc_offset.as_u64());

    let header = FileHeader::new_v1(doc_count, term_count, toc_offset, toc_len, schema_hash);
    if let Some(dest) = buf.get_mut(0..HEADER_SIZE) {
        dest.copy_from_slice(&header.encode());
    }

    let payload_crc32c = crc32c(&buf);
    let footer = FileFooter {
        payload_crc32c,
        toc_offset,
    };
    buf.extend_from_slice(&footer.encode());

    Ok(buf)
}

fn append_section(
    buf: &mut Vec<u8>,
    toc: &mut Vec<TocEntry>,
    kind: SectionKind,
    payload: &[u8],
) -> Result<()> {
    let offset = pad_to_8(buf)?;
    buf.extend_from_slice(payload);
    let len = u64::try_from(payload.len())
        .map_err(|_| BuildError::InvalidSchema("section length exceeds u64".to_owned()))?;
    toc.push(TocEntry {
        kind,
        crc32c: crc32c(payload),
        offset,
        len,
    });
    Ok(())
}

fn pad_to_8(buf: &mut Vec<u8>) -> Result<ByteOffset> {
    let cur = u64::try_from(buf.len())
        .map_err(|_| BuildError::InvalidSchema("buffer length exceeds u64".to_owned()))?;
    let aligned = align_up_8(cur)
        .ok_or_else(|| BuildError::InvalidSchema("8-byte alignment overflow".to_owned()))?;
    let pad = usize::try_from(aligned.saturating_sub(cur)).unwrap_or(0);
    if pad > 0 {
        buf.resize(buf.len().saturating_add(pad), 0);
    }
    Ok(ByteOffset(aligned))
}

/// File written next to its destination that has not replaced it yet. Removed unless committed.
pub(crate) struct StagedFile<'a> {
    tmp_path: PathBuf,
    dest: &'a Path,
}

impl<'a> StagedFile<'a> {
    pub(crate) fn write(dest: &'a Path, bytes: &[u8]) -> Result<Self> {
        static TMP_SEQ: AtomicU64 = AtomicU64::new(0);

        if let Some(parent) = dest.parent()
            && !parent.as_os_str().is_empty()
        {
            fs::create_dir_all(parent)?;
        }

        let pid = std::process::id();
        let seq = TMP_SEQ.fetch_add(1, Ordering::Relaxed);
        let file_name = dest
            .file_name()
            .and_then(|n| n.to_str())
            .unwrap_or("index.silt");
        let tmp_path = dest.with_file_name(format!(".{file_name}.tmp.{pid}.{seq}"));
        let mut file = File::create_new(&tmp_path)?;
        let staged = Self { tmp_path, dest };
        file.write_all(bytes)?;
        file.sync_all()?;
        Ok(staged)
    }

    pub(crate) fn path(&self) -> &Path {
        &self.tmp_path
    }

    /// Replaces the destination in one step.
    pub(crate) fn commit(self) -> Result<()> {
        fs::rename(&self.tmp_path, self.dest)?;
        Ok(())
    }

    pub(crate) fn commit_with_key(self, path: &Path, key: &SiltKey) -> Result<()> {
        let hex = key.to_hex().ok_or_else(missing_raw_key)?;
        let file = open_key_file(path, OpenOptions::new().create_new(true)).map_err(|err| {
            if err.kind() == std::io::ErrorKind::AlreadyExists {
                std::io::Error::new(err.kind(), format!(
                    "key file {} already exists, reuse it with --key-file or choose a new --key-out",
                    path.display()
                ))
            } else {
                err
            }
        })?;
        // 新規作成後なら、別名で指定された同じ出力先も検出できる。
        let result = (|| {
            if self.dest.try_exists()? && fs::canonicalize(self.dest)? == fs::canonicalize(path)? {
                return Err(BuildError::InvalidSchema(
                    "the index and key must have different paths".to_owned(),
                ));
            }
            write_key_contents(file, &hex)?;
            self.commit()
        })();
        if result.is_err() {
            fs::remove_file(path)?;
        }
        result
    }
}

impl Drop for StagedFile<'_> {
    fn drop(&mut self) {
        // Fails after a commit, when the file has already been moved away.
        let _ = fs::remove_file(&self.tmp_path);
    }
}

pub(crate) fn write_file_atomically(dest: &Path, bytes: &[u8]) -> Result<()> {
    StagedFile::write(dest, bytes)?.commit()
}
