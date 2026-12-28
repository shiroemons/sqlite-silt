#![forbid(unsafe_code)]
//! Algolia `InstantSearch` wire-protocol adapter for `silt serve`.
//!
//! Supports:
//! - `POST /1/indexes/*/queries` (multi-search batches, disjunctive faceting, virtual replica
//!   sort suffix `<alias>:<field>:asc|desc`, URL-encoded `params` strings and JSON params objects)
//! - `POST /1/indexes/:indexName/query` (single-index Algolia search endpoint)
//! - `POST /1/indexes/:indexName/facets/:facetName/query` (`searchForFacetValues`)

use std::collections::{BTreeMap, BTreeSet};
use std::sync::Arc;
use std::time::Instant;

use serde::ser::SerializeMap;
use serde::{Deserialize, Serialize};
use serde_json::{Map, Value, json};
use silt_engine::{
    AroundPrecision, AroundRadius, DEFAULT_HIGHLIGHT_POST_TAG, DEFAULT_HIGHLIGHT_PRE_TAG,
    DistinctConfig, FacetBucket, FacetOrderingFacets, FacetSortOrder, FilterExpr, FilterValue,
    GeoPoint, Index, LanguageOption, OptionalFilter, OptionalFilterGroup, Query, QueryType,
    RatingFacetSpec, RemoveWordsIfNoResults, RenderingContent, SearchDefaults, SearchHit,
    SearchResponse, SearchScratch, SortSpec, TypoToleranceMode, escape_html,
    highlight_text_escaped, parse_facet_filter_atom, parse_inside_bounding_box_value,
    parse_inside_polygon_value, parse_numeric_filter_atom, parse_optional_filter_atom,
    parse_tag_filter_atom,
};

use crate::search_log::RequestLog;
use crate::serve::{
    HttpResponse, MessageMemory, RequestError, ServeConfig, ServeRegistry, percent_decode,
    search_error,
};

const MAX_ALGOLIA_BATCH_REQUESTS: usize = 32;
const WIDGET_PRE_TAG: &str = "__ais-highlight__";
const WIDGET_POST_TAG: &str = "__/ais-highlight__";

/// JSON object wrapper preserving exact key insertion order without requiring `serde_json/preserve_order`.
struct OrderedCountMap(Vec<(String, u64)>);

impl Serialize for OrderedCountMap {
    fn serialize<S>(&self, serializer: S) -> Result<S::Ok, S::Error>
    where
        S: serde::Serializer,
    {
        let mut map = serializer.serialize_map(Some(self.0.len()))?;
        for (k, v) in &self.0 {
            map.serialize_entry(k, v)?;
        }
        map.end()
    }
}

#[derive(Serialize)]
#[serde(untagged)]
enum AlgoliaBatchItem {
    Search(Box<AlgoliaSearchPayload>),
    Facet(Value),
}

#[derive(Serialize)]
#[serde(rename_all = "camelCase")]
struct AlgoliaSearchPayload {
    index: String,
    hits: Vec<Value>,
    nb_hits: u64,
    page: usize,
    nb_pages: u64,
    hits_per_page: usize,
    #[serde(skip_serializing_if = "Option::is_none")]
    offset: Option<usize>,
    #[serde(skip_serializing_if = "Option::is_none")]
    length: Option<usize>,
    #[serde(rename = "processingTimeMS")]
    processing_time_ms: u64,
    exhaustive_nb_hits: bool,
    exhaustive_facets_count: bool,
    query: String,
    params: String,
    facets: BTreeMap<String, OrderedCountMap>,
    #[serde(rename = "facets_stats", skip_serializing_if = "Option::is_none")]
    facets_stats: Option<Map<String, Value>>,
    #[serde(skip_serializing_if = "Option::is_none")]
    rating_facets: Option<BTreeMap<String, OrderedCountMap>>,
    #[serde(skip_serializing_if = "Option::is_none")]
    rendering_content: Option<RenderingContent>,
    #[serde(skip_serializing_if = "Option::is_none")]
    user_data: Option<Vec<Value>>,
    #[serde(skip_serializing_if = "Option::is_none")]
    applied_rules: Option<Vec<Value>>,
    #[serde(rename = "queryID", skip_serializing_if = "Option::is_none")]
    query_id: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    applied_relevancy_strictness: Option<u32>,
}

/// Handles `POST /1/indexes/*/queries` (Algolia `InstantSearch` multi-search batch), which arrived at
/// `start` and has `memory`.
#[must_use]
#[expect(
    clippy::redundant_pub_crate,
    reason = "pub(crate) satisfies rustc unreachable_pub inside private binary module"
)]
pub(crate) fn handle_algolia_multi_queries(
    body: &[u8],
    registry: &ServeRegistry,
    config: &ServeConfig,
    log: &RequestLog<'_>,
    start: Instant,
    memory: &mut MessageMemory,
) -> HttpResponse {
    let mut parsed: Value = match serde_json::from_slice(body) {
        Ok(v) => v,
        Err(err) => {
            return HttpResponse::error(400, "Bad Request", &format!("invalid JSON body: {err}"));
        }
    };

    let Some(Value::Array(requests)) = parsed.get_mut("requests").map(Value::take) else {
        return HttpResponse::error(
            400,
            "Bad Request",
            "expected JSON object with `requests` array",
        );
    };

    let count = requests.len();
    if count > MAX_ALGOLIA_BATCH_REQUESTS {
        return HttpResponse::error(
            400,
            "Bad Request",
            &format!("batch request count {count} exceeds maximum {MAX_ALGOLIA_BATCH_REQUESTS}"),
        );
    }

    // Every result is written as soon as it is there, because it takes ten times the memory before.
    let mut results = br#"{"results":["#.to_vec();
    let mut scratch = registry.scratch();

    for (position, request) in requests.into_iter().enumerate() {
        if position > 0 {
            if start.elapsed() >= config.max_search_delay {
                return HttpResponse::error(
                    503,
                    "Service Unavailable",
                    &format!(
                        "the batch took too long and was given up after {position} of {count} requests"
                    ),
                );
            }
            results.push(b',');
        }
        let result = execute_single_algolia_request(
            request,
            registry,
            &config.search_policy,
            log,
            &mut scratch,
        )
        .and_then(|item| {
            serde_json::to_writer(&mut results, &item)
                .map_err(|err| (500, "Internal Server Error", err.to_string()))?;
            memory.reserve_response(results.capacity())
        });
        if let Err(err) = result {
            return err.into();
        }
    }

    results.extend_from_slice(b"]}");
    HttpResponse::json_bytes(200, "OK", results)
}

/// Handles `POST /1/indexes/:indexName/query` (Algolia single-index search endpoint).
#[must_use]
#[expect(
    clippy::redundant_pub_crate,
    reason = "pub(crate) satisfies rustc unreachable_pub inside private binary module"
)]
pub(crate) fn handle_algolia_single_query(
    index_name: &str,
    body: &[u8],
    registry: &ServeRegistry,
    policy: &silt_engine::SearchPolicy,
    log: &RequestLog<'_>,
) -> HttpResponse {
    let mut body_val: Value = if body.is_empty() {
        Value::Object(Map::new())
    } else {
        match serde_json::from_slice(body) {
            Ok(v) => v,
            Err(err) => {
                return HttpResponse::error(
                    400,
                    "Bad Request",
                    &format!("invalid JSON body: {err}"),
                );
            }
        }
    };
    let Some(obj) = body_val.as_object_mut() else {
        return HttpResponse::error(400, "Bad Request", "expected JSON object body");
    };
    obj.insert("indexName".to_owned(), Value::String(index_name.to_owned()));

    let mut scratch = registry.scratch();
    match execute_single_algolia_request(body_val, registry, policy, log, &mut scratch) {
        Ok(AlgoliaBatchItem::Search(payload)) => {
            HttpResponse::json_serializable(200, "OK", &payload)
        }
        Ok(AlgoliaBatchItem::Facet(val)) => HttpResponse::json(200, "OK", &val),
        Err((status, reason, msg)) => HttpResponse::error(status, reason, &msg),
    }
}

