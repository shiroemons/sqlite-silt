#![forbid(unsafe_code)]
//! Zero-dependency HTTP search server and embedded playground UI (`silt serve`).
//!
//! Provides Meilisearch/Algolia-style JSON endpoints over `std::net::TcpListener` with
//! lock-free `Arc<Index>` reads and zero-downtime hot reloads (`POST /indexes/:alias/reload`).

use std::collections::HashMap;
use std::io::{BufRead, BufReader, Read, Write};
use std::net::{TcpListener, TcpStream};
use std::path::Path;
use std::sync::{Arc, RwLock};
use std::thread;
use std::time::{Duration, Instant};

use anyhow::{Context, Result};
use serde_json::json;
use silt_engine::{Index, Query, SearchScratch, SortSpec};

use crate::instantsearch::{handle_algolia_facet_values_query, handle_algolia_multi_queries};

const PLAYGROUND_HTML: &str = include_str!("playground.html");
const MAX_REQUEST_BODY_BYTES: usize = 1_048_576;
const MAX_HEADER_LINES: usize = 64;

/// Thread-safe alias registry shared across HTTP worker threads.
#[derive(Debug, Default)]
#[expect(
    clippy::redundant_pub_crate,
    reason = "pub(crate) satisfies rustc unreachable_pub inside private binary module"
)]
pub(crate) struct ServeRegistry {
    indices: RwLock<HashMap<String, Arc<Index>>>,
}

impl ServeRegistry {
    /// Opens an initial `.silt` file under `alias`.
    ///
    /// # Errors
    /// Returns an error if the index file fails validation or cannot be opened.
    fn open_initial(alias: &str, path: &Path) -> Result<Self> {
        let index = Arc::new(
            Index::open(path)
                .with_context(|| format!("failed to open index `{}`", path.display()))?,
        );
        let mut map = HashMap::new();
        map.insert(alias.to_owned(), index);
        Ok(Self {
            indices: RwLock::new(map),
        })
    }

    /// Validates a new `.silt` snapshot before atomically swapping `alias`.
    ///
    /// # Errors
    /// Returns an error string if `alias` is empty or the snapshot fails validation.
    fn reload(&self, alias: &str, path: &str) -> std::result::Result<serde_json::Value, String> {
        if alias.trim().is_empty() {
            return Err("index alias must not be empty".to_owned());
        }
        let next = Arc::new(
            Index::open(path)
                .map_err(|err| format!("reload failed for `{alias}` ({path}): {err}"))?,
        );
        let doc_count = next.doc_count();
        let term_count = next.term_count();
        let replaced = {
            let mut guard = self
                .indices
                .write()
                .map_err(|_| "registry write lock poisoned".to_owned())?;
            guard.insert(alias.to_owned(), next).is_some()
        };
        Ok(json!({
            "status": "reloaded",
            "alias": alias,
            "replaced": replaced,
            "doc_count": doc_count,
            "term_count": term_count,
        }))
    }

    pub(crate) fn get(&self, alias: &str) -> std::result::Result<Arc<Index>, String> {
        let guard = self
            .indices
            .read()
            .map_err(|_| "registry read lock poisoned".to_owned())?;
        guard
            .get(alias)
            .cloned()
            .ok_or_else(|| format!("index alias `{alias}` not found"))
    }

    fn list_summaries(&self) -> std::result::Result<Vec<serde_json::Value>, String> {
        let mut pairs: Vec<(String, Arc<Index>)> = {
            let guard = self
                .indices
                .read()
                .map_err(|_| "registry read lock poisoned".to_owned())?;
            guard
                .iter()
                .map(|(k, v)| (k.clone(), Arc::clone(v)))
                .collect()
        };
        pairs.sort_by(|a, b| a.0.cmp(&b.0));
        let mut out = Vec::with_capacity(pairs.len());
        for (alias, idx) in pairs {
            let fast_field_ranges: serde_json::Map<String, serde_json::Value> = idx
                .fast_field_bounds()
                .unwrap_or_default()
                .into_iter()
                .map(|(field, (min, max))| (field, json!({ "min": min, "max": max })))
                .collect();
            out.push(json!({
                "alias": alias,
                "doc_count": idx.doc_count(),
                "term_count": idx.term_count(),
                "fast_fields": idx.fast_field_names(),
                "fast_field_ranges": fast_field_ranges,
                "info": idx.info(),
            }));
        }
        Ok(out)
    }

