#![forbid(unsafe_code)]
//! Zero-dependency HTTP search server and embedded playground UI (`silt serve`).
//!
//! Provides Meilisearch/Algolia-style JSON endpoints over `std::net::TcpListener` with
//! lock-free `Arc<Index>` reads and zero-downtime hot reloads (`POST /indexes/:alias/reload`).

use std::collections::HashMap;
use std::io::{self, BufRead, BufReader, Read, Write};
use std::net::{TcpListener, TcpStream};
use std::num::NonZeroUsize;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::{Arc, Mutex, PoisonError, RwLock};
use std::thread;
use std::time::{Duration, Instant};

use anyhow::{Context, Result};
use serde_json::json;
use silt_engine::{
    Index, MemoryBudget, MemoryReservation, Query, SearchPolicy, SearchResponse, SearchScratch,
    SiltError, SiltKey, SortSpec,
};

use crate::defaults::warn_about_defaults;
use crate::events::handle_events;
use crate::instantsearch::{
    handle_algolia_facet_values_query, handle_algolia_multi_queries, handle_algolia_single_query,
};

use crate::search_log::{RequestLog, SearchLog, parse_trace_id, rounded_ms};

const PLAYGROUND_HTML: &str = include_str!("playground.html");
const MAX_REQUEST_BODY_BYTES: usize = 1_048_576;
/// Most memory that a byte of JSON takes once it is parsed. Something like `[{"":0},{"":0}]` needs it.
const PARSED_BYTES_PER_JSON_BYTE: usize = 100;
/// Longest response body that is copied behind its headers.
const MAX_COPIED_BODY_BYTES: usize = 65_536;
const MAX_HEADER_LINES: usize = 64;
const MAX_HEADER_LINE_BYTES: usize = 8_192;
const DEFAULT_MAX_CONCURRENT_CONNECTIONS: usize = 128;
/// Shared memory per processor. A third of it is for requests and responses. The rest lets every
/// processor group a million documents by values of which no two are the same, which takes 37 MB.
const DEFAULT_MEMORY_BUDGET_PER_CPU: usize = 96 * 1024 * 1024;
/// Much longer than the searches for one search page take, even while the index is not in memory yet.
const DEFAULT_MAX_SEARCH_DELAY: Duration = Duration::from_secs(5);
/// Longest pause within a request, and between two requests on one connection.
const READ_TIMEOUT: Duration = Duration::from_secs(5);
/// Longest pause within a response.
const WRITE_TIMEOUT: Duration = Duration::from_secs(10);
/// Longest time a request may take to arrive once it has started, and a response until the client has
/// received it. Without it, a client could keep a connection and the memory of a large response forever
/// with one byte before every [`READ_TIMEOUT`] or [`WRITE_TIMEOUT`].
const TRANSFER_TIMEOUT: Duration = Duration::from_secs(30);
/// Most bytes that are written before the time is checked again.
const MAX_WRITTEN_BYTES: usize = 65_536;
/// Pause after a failed `accept`, which fails again at once while no file descriptor is free.
const ACCEPT_RETRY_DELAY: Duration = Duration::from_millis(50);
/// Ends long-lived connections now and then, so that clients spread over new ones.
const MAX_REQUESTS_PER_CONNECTION: usize = 1_000;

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
    /// Bytes that everything shares which needs more than a little memory, see [`MemoryBudget`]. The
    /// policy limits every search, but not all of them together.
    pub(crate) memory_budget: usize,
    /// Longest time that a search waits for memory, and that a batch waits to start its next search.
    pub(crate) max_search_delay: Duration,
    /// Optional decryption key for encrypted (`SILTENC\0`) `.silt` snapshots.
    pub(crate) decryption_key: Option<Arc<SiltKey>>,
    /// Optional log with one line for every search.
    pub(crate) search_log: Option<Arc<SearchLog>>,
}

impl Default for ServeConfig {
    fn default() -> Self {
        // In a container this is the CPU limit, not the number of processors of the machine.
        let cpus = thread::available_parallelism().map_or(1, NonZeroUsize::get);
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
            memory_budget: cpus.saturating_mul(DEFAULT_MEMORY_BUDGET_PER_CPU),
            max_search_delay: DEFAULT_MAX_SEARCH_DELAY,
            decryption_key: None,
            search_log: None,
        }
    }
}

impl ServeConfig {
    /// Validates security configuration invariants before starting the listener.
    ///
    /// # Errors
    /// Returns an error if `reload_dir` cannot be canonicalized or is not a directory, or if
    /// `search_policy` is not valid.
    pub(crate) fn validate(mut self) -> Result<Self> {
        self.search_policy
            .validate()
            .context("--allowed-attributes and --allowed-query-attributes need attribute names")?;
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
        // Requests are compared without surrounding whitespace, so a key read from a file with a line
        // break at its end would never match.
        for key in [&mut self.api_key, &mut self.admin_key]
            .into_iter()
            .flatten()
        {
            *key = key.trim().to_owned();
        }
        self.max_concurrent_connections = self.max_concurrent_connections.max(1);
        Ok(self)
    }

    const fn requires_search_auth(&self) -> bool {
        self.api_key.is_some()
    }