/// Handles `POST /1/indexes/:indexName/facets/:facetName/query` (`searchForFacetValues`).
#[must_use]
#[expect(
    clippy::redundant_pub_crate,
    reason = "pub(crate) satisfies rustc unreachable_pub inside private binary module"
)]
pub(crate) fn handle_algolia_facet_values_query(
    index_name: &str,
    facet_name: &str,
    body: &[u8],
    registry: &ServeRegistry,
    policy: &silt_engine::SearchPolicy,
) -> HttpResponse {
    let body_val: Value = if body.is_empty() {
        Value::Object(Map::new())
    } else {
        match serde_json::from_slice(body) {
            Ok(v) => v,
            Err(err) => {
                return HttpResponse::error(
                    400,
                    "Bad Request",
                    &format!("invalid JSON body: {err}"),
                );
            }
        }
    };

    let params = extract_merged_params(body_val);
    let mut scratch = registry.scratch();
    match execute_algolia_facet_request(
        index_name,
        facet_name,
        &params,
        registry,
        policy,
        &mut scratch,
    ) {
        Ok(result) => HttpResponse::json(200, "OK", &result),
        Err((status, reason, msg)) => HttpResponse::error(status, reason, &msg),
    }
}

fn execute_algolia_facet_request(
    index_name: &str,
    facet_name: &str,
    params: &Map<String, Value>,
    registry: &ServeRegistry,
    policy: &silt_engine::SearchPolicy,
    scratch: &mut SearchScratch,
) -> Result<Value, RequestError> {
    if facet_name.trim().is_empty() {
        return Err((
            400,
            "Bad Request",
            "facet search request missing `facet` / `facetName`".to_owned(),
        ));
    }
    let (alias, replica_sort) = resolve_index_name_and_sort(index_name, registry);
    let idx = registry
        .get(&alias)
        .map_err(|msg| (404, "Not Found", msg))?;

    let facet_query = get_str_param(params, "facetQuery").unwrap_or_default();
    let max_facet_hits = get_usize_param(params, "maxFacetHits")
        .unwrap_or(10)
        .min(policy.max_facet_limit);
    let custom_tag = |key| {
        policy
            .allow_custom_highlight_tags
            .then(|| get_str_param(params, key))
            .flatten()
    };

    let mut silt_query = build_silt_query(params, &idx, policy, replica_sort)
        .map_err(|msg| (400, "Bad Request", msg))?;
    silt_query.limit = 0;
    silt_query.offset = 0;
    silt_query.facets = vec![facet_name.to_owned()];
    silt_query.facet_stats.clear();
    silt_query.rating_facets.clear();
    silt_query.facet_limit = max_facet_hits;
    silt_query.facet_query = (!facet_query.trim().is_empty()).then(|| facet_query.clone());
    silt_query.attributes_to_retrieve = None;
    silt_query.attributes_to_snippet = None;
    silt_query.snippet_ellipsis_text = None;
    silt_query.highlight = false;
    // Every match in every value repeats the tags, so the policy has to limit their length here too.
    silt_query.highlight_pre_tag = custom_tag("highlightPreTag");
    silt_query.highlight_post_tag = custom_tag("highlightPostTag");
    silt_query.get_ranking_info = false;
    silt_query.click_analytics = false;

    let mut facet_policy = policy.clone();
    facet_policy.allow_empty_query = true;

    let start = Instant::now();
    let resp = idx
        .search_with_policy_and_scratch(&silt_query, &facet_policy, scratch)
        .map_err(|err| search_error(&err))?;

    let pre_tag = silt_query
        .highlight_pre_tag
        .as_deref()
        .unwrap_or(DEFAULT_HIGHLIGHT_PRE_TAG);
    let post_tag = silt_query
        .highlight_post_tag
        .as_deref()
        .unwrap_or(DEFAULT_HIGHLIGHT_POST_TAG);
    let for_widget = widget_escapes_html(params);
    let mut facet_hits = Vec::new();
    if let Some(buckets) = resp.facets.get(facet_name) {
        for bucket in buckets {
            let value_str = bucket
                .label
                .clone()
                .unwrap_or_else(|| bucket.value.to_string());
            let mut highlighted =
                highlight_facet_label(&value_str, &facet_query, pre_tag, post_tag);
            if for_widget {
                highlighted = to_widget_text(&highlighted);
            }
            facet_hits.push(json!({
                "value": value_str,
                "highlighted": highlighted,
                "count": bucket.count,
            }));
            if facet_hits.len() >= max_facet_hits {
                break;
            }
        }
    }

    let elapsed_ms = u64::try_from(start.elapsed().as_millis()).unwrap_or(u64::MAX);
    Ok(json!({
        "facetHits": facet_hits,
        "exhaustiveFacetsCount": true,
        "processingTimeMS": elapsed_ms,
    }))
}

/// A search that is ready to run, and how `InstantSearch` asked for its page.
struct AlgoliaSearch {
    index: Arc<Index>,
    query: Query,
    page: usize,
    hits_per_page: usize,
    uses_offset_and_length: bool,
}

fn execute_single_algolia_request(
    request: Value,
    registry: &ServeRegistry,
    policy: &silt_engine::SearchPolicy,
    log: &RequestLog<'_>,
    scratch: &mut SearchScratch,
) -> Result<AlgoliaBatchItem, RequestError> {
    let field = |name| request.get(name).and_then(Value::as_str);
    let raw_index_name = field("indexName")
        .ok_or_else(|| (400, "Bad Request", "request missing `indexName`".to_owned()))?
        .to_owned();
    let raw_params_str = field("params").unwrap_or("").to_owned();
    let is_facet_request = field("type").is_some_and(|t| t.eq_ignore_ascii_case("facet"));

    let params = extract_merged_params(request);
    if is_facet_request {
        let facet_name = get_str_param(&params, "facet")
            .or_else(|| get_str_param(&params, "facetName"))
            .unwrap_or_default();
        return execute_algolia_facet_request(
            &raw_index_name,
            &facet_name,
            &params,
            registry,
            policy,
            scratch,
        )
        .map(AlgoliaBatchItem::Facet);
    }

    // `InstantSearch` switches `analytics` off in the additional searches for the counts of a facet, so
    // that only what the user searched for is logged.
    let user_token = get_str_param(&params, "userToken");
    let log = log.for_search(
        get_bool_param(&params, "analytics").unwrap_or(true),
        user_token.as_deref(),
        parse_string_list_param(params.get("analyticsTags")).unwrap_or_default(),
    );
    let (alias, replica_sort) = resolve_index_name_and_sort(&raw_index_name, registry);
    let search = prepare_algolia_search(&alias, replica_sort, &params, registry, policy)
        .inspect_err(|err| log.failure(&alias, None, err))?;
    let query = &search.query;

    let start = Instant::now();
    let search_resp = search
        .index
        .search_with_policy_and_scratch(query, policy, scratch)
        .map_err(|err| search_error(&err))
        .inspect_err(|err| log.failure(&alias, Some(query), err))?;
    let elapsed = start.elapsed();
    log.success(&alias, query, &search_resp, elapsed);

    let explicit_sort_facets = params.contains_key("sortFacetValuesBy");
    let algolia_resp = format_algolia_response(
        &raw_index_name,
        &query.q,
        &raw_params_str,
        search.page,
        search.hits_per_page,
        search
            .uses_offset_and_length
            .then_some((query.offset, query.limit)),
        policy,
        u64::try_from(elapsed.as_millis()).unwrap_or(u64::MAX),
        &search.index,
        explicit_sort_facets.then_some(query.sort_facet_values_by),
        widget_escapes_html(&params),
        search_resp,
    );

    Ok(AlgoliaBatchItem::Search(Box::new(algolia_resp)))
}