    fn aliases(&self) -> Vec<String> {
        let Ok(guard) = self.indices.read() else {
            return Vec::new();
        };
        let mut names: Vec<String> = guard.keys().cloned().collect();
        names.sort();
        names
    }
}

/// Parsed HTTP/1.1 request envelope.
#[derive(Debug)]
struct HttpRequest {
    /// HTTP method (`GET`, `POST`, `OPTIONS`, ...).
    method: String,
    /// Path component without query string (e.g. `"/indexes/default/search"`).
    path: String,
    /// Raw query string after `?` (empty if absent).
    query_string: String,
    /// Raw request body bytes.
    body: Vec<u8>,
}

/// Serialized HTTP/1.1 response envelope.
#[derive(Debug)]
#[expect(
    clippy::redundant_pub_crate,
    reason = "pub(crate) satisfies rustc unreachable_pub inside private binary module"
)]
pub(crate) struct HttpResponse {
    /// HTTP status code (e.g. `200`, `400`, `404`).
    status: u16,
    /// Reason phrase (e.g. `"OK"`).
    reason: &'static str,
    /// MIME content type.
    content_type: &'static str,
    /// Response payload bytes.
    body: Vec<u8>,
}

impl HttpResponse {
    pub(crate) fn json(status: u16, reason: &'static str, value: &serde_json::Value) -> Self {
        let body = serde_json::to_vec(value).unwrap_or_else(|_| b"{}".to_vec());
        Self {
            status,
            reason,
            content_type: "application/json; charset=utf-8",
            body,
        }
    }

    fn html(body: &'static str) -> Self {
        Self {
            status: 200,
            reason: "OK",
            content_type: "text/html; charset=utf-8",
            body: body.as_bytes().to_vec(),
        }
    }

    const fn no_content() -> Self {
        Self {
            status: 204,
            reason: "No Content",
            content_type: "text/plain; charset=utf-8",
            body: Vec::new(),
        }
    }

    pub(crate) fn error(status: u16, reason: &'static str, message: &str) -> Self {
        Self::json(status, reason, &json!({ "error": message }))
    }
}

/// Starts the blocking HTTP search server on `host:port`.
///
/// # Errors
/// Returns an error if opening the initial index or binding the TCP listener fails.
#[expect(
    clippy::redundant_pub_crate,
    reason = "pub(crate) satisfies rustc unreachable_pub inside private module serve"
)]
pub(crate) fn run_server(
    index_path: &Path,
    alias: &str,
    host: &str,
    port: u16,
    out: &mut impl Write,
) -> Result<()> {
    let registry = Arc::new(ServeRegistry::open_initial(alias, index_path)?);
    let addr = format!("{host}:{port}");
    let listener =
        TcpListener::bind(&addr).with_context(|| format!("failed to bind HTTP listener {addr}"))?;

    writeln!(out, "Silt HTTP search server listening on http://{addr}")?;
    writeln!(out, "  Playground : http://{addr}/")?;
    writeln!(
        out,
        "  Search API : POST http://{addr}/indexes/{alias}/search"
    )?;
    writeln!(out, "  Algolia/IS : POST http://{addr}/1/indexes/*/queries")?;
    writeln!(
        out,
        "  Reload API : POST http://{addr}/indexes/{alias}/reload"
    )?;
    writeln!(out, "  Health     : GET  http://{addr}/health")?;
    out.flush()?;

    for stream_res in listener.incoming() {
        let Ok(stream) = stream_res else {
            continue;
        };
        let reg = Arc::clone(&registry);
        let _ = thread::spawn(move || {
            let _ = handle_connection(stream, &reg);
        });
    }
    Ok(())
}

fn handle_connection(mut stream: TcpStream, registry: &ServeRegistry) -> Result<()> {
    let _ = stream.set_read_timeout(Some(Duration::from_secs(5)));
    let _ = stream.set_write_timeout(Some(Duration::from_secs(10)));

    let response = match read_http_request(&stream) {
        Ok(Some(req)) => dispatch_request(&req, registry),
        Ok(None) => return Ok(()),
        Err(msg) => HttpResponse::error(400, "Bad Request", &msg),
    };
    write_http_response(&mut stream, &response)
}

