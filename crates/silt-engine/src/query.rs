#![forbid(unsafe_code)]
//! Query, filter, merchandising, and response types for `silt-engine`.

use std::cmp::Ordering;
use std::collections::BTreeMap;

use serde::{Deserialize, Serialize};

use crate::error::{Result, SiltError};
use crate::filter::{FilterExpr, FilterSize, OptionalFilterGroup, parse_algolia_filters};
use crate::format::RenderingContent;
use crate::geo::{
    AroundPrecision, AroundRadius, GeoBoundingBox, GeoPoint, GeoPolygon, MAX_GEO_BOUNDING_BOXES,
    MAX_GEO_POLYGONS, MatchedGeoLocation,
};
use crate::highlight::{HighlightNode, SnippetNode, parse_snippet_attribute_spec};
use crate::language::{LanguageOption, apply_stop_word_removal};
use crate::search_log::SearchLogRecord;
use crate::text::{ParsedAdvancedQuery, parse_advanced_query, plain_query_tokens, tokenize_query};
use crate::types::{DocId, Number};

/// Default maximum number of hits returned when `limit` is omitted.
pub const DEFAULT_LIMIT: usize = 20;

/// Default maximum number of facet buckets returned per field.
pub const DEFAULT_FACET_LIMIT: usize = 20;

/// Default candidate pool size before merchandising re-ranking.
pub const DEFAULT_CANDIDATE_LIMIT: usize = 500;

/// Default maximum UTF-8 byte length of `Query::q` enforced by [`SearchPolicy`].
pub const DEFAULT_POLICY_MAX_QUERY_BYTES: usize = 1_024;

/// Default maximum normalized token count in `Query::q` enforced by [`SearchPolicy`].
pub const DEFAULT_POLICY_MAX_QUERY_TOKENS: usize = 32;

/// Default maximum page size (`Query::limit`) enforced by [`SearchPolicy`].
pub const DEFAULT_POLICY_MAX_LIMIT: usize = 100;

/// Default maximum pagination offset (`Query::offset`) enforced by [`SearchPolicy`].
pub const DEFAULT_POLICY_MAX_OFFSET: usize = 1_000;

/// Default maximum pagination depth (`offset + limit`) enforced by [`SearchPolicy`].
pub const DEFAULT_POLICY_MAX_TOTAL_WINDOW: usize = 1_000;

/// Default maximum `Query::candidate_limit` enforced by [`SearchPolicy`].
pub const DEFAULT_POLICY_MAX_CANDIDATE_LIMIT: usize = 2_000;

/// Default maximum `Query::facet_limit` enforced by [`SearchPolicy`].
pub const DEFAULT_POLICY_MAX_FACET_LIMIT: usize = 100;

/// Default maximum number of facet fields requested per query.
pub const DEFAULT_POLICY_MAX_FACETS: usize = 20;

/// Default maximum number of filter clauses per query.
pub const DEFAULT_POLICY_MAX_FILTERS: usize = 32;

/// Default maximum number of values inside a single `IN` filter clause.
pub const DEFAULT_POLICY_MAX_FILTER_VALUES: usize = 128;

/// Default maximum number of `pin` external IDs per query.
pub const DEFAULT_POLICY_MAX_PIN_IDS: usize = 100;

/// Default maximum number of `exclude` external IDs per query.
pub const DEFAULT_POLICY_MAX_EXCLUDE_IDS: usize = 100;

/// Default maximum number of `sort` clauses per query.
pub const DEFAULT_POLICY_MAX_SORTS: usize = 8;

/// Default maximum number of `boost`, `affinity`, and `optional_filters` entries per query.
pub const DEFAULT_POLICY_MAX_BOOSTS: usize = 128;

/// Default maximum number of `inside_polygon` vertices per query.
pub const DEFAULT_POLICY_MAX_POLYGON_VERTICES: usize = 1_024;

/// Maximum UTF-8 byte length allowed for custom highlight tags under [`SearchPolicy`].
pub const MAX_HIGHLIGHT_TAG_BYTES: usize = 64;

/// Maximum number of entries in each list of returned attributes under [`SearchPolicy`].
const MAX_RETURNED_ATTRIBUTES: usize = 256;

/// Maximum number of `around_precision` ranges under [`SearchPolicy`].
const MAX_AROUND_PRECISION_RANGES: usize = 32;

/// Smallest `min_word_size_for_1_typo` under [`SearchPolicy`]: one typo turns a single character into
/// any other, so such a word would match most of the vocabulary.
const MIN_POLICY_WORD_SIZE_FOR_1_TYPO: usize = 2;

/// Smallest `min_word_size_for_2_typos` under [`SearchPolicy`], for the same reason.
const MIN_POLICY_WORD_SIZE_FOR_2_TYPOS: usize = 3;

/// Number of documents whose stored text a search may read to find phrases, for each candidate that
/// [`SearchPolicy::max_candidate_limit`] allows. Reading one takes some microseconds.
const POLICY_PHRASE_DOCS_PER_CANDIDATE: u64 = 100;

/// Name that geographic parameters and the `_geo` sort stand for in the lists of a [`SearchPolicy`].
pub(crate) const GEO_ATTRIBUTE: &str = "_geoloc";

/// How a query token matched a vocabulary term.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum MatchKind {
    /// Exact normalized token match (`decay = 1.00`).
    Exact,
    /// Same characters, but separated in another way: `macbookpro` and `Mac Book Pro`
    /// (`decay = 0.90`).
    Spacing,
    /// Trailing-token prefix match (`decay = 0.85`).
    Prefix,
    /// Damerau-Levenshtein edit distance 1 (`decay = 0.70`).
    Typo1,
    /// Damerau-Levenshtein edit distance 2 (`decay = 0.50`).
    Typo2,
    /// Configured synonym expansion (`decay = 0.60`).
    Synonym,
    /// Match inside a kana or kanji compound or an ASCII term, including field-specific substrings
    /// (`decay = 0.75`).
    Infix,
}

impl MatchKind {
    /// Returns the relevance decay multiplier defined in `docs/query-spec.md`.
    #[must_use]
    pub const fn decay(self) -> f64 {
        match self {
            Self::Exact => 1.00,
            Self::Spacing => 0.90,
            Self::Prefix => 0.85,
            Self::Typo1 => 0.70,
            Self::Typo2 => 0.50,
            Self::Synonym => 0.60,
            Self::Infix => 0.75,
        }
    }

    /// Returns the edit-distance typo count represented by this match kind (`0`, `1`, or `2`).
    #[must_use]
    pub const fn typo_distance(self) -> u32 {
        match self {
            Self::Exact | Self::Spacing | Self::Prefix | Self::Synonym | Self::Infix => 0,
            Self::Typo1 => 1,
            Self::Typo2 => 2,
        }
    }
}

/// Per-query typo tolerance mode (Algolia `typoTolerance` parity).
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Hash)]
pub enum TypoToleranceMode {
    /// Standard staged typo tolerance (`min_word_size_for_1_typo` / `min_word_size_for_2_typos`).
    #[default]
    True,
    /// Disable typo matching completely (exact / prefix / synonym only).
    False,
    /// Return only hits from the lowest typo tier (`0` if any 0-typo hit exists, else `1`, else `2`).
    Min,
    /// Keep only hits achieving the minimum total typo count across all query tokens.
    Strict,
}

impl Serialize for TypoToleranceMode {
    fn serialize<S>(&self, serializer: S) -> std::result::Result<S::Ok, S::Error>
    where
        S: serde::Serializer,
    {
        match self {
            Self::True => serializer.serialize_bool(true),
            Self::False => serializer.serialize_bool(false),
            Self::Min => serializer.serialize_str("min"),
            Self::Strict => serializer.serialize_str("strict"),
        }
    }
}

impl<'de> Deserialize<'de> for TypoToleranceMode {
    fn deserialize<D>(deserializer: D) -> std::result::Result<Self, D::Error>
    where
        D: serde::Deserializer<'de>,
    {
        #[derive(Deserialize)]
        #[serde(untagged)]
        enum RawTypoMode {
            Bool(bool),
            Str(String),
        }

        match RawTypoMode::deserialize(deserializer)? {
            RawTypoMode::Bool(true) => Ok(Self::True),
            RawTypoMode::Bool(false) => Ok(Self::False),
            RawTypoMode::Str(s) => match s.trim().to_ascii_lowercase().as_str() {
                "true" => Ok(Self::True),
                "false" => Ok(Self::False),
                "min" => Ok(Self::Min),
                "strict" => Ok(Self::Strict),
                other => Err(serde::de::Error::custom(format!(
                    "invalid typo_tolerance `{other}` (expected true, false, \"min\", or \"strict\")"
                ))),
            },
        }
    }
}

/// Prefix matching behavior across query tokens (Algolia `queryType` parity).
///
/// Two kanji match anywhere inside a longer run of kanji with every setting, and so do three and more
/// if the index [matches inside kanji compounds](crate::Index::has_kanji_infix).
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub enum QueryType {
    /// Only the trailing (last) query token performs prefix matching (default).
    ///
    /// Three or more kana match anywhere inside a longer run of kana also as an earlier token, if the
    /// index [matches inside kana compounds](crate::Index::has_kana_infix).
    #[default]
    #[serde(alias = "prefix_last")]
    PrefixLast,
    /// Every query token performs prefix matching.
    #[serde(alias = "prefix_all")]
    PrefixAll,
    /// Prefix matching is disabled for all query tokens.
    #[serde(alias = "prefix_none")]
    PrefixNone,
}

/// Sort order for facet value buckets returned in [`SearchResponse::facets`]
/// (Algolia `sortFacetValuesBy` parity).
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum FacetSortOrder {
    /// Sort by descending document count, breaking ties by ascending key (default).
    #[default]
    Count,
    /// Sort lexicographically ascending by facet value label/key.
    Alpha,
}

impl FacetSortOrder {
    /// Returns the lowercase wire name (`"count"` or `"alpha"`).
    #[must_use]
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::Count => "count",
            Self::Alpha => "alpha",
        }
    }
}

/// Default maximum star rating threshold (`1..=5`) for [`RatingFacetSpec`].
pub const DEFAULT_RATING_FACET_MAX: u32 = 5;

/// Maximum allowed star threshold for [`RatingFacetSpec`] to prevent excessive loops.
pub const MAX_RATING_FACET_STARS: u32 = 20;

/// Cumulative `>= N` numeric rating aggregation specification (`InstantSearch` `ratingMenu` parity).
///
/// Deserializes from either a compact field name string (`"rating"`, defaulting to `max = 5`)
/// or an explicit `{ "field": "rating", "max": 5 }` object.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct RatingFacetSpec {
    /// Numeric Fast Field or integer facet field name (e.g., `"rating"`).
    pub field: String,
    /// Maximum integer star threshold (`1..=max`, default `5`, capped at `20`).
    pub max: u32,
}

impl RatingFacetSpec {
    /// Creates a [`RatingFacetSpec`] with the default `max = 5` star scale.
    #[must_use]
    pub fn new(field: impl Into<String>) -> Self {
        Self {
            field: field.into(),
            max: DEFAULT_RATING_FACET_MAX,
        }
    }

    /// Creates a [`RatingFacetSpec`] with an explicit maximum star threshold.
    #[must_use]
    pub fn with_max(field: impl Into<String>, max: u32) -> Self {
        Self {
            field: field.into(),
            max,
        }
    }
}

impl Serialize for RatingFacetSpec {
    fn serialize<S>(&self, serializer: S) -> std::result::Result<S::Ok, S::Error>
    where
        S: serde::Serializer,
    {
        #[derive(Serialize)]
        struct SpecObj<'a> {
            field: &'a str,
            max: u32,
        }
        SpecObj {
            field: &self.field,
            max: self.max,
        }
        .serialize(serializer)
    }
}

impl<'de> Deserialize<'de> for RatingFacetSpec {
    fn deserialize<D>(deserializer: D) -> std::result::Result<Self, D::Error>
    where
        D: serde::Deserializer<'de>,
    {
        #[derive(Deserialize)]
        #[serde(untagged)]
        enum RawSpec {
            Name(String),
            Object {
                field: String,
                #[serde(default)]
                max: Option<u32>,
            },
        }
        match RawSpec::deserialize(deserializer)? {
            RawSpec::Name(field) => Ok(Self {
                field,
                max: DEFAULT_RATING_FACET_MAX,
            }),
            RawSpec::Object { field, max } => Ok(Self {
                field,
                max: max.unwrap_or(DEFAULT_RATING_FACET_MAX),
            }),
        }
    }
}