fn prepare_algolia_search(
    alias: &str,
    replica_sort: Option<SortSpec>,
    params: &Map<String, Value>,
    registry: &ServeRegistry,
    policy: &silt_engine::SearchPolicy,
) -> Result<AlgoliaSearch, RequestError> {
    let idx = registry.get(alias).map_err(|msg| (404, "Not Found", msg))?;

    let page = get_usize_param(params, "page").unwrap_or(0);
    let mut silt_query = build_silt_query(params, &idx, policy, replica_sort)
        .map_err(|msg| (400, "Bad Request", msg))?;
    let requested_hpp = get_usize_param(params, "hitsPerPage");
    let hits_per_page = requested_hpp.unwrap_or(silt_query.limit);
    let explicit_offset = get_usize_param(params, "offset");
    let explicit_length = get_usize_param(params, "length");
    let use_offset_length = explicit_offset.is_some() || explicit_length.is_some();
    if explicit_offset.is_some_and(|offset| offset > 0)
        && explicit_length.or(requested_hpp).is_none()
    {
        idx.check_offset_without_limit(policy)
            .map_err(|err| search_error(&err))?;
    }

    let (query_offset, query_limit, effective_hpp, reported_page) = if use_offset_length {
        let off = explicit_offset.unwrap_or(0);
        let len = explicit_length.unwrap_or(hits_per_page);
        let derived_page = off.checked_div(len).unwrap_or(0);
        (off, len, len, derived_page)
    } else {
        let off = page.saturating_mul(hits_per_page);
        // Clamp only the final partial page inside `max_total_window` so `nbPages` links never
        // 400; out-of-window offsets (`off >= max_total_window`) are still rejected by policy.
        let lim = if hits_per_page > 0
            && off < policy.max_total_window
            && off.saturating_add(hits_per_page) > policy.max_total_window
        {
            policy.max_total_window.saturating_sub(off)
        } else {
            hits_per_page
        };
        (off, lim, hits_per_page, page)
    };

    silt_query.offset = query_offset;
    silt_query.limit = query_limit;
    // `nbPages` counts pages up to `max_total_window`, so the pool has to fill them all. Its size must
    // not depend on the page: boosts re-rank the pool, and pages cut from pools of different sizes
    // would repeat some records and skip others.
    silt_query.candidate_limit = silt_query
        .candidate_limit
        .max(policy.max_total_window)
        .min(policy.max_candidate_limit);
    silt_query.facet_limit = silt_query.facet_limit.min(policy.max_facet_limit);
    if query_limit == 0 {
        return_no_attributes(&mut silt_query);
    }
    if !policy.allow_custom_highlight_tags {
        silt_query.highlight_pre_tag = None;
        silt_query.highlight_post_tag = None;
    }

    Ok(AlgoliaSearch {
        index: idx,
        query: silt_query,
        page: reported_page,
        hits_per_page: effective_hpp,
        uses_offset_and_length: use_offset_length,
    })
}

/// Resolves an `InstantSearch` `indexName` into `(alias, optional SortSpec)`.
///
/// Supports virtual replica syntax `<alias>:<field>:asc` / `<alias>:<field>:desc` (e.g.
/// `"places:population:desc"`) when `index_name` is not registered verbatim as an alias.
#[expect(
    clippy::redundant_pub_crate,
    reason = "pub(crate) satisfies rustc unreachable_pub inside private binary module"
)]
pub(crate) fn resolve_index_name_and_sort(
    index_name: &str,
    registry: &ServeRegistry,
) -> (String, Option<SortSpec>) {
    if registry.get(index_name).is_ok() {
        return (index_name.to_owned(), None);
    }
    if let Some((prefix, dir)) = index_name.rsplit_once(':')
        && (dir.eq_ignore_ascii_case("asc") || dir.eq_ignore_ascii_case("desc"))
        && let Some((alias, field)) = prefix.rsplit_once(':')
        && let Ok(spec) = SortSpec::parse(&format!("{field}:{dir}"))
    {
        return (alias.to_owned(), Some(spec));
    }
    (index_name.to_owned(), None)
}

/// Returns the parameters of `request`. They are its own properties (`InstantSearch` v5 and direct JSON
/// callers) and those in `params`, which is a JSON object or a URL-encoded string and wins.
fn extract_merged_params(request: Value) -> Map<String, Value> {
    let Value::Object(mut merged) = request else {
        return Map::new();
    };
    merged.remove("indexName");
    match merged.remove("params") {
        Some(Value::String(encoded)) => merged.extend(parse_urlencoded_algolia_params(&encoded)),
        Some(Value::Object(params)) => merged.extend(params),
        _ => {}
    }
    merged
}

fn parse_urlencoded_algolia_params(qs: &str) -> Map<String, Value> {
    let mut out = Map::new();
    if qs.is_empty() {
        return out;
    }
    for pair in qs.split('&') {
        if pair.is_empty() {
            continue;
        }
        let (raw_k, raw_v) = pair.split_once('=').unwrap_or((pair, ""));
        let key = percent_decode(raw_k);
        let val = percent_decode(raw_v);
        if key.is_empty() {
            continue;
        }
        // 引用符はフレーズ検索の構文で、true なども検索文字列になり得る。
        let parsed = if matches!(key.as_str(), "query" | "facetQuery" | "filters") {
            Value::String(val)
        } else if val.starts_with('[')
            || val.starts_with('{')
            || (val.len() >= 2 && val.starts_with('"') && val.ends_with('"'))
        {
            serde_json::from_str::<Value>(&val).unwrap_or(Value::String(val))
        } else if val == "true" {
            Value::Bool(true)
        } else if val == "false" {
            Value::Bool(false)
        } else {
            Value::String(val)
        };
        out.insert(key, parsed);
    }
    out
}