fn read_http_request(stream: &TcpStream) -> std::result::Result<Option<HttpRequest>, String> {
    let mut reader = BufReader::new(stream);
    let mut request_line = String::new();
    let n = reader
        .read_line(&mut request_line)
        .map_err(|err| format!("failed to read request line: {err}"))?;
    if n == 0 {
        return Ok(None);
    }

    let mut parts = request_line.split_whitespace();
    let method = parts
        .next()
        .ok_or_else(|| "missing HTTP method".to_owned())?
        .to_owned();
    let target = parts
        .next()
        .ok_or_else(|| "missing HTTP target".to_owned())?;
    let (raw_path, query_string) = target.split_once('?').map_or((target, ""), |(p, q)| (p, q));

    let mut content_length = 0_usize;
    for _ in 0..MAX_HEADER_LINES {
        let mut line = String::new();
        let read = reader
            .read_line(&mut line)
            .map_err(|err| format!("failed to read header: {err}"))?;
        if read == 0 || line == "\r\n" || line == "\n" {
            break;
        }
        if let Some((name, val)) = line.split_once(':')
            && name.trim().eq_ignore_ascii_case("content-length")
        {
            content_length = val
                .trim()
                .parse::<usize>()
                .map_err(|_| "invalid Content-Length header".to_owned())?;
        }
    }

    if content_length > MAX_REQUEST_BODY_BYTES {
        return Err(format!(
            "request body exceeds limit ({MAX_REQUEST_BODY_BYTES} bytes)"
        ));
    }

    let mut body = vec![0_u8; content_length];
    if content_length > 0 {
        reader
            .read_exact(&mut body)
            .map_err(|err| format!("failed to read request body: {err}"))?;
    }

    Ok(Some(HttpRequest {
        method,
        path: percent_decode(raw_path),
        query_string: query_string.to_owned(),
        body,
    }))
}

fn write_http_response(stream: &mut TcpStream, resp: &HttpResponse) -> Result<()> {
    write!(
        stream,
        "HTTP/1.1 {} {}\r\nContent-Type: {}\r\nContent-Length: {}\r\nAccess-Control-Allow-Origin: *\r\nAccess-Control-Allow-Methods: GET, POST, OPTIONS\r\nAccess-Control-Allow-Headers: Content-Type, x-algolia-api-key, x-algolia-application-id, x-algolia-agent\r\nConnection: close\r\n\r\n",
        resp.status,
        resp.reason,
        resp.content_type,
        resp.body.len()
    )?;
    if !resp.body.is_empty() {
        stream.write_all(&resp.body)?;
    }
    stream.flush()?;
    Ok(())
}

/// Routes a parsed [`HttpRequest`] against `registry` and produces an [`HttpResponse`].
#[must_use]
fn dispatch_request(req: &HttpRequest, registry: &ServeRegistry) -> HttpResponse {
    if req.method == "OPTIONS" {
        return HttpResponse::no_content();
    }
    if req.method == "GET" && (req.path == "/" || req.path == "/index.html") {
        return HttpResponse::html(PLAYGROUND_HTML);
    }
    if req.method == "GET" && req.path == "/health" {
        return HttpResponse::json(
            200,
            "OK",
            &json!({ "status": "ok", "aliases": registry.aliases() }),
        );
    }
    if req.method == "GET" && req.path == "/indexes" {
        return match registry.list_summaries() {
            Ok(indexes) => HttpResponse::json(200, "OK", &json!({ "indexes": indexes })),
            Err(msg) => HttpResponse::error(500, "Internal Server Error", &msg),
        };
    }

    let segments: Vec<&str> = req.path.split('/').filter(|s| !s.is_empty()).collect();
    if let ["indexes", alias, action] = segments.as_slice() {
        return match (req.method.as_str(), *action) {
            ("GET", "info") => handle_info(alias, registry),
            ("POST", "search") => handle_post_search(alias, &req.body, registry),
            ("GET", "search") => handle_get_search(alias, &req.query_string, registry),
            ("POST", "reload") => handle_reload(alias, &req.body, registry),
            ("POST", "queries") => handle_algolia_multi_queries(&req.body, registry),
            _ => HttpResponse::error(404, "Not Found", "unsupported endpoint or HTTP method"),
        };
    }
    if req.method == "POST" {
        if let ["1", "indexes", "*", "queries"] = segments.as_slice() {
            return handle_algolia_multi_queries(&req.body, registry);
        }
        if let ["1", "indexes", index_name, "facets", facet_name, "query"] = segments.as_slice() {
            return handle_algolia_facet_values_query(index_name, facet_name, &req.body, registry);
        }
    }

    HttpResponse::error(404, "Not Found", "endpoint not found")
}

