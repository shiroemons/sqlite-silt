#![forbid(unsafe_code)]
//! Tests of `[search]`: what a schema may have there, and what searches do with it.

use std::path::Path;

use serde_json::{Value, json};
use silt_engine::{Index, LoweredDefault, SearchDefaults, SearchPolicy};

#[path = "common/search_defaults.rs"]
mod common;

use common::{TempIndex, TestResult, check_every_key};

fn search(path: &Path, query: &str) -> TestResult<Value> {
    let index = Index::open(path)?;
    let query = index.query_from_json(query)?;
    Ok(serde_json::to_value(index.search(&query)?)?)
}

fn search_with(policy: &SearchPolicy, path: &Path, query: &str) -> TestResult<Value> {
    let index = Index::open(path)?;
    let query = index.query_from_json_with_policy(query, policy)?;
    Ok(serde_json::to_value(
        index.search_with_policy(&query, policy)?,
    )?)
}

#[test]
fn every_key_applies_to_queries_that_leave_it_out() -> TestResult {
    check_every_key(search)
}

#[test]
fn every_key_applies_with_a_policy() -> TestResult {
    let policy = SearchPolicy {
        // Queries can opt out of `candidate_limit` with 0.
        max_candidate_limit: usize::MAX,
        ..SearchPolicy::default()
    };
    check_every_key(|path, query| search_with(&policy, path, query))
}

fn hit_count(response: &Value) -> Option<usize> {
    response.get("hits")?.as_array().map(Vec::len)
}

