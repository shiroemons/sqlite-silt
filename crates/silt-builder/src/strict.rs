#![forbid(unsafe_code)]
//! Finds typing mistakes in the keys of a `schema.toml`.
//!
//! Rules, `rendering_content`, and `[search]` are part of `.silt` files, too. An index that a later
//! version built may have keys that this one does not know, so their types in `silt-engine` ignore
//! those. The definitions here have the same fields, which the compiler checks, but refuse all others.

#![expect(
    clippy::redundant_pub_crate,
    reason = "pub(crate) satisfies rustc unreachable_pub inside private module strict"
)]

use std::collections::BTreeMap;

use serde::{Deserialize, Deserializer};
use serde_json::Value;
use silt_engine::{
    DistinctConfig, FacetOrdering, FacetOrderingFacets, FacetOrderingValues, FacetSortOrder,
    LanguageOption, MerchandisingRule, QueryType, RemoveWordsIfNoResults, RenderingContent,
    RuleAction, SearchDefaults, TypoToleranceMode, text::damerau_levenshtein_within,
};

#[cfg(feature = "json-schema")]
use crate::json_schema;
use crate::{BuildError, SchemaConfig};

/// Object that the `toml` crate turns a date into if it is read as something else.
const TOML_DATE_KEY: &str = "$__toml_private_datetime";

#[derive(Deserialize)]
#[cfg_attr(feature = "json-schema", derive(schemars::JsonSchema))]
#[serde(remote = "MerchandisingRule", deny_unknown_fields)]
pub(crate) struct RuleDef {
    /// Name of the rule in the `applied_rules` of a response. Default: `"rule-0"`, `"rule-1"`, ...
    #[serde(default)]
    id: Option<String>,
    /// Text that the query has to contain. Without it, the rule applies to every query.
    #[serde(default)]
    when_query_contains: Option<String>,
    /// If not empty, the rule only applies to queries with one of these `rule_contexts`.
    #[serde(default)]
    contexts: Vec<String>,
    /// IDs of the documents to boost, demote, or exclude.
    #[serde(default)]
    external_ids: Vec<i64>,
    /// What to do with the documents: `{ boost = 0.5 }`, `{ demote = 0.5 }`, `"exclude"`, or `"none"`.
    #[serde(default)]
    #[cfg_attr(
        feature = "json-schema",
        schemars(schema_with = "json_schema::rule_action")
    )]
    action: RuleAction,
    /// Any data that the response gets in `user_data` when the rule applies.
    #[serde(default, deserialize_with = "json_with_plain_dates")]
    #[cfg_attr(feature = "json-schema", schemars(with = "Option<Value>"))]
    user_data: Option<Value>,
}

#[derive(Deserialize)]
#[cfg_attr(feature = "json-schema", derive(schemars::JsonSchema))]
#[serde(
    remote = "RenderingContent",
    rename_all = "camelCase",
    deny_unknown_fields
)]
pub(crate) struct RenderingContentDef {
    #[serde(default, deserialize_with = "facet_ordering")]
    #[cfg_attr(feature = "json-schema", schemars(with = "Option<FacetOrderingDef>"))]
    facet_ordering: Option<FacetOrdering>,
}

#[derive(Deserialize)]
#[cfg_attr(feature = "json-schema", derive(schemars::JsonSchema))]
#[serde(
    remote = "FacetOrdering",
    rename_all = "camelCase",
    deny_unknown_fields
)]
struct FacetOrderingDef {
    #[serde(default, deserialize_with = "facet_ordering_facets")]
    #[cfg_attr(
        feature = "json-schema",
        schemars(with = "Option<FacetOrderingFacetsDef>")
    )]
    facets: Option<FacetOrderingFacets>,
    #[serde(default, deserialize_with = "facet_ordering_values")]
    #[cfg_attr(
        feature = "json-schema",
        schemars(with = "BTreeMap<String, FacetOrderingValuesDef>")
    )]
    values: BTreeMap<String, FacetOrderingValues>,
}

#[derive(Deserialize)]
#[cfg_attr(feature = "json-schema", derive(schemars::JsonSchema))]
#[serde(
    remote = "FacetOrderingFacets",
    rename_all = "camelCase",
    deny_unknown_fields
)]
struct FacetOrderingFacetsDef {
    #[serde(default)]
    order: Vec<String>,
}

#[derive(Deserialize)]
#[cfg_attr(feature = "json-schema", derive(schemars::JsonSchema))]
#[serde(
    remote = "FacetOrderingValues",
    rename_all = "camelCase",
    deny_unknown_fields
)]
struct FacetOrderingValuesDef {
    #[serde(default)]
    order: Vec<String>,
    #[serde(default)]
    #[cfg_attr(
        feature = "json-schema",
        schemars(schema_with = "json_schema::facet_sort_order")
    )]
    sort_remaining_by: Option<String>,
}