fn build_silt_query(
    params: &Map<String, Value>,
    idx: &Index,
    policy: &silt_engine::SearchPolicy,
    replica_sort: Option<SortSpec>,
) -> Result<Query, String> {
    let mut query = idx.default_query_with_policy(policy);
    if let Some(q) = get_str_param(params, "query") {
        query.q = q;
    }

    let defaults = idx.search_defaults();
    let fast_fields = idx.fast_field_names();
    let facet_names: BTreeSet<&str> = idx.facet_fields().iter().map(|f| f.name.as_str()).collect();
    let fast_names: BTreeSet<&str> = fast_fields.iter().map(String::as_str).collect();
    let string_facets: BTreeSet<&str> = idx.string_facet_names().collect();

    let requested_facets = parse_requested_facets(params);
    if requested_facets.iter().any(|f| f == "*") {
        let public_names = |names: &BTreeSet<&str>| {
            let public = names.iter().filter(|name| policy.allows_attribute(name));
            public.map(|&name| name.to_owned()).collect()
        };
        query.facets = public_names(&facet_names);
        query.facet_stats = public_names(&fast_names);
    } else {
        // Unknown names are skipped, but not if the policy refuses them: the difference between the two
        // would tell which hidden attributes the index has.
        query.facets = requested_facets
            .iter()
            .filter(|f| facet_names.contains(f.as_str()) || !policy.allows_attribute(f))
            .cloned()
            .collect();
        query.facet_stats = requested_facets
            .into_iter()
            .filter(|f| fast_names.contains(f.as_str()))
            .collect();
    }

    if let Some(max_values) = get_usize_param(params, "maxValuesPerFacet") {
        query.facet_limit = max_values;
    }
    if let Some(sort_facets_raw) = get_str_param(params, "sortFacetValuesBy") {
        query.sort_facet_values_by = parse_sort_facet_values_by(&sort_facets_raw)?;
    }
    if let Some(rating_val) = params.get("ratingFacets") {
        query.rating_facets = parse_rating_facets_param(rating_val)?;
    }

    if let Some(sort_spec) = replica_sort {
        query.sort.push(sort_spec);
    }

    let mut filter_expr_parts = Vec::new();
    if let Some(ff) = params.get("facetFilters")
        && let Some(expr) = parse_facet_filters_expr(ff, &string_facets)
    {
        filter_expr_parts.push(expr);
    }
    if let Some(tf) = params.get("tagFilters")
        && let Some(expr) = parse_tag_filters_expr(tf)
    {
        filter_expr_parts.push(expr);
    }
    if let Some(nf) = params.get("numericFilters")
        && let Some(expr) = parse_numeric_filters_expr(nf)?
    {
        filter_expr_parts.push(expr);
    }
    query.filter_expr = FilterExpr::and_all(filter_expr_parts);

    if let Some(raw_filters) = get_str_param(params, "filters")
        && !raw_filters.trim().is_empty()
    {
        query.filters = Some(raw_filters);
    }
    if let Some(opt_raw) = params.get("optionalFilters") {
        query.optional_filters = parse_optional_filters_groups(opt_raw, &string_facets)?;
    }
    if let Some(sum_or) = get_bool_param(params, "sumOrFiltersScores") {
        query.sum_or_filters_scores = sum_or;
    }
    if let Some(distinct_cfg) = parse_distinct_param(params.get("distinct")) {
        query.distinct = Some(distinct_cfg);
    }
    if let Some(attr_distinct) = get_str_param(params, "attributeForDistinct")
        && !attr_distinct.trim().is_empty()
    {
        query.attribute_for_distinct = Some(attr_distinct);
    }

    // InstantSearch expects hits to have all words, unless the index has another default.
    query.match_all_terms = defaults.match_all_terms.unwrap_or(true);
    apply_matching_control_params(params, &mut query)?;
    let stored_fields = idx.stored_fields();
    if stored_fields.iter().any(|name| policy.returns_field(name)) {
        apply_stored_and_highlight_params(params, defaults, &mut query);
    } else {
        return_no_attributes(&mut query);
    }

    // The search validates the query, after `policy` has limited how long `filters` may be.
    Ok(query)
}

fn apply_matching_control_params(
    params: &Map<String, Value>,
    query: &mut Query,
) -> Result<(), String> {
    if let Some(restricted) = parse_string_list_param(params.get("restrictSearchableAttributes")) {
        query.restrict_searchable_attributes = Some(restricted);
    }
    if let Some(val) = params.get("typoTolerance") {
        query.typo_tolerance = parse_typo_tolerance_param(val)?;
    }
    if let Some(min_1) = get_usize_param(params, "minWordSizefor1Typo") {
        query.min_word_size_for_1_typo = Some(min_1);
    }
    if let Some(min_2) = get_usize_param(params, "minWordSizefor2Typos") {
        query.min_word_size_for_2_typos = Some(min_2);
    }
    if let Some(disabled_attrs) =
        parse_string_list_param(params.get("disableTypoToleranceOnAttributes"))
    {
        query.disable_typo_tolerance_on_attributes = disabled_attrs;
    }
    if let Some(qt_raw) = get_str_param(params, "queryType") {
        query.query_type = parse_query_type_param(&qt_raw)?;
    }
    if let Some(rw_raw) = get_str_param(params, "removeWordsIfNoResults") {
        query.remove_words_if_no_results = Some(parse_remove_words_param(&rw_raw)?);
    }
    if let Some(opt_words) = parse_string_list_param(params.get("optionalWords")) {
        query.optional_words = opt_words;
    }
    if let Some(enable_syns) = get_bool_param(params, "enableSynonyms") {
        query.enable_synonyms = enable_syns;
    }
    if let Some(enable_rules) = get_bool_param(params, "enableRules") {
        query.enable_rules = enable_rules;
    }
    if let Some(contexts) = parse_string_list_param(params.get("ruleContexts")) {
        query.rule_contexts = contexts;
    }
    if let Some(get_ri) = get_bool_param(params, "getRankingInfo") {
        query.get_ranking_info = get_ri;
    }
    if let Some(click_analytics) = get_bool_param(params, "clickAnalytics") {
        query.click_analytics = click_analytics;
    }
    if let Some(advanced_syntax) = get_bool_param(params, "advancedSyntax") {
        query.advanced_syntax = advanced_syntax;
    }
    if let Some(val) = params.get("relevancyStrictness") {
        query.relevancy_strictness = match val {
            Value::Null => query.relevancy_strictness,
            Value::String(s) if s.trim().is_empty() => query.relevancy_strictness,
            Value::Number(n) => {
                let v = n
                    .as_u64()
                    .and_then(|u| u32::try_from(u).ok())
                    .ok_or_else(|| {
                        "relevancyStrictness must be an integer in 0..=100".to_owned()
                    })?;
                Some(v)
            }
            Value::String(s) => {
                let v = s
                    .trim()
                    .parse::<u32>()
                    .map_err(|_| format!("invalid relevancyStrictness `{s}` (expected 0..=100)"))?;
                Some(v)
            }
            _ => {
                return Err("relevancyStrictness must be an integer in 0..=100".to_owned());
            }
        };
    }
    if let Some(val) = params.get("removeStopWords")
        && !val.is_null()
    {
        query.remove_stop_words = parse_language_option_param(val)?;
    }
    if let Some(val) = params.get("ignorePlurals")
        && !val.is_null()
    {
        query.ignore_plurals = parse_language_option_param(val)?;
    }
    if let Some(langs) = parse_string_list_param(params.get("queryLanguages")) {
        query.query_languages = langs;
    }
    apply_geo_params(params, query)?;
    Ok(())
}

/// Converts a part of a request without a copy of it, which could take as much memory as the request.
fn parse_param<'a, T: Deserialize<'a>>(val: &'a Value) -> Result<T, String> {
    T::deserialize(val).map_err(|e| e.to_string())
}

fn parse_language_option_param(val: &Value) -> Result<LanguageOption, String> {
    parse_param(val).map_err(|e| format!("invalid language option: {e}"))
}

fn apply_geo_params(params: &Map<String, Value>, query: &mut Query) -> Result<(), String> {
    if let Some(val) = params.get("aroundLatLng") {
        let parsed: Option<GeoPoint> = match val {
            Value::String(s) if s.trim().is_empty() => None,
            Value::Null => None,
            other => Some(parse_param(other)?),
        };
        query.around_lat_lng = parsed;
    }
    if let Some(val) = params.get("aroundRadius") {
        let parsed: Option<AroundRadius> = match val {
            Value::String(s) if s.trim().is_empty() => None,
            Value::Null => None,
            other => Some(parse_param(other)?),
        };
        query.around_radius = parsed;
    }
    if let Some(val) = params.get("aroundPrecision") {
        let parsed: Option<AroundPrecision> = match val {
            Value::String(s) if s.trim().is_empty() => None,
            Value::Null => None,
            other => Some(parse_param(other)?),
        };
        query.around_precision = parsed;
    }
    if let Some(val) = params.get("minimumAroundRadius") {
        query.minimum_around_radius = match val {
            Value::Number(n) => n.as_u64(),
            Value::String(s) if !s.trim().is_empty() => Some(
                s.trim()
                    .parse::<u64>()
                    .map_err(|_| format!("invalid minimumAroundRadius `{s}`"))?,
            ),
            Value::Null | Value::String(_) => None,
            _ => return Err("minimumAroundRadius must be a non-negative integer".to_owned()),
        };
    }
    if let Some(val) = params.get("insideBoundingBox")
        && !val.is_null()
    {
        query.inside_bounding_box =
            parse_inside_bounding_box_value(val).map_err(|e| e.to_string())?;
    }
    if let Some(val) = params.get("insidePolygon")
        && !val.is_null()
    {
        query.inside_polygon = parse_inside_polygon_value(val).map_err(|e| e.to_string())?;
    }
    Ok(())
}