/// Fallback strategy when a multi-token `AND` query produces zero results
/// (Algolia `removeWordsIfNoResults` parity).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub enum RemoveWordsIfNoResults {
    /// Do not drop any words; return zero results when no document matches all required tokens.
    None,
    /// Drop tokens from the right one by one until at least one hit is found.
    #[serde(alias = "last_words")]
    LastWords,
    /// Drop tokens from the left one by one until at least one hit is found.
    #[serde(alias = "first_words")]
    FirstWords,
    /// Retry treating every query token as optional (`OR` semantics across all tokens).
    #[serde(alias = "all_optional")]
    AllOptional,
}

/// Numeric range filter predicate on a Fast Field.
#[derive(Debug, Clone, Copy, Default, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct NumericRange {
    /// Inclusive lower bound (`>=`).
    #[serde(default)]
    pub gte: Option<Number>,
    /// Exclusive lower bound (`>`).
    #[serde(default)]
    pub gt: Option<Number>,
    /// Inclusive upper bound (`<=`).
    #[serde(default)]
    pub lte: Option<Number>,
    /// Exclusive upper bound (`<`).
    #[serde(default)]
    pub lt: Option<Number>,
    /// Exclusion bound (`!=`).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub ne: Option<Number>,
}

impl NumericRange {
    /// Returns `true` if the `value` of a Fast Field satisfies every bound specified in this range. An
    /// integer is compared exactly.
    #[must_use]
    pub fn matches(&self, value: impl Into<Number>) -> bool {
        let value = value.into();
        let violates = |bound: Option<Number>, is_violation: fn(Ordering) -> bool| {
            bound
                .and_then(|bound| value.compare(bound))
                .is_some_and(is_violation)
        };
        !(violates(self.gte, Ordering::is_lt)
            || violates(self.gt, Ordering::is_le)
            || violates(self.lte, Ordering::is_gt)
            || violates(self.lt, Ordering::is_ge)
            || violates(self.ne, Ordering::is_eq))
    }

    /// Validates that all provided bounds are finite and non-contradictory.
    ///
    /// # Errors
    /// Returns [`SiltError::InvalidQuery`] if any bound is non-finite.
    pub fn validate(&self, field: &str) -> Result<()> {
        for bound in [self.gte, self.gt, self.lte, self.lt, self.ne]
            .into_iter()
            .flatten()
        {
            if !bound.is_finite() {
                return Err(SiltError::InvalidQuery(format!(
                    "filter range for field `{field}` contains non-finite bound"
                )));
            }
        }
        Ok(())
    }
}

/// Sort direction for explicit [`SortSpec`] ordering.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum SortOrder {
    /// Ascending order (smallest first).
    Asc,
    /// Descending order (largest first).
    Desc,
}

/// Explicit sort clause on a numeric Fast Field or `"_score"`.
///
/// Deserializes from either compact `"field:asc"` / `"field:desc"` strings (Meilisearch-style)
/// or structured `{ "field": "price_yen", "order": "asc" }` objects.
#[derive(Debug, Clone, PartialEq, Eq, Hash)]
pub struct SortSpec {
    /// Fast Field name (e.g. `"price_yen"`) or `"_score"` for relevance score.
    pub field: String,
    /// Sort direction (`asc` or `desc`).
    pub order: SortOrder,
}

impl SortSpec {
    /// Parses a `"<field>:asc"` or `"<field>:desc"` sort clause.
    ///
    /// # Errors
    /// Returns [`SiltError::InvalidQuery`] if the syntax or order keyword is invalid.
    pub fn parse(raw: &str) -> Result<Self> {
        let Some((field, dir)) = raw.rsplit_once(':') else {
            return Err(SiltError::InvalidQuery(format!(
                "sort clause `{raw}` must be formatted as `<field>:asc` or `<field>:desc`"
            )));
        };
        let trimmed = field.trim();
        if trimmed.is_empty() {
            return Err(SiltError::InvalidQuery(format!(
                "sort clause `{raw}` has an empty field name"
            )));
        }
        let order = match dir.trim().to_ascii_lowercase().as_str() {
            "asc" => SortOrder::Asc,
            "desc" => SortOrder::Desc,
            other => {
                return Err(SiltError::InvalidQuery(format!(
                    "sort clause `{raw}` has invalid order `{other}` (expected `asc` or `desc`)"
                )));
            }
        };
        Ok(Self {
            field: trimmed.to_owned(),
            order,
        })
    }
}

impl Serialize for SortSpec {
    fn serialize<S>(&self, serializer: S) -> std::result::Result<S::Ok, S::Error>
    where
        S: serde::Serializer,
    {
        let dir = match self.order {
            SortOrder::Asc => "asc",
            SortOrder::Desc => "desc",
        };
        serializer.serialize_str(&format!("{}:{dir}", self.field))
    }
}

impl<'de> Deserialize<'de> for SortSpec {
    fn deserialize<D>(deserializer: D) -> std::result::Result<Self, D::Error>
    where
        D: serde::Deserializer<'de>,
    {
        #[derive(Deserialize)]
        #[serde(untagged)]
        enum RawSortSpec {
            Compact(String),
            Object { field: String, order: SortOrder },
        }

        match RawSortSpec::deserialize(deserializer)? {
            RawSortSpec::Compact(s) => Self::parse(&s).map_err(serde::de::Error::custom),
            RawSortSpec::Object { field, order } => {
                let trimmed = field.trim();
                if trimmed.is_empty() {
                    return Err(serde::de::Error::custom("sort.field must not be empty"));
                }
                Ok(Self {
                    field: trimmed.to_owned(),
                    order,
                })
            }
        }
    }
}

/// Single field filter predicate in `Query::filter`.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(untagged)]
pub enum FilterPredicate {
    /// Categorical integer set membership (`field IN [...]`).
    In(Vec<i64>),
    /// Categorical string label set membership (`field IN ["kitchen", "sale"]`).
    InStrings(Vec<String>),
    /// Numeric range predicate (`gte`/`gt`/`lte`/`lt`).
    Range(NumericRange),
}

/// Slot diversity configuration applied to organic hits before pinning.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct DiversityConfig {
    /// Facet field name used to group hits (e.g., `"brand_id"`).
    pub field: String,
    /// Maximum number of organic hits sharing the same field value within `window`.
    pub max_per_window: usize,
    /// Top-window size over which diversity is enforced.
    pub window: usize,
}

/// Attribute-based deduplication / variant grouping configuration (Algolia `distinct` parity).
///
/// Unlike [`DiversityConfig`] (which only defers excess hits past a top window), `distinct`
/// permanently retains at most `max_per_group` highest-ranked documents per distinct attribute
/// value across the entire matched set and keeps `total_hits`, `facets`, and `facets_stats`
/// consistent with the deduplicated result set.
///
/// Deserializes from:
/// - `true` (`max_per_group = 1`) / `false` (`max_per_group = 0`, disabled)
/// - `0` (disabled) / `N` (`max_per_group = N`)
/// - `{ "field": "brand", "max_per_group": 1 }` (or `{ "attribute": "brand", "max": 2 }`)
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct DistinctConfig {
    /// Optional facet or Fast Field name used to group variants.
    /// When `None`, falls back to `Query::attribute_for_distinct` and then
    /// `IndexMetadata::attribute_for_distinct`.
    pub field: Option<String>,
    /// Maximum number of documents kept per unique attribute value (`0` disables distinct).
    pub max_per_group: usize,
}

impl DistinctConfig {
    /// Constructs a [`DistinctConfig`] keeping at most `max_per_group` hits per attribute value,
    /// inheriting the grouping field from `Query::attribute_for_distinct` or index metadata.
    #[must_use]
    pub const fn count(max_per_group: usize) -> Self {
        Self {
            field: None,
            max_per_group,
        }
    }

    /// Constructs a [`DistinctConfig`] explicitly grouping by `field` with cap `max_per_group`.
    #[must_use]
    pub fn on_field(field: impl Into<String>, max_per_group: usize) -> Self {
        Self {
            field: Some(field.into()),
            max_per_group,
        }
    }
}

impl Serialize for DistinctConfig {
    fn serialize<S>(&self, serializer: S) -> std::result::Result<S::Ok, S::Error>
    where
        S: serde::Serializer,
    {
        #[derive(Serialize)]
        struct DistinctObj<'a> {
            field: &'a str,
            max_per_group: usize,
        }

        if let Some(ref field) = self.field {
            DistinctObj {
                field,
                max_per_group: self.max_per_group,
            }
            .serialize(serializer)
        } else {
            serializer.serialize_u64(u64::try_from(self.max_per_group).unwrap_or(u64::MAX))
        }
    }
}

impl<'de> Deserialize<'de> for DistinctConfig {
    fn deserialize<D>(deserializer: D) -> std::result::Result<Self, D::Error>
    where
        D: serde::Deserializer<'de>,
    {
        #[derive(Deserialize)]
        #[serde(untagged)]
        enum RawDistinct {
            Bool(bool),
            Count(usize),
            Object {
                #[serde(default, alias = "attribute")]
                field: Option<String>,
                #[serde(default, alias = "max")]
                max_per_group: Option<usize>,
            },
        }

        match RawDistinct::deserialize(deserializer)? {
            RawDistinct::Bool(flag) => Ok(Self {
                field: None,
                max_per_group: usize::from(flag),
            }),
            RawDistinct::Count(n) => Ok(Self {
                field: None,
                max_per_group: n,
            }),
            RawDistinct::Object {
                field,
                max_per_group,
            } => Ok(Self {
                field,
                max_per_group: max_per_group.unwrap_or(1),
            }),
        }
    }
}

const fn default_limit() -> usize {
    DEFAULT_LIMIT
}

const fn default_facet_limit() -> usize {
    DEFAULT_FACET_LIMIT
}

const fn default_candidate_limit() -> usize {
    DEFAULT_CANDIDATE_LIMIT
}

const fn default_policy_max_query_bytes() -> usize {
    DEFAULT_POLICY_MAX_QUERY_BYTES
}

const fn default_policy_max_query_tokens() -> usize {
    DEFAULT_POLICY_MAX_QUERY_TOKENS
}

const fn default_policy_max_limit() -> usize {
    DEFAULT_POLICY_MAX_LIMIT
}

const fn default_policy_max_offset() -> usize {
    DEFAULT_POLICY_MAX_OFFSET
}

const fn default_policy_max_total_window() -> usize {
    DEFAULT_POLICY_MAX_TOTAL_WINDOW
}

const fn default_policy_max_candidate_limit() -> usize {
    DEFAULT_POLICY_MAX_CANDIDATE_LIMIT
}

const fn default_policy_max_facet_limit() -> usize {
    DEFAULT_POLICY_MAX_FACET_LIMIT
}

const fn default_policy_max_facets() -> usize {
    DEFAULT_POLICY_MAX_FACETS
}

const fn default_policy_max_filters() -> usize {
    DEFAULT_POLICY_MAX_FILTERS
}

const fn default_policy_max_filter_values() -> usize {
    DEFAULT_POLICY_MAX_FILTER_VALUES
}

const fn default_policy_max_pin_ids() -> usize {
    DEFAULT_POLICY_MAX_PIN_IDS
}

const fn default_policy_max_exclude_ids() -> usize {
    DEFAULT_POLICY_MAX_EXCLUDE_IDS
}

const fn default_policy_max_sorts() -> usize {
    DEFAULT_POLICY_MAX_SORTS
}

const fn default_policy_max_boosts() -> usize {
    DEFAULT_POLICY_MAX_BOOSTS
}

const fn default_policy_max_polygon_vertices() -> usize {
    DEFAULT_POLICY_MAX_POLYGON_VERTICES
}

const fn default_true() -> bool {
    true
}

