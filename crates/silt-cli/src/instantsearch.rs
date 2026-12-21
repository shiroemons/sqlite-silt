#![forbid(unsafe_code)]
//! Algolia `InstantSearch` wire-protocol adapter for `silt serve`.
//!
//! Supports:
//! - `POST /1/indexes/*/queries` (multi-search batches, disjunctive faceting, virtual replica
//!   sort suffix `<alias>:<field>:asc|desc`, URL-encoded `params` strings and JSON params objects)
//! - `POST /1/indexes/:indexName/facets/:facetName/query` (`searchForFacetValues`)

use std::collections::{BTreeMap, BTreeSet};
use std::time::Instant;

use serde_json::{Map, Value, json};
use silt_engine::text::normalize_text;
use silt_engine::{
    FilterPredicate, Index, IndexInfo, NumericRange, Query, SearchHit, SearchResponse,
    SearchScratch, SortSpec, highlight_text,
};

use crate::serve::{HttpResponse, ServeRegistry, percent_decode};

const DEFAULT_HITS_PER_PAGE: usize = 20;
const DEFAULT_MAX_VALUES_PER_FACET: usize = 20;
const MAX_ALGOLIA_BATCH_REQUESTS: usize = 32;

/// Handles `POST /1/indexes/*/queries` (Algolia `InstantSearch` multi-search batch).
#[must_use]
#[expect(
    clippy::redundant_pub_crate,
    reason = "pub(crate) satisfies rustc unreachable_pub inside private binary module"
)]
pub(crate) fn handle_algolia_multi_queries(
    body: &[u8],
    registry: &ServeRegistry,
    policy: &silt_engine::SearchPolicy,
) -> HttpResponse {
    let parsed: Value = match serde_json::from_slice(body) {
        Ok(v) => v,
        Err(err) => {
            return HttpResponse::error(400, "Bad Request", &format!("invalid JSON body: {err}"));
        }
    };

    let Some(requests) = parsed.get("requests").and_then(Value::as_array) else {
        return HttpResponse::error(
            400,
            "Bad Request",
            "expected JSON object with `requests` array",
        );
    };

    if requests.len() > MAX_ALGOLIA_BATCH_REQUESTS {
        return HttpResponse::error(
            400,
            "Bad Request",
            &format!(
                "batch request count {} exceeds maximum {MAX_ALGOLIA_BATCH_REQUESTS}",
                requests.len()
            ),
        );
    }

    let mut results = Vec::with_capacity(requests.len());
    let mut scratch = SearchScratch::new();

    for req_val in requests {
        match execute_single_algolia_request(req_val, registry, policy, &mut scratch) {
            Ok(result_json) => results.push(result_json),
            Err((status, reason, msg)) => return HttpResponse::error(status, reason, &msg),
        }
    }

    HttpResponse::json(200, "OK", &json!({ "results": results }))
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

    let (alias, _sort) = resolve_index_name_and_sort(index_name, registry);
    let idx = match registry.get(&alias) {
        Ok(i) => i,
        Err(msg) => return HttpResponse::error(404, "Not Found", &msg),
    };

    let params = extract_merged_params(&body_val);
    let facet_query = get_str_param(&params, "facetQuery").unwrap_or_default();
    let max_facet_hits = get_usize_param(&params, "maxFacetHits")
        .unwrap_or(10)
        .min(policy.max_facet_limit);
    let pre_tag = if policy.allow_custom_highlight_tags {
        get_str_param(&params, "highlightPreTag").unwrap_or_else(|| "<em>".to_owned())
    } else {
        "<em>".to_owned()
    };
    let post_tag = if policy.allow_custom_highlight_tags {
        get_str_param(&params, "highlightPostTag").unwrap_or_else(|| "</em>".to_owned())
    } else {
        "</em>".to_owned()
    };

    let info = idx.info();
    let mut silt_query = match build_silt_query(&params, &info, None) {
        Ok(q) => q,
        Err(msg) => return HttpResponse::error(400, "Bad Request", &msg),
    };
    silt_query.limit = 0;
    silt_query.offset = 0;
    silt_query.facets = vec![facet_name.to_owned()];
    silt_query.facet_limit = policy.max_facet_limit;
    silt_query.attributes_to_retrieve = None;
    silt_query.highlight = false;
    silt_query.highlight_pre_tag = None;
    silt_query.highlight_post_tag = None;

    let mut facet_policy = policy.clone();
    facet_policy.allow_empty_query = true;

    let start = Instant::now();
    let mut scratch = SearchScratch::new();
    let resp = match idx.search_with_policy_and_scratch(&silt_query, &facet_policy, &mut scratch) {
        Ok(r) => r,
        Err(err) => return HttpResponse::error(400, "Bad Request", &err.to_string()),
    };

    let norm_fq = normalize_text(facet_query.trim());
    let mut facet_hits = Vec::new();
    if let Some(buckets) = resp.facets.get(facet_name) {
        for bucket in buckets {
            let value_str = bucket
                .label
                .clone()
                .unwrap_or_else(|| bucket.value.to_string());
            if !norm_fq.is_empty() && !normalize_text(&value_str).contains(&norm_fq) {
                continue;
            }
            let highlighted = highlight_facet_label(&value_str, &facet_query, &pre_tag, &post_tag);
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
    HttpResponse::json(
        200,
        "OK",
        &json!({
            "facetHits": facet_hits,
            "exhaustiveFacetsCount": true,
            "processingTimeMS": elapsed_ms,
        }),
    )
}

fn execute_single_algolia_request(
    req_val: &Value,
    registry: &ServeRegistry,
    policy: &silt_engine::SearchPolicy,
    scratch: &mut SearchScratch,
) -> Result<Value, (u16, &'static str, String)> {
    let raw_index_name = req_val
        .get("indexName")
        .and_then(Value::as_str)
        .ok_or_else(|| (400, "Bad Request", "request missing `indexName`".to_owned()))?;

    let (alias, replica_sort) = resolve_index_name_and_sort(raw_index_name, registry);
    let idx = registry
        .get(&alias)
        .map_err(|msg| (404, "Not Found", msg))?;

    let params = extract_merged_params(req_val);
    let raw_params_str = req_val
        .get("params")
        .and_then(Value::as_str)
        .unwrap_or("")
        .to_owned();

    let page = get_usize_param(&params, "page").unwrap_or(0);
    let hits_per_page = get_usize_param(&params, "hitsPerPage").unwrap_or(DEFAULT_HITS_PER_PAGE);
    let pre_tag = if policy.allow_custom_highlight_tags {
        get_str_param(&params, "highlightPreTag").unwrap_or_else(|| "<em>".to_owned())
    } else {
        "<em>".to_owned()
    };
    let post_tag = if policy.allow_custom_highlight_tags {
        get_str_param(&params, "highlightPostTag").unwrap_or_else(|| "</em>".to_owned())
    } else {
        "</em>".to_owned()
    };

    let info = idx.info();
    let mut silt_query =
        build_silt_query(&params, &info, replica_sort).map_err(|msg| (400, "Bad Request", msg))?;
    silt_query.offset = page.saturating_mul(hits_per_page);
    silt_query.limit = hits_per_page;
    silt_query.facet_limit = silt_query.facet_limit.min(policy.max_facet_limit);
    if hits_per_page == 0 {
        silt_query.attributes_to_retrieve = None;
        silt_query.highlight = false;
        silt_query.highlight_pre_tag = None;
        silt_query.highlight_post_tag = None;
    }
    if !policy.allow_custom_highlight_tags {
        silt_query.highlight_pre_tag = None;
        silt_query.highlight_post_tag = None;
    }

    let start = Instant::now();
    let search_resp = idx
        .search_with_policy_and_scratch(&silt_query, policy, scratch)
        .map_err(|err| (400, "Bad Request", err.to_string()))?;
    let processing_ms = u64::try_from(start.elapsed().as_millis()).unwrap_or(u64::MAX);

    let requested_facets = parse_requested_facets(&params);
    let algolia_resp = format_algolia_response(
        raw_index_name,
        &silt_query.q,
        &raw_params_str,
        page,
        hits_per_page,
        processing_ms,
        &pre_tag,
        &post_tag,
        &requested_facets,
        idx.as_ref(),
        &search_resp,
    );

    Ok(algolia_resp)
}

/// Resolves an `InstantSearch` `indexName` into `(alias, optional SortSpec)`.
///
/// Supports virtual replica syntax `<alias>:<field>:asc` / `<alias>:<field>:desc` (e.g.
/// `"places:population:desc"`) when `index_name` is not registered verbatim as an alias.
fn resolve_index_name_and_sort(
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

fn extract_merged_params(req_val: &Value) -> Map<String, Value> {
    let mut merged = Map::new();

    // 1. Copy top-level flattened properties (InstantSearch v5 / direct JSON callers)
    if let Some(obj) = req_val.as_object() {
        for (k, v) in obj {
            if k != "indexName" && k != "params" {
                merged.insert(k.clone(), v.clone());
            }
        }
    }

    // 2. Merge `params` (either URL-encoded string or JSON object)
    match req_val.get("params") {
        Some(Value::String(qs)) => {
            for (k, v) in parse_urlencoded_algolia_params(qs) {
                merged.insert(k, v);
            }
        }
        Some(Value::Object(obj)) => {
            for (k, v) in obj {
                merged.insert(k.clone(), v.clone());
            }
        }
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
        let parsed = if val.starts_with('[')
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
    info: &IndexInfo,
    replica_sort: Option<SortSpec>,
) -> Result<Query, String> {
    let mut query = Query::default();
    if let Some(q) = get_str_param(params, "query") {
        query.q = q;
    }

    let facet_names: BTreeSet<&str> = info.facet_fields.iter().map(|f| f.name.as_str()).collect();
    let string_facets: BTreeSet<&str> =
        info.facet_dictionaries.keys().map(String::as_str).collect();

    let requested_facets = parse_requested_facets(params);
    if requested_facets.iter().any(|f| f == "*") {
        query.facets = info.facet_fields.iter().map(|f| f.name.clone()).collect();
    } else {
        query.facets = requested_facets
            .into_iter()
            .filter(|f| facet_names.contains(f.as_str()))
            .collect();
    }

    query.facet_limit =
        get_usize_param(params, "maxValuesPerFacet").unwrap_or(DEFAULT_MAX_VALUES_PER_FACET);

    if let Some(sort_spec) = replica_sort {
        query.sort.push(sort_spec);
    }

    if let Some(ff) = params.get("facetFilters") {
        apply_facet_filters(ff, &string_facets, &mut query.filter);
    }
    if let Some(nf) = params.get("numericFilters") {
        apply_numeric_filters(nf, &mut query.filter)?;
    }

    if !info.stored_fields.is_empty() {
        let explicit_empty_attrs = matches!(
            params.get("attributesToRetrieve"),
            Some(Value::Array(arr)) if arr.is_empty()
        );
        if !explicit_empty_attrs {
            query.attributes_to_retrieve =
                match parse_string_list_param(params.get("attributesToRetrieve")) {
                    Some(list) if !list.is_empty() => Some(list),
                    _ => Some(vec!["*".to_owned()]),
                };
            query.highlight = !query.q.trim().is_empty();
            query.highlight_pre_tag = get_str_param(params, "highlightPreTag");
            query.highlight_post_tag = get_str_param(params, "highlightPostTag");
        }
    }

    query.validate().map_err(|e| e.to_string())?;
    Ok(query)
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

fn apply_facet_filters(
    raw: &Value,
    string_facets: &BTreeSet<&str>,
    filter: &mut BTreeMap<String, FilterPredicate>,
) {
    let mut exprs = Vec::new();
    collect_filter_strings(raw, &mut exprs);

    for expr in exprs {
        let trimmed = expr.trim();
        if trimmed.is_empty() || trimmed.starts_with('-') {
            continue;
        }
        let Some((field, raw_val)) = trimmed.split_once(':') else {
            continue;
        };
        let field = field.trim();
        let val = unescape_algolia_facet_value(&unquote_filter_value(raw_val.trim()));
        if field.is_empty() || val.is_empty() {
            continue;
        }

        if string_facets.contains(field) {
            push_string_filter(filter, field, val);
        } else if let Ok(int_val) = val.parse::<i64>() {
            push_int_filter(filter, field, int_val);
        } else {
            push_string_filter(filter, field, val);
        }
    }
}

fn push_string_filter(filter: &mut BTreeMap<String, FilterPredicate>, field: &str, value: String) {
    match filter.get_mut(field) {
        Some(FilterPredicate::InStrings(list)) => {
            if !list.iter().any(|v| v == &value) {
                list.push(value);
            }
        }
        _ => {
            filter.insert(field.to_owned(), FilterPredicate::InStrings(vec![value]));
        }
    }
}

fn push_int_filter(filter: &mut BTreeMap<String, FilterPredicate>, field: &str, value: i64) {
    match filter.get_mut(field) {
        Some(FilterPredicate::In(list)) => {
            if !list.contains(&value) {
                list.push(value);
            }
        }
        _ => {
            filter.insert(field.to_owned(), FilterPredicate::In(vec![value]));
        }
    }
}

fn apply_numeric_filters(
    raw: &Value,
    filter: &mut BTreeMap<String, FilterPredicate>,
) -> Result<(), String> {
    let mut exprs = Vec::new();
    collect_filter_strings(raw, &mut exprs);

    for expr in exprs {
        let trimmed = expr.trim();
        if trimmed.is_empty() {
            continue;
        }
        apply_single_numeric_filter(trimmed, filter)?;
    }
    Ok(())
}

fn apply_single_numeric_filter(
    expr: &str,
    filter: &mut BTreeMap<String, FilterPredicate>,
) -> Result<(), String> {
    // Support Algolia range syntax: `field:min to max`
    if let Some((field, rest)) = expr.split_once(':')
        && let Some((raw_lo, raw_hi)) = split_case_insensitive_to(rest)
    {
        let lo = raw_lo
            .trim()
            .parse::<f64>()
            .map_err(|_| format!("invalid numericFilter lower bound in `{expr}`"))?;
        let hi = raw_hi
            .trim()
            .parse::<f64>()
            .map_err(|_| format!("invalid numericFilter upper bound in `{expr}`"))?;
        update_numeric_range(filter, field.trim(), |range| {
            range.gte = Some(range.gte.map_or(lo, |cur| cur.max(lo)));
            range.lte = Some(range.lte.map_or(hi, |cur| cur.min(hi)));
        });
        return Ok(());
    }

    for op in [">=", "<=", "!=", "=", ">", "<"] {
        if let Some((field, raw_num)) = expr.split_once(op) {
            let num = raw_num
                .trim()
                .parse::<f64>()
                .map_err(|_| format!("invalid numericFilter value in `{expr}`"))?;
            update_numeric_range(filter, field.trim(), |range| match op {
                ">=" => range.gte = Some(range.gte.map_or(num, |cur| cur.max(num))),
                ">" => range.gt = Some(range.gt.map_or(num, |cur| cur.max(num))),
                "<=" => range.lte = Some(range.lte.map_or(num, |cur| cur.min(num))),
                "<" => range.lt = Some(range.lt.map_or(num, |cur| cur.min(num))),
                "=" => {
                    range.gte = Some(range.gte.map_or(num, |cur| cur.max(num)));
                    range.lte = Some(range.lte.map_or(num, |cur| cur.min(num)));
                }
                _ => {}
            });
            return Ok(());
        }
    }

    Ok(())
}

fn update_numeric_range(
    filter: &mut BTreeMap<String, FilterPredicate>,
    field: &str,
    update: impl FnOnce(&mut NumericRange),
) {
    let mut range = match filter.get(field) {
        Some(FilterPredicate::Range(existing)) => *existing,
        _ => NumericRange::default(),
    };
    update(&mut range);
    filter.insert(field.to_owned(), FilterPredicate::Range(range));
}

fn split_case_insensitive_to(s: &str) -> Option<(&str, &str)> {
    let lower = s.to_ascii_lowercase();
    let idx = lower.find(" to ")?;
    let lo = s.get(..idx)?;
    let hi = s.get(idx.saturating_add(4)..)?;
    Some((lo, hi))
}

fn collect_filter_strings(val: &Value, out: &mut Vec<String>) {
    match val {
        Value::String(s) => out.push(s.clone()),
        Value::Array(arr) => {
            for item in arr {
                collect_filter_strings(item, out);
            }
        }
        _ => {}
    }
}

fn unquote_filter_value(s: &str) -> String {
    if s.len() >= 2
        && ((s.starts_with('"') && s.ends_with('"')) || (s.starts_with('\'') && s.ends_with('\'')))
    {
        return s.get(1..s.len().saturating_sub(1)).unwrap_or(s).to_owned();
    }
    s.to_owned()
}

/// Unescapes `algoliasearch-helper`'s leading hyphen escape (`\-foo` -> `-foo`).
fn unescape_algolia_facet_value(s: &str) -> String {
    s.strip_prefix("\\-")
        .map_or_else(|| s.to_owned(), |rest| format!("-{rest}"))
}

#[expect(
    clippy::too_many_arguments,
    reason = "Algolia response assembly collects request pagination, highlight tags, facets, and engine response"
)]
fn format_algolia_response(
    index_name: &str,
    query_text: &str,
    raw_params: &str,
    page: usize,
    hits_per_page: usize,
    processing_ms: u64,
    pre_tag: &str,
    post_tag: &str,
    requested_facets: &[String],
    index: &Index,
    resp: &SearchResponse,
) -> Value {
    let query_words: Vec<&str> = query_text.split_whitespace().collect();
    let hits: Vec<Value> = resp
        .hits
        .iter()
        .map(|hit| format_algolia_hit(hit, pre_tag, &query_words))
        .collect();

    let mut facets_obj = Map::new();
    for (facet_field, buckets) in &resp.facets {
        let mut bucket_map = Map::new();
        for b in buckets {
            let key = b.label.clone().unwrap_or_else(|| b.value.to_string());
            bucket_map.insert(key, Value::from(b.count));
        }
        facets_obj.insert(facet_field.clone(), Value::Object(bucket_map));
    }

    let mut facets_stats = Map::new();
    let wants_all_facets = requested_facets.iter().any(|f| f == "*");
    if let Ok(bounds) = index.fast_field_bounds() {
        for (field, (min, max)) in bounds {
            if wants_all_facets || requested_facets.iter().any(|f| f == &field) {
                facets_stats.insert(
                    field,
                    json!({
                        "min": min,
                        "max": max,
                        "avg": f64::midpoint(min, max),
                        "sum": 0.0,
                    }),
                );
            }
        }
    }

    let nb_pages = if hits_per_page == 0 {
        0_u64
    } else {
        let hpp_u64 = u64::try_from(hits_per_page).unwrap_or(u64::MAX).max(1);
        resp.total_hits.div_ceil(hpp_u64)
    };

    let mut out = json!({
        "index": index_name,
        "hits": hits,
        "nbHits": resp.total_hits,
        "page": page,
        "nbPages": nb_pages,
        "hitsPerPage": hits_per_page,
        "processingTimeMS": processing_ms,
        "exhaustiveNbHits": true,
        "exhaustiveFacetsCount": true,
        "query": query_text,
        "params": raw_params,
        "facets": facets_obj,
    });

    if !facets_stats.is_empty()
        && let Some(obj) = out.as_object_mut()
    {
        obj.insert("facets_stats".to_owned(), Value::Object(facets_stats));
    }
    let _ = post_tag;
    out
}

fn format_algolia_hit(hit: &SearchHit, pre_tag: &str, query_words: &[&str]) -> Value {
    let mut obj = Map::new();
    obj.insert(
        "objectID".to_owned(),
        Value::String(hit.external_id.to_string()),
    );
    obj.insert("id".to_owned(), Value::from(hit.external_id));

    let mut highlight_result = Map::new();

    if let Some(fields) = &hit.fields {
        for (k, v) in fields {
            obj.insert(k.clone(), v.clone());
            if let Value::String(raw_str) = v {
                let highlighted = hit
                    .highlights
                    .as_ref()
                    .and_then(|hl| hl.get(k))
                    .cloned()
                    .unwrap_or_else(|| raw_str.clone());
                let matched = !pre_tag.is_empty() && highlighted.contains(pre_tag);
                let match_level = if matched { "full" } else { "none" };
                let matched_words: Vec<Value> = if matched {
                    query_words
                        .iter()
                        .map(|w| Value::String((*w).to_owned()))
                        .collect()
                } else {
                    Vec::new()
                };
                highlight_result.insert(
                    k.clone(),
                    json!({
                        "value": highlighted,
                        "matchLevel": match_level,
                        "matchedWords": matched_words,
                    }),
                );
            }
        }
    }

    obj.insert("_score".to_owned(), json!(hit.score));
    obj.insert("_pinned".to_owned(), Value::Bool(hit.pinned));
    if !highlight_result.is_empty() {
        obj.insert(
            "_highlightResult".to_owned(),
            Value::Object(highlight_result),
        );
    }

    Value::Object(obj)
}

fn highlight_facet_label(label: &str, query: &str, pre_tag: &str, post_tag: &str) -> String {
    let trimmed = query.trim();
    if trimmed.is_empty() {
        return label.to_owned();
    }
    let terms = [trimmed.to_owned()];
    highlight_text(label, &terms, pre_tag, post_tag)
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

#[cfg(test)]
mod tests {
    use super::{highlight_facet_label, unescape_algolia_facet_value};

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
        assert_eq!(unescape_algolia_facet_value("\\-Special"), "-Special");
        assert_eq!(unescape_algolia_facet_value("Normal"), "Normal");
    }
}
