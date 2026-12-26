#![forbid(unsafe_code)]
//! Finds what a schema gets wrong about its columns and rules.
//!
//! What is wrong for any source is an error. What depends on the source, or can be meant, is only a
//! warning, so that an index that works does not stop building.

#![expect(
    clippy::redundant_pub_crate,
    reason = "pub(crate) satisfies rustc unreachable_pub inside private module checks"
)]

mod search;

use std::collections::BTreeSet;
use std::fmt;

use serde_json::{Map, Value};
use silt_engine::text::tokenize_query;
use silt_engine::{FastFieldKind, RenderingContent};

use crate::strict::closest_name;
use crate::writer::{BuildSchema, FacetFieldKind, GeoSource, HierarchicalSource};
use crate::{BuildError, Result, SchemaConfig, json};

/// Presets of `[tokenizer]`.
pub(crate) const TOKENIZER_PRESETS: [&str; 1] = ["ja_en_default"];

/// Something in a schema or its source that builds, but is probably a mistake.
#[derive(Debug, Clone, PartialEq, Eq)]
#[non_exhaustive]
pub enum BuildWarning {
    /// The source has no rows.
    NoRows,
    /// No row of the source has a column that the schema uses.
    MissingColumn {
        /// Name of the column.
        column: String,
        /// Where the schema uses it first, such as `[[fields.facet]]`.
        used_in: &'static str,
    },
    /// Some values of a `[[fields.fast]]` column are not numbers of its type, so the index has others.
    NotANumber {
        /// Name of the column.
        column: String,
        /// Type that the schema gives the column.
        kind: FastFieldKind,
        /// How many rows have such a value.
        rows: u64,
        /// The first of these rows, counted from 1.
        first_row: usize,
    },
    /// Some rows have a list in a `[[fields.facet]]` column whose type has one value, which leaves it out.
    ListInFacet {
        /// Name of the column.
        column: String,
        /// The type for lists of such values.
        list_type: &'static str,
        /// How many rows have a list.
        rows: u64,
        /// The first of these rows, counted from 1.
        first_row: usize,
    },
    /// Some values cannot be stored in a single-valued facet.
    InvalidFacetValue {
        /// Name of the column.
        column: String,
        /// Type required by the schema.
        value_type: &'static str,
        /// Number of rows with invalid values.
        rows: u64,
        /// First affected row, counted from 1.
        first_row: usize,
    },
    /// Some values cannot be stored in a multi-valued facet.
    InvalidFacetList {
        /// Name of the column.
        column: String,
        /// List type required by the schema.
        list_type: &'static str,
        /// Number of rows with invalid values.
        rows: u64,
        /// First affected row, counted from 1.
        first_row: usize,
    },
    /// Every `[[fields.text]]` has the weight 0, so no match counts more than another.
    NoTextWeight,
    /// `[rendering_content]` names an attribute that is neither a facet nor a fast field.
    UnknownOrderedFacet {
        /// The name that is not known.
        name: String,
    },
    /// `[search]` keeps some hits of each group, but nothing tells what the groups are.
    DistinctWithoutAttribute,
    /// A synonym has several words, which only an index with positions finds one after the other.
    SynonymNeedsPositions {
        /// The term with the synonym.
        term: String,
        /// The synonym with several words.
        synonym: String,
    },
    /// `[synonyms]` has a term or a synonym without letters and digits.
    SynonymWithoutWords {
        /// The term or synonym.
        text: String,
    },
    /// Several `[[rules]]` have the same `id`.
    DuplicateRuleId {
        /// The `id` that they share.
        id: String,
    },
    /// A rule has neither `external_ids` nor `user_data`.
    RuleWithoutEffect {
        /// The `id` of the rule, or `rule-<index>` if it has none.
        id: String,
    },
}