/// Configurable anti-scraping and anti-DoS policy enforced before query execution.
///
/// Use [`SearchPolicy::default`] for balanced API / embedded app protection, or
/// [`SearchPolicy::strict_public`] for internet-facing search endpoints where bulk dataset
/// extraction, deep pagination, score-explain leakage, and custom HTML highlight tags must
/// be blocked.
///
/// Neither of them hides an attribute: set [`Self::allowed_attributes`] if the index has any that
/// callers must not see.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct SearchPolicy {
    /// Maximum UTF-8 byte length of `Query::q`.
    #[serde(default = "default_policy_max_query_bytes")]
    pub max_query_bytes: usize,
    /// Maximum number of normalized tokens parsed from `Query::q`.
    #[serde(default = "default_policy_max_query_tokens")]
    pub max_query_tokens: usize,
    /// Maximum page size (`Query::limit`).
    #[serde(default = "default_policy_max_limit")]
    pub max_limit: usize,
    /// Maximum pagination offset (`Query::offset`).
    #[serde(default = "default_policy_max_offset")]
    pub max_offset: usize,
    /// Maximum reachable result window (`offset + limit`) to prevent full-index scraping.
    #[serde(default = "default_policy_max_total_window")]
    pub max_total_window: usize,
    /// Maximum organic candidate pool size (`Query::candidate_limit`), which also rules out `0` for a
    /// pool without a limit.
    ///
    /// In an index without positions, a search may read the stored text of 100 times as many documents
    /// to find the phrases of `Query::q`.
    #[serde(default = "default_policy_max_candidate_limit")]
    pub max_candidate_limit: usize,
    /// Maximum facet buckets returned per field (`Query::facet_limit`).
    #[serde(default = "default_policy_max_facet_limit")]
    pub max_facet_limit: usize,
    /// Maximum number of facet fields requested in a single query.
    #[serde(default = "default_policy_max_facets")]
    pub max_facets: usize,
    /// Maximum number of filter clauses in `Query::filter`.
    #[serde(default = "default_policy_max_filters")]
    pub max_filters: usize,
    /// Maximum number of values inside a single `IN` filter clause, and of numeric comparisons in
    /// `Query::filter_expr` and `Query::filters` together.
    #[serde(default = "default_policy_max_filter_values")]
    pub max_filter_values: usize,
    /// Maximum number of `Query::pin` IDs.
    #[serde(default = "default_policy_max_pin_ids")]
    pub max_pin_ids: usize,
    /// Maximum number of `Query::exclude` IDs.
    #[serde(default = "default_policy_max_exclude_ids")]
    pub max_exclude_ids: usize,
    /// Maximum number of `Query::sort` clauses.
    #[serde(default = "default_policy_max_sorts")]
    pub max_sorts: usize,
    /// Maximum number of score adjustments: `Query::boost` fields, `Query::affinity` entries, and
    /// `Query::optional_filters` clauses together.
    #[serde(default = "default_policy_max_boosts")]
    pub max_boosts: usize,
    /// Maximum number of vertices in all `Query::inside_polygon` polygons together.
    #[serde(default = "default_policy_max_polygon_vertices")]
    pub max_polygon_vertices: usize,
    /// Whether browse-all queries are allowed: those without a word to search for, such as `""`, `"-"`,
    /// or only `-term` exclusions.
    #[serde(default = "default_true")]
    pub allow_empty_query: bool,
    /// Whether `Query::explain = true` (which exposes internal weights/rules) is allowed.
    #[serde(default = "default_true")]
    pub allow_explain: bool,
    /// Whether callers may override `highlight_pre_tag` / `highlight_post_tag`.
    #[serde(default = "default_true")]
    pub allow_custom_highlight_tags: bool,
    /// Optional allowlist of the attributes that callers may see. `None` lets them see every attribute.
    ///
    /// When `Some(list)`, wildcard `["*"]` expands strictly to `list`, and a query that names any
    /// other attribute is rejected with [`SiltError::InvalidQuery`], no matter what it would use it
    /// for: filters, facets, sorting, and boosts tell values as well as retrieving them does. An entry
    /// also covers what is nested in it, such as `author.name` for `author`. Geographic parameters
    /// need `_geoloc`.
    ///
    /// Words in the indexed text fields can still be found by searching for them.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub allowed_attributes: Option<Vec<String>>,
    /// Attributes besides [`Self::allowed_attributes`] that queries may use, although hits leave them
    /// out.
    ///
    /// This only shortens the hits. Facets, statistics, and scores tell the values of these attributes,
    /// so none of them may be secret.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub allowed_query_attributes: Option<Vec<String>>,
}

impl Default for SearchPolicy {
    fn default() -> Self {
        Self {
            max_query_bytes: DEFAULT_POLICY_MAX_QUERY_BYTES,
            max_query_tokens: DEFAULT_POLICY_MAX_QUERY_TOKENS,
            max_limit: DEFAULT_POLICY_MAX_LIMIT,
            max_offset: DEFAULT_POLICY_MAX_OFFSET,
            max_total_window: DEFAULT_POLICY_MAX_TOTAL_WINDOW,
            max_candidate_limit: DEFAULT_POLICY_MAX_CANDIDATE_LIMIT,
            max_facet_limit: DEFAULT_POLICY_MAX_FACET_LIMIT,
            max_facets: DEFAULT_POLICY_MAX_FACETS,
            max_filters: DEFAULT_POLICY_MAX_FILTERS,
            max_filter_values: DEFAULT_POLICY_MAX_FILTER_VALUES,
            max_pin_ids: DEFAULT_POLICY_MAX_PIN_IDS,
            max_exclude_ids: DEFAULT_POLICY_MAX_EXCLUDE_IDS,
            max_sorts: DEFAULT_POLICY_MAX_SORTS,
            max_boosts: DEFAULT_POLICY_MAX_BOOSTS,
            max_polygon_vertices: DEFAULT_POLICY_MAX_POLYGON_VERTICES,
            allow_empty_query: true,
            allow_explain: true,
            allow_custom_highlight_tags: true,
            allowed_attributes: None,
            allowed_query_attributes: None,
        }
    }
}

impl SearchPolicy {
    /// Returns a hardened policy suitable for public / internet-facing search endpoints.
    ///
    /// Caps pagination depth to 500 hits (`max_limit = 50`), blocks empty browse-all queries,
    /// disables `explain` score internals, and disallows custom HTML highlight tags.
    #[must_use]
    pub const fn strict_public() -> Self {
        Self {
            max_query_bytes: 256,
            max_query_tokens: 16,
            max_limit: 50,
            max_offset: 500,
            max_total_window: 500,
            max_candidate_limit: 1_000,
            max_facet_limit: 50,
            max_facets: 10,
            max_filters: 16,
            max_filter_values: 64,
            max_pin_ids: 20,
            max_exclude_ids: 50,
            max_sorts: 4,
            max_boosts: 32,
            max_polygon_vertices: 256,
            allow_empty_query: false,
            allow_explain: false,
            allow_custom_highlight_tags: false,
            allowed_attributes: None,
            allowed_query_attributes: None,
        }
    }

    /// Restricts the attributes that callers of this policy may see to `attributes`.
    #[must_use]
    pub fn with_allowed_attributes(mut self, attributes: Vec<String>) -> Self {
        self.allowed_attributes = Some(attributes);
        self
    }

    /// Lets queries use `attributes` too, although hits leave them out.
    #[must_use]
    pub fn with_allowed_query_attributes(mut self, attributes: Vec<String>) -> Self {
        self.allowed_query_attributes = Some(attributes);
        self
    }

    /// Checks that the attribute lists of this policy restrict what they seem to restrict.
    ///
    /// # Errors
    /// Returns [`SiltError::InvalidQuery`] if [`Self::allowed_query_attributes`] is set without
    /// [`Self::allowed_attributes`], or if either has an entry that is not the name of an attribute.
    pub fn validate(&self) -> Result<()> {
        if self.allowed_query_attributes.is_some() && self.allowed_attributes.is_none() {
            return Err(SiltError::InvalidQuery(
                "allowed_query_attributes has no effect without allowed_attributes".to_owned(),
            ));
        }
        let is_name = |entry: &String| !entry.is_empty() && entry != "*" && !entry.starts_with('-');
        if let Some(entry) = self.listed_attributes().find(|entry| !is_name(entry)) {
            return Err(SiltError::InvalidQuery(format!(
                "search policy cannot allow `{entry}`: list attributes by name, or set no list to allow all"
            )));
        }
        Ok(())
    }

    /// Returns whether queries may name `attribute`, be it to retrieve it, to filter or sort by it, or
    /// for anything else.
    #[must_use]
    pub fn allows_attribute(&self, attribute: &str) -> bool {
        self.allowed_attributes.is_none()
            || self
                .listed_attributes()
                .any(|entry| covers_attribute(entry, attribute))
    }

    /// Returns whether hits may contain the stored field `name`.
    #[must_use]
    pub fn returns_field(&self, name: &str) -> bool {
        let returned = self.allowed_attributes.as_ref();
        returned.is_none_or(|entries| entries.iter().any(|entry| entry == name))
    }

    fn listed_attributes(&self) -> impl Iterator<Item = &String> {
        let lists = [&self.allowed_attributes, &self.allowed_query_attributes];
        lists.into_iter().flatten().flatten()
    }

    /// Validates `query` against this policy and returns a constrained [`Query`] ready for
    /// execution.
    ///
    /// Prefer [`crate::Index::search_with_policy`], which also restricts what a query gets from the
    /// index without naming it.
    ///
    /// # Errors
    /// Returns [`SiltError::InvalidQuery`] if `query` violates any policy bound or attempts to
    /// access a disallowed capability or attribute.
    pub fn apply(&self, query: &Query) -> Result<Query> {
        let (constrained, _parsed) = self.apply_and_parse(query)?;
        Ok(constrained)
    }

    /// Like [`Self::apply`], but also returns the parsed query.
    pub(crate) fn apply_and_parse(&self, query: &Query) -> Result<(Query, ParsedQuery)> {
        self.validate()?;
        // Parsing takes time in proportion to these lengths.
        self.check_text_lengths(query)?;
        let mut parsed = query.parse()?;
        parsed.max_phrase_docs = u64::try_from(self.max_candidate_limit)
            .unwrap_or(u64::MAX)
            .saturating_mul(POLICY_PHRASE_DOCS_PER_CANDIDATE);
        self.check_query_text(query, &parsed.text)?;
        self.check_pagination_and_facets(query)?;
        self.check_filters_and_merchandising(query)?;
        self.check_filter_expressions(query, parsed.filters.as_ref())?;
        self.check_geo_parameters(query)?;
        self.check_output_capabilities(query)?;
        if self.allowed_attributes.is_some() {
            query.visit_attributes(parsed.filters.as_ref(), &mut |attribute| {
                self.require_attribute(attribute)
            })?;
        }

        let mut constrained = query.clone();
        if let Some(allowlist) = &self.allowed_attributes {
            if query.facet_stats.iter().any(|name| name == "*") {
                let listed = self.listed_attributes().cloned();
                constrained.facet_stats.retain(|name| name != "*");
                constrained.facet_stats.extend(listed);
            }
            if let Some(requested) = &query.attributes_to_retrieve {
                constrained.attributes_to_retrieve =
                    Some(constrain_attributes_with_allowlist(requested, allowlist)?);
            }
            if let Some(requested_hl) = &query.attributes_to_highlight {
                constrained.attributes_to_highlight = Some(constrain_attributes_with_allowlist(
                    requested_hl,
                    allowlist,
                )?);
            }
            if let Some(requested_snip) = &query.attributes_to_snippet {
                constrained.attributes_to_snippet = Some(
                    constrain_snippet_attributes_with_allowlist(requested_snip, allowlist)?,
                );
            }
        }
        Ok((constrained, parsed))
    }

    /// Fails if `attribute` is not public. The message is the same for one that the index does not
    /// have, because the difference would tell which hidden attributes exist.
    fn require_attribute(&self, attribute: &str) -> Result<()> {
        if self.allows_attribute(attribute) {
            return Ok(());
        }
        Err(SiltError::InvalidQuery(format!(
            "attribute `{attribute}` is not permitted by search policy"
        )))
    }

    fn check_text_lengths(&self, query: &Query) -> Result<()> {
        if query.q.len() > self.max_query_bytes {
            return Err(SiltError::InvalidQuery(format!(
                "query length {} exceeds policy max_query_bytes {}",
                query.q.len(),
                self.max_query_bytes
            )));
        }
        let max_filter_bytes = self.max_query_bytes.saturating_mul(4).max(1_024);
        if let Some(filters) = &query.filters
            && filters.len() > max_filter_bytes
        {
            return Err(SiltError::InvalidQuery(format!(
                "`filters` length {} exceeds policy limit {max_filter_bytes}",
                filters.len()
            )));
        }
        Ok(())
    }

    fn check_query_text(&self, query: &Query, text: &ParsedAdvancedQuery) -> Result<()> {
        // `"-"` and a lone `-term` leave no word to search for either, so they match every document
        // just like `""` does.
        if !self.allow_empty_query && text.positive_tokens.is_empty() {
            return Err(SiltError::InvalidQuery(
                "empty browse-all queries are disabled by search policy".to_owned(),
            ));
        }
        let word_sizes = [
            (
                "min_word_size_for_1_typo",
                query.min_word_size_for_1_typo,
                MIN_POLICY_WORD_SIZE_FOR_1_TYPO,
            ),
            (
                "min_word_size_for_2_typos",
                query.min_word_size_for_2_typos,
                MIN_POLICY_WORD_SIZE_FOR_2_TYPOS,
            ),
        ];
        for (name, requested, smallest) in word_sizes {
            if let Some(size) = requested
                && size < smallest
            {
                return Err(SiltError::InvalidQuery(format!(
                    "{name} {size} is below the policy minimum {smallest}"
                )));
            }
        }
        let tokens = tokenize_query(&query.q);
        if tokens.len() > self.max_query_tokens {
            return Err(SiltError::InvalidQuery(format!(
                "query token count {} exceeds policy max_query_tokens {}",
                tokens.len(),
                self.max_query_tokens
            )));
        }
        if query.optional_words.len() > self.max_query_tokens {
            return Err(SiltError::InvalidQuery(format!(
                "optional_words count {} exceeds policy max_query_tokens {}",
                query.optional_words.len(),
                self.max_query_tokens
            )));
        }
        if let Some(ref restricted) = query.restrict_searchable_attributes
            && restricted.len() > 32
        {
            return Err(SiltError::InvalidQuery(format!(
                "restrict_searchable_attributes count {} exceeds limit 32",
                restricted.len()
            )));
        }
        if query.disable_typo_tolerance_on_attributes.len() > 32 {
            return Err(SiltError::InvalidQuery(format!(
                "disable_typo_tolerance_on_attributes count {} exceeds limit 32",
                query.disable_typo_tolerance_on_attributes.len()
            )));
        }
        if query.query_languages.len() > 16 {
            return Err(SiltError::InvalidQuery(format!(
                "query_languages count {} exceeds limit 16",
                query.query_languages.len()
            )));
        }
        Ok(())
    }

