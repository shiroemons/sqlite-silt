//! Tests that searches with the CLI and over HTTP use the defaults of the index.

use super::*;
use crate::{KeyArgs, cmd_query};

#[path = "../../../silt-builder/tests/common/search_defaults.rs"]
mod common;

use common::{TempIndex, TestResult, check_every_key};

/// Searches the index at `path`, and returns the status and the body.
fn request(
    path: &Path,
    policy: &SearchPolicy,
    method: &str,
    query_string: &str,
    body: &str,
) -> TestResult<(u16, serde_json::Value)> {
    send(
        path,
        policy,
        method,
        "/indexes/default/search",
        query_string,
        body,
    )
}

/// Serves the index at `path` for a single request, and returns the status and the body.
fn send(
    path: &Path,
    policy: &SearchPolicy,
    method: &str,
    url_path: &str,
    query_string: &str,
    body: &str,
) -> TestResult<(u16, serde_json::Value)> {
    let config = ServeConfig {
        search_policy: policy.clone(),
        ..ServeConfig::default()
    };
    let registry = ServeRegistry::open_initial("default", path, &config)?;
    let request = HttpRequest {
        method: method.to_owned(),
        path: url_path.to_owned(),
        query_string: query_string.to_owned(),
        authorization: None,
        api_key_header: None,
        host: None,
        origin: None,
        keep_alive: false,
        body: body.as_bytes().to_vec(),
    };
    let response = dispatch_request(&request, &registry, &config);
    let mut body: serde_json::Value = serde_json::from_slice(&response.body)?;
    if let Some(body) = body.as_object_mut() {
        body.remove("processing_time_ms");
    }
    Ok((response.status, body))
}

/// Sends an `InstantSearch` request with `params`.
fn instant_search(
    path: &Path,
    policy: &SearchPolicy,
    params: &str,
) -> TestResult<(u16, serde_json::Value)> {
    let body = json!({ "params": params }).to_string();
    send(path, policy, "POST", "/1/indexes/default/query", "", &body)
}

fn get(path: &Path, policy: &SearchPolicy, query: &str) -> TestResult<(u16, serde_json::Value)> {
    request(path, policy, "GET", query, "")
}

fn ids(response: &serde_json::Value) -> Vec<i64> {
    let hits = response.get("hits").and_then(serde_json::Value::as_array);
    let ids = hits
        .into_iter()
        .flatten()
        .filter_map(|hit| hit.get("external_id")?.as_i64());
    ids.collect()
}

#[test]
fn queries_on_the_command_line_use_the_defaults() -> TestResult {
    check_every_key(|path, query| {
        let mut out = Vec::new();
        cmd_query(path, query, &KeyArgs::default(), &mut out)?;
        Ok(serde_json::from_slice(&out)?)
    })
}

#[test]
fn posted_queries_use_the_defaults() -> TestResult {
    let policy = SearchPolicy {
        max_candidate_limit: usize::MAX,
        ..SearchPolicy::default()
    };
    check_every_key(|path, query| {
        let (status, response) = request(path, &policy, "POST", "", query)?;
        assert_eq!(status, 200, "{response}");
        Ok(response)
    })
}

#[test]
fn queries_in_urls_use_the_defaults_except_for_what_they_have() -> TestResult {
    let policy = SearchPolicy::default();
    let search = "limit = 2\nhighlight = true\nattributes_to_retrieve = [\"title\"]\n\
                  match_all_terms = true";
    let index = TempIndex::with_defaults(search)?;
    let plain = TempIndex::with_defaults("")?;
    let posted = |query: &str| request(plain.path(), &policy, "POST", "", query);

    let all = r#"{"q":"blue mug","limit":2,"highlight":true,"attributes_to_retrieve":["title"],"match_all_terms":true}"#;
    assert_eq!(get(index.path(), &policy, "q=blue+mug")?, posted(all)?);
    let other =
        r#"{"q":"blue mug","limit":1,"attributes_to_retrieve":["price"],"match_all_terms":true}"#;
    let query = "q=blue+mug&limit=1&highlight=false&attributes=price";
    assert_eq!(get(index.path(), &policy, query)?, posted(other)?);
    Ok(())
}

