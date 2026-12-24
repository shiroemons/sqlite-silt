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

use crate::{BuildError, SchemaConfig};

/// Object that the `toml` crate turns a date into if it is read as something else.
const TOML_DATE_KEY: &str = "$__toml_private_datetime";

#[derive(Deserialize)]
#[serde(remote = "MerchandisingRule", deny_unknown_fields)]
struct RuleDef {
    #[serde(default)]
    id: Option<String>,
    #[serde(default)]
    when_query_contains: Option<String>,
    #[serde(default)]
    contexts: Vec<String>,
    #[serde(default)]
    external_ids: Vec<i64>,
    #[serde(default)]
    action: RuleAction,
    #[serde(default, deserialize_with = "json_with_plain_dates")]
    user_data: Option<Value>,
}

#[derive(Deserialize)]
#[serde(
    remote = "RenderingContent",
    rename_all = "camelCase",
    deny_unknown_fields
)]
struct RenderingContentDef {
    #[serde(default, deserialize_with = "facet_ordering")]
    facet_ordering: Option<FacetOrdering>,
}

#[derive(Deserialize)]
#[serde(
    remote = "FacetOrdering",
    rename_all = "camelCase",
    deny_unknown_fields
)]
struct FacetOrderingDef {
    #[serde(default, deserialize_with = "facet_ordering_facets")]
    facets: Option<FacetOrderingFacets>,
    #[serde(default, deserialize_with = "facet_ordering_values")]
    values: BTreeMap<String, FacetOrderingValues>,
}

#[derive(Deserialize)]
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
#[serde(
    remote = "FacetOrderingValues",
    rename_all = "camelCase",
    deny_unknown_fields
)]
struct FacetOrderingValuesDef {
    #[serde(default)]
    order: Vec<String>,
    #[serde(default)]
    sort_remaining_by: Option<String>,
}

#[derive(Deserialize)]
#[serde(remote = "SearchDefaults", deny_unknown_fields)]
struct SearchDefaultsDef {
    limit: Option<usize>,
    candidate_limit: Option<usize>,
    facet_limit: Option<usize>,
    sort_facet_values_by: Option<FacetSortOrder>,
    attributes_to_retrieve: Option<Vec<String>>,
    highlight: Option<bool>,
    attributes_to_highlight: Option<Vec<String>>,
    attributes_to_snippet: Option<Vec<String>>,
    match_all_terms: Option<bool>,
    query_type: Option<QueryType>,
    remove_words_if_no_results: Option<RemoveWordsIfNoResults>,
    typo_tolerance: Option<TypoToleranceMode>,
    min_word_size_for_1_typo: Option<usize>,
    min_word_size_for_2_typos: Option<usize>,
    disable_typo_tolerance_on_attributes: Option<Vec<String>>,
    remove_stop_words: Option<LanguageOption>,
    ignore_plurals: Option<LanguageOption>,
    query_languages: Option<Vec<String>>,
    boost: Option<BTreeMap<String, f64>>,
    relevancy_strictness: Option<u32>,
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