    fn check_pagination_and_facets(&self, query: &Query) -> Result<()> {
        if query.limit > self.max_limit {
            return Err(SiltError::InvalidQuery(format!(
                "limit {} exceeds policy max_limit {}",
                query.limit, self.max_limit
            )));
        }
        if query.offset > self.max_offset {
            return Err(SiltError::InvalidQuery(format!(
                "offset {} exceeds policy max_offset {}",
                query.offset, self.max_offset
            )));
        }
        let window_end = query.offset.checked_add(query.limit).ok_or_else(|| {
            SiltError::InvalidQuery("offset + limit arithmetic overflow".to_owned())
        })?;
        if window_end > self.max_total_window {
            return Err(SiltError::InvalidQuery(format!(
                "pagination window (offset + limit = {window_end}) exceeds policy max_total_window {}",
                self.max_total_window
            )));
        }
        // `0` puts every match into the pool, so it is the largest value instead of the smallest.
        let candidates = match query.candidate_limit {
            0 => usize::MAX,
            limit => limit,
        };
        if candidates > self.max_candidate_limit {
            return Err(SiltError::InvalidQuery(format!(
                "candidate_limit {} exceeds policy max_candidate_limit {}",
                query.candidate_limit, self.max_candidate_limit
            )));
        }
        if query.sort.len() > self.max_sorts {
            return Err(SiltError::InvalidQuery(format!(
                "sort clause count {} exceeds policy max_sorts {}",
                query.sort.len(),
                self.max_sorts
            )));
        }
        if query.facet_limit > self.max_facet_limit {
            return Err(SiltError::InvalidQuery(format!(
                "facet_limit {} exceeds policy max_facet_limit {}",
                query.facet_limit, self.max_facet_limit
            )));
        }
        if query.facets.len() > self.max_facets {
            return Err(SiltError::InvalidQuery(format!(
                "facet field count {} exceeds policy max_facets {}",
                query.facets.len(),
                self.max_facets
            )));
        }
        if query.facet_stats.len() > self.max_facets {
            return Err(SiltError::InvalidQuery(format!(
                "facet_stats field count {} exceeds policy max_facets {}",
                query.facet_stats.len(),
                self.max_facets
            )));
        }
        if query.rating_facets.len() > self.max_facets {
            return Err(SiltError::InvalidQuery(format!(
                "rating_facets field count {} exceeds policy max_facets {}",
                query.rating_facets.len(),
                self.max_facets
            )));
        }
        if let Some(fq) = &query.facet_query
            && fq.len() > self.max_query_bytes
        {
            return Err(SiltError::InvalidQuery(format!(
                "facet_query length {} exceeds policy max_query_bytes {}",
                fq.len(),
                self.max_query_bytes
            )));
        }
        Ok(())
    }

    fn check_filters_and_merchandising(&self, query: &Query) -> Result<()> {
        if query.filter.len() > self.max_filters {
            return Err(SiltError::InvalidQuery(format!(
                "filter clause count {} exceeds policy max_filters {}",
                query.filter.len(),
                self.max_filters
            )));
        }
        for (field, pred) in &query.filter {
            let count = match pred {
                FilterPredicate::In(vals) => vals.len(),
                FilterPredicate::InStrings(vals) => vals.len(),
                FilterPredicate::Range(_) => 0,
            };
            if count > self.max_filter_values {
                return Err(SiltError::InvalidQuery(format!(
                    "filter `{field}` has {count} values, exceeding policy max_filter_values {}",
                    self.max_filter_values
                )));
            }
        }
        if query.optional_filters.len() > self.max_filters {
            return Err(SiltError::InvalidQuery(format!(
                "optional_filters group count {} exceeds policy max_filters {}",
                query.optional_filters.len(),
                self.max_filters
            )));
        }
        // Every match can have to try each of these, so what counts is their number over all groups.
        let boosts = query.optional_filters.iter().fold(
            query.boost.len().saturating_add(query.affinity.len()),
            |count, group| count.saturating_add(group.filters.len()),
        );
        if boosts > self.max_boosts {
            return Err(SiltError::InvalidQuery(format!(
                "boost, affinity, and optional_filters have {boosts} entries, exceeding policy max_boosts {}",
                self.max_boosts
            )));
        }
        if query.pin.len() > self.max_pin_ids {
            return Err(SiltError::InvalidQuery(format!(
                "pin count {} exceeds policy max_pin_ids {}",
                query.pin.len(),
                self.max_pin_ids
            )));
        }
        if query.exclude.len() > self.max_exclude_ids {
            return Err(SiltError::InvalidQuery(format!(
                "exclude count {} exceeds policy max_exclude_ids {}",
                query.exclude.len(),
                self.max_exclude_ids
            )));
        }
        if query.rule_contexts.len() > self.max_filters {
            return Err(SiltError::InvalidQuery(format!(
                "rule_contexts count {} exceeds policy max_filters {}",
                query.rule_contexts.len(),
                self.max_filters
            )));
        }
        Ok(())
    }

    fn check_filter_expressions(
        &self,
        query: &Query,
        parsed_filters: Option<&FilterExpr>,
    ) -> Result<()> {
        let mut size = FilterSize::default();
        for expr in query.filter_expr.iter().chain(parsed_filters) {
            size.add(expr);
        }
        let max_nodes = self.max_filters.saturating_mul(self.max_filter_values);
        let limits = [
            ("predicate", size.predicates, max_nodes),
            ("AND/OR/NOT", size.operators, max_nodes),
            (
                "numeric comparison",
                size.numeric_predicates,
                self.max_filter_values,
            ),
        ];
        for (kind, count, limit) in limits {
            if count > limit {
                return Err(SiltError::InvalidQuery(format!(
                    "filter expression {kind} count {count} exceeds policy limit {limit}"
                )));
            }
        }
        Ok(())
    }

    fn check_geo_parameters(&self, query: &Query) -> Result<()> {
        if query.inside_bounding_box.len() > MAX_GEO_BOUNDING_BOXES {
            return Err(SiltError::InvalidQuery(format!(
                "inside_bounding_box count {} exceeds limit {MAX_GEO_BOUNDING_BOXES}",
                query.inside_bounding_box.len()
            )));
        }
        if query.inside_polygon.len() > MAX_GEO_POLYGONS {
            return Err(SiltError::InvalidQuery(format!(
                "inside_polygon count {} exceeds limit {MAX_GEO_POLYGONS}",
                query.inside_polygon.len()
            )));
        }
        let polygons = query.inside_polygon.iter();
        let vertices = polygons.fold(0_usize, |sum, polygon| {
            sum.saturating_add(polygon.points.len())
        });
        if vertices > self.max_polygon_vertices {
            return Err(SiltError::InvalidQuery(format!(
                "inside_polygon vertex count {vertices} exceeds policy max_polygon_vertices {}",
                self.max_polygon_vertices
            )));
        }
        if let Some(AroundPrecision::Ranges(ranges)) = &query.around_precision
            && ranges.len() > MAX_AROUND_PRECISION_RANGES
        {
            return Err(SiltError::InvalidQuery(format!(
                "around_precision range count {} exceeds limit {MAX_AROUND_PRECISION_RANGES}",
                ranges.len()
            )));
        }
        Ok(())
    }

    fn check_output_capabilities(&self, query: &Query) -> Result<()> {
        if !self.allow_explain && (query.explain || query.get_ranking_info) {
            return Err(SiltError::InvalidQuery(
                "explain/ranking info is disabled by search policy".to_owned(),
            ));
        }
        if !self.allow_custom_highlight_tags
            && (query.highlight_pre_tag.is_some() || query.highlight_post_tag.is_some())
        {
            return Err(SiltError::InvalidQuery(
                "custom highlight tags are disabled by search policy".to_owned(),
            ));
        }
        if let Some(tag) = &query.highlight_pre_tag
            && tag.len() > MAX_HIGHLIGHT_TAG_BYTES
        {
            return Err(SiltError::InvalidQuery(format!(
                "highlight_pre_tag exceeds {MAX_HIGHLIGHT_TAG_BYTES} bytes"
            )));
        }
        if let Some(tag) = &query.highlight_post_tag
            && tag.len() > MAX_HIGHLIGHT_TAG_BYTES
        {
            return Err(SiltError::InvalidQuery(format!(
                "highlight_post_tag exceeds {MAX_HIGHLIGHT_TAG_BYTES} bytes"
            )));
        }
        if let Some(ellipsis) = &query.snippet_ellipsis_text
            && ellipsis.len() > MAX_HIGHLIGHT_TAG_BYTES
        {
            return Err(SiltError::InvalidQuery(format!(
                "snippet_ellipsis_text exceeds {MAX_HIGHLIGHT_TAG_BYTES} bytes"
            )));
        }
        // Every field of every hit is looked up in these lists.
        let returned = [
            ("attributes_to_retrieve", &query.attributes_to_retrieve),
            ("attributes_to_highlight", &query.attributes_to_highlight),
            ("attributes_to_snippet", &query.attributes_to_snippet),
        ];
        for (name, attributes) in returned {
            let count = attributes.as_ref().map_or(0, Vec::len);
            if count > MAX_RETURNED_ATTRIBUTES {
                return Err(SiltError::InvalidQuery(format!(
                    "{name} count {count} exceeds limit {MAX_RETURNED_ATTRIBUTES}"
                )));
            }
        }
        Ok(())
    }
}

