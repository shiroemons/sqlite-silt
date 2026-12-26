#![forbid(unsafe_code)]
//! What a search log needs to know about one search.
//!
//! The engine only describes the search. It has no clock on WebAssembly and does not know who searched,
//! so the caller adds the time, the duration, and the user, and decides where the record goes.

use std::fmt::{self, Write as _};

use serde::{Deserialize, Serialize};

use crate::filter::{FilterExpr, FilterValue, NumericOp, parse_algolia_filters};
use crate::query::{FilterPredicate, NumericRange, Query, SearchResponse, SortOrder};
use crate::text::normalize_text;

/// Maximum UTF-8 byte length of each text in a [`SearchLogRecord`]. Longer ones are cut off.
pub const MAX_LOG_TEXT_BYTES: usize = 1_024;

/// Maximum number of [`SearchLogRecord::hit_ids`].
pub const MAX_LOG_HIT_IDS: usize = 100;

/// Description of one search for a log, whose keys always have the same type.
///
/// Log stores such as `BigQuery` derive a column from every key and reject a value of another type, so
/// there are no keys that depend on the index or the query. Locations and `affinity` are left out,
/// because they tell more about the user than about the search.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "event", rename = "search")]
pub struct SearchLogRecord {
    /// Searched text ([`Query::q`]) as typed.
    pub query: String,
    /// [`Self::query`] in the form that the index compares, with single spaces. Texts that find the same,
    /// such as `マグカップ`, `ﾏｸﾞｶｯﾌﾟ`, and `まぐかっぷ`, are equal here and can be counted together.
    pub query_normalized: String,
    /// [`SearchResponse::query_id`], which clicks refer to.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub query_id: Option<String>,
    /// [`SearchResponse::total_hits`], or `None` if the search failed.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub total_hits: Option<u64>,
    /// External IDs of the returned hits in order, at most [`MAX_LOG_HIT_IDS`].
    ///
    /// They are texts, because JavaScript and Cloud Logging would round large integers, and because
    /// click events have texts, too.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub hit_ids: Vec<String>,
    /// Position of the first hit ([`Query::offset`]), which is `0` unless the user turned the page.
    pub offset: usize,
    /// Hits per page ([`Query::limit`]).
    pub limit: usize,
    /// All filters in the syntax of [`Query::filters`], whichever way the query has them.
    #[serde(default, skip_serializing_if = "String::is_empty")]
    pub filters: String,
    /// [`Query::sort`] as `<field>:asc` or `<field>:desc`, separated by commas.
    #[serde(default, skip_serializing_if = "String::is_empty")]
    pub sort: String,
    /// [`SearchResponse::applied_rules`].
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub applied_rules: Vec<String>,
    /// Version of Silt that searched, so that a log can tell whether an update changed the results or
    /// the speed. Records of version 0.20.0 and older have none.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub silt_version: Option<String>,
}

impl SearchLogRecord {
    /// Describes the search for `query`, which had no `response` if it failed.
    #[must_use]
    pub fn new(query: &Query, response: Option<&SearchResponse>) -> Self {
        let hits = response.iter().flat_map(|response| &response.hits);
        Self {
            query: bounded(format_args!("{}", query.q)),
            query_normalized: normalize_query(&query.q),
            query_id: response.and_then(|response| response.query_id.clone()),
            total_hits: response.map(|response| response.total_hits),
            hit_ids: hits
                .take(MAX_LOG_HIT_IDS)
                .map(|hit| hit.external_id.to_string())
                .collect(),
            offset: query.offset,
            limit: query.limit,
            filters: describe_filters(query),
            sort: describe_sort(query),
            applied_rules: response
                .map_or_else(Vec::new, |response| response.applied_rules.clone()),
            silt_version: Some(env!("CARGO_PKG_VERSION").to_owned()),
        }
    }
}

impl SearchResponse {
    /// Adds [`Self::log_record`] if `query` asks for it.
    pub(crate) fn with_log_record(mut self, query: &Query) -> Self {
        if query.log_record {
            self.log_record = Some(SearchLogRecord::new(query, Some(&self)));
        }
        self
    }
}

fn normalize_query(text: &str) -> String {
    let text = normalize_text(prefix(text, MAX_LOG_TEXT_BYTES));
    let mut normalized = BoundedText::default();
    for (position, word) in text.split_whitespace().enumerate() {
        let separator = if position > 0 { " " } else { "" };
        // Normalized characters can be longer.
        if write!(normalized, "{separator}{word}").is_err() {
            break;
        }
    }
    normalized.0
}

fn describe_filters(query: &Query) -> String {
    let parsed = match query.filters.as_deref().map(parse_algolia_filters) {
        Some(Ok(parsed)) => parsed,
        // The search failed because of this text, so it is the one to look at.
        Some(Err(_)) => {
            return bounded(format_args!("{}", query.filters.as_deref().unwrap_or("")));
        }
        None => None,
    };
    let fields = query.filter.iter();
    let filters = fields
        .filter_map(|(field, predicate)| field_filter(field, predicate))
        .chain(query.filter_expr.clone())
        .chain(parsed)
        .collect();
    FilterExpr::and_all(filters).map_or_else(String::new, |all| bounded(format_args!("{all}")))
}