    fn is_search_authorized(&self, token: Option<&str>) -> bool {
        let Some(expected) = &self.api_key else {
            return true;
        };
        if let Some(provided) = token {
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

    const fn requires_reload_auth(&self) -> bool {
        self.admin_key.is_some() || self.api_key.is_some()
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

/// What all HTTP worker threads share: the indexes by alias, and the memory to search them.
#[derive(Debug)]
#[expect(
    clippy::redundant_pub_crate,
    reason = "pub(crate) satisfies rustc unreachable_pub inside private binary module"
)]
pub(crate) struct ServeRegistry {
    indices: RwLock<HashMap<String, Arc<Index>>>,
    decryption_key: Option<Arc<SiltKey>>,
    /// What [`Self::description`] has made since the last index was replaced.
    descriptions: Mutex<Vec<Description>>,
    search_memory: Arc<MemoryBudget>,
    /// Memory for requests and responses. Those wait for it only while they have no `search_memory`, so
    /// that the two can never wait for each other.
    message_memory: Arc<MemoryBudget>,
}

/// JSON that describes the index `alias`, or all indexes without one, as far as `policy` allows.
#[derive(Debug)]
struct Description {
    alias: Option<String>,
    policy: SearchPolicy,
    json: Arc<Vec<u8>>,
}

impl ServeRegistry {
    /// Opens an initial `.silt` file under `alias` (decrypting automatically if `config` has a key).
    ///
    /// # Errors
    /// Returns an error if the index file fails validation or cannot be opened, or if its search defaults
    /// use what the policy of `config` does not allow.
    fn open_initial(alias: &str, path: &Path, config: &ServeConfig) -> Result<Self> {
        let key = config.decryption_key.clone();
        let opened = key
            .as_deref()
            .map_or_else(|| Index::open(path), |k| Index::open_with_key(path, k));
        let index =
            Arc::new(opened.with_context(|| format!("failed to open index `{}`", path.display()))?);
        index
            .search_defaults()
            .check_with_policy(&config.search_policy)
            .context("the policy refuses the search defaults of the index")?;
        let policy = Some(&config.search_policy);
        warn_about_defaults(&index, policy, &mut io::stderr().lock())?;
        let mut map = HashMap::new();
        map.insert(alias.to_owned(), index);
        let message_bytes = config.memory_budget / 3;
        let search_bytes = config.memory_budget.saturating_sub(message_bytes);
        let budget = |bytes| Arc::new(MemoryBudget::new(bytes, config.max_search_delay));
        Ok(Self {
            indices: RwLock::new(map),
            decryption_key: key,
            descriptions: Mutex::default(),
            search_memory: budget(search_bytes),
            message_memory: budget(message_bytes),
        })
    }

    /// Returns buffers for searches that share their memory with all others.
    pub(crate) fn scratch(&self) -> SearchScratch {
        SearchScratch::with_memory_budget(&self.search_memory)
    }

    /// Validates a new `.silt` snapshot before atomically swapping `alias`. The answer tells no more
    /// about it than searches under `policy` may.
    ///
    /// # Errors
    /// Returns `(status, reason, message)` if `alias` is empty, `path` escapes `reload_dir`,
    /// the snapshot fails validation, or its search defaults use what `policy` does not allow.
    fn reload(
        &self,
        alias: &str,
        path: &str,
        reload_dir: Option<&Path>,
        policy: &SearchPolicy,
    ) -> std::result::Result<serde_json::Value, RequestError> {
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
        if let Err(err) = next.search_defaults().check_with_policy(policy) {
            // The reason may name an attribute that the policy hides, so only the operator gets it.
            let refused = format!("reload refused for `{alias}`: {err}");
            let _ = writeln!(io::stderr(), "warning: {}", refused.escape_debug());
            return Err((
                400,
                "Bad Request",
                format!(
                    "reload failed for `{alias}`: the policy refuses the search defaults of the index"
                ),
            ));
        }
        let _ = warn_about_defaults(&next, Some(policy), &mut io::stderr().lock());
        let info = next.info_with_policy(policy);
        // Unmapping or wiping the previous index takes a while, so it has to wait until readers can
        // continue.
        let previous = {
            let mut guard = self.indices.write().map_err(|_| {
                (
                    500,
                    "Internal Server Error",
                    "registry write lock poisoned".to_owned(),
                )
            })?;
            guard.insert(alias.to_owned(), next)
        };
        self.descriptions
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .clear();
        Ok(json!({
            "status": "reloaded",
            "alias": alias,
            "replaced": previous.is_some(),
            "doc_count": info.doc_count,
            "term_count": info.term_count,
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

    /// Returns the JSON that describes the index `alias`, or all indexes without one. It leaves out the
    /// attributes that `policy` hides.
    ///
    /// It lists the values of all facets, and making it takes ten times as much memory as it has bytes.
    /// So this is done once, and all requests get the same copy until an index is replaced.
    fn description(
        &self,
        alias: Option<&str>,
        policy: &SearchPolicy,
    ) -> std::result::Result<Arc<Vec<u8>>, RequestError> {
        // Whoever comes while it is made waits for it here.
        let mut descriptions = self
            .descriptions
            .lock()
            .unwrap_or_else(PoisonError::into_inner);
        let known = descriptions
            .iter()
            .find(|known| known.alias.as_deref() == alias && known.policy == *policy);
        if let Some(known) = known {
            return Ok(Arc::clone(&known.json));
        }
        let made = alias.map_or_else(
            || self.describe_all(policy),
            |alias| self.describe_index(alias, policy),
        )?;
        let json = Arc::new(made.to_string().into_bytes());
        descriptions.push(Description {
            alias: alias.map(str::to_owned),
            policy: policy.clone(),
            json: Arc::clone(&json),
        });
        drop(descriptions);
        Ok(json)
    }

    fn describe_index(
        &self,
        alias: &str,
        policy: &SearchPolicy,
    ) -> std::result::Result<serde_json::Value, RequestError> {
        let index = self.get(alias).map_err(|msg| (404, "Not Found", msg))?;
        let info = index.info_with_policy(policy);
        Ok(json!({
            "alias": alias,
            "doc_count": index.doc_count(),
            "term_count": info.term_count,
            "fast_fields": info.fast_fields,
            "info": info,
        }))
    }

    fn describe_all(
        &self,
        policy: &SearchPolicy,
    ) -> std::result::Result<serde_json::Value, RequestError> {
        let mut pairs: Vec<(String, Arc<Index>)> = {
            let guard = self.indices.read().map_err(|_| {
                (
                    500,
                    "Internal Server Error",
                    "registry read lock poisoned".to_owned(),
                )
            })?;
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
                .filter(|(field, _)| policy.allows_attribute(field))
                .map(|(field, (min, max))| (field, json!({ "min": min, "max": max })))
                .collect();
            let info = idx.info_with_policy(policy);
            out.push(json!({
                "alias": alias,
                "doc_count": idx.doc_count(),
                "term_count": info.term_count,
                "fast_fields": info.fast_fields,
                "fast_field_ranges": fast_field_ranges,
                "info": info,
            }));
        }
        Ok(json!({ "indexes": out }))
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
#[derive(Debug, Default)]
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
    /// Optional `Host` header value.
    host: Option<String>,
    /// Optional `Origin` header value, which browsers add to every `POST`.
    origin: Option<String>,
    /// Pseudonymous user in the `X-User-Token` or `X-Algolia-UserToken` header, for the search log.
    user_token: Option<String>,
    /// Trace ID in the `traceparent` or `X-Cloud-Trace-Context` header, for the search log.
    trace_id: Option<String>,
    /// Whether the client leaves the connection open for another request.
    keep_alive: bool,
    /// Raw request body bytes.
    body: Vec<u8>,
}

impl HttpRequest {
    /// Returns whether a browser sent this request for a page of another site.
    ///
    /// Browsers send a simple `POST` before they check whether the answer may be read, so any page the
    /// operator visits could otherwise change what a server on their machine does.
    fn is_cross_site(&self, allowed_origin: Option<&str>) -> bool {
        let Some(origin) = self.origin.as_deref() else {
            return false;
        };
        if allowed_origin.is_some_and(|allowed| allowed == "*" || allowed == origin) {
            return false;
        }
        let authority = origin.split_once("://").map(|(_, authority)| authority);
        !authority
            .zip(self.host.as_deref())
            .is_some_and(|(authority, host)| authority.eq_ignore_ascii_case(host))
    }

    /// Returns the API key in the query string, where `search-insights` puts it, because browsers send
    /// events with `sendBeacon`, which has no headers.
    fn events_token(&self) -> Option<String> {
        let mut pairs = self.query_string.split('&');
        let key = pairs.find_map(|pair| {
            let (name, value) = pair.split_once('=')?;
            name.eq_ignore_ascii_case("x-algolia-api-key")
                .then_some(value)
        })?;
        Some(percent_decode_component(key))
    }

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
    max_connections: usize,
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
                        max_connections,
                    });
                }
                Err(observed) => current = observed,
            }
        }
    }

    /// Returns whether an idle connection may keep its place: once half of the places are taken,
    /// each one is given back after a single request.
    fn has_spare_capacity(&self) -> bool {
        self.counter.load(Ordering::Relaxed).saturating_mul(2) <= self.max_connections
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
    /// Response payload bytes, which other responses can have in common.
    body: Arc<Vec<u8>>,
    /// Memory of `body`, which others can only use once it is sent.
    memory: Option<MemoryReservation>,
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
        Self::json_bytes(status, reason, body)
    }

    pub(crate) fn json_bytes(
        status: u16,
        reason: &'static str,
        body: impl Into<Arc<Vec<u8>>>,
    ) -> Self {
        Self {
            status,
            reason,
            content_type: "application/json; charset=utf-8",
            body: body.into(),
            memory: None,
        }
    }

    fn html(body: &'static str) -> Self {
        Self {
            status: 200,
            reason: "OK",
            content_type: "text/html; charset=utf-8",
            body: Arc::new(body.as_bytes().to_vec()),
            memory: None,
        }
    }

    fn no_content() -> Self {
        Self {
            status: 204,
            reason: "No Content",
            content_type: "text/plain; charset=utf-8",
            body: Arc::default(),
            memory: None,
        }
    }

    pub(crate) fn error(status: u16, reason: &'static str, message: &str) -> Self {
        Self::json(status, reason, &json!({ "error": message }))
    }
}

impl From<RequestError> for HttpResponse {
    fn from((status, reason, message): RequestError) -> Self {
        Self::error(status, reason, &message)
    }
}

/// Part of the memory for requests and responses that one of each has.
#[derive(Debug)]
#[expect(
    clippy::redundant_pub_crate,
    reason = "pub(crate) satisfies rustc unreachable_pub inside private binary module"
)]
pub(crate) struct MessageMemory {
    reservation: MemoryReservation,
    request_bytes: usize,
}

impl MessageMemory {
    /// Waits until a request with `body` may be parsed.
    fn for_request(
        budget: &Arc<MemoryBudget>,
        body: &[u8],
    ) -> std::result::Result<Self, RequestError> {
        let mut memory = Self {
            reservation: budget.reservation(),
            request_bytes: body.len().saturating_mul(PARSED_BYTES_PER_JSON_BYTE),
        };
        memory.reserve_response(0)?;
        Ok(memory)
    }

    /// Waits until the response may take `bytes`, in addition to what the request takes.
    pub(crate) fn reserve_response(
        &mut self,
        bytes: usize,
    ) -> std::result::Result<(), RequestError> {
        self.reservation
            .grow_to(self.request_bytes.saturating_add(bytes))
            .map_err(|err| search_error(&err))
    }

    /// Leaves `response` its memory until it is sent, which can take a while. The request is done with.
    fn into_response(mut self, mut response: HttpResponse) -> HttpResponse {
        let bytes = response.body.capacity();
        self.reservation.shrink_to(bytes);
        self.request_bytes = 0;
        if let Err(busy) = self.reserve_response(bytes) {
            return busy.into();
        }
        response.memory = Some(self.reservation);
        response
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
    let registry = Arc::new(ServeRegistry::open_initial(alias, index_path, &config)?);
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
        "  Policy     : {}",
        describe_limits(&config.search_policy)
    )?;
    writeln!(
        out,
        "  Memory     : {} MB for everything that needs more than 1 MB",
        config.memory_budget / (1024 * 1024)
    )?;
    writeln!(
        out,
        "  Attributes : {}",
        describe_public_attributes(&config.search_policy)
    )?;
    let grouping = registry
        .get(alias)
        .ok()
        .and_then(|index| index.attribute_for_distinct().map(str::to_owned));
    if let Some(name) = grouping
        && !config.search_policy.allows_attribute(&name)
    {
        // Searches do not tell their callers why results are not grouped.
        writeln!(
            out,
            "  Distinct   : `\"distinct\": true` has no effect, because `{name}` is not an allowed attribute"
        )?;
    }
    writeln!(out, "  Health     : GET  http://{addr}/health")?;
    out.flush()?;