/// Structured search query matching `docs/query-spec.md`.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[expect(
    clippy::struct_excessive_bools,
    reason = "Query mirrors independent JSON boolean flags in docs/query-spec.md"
)]
pub struct Query {
    /// Free-text query string (may be empty for pure filter/browse queries).
    #[serde(default)]
    pub q: String,
    /// Per-field facet membership and numeric range filters.
    #[serde(default)]
    pub filter: BTreeMap<String, FilterPredicate>,
    /// Optional structured boolean filter AST (`AND` / `OR` / `NOT` / facet / numeric predicates),
    /// combined with [`Query::filter`] and [`Query::filters`] via logical `AND`.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub filter_expr: Option<FilterExpr>,
    /// Optional Algolia-compatible boolean filter expression string (e.g.
    /// `"brand:Apple AND NOT status:sold AND (price < 5000 OR sale:true)"`), combined with
    /// [`Query::filter`] and [`Query::filter_expr`] via logical `AND`.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub filters: Option<String>,
    /// Optional soft-boosting filter groups (Algolia `optionalFilters` parity).
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub optional_filters: Vec<OptionalFilterGroup>,
    /// When `true`, matching clauses inside an `optional_filters` OR group sum their scores
    /// instead of taking the maximum (Algolia `sumOrFiltersScores` parity).
    #[serde(default)]
    pub sum_or_filters_scores: bool,
    /// Facet field names to aggregate counts for.
    #[serde(default)]
    pub facets: Vec<String>,
    /// Numeric Fast Field names to compute query-scoped summary statistics (`min`, `max`, `avg`,
    /// `sum`) over the matched document set. Pass `["*"]` for all user-defined Fast Fields.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub facet_stats: Vec<String>,
    /// Maximum number of buckets returned per facet field.
    #[serde(default = "default_facet_limit")]
    pub facet_limit: usize,
    /// Optional substring query applied to facet bucket labels/values BEFORE truncating to
    /// `facet_limit` (NFKC + lowercase + Katakana-to-Hiragana folded, used by `searchForFacetValues`).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub facet_query: Option<String>,
    /// Sort order applied to facet value buckets before `facet_limit` truncation
    /// (`"count"` default or `"alpha"`).
    #[serde(default)]
    pub sort_facet_values_by: FacetSortOrder,
    /// Optional numeric Fast Fields or integer facets to aggregate cumulative `>= N` star counts
    /// for `InstantSearch` `ratingMenu` (`1..=max`, default `max = 5`).
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub rating_facets: Vec<RatingFacetSpec>,
    /// Optional explicit sort order (e.g., `["price_yen:asc", "_score:desc"]`).
    ///
    /// When empty, hits are ordered by relevance + merchandising score descending.
    #[serde(default)]
    pub sort: Vec<SortSpec>,
    /// Fast Field business boosts (`field_name -> weight`).
    #[serde(default)]
    pub boost: BTreeMap<String, f64>,
    /// Query-time user affinity boosts (`"field:value" -> additive boost`).
    #[serde(default)]
    pub affinity: BTreeMap<String, f64>,
    /// Optional top-window diversity constraint.
    #[serde(default)]
    pub diversity: Option<DiversityConfig>,
    /// Optional attribute-based deduplication / variant grouping (`distinct: true | 1 | N` or
    /// `{ "field": "...", "max_per_group": N }`), distinct from top-window [`Self::diversity`].
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub distinct: Option<DistinctConfig>,
    /// Optional per-query override for the grouping attribute used by [`Self::distinct`] (when
    /// omitted, falls back to `IndexMetadata::attribute_for_distinct`).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub attribute_for_distinct: Option<String>,
    /// External document IDs pinned to the top in declared order.
    #[serde(default)]
    pub pin: Vec<i64>,
    /// External document IDs unconditionally excluded (overrides `pin` and organic hits).
    #[serde(default)]
    pub exclude: Vec<i64>,
    /// When `true`, pinned IDs bypass mandatory `filter` predicates (still respecting `exclude`).
    #[serde(default)]
    pub pin_ignore_filters: bool,
    /// Maximum number of hits returned in this page.
    #[serde(default = "default_limit")]
    pub limit: usize,
    /// Zero-based pagination offset.
    #[serde(default)]
    pub offset: usize,
    /// Maximum organic candidate pool size considered for re-ranking.
    #[serde(default = "default_candidate_limit")]
    pub candidate_limit: usize,
    /// When `true`, populate per-hit [`ScoreExplain`] breakdowns.
    #[serde(default)]
    pub explain: bool,
    /// Optional stored field names to include in each [`SearchHit::fields`] (`["*"]` returns all;
    /// prefix with `"-field"` to exclude specific attributes).
    #[serde(default)]
    pub attributes_to_retrieve: Option<Vec<String>>,
    /// Optional stored field names (or dot paths such as `"author.name"`) to include in
    /// highlighting (`["*"]` highlights all, `[]` highlights none, `"-field"` excludes).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub attributes_to_highlight: Option<Vec<String>>,
    /// When `true`, highlight matched terms in stored fields inside [`SearchHit::highlights`] and
    /// [`SearchHit::highlight_result`].
    #[serde(default)]
    pub highlight: bool,
    /// Opening tag inserted before highlighted terms (defaults to `"<em>"`).
    #[serde(default)]
    pub highlight_pre_tag: Option<String>,
    /// Closing tag inserted after highlighted terms (defaults to `"</em>"`).
    #[serde(default)]
    pub highlight_post_tag: Option<String>,
    /// Optional stored field specs for snippet extraction (e.g. `["description:20", "author.bio:12"]`,
    /// `["*:15"]`, or `"-field"` exclusions; defaults to 10 words when `:N` is omitted).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub attributes_to_snippet: Option<Vec<String>>,
    /// Ellipsis text inserted around truncated snippet boundaries (defaults to `"…"`).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub snippet_ellipsis_text: Option<String>,
    /// Optional subset of indexed `[[fields.text]]` names to restrict BM25F matching & scoring to.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub restrict_searchable_attributes: Option<Vec<String>>,
    /// Per-query typo tolerance mode (`true`, `false`, `"min"`, or `"strict"`).
    #[serde(default)]
    pub typo_tolerance: TypoToleranceMode,
    /// Minimum character length for 1-typo matching (defaults to `4`).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub min_word_size_for_1_typo: Option<usize>,
    /// Minimum character length for 2-typo matching (defaults to `8`).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub min_word_size_for_2_typos: Option<usize>,
    /// Indexed text field names where typo tolerance (`Typo1`/`Typo2`) is disabled.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub disable_typo_tolerance_on_attributes: Vec<String>,
    /// Prefix matching policy across query tokens (`"prefixLast"`, `"prefixAll"`, `"prefixNone"`).
    #[serde(default)]
    pub query_type: QueryType,
    /// When `true`, all non-optional query tokens must match a document (`AND` semantics).
    /// Also enabled automatically when `remove_words_if_no_results` or `optional_words` is set.
    #[serde(default)]
    pub match_all_terms: bool,
    /// Fallback strategy when a multi-token `AND` query matches zero documents
    /// (`"none"`, `"lastWords"`, `"firstWords"`, `"allOptional"`).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub remove_words_if_no_results: Option<RemoveWordsIfNoResults>,
    /// Query tokens treated as optional even when multi-token `AND` matching is enabled.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub optional_words: Vec<String>,
    /// Whether index synonyms are expanded for this query (defaults to `true`).
    #[serde(default = "default_true")]
    pub enable_synonyms: bool,
    /// Whether index merchandising rules are evaluated for this query (defaults to `true`).
    #[serde(default = "default_true")]
    pub enable_rules: bool,
    /// Optional rule context identifiers (Algolia `ruleContexts` / `queryRuleContext` parity).
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub rule_contexts: Vec<String>,
    /// When `true`, populate per-hit [`RankingInfo`] (`_rankingInfo`) diagnostics.
    #[serde(default)]
    pub get_ranking_info: bool,
    /// When `true`, generate a 32-character hexadecimal `query_id` (`queryID`) on the response.
    #[serde(default)]
    pub click_analytics: bool,
    /// When `true`, describe the search in [`SearchResponse::log_record`] for a search log.
    #[serde(default)]
    pub log_record: bool,
    /// Optional center coordinates for geographic distance ranking & radius filtering
    /// (Algolia `aroundLatLng` parity).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub around_lat_lng: Option<GeoPoint>,
    /// Optional maximum radius in meters (or `"all"`) around [`Self::around_lat_lng`]
    /// (Algolia `aroundRadius` parity).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub around_radius: Option<AroundRadius>,
    /// Optional distance quantization precision in meters or step ranges
    /// (Algolia `aroundPrecision` parity).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub around_precision: Option<AroundPrecision>,
    /// Optional minimum radius in meters when [`Self::around_lat_lng`] is set and
    /// [`Self::around_radius`] is omitted (Algolia `minimumAroundRadius` parity).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub minimum_around_radius: Option<u64>,
    /// Optional bounding box filters (`OR`-ed across boxes; Algolia `insideBoundingBox` parity).
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub inside_bounding_box: Vec<GeoBoundingBox>,
    /// Optional polygon filters (`OR`-ed across polygons; Algolia `insidePolygon` parity).
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub inside_polygon: Vec<GeoPolygon>,
    /// When `true`, parse Algolia `advancedSyntax` (`"exact phrase"` and `-term` exclusions).
    #[serde(default)]
    pub advanced_syntax: bool,
    /// Optional relevance strictness threshold (`0..=100`) applied to virtual-replica sorted
    /// queries (Algolia `relevantSort` / `relevancyStrictness` parity).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub relevancy_strictness: Option<u32>,
    /// Per-query stop-word removal toggle (`false`, `true`, or `["en", "ja"]`; Algolia
    /// `removeStopWords` parity).
    #[serde(default, skip_serializing_if = "language_option_is_disabled")]
    pub remove_stop_words: LanguageOption,
    /// Per-query singular/plural and Japanese orthographic variant expansion (`false`, `true`, or
    /// `["en", "ja"]`; Algolia `ignorePlurals` parity).
    #[serde(default, skip_serializing_if = "language_option_is_disabled")]
    pub ignore_plurals: LanguageOption,
    /// ISO 639-1 language codes applied when `remove_stop_words` or `ignore_plurals` is `true`
    /// (Algolia `queryLanguages` parity; defaults to `["en", "ja"]` when empty).
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub query_languages: Vec<String>,
}

/// A valid [`Query`] whose texts are parsed, so that neither has to be done again.
#[derive(Debug)]
pub(crate) struct ParsedQuery {
    /// Syntax tree of [`Query::filters`].
    pub(crate) filters: Option<FilterExpr>,
    /// Words and phrases of [`Query::q`].
    pub(crate) text: ParsedAdvancedQuery,
    /// Most documents whose stored text may be read to find the phrases.
    pub(crate) max_phrase_docs: u64,
}

const fn language_option_is_disabled(opt: &LanguageOption) -> bool {
    !opt.is_enabled()
}

impl Default for Query {
    fn default() -> Self {
        Self {
            q: String::new(),
            filter: BTreeMap::new(),
            filter_expr: None,
            filters: None,
            optional_filters: Vec::new(),
            sum_or_filters_scores: false,
            facets: Vec::new(),
            facet_stats: Vec::new(),
            facet_limit: DEFAULT_FACET_LIMIT,
            facet_query: None,
            sort_facet_values_by: FacetSortOrder::Count,
            rating_facets: Vec::new(),
            sort: Vec::new(),
            boost: BTreeMap::new(),
            affinity: BTreeMap::new(),
            diversity: None,
            distinct: None,
            attribute_for_distinct: None,
            pin: Vec::new(),
            exclude: Vec::new(),
            pin_ignore_filters: false,
            limit: DEFAULT_LIMIT,
            offset: 0,
            candidate_limit: DEFAULT_CANDIDATE_LIMIT,
            explain: false,
            attributes_to_retrieve: None,
            attributes_to_highlight: None,
            highlight: false,
            highlight_pre_tag: None,
            highlight_post_tag: None,
            attributes_to_snippet: None,
            snippet_ellipsis_text: None,
            restrict_searchable_attributes: None,
            typo_tolerance: TypoToleranceMode::True,
            min_word_size_for_1_typo: None,
            min_word_size_for_2_typos: None,
            disable_typo_tolerance_on_attributes: Vec::new(),
            query_type: QueryType::PrefixLast,
            match_all_terms: false,
            remove_words_if_no_results: None,
            optional_words: Vec::new(),
            enable_synonyms: true,
            enable_rules: true,
            rule_contexts: Vec::new(),
            get_ranking_info: false,
            click_analytics: false,
            log_record: false,
            around_lat_lng: None,
            around_radius: None,
            around_precision: None,
            minimum_around_radius: None,
            inside_bounding_box: Vec::new(),
            inside_polygon: Vec::new(),
            advanced_syntax: false,
            relevancy_strictness: None,
            remove_stop_words: LanguageOption::Disabled,
            ignore_plurals: LanguageOption::Disabled,
            query_languages: Vec::new(),
        }
    }
}

impl Query {
    /// Parses a JSON string into a validated [`Query`].
    ///
    /// # Errors
    /// Returns [`SiltError::InvalidQuery`] on JSON syntax errors or invalid parameter values.
    pub fn from_json_str(input: &str) -> Result<Self> {
        // Index metadata is parsed from bytes and shares types with queries. Parsing both the same way
        // compiles those types once.
        let query: Self = serde_json::from_slice(input.as_bytes())
            .map_err(|err| SiltError::InvalidQuery(format!("JSON parse error: {err}")))?;
        query.validate()?;
        Ok(query)
    }

    /// Validates query invariants (finite weights, well-formed affinity keys, valid diversity).
    ///
    /// # Errors
    /// Returns [`SiltError::InvalidQuery`] if any field violates query invariants.
    pub fn validate(&self) -> Result<()> {
        self.validate_and_parse_filters().map(drop)
    }

    /// Validates and parses this query.
    pub(crate) fn parse(&self) -> Result<ParsedQuery> {
        Ok(ParsedQuery {
            filters: self.validate_and_parse_filters()?,
            text: self.parse_text(),
            max_phrase_docs: u64::MAX,
        })
    }

    fn parse_text(&self) -> ParsedAdvancedQuery {
        let mut parsed = if self.advanced_syntax {
            parse_advanced_query(&self.q)
        } else {
            ParsedAdvancedQuery {
                positive_tokens: plain_query_tokens(&self.q),
                ..ParsedAdvancedQuery::default()
            }
        };
        let stop_langs = self.remove_stop_words.resolve(&self.query_languages);
        if stop_langs.any() {
            parsed.positive_tokens = apply_stop_word_removal(
                &parsed.positive_tokens,
                !parsed.phrases.is_empty(),
                stop_langs,
            );
        }
        parsed
    }