impl fmt::Display for BuildWarning {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::NoRows => f.write_str("the source has no rows"),
            Self::MissingColumn { column, used_in } => {
                write!(f, "no row has the column `{column}` of {used_in}")
            }
            Self::NotANumber {
                column,
                kind,
                rows,
                first_row,
            } => {
                let kind = kind_name(*kind);
                let plural = if *rows == 1 { "" } else { "s" };
                write!(
                    f,
                    "`{column}` is not a number of type {kind} in {rows} row{plural}, first in row {first_row}"
                )
            }
            Self::ListInFacet {
                column,
                list_type,
                rows,
                first_row,
            } => {
                let plural = if *rows == 1 { "" } else { "s" };
                write!(
                    f,
                    "the facet `{column}` is a list in {rows} row{plural}, first in row {first_row}, which needs type = \"{list_type}\""
                )
            }
            Self::InvalidFacetValue {
                column,
                value_type: list_type,
                rows,
                first_row,
            }
            | Self::InvalidFacetList {
                column,
                list_type,
                rows,
                first_row,
            } => {
                let plural = if *rows == 1 { "" } else { "s" };
                write!(
                    f,
                    "the facet `{column}` has invalid {list_type} values in {rows} row{plural}, first in row {first_row}"
                )
            }
            Self::NoTextWeight => {
                f.write_str("all [[fields.text]] have the weight 0, so no match counts more")
            }
            Self::UnknownOrderedFacet { name } => write!(
                f,
                "[rendering_content] orders `{name}`, which is neither a facet nor a fast field"
            ),
            Self::DistinctWithoutAttribute => f.write_str(
                "[search] has distinct, which has no effect without attribute_for_distinct",
            ),
            Self::SynonymNeedsPositions { term, synonym } => write!(
                f,
                "the synonym `{synonym}` of `{term}` has several words, so it finds nothing without store_positions = true"
            ),
            Self::SynonymWithoutWords { text } => write!(
                f,
                "[synonyms] has `{text}`, which has no letters or digits to search for"
            ),
            Self::DuplicateRuleId { id } => write!(f, "several [[rules]] have the id `{id}`"),
            Self::RuleWithoutEffect { id } => write!(
                f,
                "the rule `{id}` has neither external_ids nor user_data, so it changes nothing"
            ),
        }
    }
}

const fn kind_name(kind: FastFieldKind) -> &'static str {
    match kind {
        FastFieldKind::I64 => "i64",
        FastFieldKind::U32 => "u32",
        FastFieldKind::F32 => "f32",
        FastFieldKind::F64 => "f64",
    }
}

/// Refuses names in `config` that mean nothing in an index with the fields of `schema`.
pub(crate) fn check_names(config: &SchemaConfig, schema: &BuildSchema) -> Result<()> {
    let preset = config.tokenizer.preset.as_str();
    if !TOKENIZER_PRESETS.contains(&preset) {
        return Err(unknown_name("tokenizer.preset", preset, &TOKENIZER_PRESETS));
    }
    check_distinct(config, schema)?;
    search::check(&config.search, schema)
}

fn check_distinct(config: &SchemaConfig, schema: &BuildSchema) -> Result<()> {
    let Some(name) = config.attribute_for_distinct.as_deref() else {
        return Ok(());
    };
    let known = attributes(schema);
    if known.contains(&name) {
        return Ok(());
    }
    if schema.text_fields.iter().any(|field| field.name == name) {
        return Err(BuildError::InvalidSchema(format!(
            "attribute_for_distinct `{name}` is a text field, but only a facet or a fast field can \
             group documents. Add `{name}` to [[fields.facet]], too"
        )));
    }
    Err(unknown_name("attribute_for_distinct", name, &known))
}

/// Returns the names of all facets and fast fields.
fn attributes(schema: &BuildSchema) -> Vec<&str> {
    let facets = schema.facet_fields.iter().map(|field| field.name.as_str());
    let fast = schema.fast_fields.iter().map(|field| field.name.as_str());
    facets.chain(fast).collect()
}

fn unknown_name(key: &str, name: &str, known: &[&str]) -> BuildError {
    let hint = closest_name(name, known.iter().copied())
        .map_or_else(String::new, |known| format!(", did you mean `{known}`?"));
    let known = known.join(", ");
    BuildError::InvalidSchema(format!(
        "{key} `{name}` does not exist{hint} (available: {known})"
    ))
}

/// How many rows have something in common.
#[derive(Debug, Clone, Copy, Default)]
struct RowCount {
    rows: u64,
    /// The first of the rows, counted from 1.
    first_row: usize,
}

impl RowCount {
    const fn add(&mut self, row: usize) {
        if self.rows == 0 {
            self.first_row = row;
        }
        self.rows = self.rows.saturating_add(1);
    }
}

/// Collects what the rows of a source tell about the columns of a schema.
#[derive(Debug)]
pub(crate) struct SourceCheck<'a> {
    schema: &'a BuildSchema,
    /// Columns that no row had so far, and where the schema uses them.
    missing: Vec<(&'a str, &'static str)>,
    /// Columns of the first row.
    first_columns: Option<String>,
    /// For every fast field the rows whose value is not a number of its type.
    misfits: Vec<RowCount>,
    facet_misfits: Vec<RowCount>,
    scalar_misfits: Vec<RowCount>,
}