    for stream_res in listener.incoming() {
        let stream = match stream_res {
            Ok(stream) => stream,
            Err(err) => {
                if err.kind() != io::ErrorKind::ConnectionAborted {
                    thread::sleep(ACCEPT_RETRY_DELAY);
                }
                continue;
            }
        };
        let Some(guard) =
            ConnectionGuard::try_acquire(&active_connections, config.max_concurrent_connections)
        else {
            let busy = HttpResponse::error(
                503,
                "Service Unavailable",
                "server busy: too many concurrent connections",
            );
            let _ = write_http_response(
                &stream,
                &busy,
                config.cors_origin.as_deref(),
                ResponseFraming::default(),
            );
            continue;
        };
        let reg = Arc::clone(&registry);
        let cfg = Arc::clone(&config);
        // `thread::spawn` would panic and end the server when the system is out of threads.
        let _ = thread::Builder::new().spawn(move || {
            let _ = handle_connection(&stream, &reg, &cfg, &guard);
        });
    }
    Ok(())
}

/// Says at startup how much a client can ask for at a time.
fn describe_limits(policy: &SearchPolicy) -> String {
    format!(
        "max_limit={}, max_offset={}, max_window={}, max_facet_limit={}, explain={}",
        policy.max_limit,
        policy.max_offset,
        policy.max_total_window,
        policy.max_facet_limit,
        policy.allow_explain
    )
}

/// Says at startup what clients can see, because by default that is everything in the index.
fn describe_public_attributes(policy: &SearchPolicy) -> String {
    let Some(returned) = &policy.allowed_attributes else {
        return "all public (pass --allowed-attributes to restrict them)".to_owned();
    };
    let returned = returned.join(", ");
    policy.allowed_query_attributes.as_ref().map_or_else(
        || format!("[{returned}]"),
        |used| format!("[{returned}], in queries also [{}]", used.join(", ")),
    )
}

/// Stream of one connection that gives up a request or a response once its time is up.
struct TimedStream<'a> {
    stream: &'a TcpStream,
    deadline: Option<Instant>,
}

impl TimedStream<'_> {
    fn check_time(&self, message: &'static str) -> io::Result<()> {
        if self.deadline.is_some_and(|end| Instant::now() >= end) {
            return Err(io::Error::new(io::ErrorKind::TimedOut, message));
        }
        Ok(())
    }
}

impl Read for TimedStream<'_> {
    fn read(&mut self, buf: &mut [u8]) -> io::Result<usize> {
        self.check_time("the request took too long to arrive")?;
        self.stream.read(buf)
    }
}

impl Write for TimedStream<'_> {
    fn write(&mut self, buf: &[u8]) -> io::Result<usize> {
        self.check_time("the client took too long to receive the response")?;
        // Some systems start the write timeout again whenever a client has received a part of `buf`.
        self.stream
            .write(buf.get(..MAX_WRITTEN_BYTES).unwrap_or(buf))
    }

    fn flush(&mut self) -> io::Result<()> {
        self.stream.flush()
    }
}

/// Answers the requests of one connection until the client or the server ends it.
fn handle_connection(
    stream: &TcpStream,
    registry: &ServeRegistry,
    config: &ServeConfig,
    guard: &ConnectionGuard,
) -> Result<()> {
    let _ = stream.set_read_timeout(Some(READ_TIMEOUT));
    let _ = stream.set_write_timeout(Some(WRITE_TIMEOUT));
    let _ = stream.set_nodelay(true);
    let cors_origin = config.cors_origin.as_deref();

    // The reader lives as long as the connection, because it may already hold the next request.
    let mut reader = BufReader::new(TimedStream {
        stream,
        deadline: None,
    });
    for served in 1..=MAX_REQUESTS_PER_CONNECTION {
        // A client that sends nothing more has not made a mistake, so there is nothing to answer.
        if !matches!(reader.fill_buf(), Ok(buffered) if !buffered.is_empty()) {
            return Ok(());
        }
        reader.get_mut().deadline = Instant::now().checked_add(TRANSFER_TIMEOUT);
        let received = read_http_request(&mut reader);
        reader.get_mut().deadline = None;
        let request = match received {
            Ok(Some(request)) => request,
            Ok(None) => return Ok(()),
            // After an error the end of the request is unknown, so the connection cannot be reused.
            Err((status, reason, msg)) => {
                let response = HttpResponse::error(status, reason, &msg);
                return write_http_response(
                    stream,
                    &response,
                    cors_origin,
                    ResponseFraming::default(),
                );
            }
        };
        let response = dispatch_request(&request, registry, config);
        let framing = ResponseFraming {
            keep_alive: request.keep_alive
                && served < MAX_REQUESTS_PER_CONNECTION
                && guard.has_spare_capacity(),
            head_only: request.method == "HEAD",
        };
        write_http_response(stream, &response, cors_origin, framing)?;
        if !framing.keep_alive {
            return Ok(());
        }
    }
    Ok(())
}

/// Status, reason phrase, and message of a request that cannot be answered normally.
#[expect(
    clippy::redundant_pub_crate,
    reason = "pub(crate) satisfies rustc unreachable_pub inside private binary module"
)]
pub(crate) type RequestError = (u16, &'static str, String);

fn bad_request(message: impl Into<String>) -> RequestError {
    (400, "Bad Request", message.into())
}

/// Returns the answer to a search that failed with `err`.
#[expect(
    clippy::redundant_pub_crate,
    reason = "pub(crate) satisfies rustc unreachable_pub inside private binary module"
)]
pub(crate) fn search_error(err: &SiltError) -> RequestError {
    match err {
        SiltError::Busy => (503, "Service Unavailable", err.to_string()),
        _ => bad_request(err.to_string()),
    }
}

fn read_bounded_line(
    reader: &mut BufReader<TimedStream<'_>>,
    buf: &mut String,
) -> std::result::Result<usize, RequestError> {
    buf.clear();
    let max_read = u64::try_from(MAX_HEADER_LINE_BYTES.saturating_add(1)).unwrap_or(8_193);
    let n = reader
        .by_ref()
        .take(max_read)
        .read_line(buf)
        .map_err(|err| bad_request(format!("failed to read HTTP line: {err}")))?;
    if n > MAX_HEADER_LINE_BYTES {
        return Err((
            431,
            "Request Header Fields Too Large",
            format!("HTTP header line exceeds {MAX_HEADER_LINE_BYTES} bytes"),
        ));
    }
    Ok(n)
}

fn is_blank_line(line: &str) -> bool {
    line == "\r\n" || line == "\n"
}

/// Header fields that decide how a request is read, authorized, and answered.
///
/// A proxy in front of the server must find the same end of the request, or it could be made to pass
/// on a hidden second one. Headers that allow more than one reading are therefore rejected.
#[derive(Debug, Default)]
struct RequestHeaders {
    content_length: Option<usize>,
    authorization: Option<String>,
    api_key: Option<String>,
    host: Option<String>,
    origin: Option<String>,
    user_token: Option<String>,
    trace_id: Option<String>,

    wants_close: bool,
    wants_keep_alive: bool,
}

impl RequestHeaders {
    fn read(reader: &mut BufReader<TimedStream<'_>>) -> std::result::Result<Self, RequestError> {
        let mut headers = Self::default();
        let mut line = String::new();
        for _ in 0..=MAX_HEADER_LINES {
            if read_bounded_line(reader, &mut line)? == 0 || is_blank_line(&line) {
                return Ok(headers);
            }
            headers.apply(&line)?;
        }
        Err((
            431,
            "Request Header Fields Too Large",
            format!("request has more than {MAX_HEADER_LINES} header lines"),
        ))
    }

    fn apply(&mut self, line: &str) -> std::result::Result<(), RequestError> {
        let Some((name, value)) = line.split_once(':') else {
            return Ok(());
        };
        if name.trim() != name {
            return Err(bad_request("whitespace around a header name"));
        }
        let value = value.trim();
        if name.eq_ignore_ascii_case("content-length") {
            // `parse` alone would also accept a leading `+`.
            let length = value
                .bytes()
                .all(|byte| byte.is_ascii_digit())
                .then(|| value.parse::<usize>().ok())
                .flatten()
                .ok_or_else(|| bad_request("invalid Content-Length header"))?;
            if self.content_length.is_some_and(|known| known != length) {
                return Err(bad_request("conflicting Content-Length headers"));
            }
            self.content_length = Some(length);
        } else if name.eq_ignore_ascii_case("transfer-encoding") {
            return Err((
                501,
                "Not Implemented",
                "Transfer-Encoding is not supported; send Content-Length".to_owned(),
            ));
        } else if name.eq_ignore_ascii_case("connection") {
            for option in value.split(',').map(str::trim) {
                self.wants_close |= option.eq_ignore_ascii_case("close");
                self.wants_keep_alive |= option.eq_ignore_ascii_case("keep-alive");
            }
        } else if name.eq_ignore_ascii_case("authorization") {
            self.authorization = Some(value.to_owned());
        } else if name.eq_ignore_ascii_case("x-api-key")
            || name.eq_ignore_ascii_case("x-algolia-api-key")
        {
            self.api_key = Some(value.to_owned());
        } else if name.eq_ignore_ascii_case("host") {
            self.host = Some(value.to_owned());
        } else if name.eq_ignore_ascii_case("origin") {
            self.origin = Some(value.to_owned());
        } else if name.eq_ignore_ascii_case("x-user-token")
            || name.eq_ignore_ascii_case("x-algolia-usertoken")
        {
            self.user_token = Some(value.to_owned());
        } else if name.eq_ignore_ascii_case("traceparent")
            || (name.eq_ignore_ascii_case("x-cloud-trace-context") && self.trace_id.is_none())
        {
            self.trace_id = parse_trace_id(value).map(str::to_owned);
        }
        Ok(())
    }

