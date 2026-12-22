#![forbid(unsafe_code)]
//! Zero-dependency HTTP search server and embedded playground UI (`silt serve`).
//!
//! Provides Meilisearch/Algolia-style JSON endpoints over `std::net::TcpListener` with
//! lock-free `Arc<Index>` reads and zero-downtime hot reloads (`POST /indexes/:alias/reload`).

use std::collections::HashMap;
use std::io::{BufRead, BufReader, Read, Write};
use std::net::{TcpListener, TcpStream};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::{Arc, RwLock};
use std::thread;
use std::time::{Duration, Instant};

use anyhow::{Context, Result};
use serde_json::json;
use silt_engine::{Index, Query, SearchPolicy, SearchResponse, SearchScratch, SiltKey, SortSpec};

use crate::instantsearch::{
    handle_algolia_facet_values_query, handle_algolia_multi_queries, handle_algolia_single_query,
};

const PLAYGROUND_HTML: &str = include_str!("playground.html");
const MAX_REQUEST_BODY_BYTES: usize = 1_048_576;
const MAX_HEADER_LINES: usize = 64;
const MAX_HEADER_LINE_BYTES: usize = 8_192;
const DEFAULT_MAX_CONCURRENT_CONNECTIONS: usize = 128;

/// Security and policy configuration for `silt serve`.
#[derive(Debug, Clone)]
#[expect(
    clippy::redundant_pub_crate,
    reason = "pub(crate) satisfies rustc unreachable_pub inside private binary module"
)]
pub(crate) struct ServeConfig {
    /// Optional API key required for search and metadata endpoints (`Bearer`, `X-API-Key`, or `x-algolia-api-key`).
    pub(crate) api_key: Option<String>,
    /// Optional separate admin key required for `POST /indexes/:alias/reload`.
    pub(crate) admin_key: Option<String>,
    /// Explicitly enables `POST /indexes/:alias/reload` (disabled by default).
    pub(crate) allow_reload: bool,
    /// Optional canonicalized directory confining reload target paths.
    pub(crate) reload_dir: Option<PathBuf>,
    /// Optional `Access-Control-Allow-Origin` header value (omitted by default).
    pub(crate) cors_origin: Option<String>,
    /// Disables the embedded HTML playground (`GET /`).
    pub(crate) disable_playground: bool,
    /// Disables index metadata introspection (`GET /indexes`, `GET /indexes/:alias/info`).
    pub(crate) disable_introspection: bool,
    /// Engine-level anti-scraping and anti-DoS query policy.
    pub(crate) search_policy: SearchPolicy,
    /// Maximum concurrent TCP worker threads allowed simultaneously.
    pub(crate) max_concurrent_connections: usize,
    /// Optional decryption key for encrypted (`SILTENC\0`) `.silt` snapshots.
    pub(crate) decryption_key: Option<Arc<SiltKey>>,
}

impl Default for ServeConfig {
    fn default() -> Self {
        Self {
            api_key: None,
            admin_key: None,
            allow_reload: false,
            reload_dir: None,
            cors_origin: None,
            disable_playground: false,
            disable_introspection: false,
            search_policy: SearchPolicy::default(),
            max_concurrent_connections: DEFAULT_MAX_CONCURRENT_CONNECTIONS,
            decryption_key: None,
        }
    }
}

impl ServeConfig {
    /// Validates security configuration invariants before starting the listener.
    ///
    /// # Errors
    /// Returns an error if `reload_dir` cannot be canonicalized or is not a directory.
    pub(crate) fn validate(mut self) -> Result<Self> {
        if let Some(dir) = self.reload_dir {
            let canonical = std::fs::canonicalize(&dir).with_context(|| {
                format!("--reload-dir `{}` could not be resolved", dir.display())
            })?;
            if !canonical.is_dir() {
                anyhow::bail!("--reload-dir `{}` is not a directory", dir.display());
            }
            self.reload_dir = Some(canonical);
        }
        if let Some(origin) = &self.cors_origin
            && (origin.contains('\r') || origin.contains('\n'))
        {
            anyhow::bail!("--cors-origin must not contain CR or LF characters");
        }
        self.max_concurrent_connections = self.max_concurrent_connections.max(1);
        Ok(self)
    }

    const fn requires_search_auth(&self) -> bool {
        self.api_key.is_some()
    }

    fn is_search_authorized(&self, req: &HttpRequest) -> bool {
        let Some(expected) = &self.api_key else {
            return true;
        };
        if let Some(provided) = req.extract_token() {
            if constant_time_eq(provided.as_bytes(), expected.as_bytes()) {
                return true;
            }
            if let Some(admin) = &self.admin_key
                && constant_time_eq(provided.as_bytes(), admin.as_bytes())
            {
                return true;
            }
        }
        false
    }

    fn is_admin_authorized(&self, req: &HttpRequest) -> bool {
        let required = self.admin_key.as_deref().or(self.api_key.as_deref());
        let Some(expected) = required else {
            return true;
        };
        req.extract_token()
            .is_some_and(|provided| constant_time_eq(provided.as_bytes(), expected.as_bytes()))
    }
}