    /// Calls `visit` with every attribute this query names and stops at the first error. The lists of
    /// attributes to return are left out, and `parsed_filters` is what [`Self::filters`] was parsed to.
    fn visit_attributes(
        &self,
        parsed_filters: Option<&FilterExpr>,
        visit: &mut dyn FnMut(&str) -> Result<()>,
    ) -> Result<()> {
        // There is no `..`, so that a new field does not compile before it is clear if it names any.
        let Self {
            filter,
            filter_expr,
            optional_filters,
            facets,
            facet_stats,
            rating_facets,
            sort,
            boost,
            affinity,
            diversity,
            distinct,
            attribute_for_distinct,
            restrict_searchable_attributes,
            disable_typo_tolerance_on_attributes,
            // `parsed_filters` has the names in it.
            filters: _,
            // `has_geo_params` covers the location, which the other parameters need.
            around_lat_lng: _,
            around_radius: _,
            around_precision: _,
            minimum_around_radius: _,
            inside_bounding_box: _,
            inside_polygon: _,
            // Returned attributes.
            attributes_to_retrieve: _,
            attributes_to_highlight: _,
            attributes_to_snippet: _,
            // No attributes.
            q: _,
            sum_or_filters_scores: _,
            facet_limit: _,
            facet_query: _,
            sort_facet_values_by: _,
            pin: _,
            exclude: _,
            pin_ignore_filters: _,
            limit: _,
            offset: _,
            candidate_limit: _,
            explain: _,
            highlight: _,
            highlight_pre_tag: _,
            highlight_post_tag: _,
            snippet_ellipsis_text: _,
            typo_tolerance: _,
            min_word_size_for_1_typo: _,
            min_word_size_for_2_typos: _,
            query_type: _,
            match_all_terms: _,
            remove_words_if_no_results: _,
            optional_words: _,
            enable_synonyms: _,
            enable_rules: _,
            rule_contexts: _,
            get_ranking_info: _,
            click_analytics: _,
            log_record: _,
            advanced_syntax: _,
            relevancy_strictness: _,
            remove_stop_words: _,
            ignore_plurals: _,
            query_languages: _,
        } = self;

        for expr in filter_expr.iter().chain(parsed_filters) {
            expr.visit_attributes(visit)?;
        }
        for key in affinity.keys() {
            visit(parse_affinity_key(key)?.0)?;
        }
        if self.has_geo_params() {
            visit(GEO_ATTRIBUTE)?;
        }
        for spec in sort {
            match spec.field.as_str() {
                "_score" => {}
                "_geo" => visit(GEO_ATTRIBUTE)?,
                field => visit(field)?,
            }
        }
        let distinct = distinct.iter().filter_map(|config| config.field.as_deref());
        for field in distinct.chain(attribute_for_distinct.as_deref()) {
            visit(field.trim())?;
        }
        let searched = restrict_searchable_attributes.iter().flatten();
        let with_wildcard = facet_stats.iter().chain(searched);
        let optional = optional_filters.iter().flat_map(|group| &group.filters);
        (filter.keys().chain(boost.keys()))
            .chain(facets)
            .chain(disable_typo_tolerance_on_attributes)
            .chain(rating_facets.iter().map(|spec| &spec.field))
            .chain(diversity.iter().map(|config| &config.field))
            .chain(optional.map(|clause| &clause.field))
            .chain(with_wildcard.filter(|field| *field != "*"))
            .try_for_each(|field| visit(field))
    }

    /// Like [`Self::validate`], but returns what [`Self::filters`] was parsed to.
    fn validate_and_parse_filters(&self) -> Result<Option<FilterExpr>> {
        for (field, predicate) in &self.filter {
            if let FilterPredicate::Range(range) = predicate {
                range.validate(field)?;
            }
        }
        if let Some(expr) = &self.filter_expr {
            expr.validate()?;
        }
        let parsed_filters = match &self.filters {
            Some(raw_filters) => parse_algolia_filters(raw_filters)?,
            None => None,
        };
        for group in &self.optional_filters {
            group.validate()?;
        }
        for spec in &self.sort {
            if spec.field.trim().is_empty() {
                return Err(SiltError::InvalidQuery(
                    "sort field name must not be empty".to_owned(),
                ));
            }
        }
        for (field, &weight) in &self.boost {
            if !weight.is_finite() {
                return Err(SiltError::InvalidQuery(format!(
                    "boost weight for `{field}` must be finite"
                )));
            }
        }
        for (key, &weight) in &self.affinity {
            if !weight.is_finite() {
                return Err(SiltError::InvalidQuery(format!(
                    "affinity weight for `{key}` must be finite"
                )));
            }
            let _parsed = parse_affinity_key(key)?;
        }
        if let Some(div) = &self.diversity {
            if div.field.trim().is_empty() {
                return Err(SiltError::InvalidQuery(
                    "diversity.field must not be empty".to_owned(),
                ));
            }
            if div.window > 0 && div.max_per_window == 0 {
                return Err(SiltError::InvalidQuery(
                    "diversity.max_per_window must be >= 1 when window > 0".to_owned(),
                ));
            }
        }
        if let Some(dist) = &self.distinct
            && let Some(ref field) = dist.field
            && field.trim().is_empty()
        {
            return Err(SiltError::InvalidQuery(
                "distinct.field must not be empty".to_owned(),
            ));
        }
        if let Some(ref attr) = self.attribute_for_distinct
            && attr.trim().is_empty()
        {
            return Err(SiltError::InvalidQuery(
                "attribute_for_distinct must not be empty".to_owned(),
            ));
        }
        if self.min_word_size_for_1_typo == Some(0) {
            return Err(SiltError::InvalidQuery(
                "min_word_size_for_1_typo must be >= 1".to_owned(),
            ));
        }
        if self.min_word_size_for_2_typos == Some(0) {
            return Err(SiltError::InvalidQuery(
                "min_word_size_for_2_typos must be >= 1".to_owned(),
            ));
        }
        self.validate_geo_and_ratings()?;
        Ok(parsed_filters)
    }

    fn validate_geo_and_ratings(&self) -> Result<()> {
        for spec in &self.rating_facets {
            if spec.field.trim().is_empty() {
                return Err(SiltError::InvalidQuery(
                    "rating_facets field name must not be empty".to_owned(),
                ));
            }
            if spec.max == 0 || spec.max > MAX_RATING_FACET_STARS {
                return Err(SiltError::InvalidQuery(format!(
                    "rating_facets `{}` max {} must be in 1..={MAX_RATING_FACET_STARS}",
                    spec.field, spec.max
                )));
            }
        }
        if let Some(pt) = self.around_lat_lng {
            pt.validate()?;
        }
        if let Some(ref prec) = self.around_precision {
            prec.validate()?;
        }
        for bbox in &self.inside_bounding_box {
            bbox.validate()?;
        }
        for poly in &self.inside_polygon {
            poly.validate()?;
        }
        if self.sort.iter().any(|s| s.field == "_geo") && self.around_lat_lng.is_none() {
            return Err(SiltError::InvalidQuery(
                "sorting by `_geo` requires `around_lat_lng`".to_owned(),
            ));
        }
        if let Some(strictness) = self.relevancy_strictness
            && strictness > 100
        {
            return Err(SiltError::InvalidQuery(format!(
                "relevancy_strictness {strictness} must be in 0..=100"
            )));
        }
        Ok(())
    }

    /// Returns `true` when `query.sort` has a non-`_score` primary sort clause (virtual replica).
    #[must_use]
    pub fn has_virtual_replica_sort(&self) -> bool {
        self.sort.first().is_some_and(|spec| spec.field != "_score")
    }

    /// Returns `true` when any geographic filter or `around_lat_lng` ranking parameter is present.
    #[must_use]
    pub const fn has_geo_params(&self) -> bool {
        self.around_lat_lng.is_some()
            || !self.inside_bounding_box.is_empty()
            || !self.inside_polygon.is_empty()
    }

    /// Returns `true` when geographic parameters require filtering out documents without coordinates
    /// or outside a spatial boundary (`inside_bounding_box`, `inside_polygon`, numeric
    /// `around_radius`, or `minimum_around_radius`).
    #[must_use]
    pub const fn has_geo_filter(&self) -> bool {
        if !self.inside_bounding_box.is_empty() || !self.inside_polygon.is_empty() {
            return true;
        }
        if self.around_lat_lng.is_some() {
            return match self.around_radius {
                Some(AroundRadius::Meters(_)) => true,
                Some(AroundRadius::All) => false,
                None => self.minimum_around_radius.is_some(),
            };
        }
        false
    }

    /// Returns `true` when multi-token `AND` matching semantics are active for this query.
    #[must_use]
    pub const fn uses_and_matching(&self) -> bool {
        self.match_all_terms
            || self.remove_words_if_no_results.is_some()
            || !self.optional_words.is_empty()
    }

    /// Resolves the effective `(field_name, max_per_group)` distinct configuration against an
    /// optional index-level default `attribute_for_distinct`.
    ///
    /// Returns `None` when `distinct` is unset, `max_per_group == 0`, or no attribute name is
    /// configured on either the query or the index.
    #[must_use]
    pub fn resolve_distinct<'a>(
        &'a self,
        index_default_attr: Option<&'a str>,
    ) -> Option<(&'a str, usize)> {
        let cfg = self.distinct.as_ref()?;
        if cfg.max_per_group == 0 {
            return None;
        }
        let field = cfg
            .field
            .as_deref()
            .or(self.attribute_for_distinct.as_deref())
            .or(index_default_attr)?;
        let trimmed = field.trim();
        (!trimmed.is_empty()).then_some((trimmed, cfg.max_per_group))
    }
}

/// Returns whether an `entry` of an allowlist stands for `attribute`, which it also does if `attribute`
/// is nested in it.
fn covers_attribute(entry: &str, attribute: &str) -> bool {
    attribute
        .strip_prefix(entry)
        .is_some_and(|rest| rest.is_empty() || rest.starts_with('.'))
}

/// Constrains an attribute list (`["*"]`, `["title"]`, `["*", "-secret"]`, `["author.name"]`)
/// against a [`SearchPolicy::allowed_attributes`] allowlist.
fn constrain_attributes_with_allowlist(
    requested: &[String],
    allowlist: &[String],
) -> Result<Vec<String>> {
    if requested.is_empty() {
        return Ok(Vec::new());
    }
    let mut positives = Vec::new();
    let mut exclusions = Vec::new();
    let mut has_wildcard = false;

    for raw in requested {
        if raw == "*" {
            has_wildcard = true;
        } else if let Some(excluded) = raw.strip_prefix('-') {
            if !excluded.is_empty() {
                exclusions.push(excluded);
            }
        } else {
            if !allowlist.iter().any(|entry| covers_attribute(entry, raw)) {
                return Err(SiltError::InvalidQuery(format!(
                    "attribute `{raw}` is not permitted by search policy"
                )));
            }
            positives.push(raw.clone());
        }
    }

    let base: Vec<String> = if has_wildcard || positives.is_empty() {
        allowlist.to_vec()
    } else {
        positives
    };

    Ok(base
        .into_iter()
        .filter(|field| !exclusions.iter().any(|ex| ex == field))
        .collect())
}

/// Constrains an `attributes_to_snippet` list (`["description:20"]`, `["*:15", "-secret"]`)
/// against a [`SearchPolicy::allowed_attributes`] allowlist, preserving `:N` word limits.
fn constrain_snippet_attributes_with_allowlist(
    requested: &[String],
    allowlist: &[String],
) -> Result<Vec<String>> {
    if requested.is_empty() {
        return Ok(Vec::new());
    }
    let mut positives: Vec<String> = Vec::new();
    let mut exclusions: Vec<&str> = Vec::new();
    let mut wildcard_words: Option<usize> = None;

    for raw in requested {
        let (attr_part, words) = parse_snippet_attribute_spec(raw);
        if attr_part == "*" {
            wildcard_words = Some(words);
        } else if let Some(excluded) = attr_part.strip_prefix('-') {
            if !excluded.is_empty() {
                exclusions.push(excluded);
            }
        } else {
            let is_covered = |entry: &String| covers_attribute(entry, attr_part);
            if !allowlist.iter().any(is_covered) {
                return Err(SiltError::InvalidQuery(format!(
                    "snippet attribute `{raw}` is not permitted by search policy"
                )));
            }
            positives.push(raw.clone());
        }
    }

    let base: Vec<String> = wildcard_words.map_or_else(
        || {
            if positives.is_empty() && !exclusions.is_empty() {
                allowlist.to_vec()
            } else {
                positives
            }
        },
        |words| allowlist.iter().map(|a| format!("{a}:{words}")).collect(),
    );

    Ok(base
        .into_iter()
        .filter(|entry| {
            let (attr_part, _) = parse_snippet_attribute_spec(entry);
            !exclusions.contains(&attr_part)
        })
        .collect())
}

/// Parses an affinity map key formatted as `"<field>:<integer_value>"`.
///
/// # Errors
/// Returns [`SiltError::InvalidQuery`] if the key is missing `:`, has an empty field name,
/// or has a non-integer value.
pub fn parse_affinity_key(key: &str) -> Result<(&str, i64)> {
    let Some((field, raw_val)) = key.split_once(':') else {
        return Err(SiltError::InvalidQuery(format!(
            "affinity key `{key}` must be formatted as `<field>:<value>`"
        )));
    };
    if field.trim().is_empty() {
        return Err(SiltError::InvalidQuery(format!(
            "affinity key `{key}` has empty field name"
        )));
    }
    let value = raw_val.parse::<i64>().map_err(|err| {
        SiltError::InvalidQuery(format!(
            "affinity key `{key}` has invalid integer value: {err}"
        ))
    })?;
    Ok((field, value))
}

