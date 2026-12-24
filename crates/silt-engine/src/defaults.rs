#![forbid(unsafe_code)]
//! Values that an index has for the parameters which queries leave out.
//!
//! `schema.toml` sets them in `[search]`. Every way to search has to fill them in, so all of them get
//! their [`Query`] from the functions of [`Index`] in this module.

use std::collections::BTreeMap;

use serde::{Deserialize, Serialize, de::IgnoredAny};
use serde_json::Value;

use crate::error::{Result, SiltError};
use crate::highlight::parse_snippet_attribute_spec;
use crate::index::Index;
use crate::language::LanguageOption;
use crate::query::{
    DEFAULT_CANDIDATE_LIMIT, DEFAULT_FACET_LIMIT, DEFAULT_LIMIT, DistinctConfig, FacetSortOrder,
    Query, QueryType, RemoveWordsIfNoResults, SearchPolicy, TypoToleranceMode,
};

/// Defines [`SearchDefaults`] and all that has to know its keys, so that none of them can be forgotten.
macro_rules! define_search_defaults {
    ($($(#[$doc:meta])+ $key:ident: $kind:ty,)+) => {
        /// Values for the parameters of a [`Query`] that a search leaves out, as set in `[search]` of
        /// `schema.toml`.
        ///
        /// The names and values are those of the query JSON. `None` stands for the built-in default.
        #[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize)]
        pub struct SearchDefaults {
            $(
                $(#[$doc])+
                #[serde(default, skip_serializing_if = "Option::is_none")]
                pub $key: Option<$kind>,
            )+
        }

        /// Tells which of the keys a query has. `null` counts as left out.
        #[derive(Default, Deserialize)]
        struct GivenKeys {
            $(#[serde(default)] $key: Option<IgnoredAny>,)+
        }

        impl SearchDefaults {
            /// Sets what `given` does not have in `query`.
            fn fill(&self, query: &mut Query, given: &GivenKeys) {
                $(
                    if given.$key.is_none() && let Some(value) = &self.$key {
                        query.$key = value.clone().into();
                    }
                )+
            }

            /// Sets `key` to the JSON `value`, and returns whether both mean something to this version.
            fn set_from_json(&mut self, key: &str, value: &[u8]) -> bool {
                match key {
                    $(
                        stringify!($key) => {
                            // Queries are parsed from bytes too, which compiles the types only once.
                            self.$key = serde_json::from_slice::<$kind>(value).ok();
                            self.$key.is_some()
                        }
                    )+
                    _ => false,
                }
            }
        }
    };
}

define_search_defaults! {
    /// Hits per page ([`Query::limit`]).
    limit: usize,
    /// Size of the candidate pool ([`Query::candidate_limit`]).
    candidate_limit: usize,
    /// Buckets per facet ([`Query::facet_limit`]).
    facet_limit: usize,
    /// Order of the buckets ([`Query::sort_facet_values_by`]).
    sort_facet_values_by: FacetSortOrder,
    /// Stored fields in the hits ([`Query::attributes_to_retrieve`]).
    attributes_to_retrieve: Vec<String>,
    /// Whether to highlight matches ([`Query::highlight`]).
    highlight: bool,
    /// Stored fields to highlight matches in ([`Query::attributes_to_highlight`]).
    attributes_to_highlight: Vec<String>,
    /// Stored fields to cut snippets from ([`Query::attributes_to_snippet`]).
    attributes_to_snippet: Vec<String>,
    /// Whether hits need all words ([`Query::match_all_terms`]).
    match_all_terms: bool,
    /// Which words match as prefixes ([`Query::query_type`]).
    query_type: QueryType,
    /// Words to drop if nothing matches ([`Query::remove_words_if_no_results`]).
    remove_words_if_no_results: RemoveWordsIfNoResults,
    /// Typo tolerance ([`Query::typo_tolerance`]).
    typo_tolerance: TypoToleranceMode,
    /// Shortest word that may have one typo ([`Query::min_word_size_for_1_typo`]).
    min_word_size_for_1_typo: usize,
    /// Shortest word that may have two typos ([`Query::min_word_size_for_2_typos`]).
    min_word_size_for_2_typos: usize,
    /// Text fields without typo tolerance ([`Query::disable_typo_tolerance_on_attributes`]).
    disable_typo_tolerance_on_attributes: Vec<String>,
    /// Languages whose stop words are removed ([`Query::remove_stop_words`]).
    remove_stop_words: LanguageOption,
    /// Languages whose plurals match the singular ([`Query::ignore_plurals`]).
    ignore_plurals: LanguageOption,
    /// Languages of the queries ([`Query::query_languages`]).
    query_languages: Vec<String>,
    /// Boosts by numeric attributes ([`Query::boost`]).
    boost: BTreeMap<String, f64>,
    /// Relevance that hits need in a sorted search ([`Query::relevancy_strictness`]).
    relevancy_strictness: u32,
    /// How many hits to keep of each group ([`Query::distinct`]), which is a number or a boolean here.
    distinct: DistinctConfig,
}

/// A default that is larger than a [`SearchPolicy`] allows, so that queries get the largest value that
/// it does allow.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct LoweredDefault {
    /// Name of the parameter in the query JSON.
    pub key: &'static str,
    /// The default of the index, or the built-in one. A `candidate_limit` of `0` has no limit.
    pub from: usize,
    /// The value that queries get instead.
    pub to: usize,
}

impl SearchDefaults {
    /// Returns whether every parameter has its built-in default.
    #[must_use]
    pub fn is_empty(&self) -> bool {
        *self == Self::default()
    }

    /// Checks that queries can have these values.
    ///
    /// # Errors
    /// Returns [`SiltError::InvalidQuery`] if a query with one of them is not valid, or if
    /// [`Self::distinct`] names an attribute.
    pub fn check(&self) -> Result<()> {
        if self.distinct.as_ref().is_some_and(|it| it.field.is_some()) {
            // It would win over the `attribute_for_distinct` of a query.
            return Err(SiltError::InvalidQuery(
                "a default for distinct is a number or a boolean: the attribute belongs into attribute_for_distinct"
                    .to_owned(),
            ));
        }
        self.query().validate()
    }

    /// Checks that `policy` allows searches which leave out everything that has a default.
    ///
    /// # Errors
    /// Returns [`SiltError::InvalidQuery`] if a default uses an attribute that `policy` hides, or is
    /// not allowed for another reason. Defaults that are only too large do not count, because
    /// [`Self::under`] lowers them.
    pub fn check_with_policy(&self, policy: &SearchPolicy) -> Result<()> {
        self.check()?;
        let mut query = self.under(policy).query();
        // A policy without any hits or buckets still allows the searches that ask for none.
        query.limit = query.limit.min(policy.max_limit);
        query.facet_limit = query.facet_limit.min(policy.max_facet_limit);
        let policy = SearchPolicy {
            allow_empty_query: true,
            ..policy.clone()
        };
        policy.apply(&query).map(drop)
    }

    /// Returns the defaults that searches with `policy` have: none is larger than `policy` allows.
    ///
    /// This includes the built-in defaults, so [`Self::limit`] is set if `policy` allows less than those
    /// have.
    #[must_use]
    pub fn under(&self, policy: &SearchPolicy) -> Self {
        let mut lowered = self.clone();
        for LoweredDefault { key, to, .. } in self.lowered_by(policy) {
            let target = match key {
                "limit" => &mut lowered.limit,
                "facet_limit" => &mut lowered.facet_limit,
                _ => &mut lowered.candidate_limit,
            };
            *target = Some(to);
        }
        lowered
    }

    /// Returns the defaults that are larger than `policy` allows.
    ///
    /// One that `policy` limits to `0` is not among them. It is refused like any other value, because
    /// searches without hits are not what callers who left it out expect.
    pub fn lowered_by(
        &self,
        policy: &SearchPolicy,
    ) -> impl Iterator<Item = LoweredDefault> + use<> {
        let limits = [
            (
                "limit",
                self.limit.unwrap_or(DEFAULT_LIMIT),
                policy.max_limit.min(policy.max_total_window),
            ),
            (
                "facet_limit",
                self.facet_limit.unwrap_or(DEFAULT_FACET_LIMIT),
                policy.max_facet_limit,
            ),
            (
                "candidate_limit",
                self.candidate_limit.unwrap_or(DEFAULT_CANDIDATE_LIMIT),
                policy.max_candidate_limit,
            ),
        ];
        limits.into_iter().filter_map(|(key, from, to)| {
            let is_unlimited = key == "candidate_limit" && from == 0;
            (to > 0 && (from > to || is_unlimited)).then_some(LoweredDefault { key, from, to })
        })
    }

    /// Returns a query that has nothing but these defaults.
    #[must_use]
    pub fn query(&self) -> Query {
        let mut query = Query::default();
        self.fill(&mut query, &GivenKeys::default());
        query
    }

    /// Sets everything that the JSON object `json`, which `query` was parsed from, leaves out.
    fn complete(&self, query: &mut Query, json: &[u8]) -> Result<GivenKeys> {
        let mut given: GivenKeys = serde_json::from_slice(json).map_err(|err| parse_error(&err))?;
        if given.match_all_terms.is_some() && !query.match_all_terms {
            // This parameter alone makes hits need all words, which the query does not want.
            given.remove_words_if_no_results = Some(IgnoredAny);
        }
        self.fill(query, &given);
        Ok(given)
    }

    /// Returns these defaults without the attributes that queries under `policy` may not name.
    pub(crate) fn restricted_to(mut self, policy: &SearchPolicy) -> Self {
        let is_visible = |entry: &String| {
            let (name, _) = parse_snippet_attribute_spec(entry);
            let name = name.strip_prefix('-').unwrap_or(name);
            name == "*" || policy.allows_attribute(name)
        };
        let lists = [
            &mut self.attributes_to_retrieve,
            &mut self.attributes_to_highlight,
            &mut self.attributes_to_snippet,
            &mut self.disable_typo_tolerance_on_attributes,
        ];
        // An empty list would tell that there are defaults with hidden attributes.
        for list in lists {
            list.take_if(|names| {
                let had_names = !names.is_empty();
                names.retain(is_visible);
                had_names && names.is_empty()
            });
        }
        self.boost.take_if(|boost| {
            let had_names = !boost.is_empty();
            boost.retain(|name, _| policy.allows_attribute(name));
            had_names && boost.is_empty()
        });
        self
    }

    /// Returns these defaults in the form of [`IndexMetadata::search_defaults`].
    ///
    /// # Errors
    /// Returns [`SiltError::InvalidFormat`] if a value has no JSON, such as a boost that is not finite.
    ///
    /// [`IndexMetadata::search_defaults`]: crate::IndexMetadata::search_defaults
    pub fn to_metadata(&self) -> Result<BTreeMap<String, Value>> {
        serde_json::to_value(self)
            .and_then(serde_json::from_value)
            .map_err(|err| SiltError::InvalidFormat(format!("search defaults: {err}")))
    }
}

/// The defaults in the metadata of an index.
#[derive(Debug)]
pub(crate) struct IndexDefaults {
    pub(crate) known: SearchDefaults,
    /// Keys that mean nothing to this version. A later version may have written them, and its indexes
    /// can still be searched.
    pub(crate) ignored: Vec<String>,
    /// Whether nothing is known, which every query needs to find out.
    is_empty: bool,
}

impl IndexDefaults {
    /// Reads what [`SearchDefaults::to_metadata`] wrote.
    pub(crate) fn from_metadata(metadata: &BTreeMap<String, Value>) -> Self {
        let mut known = SearchDefaults::default();
        let mut ignored = Vec::new();
        for (key, value) in metadata {
            let mut next = known.clone();
            let is_known = serde_json::to_vec(value)
                .is_ok_and(|json| next.set_from_json(key, &json) && next.check().is_ok());
            if is_known {
                known = next;
            } else {
                ignored.push(key.clone());
            }
        }
        Self {
            is_empty: known.is_empty(),
            known,
            ignored,
        }
    }
}

impl Index {
    /// Parses the JSON of a query for this index, and sets what it leaves out to the defaults of the
    /// index.
    ///
    /// [`Query::from_json_str`] does not know these defaults. [`Self::search`] does not add them either,
    /// because a [`Query`] does not tell what was left out.
    ///
    /// # Errors
    /// Returns [`SiltError::InvalidQuery`] on JSON syntax errors or invalid parameter values.
    pub fn query_from_json(&self, json: &str) -> Result<Query> {
        let mut query = parse_query(json)?;
        if !self.defaults.is_empty {
            self.search_defaults()
                .complete(&mut query, json.as_bytes())?;
        }
        query.validate()?;
        Ok(query)
    }

    /// Like [`Self::query_from_json`], but the defaults are at most as large as `policy` allows.
    ///
    /// This does not check the query, which [`Self::search_with_policy`] does: `policy` limits how long
    /// its `filters` may be, and has to do so before they are parsed.
    ///
    /// # Errors
    /// Returns [`SiltError::InvalidQuery`] on JSON syntax errors, or if the query has an `offset`
    /// without a `limit` although `policy` allows less than the default. Pages that are shorter than
    /// the caller expects would skip hits.
    pub fn query_from_json_with_policy(&self, json: &str, policy: &SearchPolicy) -> Result<Query> {
        let mut query = parse_query(json)?;
        let defaults = self.search_defaults();
        if self.defaults.is_empty && defaults.lowered_by(policy).next().is_none() {
            return Ok(query);
        }
        let given = (defaults.under(policy)).complete(&mut query, json.as_bytes())?;
        if given.limit.is_none() && query.offset > 0 {
            self.check_offset_without_limit(policy)?;
        }
        Ok(query)
    }

    /// Returns an empty query with the defaults of this index, for callers that set the rest themselves.
    #[must_use]
    pub fn default_query(&self) -> Query {
        self.search_defaults().query()
    }

    /// Like [`Self::default_query`], but the defaults are at most as large as `policy` allows.
    ///
    /// Call [`Self::check_offset_without_limit`] if you set an offset but no limit.
    #[must_use]
    pub fn default_query_with_policy(&self, policy: &SearchPolicy) -> Query {
        self.search_defaults().under(policy).query()
    }

    /// Checks that pages are as long as callers expect who leave out the limit.
    ///
    /// # Errors
    /// Returns [`SiltError::InvalidQuery`] if `policy` allows less than the default limit.
    pub fn check_offset_without_limit(&self, policy: &SearchPolicy) -> Result<()> {
        let mut lowered = self.search_defaults().lowered_by(policy);
        lowered.find(|it| it.key == "limit").map_or(Ok(()), |it| {
            Err(SiltError::InvalidQuery(format!(
                "`offset` needs a `limit` here: the default is {}, but the search policy allows only {}",
                it.from, it.to
            )))
        })
    }
}

fn parse_query(json: &str) -> Result<Query> {
    // Index metadata is parsed from bytes and shares types with queries. Parsing both the same way
    // compiles those types once.
    serde_json::from_slice(json.as_bytes()).map_err(|err| parse_error(&err))
}

fn parse_error(err: &serde_json::Error) -> SiltError {
    SiltError::InvalidQuery(format!("JSON parse error: {err}"))
}

#[cfg(test)]
mod tests {
    use serde_json::json;

    use super::*;

    fn read(metadata: Value) -> Result<(SearchDefaults, Vec<String>)> {
        let metadata = serde_json::from_value(metadata)
            .map_err(|err| SiltError::InvalidFormat(err.to_string()))?;
        let defaults = IndexDefaults::from_metadata(&metadata);
        Ok((defaults.known, defaults.ignored))
    }

    #[test]
    fn what_a_later_version_may_have_written_is_ignored_alone() -> Result<()> {
        let (defaults, ignored) = read(json!({
            "limit": 5,
            "highlight": null,
            "query_type": "prefixFirst",
            "facet_limit": -1,
            "distinct": { "field": "brand", "max_per_group": 1 },
            "relevancy_strictness": 101,
            "semantic_ratio": 0.5,
        }))?;
        let expected = SearchDefaults {
            limit: Some(5),
            ..SearchDefaults::default()
        };
        assert_eq!(defaults, expected);
        let names = [
            "distinct",
            "facet_limit",
            "highlight",
            "query_type",
            "relevancy_strictness",
            "semantic_ratio",
        ];
        assert_eq!(ignored, names);
        Ok(())
    }

    #[test]
    fn metadata_has_only_what_is_set() -> Result<()> {
        assert!(SearchDefaults::default().to_metadata()?.is_empty());
        let defaults = SearchDefaults {
            typo_tolerance: Some(TypoToleranceMode::Min),
            boost: Some([("stock".to_owned(), 0.3)].into()),
            distinct: Some(DistinctConfig::count(2)),
            ..SearchDefaults::default()
        };
        let metadata = defaults.to_metadata()?;
        let json = json!({ "typo_tolerance": "min", "boost": { "stock": 0.3 }, "distinct": 2 });
        assert_eq!(json!(metadata), json);
        assert_eq!(read(json!(metadata))?, (defaults, Vec::new()));
        Ok(())
    }
}
