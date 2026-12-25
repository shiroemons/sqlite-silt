//! Tests that every way to search is in the search log.

use serde_json::Value;
use silt_builder::export_synthetic_dataset_with_options;
use silt_engine::CatalogPreset;

use super::*;
use crate::search_log::tests::SharedOutput;

/// A server whose log a test can read.
struct LoggedServer {
    index_path: PathBuf,
    registry: ServeRegistry,
    config: ServeConfig,
    output: SharedOutput,
}

impl LoggedServer {
    fn start(name: &str) -> Result<Self> {
        let file = format!("silt_{name}_{}.silt", std::process::id());
        let index_path = std::env::temp_dir().join(file);
        let preset = CatalogPreset::Custom(50);
        let _ = export_synthetic_dataset_with_options(preset, None, &index_path, true)?;
        let output = SharedOutput::default();
        let config = ServeConfig {
            search_log: Some(Arc::new(SearchLog::new(output.clone()))),
            ..ServeConfig::default()
        };
        let registry = ServeRegistry::open_initial("shop", &index_path, &config)?;
        Ok(Self {
            index_path,
            registry,
            config,
            output,
        })
    }

    /// Returns the status and the body of the response, and the new lines of the log.
    fn send(&self, request: &HttpRequest) -> Result<(u16, Value, Vec<Value>)> {
        let response = dispatch_request(request, &self.registry, &self.config);
        let body = serde_json::from_slice(&response.body)?;
        Ok((response.status, body, self.output.take_lines()))
    }
}

impl Drop for LoggedServer {
    fn drop(&mut self) {
        let _ = std::fs::remove_file(&self.index_path);
    }
}

fn post(path: &str, body: &Value) -> HttpRequest {
    HttpRequest {
        method: "POST".to_owned(),
        path: path.to_owned(),
        body: body.to_string().into_bytes(),
        ..HttpRequest::default()
    }
}

/// Returns the IDs that `pointer` finds in every element of `hits`, as text.
fn ids(hits: &Value, key: &str) -> Vec<Value> {
    let hits = hits.as_array().into_iter().flatten();
    hits.filter_map(|hit| hit.get(key))
        .map(|id| id.as_str().map_or_else(|| id.to_string(), str::to_owned))
        .map(Value::String)
        .collect()
}

#[test]
fn native_searches_are_logged_with_user_and_trace() -> Result<()> {
    let server = LoggedServer::start("log_native")?;
    let trace_id = "4bf92f3577b34da6a3ce929d0e0e4736";
    let query = json!({
        "q": "マグ", "limit": 3, "offset": 1, "click_analytics": true,
        "filter": { "price_yen": { "gte": 1 } }, "sort": ["price_yen:asc"],
    });
    let mut request = post("/indexes/shop/search", &query);
    request.user_token = Some("user-1".to_owned());
    request.trace_id = Some(trace_id.to_owned());
    let (status, body, lines) = server.send(&request)?;
    assert_eq!(status, 200);
    let hit_ids = ids(&body["hits"], "external_id");
    assert_ne!(hit_ids, [Value::Null; 0]);
    let expected = json!({
        "severity": "INFO", "event": "search", "index": "shop", "status": 200,
        "query": "マグ", "query_normalized": "まぐ", "query_id": body["query_id"],
        "total_hits": body["total_hits"], "hit_ids": hit_ids, "offset": 1, "limit": 3,
        "filters": "price_yen >= 1", "sort": "price_yen:asc",
        "user_token": "user-1", "trace_id": trace_id,
    });
    assert_eq!(lines, [expected]);

    let get = HttpRequest {
        method: "GET".to_owned(),
        path: "/indexes/shop/search".to_owned(),
        query_string: "q=kinto&limit=1".to_owned(),
        ..HttpRequest::default()
    };
    let (_, _, lines) = server.send(&get)?;
    let [line] = lines.as_slice() else {
        anyhow::bail!("expected one line: {lines:?}");
    };
    assert_eq!(
        (&line["query"], &line["limit"]),
        (&json!("kinto"), &json!(1))
    );
    Ok(())
}