    /// Returns whether a client speaking `version` leaves the connection open for another request.
    fn allow_keep_alive(&self, version: Option<&str>) -> bool {
        !self.wants_close
            && match version {
                Some("HTTP/1.1") => true,
                Some("HTTP/1.0") => self.wants_keep_alive,
                _ => false,
            }
    }
}

fn read_http_request(
    reader: &mut BufReader<TimedStream<'_>>,
) -> std::result::Result<Option<HttpRequest>, RequestError> {
    let mut request_line = String::new();
    let first = read_bounded_line(reader, &mut request_line)?;
    // Some clients end a body with a line break that its length does not include.
    let n = if is_blank_line(&request_line) {
        read_bounded_line(reader, &mut request_line)?
    } else {
        first
    };
    if n == 0 {
        return Ok(None);
    }

    let mut parts = request_line.split_whitespace();
    let method = parts
        .next()
        .ok_or_else(|| bad_request("missing HTTP method"))?
        .to_owned();
    let target = parts
        .next()
        .ok_or_else(|| bad_request("missing HTTP target"))?;
    let (raw_path, query_string) = target.split_once('?').map_or((target, ""), |(p, q)| (p, q));

    let headers = RequestHeaders::read(reader)?;
    let content_length = headers.content_length.unwrap_or(0);
    if content_length > MAX_REQUEST_BODY_BYTES {
        return Err((
            413,
            "Payload Too Large",
            format!("request body exceeds limit ({MAX_REQUEST_BODY_BYTES} bytes)"),
        ));
    }
    let mut body = vec![0_u8; content_length];
    reader
        .read_exact(&mut body)
        .map_err(|err| bad_request(format!("failed to read request body: {err}")))?;

    Ok(Some(HttpRequest {
        method,
        path: percent_decode(raw_path),
        query_string: query_string.to_owned(),
        keep_alive: headers.allow_keep_alive(parts.next()),
        authorization: headers.authorization,
        api_key_header: headers.api_key,
        host: headers.host,
        origin: headers.origin,
        user_token: headers.user_token,
        trace_id: headers.trace_id,
        body,
    }))
}

/// How the answer to one request is framed on its connection.
#[derive(Debug, Clone, Copy, Default)]
struct ResponseFraming {
    /// Announces that the connection accepts another request.
    keep_alive: bool,
    /// Leaves out the body, which a client does not expect after `HEAD`.
    head_only: bool,
}

fn write_http_response(
    stream: &TcpStream,
    resp: &HttpResponse,
    cors_origin: Option<&str>,
    framing: ResponseFraming,
) -> Result<()> {
    let body = if framing.head_only {
        &[][..]
    } else {
        &resp.body
    };
    // One write for the whole response: on a connection that stays open, small separate writes would
    // wait for the client's delayed acknowledgements. A large one is not worth another copy.
    let (copied, separate) = if body.len() <= MAX_COPIED_BODY_BYTES {
        (body, &[][..])
    } else {
        (&[][..], body)
    };
    let mut message = Vec::with_capacity(copied.len().saturating_add(1_024));
    write!(
        message,
        "HTTP/1.1 {} {}\r\nContent-Type: {}\r\nContent-Length: {}\r\nX-Content-Type-Options: nosniff\r\nX-Frame-Options: DENY\r\nReferrer-Policy: no-referrer\r\n",
        resp.status,
        resp.reason,
        resp.content_type,
        resp.body.len()
    )?;
    if resp.content_type.starts_with("application/json") {
        write!(message, "Cache-Control: no-store\r\n")?;
    }
    if let Some(origin) = cors_origin {
        write!(
            message,
            "Access-Control-Allow-Origin: {origin}\r\nAccess-Control-Allow-Methods: GET, POST, OPTIONS\r\nAccess-Control-Allow-Headers: Authorization, Content-Type, X-API-Key, X-User-Token, traceparent, x-algolia-api-key, x-algolia-application-id, x-algolia-agent, x-algolia-usertoken\r\n"
        )?;
    }
    let connection = if framing.keep_alive {
        format!(
            "keep-alive\r\nKeep-Alive: timeout={}",
            READ_TIMEOUT.as_secs()
        )
    } else {
        "close".to_owned()
    };
    write!(message, "Connection: {connection}\r\n\r\n")?;
    message.extend_from_slice(copied);
    let mut stream = TimedStream {
        stream,
        deadline: Instant::now().checked_add(TRANSFER_TIMEOUT),
    };
    stream.write_all(&message)?;
    stream.write_all(separate)?;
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
        if !config.requires_reload_auth() && req.is_cross_site(config.cors_origin.as_deref()) {
            return HttpResponse::error(
                403,
                "Forbidden",
                "reload without an API key is refused for pages of other sites",
            );
        }
        return handle_reload(alias, &req.body, registry, config);
    }

    // All remaining API endpoints require search API key when configured.
    let token = match (req.extract_token(), segments.as_slice()) {
        (None, ["1", "events"]) => req.events_token(),
        (token, _) => token.map(str::to_owned),
    };
    if !config.is_search_authorized(token.as_deref()) {
        return HttpResponse::error(401, "Unauthorized", "invalid or missing API key");
    }

    if req.method == "GET" && req.path == "/indexes" {
        if config.disable_introspection {
            return HttpResponse::error(404, "Not Found", "index introspection is disabled");
        }
        return describe(None, registry, &config.search_policy);
    }

    if let ("GET", ["indexes", alias, "info"]) = (req.method.as_str(), segments.as_slice()) {
        if config.disable_introspection {
            return HttpResponse::error(404, "Not Found", "index introspection is disabled");
        }
        return describe(Some(alias), registry, &config.search_policy);
    }

    let start = Instant::now();
    match MessageMemory::for_request(&registry.message_memory, &req.body) {
        Ok(mut memory) => {
            let response = dispatch_search(req, &segments, registry, config, start, &mut memory);
            memory.into_response(response)
        }
        Err(busy) => busy.into(),
    }
}

/// Routes the requests that search an index. This one arrived at `start`.
fn dispatch_search(
    req: &HttpRequest,
    segments: &[&str],
    registry: &ServeRegistry,
    config: &ServeConfig,
    start: Instant,
    memory: &mut MessageMemory,
) -> HttpResponse {
    let policy = &config.search_policy;
    let log = RequestLog::new(
        config.search_log.as_deref(),
        req.user_token.as_deref(),
        req.trace_id.as_deref(),
    );
    // Algolia requests say in their body whether they want to be in the log.
    let native_log = if wants_log(&req.query_string) {
        &log
    } else {
        &RequestLog::default()
    };
    match (req.method.as_str(), segments) {
        ("POST", ["indexes", alias, "search"]) => {
            handle_post_search(alias, &req.body, registry, policy, native_log)
        }
        ("GET", ["indexes", alias, "search"]) => {
            handle_get_search(alias, &req.query_string, registry, policy, native_log)
        }
        ("POST", ["indexes", _, "queries"] | ["1", "indexes", "*", "queries"]) => {
            handle_algolia_multi_queries(&req.body, registry, config, &log, start, memory)
        }
        ("POST", ["1", "indexes", index_name, "query"]) => {
            handle_algolia_single_query(index_name, &req.body, registry, policy, &log)
        }
        ("POST", ["1", "indexes", index_name, "facets", facet_name, "query"]) => {
            handle_algolia_facet_values_query(index_name, facet_name, &req.body, registry, policy)
        }
        ("POST", ["1", "events"]) => handle_events(&req.body, registry, &log),
        (_, ["indexes", _, _]) => {
            HttpResponse::error(404, "Not Found", "unsupported endpoint or HTTP method")
        }
        _ => HttpResponse::error(404, "Not Found", "endpoint not found"),
    }
}

/// Returns whether a search with `query_string` in its URL is for the search log. Tests and monitoring
/// switch that off with `analytics=false`, which has the name that it has at Algolia.
fn wants_log(query_string: &str) -> bool {
    !query_string
        .split('&')
        .any(|pair| matches!(pair, "analytics=false" | "analytics=0"))
}

/// Describes the index `alias`, or all indexes without one.
fn describe(alias: Option<&str>, registry: &ServeRegistry, policy: &SearchPolicy) -> HttpResponse {
    match registry.description(alias, policy) {
        Ok(json) => HttpResponse::json_bytes(200, "OK", json),
        Err(err) => err.into(),
    }
}