fn parse_typo_tolerance_param(val: &Value) -> Result<TypoToleranceMode, String> {
    match val {
        Value::Bool(true) => Ok(TypoToleranceMode::True),
        Value::Bool(false) => Ok(TypoToleranceMode::False),
        Value::String(s) => match s.trim().to_ascii_lowercase().as_str() {
            "true" => Ok(TypoToleranceMode::True),
            "false" => Ok(TypoToleranceMode::False),
            "min" => Ok(TypoToleranceMode::Min),
            "strict" => Ok(TypoToleranceMode::Strict),
            other => Err(format!(
                "invalid typoTolerance `{other}` (expected true, false, \"min\", or \"strict\")"
            )),
        },
        _ => Err("typoTolerance must be a boolean or \"min\" / \"strict\"".to_owned()),
    }
}

fn parse_query_type_param(raw: &str) -> Result<QueryType, String> {
    match raw.trim().to_ascii_lowercase().as_str() {
        "prefixlast" | "prefix_last" => Ok(QueryType::PrefixLast),
        "prefixall" | "prefix_all" => Ok(QueryType::PrefixAll),
        "prefixnone" | "prefix_none" => Ok(QueryType::PrefixNone),
        other => Err(format!(
            "invalid queryType `{other}` (expected \"prefixLast\", \"prefixAll\", or \"prefixNone\")"
        )),
    }
}

fn parse_remove_words_param(raw: &str) -> Result<RemoveWordsIfNoResults, String> {
    match raw.trim().to_ascii_lowercase().as_str() {
        "none" => Ok(RemoveWordsIfNoResults::None),
        "lastwords" | "last_words" => Ok(RemoveWordsIfNoResults::LastWords),
        "firstwords" | "first_words" => Ok(RemoveWordsIfNoResults::FirstWords),
        "alloptional" | "all_optional" => Ok(RemoveWordsIfNoResults::AllOptional),
        other => Err(format!(
            "invalid removeWordsIfNoResults `{other}` (expected \"none\", \"lastWords\", \"firstWords\", or \"allOptional\")"
        )),
    }
}

/// Sets what hits contain: what the request asks for, or else the index, or else all stored attributes
/// with highlights.
fn apply_stored_and_highlight_params(
    params: &Map<String, Value>,
    defaults: &SearchDefaults,
    query: &mut Query,
) {
    let wants_none = |key| matches!(params.get(key), Some(Value::Array(names)) if names.is_empty());
    let wanted = |key| parse_string_list_param(params.get(key)).filter(|names| !names.is_empty());

    if wants_none("attributesToRetrieve") {
        query.attributes_to_retrieve = None;
    } else if let Some(names) = wanted("attributesToRetrieve") {
        query.attributes_to_retrieve = Some(names);
    } else if defaults.attributes_to_retrieve.is_none() {
        query.attributes_to_retrieve = Some(vec!["*".to_owned()]);
    }
    let returned = query.attributes_to_retrieve.as_ref();
    let returns_nothing = returned.is_none_or(Vec::is_empty);

    if wants_none("attributesToHighlight") {
        query.highlight = false;
        query.attributes_to_highlight = None;
    } else if let Some(names) = wanted("attributesToHighlight") {
        query.highlight = true;
        query.attributes_to_highlight = Some(names);
    } else if defaults.highlight.is_none() {
        query.highlight = !returns_nothing;
    }

    if wants_none("attributesToSnippet") {
        query.attributes_to_snippet = None;
    } else if let Some(names) = wanted("attributesToSnippet") {
        query.attributes_to_snippet = Some(names);
    }
    if query.attributes_to_snippet.is_some() {
        query.snippet_ellipsis_text = get_str_param(params, "snippetEllipsisText");
    }
    if query.highlight || query.attributes_to_snippet.is_some() {
        query.highlight_pre_tag = get_str_param(params, "highlightPreTag");
        query.highlight_post_tag = get_str_param(params, "highlightPostTag");
    }
}

/// Undoes [`apply_stored_and_highlight_params`], and what the index returns by default.
fn return_no_attributes(query: &mut Query) {
    query.attributes_to_retrieve = None;
    query.attributes_to_highlight = None;
    query.attributes_to_snippet = None;
    query.snippet_ellipsis_text = None;
    query.highlight = false;
    query.highlight_pre_tag = None;
    query.highlight_post_tag = None;
}

fn parse_requested_facets(params: &Map<String, Value>) -> Vec<String> {
    match params.get("facets") {
        Some(Value::String(s)) => {
            if s.trim().is_empty() {
                Vec::new()
            } else {
                s.split(',')
                    .map(|p| p.trim().to_owned())
                    .filter(|p| !p.is_empty())
                    .collect()
            }
        }
        Some(Value::Array(arr)) => arr
            .iter()
            .filter_map(Value::as_str)
            .map(str::to_owned)
            .collect(),
        _ => Vec::new(),
    }
}

fn parse_string_list_param(val: Option<&Value>) -> Option<Vec<String>> {
    match val {
        Some(Value::Array(arr)) => Some(
            arr.iter()
                .filter_map(Value::as_str)
                .map(str::to_owned)
                .collect(),
        ),
        Some(Value::String(s)) if !s.trim().is_empty() => Some(
            s.split(',')
                .map(|p| p.trim().to_owned())
                .filter(|p| !p.is_empty())
                .collect(),
        ),
        _ => None,
    }
}

fn build_facet_filter_atom_expr(raw: &str, string_facets: &BTreeSet<&str>) -> Option<FilterExpr> {
    let (negated, field, val) = parse_facet_filter_atom(raw)?;
    let value = if string_facets.contains(field.as_str()) {
        FilterValue::Str(val)
    } else if let Ok(int_val) = val.parse::<i64>() {
        FilterValue::Int(int_val)
    } else {
        FilterValue::Str(val)
    };
    let expr = FilterExpr::Facet { field, value };
    Some(if negated { expr.negate() } else { expr })
}

/// Parses Algolia `facetFilters` preserving nested array semantics:
/// outer array = `AND`, inner array = `OR`, leading `-` = `NOT`.
fn parse_facet_filters_expr(raw: &Value, string_facets: &BTreeSet<&str>) -> Option<FilterExpr> {
    match raw {
        Value::String(s) => build_facet_filter_atom_expr(s, string_facets),
        Value::Array(outer) => {
            let mut and_terms = Vec::new();
            for item in outer {
                match item {
                    Value::String(s) => {
                        if let Some(expr) = build_facet_filter_atom_expr(s, string_facets) {
                            and_terms.push(expr);
                        }
                    }
                    Value::Array(inner) => {
                        let mut or_terms = Vec::new();
                        for sub in inner {
                            if let Some(s) = sub.as_str()
                                && let Some(expr) = build_facet_filter_atom_expr(s, string_facets)
                            {
                                or_terms.push(expr);
                            }
                        }
                        if let Some(or_expr) = FilterExpr::or_all(or_terms) {
                            and_terms.push(or_expr);
                        }
                    }
                    _ => {}
                }
            }
            FilterExpr::and_all(and_terms)
        }
        _ => None,
    }
}

fn build_tag_atom_expr(raw: &str) -> Option<FilterExpr> {
    let (negated, tag) = parse_tag_filter_atom(raw)?;
    let expr = FilterExpr::Facet {
        field: "_tags".to_owned(),
        value: FilterValue::Str(tag),
    };
    Some(if negated { expr.negate() } else { expr })
}

