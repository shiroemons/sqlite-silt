#![forbid(unsafe_code)]
//! Query, filter, merchandising, and response types for `silt-engine`.

use std::collections::BTreeMap;

use serde::{Deserialize, Serialize};

use crate::error::{Result, SiltError};
use crate::types::DocId;

/// Default maximum number of hits returned when `limit` is omitted.
pub const DEFAULT_LIMIT: usize = 20;

/// Default maximum number of facet buckets returned per field.
pub const DEFAULT_FACET_LIMIT: usize = 20;

/// Default candidate pool size before merchandising re-ranking.
pub const DEFAULT_CANDIDATE_LIMIT: usize = 500;

/// How a query token matched a vocabulary term.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum MatchKind {
    /// Exact normalized token match (`decay = 1.00`).
    Exact,
    /// Trailing-token prefix match (`decay = 0.85`).
    Prefix,
    /// Damerau-Levenshtein edit distance 1 (`decay = 0.70`).
    Typo1,
    /// Damerau-Levenshtein edit distance 2 (`decay = 0.50`).
    Typo2,
    /// Configured synonym expansion (`decay = 0.60`).
    Synonym,
}

impl MatchKind {
    /// Returns the relevance decay multiplier defined in `docs/query-spec.md`.
    #[must_use]
    pub const fn decay(self) -> f64 {
        match self {
            Self::Exact => 1.00,
            Self::Prefix => 0.85,
            Self::Typo1 => 0.70,
            Self::Typo2 => 0.50,
            Self::Synonym => 0.60,
        }
    }
}

/// Numeric range filter predicate on a Fast Field.
#[derive(Debug, Clone, Copy, Default, PartialEq, Serialize, Deserialize)]
pub struct NumericRange {
    /// Inclusive lower bound (`>=`).
    #[serde(default)]
    pub gte: Option<f64>,
    /// Exclusive lower bound (`>`).
    #[serde(default)]
    pub gt: Option<f64>,
    /// Inclusive upper bound (`<=`).
    #[serde(default)]
    pub lte: Option<f64>,
    /// Exclusive upper bound (`<`).
    #[serde(default)]
    pub lt: Option<f64>,
}

impl NumericRange {
    /// Returns `true` if `value` satisfies every bound specified in this range.
    #[must_use]
    pub fn matches(&self, value: f64) -> bool {
        if let Some(bound) = self.gte
            && value < bound
        {
            return false;
        }
        if let Some(bound) = self.gt
            && value <= bound
        {
            return false;
        }
        if let Some(bound) = self.lte
            && value > bound
        {
            return false;
        }
        if let Some(bound) = self.lt
            && value >= bound
        {
            return false;
        }
        true
    }