fn handle_post_search(
    alias: &str,
    body: &[u8],
    registry: &ServeRegistry,
    policy: &SearchPolicy,
    log: &RequestLog<'_>,
) -> HttpResponse {
    let body_str = match std::str::from_utf8(body) {
        Ok(s) if s.trim().is_empty() => "{}",
        Ok(s) => s,
        Err(err) => {
            return HttpResponse::error(400, "Bad Request", &format!("invalid UTF-8: {err}"));
        }
    };
    execute_search(alias, registry, policy, log, |index| {
        index.query_from_json_with_policy(body_str, policy)
    })
}

fn handle_get_search(
    alias: &str,
    query_string: &str,
    registry: &ServeRegistry,
    policy: &SearchPolicy,
    log: &RequestLog<'_>,
) -> HttpResponse {
    execute_search(alias, registry, policy, log, |index| {
        parse_get_query_params(query_string, index, policy)
    })
}

/// Body of a successful search: every field of the engine response plus the time spent on it.
#[derive(Debug, serde::Serialize)]
struct TimedSearchResponse {
    #[serde(flatten)]
    response: SearchResponse,
    processing_time_ms: f64,
}

/// Searches the index `alias` for what `parse_query` returns, which needs the defaults of the index.
fn execute_search(
    alias: &str,
    registry: &ServeRegistry,
    policy: &SearchPolicy,
    log: &RequestLog<'_>,
    parse_query: impl FnOnce(&Index) -> silt_engine::Result<Query>,
) -> HttpResponse {
    let fail = |query: Option<&Query>, error: RequestError| {
        log.failure(alias, query, &error);
        error.into()
    };
    let idx = match registry.get(alias) {
        Ok(i) => i,
        Err(msg) => return fail(None, (404, "Not Found", msg)),
    };
    let query = match parse_query(&idx) {
        Ok(query) => query,
        Err(err) => return fail(None, search_error(&err)),
    };
    let start = Instant::now();
    match idx.search_with_policy_and_scratch(&query, policy, &mut registry.scratch()) {
        Ok(mut response) => {
            let elapsed = start.elapsed();
            log.success(alias, &query, &response, elapsed);
            if let Some(record) = &mut response.log_record {
                // Anybody can ask for the record, and the version tells which flaws the server may have.
                record.silt_version = None;
            }
            HttpResponse::json_serializable(
                200,
                "OK",
                &TimedSearchResponse {
                    response,
                    processing_time_ms: rounded_ms(elapsed),
                },
            )
        }
        Err(err) => fail(Some(&query), search_error(&err)),
    }
}

fn handle_reload(
    alias: &str,
    body: &[u8],
    registry: &ServeRegistry,
    config: &ServeConfig,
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
    let reload_dir = config.reload_dir.as_deref();
    match registry.reload(alias, path, reload_dir, &config.search_policy) {
        Ok(val) => HttpResponse::json(200, "OK", &val),
        Err((status, reason, msg)) => HttpResponse::error(status, reason, &msg),
    }
}

fn parse_get_query_params(
    qs: &str,
    index: &Index,
    policy: &SearchPolicy,
) -> silt_engine::Result<Query> {
    let invalid = |message: String| SiltError::InvalidQuery(message);
    let mut query = index.default_query_with_policy(policy);
    let mut has_limit = false;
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
                    .map_err(|_| invalid(format!("invalid limit `{val}`")))?;
                has_limit = true;
            }
            "offset" => {
                query.offset = val
                    .parse::<usize>()
                    .map_err(|_| invalid(format!("invalid offset `{val}`")))?;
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
                    query.sort.push(SortSpec::parse(clause)?);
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
            // Not for the search itself, see `wants_log`.
            "analytics" => {}
            // Dropping an unknown key such as `filter` would return unfiltered hits that look
            // like a successful filtered search.
            _ => {
                return Err(invalid(format!(
                    "unsupported query parameter `{key}` for GET search; \
                     use POST with a JSON body for filters and other options"
                )));
            }
        }
    }
    if !has_limit && query.offset > 0 {
        index.check_offset_without_limit(policy)?;
    }
    query.validate()?;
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