/// Per-term contribution recorded inside [`ScoreExplain`].
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct TermExplain {
    /// Normalized query token.
    pub query_term: String,
    /// Normalized vocabulary term that matched in the document. Empty if the document has it only in
    /// text fields that are missing from [`SearchPolicy::allowed_attributes`].
    pub matched_term: String,
    /// How the vocabulary term matched the query token.
    pub match_kind: MatchKind,
    /// Decay multiplier applied for `match_kind`.
    pub decay: f64,
    /// Raw BM25F score before decay.
    pub bm25f: f64,
    /// Final contribution (`bm25f * decay`).
    pub contribution: f64,
}

#[cfg_attr(
    target_pointer_width = "64",
    expect(
        clippy::trivially_copy_pass_by_ref,
        reason = "serde skip_serializing_if passes field by reference"
    )
)]
fn is_zero_f64(value: &f64) -> bool {
    value.partial_cmp(&0.0) == Some(Ordering::Equal)
}

/// Complete score breakdown for a single hit when `Query::explain` is `true`.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct ScoreExplain {
    /// Sum of decayed BM25F term contributions.
    pub text_score: f64,
    /// Additive boost from Fast Fields (`query.boost`).
    pub business_boost: f64,
    /// Additive boost from query-time affinity (`query.affinity`).
    pub affinity_boost: f64,
    /// Additive boost from matching `query.optional_filters` groups.
    #[serde(default, skip_serializing_if = "is_zero_f64")]
    pub optional_filter_boost: f64,
    /// Additive boost from matching merchandising rules.
    pub rule_boost: f64,
    /// Non-negative penalty subtracted by demote rules.
    pub rule_penalty: f64,
    /// Total final score (`text_score + business_boost + affinity_boost + optional_filter_boost + rule_boost - rule_penalty`).
    pub total: f64,
    /// Per-query-token BM25F breakdown.
    pub terms: Vec<TermExplain>,
}

impl ScoreExplain {
    /// Computes the arithmetic sum of all top-level score components.
    #[must_use]
    pub fn component_sum(&self) -> f64 {
        self.text_score
            + self.business_boost
            + self.affinity_boost
            + self.optional_filter_boost
            + self.rule_boost
            - self.rule_penalty
    }
}

/// Algolia-compatible per-hit ranking diagnostics returned when `Query::get_ranking_info` is `true`
/// (`_rankingInfo`).
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct RankingInfo {
    /// Total Damerau-Levenshtein typo edit distance across matched query tokens.
    pub nb_typos: u32,
    /// Zero-based position of the first matched query token in the active query.
    pub first_matched_word: u32,
    /// Number of query tokens matched with [`MatchKind::Exact`].
    pub nb_exact_words: u32,
    /// Total number of query tokens matched in this document.
    pub words: u32,
    /// Number of `optional_filters` groups matched by this document.
    pub filters: u32,
    /// `true` when this hit was pinned or positively boosted by a merchandising rule.
    pub promoted: bool,
    /// Final combined ranking score computed by Silt.
    pub score: f64,
    /// Quantized distance in meters from `around_lat_lng` (using `around_precision`).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub geo_distance: Option<u64>,
    /// Precision step in meters applied to [`Self::geo_distance`].
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub geo_precision: Option<u64>,
    /// Matched document coordinates and raw distance in meters (`matchedGeoLocation`).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub matched_geo_location: Option<MatchedGeoLocation>,
}

/// Computes a structured [`RankingInfo`] from per-term explanations, re-ranking signals,
/// and optional geographic match details.
#[must_use]
pub(crate) fn build_ranking_info(
    active_tokens: &[String],
    terms: &[TermExplain],
    optional_filter_matches: u32,
    pinned: bool,
    rule_boost: f64,
    score: f64,
) -> RankingInfo {
    let mut nb_typos = 0_u32;
    let mut nb_exact_words = 0_u32;
    for t in terms {
        nb_typos = nb_typos.saturating_add(t.match_kind.typo_distance());
        if t.match_kind == MatchKind::Exact {
            nb_exact_words = nb_exact_words.saturating_add(1);
        }
    }
    let first_matched_word = active_tokens
        .iter()
        .position(|tok| terms.iter().any(|t| t.query_term == *tok))
        .and_then(|idx| u32::try_from(idx).ok())
        .unwrap_or(0);
    let words = u32::try_from(terms.len()).unwrap_or(u32::MAX);
    RankingInfo {
        nb_typos,
        first_matched_word,
        nb_exact_words,
        words,
        filters: optional_filter_matches,
        promoted: pinned || rule_boost > 0.0,
        score,
        geo_distance: None,
        geo_precision: None,
        matched_geo_location: None,
    }
}

/// Populates `_rankingInfo` geographic fields (`geoDistance`, `geoPrecision`, `matchedGeoLocation`)
/// when `query` uses geo parameters and the hit has valid coordinates.
pub(crate) fn attach_geo_ranking_info(
    ranking_info: &mut RankingInfo,
    query: &Query,
    doc_geo: Option<GeoPoint>,
) {
    if !query.has_geo_params() {
        return;
    }
    let Some(pt) = doc_geo else {
        return;
    };
    if let Some(center) = query.around_lat_lng {
        let raw_dist = crate::geo::haversine_distance_u64(center, pt);
        let default_prec = AroundPrecision::default();
        let prec = query.around_precision.as_ref().unwrap_or(&default_prec);
        let (bucketed, step) = prec.quantize(raw_dist);
        ranking_info.geo_distance = Some(bucketed);
        ranking_info.geo_precision = Some(step);
        ranking_info.matched_geo_location = Some(MatchedGeoLocation {
            lat: pt.lat,
            lng: pt.lng,
            distance: raw_dist,
        });
    } else {
        ranking_info.matched_geo_location = Some(MatchedGeoLocation {
            lat: pt.lat,
            lng: pt.lng,
            distance: 0,
        });
    }
}

/// Generates a 32-character lowercase hexadecimal `queryID` using the platform CSPRNG
/// (`getrandom`, works on native and WebAssembly with zero `unsafe`).
///
/// # Errors
/// Returns [`SiltError::InvalidFormat`] if the platform RNG is unavailable.
pub fn generate_query_id() -> Result<String> {
    let mut bytes = [0_u8; 16];
    getrandom::fill(&mut bytes)
        .map_err(|err| SiltError::InvalidFormat(format!("failed to generate query_id: {err}")))?;
    let mut out = String::with_capacity(32);
    for b in bytes {
        use std::fmt::Write;
        let _ = write!(&mut out, "{b:02x}");
    }
    Ok(out)
}

pub(crate) fn checked_score(score: f64) -> Result<f64> {
    if score.is_finite() {
        Ok(score)
    } else {
        Err(SiltError::InvalidQuery(
            "ranking score is not finite, check boost values and weights".to_owned(),
        ))
    }
}

/// Single ranked search hit.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct SearchHit {
    /// Internal zero-based document identifier.
    pub doc_id: DocId,
    /// External primary key from the source catalog.
    pub external_id: i64,
    /// Final ranking score.
    pub score: f64,
    /// `true` if this hit was explicitly pinned to the top.
    pub pinned: bool,
    /// Optional score breakdown populated when `Query::explain` is `true`.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub explain: Option<ScoreExplain>,
    /// Optional Algolia-compatible ranking diagnostics populated when `Query::get_ranking_info` is `true`.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub ranking_info: Option<RankingInfo>,
    /// Optional stored fields populated when `Query::attributes_to_retrieve` is requested.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub fields: Option<BTreeMap<String, serde_json::Value>>,
    /// Optional highlighted field snippets populated when `Query::highlight` is `true`.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub highlights: Option<BTreeMap<String, String>>,
    /// Optional structured Algolia-compatible highlight tree (`string`, `string[]`, nested
    /// objects, `matchLevel`, `matchedWords`, `fullyHighlighted`) populated when
    /// `Query::highlight` is `true`.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub highlight_result: Option<BTreeMap<String, HighlightNode>>,
    /// Optional structured Algolia-compatible snippet tree (`string`, `string[]`, nested objects,
    /// `value`, `matchLevel`) populated when `Query::attributes_to_snippet` is requested.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub snippet_result: Option<BTreeMap<String, SnippetNode>>,
}

/// Single facet value count bucket.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct FacetBucket {
    /// Facet category integer key (dictionary index for string facets).
    pub value: i64,
    /// Human-readable label for string / `string[]` facets (`None` for integer facets).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub label: Option<String>,
    /// Number of matching documents with this facet value.
    pub count: u64,
}

/// Summary statistics for a numeric Fast Field over the matched document set
/// (Algolia `facets_stats` parity).
#[derive(Debug, Clone, Copy, PartialEq, Serialize, Deserialize)]
pub struct FacetStats {
    /// Minimum finite value across matched documents.
    pub min: f64,
    /// Maximum finite value across matched documents.
    pub max: f64,
    /// Arithmetic mean (`sum / count`) across matched documents.
    pub avg: f64,
    /// Sum of finite values across matched documents.
    pub sum: f64,
}

// Keep the numeric ID for existing clients and add its exact spelling when JavaScript could round it.
fn serialize_hits<S: serde::Serializer>(
    hits: &[SearchHit],
    serializer: S,
) -> std::result::Result<S::Ok, S::Error> {
    #[derive(Serialize)]
    struct ResponseHit<'a> {
        #[serde(flatten)]
        hit: &'a SearchHit,
        #[serde(skip_serializing_if = "Option::is_none")]
        external_id_str: Option<String>,
    }
    serializer.collect_seq(hits.iter().map(|hit| ResponseHit {
        hit,
        external_id_str:
            (hit.external_id.unsigned_abs() >= 1 << 53).then(|| hit.external_id.to_string()),
    }))
}

/// Full search response returned by the engine.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct SearchResponse {
    /// Paginated, ranked hits.
    #[serde(serialize_with = "serialize_hits")]
    pub hits: Vec<SearchHit>,
    /// Total number of eligible matching documents before pagination.
    pub total_hits: u64,
    /// Facet counts keyed by facet field name.
    pub facets: BTreeMap<String, Vec<FacetBucket>>,
    /// Query-scoped numeric Fast Field summary statistics (`min`, `max`, `avg`, `sum`) over the
    /// matched document set.
    #[serde(default, skip_serializing_if = "BTreeMap::is_empty")]
    pub facets_stats: BTreeMap<String, FacetStats>,
    /// Cumulative `>= N` star rating counts keyed by field name (for `InstantSearch` `ratingMenu`).
    #[serde(default, skip_serializing_if = "BTreeMap::is_empty")]
    pub rating_facets: BTreeMap<String, Vec<FacetBucket>>,
    /// Optional Algolia-compatible `renderingContent` metadata (`facetOrdering` for `dynamicWidgets`).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub rendering_content: Option<RenderingContent>,
    /// Custom JSON payloads returned by triggered merchandising rules (`userData`).
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub user_data: Vec<serde_json::Value>,
    /// Identifiers of merchandising rules triggered by this query (`appliedRules`).
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub applied_rules: Vec<String>,
    /// Optional 32-character hexadecimal analytics identifier populated when `Query::click_analytics` is `true`.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub query_id: Option<String>,
    /// Applied relevance strictness (`0..=100`) for virtual-replica sorted queries
    /// (`appliedRelevancyStrictness`).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub applied_relevancy_strictness: Option<u32>,
    /// Description of this search for a search log, populated when [`Query::log_record`] is `true`.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub log_record: Option<SearchLogRecord>,
}