/// Parses Algolia `tagFilters` (nested JSON arrays or comma/parenthesis string syntax such as
/// `"sale,(featured,new),-archived"`).
fn parse_tag_filters_expr(raw: &Value) -> Option<FilterExpr> {
    match raw {
        Value::String(s) => parse_tag_filters_string(s),
        Value::Array(outer) => {
            let mut and_terms = Vec::new();
            for item in outer {
                match item {
                    Value::String(s) => {
                        if let Some(expr) = build_tag_atom_expr(s) {
                            and_terms.push(expr);
                        }
                    }
                    Value::Array(inner) => {
                        let mut or_terms = Vec::new();
                        for sub in inner {
                            if let Some(s) = sub.as_str()
                                && let Some(expr) = build_tag_atom_expr(s)
                            {
                                or_terms.push(expr);
                            }
                        }
                        if let Some(or_expr) = FilterExpr::or_all(or_terms) {
                            and_terms.push(or_expr);
                        }
                    }
                    _ => {}
                }
            }
            FilterExpr::and_all(and_terms)
        }
        _ => None,
    }
}

fn parse_tag_filters_string(raw: &str) -> Option<FilterExpr> {
    let trimmed = raw.trim();
    if trimmed.is_empty() {
        return None;
    }
    let mut and_terms = Vec::new();
    let mut current = String::new();
    let mut in_parens = false;
    let mut or_terms = Vec::new();

    for ch in trimmed.chars() {
        match ch {
            '(' if !in_parens => {
                if !current.trim().is_empty()
                    && let Some(expr) = build_tag_atom_expr(&current)
                {
                    and_terms.push(expr);
                }
                current.clear();
                or_terms.clear();
                in_parens = true;
            }
            ')' if in_parens => {
                if !current.trim().is_empty()
                    && let Some(expr) = build_tag_atom_expr(&current)
                {
                    or_terms.push(expr);
                }
                current.clear();
                if let Some(or_expr) = FilterExpr::or_all(std::mem::take(&mut or_terms)) {
                    and_terms.push(or_expr);
                }
                in_parens = false;
            }
            ',' => {
                if !current.trim().is_empty()
                    && let Some(expr) = build_tag_atom_expr(&current)
                {
                    if in_parens {
                        or_terms.push(expr);
                    } else {
                        and_terms.push(expr);
                    }
                }
                current.clear();
            }
            _ => current.push(ch),
        }
    }

    if !current.trim().is_empty()
        && let Some(expr) = build_tag_atom_expr(&current)
    {
        if in_parens {
            or_terms.push(expr);
        } else {
            and_terms.push(expr);
        }
    }
    if let Some(or_expr) = FilterExpr::or_all(or_terms) {
        and_terms.push(or_expr);
    }
    FilterExpr::and_all(and_terms)
}

/// Parses Algolia `numericFilters` preserving nested array AND / OR semantics and `!=`.
fn parse_numeric_filters_expr(raw: &Value) -> Result<Option<FilterExpr>, String> {
    match raw {
        Value::String(s) => parse_numeric_filter_atom(s).map_err(|e| e.to_string()),
        Value::Array(outer) => {
            let mut and_terms = Vec::new();
            for item in outer {
                match item {
                    Value::String(s) => {
                        if let Some(expr) =
                            parse_numeric_filter_atom(s).map_err(|e| e.to_string())?
                        {
                            and_terms.push(expr);
                        }
                    }
                    Value::Array(inner) => {
                        let mut or_terms = Vec::new();
                        for sub in inner {
                            if let Some(s) = sub.as_str()
                                && let Some(expr) =
                                    parse_numeric_filter_atom(s).map_err(|e| e.to_string())?
                            {
                                or_terms.push(expr);
                            }
                        }
                        if let Some(or_expr) = FilterExpr::or_all(or_terms) {
                            and_terms.push(or_expr);
                        }
                    }
                    _ => {}
                }
            }
            Ok(FilterExpr::and_all(and_terms))
        }
        _ => Ok(None),
    }
}

fn normalize_optional_filter(
    mut opt: OptionalFilter,
    string_facets: &BTreeSet<&str>,
) -> OptionalFilter {
    if string_facets.contains(opt.field.as_str()) {
        opt.value = FilterValue::Str(opt.value.to_label());
    }
    opt
}

fn parse_optional_filters_groups(
    raw: &Value,
    string_facets: &BTreeSet<&str>,
) -> Result<Vec<OptionalFilterGroup>, String> {
    let mut groups = Vec::new();
    match raw {
        Value::String(s) => {
            if let Some(opt) = parse_optional_filter_atom(s).map_err(|e| e.to_string())? {
                groups.push(OptionalFilterGroup {
                    filters: vec![normalize_optional_filter(opt, string_facets)],
                });
            }
        }
        Value::Array(outer) => {
            for item in outer {
                match item {
                    Value::String(s) => {
                        if let Some(opt) =
                            parse_optional_filter_atom(s).map_err(|e| e.to_string())?
                        {
                            groups.push(OptionalFilterGroup {
                                filters: vec![normalize_optional_filter(opt, string_facets)],
                            });
                        }
                    }
                    Value::Array(inner) => {
                        let mut group_filters = Vec::new();
                        for sub in inner {
                            if let Some(s) = sub.as_str()
                                && let Some(opt) =
                                    parse_optional_filter_atom(s).map_err(|e| e.to_string())?
                            {
                                group_filters.push(normalize_optional_filter(opt, string_facets));
                            }
                        }
                        if !group_filters.is_empty() {
                            groups.push(OptionalFilterGroup {
                                filters: group_filters,
                            });
                        }
                    }
                    _ => {}
                }
            }
        }
        _ => {}
    }
    Ok(groups)
}

#[expect(
    clippy::too_many_arguments,
    reason = "Algolia response assembly collects request pagination, policy window, facets, renderingContent, and engine response"
)]
fn format_algolia_response(
    index_name: &str,
    query_text: &str,
    raw_params: &str,
    page: usize,
    hits_per_page: usize,
    offset_length: Option<(usize, usize)>,
    policy: &silt_engine::SearchPolicy,
    processing_ms: u64,
    idx: &Index,
    explicit_sort_facets: Option<FacetSortOrder>,
    for_widget: bool,
    resp: SearchResponse,
) -> AlgoliaSearchPayload {
    let hits: Vec<Value> = resp
        .hits
        .into_iter()
        .map(|hit| format_algolia_hit(hit, for_widget))
        .collect();

    let mut facets: BTreeMap<String, OrderedCountMap> = BTreeMap::new();
    for (facet_field, buckets) in &resp.facets {
        let pairs: Vec<(String, u64)> = buckets
            .iter()
            .map(|b| {
                let key = b.label.clone().unwrap_or_else(|| b.value.to_string());
                (key, b.count)
            })
            .collect();
        facets.insert(facet_field.clone(), OrderedCountMap(pairs));
    }

    let mut rating_facets_map: BTreeMap<String, OrderedCountMap> = BTreeMap::new();
    for (field, buckets) in &resp.rating_facets {
        let cumulative_pairs: Vec<(String, u64)> = buckets
            .iter()
            .map(|b| (b.value.to_string(), b.count))
            .collect();
        rating_facets_map.insert(field.clone(), OrderedCountMap(cumulative_pairs));

        // Populate non-cumulative per-star buckets in `facets[field]` when not already backed by
        // a Roaring facet so InstantSearch's `ratingMenu` sums exact `>= N` counts on Fast Fields.
        if !facets.contains_key(field) && !buckets.is_empty() {
            let per_star = cumulative_to_per_star_buckets(buckets);
            if !per_star.is_empty() {
                facets.insert(field.clone(), OrderedCountMap(per_star));
            }
        }
    }

    let mut facets_stats = Map::new();
    for (field, stats) in &resp.facets_stats {
        facets_stats.insert(
            field.clone(),
            json!({
                "min": stats.min,
                "max": stats.max,
                "avg": stats.avg,
                "sum": stats.sum,
            }),
        );
    }

    let max_window_u64 = u64::try_from(policy.max_total_window).unwrap_or(u64::MAX);
    let capped_hits = resp.total_hits.min(max_window_u64);
    let nb_pages = if hits_per_page == 0 || max_window_u64 == 0 {
        0_u64
    } else {
        let hpp_u64 = u64::try_from(hits_per_page).unwrap_or(u64::MAX).max(1);
        capped_hits.div_ceil(hpp_u64)
    };

    let rendering_content = build_algolia_rendering_content(
        resp.rendering_content.as_ref(),
        idx,
        policy,
        &facets,
        explicit_sort_facets,
    );

    // Ensure every field reported in `facets_stats` also has a key in `facets` (even `{}`) so
    // `algoliasearch-helper` attaches `stats` to `disjunctiveFacets` for `rangeInput` / `rangeSlider`.
    for field in facets_stats.keys() {
        facets
            .entry(field.clone())
            .or_insert_with(|| OrderedCountMap(Vec::new()));
    }

    let applied_rules = (!resp.applied_rules.is_empty()).then(|| {
        resp.applied_rules
            .iter()
            .map(|id| json!({ "objectID": id }))
            .collect()
    });

    AlgoliaSearchPayload {
        index: index_name.to_owned(),
        hits,
        nb_hits: resp.total_hits,
        page,
        nb_pages,
        hits_per_page,
        offset: offset_length.map(|(o, _)| o),
        length: offset_length.map(|(_, l)| l),
        processing_time_ms: processing_ms,
        exhaustive_nb_hits: true,
        exhaustive_facets_count: true,
        query: query_text.to_owned(),
        params: raw_params.to_owned(),
        facets,
        facets_stats: (!facets_stats.is_empty()).then_some(facets_stats),
        rating_facets: (!rating_facets_map.is_empty()).then_some(rating_facets_map),
        rendering_content,
        user_data: (!resp.user_data.is_empty()).then(|| resp.user_data.clone()),
        applied_rules,
        query_id: resp.query_id.clone(),
        applied_relevancy_strictness: resp.applied_relevancy_strictness,
    }
}