fn handle_info(alias: &str, registry: &ServeRegistry) -> HttpResponse {
    match registry.get(alias) {
        Ok(idx) => HttpResponse::json(
            200,
            "OK",
            &json!({
                "alias": alias,
                "doc_count": idx.doc_count(),
                "term_count": idx.term_count(),
                "fast_fields": idx.fast_field_names(),
                "info": idx.info(),
            }),
        ),
        Err(msg) => HttpResponse::error(404, "Not Found", &msg),
    }
}

fn handle_post_search(alias: &str, body: &[u8], registry: &ServeRegistry) -> HttpResponse {
    let body_str = match std::str::from_utf8(body) {
        Ok(s) if s.trim().is_empty() => "{}",
        Ok(s) => s,
        Err(err) => {
            return HttpResponse::error(400, "Bad Request", &format!("invalid UTF-8: {err}"));
        }
    };
    let query = match Query::from_json_str(body_str) {
        Ok(q) => q,
        Err(err) => return HttpResponse::error(400, "Bad Request", &err.to_string()),
    };
    execute_search(alias, &query, registry)
}

fn handle_get_search(alias: &str, query_string: &str, registry: &ServeRegistry) -> HttpResponse {
    let query = match parse_get_query_params(query_string) {
        Ok(q) => q,
        Err(msg) => return HttpResponse::error(400, "Bad Request", &msg),
    };
    execute_search(alias, &query, registry)
}

fn execute_search(alias: &str, query: &Query, registry: &ServeRegistry) -> HttpResponse {
    let idx = match registry.get(alias) {
        Ok(i) => i,
        Err(msg) => return HttpResponse::error(404, "Not Found", &msg),
    };
    let start = Instant::now();
    let mut scratch = SearchScratch::new();
    match idx.search_with_scratch(query, &mut scratch) {
        Ok(res) => {
            let elapsed_ms = start.elapsed().as_secs_f64() * 1_000.0;
            HttpResponse::json(
                200,
                "OK",
                &json!({
                    "hits": res.hits,
                    "total_hits": res.total_hits,
                    "facets": res.facets,
                    "processing_time_ms": (elapsed_ms * 1000.0).round() / 1000.0,
                }),
            )
        }
        Err(err) => HttpResponse::error(400, "Bad Request", &err.to_string()),
    }
}

fn handle_reload(alias: &str, body: &[u8], registry: &ServeRegistry) -> HttpResponse {
    let parsed: serde_json::Value = match serde_json::from_slice(body) {
        Ok(p) => p,
        Err(err) => {
            return HttpResponse::error(
                400,
                "Bad Request",
                &format!("expected JSON {{\"path\": \"...\"}}: {err}"),
            );
        }
    };
    let Some(path) = parsed.get("path").and_then(serde_json::Value::as_str) else {
        return HttpResponse::error(400, "Bad Request", "expected JSON field `path` (string)");
    };
    match registry.reload(alias, path) {
        Ok(val) => HttpResponse::json(200, "OK", &val),
        Err(msg) => HttpResponse::error(400, "Bad Request", &msg),
    }
}

fn parse_get_query_params(qs: &str) -> std::result::Result<Query, String> {
    let mut query = Query::default();
    if qs.is_empty() {
        return Ok(query);
    }
    for pair in qs.split('&') {
        if pair.is_empty() {
            continue;
        }
        let (raw_k, raw_v) = pair.split_once('=').unwrap_or((pair, ""));
        let key = percent_decode(raw_k);
        let val = percent_decode(raw_v);
        match key.as_str() {
            "q" => query.q = val,
            "limit" => {
                query.limit = val
                    .parse::<usize>()
                    .map_err(|_| format!("invalid limit `{val}`"))?;
            }
            "offset" => {
                query.offset = val
                    .parse::<usize>()
                    .map_err(|_| format!("invalid offset `{val}`"))?;
            }
            "facets" => {
                query.facets = val
                    .split(',')
                    .map(|s| s.trim().to_owned())
                    .filter(|s| !s.is_empty())
                    .collect();
            }
            "sort" => {
                for clause in val.split(',').filter(|s| !s.trim().is_empty()) {
                    query
                        .sort
                        .push(SortSpec::parse(clause).map_err(|e| e.to_string())?);
                }
            }
            "attributes" | "attributes_to_retrieve" => {
                let list: Vec<String> = val
                    .split(',')
                    .map(|s| s.trim().to_owned())
                    .filter(|s| !s.is_empty())
                    .collect();
                query.attributes_to_retrieve = Some(list);
            }
            "highlight" => query.highlight = val == "true" || val == "1",
            "explain" => query.explain = val == "true" || val == "1",
            _ => {}
        }
    }
    query.validate().map_err(|e| e.to_string())?;
    Ok(query)
}