#[test]
fn a_smaller_max_limit_lowers_the_default_but_refuses_other_limits() -> TestResult {
    let plain = TempIndex::with_defaults("")?;
    let policy = SearchPolicy {
        max_limit: 2,
        ..SearchPolicy::default()
    };
    let post = |body: &str| request(plain.path(), &policy, "POST", "", body);
    for (status, response) in [
        get(plain.path(), &policy, "q=mug")?,
        post(r#"{"q":"mug"}"#)?,
    ] {
        assert_eq!((status, ids(&response).len()), (200, 2), "{response}");
    }
    for (status, response) in [
        get(plain.path(), &policy, "q=mug&limit=3")?,
        get(plain.path(), &policy, "q=mug&offset=2")?,
        post(r#"{"q":"mug","limit":3}"#)?,
        post(r#"{"q":"mug","offset":2}"#)?,
    ] {
        assert_eq!(status, 400, "{response}");
    }
    let (status, _) = get(plain.path(), &policy, "q=mug&offset=2&limit=2")?;
    assert_eq!(status, 200);
    Ok(())
}

#[test]
fn indexes_whose_defaults_a_policy_refuses_are_not_served() -> TestResult {
    let good = TempIndex::with_defaults("attributes_to_retrieve = [\"title\"]")?;
    let hidden = TempIndex::with_defaults("attributes_to_retrieve = [\"title\", \"price\"]")?;
    let config = ServeConfig {
        search_policy: SearchPolicy::default().with_allowed_attributes(["title".to_owned()].into()),
        ..ServeConfig::default()
    };
    let policy = &config.search_policy;
    let refused = ServeRegistry::open_initial("shop", hidden.path(), &config);
    let error = refused.err().ok_or("the server started")?;
    assert!(format!("{error:#}").contains("`price`"), "{error:#}");

    let registry = ServeRegistry::open_initial("shop", good.path(), &config)?;
    let served = registry.get("shop")?;
    let reload = |index: &TempIndex| {
        registry.reload("shop", &index.path().display().to_string(), None, policy)
    };
    let (status, _, message) = reload(&hidden).err().ok_or("the index was replaced")?;
    assert_eq!(status, 400);
    assert!(!message.contains("price"), "{message}");
    assert!(Arc::ptr_eq(&served, &registry.get("shop")?));

    reload(&good).map_err(|(_, _, message)| message)?;
    assert!(!Arc::ptr_eq(&served, &registry.get("shop")?));
    Ok(())
}

#[test]
fn instant_search_counts_pages_of_the_lowered_size() -> TestResult {
    let policy = SearchPolicy {
        max_limit: 2,
        ..SearchPolicy::default()
    };
    for search in ["", "limit = 200"] {
        let index = TempIndex::with_defaults(search)?;
        let mut found = Vec::new();
        for page in 0..3 {
            let params = format!("query=mug&page={page}");
            let (status, result) = instant_search(index.path(), &policy, &params)?;
            assert_eq!(status, 200, "{result}");
            let number = |key| result.get(key).and_then(serde_json::Value::as_u64);
            let pages = ["hitsPerPage", "nbPages", "nbHits"].map(number);
            assert_eq!(pages, [Some(2), Some(3), Some(6)], "{result}");
            let hits = result.get("hits").and_then(serde_json::Value::as_array);
            let ids = hits
                .into_iter()
                .flatten()
                .map(|hit| hit["objectID"].clone());
            found.extend(ids.map(|id| id.to_string()));
        }
        found.sort();
        found.dedup();
        assert_eq!(found.len(), 6);

        for (params, expected) in [
            ("query=mug&offset=2", 400),
            ("query=mug&offset=0", 200),
            ("query=mug&offset=2&length=2", 200),
            ("query=mug&hitsPerPage=3", 400),
        ] {
            let (status, result) = instant_search(index.path(), &policy, params)?;
            assert_eq!(status, expected, "{params}: {result}");
        }
    }
    Ok(())
}