fn cumulative_to_per_star_buckets(cumulative: &[FacetBucket]) -> Vec<(String, u64)> {
    let by_star: BTreeMap<i64, u64> = cumulative.iter().map(|b| (b.value, b.count)).collect();
    let max_star = by_star.keys().next_back().copied().unwrap_or(0);
    let mut out = Vec::new();
    for star in (1..=max_star).rev() {
        let cur = by_star.get(&star).copied().unwrap_or(0);
        let above = by_star.get(&star.saturating_add(1)).copied().unwrap_or(0);
        let exact = cur.saturating_sub(above);
        if exact > 0 {
            out.push((star.to_string(), exact));
        }
    }
    out
}

fn build_algolia_rendering_content(
    base: Option<&RenderingContent>,
    idx: &Index,
    policy: &silt_engine::SearchPolicy,
    facets: &BTreeMap<String, OrderedCountMap>,
    explicit_sort_facets: Option<FacetSortOrder>,
) -> Option<RenderingContent> {
    let mut ordering = base
        .and_then(|rc| rc.facet_ordering.clone())
        .unwrap_or_default();

    let has_configured_order = ordering
        .facets
        .as_ref()
        .is_some_and(|f| !f.order.is_empty());
    if !has_configured_order {
        let names = idx.facet_fields().iter().map(|f| &f.name);
        let public = names.filter(|name| policy.allows_attribute(name));
        let order: Vec<String> = public.cloned().collect();
        ordering.facets = (!order.is_empty()).then_some(FacetOrderingFacets { order });
    }

    let default_sort = idx.search_defaults().sort_facet_values_by;
    if let Some(sort_order) = explicit_sort_facets.or(default_sort) {
        let sort_str = sort_order.as_str().to_owned();
        for facet_name in facets.keys() {
            let entry = ordering.values.entry(facet_name.clone()).or_default();
            // The index can have another order for a single facet, which only a request replaces.
            if explicit_sort_facets.is_some() || entry.sort_remaining_by.is_none() {
                entry.sort_remaining_by = Some(sort_str.clone());
            }
        }
    }

    let has_facets = ordering
        .facets
        .as_ref()
        .is_some_and(|f| !f.order.is_empty());
    let has_values = !ordering.values.is_empty();
    (has_facets || has_values).then_some(RenderingContent {
        facet_ordering: Some(ordering),
    })
}

fn parse_sort_facet_values_by(raw: &str) -> Result<FacetSortOrder, String> {
    match raw.trim().to_ascii_lowercase().as_str() {
        "count" => Ok(FacetSortOrder::Count),
        "alpha" => Ok(FacetSortOrder::Alpha),
        other => Err(format!(
            "invalid sortFacetValuesBy `{other}` (expected \"count\" or \"alpha\")"
        )),
    }
}

fn parse_rating_facets_param(val: &Value) -> Result<Vec<RatingFacetSpec>, String> {
    match val {
        Value::String(s) => Ok(s
            .split(',')
            .map(str::trim)
            .filter(|p| !p.is_empty())
            .map(RatingFacetSpec::new)
            .collect()),
        Value::Array(arr) => {
            let mut out = Vec::with_capacity(arr.len());
            for item in arr {
                match item {
                    Value::String(name) if !name.trim().is_empty() => {
                        out.push(RatingFacetSpec::new(name.trim()));
                    }
                    Value::Object(obj) => {
                        let field = obj
                            .get("field")
                            .or_else(|| obj.get("attribute"))
                            .and_then(Value::as_str)
                            .map(str::trim)
                            .filter(|s| !s.is_empty())
                            .ok_or_else(|| {
                                "ratingFacets object requires non-empty `field`".to_owned()
                            })?;
                        let max = obj
                            .get("max")
                            .and_then(Value::as_u64)
                            .and_then(|u| u32::try_from(u).ok())
                            .unwrap_or(silt_engine::DEFAULT_RATING_FACET_MAX);
                        out.push(RatingFacetSpec::with_max(field, max));
                    }
                    _ => {}
                }
            }
            Ok(out)
        }
        _ => Ok(Vec::new()),
    }
}

/// Returns whether the request has the tags of `InstantSearch` widgets that escape highlighted text
/// themselves (`escapeHTML`, which is on by default). They would show `&` as `&amp;` if it came escaped.
fn widget_escapes_html(params: &Map<String, Value>) -> bool {
    let has_tag = |key, tag| params.get(key).and_then(Value::as_str) == Some(tag);
    has_tag("highlightPreTag", WIDGET_PRE_TAG) && has_tag("highlightPostTag", WIDGET_POST_TAG)
}

/// Turns escaped text with highlights into what these widgets expect: plain text with their tags.
fn to_widget_text(text: &str) -> String {
    // A policy can keep the tags of requests from the engine, which then uses its default. Escaped text
    // has no `<`, so the default tags cannot be part of it.
    text.replace(DEFAULT_HIGHLIGHT_PRE_TAG, WIDGET_PRE_TAG)
        .replace(DEFAULT_HIGHLIGHT_POST_TAG, WIDGET_POST_TAG)
        .replace("&lt;", "<")
        .replace("&gt;", ">")
        .replace("&quot;", "\"")
        .replace("&#39;", "'")
        // Comes last. Otherwise the text `&lt;`, escaped as `&amp;lt;`, would become `<`.
        .replace("&amp;", "&")
}

/// Applies [`to_widget_text`] to the values in a tree of `_highlightResult` or `_snippetResult`.
fn convert_for_widget(node: &mut Value) {
    match node {
        Value::Array(nodes) => nodes.iter_mut().for_each(convert_for_widget),
        // A stored object can have an attribute `value`, too, but that one is not a string here.
        Value::Object(fields) => match fields.get_mut("value") {
            Some(Value::String(text)) => *text = to_widget_text(text),
            _ => fields.values_mut().for_each(convert_for_widget),
        },
        _ => {}
    }
}