/// Thread-safe alias registry shared across HTTP worker threads.
#[derive(Debug, Default)]
#[expect(
    clippy::redundant_pub_crate,
    reason = "pub(crate) satisfies rustc unreachable_pub inside private binary module"
)]
pub(crate) struct ServeRegistry {
    indices: RwLock<HashMap<String, Arc<Index>>>,
    decryption_key: Option<Arc<SiltKey>>,
}

impl ServeRegistry {
    /// Opens an initial `.silt` file under `alias` (decrypting automatically when `key` is set).
    ///
    /// # Errors
    /// Returns an error if the index file fails validation or cannot be opened.
    fn open_initial(alias: &str, path: &Path, key: Option<Arc<SiltKey>>) -> Result<Self> {
        let opened = key
            .as_deref()
            .map_or_else(|| Index::open(path), |k| Index::open_with_key(path, k));
        let index =
            Arc::new(opened.with_context(|| format!("failed to open index `{}`", path.display()))?);
        let mut map = HashMap::new();
        map.insert(alias.to_owned(), index);
        Ok(Self {
            indices: RwLock::new(map),
            decryption_key: key,
        })
    }

    /// Validates a new `.silt` snapshot before atomically swapping `alias`.
    ///
    /// # Errors
    /// Returns `(status, reason, message)` if `alias` is empty, `path` escapes `reload_dir`,
    /// or the snapshot fails validation.
    fn reload(
        &self,
        alias: &str,
        path: &str,
        reload_dir: Option<&Path>,
    ) -> std::result::Result<serde_json::Value, (u16, &'static str, String)> {
        if alias.trim().is_empty() {
            return Err((
                400,
                "Bad Request",
                "index alias must not be empty".to_owned(),
            ));
        }
        let resolved_path = if let Some(allowed_root) = reload_dir {
            let candidate = std::fs::canonicalize(path).map_err(|_| {
                (
                    403,
                    "Forbidden",
                    "reload path could not be resolved inside allowed directory".to_owned(),
                )
            })?;
            if !candidate.starts_with(allowed_root) {
                return Err((
                    403,
                    "Forbidden",
                    "reload path is outside allowed directory".to_owned(),
                ));
            }
            candidate
        } else {
            PathBuf::from(path)
        };
        let opened = self.decryption_key.as_deref().map_or_else(
            || Index::open(&resolved_path),
            |k| Index::open_with_key(&resolved_path, k),
        );
        let next = Arc::new(opened.map_err(|err| {
            (
                400,
                "Bad Request",
                format!("reload failed for `{alias}`: {err}"),
            )
        })?);
        let doc_count = next.doc_count();
        let term_count = next.term_count();
        let replaced = {
            let mut guard = self.indices.write().map_err(|_| {
                (
                    500,
                    "Internal Server Error",
                    "registry write lock poisoned".to_owned(),
                )
            })?;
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
    /// Optional `Authorization` header value.
    authorization: Option<String>,
    /// Optional `X-API-Key` or `x-algolia-api-key` header value.
    api_key_header: Option<String>,
    /// Raw request body bytes.
    body: Vec<u8>,
}

impl HttpRequest {
    fn extract_token(&self) -> Option<&str> {
        if let Some(auth) = self.authorization.as_deref() {
            let trimmed = auth.trim();
            if let Some(rest) = trimmed.strip_prefix("Bearer ") {
                let token = rest.trim();
                if !token.is_empty() {
                    return Some(token);
                }
            }
        }
        self.api_key_header
            .as_deref()
            .map(str::trim)
            .filter(|s| !s.is_empty())
    }
}

/// Constant-time byte slice equality to prevent API key timing side channels.
fn constant_time_eq(a: &[u8], b: &[u8]) -> bool {
    let max_len = a.len().max(b.len());
    let mut diff = a.len() ^ b.len();
    for idx in 0..max_len {
        let ba = a.get(idx).copied().unwrap_or(0);
        let bb = b.get(idx).copied().unwrap_or(0);
        diff |= usize::from(ba ^ bb);
    }
    diff == 0
}

/// RAII guard tracking active worker connections against `max_concurrent_connections`.
struct ConnectionGuard {
    counter: Arc<AtomicUsize>,
}

impl ConnectionGuard {
    fn try_acquire(counter: &Arc<AtomicUsize>, max_connections: usize) -> Option<Self> {
        let mut current = counter.load(Ordering::Relaxed);
        loop {
            if current >= max_connections {
                return None;
            }
            match counter.compare_exchange_weak(
                current,
                current.saturating_add(1),
                Ordering::AcqRel,
                Ordering::Relaxed,
            ) {
                Ok(_) => {
                    return Some(Self {
                        counter: Arc::clone(counter),
                    });
                }
                Err(observed) => current = observed,
            }
        }
    }
}

impl Drop for ConnectionGuard {
    fn drop(&mut self) {
        self.counter.fetch_sub(1, Ordering::AcqRel);
    }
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
        Self::json_serializable(status, reason, value)
    }

    pub(crate) fn json_serializable<T: serde::Serialize>(
        status: u16,
        reason: &'static str,
        value: &T,
    ) -> Self {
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
/// Returns an error if opening the initial index, validating `config`, or binding the TCP listener fails.
#[expect(
    clippy::redundant_pub_crate,
    reason = "pub(crate) satisfies rustc unreachable_pub inside private module serve"
)]
pub(crate) fn run_server(
    index_path: &Path,
    alias: &str,
    host: &str,
    port: u16,
    config: ServeConfig,
    out: &mut impl Write,
) -> Result<()> {
    let config = Arc::new(config.validate()?);
    let registry = Arc::new(ServeRegistry::open_initial(
        alias,
        index_path,
        config.decryption_key.clone(),
    )?);
    let active_connections = Arc::new(AtomicUsize::new(0));
    let addr = format!("{host}:{port}");
    let listener =
        TcpListener::bind(&addr).with_context(|| format!("failed to bind HTTP listener {addr}"))?;

    writeln!(out, "Silt HTTP search server listening on http://{addr}")?;
    if !config.disable_playground {
        writeln!(out, "  Playground : http://{addr}/")?;
    }
    writeln!(
        out,
        "  Search API : POST http://{addr}/indexes/{alias}/search"
    )?;
    writeln!(out, "  Algolia/IS : POST http://{addr}/1/indexes/*/queries")?;
    if config.allow_reload {
        writeln!(
            out,
            "  Reload API : POST http://{addr}/indexes/{alias}/reload (enabled)"
        )?;
    } else {
        writeln!(
            out,
            "  Reload API : disabled (pass --allow-reload to enable)"
        )?;
    }
    writeln!(
        out,
        "  Auth       : {}",
        if config.requires_search_auth() {
            "API key required"
        } else {
            "none (local/dev mode)"
        }
    )?;
    writeln!(
        out,
        "  Policy     : max_limit={}, max_offset={}, max_window={}, explain={}",
        config.search_policy.max_limit,
        config.search_policy.max_offset,
        config.search_policy.max_total_window,
        config.search_policy.allow_explain
    )?;
    writeln!(out, "  Health     : GET  http://{addr}/health")?;
    out.flush()?;

    for stream_res in listener.incoming() {
        let Ok(mut stream) = stream_res else {
            continue;
        };
        let Some(guard) =
            ConnectionGuard::try_acquire(&active_connections, config.max_concurrent_connections)
        else {
            let busy = HttpResponse::error(
                503,
                "Service Unavailable",
                "server busy: too many concurrent connections",
            );
            let _ = write_http_response(&mut stream, &busy, config.cors_origin.as_deref());
            continue;
        };
        let reg = Arc::clone(&registry);
        let cfg = Arc::clone(&config);
        let _ = thread::spawn(move || {
            let _conn_guard = guard;
            let _ = handle_connection(stream, &reg, &cfg);
        });
    }
    Ok(())
}

fn handle_connection(
    mut stream: TcpStream,
    registry: &ServeRegistry,
    config: &ServeConfig,
) -> Result<()> {
    let _ = stream.set_read_timeout(Some(Duration::from_secs(5)));
    let _ = stream.set_write_timeout(Some(Duration::from_secs(10)));

    let response = match read_http_request(&stream) {
        Ok(Some(req)) => dispatch_request(&req, registry, config),
        Ok(None) => return Ok(()),
        Err((status, reason, msg)) => HttpResponse::error(status, reason, &msg),
    };
    write_http_response(&mut stream, &response, config.cors_origin.as_deref())
}

fn read_bounded_line(
    reader: &mut BufReader<&TcpStream>,
    buf: &mut String,
) -> std::result::Result<usize, (u16, &'static str, String)> {
    buf.clear();
    let max_read = u64::try_from(MAX_HEADER_LINE_BYTES.saturating_add(1)).unwrap_or(8_193);
    let n = reader
        .by_ref()
        .take(max_read)
        .read_line(buf)
        .map_err(|err| {
            (
                400,
                "Bad Request",
                format!("failed to read HTTP line: {err}"),
            )
        })?;
    if n > MAX_HEADER_LINE_BYTES {
        return Err((
            431,
            "Request Header Fields Too Large",
            format!("HTTP header line exceeds {MAX_HEADER_LINE_BYTES} bytes"),
        ));
    }
    Ok(n)
}

fn read_http_request(
    stream: &TcpStream,
) -> std::result::Result<Option<HttpRequest>, (u16, &'static str, String)> {
    let mut reader = BufReader::new(stream);
    let mut request_line = String::new();
    let n = read_bounded_line(&mut reader, &mut request_line)?;
    if n == 0 {
        return Ok(None);
    }

    let mut parts = request_line.split_whitespace();
    let method = parts
        .next()
        .ok_or_else(|| (400, "Bad Request", "missing HTTP method".to_owned()))?
        .to_owned();
    let target = parts
        .next()
        .ok_or_else(|| (400, "Bad Request", "missing HTTP target".to_owned()))?;
    let (raw_path, query_string) = target.split_once('?').map_or((target, ""), |(p, q)| (p, q));

    let mut content_length = 0_usize;
    let mut authorization: Option<String> = None;
    let mut api_key_header: Option<String> = None;
    let mut line = String::new();
    for _ in 0..MAX_HEADER_LINES {
        let read = read_bounded_line(&mut reader, &mut line)?;
        if read == 0 || line == "\r\n" || line == "\n" {
            break;
        }
        if let Some((name, val)) = line.split_once(':') {
            let header_name = name.trim();
            if header_name.eq_ignore_ascii_case("content-length") {
                content_length = val.trim().parse::<usize>().map_err(|_| {
                    (
                        400,
                        "Bad Request",
                        "invalid Content-Length header".to_owned(),
                    )
                })?;
            } else if header_name.eq_ignore_ascii_case("authorization") {
                authorization = Some(val.trim().to_owned());
            } else if header_name.eq_ignore_ascii_case("x-api-key")
                || header_name.eq_ignore_ascii_case("x-algolia-api-key")
            {
                api_key_header = Some(val.trim().to_owned());
            }
        }
    }

    if content_length > MAX_REQUEST_BODY_BYTES {
        return Err((
            413,
            "Payload Too Large",
            format!("request body exceeds limit ({MAX_REQUEST_BODY_BYTES} bytes)"),
        ));
    }

    let mut body = vec![0_u8; content_length];
    if content_length > 0 {
        reader.read_exact(&mut body).map_err(|err| {
            (
                400,
                "Bad Request",
                format!("failed to read request body: {err}"),
            )
        })?;
    }

    Ok(Some(HttpRequest {
        method,
        path: percent_decode(raw_path),
        query_string: query_string.to_owned(),
        authorization,
        api_key_header,
        body,
    }))
}

fn write_http_response(
    stream: &mut TcpStream,
    resp: &HttpResponse,
    cors_origin: Option<&str>,
) -> Result<()> {
    write!(
        stream,
        "HTTP/1.1 {} {}\r\nContent-Type: {}\r\nContent-Length: {}\r\nX-Content-Type-Options: nosniff\r\nX-Frame-Options: DENY\r\nReferrer-Policy: no-referrer\r\n",
        resp.status,
        resp.reason,
        resp.content_type,
        resp.body.len()
    )?;
    if resp.content_type.starts_with("application/json") {
        write!(stream, "Cache-Control: no-store\r\n")?;
    }
    if let Some(origin) = cors_origin {
        write!(
            stream,
            "Access-Control-Allow-Origin: {origin}\r\nAccess-Control-Allow-Methods: GET, POST, OPTIONS\r\nAccess-Control-Allow-Headers: Authorization, Content-Type, X-API-Key, x-algolia-api-key, x-algolia-application-id, x-algolia-agent\r\n"
        )?;
    }
    write!(stream, "Connection: close\r\n\r\n")?;
    if !resp.body.is_empty() {
        stream.write_all(&resp.body)?;
    }
    stream.flush()?;
    Ok(())
}

/// Routes a parsed [`HttpRequest`] against `registry` under `config` and produces an [`HttpResponse`].
#[must_use]
fn dispatch_request(
    req: &HttpRequest,
    registry: &ServeRegistry,
    config: &ServeConfig,
) -> HttpResponse {
    if req.method == "OPTIONS" {
        return HttpResponse::no_content();
    }
    if req.method == "GET" && (req.path == "/" || req.path == "/index.html") {
        if config.disable_playground {
            return HttpResponse::error(404, "Not Found", "playground is disabled");
        }
        return HttpResponse::html(PLAYGROUND_HTML);
    }
    if req.method == "GET" && req.path == "/health" {
        return if config.disable_introspection || config.requires_search_auth() {
            HttpResponse::json(200, "OK", &json!({ "status": "ok" }))
        } else {
            HttpResponse::json(
                200,
                "OK",
                &json!({ "status": "ok", "aliases": registry.aliases() }),
            )
        };
    }

    let segments: Vec<&str> = req.path.split('/').filter(|s| !s.is_empty()).collect();

    // Reload endpoint has dedicated opt-in and admin-key checks.
    if let ["indexes", alias, "reload"] = segments.as_slice()
        && req.method == "POST"
    {
        if !config.allow_reload {
            return HttpResponse::error(
                403,
                "Forbidden",
                "reload endpoint is disabled; start server with --allow-reload",
            );
        }
        if !config.is_admin_authorized(req) {
            return HttpResponse::error(401, "Unauthorized", "invalid or missing admin API key");
        }
        return handle_reload(alias, &req.body, registry, config.reload_dir.as_deref());
    }

    // All remaining API endpoints require search API key when configured.
    if !config.is_search_authorized(req) {
        return HttpResponse::error(401, "Unauthorized", "invalid or missing API key");
    }

    if req.method == "GET" && req.path == "/indexes" {
        if config.disable_introspection {
            return HttpResponse::error(404, "Not Found", "index introspection is disabled");
        }
        return match registry.list_summaries() {
            Ok(indexes) => HttpResponse::json(200, "OK", &json!({ "indexes": indexes })),
            Err(msg) => HttpResponse::error(500, "Internal Server Error", &msg),
        };
    }

    if let ["indexes", alias, action] = segments.as_slice() {
        return match (req.method.as_str(), *action) {
            ("GET", "info") => {
                if config.disable_introspection {
                    HttpResponse::error(404, "Not Found", "index introspection is disabled")
                } else {
                    handle_info(alias, registry)
                }
            }
            ("POST", "search") => {
                handle_post_search(alias, &req.body, registry, &config.search_policy)
            }
            ("GET", "search") => {
                handle_get_search(alias, &req.query_string, registry, &config.search_policy)
            }
            ("POST", "queries") => {
                handle_algolia_multi_queries(&req.body, registry, &config.search_policy)
            }
            _ => HttpResponse::error(404, "Not Found", "unsupported endpoint or HTTP method"),
        };
    }
    if req.method == "POST" {
        if let ["1", "indexes", "*", "queries"] = segments.as_slice() {
            return handle_algolia_multi_queries(&req.body, registry, &config.search_policy);
        }
        if let ["1", "indexes", index_name, "query"] = segments.as_slice() {
            return handle_algolia_single_query(
                index_name,
                &req.body,
                registry,
                &config.search_policy,
            );
        }
        if let ["1", "indexes", index_name, "facets", facet_name, "query"] = segments.as_slice() {
            return handle_algolia_facet_values_query(
                index_name,
                facet_name,
                &req.body,
                registry,
                &config.search_policy,
            );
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

fn handle_post_search(
    alias: &str,
    body: &[u8],
    registry: &ServeRegistry,
    policy: &SearchPolicy,
) -> HttpResponse {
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
    execute_search(alias, &query, registry, policy)
}

fn handle_get_search(
    alias: &str,
    query_string: &str,
    registry: &ServeRegistry,
    policy: &SearchPolicy,
) -> HttpResponse {
    let query = match parse_get_query_params(query_string) {
        Ok(q) => q,
        Err(msg) => return HttpResponse::error(400, "Bad Request", &msg),
    };
    execute_search(alias, &query, registry, policy)
}

/// Body of a successful search: every field of the engine response plus the time spent on it.
#[derive(Debug, serde::Serialize)]
struct TimedSearchResponse {
    #[serde(flatten)]
    response: SearchResponse,
    processing_time_ms: f64,
}

fn execute_search(
    alias: &str,
    query: &Query,
    registry: &ServeRegistry,
    policy: &SearchPolicy,
) -> HttpResponse {
    let idx = match registry.get(alias) {
        Ok(i) => i,
        Err(msg) => return HttpResponse::error(404, "Not Found", &msg),
    };
    let start = Instant::now();
    let mut scratch = SearchScratch::new();
    match idx.search_with_policy_and_scratch(query, policy, &mut scratch) {
        Ok(response) => {
            let elapsed_ms = start.elapsed().as_secs_f64() * 1_000.0;
            HttpResponse::json_serializable(
                200,
                "OK",
                &TimedSearchResponse {
                    response,
                    processing_time_ms: (elapsed_ms * 1000.0).round() / 1000.0,
                },
            )
        }
        Err(err) => HttpResponse::error(400, "Bad Request", &err.to_string()),
    }
}

fn handle_reload(
    alias: &str,
    body: &[u8],
    registry: &ServeRegistry,
    reload_dir: Option<&Path>,
) -> HttpResponse {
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
    match registry.reload(alias, path, reload_dir) {
        Ok(val) => HttpResponse::json(200, "OK", &val),
        Err((status, reason, msg)) => HttpResponse::error(status, reason, &msg),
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
            // Dropping an unknown key such as `filter` would return unfiltered hits that look
            // like a successful filtered search.
            _ => {
                return Err(format!(
                    "unsupported query parameter `{key}` for GET search; \
                     use POST with a JSON body for filters and other options"
                ));
            }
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
            authorization: None,
            api_key_header: None,
            body,
        }
    }

    #[test]
    fn dispatches_playground_health_search_sort_highlight_and_reload() -> Result<()> {
        let silt_path =
            std::env::temp_dir().join(format!("silt_serve_unit_test_{}.silt", std::process::id()));
        let _ = export_synthetic_dataset_with_options(
            CatalogPreset::Custom(30),
            None,
            &silt_path,
            true,
        )?;
        let reg = ServeRegistry::open_initial("default", &silt_path, None)?;
        let cfg = ServeConfig::default();

        let home = dispatch_request(&test_req("GET", "/", "", Vec::new()), &reg, &cfg);
        assert_eq!(home.status, 200);
        assert!(String::from_utf8_lossy(&home.body).contains("Silt Search Playground"));

        let health = dispatch_request(&test_req("GET", "/health", "", Vec::new()), &reg, &cfg);
        assert_eq!(health.status, 200);

        let indexes = dispatch_request(&test_req("GET", "/indexes", "", Vec::new()), &reg, &cfg);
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
            &cfg,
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
            &cfg,
        );
        assert_eq!(get_search.status, 200);

        // Reload MUST be blocked by default unless `--allow-reload` is set.
        let reload_body = serde_json::to_vec(&json!({ "path": silt_path.display().to_string() }))?;
        let reload_blocked = dispatch_request(
            &test_req("POST", "/indexes/default/reload", "", reload_body.clone()),
            &reg,
            &cfg,
        );
        assert_eq!(reload_blocked.status, 403);

        // Reload succeeds when explicitly enabled within `--reload-dir`.
        let reload_cfg = ServeConfig {
            allow_reload: true,
            reload_dir: Some(std::env::temp_dir()),
            ..ServeConfig::default()
        }
        .validate()?;
        let reload_resp = dispatch_request(
            &test_req("POST", "/indexes/default/reload", "", reload_body),
            &reg,
            &reload_cfg,
        );
        assert_eq!(reload_resp.status, 200);

        let not_found = dispatch_request(
            &test_req("GET", "/indexes/missing/info", "", Vec::new()),
            &reg,
            &cfg,
        );
        assert_eq!(not_found.status, 404);

        drop(reg);
        let _ = std::fs::remove_file(&silt_path);
        Ok(())
    }

    #[test]
    fn search_returns_every_field_of_the_engine_response() -> Result<()> {
        let silt_path = std::env::temp_dir().join(format!(
            "silt_serve_response_unit_test_{}.silt",
            std::process::id()
        ));
        let _ = export_synthetic_dataset_with_options(
            CatalogPreset::Custom(300),
            None,
            &silt_path,
            true,
        )?;
        let reg = ServeRegistry::open_initial("default", &silt_path, None)?;
        let search = |body: &serde_json::Value| -> Result<serde_json::Value> {
            let resp = dispatch_request(
                &test_req(
                    "POST",
                    "/indexes/default/search",
                    "",
                    serde_json::to_vec(body)?,
                ),
                &reg,
                &ServeConfig::default(),
            );
            assert_eq!(resp.status, 200);
            Ok(serde_json::from_slice(&resp.body)?)
        };

        let body = json!({
            "q": "まぐかっぷ",
            "facets": ["category"],
            "facet_stats": ["price_yen"],
            "rating_facets": ["rating_x10"],
            "sort": ["price_yen:asc"],
            "relevancy_strictness": 50,
            "explain": true,
            "limit": 5,
        });
        let mut got = search(&body)?;
        let elapsed = got
            .as_object_mut()
            .and_then(|fields| fields.remove("processing_time_ms"));
        assert!(elapsed.is_some_and(|ms| ms.is_f64()));
        let index = reg.get("default").map_err(anyhow::Error::msg)?;
        let want = index.search(&Query::from_json_str(&body.to_string())?)?;
        assert_ne!(want.hits.len(), 0);
        assert_ne!(want.facets_stats.len(), 0);
        assert_ne!(want.rating_facets.len(), 0);
        assert_eq!(want.applied_relevancy_strictness, Some(50));
        // Both sides are parsed from text, so that floats are rounded the same way.
        let want: serde_json::Value = serde_json::from_slice(&serde_json::to_vec(&want)?)?;
        assert_eq!(got, want);

        let analytics = search(&json!({ "q": "まぐかっぷ", "click_analytics": true }))?;
        assert!(analytics.get("query_id").is_some());

        drop(reg);
        let _ = std::fs::remove_file(&silt_path);
        Ok(())
    }

    #[test]
    fn get_search_rejects_parameters_it_does_not_support() -> Result<()> {
        let silt_path = std::env::temp_dir().join(format!(
            "silt_serve_get_params_unit_test_{}.silt",
            std::process::id()
        ));
        let _ = export_synthetic_dataset_with_options(
            CatalogPreset::Custom(30),
            None,
            &silt_path,
            true,
        )?;
        let reg = ServeRegistry::open_initial("default", &silt_path, None)?;
        let cfg = ServeConfig::default();
        let get = |query_string: &str| {
            dispatch_request(
                &test_req("GET", "/indexes/default/search", query_string, Vec::new()),
                &reg,
                &cfg,
            )
        };

        let supported = get(
            "q=mabcook&limit=3&offset=0&facets=category&sort=price_yen:asc\
             &attributes_to_retrieve=title&highlight=true&explain=1",
        );
        assert_eq!(supported.status, 200);
        assert_eq!(get("").status, 200);

        for (query_string, name) in [
            (
                "q=mabcook&filter=%7B%22category_id%22%3A%5B10%5D%7D",
                "filter",
            ),
            ("q=mabcook&filters=category_id%3A10", "filters"),
            ("category_id=10", "category_id"),
            ("q=mabcook&Limit=3", "Limit"),
        ] {
            let rejected = get(query_string);
            assert_eq!(rejected.status, 400, "{query_string}");
            let body = String::from_utf8_lossy(&rejected.body);
            assert!(body.contains(&format!("`{name}`")), "{body}");
            assert!(body.contains("POST"), "{body}");
        }

        drop(reg);
        let _ = std::fs::remove_file(&silt_path);
        Ok(())
    }

    #[test]
    fn dispatches_algolia_instantsearch_queries_and_facet_values() -> Result<()> {
        let silt_path = std::env::temp_dir().join(format!(
            "silt_serve_algolia_unit_test_{}.silt",
            std::process::id()
        ));
        let _ = export_synthetic_dataset_with_options(
            CatalogPreset::Custom(30),
            None,
            &silt_path,
            true,
        )?;
        let reg = ServeRegistry::open_initial("default", &silt_path, None)?;
        let cfg = ServeConfig::default();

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
            &cfg,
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
            &cfg,
        );
        assert_eq!(sffv_resp.status, 200);
        let sffv_json: serde_json::Value = serde_json::from_slice(&sffv_resp.body)?;
        assert!(
            sffv_json
                .get("facetHits")
                .and_then(serde_json::Value::as_array)
                .is_some_and(|arr| !arr.is_empty())
        );

        drop(reg);
        let _ = std::fs::remove_file(&silt_path);
        Ok(())
    }

    #[test]
    fn dispatches_hierarchical_menu_multi_query_batch_and_clamps_max_values_per_facet() -> Result<()>
    {
        let dir = std::env::temp_dir().join(format!("silt_cli_hier_is_{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir)?;
        let csv_path = dir.join("places.csv");
        let silt_path = dir.join("places.silt");

        std::fs::write(
            &csv_path,
            concat!(
                "id,name,region,prefecture,category\n",
                "1,東京駅,関東,東京都,施設\n",
                "2,高尾山,関東,東京都,山\n",
                "3,横浜市,関東,神奈川県,都市\n",
                "4,清水寺,近畿,京都府,施設\n",
                "5,特売品,-Special,東京都,施設\n",
            ),
        )?;

        let schema_cfg = silt_builder::SchemaConfig::from_toml_str(
            r#"
[source]
id_column = "id"
[tokenizer]
preset = "ja_en_default"
[[fields.text]]
name = "name"
weight = 3.0
store = true
[[fields.hierarchical]]
name = "area"
columns = ["region", "prefecture", "category"]
separator = " > "
"#,
        )?;
        let _ = silt_builder::build_from_csv(&schema_cfg, &csv_path, &silt_path)?;
        let reg = ServeRegistry::open_initial("places", &silt_path, None)?;
        let cfg = ServeConfig::default();

        // Simulate algoliasearch-helper batch when drilled down to "関東 > 東京都"
        // with showParentLevel: true and maxValuesPerFacet: 1000 (> default max_facet_limit 100)
        let batch_body = serde_json::to_vec(&json!({
            "requests": [
                {
                    "indexName": "places",
                    "params": "facets=%5B%22area.lvl0%22%2C%22area.lvl1%22%2C%22area.lvl2%22%5D&facetFilters=%5B%5B%22area.lvl1%3A%E9%96%A2%E6%9D%B1%20%3E%20%E6%9D%B1%E4%BA%AC%E9%83%BD%22%5D%5D&hitsPerPage=10&maxValuesPerFacet=1000&query="
                },
                {
                    "indexName": "places",
                    "params": "analytics=false&attributesToRetrieve=%5B%5D&facets=%5B%22area.lvl0%22%2C%22area.lvl1%22%5D&facetFilters=%5B%5B%22area.lvl0%3A%E9%96%A2%E6%9D%B1%22%5D%5D&hitsPerPage=0&maxValuesPerFacet=1000&query="
                },
                {
                    "indexName": "places",
                    "params": "analytics=false&attributesToRetrieve=%5B%5D&facets=%5B%22area.lvl0%22%5D&hitsPerPage=0&maxValuesPerFacet=1000&query="
                },
                {
                    "indexName": "places",
                    "params": {
                        "query": "",
                        "facets": ["area.lvl0"],
                        "facetFilters": [["area.lvl0:\\-Special"]],
                        "hitsPerPage": 5
                    }
                }
            ]
        }))?;

        let resp = dispatch_request(
            &test_req("POST", "/1/indexes/*/queries", "", batch_body),
            &reg,
            &cfg,
        );
        assert_eq!(resp.status, 200);
        let parsed: serde_json::Value = serde_json::from_slice(&resp.body)?;
        let results = parsed
            .get("results")
            .and_then(serde_json::Value::as_array)
            .context("missing results array")?;
        assert_eq!(results.len(), 4);

        let main = results.first().context("missing main result")?;
        assert_eq!(
            main.get("nbHits").and_then(serde_json::Value::as_u64),
            Some(2)
        );
        assert_eq!(
            main.pointer("/facets/area.lvl2/関東 > 東京都 > 施設")
                .and_then(serde_json::Value::as_u64),
            Some(1)
        );

        let lvl1_sib = results.get(1).context("missing lvl1 sibling")?;
        assert_eq!(
            lvl1_sib
                .get("hits")
                .and_then(serde_json::Value::as_array)
                .map(Vec::len),
            Some(0)
        );
        assert_eq!(
            lvl1_sib
                .pointer("/facets/area.lvl1/関東 > 神奈川県")
                .and_then(serde_json::Value::as_u64),
            Some(1)
        );

        let root_sib = results.get(2).context("missing root sibling")?;
        assert_eq!(
            root_sib
                .pointer("/facets/area.lvl0/近畿")
                .and_then(serde_json::Value::as_u64),
            Some(1)
        );

        let special = results.get(3).context("missing escaped hyphen query")?;
        assert_eq!(
            special.get("nbHits").and_then(serde_json::Value::as_u64),
            Some(1)
        );

        drop(reg);
        let _ = std::fs::remove_dir_all(&dir);
        Ok(())
    }

    #[test]
    fn enforces_api_keys_reload_confinement_and_anti_scraping_policy() -> Result<()> {
        let base = std::env::temp_dir().join(format!("silt_serve_sec_{}", std::process::id()));
        let allowed_dir = base.join("allowed");
        std::fs::create_dir_all(&allowed_dir)?;
        let inside_silt = allowed_dir.join("ok.silt");
        let outside_silt = base.join("outside.silt");
        let _ = export_synthetic_dataset_with_options(
            CatalogPreset::Custom(20),
            None,
            &inside_silt,
            true,
        )?;
        std::fs::copy(&inside_silt, &outside_silt)?;

        let reg = ServeRegistry::open_initial("default", &inside_silt, None)?;
        let cfg = ServeConfig {
            api_key: Some("search-secret-123".to_owned()),
            admin_key: Some("admin-secret-999".to_owned()),
            allow_reload: true,
            reload_dir: Some(allowed_dir),
            disable_playground: true,
            disable_introspection: true,
            search_policy: SearchPolicy::strict_public()
                .with_allowed_attributes(vec!["title".to_owned()]),
            ..ServeConfig::default()
        }
        .validate()?;

        // Playground and introspection disabled
        assert_eq!(
            dispatch_request(&test_req("GET", "/", "", Vec::new()), &reg, &cfg).status,
            404
        );
        let mut authed_indexes = test_req("GET", "/indexes", "", Vec::new());
        authed_indexes.api_key_header = Some("search-secret-123".to_owned());
        assert_eq!(dispatch_request(&authed_indexes, &reg, &cfg).status, 404);

        // Unauthenticated search rejected
        let unauth = test_req(
            "POST",
            "/indexes/default/search",
            "",
            r#"{"q":"まぐかっぷ"}"#.as_bytes().to_vec(),
        );
        assert_eq!(dispatch_request(&unauth, &reg, &cfg).status, 401);

        // Authenticated search succeeds and respects allowed_attributes
        let mut authed = test_req(
            "POST",
            "/indexes/default/search",
            "",
            r#"{"q":"まぐかっぷ","attributes_to_retrieve":["*"],"limit":5}"#
                .as_bytes()
                .to_vec(),
        );
        authed.authorization = Some("Bearer search-secret-123".to_owned());
        let ok_resp = dispatch_request(&authed, &reg, &cfg);
        assert_eq!(ok_resp.status, 200);
        let parsed: serde_json::Value = serde_json::from_slice(&ok_resp.body)?;
        let first_fields = parsed
            .get("hits")
            .and_then(serde_json::Value::as_array)
            .and_then(|a| a.first())
            .and_then(|h| h.get("fields"))
            .and_then(serde_json::Value::as_object)
            .context("missing fields")?;
        assert!(first_fields.contains_key("title"));
        assert!(!first_fields.contains_key("description"));

        // Bulk scraping (limit=500) blocked by strict_public policy
        let mut dump_req = test_req(
            "POST",
            "/indexes/default/search",
            "",
            r#"{"q":"まぐかっぷ","limit":500}"#.as_bytes().to_vec(),
        );
        dump_req.api_key_header = Some("search-secret-123".to_owned());
        assert_eq!(dispatch_request(&dump_req, &reg, &cfg).status, 400);

        // Reload with search key (not admin key) rejected
        let mut reload_wrong_key = test_req(
            "POST",
            "/indexes/default/reload",
            "",
            serde_json::to_vec(&json!({ "path": inside_silt.display().to_string() }))?,
        );
        reload_wrong_key.api_key_header = Some("search-secret-123".to_owned());
        assert_eq!(dispatch_request(&reload_wrong_key, &reg, &cfg).status, 401);

        // Reload with admin key outside allowed_dir rejected (path traversal blocked)
        let mut reload_escape = test_req(
            "POST",
            "/indexes/default/reload",
            "",
            serde_json::to_vec(&json!({ "path": outside_silt.display().to_string() }))?,
        );
        reload_escape.api_key_header = Some("admin-secret-999".to_owned());
        assert_eq!(dispatch_request(&reload_escape, &reg, &cfg).status, 403);

        // Reload with admin key inside allowed_dir succeeds
        let mut reload_ok = test_req(
            "POST",
            "/indexes/default/reload",
            "",
            serde_json::to_vec(&json!({ "path": inside_silt.display().to_string() }))?,
        );
        reload_ok.api_key_header = Some("admin-secret-999".to_owned());
        assert_eq!(dispatch_request(&reload_ok, &reg, &cfg).status, 200);

        drop(reg);
        let _ = std::fs::remove_dir_all(&base);
        Ok(())
    }
}