#[derive(Deserialize)]
#[cfg_attr(feature = "json-schema", derive(schemars::JsonSchema))]
#[serde(remote = "SearchDefaults", deny_unknown_fields)]
pub(crate) struct SearchDefaultsDef {
    /// Hits per page. Default: 20.
    limit: Option<usize>,
    /// How many of the best matches are ranked and can be paged through. `0` ranks all. Default: 500.
    candidate_limit: Option<usize>,
    /// How many values a facet has in the response at most. Default: 20.
    facet_limit: Option<usize>,
    /// Order of the values of a facet: the most frequent first, or by name. Default: `"count"`.
    #[cfg_attr(
        feature = "json-schema",
        schemars(schema_with = "json_schema::facet_sort_order")
    )]
    #[serde(default)]
    sort_facet_values_by: Option<FacetSortOrder>,
    /// Stored fields that hits have. `"*"` stands for all, and `"-name"` leaves one out. Default: none.
    attributes_to_retrieve: Option<Vec<String>>,
    /// Whether hits also have their stored fields with the matches marked. Default: false.
    highlight: Option<bool>,
    /// Stored fields to mark matches in. Needs `highlight = true`. Default: those that hits return.
    attributes_to_highlight: Option<Vec<String>>,
    /// Stored fields to return an excerpt of around the matches. `"description:20"` returns 20 words.
    attributes_to_snippet: Option<Vec<String>>,
    /// Whether hits need all words of the query, instead of any of them. Default: false.
    match_all_terms: Option<bool>,
    /// Which words of the query also find longer words that start with them. Default: `"prefixLast"`.
    #[cfg_attr(
        feature = "json-schema",
        schemars(schema_with = "json_schema::query_type")
    )]
    #[serde(default)]
    query_type: Option<QueryType>,
    /// Which words to drop if no document has all of them. With any value, hits need all words at first.
    #[cfg_attr(
        feature = "json-schema",
        schemars(schema_with = "json_schema::remove_words")
    )]
    #[serde(default)]
    remove_words_if_no_results: Option<RemoveWordsIfNoResults>,
    /// Whether words with typos match. `"min"` and `"strict"` keep only hits with the fewest. Default: true.
    #[cfg_attr(
        feature = "json-schema",
        schemars(schema_with = "json_schema::typo_tolerance")
    )]
    #[serde(default)]
    typo_tolerance: Option<TypoToleranceMode>,
    /// Length from which a word may have one typo. Default: 4.
    #[cfg_attr(feature = "json-schema", schemars(range(min = 2)))]
    min_word_size_for_1_typo: Option<usize>,
    /// Length from which a word may have two typos. Default: 8.
    #[cfg_attr(feature = "json-schema", schemars(range(min = 3)))]
    min_word_size_for_2_typos: Option<usize>,
    /// Text fields in which words with typos do not match.
    disable_typo_tolerance_on_attributes: Option<Vec<String>>,
    /// Whether to ignore words such as "the", or the languages to do so for. Default: false.
    #[cfg_attr(
        feature = "json-schema",
        schemars(schema_with = "json_schema::languages")
    )]
    #[serde(default)]
    remove_stop_words: Option<LanguageOption>,
    /// Whether singular and plural match each other, or the languages to do so for. Default: false.
    #[cfg_attr(
        feature = "json-schema",
        schemars(schema_with = "json_schema::languages")
    )]
    #[serde(default)]
    ignore_plurals: Option<LanguageOption>,
    /// Languages for `remove_stop_words` and `ignore_plurals` if they are `true`. Default: `["en", "ja"]`.
    query_languages: Option<Vec<String>>,
    /// Weights of numeric fields that raise the score, such as `{ sales_30d = 0.3 }`.
    boost: Option<BTreeMap<String, f64>>,
    /// Percentage of the best text score that hits of a sorted search need.
    #[cfg_attr(feature = "json-schema", schemars(range(min = 0, max = 100)))]
    relevancy_strictness: Option<u32>,
    /// How many hits to keep of each group. `true` keeps one. Needs `attribute_for_distinct`.
    #[cfg_attr(
        feature = "json-schema",
        schemars(schema_with = "json_schema::distinct")
    )]
    #[serde(default)]
    distinct: Option<DistinctConfig>,
}

/// Reads `[search]`.
pub(crate) fn search_defaults<'de, D>(deserializer: D) -> Result<SearchDefaults, D::Error>
where
    D: Deserializer<'de>,
{
    SearchDefaultsDef::deserialize(deserializer)
}