#[test]
fn null_leaves_a_parameter_out_only_where_it_did_before() -> TestResult {
    let index = TempIndex::with_defaults("limit = 2\nattributes_to_retrieve = [\"title\"]")?;
    let left_out = search(index.path(), r#"{"q":"mug"}"#)?;
    let null = search(index.path(), r#"{"q":"mug","attributes_to_retrieve":null}"#)?;
    assert_eq!(null, left_out);
    assert!(search(index.path(), r#"{"q":"mug","limit":null}"#).is_err());
    Ok(())
}

#[test]
fn queries_that_want_any_word_get_no_default_that_needs_all() -> TestResult {
    let index = TempIndex::with_defaults("remove_words_if_no_results = \"lastWords\"")?;
    let all = search(index.path(), r#"{"q":"blue mug"}"#)?;
    assert_eq!(hit_count(&all), Some(2));
    let any = search(index.path(), r#"{"q":"blue mug","match_all_terms":false}"#)?;
    assert_eq!(hit_count(&any), Some(6));
    Ok(())
}

#[test]
fn a_table_is_replaced_as_a_whole() -> TestResult {
    let index = Index::open(TempIndex::with_defaults("boost = { price = 1.5 }")?.path())?;
    let query = index.query_from_json(r#"{"boost":{"stock":2.0}}"#)?;
    assert_eq!(query.boost, [("stock".to_owned(), 2.0)].into());
    Ok(())
}

#[test]
fn defaults_are_lowered_to_what_a_policy_allows() -> TestResult {
    let index = TempIndex::with_defaults("limit = 5\nfacet_limit = 3\ncandidate_limit = 0")?;
    let policy = SearchPolicy {
        max_limit: 2,
        max_facet_limit: 1,
        max_candidate_limit: 100,
        ..SearchPolicy::default()
    };
    let query = r#"{"q":"mug","facets":["brand"]}"#;
    let response = search_with(&policy, index.path(), query)?;
    assert_eq!(hit_count(&response), Some(2));
    let brands = response.pointer("/facets/brand").and_then(Value::as_array);
    assert_eq!(brands.map(Vec::len), Some(1));

    let lowered = |key, from, to| LoweredDefault { key, from, to };
    let defaults = Index::open(index.path())?.search_defaults().clone();
    let all: Vec<_> = defaults.lowered_by(&policy).collect();
    assert_eq!(
        all,
        [
            lowered("limit", 5, 2),
            lowered("facet_limit", 3, 1),
            lowered("candidate_limit", 0, 100)
        ]
    );
    assert!(defaults.check_with_policy(&policy).is_ok());

    // What a query asks for is still refused.
    for query in [
        r#"{"limit":3}"#,
        r#"{"facet_limit":2}"#,
        r#"{"candidate_limit":0}"#,
    ] {
        assert!(
            search_with(&policy, index.path(), query).is_err(),
            "{query}"
        );
    }
    Ok(())
}

#[test]
fn built_in_defaults_are_lowered_too() -> TestResult {
    let index = TempIndex::with_defaults("")?;
    let policy = SearchPolicy {
        max_limit: 4,
        ..SearchPolicy::default()
    };
    let response = search_with(&policy, index.path(), r#"{"q":"mug"}"#)?;
    assert_eq!(hit_count(&response), Some(4));
    let by_window = SearchPolicy {
        max_total_window: 3,
        ..SearchPolicy::default()
    };
    let response = search_with(&by_window, index.path(), r#"{"q":"mug"}"#)?;
    assert_eq!(hit_count(&response), Some(3));
    Ok(())
}

#[test]
fn an_offset_needs_a_limit_if_the_default_is_lowered() -> TestResult {
    let index = TempIndex::with_defaults("limit = 5")?;
    let policy = SearchPolicy {
        max_limit: 2,
        ..SearchPolicy::default()
    };
    let error = search_with(&policy, index.path(), r#"{"q":"mug","offset":2}"#)
        .err()
        .map_or_default(|err| err.to_string());
    assert!(error.contains("`offset` needs a `limit`"), "{error}");
    let query = r#"{"q":"mug","offset":2,"limit":2}"#;
    assert_eq!(
        hit_count(&search_with(&policy, index.path(), query)?),
        Some(2)
    );
    // Nothing is lowered here.
    let query = r#"{"q":"mug","offset":2}"#;
    let response = search_with(&SearchPolicy::default(), index.path(), query)?;
    assert_eq!(hit_count(&response), Some(4));
    Ok(())
}

#[test]
fn a_policy_without_hits_still_refuses_to_search_for_some() -> TestResult {
    let index = TempIndex::with_defaults("limit = 5")?;
    let policy = SearchPolicy {
        max_limit: 0,
        ..SearchPolicy::default()
    };
    assert!(search_with(&policy, index.path(), r#"{"q":"mug"}"#).is_err());
    assert!(search_with(&policy, index.path(), r#"{"q":"mug","limit":0}"#).is_ok());
    let index = Index::open(index.path())?;
    assert!(index.search_defaults().check_with_policy(&policy).is_ok());
    Ok(())
}

#[test]
fn defaults_with_hidden_attributes_do_not_fit_a_policy() -> TestResult {
    let search = "highlight = true\nattributes_to_retrieve = [\"title\", \"price\"]\n\
                  attributes_to_highlight = [\"title\", \"body\"]\nboost = { price = 1.0 }";
    let index = Index::open(TempIndex::with_defaults(search)?.path())?;
    let policy = |names: &[&str], for_queries: &[&str]| {
        let list = |names: &[&str]| names.iter().map(|&name| name.to_owned()).collect();
        SearchPolicy {
            allowed_attributes: Some(list(names)),
            allowed_query_attributes: Some(list(for_queries)),
            ..SearchPolicy::strict_public()
        }
    };
    let defaults = index.search_defaults();
    let fits = policy(&["title", "body", "price"], &[]);
    assert!(defaults.check_with_policy(&fits).is_ok());
    assert_eq!(index.info_with_policy(&fits).search_defaults, *defaults);
    let hides = policy(&["title"], &["brand"]);
    assert!(defaults.check_with_policy(&hides).is_err());

    // The information about the index does not have the names either.
    let info = serde_json::to_value(index.info_with_policy(&hides))?;
    assert_eq!(
        info.get("search_defaults"),
        Some(&json!({
            "highlight": true,
            "attributes_to_retrieve": ["title"],
            "attributes_to_highlight": ["title"],
        }))
    );
    Ok(())
}

#[test]
fn info_has_the_defaults_that_apply() -> TestResult {
    let index = Index::open(TempIndex::with_defaults("limit = 100")?.path())?;
    let limit = |policy: &SearchPolicy| index.info_with_policy(policy).search_defaults.limit;
    assert_eq!(limit(&SearchPolicy::default()), Some(100));
    assert_eq!(limit(&SearchPolicy::strict_public()), Some(50));

    // Indexes without defaults have the same information as before.
    let plain = Index::open(TempIndex::with_defaults("")?.path())?;
    let info = serde_json::to_value(plain.info())?;
    assert_eq!(info.get("search_defaults"), None);
    assert_eq!(info.get("ignored_search_defaults"), None);
    assert!(plain.metadata().search_defaults.is_empty());
    assert_eq!(*plain.search_defaults(), SearchDefaults::default());
    Ok(())
}