#[test]
fn searches_that_fail_are_logged_with_the_reason() -> Result<()> {
    let server = LoggedServer::start("log_failed")?;
    let native = "/indexes/shop/search";
    let algolia = "/1/indexes/shop/query";
    for (path, body, status, query) in [
        (native, json!({ "q": "マグ", "limit": 5_000 }), 400, "マグ"),
        (native, json!({ "q": 1 }), 400, ""),
        ("/indexes/other/search", json!({ "q": "マグ" }), 404, ""),
        (
            algolia,
            json!({ "query": "マグ", "hitsPerPage": 5_000 }),
            400,
            "マグ",
        ),
        (
            algolia,
            json!({ "query": "マグ", "filters": "a:" }),
            400,
            "マグ",
        ),
        (
            "/1/indexes/other/query",
            json!({ "query": "マグ" }),
            404,
            "",
        ),
    ] {
        let (answered, response, lines) = server.send(&post(path, &body))?;
        assert_eq!(answered, status, "{path} {body}");
        let [line] = lines.as_slice() else {
            anyhow::bail!("expected one line for {path} {body}: {lines:?}");
        };
        assert_eq!(line["status"], json!(status));
        assert_eq!(line["severity"], "WARNING");
        assert_eq!(line["error"], response["error"]);
        assert_eq!(line["query"], query, "{path} {body}");
        assert_eq!(line.get("total_hits"), None);
    }
    Ok(())
}

#[test]
fn instantsearch_logs_what_the_user_searched_for() -> Result<()> {
    let server = LoggedServer::start("log_instantsearch")?;
    // The second search is the one with which InstantSearch counts the values of a selected facet, and
    // the third one is what it sends while the user searches in the list of values.
    let batch = json!({ "requests": [
        {
            "indexName": "shop:price_yen:desc",
            "params": {
                "query": "マグ", "hitsPerPage": 2, "page": 1, "clickAnalytics": true,
                "userToken": "anonymous-1", "analyticsTags": ["web", "top"],
                "facetFilters": [["category:アウトドア・キャンプ", "category:キッチン・食器"]],
            },
        },
        {
            "indexName": "shop",
            "params": "query=%E3%83%9E%E3%82%B0&hitsPerPage=0&analytics=false&clickAnalytics=false",
        },
        { "indexName": "shop", "type": "facet", "facet": "category", "params": "facetQuery=a" },
    ]});
    let mut request = post("/1/indexes/*/queries", &batch);
    request.user_token = Some("from-header".to_owned());
    let (status, body, lines) = server.send(&request)?;
    assert_eq!(status, 200, "{body}");
    let result = &body["results"][0];
    assert!(result["queryID"].is_string());
    let expected = json!({
        "severity": "INFO", "event": "search", "index": "shop", "status": 200,
        "query": "マグ", "query_normalized": "まぐ", "query_id": result["queryID"],
        "total_hits": result["nbHits"], "hit_ids": ids(&result["hits"], "objectID"),
        "offset": 2, "limit": 2, "filters": "category:\"アウトドア・キャンプ\" OR category:\"キッチン・食器\"", "sort": "price_yen:desc",
        "user_token": "anonymous-1", "tags": ["web", "top"],
    });
    let mut lines = lines;
    if let Some(fields) = lines.first_mut().and_then(Value::as_object_mut) {
        // Without hits there would be no IDs, and the test would compare nothing.
        assert!(fields.contains_key("hit_ids"), "{fields:?}");
    }
    assert_eq!(lines, [expected]);
    Ok(())
}

#[test]
fn requests_that_are_no_searches_are_not_logged() -> Result<()> {
    let mut server = LoggedServer::start("log_others")?;
    let facet_values = post(
        "/1/indexes/shop/facets/category/query",
        &json!({ "facetQuery": "" }),
    );
    let health = HttpRequest {
        method: "GET".to_owned(),
        path: "/health".to_owned(),
        ..HttpRequest::default()
    };
    for request in [&facet_values, &health] {
        let (status, _, lines) = server.send(request)?;
        assert_eq!((status, lines), (200, Vec::new()));
    }
    server.config.api_key = Some("secret".to_owned());
    let (status, _, lines) = server.send(&post("/indexes/shop/search", &json!({ "q": "a" })))?;
    assert_eq!((status, lines), (401, Vec::new()));
    Ok(())
}