/// Reads `[[rules]]`.
pub(crate) fn rules<'de, D>(deserializer: D) -> Result<Vec<MerchandisingRule>, D::Error>
where
    D: Deserializer<'de>,
{
    #[derive(Deserialize)]
    struct Strict(#[serde(with = "RuleDef")] MerchandisingRule);

    let rules = Vec::<Strict>::deserialize(deserializer)?;
    Ok(rules.into_iter().map(|Strict(rule)| rule).collect())
}

/// Reads `[rendering_content]`.
pub(crate) fn rendering_content<'de, D>(
    deserializer: D,
) -> Result<Option<RenderingContent>, D::Error>
where
    D: Deserializer<'de>,
{
    #[derive(Deserialize)]
    struct Strict(#[serde(with = "RenderingContentDef")] RenderingContent);

    let content = Option::<Strict>::deserialize(deserializer)?;
    Ok(content.map(|Strict(content)| content))
}

fn facet_ordering<'de, D>(deserializer: D) -> Result<Option<FacetOrdering>, D::Error>
where
    D: Deserializer<'de>,
{
    #[derive(Deserialize)]
    struct Strict(#[serde(with = "FacetOrderingDef")] FacetOrdering);

    let ordering = Option::<Strict>::deserialize(deserializer)?;
    Ok(ordering.map(|Strict(ordering)| ordering))
}

fn facet_ordering_facets<'de, D>(deserializer: D) -> Result<Option<FacetOrderingFacets>, D::Error>
where
    D: Deserializer<'de>,
{
    #[derive(Deserialize)]
    struct Strict(#[serde(with = "FacetOrderingFacetsDef")] FacetOrderingFacets);

    let facets = Option::<Strict>::deserialize(deserializer)?;
    Ok(facets.map(|Strict(facets)| facets))
}

fn facet_ordering_values<'de, D>(
    deserializer: D,
) -> Result<BTreeMap<String, FacetOrderingValues>, D::Error>
where
    D: Deserializer<'de>,
{
    #[derive(Deserialize)]
    struct Strict(#[serde(with = "FacetOrderingValuesDef")] FacetOrderingValues);

    let values = BTreeMap::<String, Strict>::deserialize(deserializer)?;
    let values = values.into_iter();
    Ok(values.map(|(name, Strict(value))| (name, value)).collect())
}

fn json_with_plain_dates<'de, D>(deserializer: D) -> Result<Option<Value>, D::Error>
where
    D: Deserializer<'de>,
{
    let mut value = Option::<Value>::deserialize(deserializer)?;
    value.iter_mut().for_each(make_dates_plain);
    Ok(value)
}

/// Turns TOML dates into strings, because JSON has no dates.
fn make_dates_plain(value: &mut Value) {
    match value {
        Value::Object(map) => {
            if let Some(Value::String(date)) = map.get_mut(TOML_DATE_KEY) {
                *value = Value::String(std::mem::take(date));
            } else {
                map.values_mut().for_each(make_dates_plain);
            }
        }
        Value::Array(items) => items.iter_mut().for_each(make_dates_plain),
        _ => {}
    }
}

/// Adds to `err` what was probably meant, if a key or a value of a fixed set is not known.
pub(crate) fn explain_parse_error(err: toml::de::Error) -> BuildError {
    let Some((unknown, known)) = unknown_name(err.message()) else {
        return err.into();
    };
    let hint = if err.message().starts_with("unknown field") && is_top_level_key(unknown) {
        format!("`{unknown}` has to be above the first `[...]` line")
    } else if let Some(name) = closest_name(unknown, known.iter().copied()) {
        format!("did you mean `{name}`?")
    } else {
        return err.into();
    };
    BuildError::InvalidSchema(format!("{}\n{hint}", err.to_string().trim_end()))
}

/// Returns the unknown name in the `message` of a `serde` error, and those it could have been.
fn unknown_name(message: &str) -> Option<(&str, Vec<&str>)> {
    if !message.starts_with("unknown field `") && !message.starts_with("unknown variant `") {
        return None;
    }
    let mut names = message.split('`').skip(1).step_by(2);
    Some((names.next()?, names.collect()))
}

fn is_top_level_key(name: &str) -> bool {
    // No key is empty, so the error lists all that there are.
    toml::from_str::<SchemaConfig>("\"\" = 0")
        .err()
        .and_then(|err| Some(unknown_name(err.message())?.1.contains(&name)))
        .unwrap_or(false)
}

/// Returns the one of `names` that `name` is most likely a misspelling of.
pub(crate) fn closest_name<'a>(
    name: &str,
    names: impl IntoIterator<Item = &'a str>,
) -> Option<&'a str> {
    // One mistake in short names, and up to three in long ones
    let max_mistakes = (name.chars().count() / 3).clamp(1, 3);
    names
        .into_iter()
        .filter_map(|known| {
            let mistakes = damerau_levenshtein_within(name, known, max_mistakes)?;
            Some((mistakes, known))
        })
        .min()
        .map(|(_, known)| known)
}