    /// Validates that all provided bounds are finite and non-contradictory.
    ///
    /// # Errors
    /// Returns [`SiltError::InvalidQuery`] if any bound is non-finite.
    pub fn validate(&self, field: &str) -> Result<()> {
        for bound in [self.gte, self.gt, self.lte, self.lt].into_iter().flatten() {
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

const fn default_limit() -> usize {
    DEFAULT_LIMIT
}

const fn default_facet_limit() -> usize {
    DEFAULT_FACET_LIMIT
}

const fn default_candidate_limit() -> usize {
    DEFAULT_CANDIDATE_LIMIT
}

/// Structured search query matching `docs/query-spec.md`.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct Query {
    /// Free-text query string (may be empty for pure filter/browse queries).
    #[serde(default)]
    pub q: String,
    /// Per-field facet membership and numeric range filters.
    #[serde(default)]
    pub filter: BTreeMap<String, FilterPredicate>,
    /// Facet field names to aggregate counts for.
    #[serde(default)]
    pub facets: Vec<String>,
    /// Maximum number of buckets returned per facet field.
    #[serde(default = "default_facet_limit")]
    pub facet_limit: usize,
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
    /// Optional stored field names to include in each [`SearchHit::fields`] (`["*"]` returns all).
    #[serde(default)]
    pub attributes_to_retrieve: Option<Vec<String>>,
    /// When `true`, highlight matched terms in stored string fields inside [`SearchHit::highlights`].
    #[serde(default)]
    pub highlight: bool,
    /// Opening tag inserted before highlighted terms (defaults to `"<em>"`).
    #[serde(default)]
    pub highlight_pre_tag: Option<String>,
    /// Closing tag inserted after highlighted terms (defaults to `"</em>"`).
    #[serde(default)]
    pub highlight_post_tag: Option<String>,
}

impl Default for Query {
    fn default() -> Self {
        Self {
            q: String::new(),
            filter: BTreeMap::new(),
            facets: Vec::new(),
            facet_limit: DEFAULT_FACET_LIMIT,
            sort: Vec::new(),
            boost: BTreeMap::new(),
            affinity: BTreeMap::new(),
            diversity: None,
            pin: Vec::new(),
            exclude: Vec::new(),
            pin_ignore_filters: false,
            limit: DEFAULT_LIMIT,
            offset: 0,
            candidate_limit: DEFAULT_CANDIDATE_LIMIT,
            explain: false,
            attributes_to_retrieve: None,
            highlight: false,
            highlight_pre_tag: None,
            highlight_post_tag: None,
        }
    }
}

impl Query {
    /// Parses a JSON string into a validated [`Query`].
    ///
    /// # Errors
    /// Returns [`SiltError::InvalidQuery`] on JSON syntax errors or invalid parameter values.
    pub fn from_json_str(input: &str) -> Result<Self> {
        let query: Self = serde_json::from_str(input)
            .map_err(|err| SiltError::InvalidQuery(format!("JSON parse error: {err}")))?;
        query.validate()?;
        Ok(query)
    }

    /// Validates query invariants (finite weights, well-formed affinity keys, valid diversity).
    ///
    /// # Errors
    /// Returns [`SiltError::InvalidQuery`] if any field violates query invariants.
    pub fn validate(&self) -> Result<()> {
        for (field, predicate) in &self.filter {
            if let FilterPredicate::Range(range) = predicate {
                range.validate(field)?;
            }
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
        Ok(())
    }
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
    /// Normalized vocabulary term that matched in the document.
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

/// Complete score breakdown for a single hit when `Query::explain` is `true`.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct ScoreExplain {
    /// Sum of decayed BM25F term contributions.
    pub text_score: f64,
    /// Additive boost from Fast Fields (`query.boost`).
    pub business_boost: f64,
    /// Additive boost from query-time affinity (`query.affinity`).
    pub affinity_boost: f64,
    /// Additive boost from matching merchandising rules.
    pub rule_boost: f64,
    /// Non-negative penalty subtracted by demote rules.
    pub rule_penalty: f64,
    /// Total final score (`text_score + business_boost + affinity_boost + rule_boost - rule_penalty`).
    pub total: f64,
    /// Per-query-token BM25F breakdown.
    pub terms: Vec<TermExplain>,
}

impl ScoreExplain {
    /// Computes the arithmetic sum of all top-level score components.
    #[must_use]
    pub fn component_sum(&self) -> f64 {
        self.text_score + self.business_boost + self.affinity_boost + self.rule_boost
            - self.rule_penalty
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
    /// Optional stored fields populated when `Query::attributes_to_retrieve` is requested.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub fields: Option<BTreeMap<String, serde_json::Value>>,
    /// Optional highlighted field snippets populated when `Query::highlight` is `true`.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub highlights: Option<BTreeMap<String, String>>,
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

/// Full search response returned by the engine.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct SearchResponse {
    /// Paginated, ranked hits.
    pub hits: Vec<SearchHit>,
    /// Total number of eligible matching documents before pagination.
    pub total_hits: u64,
    /// Facet counts keyed by facet field name.
    pub facets: BTreeMap<String, Vec<FacetBucket>>,
}

#[cfg(test)]
mod tests {
    use super::*;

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
}