/// Like [`percent_decode`], but a `+` stands for itself, as in JavaScript.
#[expect(
    clippy::redundant_pub_crate,
    reason = "pub(crate) satisfies rustc unreachable_pub inside private binary module"
)]
pub(crate) fn percent_decode_component(input: &str) -> String {
    percent_decode(&input.replace('+', "%2B"))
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
mod defaults_tests;

#[cfg(test)]
mod search_log_tests;

#[cfg(test)]
mod tests {
    use super::*;
    use silt_builder::{SchemaConfig, build_from_jsonl, export_synthetic_dataset_with_options};
    use silt_engine::CatalogPreset;

    fn test_req(method: &str, path: &str, query_string: &str, body: Vec<u8>) -> HttpRequest {
        HttpRequest {
            method: method.to_owned(),
            path: path.to_owned(),
            query_string: query_string.to_owned(),
            body,
            ..HttpRequest::default()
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
        let reg = ServeRegistry::open_initial("default", &silt_path, &ServeConfig::default())?;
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

    /// Sends `input` over one connection and returns everything the server answers until it closes.
    fn exchange(registry: &ServeRegistry, max_connections: usize, input: &str) -> Result<String> {
        let listener = TcpListener::bind("127.0.0.1:0")?;
        let mut client = TcpStream::connect(listener.local_addr()?)?;
        let (server, _) = listener.accept()?;
        let guard = ConnectionGuard::try_acquire(&Arc::new(AtomicUsize::new(0)), max_connections)
            .context("no free connection")?;
        thread::scope(|scope| {
            // The stream moves into the thread, so that it closes as soon as the server is done.
            let handler = scope.spawn(move || {
                handle_connection(&server, registry, &ServeConfig::default(), &guard)
            });
            client.write_all(input.as_bytes())?;
            client.shutdown(std::net::Shutdown::Write)?;
            let mut output = String::new();
            client.read_to_string(&mut output)?;
            handler
                .join()
                .map_err(|_| anyhow::anyhow!("connection thread panicked"))??;
            Ok(output)
        })
    }

    fn statuses(output: &str) -> Vec<&str> {
        output
            .split("HTTP/1.1 ")
            .skip(1)
            .filter_map(|response| response.get(..3))
            .collect()
    }

    #[test]
    fn connection_answers_requests_until_one_side_ends_it() -> Result<()> {
        let silt_path = std::env::temp_dir().join(format!(
            "silt_serve_keep_alive_unit_test_{}.silt",
            std::process::id()
        ));
        let _ = export_synthetic_dataset_with_options(
            CatalogPreset::Custom(30),
            None,
            &silt_path,
            true,
        )?;
        let reg = ServeRegistry::open_initial("default", &silt_path, &ServeConfig::default())?;
        let health = "GET /health HTTP/1.1\r\nHost: a\r\n\r\n";
        let last = "GET /health HTTP/1.1\r\nConnection: close\r\n\r\n";

        let search =
            "POST /indexes/default/search HTTP/1.1\r\nContent-Length: 13\r\n\r\n{\"q\":\"kinto\"}";
        let output = exchange(&reg, 128, &format!("{health}{search}\r\n{last}{health}"))?;
        assert_eq!(statuses(&output), ["200", "200", "200"]);
        assert_eq!(output.matches("Connection: keep-alive\r\n").count(), 2);
        assert_eq!(output.matches("Keep-Alive: timeout=5\r\n").count(), 2);
        assert_eq!(output.matches("Connection: close\r\n").count(), 1);
        assert!(output.contains("total_hits"));

        // A request that fails after it was read completely does not cost the client the connection.
        let missing = "GET /missing HTTP/1.1\r\n\r\n";
        let output = exchange(&reg, 128, &format!("{missing}{health}"))?;
        assert_eq!(statuses(&output), ["404", "200"]);

        // The body announced for HEAD must not reach the client, which would take it for a response.
        let output = exchange(&reg, 128, "HEAD /missing HTTP/1.1\r\n\r\n")?;
        assert!(output.ends_with("\r\n\r\n"), "{output}");
        assert!(!output.contains("Content-Length: 0"), "{output}");

        let old = "GET /health HTTP/1.0\r\n\r\n";
        let old_keep = "GET /health HTTP/1.0\r\nConnection: Keep-Alive\r\n\r\n";
        assert_eq!(
            statuses(&exchange(&reg, 128, &format!("{old}{old}"))?).len(),
            1
        );
        let output = exchange(&reg, 128, &format!("{old_keep}{old_keep}"))?;
        assert_eq!(statuses(&output).len(), 2);

        // One of two places is half of them, but one of one is all of them.
        let twice = format!("{health}{health}");
        assert_eq!(statuses(&exchange(&reg, 2, &twice)?).len(), 2);
        assert_eq!(statuses(&exchange(&reg, 1, &twice)?).len(), 1);

        let many = exchange(&reg, 128, &health.repeat(MAX_REQUESTS_PER_CONNECTION + 1))?;
        assert_eq!(statuses(&many).len(), MAX_REQUESTS_PER_CONNECTION);

        assert_eq!(exchange(&reg, 128, "")?, "");

        drop(reg);
        let _ = std::fs::remove_file(&silt_path);
        Ok(())
    }

    /// Whatever follows a request whose end is unclear must not be answered as a second request.
    #[test]
    fn connection_ends_after_a_request_with_an_unclear_length() -> Result<()> {
        let silt_path = std::env::temp_dir().join(format!(
            "silt_serve_framing_unit_test_{}.silt",
            std::process::id()
        ));
        let _ = export_synthetic_dataset_with_options(
            CatalogPreset::Custom(30),
            None,
            &silt_path,
            true,
        )?;
        let reg = ServeRegistry::open_initial("default", &silt_path, &ServeConfig::default())?;
        let hidden = "GET /health HTTP/1.1\r\n\r\n";
        for (headers, status) in [
            ("Transfer-Encoding: chunked\r\n".to_owned(), "501"),
            (
                "Content-Length: 0\r\nTransfer-Encoding: chunked\r\n".to_owned(),
                "501",
            ),
            (
                "Content-Length: 0\r\nContent-Length: 26\r\n".to_owned(),
                "400",
            ),
            ("Content-Length: +0\r\n".to_owned(), "400"),
            ("Content-Length: 0, 26\r\n".to_owned(), "400"),
            ("Content-Length:\r\n".to_owned(), "400"),
            ("Content-Length : 26\r\n".to_owned(), "400"),
            ("X-Note: a\r\n Content-Length: 26\r\n".to_owned(), "400"),
            ("Content-Length: 9999999\r\n".to_owned(), "413"),
            ("X-Note: a\r\n".repeat(MAX_HEADER_LINES + 1), "431"),
        ] {
            let input = format!("POST /indexes HTTP/1.1\r\n{headers}\r\n{hidden}");
            let output = exchange(&reg, 128, &input)?;
            assert_eq!(statuses(&output), [status], "{headers:?}");
            assert!(output.contains("Connection: close\r\n"), "{headers:?}");
        }

        let full = "X-Note: a\r\n".repeat(MAX_HEADER_LINES);
        let output = exchange(
            &reg,
            128,
            &format!("GET /health HTTP/1.1\r\n{full}\r\n{hidden}"),
        )?;
        assert_eq!(statuses(&output), ["200", "200"]);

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
        let reg = ServeRegistry::open_initial("default", &silt_path, &ServeConfig::default())?;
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
        let reg = ServeRegistry::open_initial("default", &silt_path, &ServeConfig::default())?;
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
        let reg = ServeRegistry::open_initial("default", &silt_path, &ServeConfig::default())?;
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

        let schema_cfg = SchemaConfig::from_toml_str(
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
        let reg = ServeRegistry::open_initial("places", &silt_path, &ServeConfig::default())?;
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

        let reg = ServeRegistry::open_initial("default", &inside_silt, &ServeConfig::default())?;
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

    fn small_registry(name: &str, config: &ServeConfig) -> Result<(PathBuf, ServeRegistry)> {
        let path = std::env::temp_dir().join(format!("silt_{name}_{}.silt", std::process::id()));
        let preset = CatalogPreset::Custom(30);
        let _ = export_synthetic_dataset_with_options(preset, None, &path, true)?;
        let registry = ServeRegistry::open_initial("default", &path, config)?;
        Ok((path, registry))
    }

    #[test]
    fn instantsearch_fills_every_page_that_nb_pages_counts() -> Result<()> {
        let path =
            std::env::temp_dir().join(format!("silt_serve_pages_{}.silt", std::process::id()));
        let preset = CatalogPreset::Custom(1_200);
        let _ = export_synthetic_dataset_with_options(preset, None, &path, true)?;
        let reg = ServeRegistry::open_initial("default", &path, &ServeConfig::default())?;
        let cfg = ServeConfig::default();

        for index_name in ["default", "default:price_yen:desc"] {
            let requests: Vec<serde_json::Value> = (0..10)
                .map(|page| {
                    json!({
                        "indexName": index_name,
                        "params": { "query": "", "page": page, "hitsPerPage": 100 }
                    })
                })
                .collect();
            let body = serde_json::to_vec(&json!({ "requests": requests }))?;
            let req = test_req("POST", "/1/indexes/*/queries", "", body);
            let resp = dispatch_request(&req, &reg, &cfg);
            assert_eq!(resp.status, 200);

            let parsed: serde_json::Value = serde_json::from_slice(&resp.body)?;
            let results = parsed
                .get("results")
                .and_then(serde_json::Value::as_array)
                .context("missing results array")?;
            let mut ids = std::collections::BTreeSet::new();
            for result in results {
                assert_eq!(result.get("nbPages"), Some(&json!(10)), "{index_name}");
                let hits = result
                    .get("hits")
                    .and_then(serde_json::Value::as_array)
                    .context("missing hits array")?;
                assert_eq!(hits.len(), 100, "{index_name}");
                ids.extend(hits.iter().filter_map(|hit| hit.get("objectID")?.as_str()));
            }
            assert_eq!(ids.len(), 1_000, "{index_name}");
        }

        drop(reg);
        std::fs::remove_file(&path)?;
        Ok(())
    }

    #[test]
    fn a_batch_that_takes_too_long_is_given_up() -> Result<()> {
        let (path, reg) = small_registry("serve_slow_batch", &ServeConfig::default())?;
        let impatient = ServeConfig {
            max_search_delay: Duration::ZERO,
            ..ServeConfig::default()
        };
        let status = |searches: usize, config: &ServeConfig| {
            let search = json!({ "indexName": "default", "params": { "query": "" } });
            let body = json!({ "requests": vec![search; searches] }).to_string();
            let req = test_req("POST", "/1/indexes/*/queries", "", body.into_bytes());
            dispatch_request(&req, &reg, config).status
        };
        assert_eq!(status(3, &ServeConfig::default()), 200);
        // A search that has started is always answered.
        assert_eq!(status(1, &impatient), 200);
        assert_eq!(status(2, &impatient), 503);

        drop(reg);
        std::fs::remove_file(&path)?;
        Ok(())
    }

    /// Serves an index with thousands of words that start with "a", so that a search for this letter needs
    /// memory that others have to share.
    fn dictionary(name: &str, config: &ServeConfig) -> Result<(PathBuf, ServeRegistry)> {
        let schema = r#"
            source.id_column = "id"
            tokenizer.preset = "ja_en_default"
            [[fields.text]]
            name = "title"
            weight = 1.0
            store = true
            [[fields.facet]]
            name = "kind"
            type = "string"
        "#;
        let mut items = Vec::new();
        let pairs = ('a'..='z').flat_map(|a| ('a'..='z').map(move |b| (a, b)));
        let words = pairs.flat_map(|(a, b)| ('a'..='l').map(move |c| format!("a{a}{b}{c}x")));
        for (id, word) in words.enumerate() {
            writeln!(items, r#"{{"id":{id},"title":"{word}","kind":"word"}}"#)?;
        }
        let path = std::env::temp_dir().join(format!("silt_{name}_{}.silt", std::process::id()));
        let source = path.with_extension("jsonl");
        std::fs::write(&source, items)?;
        build_from_jsonl(&SchemaConfig::from_toml_str(schema)?, &source, &path)?;
        std::fs::remove_file(&source)?;
        let registry = ServeRegistry::open_initial("default", &path, config)?;
        Ok((path, registry))
    }

    #[test]
    fn only_large_searches_wait_for_memory() -> Result<()> {
        let config = ServeConfig {
            memory_budget: 0,
            max_search_delay: Duration::ZERO,
            ..ServeConfig::default()
        };
        let (path, reg) = dictionary("serve_search_memory", &config)?;
        let statuses = |q: &str| {
            let batch = json!({ "requests": [{ "indexName": "default", "query": q }] });
            let ask = |method: &str, url: &str, params: &str, body: &serde_json::Value| {
                let req = test_req(method, url, params, body.to_string().into_bytes());
                dispatch_request(&req, &reg, &config).status
            };
            [
                ask("POST", "/indexes/default/search", "", &json!({ "q": q })),
                ask(
                    "GET",
                    "/indexes/default/search",
                    &format!("q={q}"),
                    &json!({}),
                ),
                ask("POST", "/indexes/default/queries", "", &batch),
                ask("POST", "/1/indexes/*/queries", "", &batch),
                ask(
                    "POST",
                    "/1/indexes/default/query",
                    "",
                    &json!({ "query": q }),
                ),
                ask(
                    "POST",
                    "/1/indexes/default/facets/kind/query",
                    "",
                    &json!({ "query": q }),
                ),
            ]
        };

        let mut others = reg.search_memory.reservation();
        others.grow_to(2 * MemoryBudget::UNCOUNTED_BYTES)?;
        assert_eq!(statuses("a"), [503; 6]);
        assert_eq!(statuses("abcx"), [200; 6]);
        drop(others);
        assert_eq!(statuses("a"), [200; 6]);

        drop(reg);
        std::fs::remove_file(&path)?;
        Ok(())
    }

    #[test]
    fn large_requests_and_responses_wait_for_memory() -> Result<()> {
        let config = ServeConfig {
            memory_budget: 0,
            max_search_delay: Duration::ZERO,
            ..ServeConfig::default()
        };
        let (path, reg) = small_registry("serve_message_memory", &config)?;
        let status = |padding: usize| {
            let body = json!({ "q": "", "unused": " ".repeat(padding) }).to_string();
            let req = test_req("POST", "/indexes/default/search", "", body.into_bytes());
            dispatch_request(&req, &reg, &config).status
        };
        let respond = |megabytes: usize| -> Result<HttpResponse> {
            let memory = MessageMemory::for_request(&reg.message_memory, b"{}")
                .map_err(|(_, _, msg)| anyhow::Error::msg(msg))?;
            let body = vec![b' '; megabytes * 1024 * 1024];
            Ok(memory.into_response(HttpResponse::json_bytes(200, "OK", body)))
        };

        let first = respond(3)?;
        assert_eq!(first.status, 200);
        // Others have to wait until it is sent, as long as they need a lot of memory, too.
        assert_eq!([100, 20_000].map(status), [200, 503]);
        assert_eq!([respond(1)?.status, respond(2)?.status], [200, 503]);
        drop(first);
        assert_eq!([100, 20_000].map(status), [200, 200]);
        assert_eq!(respond(2)?.status, 200);

        drop(reg);
        std::fs::remove_file(&path)?;
        Ok(())
    }

    #[test]
    fn descriptions_are_made_once_for_each_index_and_policy() -> Result<()> {
        let config = ServeConfig::default();
        let (path, reg) = small_registry("serve_descriptions", &config)?;
        let description = |alias: Option<&str>, policy: &SearchPolicy| {
            reg.description(alias, policy)
                .map_err(|(_, _, msg)| anyhow::Error::msg(msg))
        };
        let everything = SearchPolicy::default();
        let title_only = SearchPolicy::default().with_allowed_attributes(vec!["title".to_owned()]);
        let default = Some("default");

        let first = description(default, &everything)?;
        assert!(Arc::ptr_eq(&first, &description(default, &everything)?));
        for (alias, policy) in [(default, &title_only), (None, &everything)] {
            let other = description(alias, policy)?;
            assert_ne!(first, other);
            assert!(Arc::ptr_eq(&other, &description(alias, policy)?));
        }
        assert!(description(Some("unknown"), &everything).is_err());

        reg.reload("another", &path.display().to_string(), None, &everything)
            .map_err(|(_, _, msg)| anyhow::Error::msg(msg))?;
        assert!(!Arc::ptr_eq(&first, &description(default, &everything)?));
        let all = String::from_utf8(description(None, &everything)?.to_vec())?;
        assert!(all.contains(r#""alias":"another""#));

        drop(reg);
        std::fs::remove_file(&path)?;
        Ok(())
    }

    #[test]
    fn request_that_arrives_too_slowly_is_given_up() -> Result<()> {
        let listener = TcpListener::bind("127.0.0.1:0")?;
        let mut client = TcpStream::connect(listener.local_addr()?)?;
        let (server, _) = listener.accept()?;
        client.write_all(b"GET /health HTTP/1.1\r\n\r\nGET /health HTTP/1.1\r\n\r\n")?;

        let mut late = BufReader::new(TimedStream {
            stream: &server,
            deadline: Some(Instant::now()),
        });
        assert_eq!(
            read_http_request(&mut late)
                .err()
                .map(|(status, ..)| status),
            Some(400)
        );
        late.get_mut().deadline = Instant::now().checked_add(TRANSFER_TIMEOUT);
        assert!(matches!(read_http_request(&mut late), Ok(Some(_))));
        Ok(())
    }

    #[test]
    fn response_that_is_received_too_slowly_is_given_up() -> Result<()> {
        let listener = TcpListener::bind("127.0.0.1:0")?;
        let mut client = TcpStream::connect(listener.local_addr()?)?;
        let (server, _) = listener.accept()?;

        let mut stream = TimedStream {
            stream: &server,
            deadline: Some(Instant::now()),
        };
        let late = stream.write_all(b"late").map_err(|err| err.kind());
        assert_eq!(late, Err(io::ErrorKind::TimedOut));
        stream.deadline = Instant::now().checked_add(TRANSFER_TIMEOUT);
        stream.write_all(b"in time")?;
        let mut received = [0; 7];
        client.read_exact(&mut received)?;
        assert_eq!(&received, b"in time");
        Ok(())
    }

    #[test]
    fn facet_search_limits_the_length_of_highlight_tags() -> Result<()> {
        let (path, reg) = small_registry("serve_facet_tags", &ServeConfig::default())?;
        let status = |tag: String, cfg: &ServeConfig| -> Result<(u16, String)> {
            let body =
                json!({ "facetQuery": "キ", "highlightPreTag": tag, "highlightPostTag": "]" });
            let url = "/1/indexes/default/facets/category/query";
            let req = test_req("POST", url, "", serde_json::to_vec(&body)?);
            let resp = dispatch_request(&req, &reg, cfg);
            Ok((resp.status, String::from_utf8(resp.body.to_vec())?))
        };
        let open = ServeConfig::default();
        let (code, body) = status("[".to_owned(), &open)?;
        assert_eq!(code, 200);
        assert!(body.contains("[キ]"), "{body}");
        assert_eq!(status("x".repeat(64), &open)?.0, 200);
        assert_eq!(status("x".repeat(65), &open)?.0, 400);

        // Tags that the policy ignores cannot be too long either.
        let strict = ServeConfig {
            search_policy: SearchPolicy::strict_public(),
            ..ServeConfig::default()
        };
        let (code, body) = status("x".repeat(65), &strict)?;
        assert_eq!(code, 200);
        assert!(body.contains("<em>キ</em>"), "{body}");

        drop(reg);
        std::fs::remove_file(&path)?;
        Ok(())
    }

    #[test]
    fn keys_are_compared_without_surrounding_whitespace() -> Result<()> {
        let cfg = ServeConfig {
            api_key: Some("search-key\n".to_owned()),
            admin_key: Some(" \n".to_owned()),
            ..ServeConfig::default()
        }
        .validate()?;
        let mut req = test_req("GET", "/indexes", "", Vec::new());
        assert!(!cfg.is_search_authorized(req.extract_token()));
        assert!(!cfg.is_admin_authorized(&req));
        req.api_key_header = Some("search-key".to_owned());
        assert!(cfg.is_search_authorized(req.extract_token()));
        // A blank admin key locks the endpoint instead of opening it.
        assert!(!cfg.is_admin_authorized(&req));
        Ok(())
    }

    #[test]
    fn reload_without_a_key_is_refused_for_other_sites() -> Result<()> {
        let (path, reg) = small_registry("serve_cross_site", &ServeConfig::default())?;
        let body = serde_json::to_vec(&json!({ "path": path.display().to_string() }))?;
        let status = |origin: Option<&str>, cfg: &ServeConfig, key: Option<&str>| {
            let mut req = test_req("POST", "/indexes/default/reload", "", body.clone());
            req.host = Some("127.0.0.1:7700".to_owned());
            req.origin = origin.map(str::to_owned);
            req.api_key_header = key.map(str::to_owned);
            dispatch_request(&req, &reg, cfg).status
        };
        let open = ServeConfig {
            allow_reload: true,
            ..ServeConfig::default()
        };
        assert_eq!(status(None, &open, None), 200);
        assert_eq!(status(Some("http://127.0.0.1:7700"), &open, None), 200);
        assert_eq!(status(Some("https://example.com"), &open, None), 403);
        assert_eq!(status(Some("null"), &open, None), 403);

        let shared = ServeConfig {
            cors_origin: Some("https://example.com".to_owned()),
            ..open.clone()
        };
        assert_eq!(status(Some("https://example.com"), &shared, None), 200);
        assert_eq!(status(Some("https://example.org"), &shared, None), 403);

        // Other sites do not know the key, so a request that has it is wanted.
        let keyed = ServeConfig {
            admin_key: Some("admin".to_owned()),
            ..open
        };
        let site = Some("https://example.com");
        assert_eq!(status(site, &keyed, Some("admin")), 200);
        assert_eq!(status(site, &keyed, None), 401);

        drop(reg);
        std::fs::remove_file(&path)?;
        Ok(())
    }

    /// Serves an index in which customers must not learn about `supplier` and `margin`.
    fn shop(name: &str) -> Result<(PathBuf, ServeRegistry, ServeConfig)> {
        let schema = r#"
            attribute_for_distinct = "supplier"
            source.id_column = "id"
            tokenizer.preset = "ja_en_default"
            fields.stored = ["brand", "supplier", "price", "margin"]
            [[fields.text]]
            name = "title"
            weight = 1.0
            store = true
            [[fields.facet]]
            name = "brand"
            type = "string"
            [[fields.facet]]
            name = "supplier"
            type = "string"
            [[fields.fast]]
            name = "price"
            type = "i64"
            [[fields.fast]]
            name = "margin"
            type = "i64"
        "#;
        let items = concat!(
            r#"{"id":1,"title":"Red mug","brand":"Hario","supplier":"Kakushi","price":900,"margin":41}"#,
            "\n",
            r#"{"id":2,"title":"Blue mug","brand":"Kinto","supplier":"Mitsu","price":1200,"margin":27}"#,
            "\n",
        );
        let path = std::env::temp_dir().join(format!("silt_{name}_{}.silt", std::process::id()));
        let source = path.with_extension("jsonl");
        std::fs::write(&source, items)?;
        build_from_jsonl(&SchemaConfig::from_toml_str(schema)?, &source, &path)?;
        std::fs::remove_file(&source)?;
        let registry = ServeRegistry::open_initial("default", &path, &ServeConfig::default())?;
        let config = ServeConfig {
            search_policy: SearchPolicy::strict_public()
                .with_allowed_attributes(vec!["title".to_owned(), "brand".to_owned()])
                .with_allowed_query_attributes(vec!["price".to_owned()]),
            ..ServeConfig::default()
        };
        Ok((path, registry, config.validate()?))
    }

    #[test]
    fn responses_leave_out_attributes_that_are_not_public() -> Result<()> {
        let (path, reg, public) = shop("serve_public_attributes")?;
        let everything = ServeConfig::default();
        let (search, instant) = ("/indexes/default/search", "/1/indexes/default/query");
        // The words of hidden attributes count as terms, too.
        let term_count = reg.get("default").map_err(anyhow::Error::msg)?.term_count();
        let term_count = format!(r#""term_count":{term_count}"#);
        for (url, params, body) in [
            ("/indexes", "", ""),
            ("/indexes/default/info", "", ""),
            (search, "q=mug&attributes=*&highlight=true", ""),
            (
                search,
                "",
                r#"{"q":"mug","attributes_to_retrieve":["*"],"facet_stats":["*"]}"#,
            ),
            (instant, "", r#"{"query":"mug"}"#),
            (
                instant,
                "",
                r#"{"query":"mug","facets":["*"],"attributesToSnippet":["*:5"]}"#,
            ),
        ] {
            let method = if body.is_empty() { "GET" } else { "POST" };
            let answer = |config: &ServeConfig| -> Result<String> {
                let req = test_req(method, url, params, body.as_bytes().to_vec());
                let resp = dispatch_request(&req, &reg, config);
                assert_eq!(resp.status, 200, "{url} {params} {body}");
                Ok(String::from_utf8(resp.body.to_vec())?)
            };
            let secrets = ["supplier", "margin", "Kakushi", "Mitsu", &term_count];
            let tells_secret = |text: &str| secrets.iter().any(|secret| text.contains(secret));
            assert!(tells_secret(&answer(&everything)?), "{url} {body}");
            let answer = answer(&public)?;
            assert!(!tells_secret(&answer), "{answer}");
            assert!(answer.contains("brand"), "{answer}");
        }

        // Without an admin key, everyone who may search may also reload.
        let body = json!({ "path": path.display().to_string() }).to_string();
        let reload = |config: &ServeConfig| -> Result<String> {
            let config = ServeConfig {
                allow_reload: true,
                ..config.clone()
            };
            let url = "/indexes/default/reload";
            let req = test_req("POST", url, "", body.clone().into_bytes());
            Ok(String::from_utf8(
                dispatch_request(&req, &reg, &config).body.to_vec(),
            )?)
        };
        assert!(reload(&everything)?.contains(&term_count));
        let answer = reload(&public)?;
        assert!(answer.contains(r#""term_count":0"#), "{answer}");

        drop(reg);
        std::fs::remove_file(&path)?;
        Ok(())
    }

    #[test]
    fn refusals_do_not_tell_hidden_attributes_from_unknown_ones() -> Result<()> {
        let (path, reg, config) = shop("serve_refused_attributes")?;
        let ask = |url: &str, params: &str, body: &str| -> Result<(u16, String)> {
            let method = if body.is_empty() { "GET" } else { "POST" };
            let req = test_req(method, url, params, body.as_bytes().to_vec());
            let resp = dispatch_request(&req, &reg, &config);
            Ok((resp.status, String::from_utf8(resp.body.to_vec())?))
        };
        let (search, instant) = ("/indexes/default/search", "/1/indexes/default/query");
        let mut requests = vec![
            (search, "q=mug&facets=NAME", String::new()),
            (search, "q=mug&sort=NAME:asc", String::new()),
            (search, "q=mug&attributes=NAME", String::new()),
        ];
        let own_parameters = [r#""filter":{"NAME":{"gte":30}}"#, r#""boost":{"NAME":1.0}"#];
        requests.extend(own_parameters.map(|own| (search, "", format!(r#"{{"q":"mug",{own}}}"#))));
        for (url, parameters) in [
            (instant, r#""facets":["brand","NAME"]"#),
            (instant, r#""facetFilters":[["NAME:Mitsu","NAME:41"]]"#),
            (instant, r#""numericFilters":["NAME>=30"]"#),
            (instant, r#""filters":"brand:Hario OR NAME:Mitsu""#),
            (instant, r#""optionalFilters":["NAME:Mitsu"]"#),
            (instant, r#""ratingFacets":["NAME"]"#),
            (instant, r#""attributesToRetrieve":["NAME"]"#),
            (instant, r#""attributesToHighlight":["NAME"]"#),
            (instant, r#""attributesToSnippet":["NAME:5"]"#),
            (instant, r#""restrictSearchableAttributes":["NAME"]"#),
            (instant, r#""distinct":true,"attributeForDistinct":"NAME""#),
            (instant, r#""type":"facet","facet":"NAME""#),
            ("/1/indexes/default:NAME:desc/query", r#""page":0"#),
            (
                "/1/indexes/default/facets/NAME/query",
                r#""facetQuery":"K""#,
            ),
        ] {
            requests.push((url, "", format!(r#"{{"query":"mug",{parameters}}}"#)));
        }
        for (url, params, body) in requests {
            let refusal = |name: &str| -> Result<String> {
                let [url, params, body] =
                    [url, params, &body].map(|text| text.replace("NAME", name));
                let (status, message) = ask(&url, &params, &body)?;
                assert_eq!(status, 400, "{url} {params} {body}: {message}");
                Ok(message.replace(name, "NAME"))
            };
            let unknown = refusal("nowhere")?;
            assert!(
                unknown.contains("not permitted by search policy"),
                "{unknown}"
            );
            assert_eq!(refusal("supplier")?, unknown, "{url} {params} {body}");
            assert_eq!(refusal("margin")?, unknown, "{url} {params} {body}");
        }

        // The index has a hidden attribute for this, so it has no effect.
        let (status, body) = ask(instant, "", r#"{"query":"mug","distinct":true}"#)?;
        assert_eq!(status, 200, "{body}");
        assert!(body.contains(r#""nbHits":2"#), "{body}");
        // A public attribute that has no facet is skipped, as it is without an allowlist.
        let (status, body) = ask(instant, "", r#"{"query":"mug","facets":["title","price"]}"#)?;
        assert_eq!(status, 200, "{body}");
        assert!(body.contains(r#""facets_stats":{"price""#), "{body}");

        drop(reg);
        std::fs::remove_file(&path)?;
        Ok(())
    }

    #[test]
    fn filters_that_are_too_long_are_not_parsed() -> Result<()> {
        let (path, reg, config) = shop("serve_long_filters")?;
        for (url, text) in [
            ("/indexes/default/search", "q"),
            ("/1/indexes/default/query", "query"),
        ] {
            // Only parsing `filters` tells that these parentheses are nested too deeply.
            for (length, reason) in [(1_024, "nesting depth"), (1_025, "length 1025")] {
                let body = json!({ text: "mug", "filters": "(".repeat(length) }).to_string();
                let req = test_req("POST", url, "", body.into_bytes());
                let resp = dispatch_request(&req, &reg, &config);
                assert_eq!(resp.status, 400, "{url} {length}");
                let message = String::from_utf8(resp.body.to_vec())?;
                assert!(message.contains(reason), "{url} {length}: {message}");
            }
        }

        drop(reg);
        std::fs::remove_file(&path)?;
        Ok(())
    }

    #[test]
    fn attribute_lists_that_would_not_restrict_anything_are_startup_errors() -> Result<()> {
        let names = |list: &[&str]| list.iter().map(|&name| name.to_owned()).collect();
        let start = |search_policy: SearchPolicy| {
            let config = ServeConfig {
                search_policy,
                ..ServeConfig::default()
            };
            config.validate()
        };
        let strict = SearchPolicy::strict_public;
        for list in [&["*"][..], &["*", "-margin"], &["title", "-margin"]] {
            let listed = strict().with_allowed_attributes(names(list));
            assert!(start(listed).is_err(), "{list:?}");
        }
        assert!(start(strict().with_allowed_query_attributes(names(&["price"]))).is_err());

        let all = start(strict())?;
        let described = describe_public_attributes(&all.search_policy);
        assert!(described.starts_with("all public"), "{described}");
        let title = start(strict().with_allowed_attributes(names(&["title"])))?.search_policy;
        assert_eq!(describe_public_attributes(&title), "[title]");
        let both = title.with_allowed_query_attributes(names(&["price"]));
        assert_eq!(
            describe_public_attributes(&both),
            "[title], in queries also [price]"
        );
        Ok(())
    }
}