fn format_algolia_hit(hit: SearchHit, for_widget: bool) -> Value {
    let mut obj = Map::new();
    if let Some(fields) = hit.fields {
        obj.extend(fields);
    }
    obj.insert(
        "objectID".to_owned(),
        Value::String(hit.external_id.to_string()),
    );
    obj.insert("id".to_owned(), Value::from(hit.external_id));

    obj.insert("_score".to_owned(), json!(hit.score));
    obj.insert("_pinned".to_owned(), Value::Bool(hit.pinned));
    if let Some(hl_map) = &hit.highlight_result
        && !hl_map.is_empty()
        && let Ok(mut hl_val) = serde_json::to_value(hl_map)
    {
        if for_widget {
            convert_for_widget(&mut hl_val);
        }
        obj.insert("_highlightResult".to_owned(), hl_val);
    }
    if let Some(snip_map) = &hit.snippet_result
        && !snip_map.is_empty()
        && let Ok(mut snip_val) = serde_json::to_value(snip_map)
    {
        if for_widget {
            convert_for_widget(&mut snip_val);
        }
        obj.insert("_snippetResult".to_owned(), snip_val);
    }
    if let Some(ranking_info) = &hit.ranking_info
        && let Ok(ri_val) = serde_json::to_value(ranking_info)
    {
        obj.insert("_rankingInfo".to_owned(), ri_val);
    }

    Value::Object(obj)
}

fn highlight_facet_label(label: &str, query: &str, pre_tag: &str, post_tag: &str) -> String {
    let trimmed = query.trim();
    if trimmed.is_empty() {
        return escape_html(label);
    }
    let terms = [trimmed.to_owned()];
    highlight_text_escaped(label, &terms, pre_tag, post_tag)
}

fn get_str_param(params: &Map<String, Value>, key: &str) -> Option<String> {
    params.get(key).and_then(|v| match v {
        Value::String(s) => Some(s.clone()),
        Value::Number(n) => Some(n.to_string()),
        _ => None,
    })
}

fn get_usize_param(params: &Map<String, Value>, key: &str) -> Option<usize> {
    params.get(key).and_then(|v| match v {
        Value::Number(n) => n.as_u64().and_then(|u| usize::try_from(u).ok()),
        Value::String(s) => s.trim().parse::<usize>().ok(),
        _ => None,
    })
}

fn get_bool_param(params: &Map<String, Value>, key: &str) -> Option<bool> {
    params.get(key).and_then(|v| match v {
        Value::Bool(b) => Some(*b),
        Value::String(s) => match s.trim().to_ascii_lowercase().as_str() {
            "true" | "1" => Some(true),
            "false" | "0" => Some(false),
            _ => None,
        },
        _ => None,
    })
}

fn parse_distinct_param(val: Option<&Value>) -> Option<DistinctConfig> {
    match val? {
        Value::Bool(flag) => Some(DistinctConfig::count(usize::from(*flag))),
        Value::Number(n) => n
            .as_u64()
            .and_then(|u| usize::try_from(u).ok())
            .map(DistinctConfig::count),
        Value::String(s) => {
            let trimmed = s.trim();
            if trimmed.eq_ignore_ascii_case("true") {
                Some(DistinctConfig::count(1))
            } else if trimmed.eq_ignore_ascii_case("false") {
                Some(DistinctConfig::count(0))
            } else {
                trimmed.parse::<usize>().ok().map(DistinctConfig::count)
            }
        }
        Value::Object(obj) => {
            let field = obj
                .get("field")
                .or_else(|| obj.get("attribute"))
                .and_then(Value::as_str)
                .map(str::to_owned);
            let max_per_group = obj
                .get("max_per_group")
                .or_else(|| obj.get("max"))
                .and_then(Value::as_u64)
                .and_then(|u| usize::try_from(u).ok())
                .unwrap_or(1);
            Some(DistinctConfig {
                field,
                max_per_group,
            })
        }
        _ => None,
    }
}

#[cfg(test)]
mod tests {
    use serde_json::json;
    use silt_engine::{escape_html, unescape_algolia_value};

    use super::{extract_merged_params, format_algolia_hit, highlight_facet_label, to_widget_text};

    #[test]
    fn stored_fields_cannot_replace_the_hit_identity() -> serde_json::Result<()> {
        let hit = serde_json::from_value(json!({
            "external_id": 101, "doc_id": 0, "score": 1.0, "pinned": false,
            "fields": {"objectID": "shared", "id": 42, "name": "富士山"}
        }))?;
        let hit = format_algolia_hit(hit, false);
        assert_eq!(hit.get("objectID"), Some(&json!("101")));
        assert_eq!(hit.get("id"), Some(&json!(101)));
        assert_eq!(hit.get("name"), Some(&json!("富士山")));
        Ok(())
    }

    #[test]
    fn widgets_get_the_text_before_escaping() {
        for text in [
            "Cafe & Bar",
            "<em>\"it's\"</em>",
            "&lt;em&gt; &amp;amp; &#39;",
            "",
        ] {
            assert_eq!(to_widget_text(&escape_html(text)), text);
        }
        assert_eq!(
            to_widget_text("<em>Cafe</em> &amp; &lt;em&gt;"),
            "__ais-highlight__Cafe__/ais-highlight__ & <em>"
        );
    }

    #[test]
    fn widgets_get_plain_text_on_every_level() -> serde_json::Result<()> {
        let highlights = |and: &str| {
            let leaf = json!({
                "value": format!("Q{and}A"), "matchLevel": "none", "matchedWords": []
            });
            json!({"title": leaf, "tags": [leaf], "price": {"value": leaf}})
        };
        let snippets = |and: &str| {
            let leaf = json!({"value": format!("Q{and}A"), "matchLevel": "none"});
            json!({"title": leaf, "tags": [leaf], "price": {"value": leaf}})
        };
        for (for_widget, and) in [(false, "&amp;"), (true, "&")] {
            let hit = serde_json::from_value(json!({
                "external_id": 1, "doc_id": 0, "score": 1.0, "pinned": false,
                "highlight_result": highlights("&amp;"), "snippet_result": snippets("&amp;")
            }))?;
            let hit = format_algolia_hit(hit, for_widget);
            assert_eq!(hit.get("_highlightResult"), Some(&highlights(and)));
            assert_eq!(hit.get("_snippetResult"), Some(&snippets(and)));
        }
        Ok(())
    }

    #[test]
    fn encoded_search_text_matches_json_params() {
        let encoded = extract_merged_params(json!({
            "params": "query=%22cable%20USB-C%22&facetQuery=true&filters=false&advancedSyntax=true&facets=%5B%22brand%22%5D"
        }));
        let typed = extract_merged_params(json!({
            "params": {
                "query": "\"cable USB-C\"", "facetQuery": "true", "filters": "false",
                "advancedSyntax": true, "facets": ["brand"]
            }
        }));
        assert_eq!(encoded, typed);
        for text in ["true", "false", "[1]", "{}"] {
            let params = extract_merged_params(json!({"params": format!("query={text}")}));
            assert_eq!(params.get("query"), Some(&json!(text)));
        }
    }

    #[test]
    fn highlights_facet_labels_with_kana_and_width_folding() {
        assert_eq!(
            highlight_facet_label("ホッカイドウ", "ほっかい", "<em>", "</em>"),
            "<em>ホッカイ</em>ドウ"
        );
        assert_eq!(
            highlight_facet_label("ﾏｸﾞｶｯﾌﾟ", "まぐ", "<em>", "</em>"),
            "<em>ﾏｸﾞ</em>ｶｯﾌﾟ"
        );
        assert_eq!(
            highlight_facet_label("福岡市城南区", "福岡市", "<em>", "</em>"),
            "<em>福岡市</em>城南区"
        );
    }

    #[test]
    fn unescapes_algolia_leading_hyphen_facet_values() {
        assert_eq!(unescape_algolia_value("\\-Special"), "-Special");
        assert_eq!(unescape_algolia_value("Normal"), "Normal");
    }
}