/// Computes the minimum BM25F text score threshold for `relevancy_strictness` (`0..=100`).
#[must_use]
pub(crate) fn relevancy_score_threshold(max_text_score: f64, strictness: u32) -> f64 {
    if strictness == 0 || !max_text_score.is_finite() || max_text_score <= 0.0 {
        return 0.0;
    }
    let ratio = f64::from(strictness.min(100)) / 100.0;
    max_text_score.mul_add(ratio, -1e-9)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::filter::NumericOp;

    #[test]
    fn unknown_range_operators_cannot_silently_widen_a_filter() {
        for raw in [
            r#"{"filter":{"price":{"eq":100}}}"#,
            r#"{"filter":{"price":{"gte":20,"let":100}}}"#,
        ] {
            assert!(Query::from_json_str(raw).is_err(), "{raw}");
        }
        assert!(Query::from_json_str(r#"{"filter":{"price":{"gte":100,"lte":100}}}"#).is_ok());
    }

    #[test]
    fn parses_spec_example_query_json() {
        let raw = r#"{
            "q": "まぐかっぷ 陶器",
            "filter": {
                "category_id": [10, 12],
                "price_yen": { "gte": 500, "lte": 3000 }
            },
            "facets": ["category_id", "brand_id"],
            "facet_limit": 20,
            "boost": { "sales_30d": 0.3, "freshness": 0.1 },
            "affinity": { "brand_id:42": 1.25 },
            "diversity": { "field": "brand_id", "max_per_window": 2, "window": 10 },
            "pin": [90124],
            "exclude": [55102],
            "limit": 20,
            "offset": 0,
            "candidate_limit": 500,
            "explain": true
        }"#;

        let parsed = Query::from_json_str(raw).unwrap();
        assert_eq!(parsed.q, "まぐかっぷ 陶器");
        assert_eq!(parsed.facets, vec!["category_id", "brand_id"]);
        assert_eq!(parsed.pin, vec![90124]);
        assert_eq!(parsed.exclude, vec![55102]);
        assert!(parsed.explain);
    }

    #[test]
    fn numeric_conditions_accept_numbers_as_text() -> Result<()> {
        const ID: i64 = (1 << 53) + 1;
        let query_with = |bound: &str| {
            Query::from_json_str(&format!(
                r#"{{
                    "filter": {{ "id": {{ "gte": {bound} }} }},
                    "filter_expr": {{ "op": "numeric", "field": "id", "cmp": "eq", "value": {bound} }}
                }}"#
            ))
        };
        let expected = Query {
            filter: BTreeMap::from([(
                "id".to_owned(),
                FilterPredicate::Range(NumericRange {
                    gte: Some(ID.into()),
                    ..NumericRange::default()
                }),
            )]),
            filter_expr: Some(FilterExpr::Numeric {
                field: "id".to_owned(),
                cmp: NumericOp::Eq,
                value: ID.into(),
            }),
            ..Query::default()
        };
        assert_eq!(query_with("9007199254740993")?, expected);
        assert_eq!(query_with(r#""9007199254740993""#)?, expected);
        for wrong in ["many", "", "NaN", "inf", "-1e999"] {
            let query = query_with(&format!("{wrong:?}")).and_then(|query| query.validate());
            assert!(query.is_err(), "{wrong:?}");
        }
        Ok(())
    }

    #[test]
    fn rejects_invalid_affinity_key() {
        let raw = r#"{ "affinity": { "brand_id_no_colon": 1.0 } }"#;
        assert!(Query::from_json_str(raw).is_err());
    }

    #[test]
    fn parses_compact_and_object_sort_specs() -> Result<()> {
        let raw = r#"{
            "q": "まぐかっぷ",
            "sort": [
                "price_yen:asc",
                { "field": "sales_30d", "order": "desc" },
                "_score:desc"
            ]
        }"#;
        let parsed = Query::from_json_str(raw)?;
        assert_eq!(parsed.sort.len(), 3);
        assert_eq!(
            parsed.sort.first(),
            Some(&SortSpec {
                field: "price_yen".to_owned(),
                order: SortOrder::Asc
            })
        );
        assert_eq!(
            parsed.sort.get(1),
            Some(&SortSpec {
                field: "sales_30d".to_owned(),
                order: SortOrder::Desc
            })
        );
        assert_eq!(
            parsed.sort.get(2),
            Some(&SortSpec {
                field: "_score".to_owned(),
                order: SortOrder::Desc
            })
        );
        assert!(Query::from_json_str(r#"{ "sort": ["price_yen:sideways"] }"#).is_err());
        assert!(Query::from_json_str(r#"{ "sort": [":asc"] }"#).is_err());
        Ok(())
    }

    #[test]
    fn search_policy_enforces_limits_and_attribute_allowlist() -> Result<()> {
        let strict = SearchPolicy::strict_public()
            .with_allowed_attributes(vec!["title".to_owned(), "price_yen".to_owned()]);

        // Empty browse-all query blocked in strict mode.
        assert!(strict.apply(&Query::default()).is_err());

        // Deep pagination / bulk dump blocked.
        let dump_q = Query {
            q: "まぐかっぷ".to_owned(),
            limit: 500,
            ..Query::default()
        };
        assert!(strict.apply(&dump_q).is_err());

        let deep_page = Query {
            q: "まぐかっぷ".to_owned(),
            offset: 480,
            limit: 40,
            ..Query::default()
        };
        assert!(strict.apply(&deep_page).is_err());

        // Explain and custom highlight tags blocked in strict mode.
        let explain_q = Query {
            q: "まぐかっぷ".to_owned(),
            explain: true,
            ..Query::default()
        };
        assert!(strict.apply(&explain_q).is_err());

        let xss_tag_q = Query {
            q: "まぐかっぷ".to_owned(),
            highlight: true,
            highlight_pre_tag: Some("<script>".to_owned()),
            ..Query::default()
        };
        assert!(strict.apply(&xss_tag_q).is_err());

        // Wildcard attributes expand strictly to allowlist, and unlisted attributes are rejected.
        let wildcard_q = Query {
            q: "まぐかっぷ".to_owned(),
            attributes_to_retrieve: Some(vec!["*".to_owned()]),
            ..Query::default()
        };
        let constrained = strict.apply(&wildcard_q)?;
        assert_eq!(
            constrained.attributes_to_retrieve,
            Some(vec!["title".to_owned(), "price_yen".to_owned()])
        );

        let forbidden_attr_q = Query {
            q: "まぐかっぷ".to_owned(),
            attributes_to_retrieve: Some(vec!["title".to_owned(), "internal_cost".to_owned()]),
            ..Query::default()
        };
        assert!(strict.apply(&forbidden_attr_q).is_err());

        // JSON policy parsing applies defaults for omitted fields.
        let parsed = SearchPolicy::from_json_str(r#"{"max_limit":25,"allow_explain":false}"#)?;
        assert_eq!(parsed.max_limit, 25);
        assert!(!parsed.allow_explain);
        assert_eq!(parsed.max_offset, DEFAULT_POLICY_MAX_OFFSET);
        Ok(())
    }

    #[test]
    fn policies_that_would_not_restrict_anything_are_invalid() -> Result<()> {
        for json in [
            // A misspelled key would leave its limit at the default.
            r#"{ "max_sort": 1 }"#,
            r#"{ "allowed_attribute": ["title"] }"#,
            r#"{ "allowed_query_attributes": ["sales"] }"#,
            // There is no way to exclude an attribute, although this looks like one.
            r#"{ "allowed_attributes": ["*", "-cost"] }"#,
            r#"{ "allowed_attributes": ["*"] }"#,
            r#"{ "allowed_attributes": ["title", ""] }"#,
            r#"{ "allowed_attributes": ["title"], "allowed_query_attributes": ["-cost"] }"#,
        ] {
            assert!(SearchPolicy::from_json_str(json).is_err(), "{json}");
        }

        let both = r#"{
            "allowed_attributes": ["title", "shop.area"],
            "allowed_query_attributes": ["sales"]
        }"#;
        let policy = SearchPolicy::from_json_str(both)?;
        for name in ["title", "title.en", "shop.area", "shop.area.lvl0", "sales"] {
            assert!(policy.allows_attribute(name), "{name}");
        }
        for name in [
            "cost",
            "titles",
            "",
            "*",
            "__external_id",
            "en.title",
            "shop",
            "shop.areas",
        ] {
            assert!(!policy.allows_attribute(name), "{name}");
            assert!(SearchPolicy::default().allows_attribute(name), "{name}");
        }

        // Policies that were not read from JSON are checked when they are used.
        let wildcard = SearchPolicy::default().with_allowed_attributes(vec!["*".to_owned()]);
        assert!(wildcard.apply(&Query::default()).is_err());
        Ok(())
    }

    #[test]
    fn queries_without_a_word_to_search_for_count_as_browsing() {
        let query = |q: &str, advanced_syntax| Query {
            q: q.to_owned(),
            advanced_syntax,
            remove_stop_words: LanguageOption::EnabledAll,
            ..Query::default()
        };
        let strict = SearchPolicy::strict_public();
        for text in [
            "",
            " ",
            "　",
            "-",
            "。、！",
            "\u{200b}",
            "🍣",
            "\u{301}",
            "\0",
        ] {
            for advanced_syntax in [false, true] {
                let query = query(text, advanced_syntax);
                assert!(strict.apply(&query).is_err(), "{text:?}");
                assert!(SearchPolicy::default().apply(&query).is_ok(), "{text:?}");
            }
        }
        for text in ["-red", "\"\"", "-\"red mug\"", "  -red -blue "] {
            assert!(strict.apply(&query(text, true)).is_err(), "{text:?}");
        }
        for text in ["mug", "the", "mug -red", "\"red mug\"", "a", "鍋"] {
            assert!(strict.apply(&query(text, true)).is_ok(), "{text:?}");
        }
    }

    #[test]
    fn policies_limit_everything_that_multiplies_the_work_per_document() -> Result<()> {
        use serde_json::{Value, json};

        /// Parameters for a value, the last value that is accepted, and the first one that is not.
        type Case<'a> = (&'a dyn Fn(usize) -> Value, usize, usize);

        let map = |prefix: &str, count: usize| -> Value {
            let entries = (0..count).map(|n| (format!("{prefix}{n}"), json!(1.0)));
            Value::Object(entries.collect())
        };
        let clauses = |count: usize| {
            let clause = json!({ "field": "brand", "value": "x" });
            json!({ "filters": vec![clause; count] })
        };
        let boosts = |count: usize| {
            json!({
                "boost": map("field", 10),
                "affinity": map("brand:", 10),
                "optional_filters": [clauses(5), clauses(count.saturating_sub(25))],
            })
        };
        let polygon = |vertices: usize| {
            let coordinates = (0..vertices.saturating_mul(2)).map(|n| n % 90);
            coordinates.collect::<Vec<_>>()
        };
        let ranges = |count: usize| {
            let steps = (0..count).map(|from| json!({ "from": from, "value": 10 }));
            json!({ "around_precision": steps.collect::<Vec<_>>() })
        };
        let any_of = |node: &Value, count: usize| json!({ "filter_expr": { "op": "or", "filters": vec![node; count] } });
        let less = json!({ "op": "numeric", "field": "price", "cmp": "lt", "value": 1 });
        let all = json!({ "op": "and", "filters": [] });
        let not_all = json!({ "op": "not", "filter": all });
        let two_polygons = |vertices: usize| {
            let rest = polygon(vertices.saturating_sub(200));
            json!({ "inside_polygon": [polygon(200), rest] })
        };
        let names = |parameter: &'static str| move |count: usize| json!({ parameter: vec!["title"; count] });

        let cases: [Case<'_>; 13] = [
            (&|count| json!({ "sort": vec!["a:asc"; count] }), 4, 5),
            (&boosts, 32, 33),
            (&two_polygons, 256, 257),
            (&ranges, 32, 33),
            (&|count| any_of(&less, count), 64, 65),
            // Such nodes have no predicate, but each of them stands for every document.
            (&|count| any_of(&all, count), 1_023, 1_024),
            (&|count| any_of(&not_all, count), 511, 512),
            (&|limit| json!({ "candidate_limit": limit }), 1_000, 0),
            (&|size| json!({ "min_word_size_for_1_typo": size }), 2, 1),
            (&|size| json!({ "min_word_size_for_2_typos": size }), 3, 2),
            (&names("attributes_to_retrieve"), 256, 257),
            (&names("attributes_to_highlight"), 256, 257),
            (&names("attributes_to_snippet"), 256, 257),
        ];
        let strict = SearchPolicy::strict_public();
        for (number, (parameters, accepted, refused)) in cases.into_iter().enumerate() {
            let result = |value: usize| {
                let mut query = parameters(value);
                query["q"] = json!("mug");
                strict.apply(&Query::from_json_str(&query.to_string())?)
            };
            assert!(result(accepted).is_ok(), "case {number}: {accepted}");
            let message = result(refused).map_err(|err| err.to_string());
            assert!(
                message.is_err_and(|text| text.contains("exceed") || text.contains("minimum")),
                "case {number}: {refused}"
            );
        }

        // The limits of `filters` come before parsing it.
        let mut query = Query {
            q: "mug".to_owned(),
            filters: Some("(".repeat(10_000)),
            ..Query::default()
        };
        let message = strict.apply(&query).map_err(|err| err.to_string());
        assert!(message.is_err_and(|text| text.contains("exceeds policy limit 1024")));
        query.filters = Some("a:1 AND b:2 AND c < 3".to_owned());
        assert_eq!(strict.apply(&query)?, query);

        let unlimited = SearchPolicy {
            max_candidate_limit: usize::MAX,
            ..SearchPolicy::default()
        };
        query.candidate_limit = 0;
        assert!(unlimited.apply(&query).is_ok());
        assert!(SearchPolicy::default().apply(&query).is_err());
        Ok(())
    }
}