impl<'a> SourceCheck<'a> {
    /// Checks a source with a header, which lacks none of the columns.
    pub(crate) fn of_table(schema: &'a BuildSchema) -> Self {
        Self {
            schema,
            missing: Vec::new(),
            first_columns: None,
            misfits: vec![RowCount::default(); schema.fast_fields.len()],
            facet_misfits: vec![RowCount::default(); schema.explicit_facet_fields().len()],
            scalar_misfits: vec![RowCount::default(); schema.explicit_facet_fields().len()],
        }
    }

    /// Checks a source in which every row can have other columns.
    pub(crate) fn of_objects(schema: &'a BuildSchema) -> Self {
        let mut seen = BTreeSet::new();
        let mut missing = columns(schema);
        missing.retain(|&(column, _)| seen.insert(column));
        Self {
            missing,
            ..Self::of_table(schema)
        }
    }

    /// Notes which columns `row` has.
    pub(crate) fn see_object(&mut self, row: &Map<String, Value>) {
        self.first_columns.get_or_insert_with(|| {
            row.keys()
                .map(String::as_str)
                .collect::<Vec<_>>()
                .join(", ")
        });
        (self.missing).retain(|(column, _)| json::look_up(row, column).is_none());
    }

    /// Notes that `row` has something else than a number of the right type in the fast field at `idx`.
    pub(crate) fn see_misfit(&mut self, idx: usize, row: usize) {
        if let Some(misfits) = self.misfits.get_mut(idx) {
            misfits.add(row);
        }
    }

    pub(crate) fn see_scalar_misfit(&mut self, idx: usize, row: usize) {
        if let Some(misfits) = self.scalar_misfits.get_mut(idx) {
            misfits.add(row);
        }
    }

    pub(crate) fn see_facet_misfit(&mut self, idx: usize, row: usize) {
        if let Some(misfits) = self.facet_misfits.get_mut(idx) {
            misfits.add(row);
        }
    }

    /// Returns all warnings for a source with `rows` rows.
    ///
    /// # Errors
    /// Returns [`BuildError::InvalidSchema`] if no row has a column to search in.
    pub(crate) fn finish(self, rows: u32) -> Result<Vec<BuildWarning>> {
        let mut warnings = Vec::new();
        if rows == 0 {
            warnings.push(BuildWarning::NoRows);
        } else {
            self.check_searchable()?;
            let missing = self.missing.iter();
            warnings.extend(
                missing.map(|&(column, used_in)| BuildWarning::MissingColumn {
                    column: column.to_owned(),
                    used_in,
                }),
            );
        }
        let misfits = self.schema.fast_fields.iter().zip(&self.misfits);
        warnings.extend(misfits.filter(|(_, count)| count.rows > 0).map(
            |(field, &RowCount { rows, first_row })| BuildWarning::NotANumber {
                column: field.name.clone(),
                kind: field.kind,
                rows,
                first_row,
            },
        ));
        let facets = self
            .schema
            .explicit_facet_fields()
            .iter()
            .zip(&self.facet_misfits);
        warnings.extend(facets.filter(|(_, count)| count.rows > 0).map(
            |(field, &RowCount { rows, first_row })| {
                let column = field.name.clone();
                let list_type = if field.kind.is_string() {
                    "string[]"
                } else {
                    "u32[]"
                };
                match field.kind {
                    FacetFieldKind::Integer | FacetFieldKind::String => BuildWarning::ListInFacet {
                        column,
                        list_type,
                        rows,
                        first_row,
                    },
                    FacetFieldKind::IntegerArray | FacetFieldKind::StringArray => {
                        BuildWarning::InvalidFacetList {
                            column,
                            list_type,
                            rows,
                            first_row,
                        }
                    }
                }
            },
        ));
        let scalars = self
            .schema
            .explicit_facet_fields()
            .iter()
            .zip(&self.scalar_misfits);
        for (field, &RowCount { rows, first_row }) in scalars {
            if rows > 0 {
                warnings.push(BuildWarning::InvalidFacetValue {
                    column: field.name.clone(),
                    value_type: if field.kind.is_string() {
                        "string"
                    } else {
                        "i64"
                    },
                    rows,
                    first_row,
                });
            }
        }
        warnings.extend(definition_warnings(self.schema));
        Ok(warnings)
    }

    /// Refuses a source without any of the columns that count for the search. It would find nothing.
    fn check_searchable(&self) -> Result<()> {
        let is_missing = |name: &str| self.missing.iter().any(|&(column, _)| column == name);
        let fields = self.schema.text_fields.iter();
        let names: Vec<&str> = fields
            .filter(|field| field.weight > 0.0)
            .map(|field| field.name.as_str())
            .collect();
        if names.is_empty() || !names.iter().all(|name| is_missing(name)) {
            return Ok(());
        }
        Err(BuildError::InvalidSchema(format!(
            "no row has a column to search in: [[fields.text]] has {}, and the first row has {}",
            names.join(", "),
            self.first_columns.as_deref().unwrap_or_default()
        )))
    }
}