/// Returns the expression that stands for one entry of [`Query::filter`].
fn field_filter(field: &str, predicate: &FilterPredicate) -> Option<FilterExpr> {
    let facet = |value| FilterExpr::Facet {
        field: field.to_owned(),
        value,
    };
    match predicate {
        FilterPredicate::In(keys) => {
            let keys = keys.iter().map(|key| facet(FilterValue::Int(*key)));
            FilterExpr::or_all(keys.collect())
        }
        FilterPredicate::InStrings(labels) => {
            let labels = labels
                .iter()
                .map(|label| facet(FilterValue::Str(label.clone())));
            FilterExpr::or_all(labels.collect())
        }
        FilterPredicate::Range(range) => {
            let NumericRange {
                gte,
                gt,
                lte,
                lt,
                ne,
            } = *range;
            let bounds = [
                (NumericOp::Gte, gte),
                (NumericOp::Gt, gt),
                (NumericOp::Lte, lte),
                (NumericOp::Lt, lt),
                (NumericOp::Ne, ne),
            ];
            let bounds = bounds.into_iter().filter_map(|(cmp, value)| {
                Some(FilterExpr::Numeric {
                    field: field.to_owned(),
                    cmp,
                    value: value?,
                })
            });
            FilterExpr::and_all(bounds.collect())
        }
    }
}

fn describe_sort(query: &Query) -> String {
    let mut text = BoundedText::default();
    for (position, spec) in query.sort.iter().enumerate() {
        let separator = if position > 0 { "," } else { "" };
        let order = match spec.order {
            SortOrder::Asc => "asc",
            SortOrder::Desc => "desc",
        };
        if write!(text, "{separator}{}:{order}", spec.field).is_err() {
            break;
        }
    }
    text.0
}

/// Returns the start of what `text` writes, without formatting much more than that.
fn bounded(text: fmt::Arguments<'_>) -> String {
    let mut out = BoundedText::default();
    // The only error is that the rest did not fit.
    let _ = out.write_fmt(text);
    out.0
}

/// Text of at most [`MAX_LOG_TEXT_BYTES`], which stops whatever writes more.
#[derive(Default)]
struct BoundedText(String);

impl fmt::Write for BoundedText {
    fn write_str(&mut self, text: &str) -> fmt::Result {
        let kept = prefix(text, MAX_LOG_TEXT_BYTES.saturating_sub(self.0.len()));
        self.0.push_str(kept);
        if kept.len() == text.len() {
            Ok(())
        } else {
            Err(fmt::Error)
        }
    }
}

/// Returns the characters of `text` that fit in `max_bytes`.
fn prefix(text: &str, max_bytes: usize) -> &str {
    text.get(..text.floor_char_boundary(max_bytes))
        .unwrap_or("")
}

#[cfg(test)]
mod tests {
    use serde_json::json;

    use super::*;
    use crate::error::{Result, SiltError};

    fn record_of(query: &serde_json::Value) -> Result<SearchLogRecord> {
        let query = Query::from_json_str(&query.to_string())?;
        Ok(SearchLogRecord::new(&query, None))
    }

    #[test]
    fn spellings_of_a_query_have_the_same_normalized_text() -> Result<()> {
        for q in ["マグカップ 陶器", " ﾏｸﾞｶｯﾌﾟ　陶器 ", "まぐかっぷ  陶器"]
        {
            let record = record_of(&json!({ "q": q }))?;
            assert_eq!(record.query, q);
            assert_eq!(record.query_normalized, "まぐかっぷ 陶器");
        }
        assert_eq!(record_of(&json!({ "q": " 　 " }))?.query_normalized, "");
        Ok(())
    }

    #[test]
    fn all_kinds_of_filters_become_one_text() -> Result<()> {
        let record = record_of(&json!({
            "q": "",
            "filter": {
                "brand": ["Alpha Lab", "beta"],
                "category_id": [10],
                "nothing": [],
                "price": { "gte": 500, "lt": 3000.5 },
            },
            "filter_expr": { "op": "facet", "field": "sale", "value": 1 },
            "filters": "a:1 OR b:2",
        }))?;
        assert_eq!(
            record.filters,
            r#"(brand:"Alpha Lab" OR brand:beta) AND category_id:10 AND (price >= 500 AND price < 3000.5) AND sale:1 AND (a:1 OR b:2)"#
        );
        assert_eq!(record_of(&json!({ "q": "a" }))?.filters, "");

        let invalid = Query {
            filters: Some("brand:".to_owned()),
            ..Query::default()
        };
        assert_eq!(SearchLogRecord::new(&invalid, None).filters, "brand:");
        Ok(())
    }

    #[test]
    fn long_texts_are_cut_between_characters() -> Result<()> {
        let labels: Vec<String> = (0..500).map(|id| format!("ラベル{id}")).collect();
        let sort: Vec<String> = (0..500).map(|id| format!("列{id}:asc")).collect();
        let record = record_of(&json!({
            "q": "あ".repeat(1_000),
            "filter": { "label": labels },
            "sort": sort,
        }))?;
        // An `あ` has three bytes, and 1,024 is not a multiple of that.
        assert_eq!(record.query, "あ".repeat(341));
        assert_eq!(record.query_normalized, record.query);
        for text in [&record.filters, &record.sort] {
            assert!(text.len() <= MAX_LOG_TEXT_BYTES && text.len() > MAX_LOG_TEXT_BYTES - 4);
        }
        Ok(())
    }

    #[test]
    fn json_has_the_event_and_no_empty_values() -> Result<()> {
        let record = record_of(&json!({ "q": "Cup", "sort": ["price:asc", "_score:desc"] }))?;
        let json = serde_json::to_value(&record)
            .map_err(|err| SiltError::InvalidQuery(err.to_string()))?;
        let expected = json!({
            "event": "search",
            "query": "Cup",
            "query_normalized": "cup",
            "offset": 0,
            "limit": 20,
            "sort": "price:asc,_score:desc",
            "silt_version": env!("CARGO_PKG_VERSION"),
        });
        assert_eq!(json, expected);
        let parsed: SearchLogRecord =
            serde_json::from_value(json).map_err(|err| SiltError::InvalidQuery(err.to_string()))?;
        assert_eq!(parsed, record);
        Ok(())
    }
}