#[expect(
    clippy::redundant_pub_crate,
    reason = "pub(crate) satisfies rustc unreachable_pub inside private binary module"
)]
pub(crate) fn percent_decode(input: &str) -> String {
    let bytes = input.as_bytes();
    let mut out = Vec::with_capacity(bytes.len());
    let mut idx = 0_usize;
    while let Some(&b) = bytes.get(idx) {
        if b == b'+' {
            out.push(b' ');
            idx = idx.saturating_add(1);
        } else if b == b'%'
            && let (Some(&h1), Some(&h2)) = (
                bytes.get(idx.saturating_add(1)),
                bytes.get(idx.saturating_add(2)),
            )
            && let (Some(n1), Some(n2)) = (hex_nibble(h1), hex_nibble(h2))
        {
            out.push((n1 << 4) | n2);
            idx = idx.saturating_add(3);
        } else {
            out.push(b);
            idx = idx.saturating_add(1);
        }
    }
    String::from_utf8_lossy(&out).into_owned()
}

const fn hex_nibble(b: u8) -> Option<u8> {
    match b {
        b'0'..=b'9' => Some(b.saturating_sub(b'0')),
        b'a'..=b'f' => Some(b.saturating_sub(b'a').saturating_add(10)),
        b'A'..=b'F' => Some(b.saturating_sub(b'A').saturating_add(10)),
        _ => None,
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use silt_builder::export_synthetic_dataset_with_options;
    use silt_engine::CatalogPreset;

    fn test_req(method: &str, path: &str, query_string: &str, body: Vec<u8>) -> HttpRequest {
        HttpRequest {
            method: method.to_owned(),
            path: path.to_owned(),
            query_string: query_string.to_owned(),
            body,
        }
    }

    #[test]
    fn dispatches_playground_health_search_sort_highlight_and_reload() -> Result<()> {
        let silt_path = std::env::temp_dir().join("silt_serve_unit_test.silt");
        let _ = export_synthetic_dataset_with_options(
            CatalogPreset::Custom(30),
            None,
            &silt_path,
            true,
        )?;
        let reg = ServeRegistry::open_initial("default", &silt_path)?;

        let home = dispatch_request(&test_req("GET", "/", "", Vec::new()), &reg);
        assert_eq!(home.status, 200);
        assert!(String::from_utf8_lossy(&home.body).contains("Silt Search Playground"));

        let health = dispatch_request(&test_req("GET", "/health", "", Vec::new()), &reg);
        assert_eq!(health.status, 200);

        let indexes = dispatch_request(&test_req("GET", "/indexes", "", Vec::new()), &reg);
        assert_eq!(indexes.status, 200);
        let indexes_json: serde_json::Value = serde_json::from_slice(&indexes.body)?;
        let price_range = indexes_json
            .get("indexes")
            .and_then(serde_json::Value::as_array)
            .and_then(|arr| arr.first())
            .and_then(|idx| idx.get("fast_field_ranges"))
            .and_then(|ranges| ranges.get("price_yen"))
            .context("missing price_yen fast_field_ranges")?;
        assert!(price_range.get("min").is_some());
        assert!(price_range.get("max").is_some());

        let search_body = r#"{"q":"まぐかっぷ","facets":["category","color"],"sort":["price_yen:asc"],"attributes_to_retrieve":["title","price_yen","category"],"highlight":true,"limit":5}"#.as_bytes();
        let search_resp = dispatch_request(
            &test_req("POST", "/indexes/default/search", "", search_body.to_vec()),
            &reg,
        );
        assert_eq!(search_resp.status, 200);
        let parsed: serde_json::Value = serde_json::from_slice(&search_resp.body)?;
        assert!(parsed.get("processing_time_ms").is_some());
        let hits = parsed
            .get("hits")
            .and_then(serde_json::Value::as_array)
            .context("missing hits")?;
        assert_ne!(hits.len(), 0);
        assert!(hits.first().and_then(|h| h.get("fields")).is_some());
        assert!(hits.first().and_then(|h| h.get("highlights")).is_some());
        let cat_buckets = parsed
            .get("facets")
            .and_then(|f| f.get("category"))
            .and_then(serde_json::Value::as_array)
            .context("missing category facets")?;
        assert!(cat_buckets.first().and_then(|b| b.get("label")).is_some());

        let get_search = dispatch_request(
            &test_req(
                "GET",
                "/indexes/default/search",
                "q=mabcook&limit=3&highlight=true&attributes=*",
                Vec::new(),
            ),
            &reg,
        );
        assert_eq!(get_search.status, 200);

        let reload_body = serde_json::to_vec(&json!({ "path": silt_path.display().to_string() }))?;
        let reload_resp = dispatch_request(
            &test_req("POST", "/indexes/default/reload", "", reload_body),
            &reg,
        );
        assert_eq!(reload_resp.status, 200);

        let not_found = dispatch_request(
            &test_req("GET", "/indexes/missing/info", "", Vec::new()),
            &reg,
        );
        assert_eq!(not_found.status, 404);

        // Algolia InstantSearch multi-search batch (URL-encoded params + virtual replica sort + disjunctive facets)
        let algolia_body = serde_json::to_vec(&json!({
            "requests": [
                {
                    "indexName": "default:price_yen:asc",
                    "params": "query=%E3%81%BE%E3%81%90%E3%81%8B%E3%81%A3%E3%81%B7&facets=%5B%22category%22%2C%22price_yen%22%5D&hitsPerPage=5&page=0&highlightPreTag=__ais-highlight__&highlightPostTag=__%2Fais-highlight__&numericFilters=%5B%22price_yen%3E%3D100%22%5D"
                },
                {
                    "indexName": "default",
                    "params": {
                        "query": "まぐかっぷ",
                        "facets": ["category"],
                        "hitsPerPage": 0
                    }
                }
            ]
        }))?;
        let algolia_resp = dispatch_request(
            &test_req("POST", "/1/indexes/*/queries", "", algolia_body),
            &reg,
        );
        assert_eq!(algolia_resp.status, 200);
        let algolia_json: serde_json::Value = serde_json::from_slice(&algolia_resp.body)?;
        let results = algolia_json
            .get("results")
            .and_then(serde_json::Value::as_array)
            .context("missing results array")?;
        assert_eq!(results.len(), 2);
        let first_res = results.first().context("missing first result")?;
        assert!(
            first_res
                .get("nbHits")
                .and_then(serde_json::Value::as_u64)
                .unwrap_or(0)
                > 0
        );
        assert!(
            first_res
                .get("facets_stats")
                .and_then(|fs| fs.get("price_yen"))
                .is_some()
        );
        let first_hit = first_res
            .get("hits")
            .and_then(serde_json::Value::as_array)
            .and_then(|arr| arr.first())
            .context("missing first algolia hit")?;
        assert!(first_hit.get("objectID").is_some());
        assert!(
            first_hit
                .get("_highlightResult")
                .and_then(|hl| hl.get("title"))
                .and_then(|t| t.get("value"))
                .and_then(serde_json::Value::as_str)
                .is_some_and(|s| s.contains("__ais-highlight__"))
        );
        let second_res = results.get(1).context("missing second result")?;
        assert_eq!(
            second_res
                .get("hits")
                .and_then(serde_json::Value::as_array)
                .map(Vec::len),
            Some(0)
        );

        // Algolia searchForFacetValues
        let sffv_body = serde_json::to_vec(&json!({ "facetQuery": "", "maxFacetHits": 5 }))?;
        let sffv_resp = dispatch_request(
            &test_req(
                "POST",
                "/1/indexes/default/facets/category/query",
                "",
                sffv_body,
            ),
            &reg,
        );
        assert_eq!(sffv_resp.status, 200);
        let sffv_json: serde_json::Value = serde_json::from_slice(&sffv_resp.body)?;
        assert!(
            sffv_json
                .get("facetHits")
                .and_then(serde_json::Value::as_array)
                .is_some_and(|arr| !arr.is_empty())
        );

        let _ = std::fs::remove_file(&silt_path);
        Ok(())
    }
}