/// Returns all columns that `schema` reads except for the ID, and where it uses them.
fn columns(schema: &BuildSchema) -> Vec<(&str, &'static str)> {
    let mut columns: Vec<(&str, &'static str)> = Vec::new();
    let text = schema.text_fields.iter();
    columns.extend(text.map(|field| (field.name.as_str(), "[[fields.text]]")));
    let facets = schema.explicit_facet_fields().iter();
    columns.extend(facets.map(|field| (field.name.as_str(), "[[fields.facet]]")));
    for field in &schema.hierarchical_fields {
        let names = match &field.source {
            HierarchicalSource::Columns(names) => names.as_slice(),
            HierarchicalSource::Path { column, .. } => std::slice::from_ref(column),
        };
        columns.extend((names.iter()).map(|name| (name.as_str(), "[[fields.hierarchical]]")));
    }
    let fast = schema.fast_fields.iter();
    columns.extend(fast.map(|field| (field.name.as_str(), "[[fields.fast]]")));
    match schema.geo_field.as_ref().map(|field| &field.source) {
        Some(GeoSource::Object(name)) => columns.push((name, "[fields.geo]")),
        Some(GeoSource::Columns { lat, lng }) => {
            columns.extend([(lat.as_str(), "[fields.geo]"), (lng, "[fields.geo]")]);
        }
        None => {}
    }
    let stored = (schema.stored_fields.iter())
        .filter(|name| !schema.is_synthesized_stored_field(name))
        .map(|name| (name.as_str(), "`fields.stored`"));
    columns.extend(stored);
    columns
}

/// Returns the warnings that do not depend on the source.
fn definition_warnings(schema: &BuildSchema) -> Vec<BuildWarning> {
    let mut warnings = Vec::new();
    if schema.text_fields.iter().all(|field| field.weight <= 0.0) {
        warnings.push(BuildWarning::NoTextWeight);
    }

    let distinct = schema.search_defaults.distinct.as_ref();
    if schema.attribute_for_distinct.is_none() && distinct.is_some_and(|it| it.max_per_group > 0) {
        warnings.push(BuildWarning::DistinctWithoutAttribute);
    }

    warnings.extend(synonym_warnings(schema));

    let known = attributes(schema);
    let ordered = schema.rendering_content.iter().flat_map(ordered_facets);
    warnings.extend((ordered.filter(|name| !known.contains(name))).map(|name| {
        BuildWarning::UnknownOrderedFacet {
            name: name.to_owned(),
        }
    }));

    let (mut seen, mut repeated) = (BTreeSet::new(), BTreeSet::new());
    let ids = schema.rules.iter().filter_map(|rule| rule.id.as_deref());
    repeated.extend(ids.filter(|id| !seen.insert(*id)));
    warnings.extend(
        (repeated.into_iter()).map(|id| BuildWarning::DuplicateRuleId { id: id.to_owned() }),
    );
    for (idx, rule) in schema.rules.iter().enumerate() {
        if rule.external_ids.is_empty() && rule.user_data.is_none() {
            let id = rule.id.clone().unwrap_or_else(|| format!("rule-{idx}"));
            warnings.push(BuildWarning::RuleWithoutEffect { id });
        }
    }
    warnings
}

fn synonym_warnings(schema: &BuildSchema) -> Vec<BuildWarning> {
    let mut warnings = Vec::new();
    for (term, synonyms) in &schema.synonyms {
        let texts = std::iter::once(term).chain(synonyms);
        let without_words = texts.filter(|text| tokenize_query(text).is_empty());
        warnings.extend(
            without_words.map(|text| BuildWarning::SynonymWithoutWords { text: text.clone() }),
        );
        if schema.store_positions {
            continue;
        }
        let several_words = synonyms
            .iter()
            .filter(|synonym| tokenize_query(synonym).len() > 1);
        warnings.extend(
            several_words.map(|synonym| BuildWarning::SynonymNeedsPositions {
                term: term.clone(),
                synonym: synonym.clone(),
            }),
        );
    }
    warnings
}

/// Returns every attribute that `content` names, once each.
fn ordered_facets(content: &RenderingContent) -> BTreeSet<&str> {
    let Some(ordering) = &content.facet_ordering else {
        return BTreeSet::new();
    };
    let order = ordering.facets.iter().flat_map(|facets| &facets.order);
    order
        .chain(ordering.values.keys())
        .map(String::as_str)
        .collect()
}
