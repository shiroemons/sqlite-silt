#![forbid(unsafe_code)]
//! UTF-8 safe match highlighting over normalized Japanese and ASCII text.
//!
//! Maps matched normalized terms (exact, prefix, typo-expanded, or synonym) back onto original
//! character byte spans so queries such as `"まぐかっぷ"` highlight `"マグカップ"`,
//! `"mabcook"` (typo -> `"macbook"`) highlights `"MacBook"`, and prefix queries such as
//! `"福岡市"` highlight `"<em>福岡市</em>城南区"` rather than the entire expanded token.
//!
//! Also provides Algolia-compatible structured `_highlightResult` trees ([`HighlightNode`],
//! [`HighlightField`], [`HighlightMatchLevel`]) supporting scalar strings, `string[]` arrays,
//! nested objects, accurate per-field `matchedWords` / `matchLevel` / `fullyHighlighted`, and
//! HTML escaping safety.

use std::collections::{BTreeMap, HashSet};

use serde::{Deserialize, Serialize};

use crate::text::{normalize_text, normalize_with_char_spans, tokenize_with_spans};

/// Default opening highlight tag when `Query::highlight_pre_tag` is omitted.
pub const DEFAULT_HIGHLIGHT_PRE_TAG: &str = "<em>";

/// Default closing highlight tag when `Query::highlight_post_tag` is omitted.
pub const DEFAULT_HIGHLIGHT_POST_TAG: &str = "</em>";

/// Algolia-compatible per-field match coverage level inside [`HighlightField`].
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum HighlightMatchLevel {
    /// Zero query tokens matched this field value.
    None,
    /// Some, but not all, query tokens matched this field value.
    Partial,
    /// Every query token matched this field value.
    Full,
}

/// Structured highlight result for a single string value (Algolia `_highlightResult` leaf).
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct HighlightField {
    /// HTML-escaped string value with matched spans wrapped in `pre_tag` / `post_tag`.
    pub value: String,
    /// Match coverage level (`"none"`, `"partial"`, or `"full"`).
    pub match_level: HighlightMatchLevel,
    /// Deduplicated normalized query tokens that matched inside this field value.
    pub matched_words: Vec<String>,
    /// `Some(true)` when every token in this field value was highlighted (`None` when `match_level == None`).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub fully_highlighted: Option<bool>,
}

/// Recursive highlight tree mirroring stored strings, string arrays (`string[]`), and nested JSON
/// objects for Algolia `_highlightResult` parity.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(untagged)]
pub enum HighlightNode {
    /// Highlighted scalar string value.
    Field(HighlightField),
    /// Highlighted array elements (e.g., `tags: ["rust", "sqlite"]`).
    Array(Vec<Self>),
    /// Highlighted nested object (e.g., `author: { name: "..." }`).
    Object(BTreeMap<String, Self>),
}

/// Escapes HTML special characters (`&`, `<`, `>`, `"`, `'`) to prevent XSS injection when
/// highlighted values are rendered as HTML.
#[must_use]
pub fn escape_html(input: &str) -> String {
    let mut out = String::with_capacity(input.len());
    for ch in input.chars() {
        match ch {
            '&' => out.push_str("&amp;"),
            '<' => out.push_str("&lt;"),
            '>' => out.push_str("&gt;"),
            '"' => out.push_str("&quot;"),
            '\'' => out.push_str("&#39;"),
            other => out.push(other),
        }
    }
    out
}

#[derive(Debug, Clone)]
struct PrefixEntry {
    term: String,
    char_len: usize,
}

#[derive(Debug, Clone)]
struct HighlightGroup {
    query_token: String,
    exact_terms: HashSet<String>,
    prefix: Option<PrefixEntry>,
}

/// Precomputed token-aware highlight plan derived once per query from expanded match groups.
///
/// Tracks per-query-token groups so each highlighted field accurately computes `matchedWords`,
/// `matchLevel` (`"none"` / `"partial"` / `"full"`), and `fullyHighlighted` while preserving:
/// - Prefix matches highlight only the matched prefix length inside matching tokens (e.g.
///   `"福岡市"` on `"福岡市城南区"` -> `"<em>福岡市</em>城南区"`, `"100"` on `"1000001"` ->
///   `"<em>100</em>0001"`).
/// - Short non-prefix tokens do not highlight unrelated substrings inside other tokens (e.g.
///   `"10"` does not highlight inside `"8140100"`).
/// - Kanji runs of 3+ characters also match indexed 2-grams identically to `tokenize_document`.
#[derive(Debug, Clone, Default)]
pub(crate) struct HighlightPlan {
    total_query_tokens: usize,
    groups: Vec<HighlightGroup>,
}

impl HighlightPlan {
    /// Creates an empty highlight plan.
    #[must_use]
    pub(crate) fn new() -> Self {
        Self::default()
    }

    /// Creates a highlight plan knowing the total deduplicated normalized query token count.
    #[must_use]
    pub(crate) const fn with_total_query_tokens(total_query_tokens: usize) -> Self {
        Self {
            total_query_tokens,
            groups: Vec::new(),
        }
    }

    /// Appends a per-query-token match group (exact/typo/synonym terms plus optional trailing prefix).
    pub(crate) fn add_group(
        &mut self,
        query_token: &str,
        exact_terms: impl IntoIterator<Item = String>,
        prefix: Option<&str>,
    ) {
        let norm_token = normalize_text(query_token);
        if norm_token.is_empty() {
            return;
        }
        let mut exact_set = HashSet::new();
        for term in exact_terms {
            let norm = normalize_text(&term);
            if !norm.is_empty() {
                exact_set.insert(norm);
            }
        }
        let prefix_entry = prefix.and_then(|p| {
            let norm = normalize_text(p);
            if norm.is_empty() {
                None
            } else {
                let char_len = norm.chars().count();
                Some(PrefixEntry {
                    term: norm,
                    char_len,
                })
            }
        });
        if exact_set.is_empty() && prefix_entry.is_none() {
            return;
        }
        self.groups.push(HighlightGroup {
            query_token: norm_token,
            exact_terms: exact_set,
            prefix: prefix_entry,
        });
        if self.total_query_tokens < self.groups.len() {
            self.total_query_tokens = self.groups.len();
        }
    }

    /// Registers a standalone full-token normalized term (convenience helper for unit tests).
    #[cfg(test)]
    pub(crate) fn add_exact_term(&mut self, term: &str) {
        self.add_group(term, [term.to_owned()], None);
    }

    /// Registers a standalone trailing-token normalized prefix (convenience helper for unit tests).
    #[cfg(test)]
    pub(crate) fn add_prefix(&mut self, prefix: &str) {
        self.add_group(prefix, std::iter::empty(), Some(prefix));
    }

    /// Returns `true` when no highlight targets were registered.
    #[must_use]
    pub(crate) const fn is_empty(&self) -> bool {
        self.groups.is_empty()
    }

    /// Highlights matched tokens and prefixes inside `original`, wrapping merged spans with
    /// `pre_tag` and `post_tag` without HTML escaping (legacy `SearchHit::highlights` format).
    #[must_use]
    pub(crate) fn highlight(&self, original: &str, pre_tag: &str, post_tag: &str) -> String {
        if original.is_empty() || self.is_empty() {
            return original.to_owned();
        }
        let (merged, _, _) = self.analyze_spans(original);
        render_merged_spans(original, &merged, pre_tag, post_tag, false)
    }

    /// Highlights `original` with HTML escaping safety and returns full Algolia-compatible
    /// [`HighlightField`] metadata (`value`, `matchLevel`, `matchedWords`, `fullyHighlighted`).
    #[must_use]
    pub(crate) fn highlight_field(
        &self,
        original: &str,
        pre_tag: &str,
        post_tag: &str,
    ) -> HighlightField {
        if original.is_empty() || self.is_empty() {
            return HighlightField {
                value: escape_html(original),
                match_level: HighlightMatchLevel::None,
                matched_words: Vec::new(),
                fully_highlighted: None,
            };
        }

        let (merged, matched_words, fully_highlighted) = self.analyze_spans(original);
        let match_level = if matched_words.is_empty() {
            HighlightMatchLevel::None
        } else if self.total_query_tokens > 0 && matched_words.len() >= self.total_query_tokens {
            HighlightMatchLevel::Full
        } else {
            HighlightMatchLevel::Partial
        };

        let value = render_merged_spans(original, &merged, pre_tag, post_tag, true);
        HighlightField {
            value,
            match_level,
            matched_words,
            fully_highlighted: (match_level != HighlightMatchLevel::None)
                .then_some(fully_highlighted),
        }
    }

    /// Recursively highlights a stored JSON value (`string`, `string[]`, or nested object).
    ///
    /// Returns `None` for non-highlightable scalars (numbers, booleans, null) or empty containers.
    #[must_use]
    pub(crate) fn highlight_json_value(
        &self,
        value: &serde_json::Value,
        pre_tag: &str,
        post_tag: &str,
    ) -> Option<HighlightNode> {
        match value {
            serde_json::Value::String(s) => Some(HighlightNode::Field(
                self.highlight_field(s, pre_tag, post_tag),
            )),
            serde_json::Value::Array(items) => {
                let mut out = Vec::with_capacity(items.len());
                for item in items {
                    if let Some(node) = self.highlight_json_value(item, pre_tag, post_tag) {
                        out.push(node);
                    }
                }
                (!out.is_empty()).then_some(HighlightNode::Array(out))
            }
            serde_json::Value::Object(map) => {
                let mut out = BTreeMap::new();
                for (k, v) in map {
                    if let Some(node) = self.highlight_json_value(v, pre_tag, post_tag) {
                        out.insert(k.clone(), node);
                    }
                }
                (!out.is_empty()).then_some(HighlightNode::Object(out))
            }
            serde_json::Value::Null | serde_json::Value::Bool(_) | serde_json::Value::Number(_) => {
                None
            }
        }
    }

    fn analyze_spans(&self, original: &str) -> (Vec<(usize, usize)>, Vec<String>, bool) {
        let runs = tokenize_with_spans(original);
        let mut spans: Vec<(usize, usize)> = Vec::new();
        let mut matched_groups = vec![false; self.groups.len()];

        for run in &runs {
            for (g_idx, group) in self.groups.iter().enumerate() {
                // 1. Whole-run exact / typo / synonym match.
                if group.exact_terms.contains(run.text.as_str())
                    && let (Some(&(orig_start, _)), Some(&(_, orig_end))) =
                        (run.char_spans.first(), run.char_spans.last())
                    && orig_start < orig_end
                {
                    spans.push((orig_start, orig_end));
                    if let Some(slot) = matched_groups.get_mut(g_idx) {
                        *slot = true;
                    }
                }

                // 2. Whole-run prefix match (highlight only the matched prefix characters).
                if let Some(ref prefix) = group.prefix
                    && prefix.char_len > 0
                    && run.text.starts_with(prefix.term.as_str())
                    && let (Some(&(orig_start, _)), Some(&(_, orig_end))) = (
                        run.char_spans.first(),
                        run.char_spans.get(prefix.char_len.saturating_sub(1)),
                    )
                    && orig_start < orig_end
                {
                    spans.push((orig_start, orig_end));
                    if let Some(slot) = matched_groups.get_mut(g_idx) {
                        *slot = true;
                    }
                }

                // 3. Indexed Kanji 2-gram matches for Kanji runs of 3+ characters.
                if run.is_kanji && run.char_spans.len() >= 3 {
                    let char_byte_starts: Vec<usize> =
                        run.text.char_indices().map(|(idx, _)| idx).collect();
                    let char_count = char_byte_starts.len();

                    for idx in 0..char_count.saturating_sub(1) {
                        let Some(&byte_start) = char_byte_starts.get(idx) else {
                            continue;
                        };
                        let byte_end = char_byte_starts
                            .get(idx.saturating_add(2))
                            .copied()
                            .unwrap_or(run.text.len());
                        let Some(bigram) = run.text.get(byte_start..byte_end) else {
                            continue;
                        };

                        if group.exact_terms.contains(bigram)
                            && let (Some(&(orig_start, _)), Some(&(_, orig_end))) = (
                                run.char_spans.get(idx),
                                run.char_spans.get(idx.saturating_add(1)),
                            )
                            && orig_start < orig_end
                        {
                            spans.push((orig_start, orig_end));
                            if let Some(slot) = matched_groups.get_mut(g_idx) {
                                *slot = true;
                            }
                        }

                        if let Some(ref prefix) = group.prefix
                            && prefix.char_len > 0
                            && prefix.char_len <= 2
                            && bigram.starts_with(prefix.term.as_str())
                            && let (Some(&(orig_start, _)), Some(&(_, orig_end))) = (
                                run.char_spans.get(idx),
                                run.char_spans
                                    .get(idx.saturating_add(prefix.char_len.saturating_sub(1))),
                            )
                            && orig_start < orig_end
                        {
                            spans.push((orig_start, orig_end));
                            if let Some(slot) = matched_groups.get_mut(g_idx) {
                                *slot = true;
                            }
                        }
                    }
                }
            }
        }

        let merged = merge_spans(spans);

        let mut seen_words = HashSet::new();
        let mut matched_words = Vec::new();
        for (group, &matched) in self.groups.iter().zip(matched_groups.iter()) {
            if matched && seen_words.insert(group.query_token.as_str()) {
                matched_words.push(group.query_token.clone());
            }
        }

        let fully_highlighted = !runs.is_empty()
            && !merged.is_empty()
            && runs.iter().all(|run| {
                let (Some(&(start, _)), Some(&(_, end))) =
                    (run.char_spans.first(), run.char_spans.last())
                else {
                    return true;
                };
                merged.iter().any(|&(ms, me)| ms <= start && me >= end)
            });

        (merged, matched_words, fully_highlighted)
    }
}

/// Highlights occurrences of `matched_terms` inside `original`, wrapping merged spans with
/// `pre_tag` and `post_tag`.
///
/// Returns `original.to_owned()` unchanged when `matched_terms` is empty or nothing matches.
#[must_use]
pub fn highlight_text(
    original: &str,
    matched_terms: &[String],
    pre_tag: &str,
    post_tag: &str,
) -> String {
    highlight_text_inner(original, matched_terms, pre_tag, post_tag, false)
}

/// Highlights occurrences of `matched_terms` inside `original` with HTML escaping safety
/// (used for Algolia `searchForFacetValues` labels).
#[must_use]
pub fn highlight_text_escaped(
    original: &str,
    matched_terms: &[String],
    pre_tag: &str,
    post_tag: &str,
) -> String {
    highlight_text_inner(original, matched_terms, pre_tag, post_tag, true)
}

fn highlight_text_inner(
    original: &str,
    matched_terms: &[String],
    pre_tag: &str,
    post_tag: &str,
    html_escape: bool,
) -> String {
    if original.is_empty() || matched_terms.is_empty() {
        return if html_escape {
            escape_html(original)
        } else {
            original.to_owned()
        };
    }

    let norm_chars = normalize_with_char_spans(original);
    if norm_chars.is_empty() {
        return if html_escape {
            escape_html(original)
        } else {
            original.to_owned()
        };
    }

    let mut norm_str = String::with_capacity(original.len());
    let mut norm_byte_to_orig_span: Vec<(usize, usize)> = Vec::with_capacity(original.len());
    for (norm_ch, orig_start, orig_end) in norm_chars {
        let mut buf = [0_u8; 4];
        let encoded = norm_ch.encode_utf8(&mut buf);
        norm_str.push_str(encoded);
        for _ in 0..encoded.len() {
            norm_byte_to_orig_span.push((orig_start, orig_end));
        }
    }

    if norm_str.is_empty() {
        return if html_escape {
            escape_html(original)
        } else {
            original.to_owned()
        };
    }

    let mut spans: Vec<(usize, usize)> = Vec::new();
    for term in matched_terms {
        let norm_term = normalize_text(term);
        if norm_term.is_empty() {
            continue;
        }
        let mut search_from = 0_usize;
        while let Some(rel_idx) = norm_str.get(search_from..).and_then(|s| s.find(&norm_term)) {
            let norm_start = search_from.saturating_add(rel_idx);
            let norm_end = norm_start.saturating_add(norm_term.len());
            if let (Some(&(orig_start, _)), Some(&(_, orig_end))) = (
                norm_byte_to_orig_span.get(norm_start),
                norm_byte_to_orig_span.get(norm_end.saturating_sub(1)),
            ) && orig_start < orig_end
            {
                spans.push((orig_start, orig_end));
            }
            // Advance by at least one char boundary in `norm_str`.
            let step = norm_str
                .get(norm_start..)
                .and_then(|s| s.chars().next())
                .map_or(1, char::len_utf8);
            search_from = norm_start.saturating_add(step);
            if search_from >= norm_str.len() {
                break;
            }
        }
    }

    let merged = merge_spans(spans);
    render_merged_spans(original, &merged, pre_tag, post_tag, html_escape)
}

fn merge_spans(mut spans: Vec<(usize, usize)>) -> Vec<(usize, usize)> {
    if spans.is_empty() {
        return Vec::new();
    }

    spans.sort_unstable_by(|a, b| a.0.cmp(&b.0).then_with(|| a.1.cmp(&b.1)));
    let mut merged: Vec<(usize, usize)> = Vec::with_capacity(spans.len());
    for (start, end) in spans {
        if let Some(last) = merged.last_mut()
            && start <= last.1
        {
            if end > last.1 {
                last.1 = end;
            }
        } else {
            merged.push((start, end));
        }
    }
    merged
}

fn push_text_slice(out: &mut String, slice: &str, html_escape: bool) {
    if html_escape {
        for ch in slice.chars() {
            match ch {
                '&' => out.push_str("&amp;"),
                '<' => out.push_str("&lt;"),
                '>' => out.push_str("&gt;"),
                '"' => out.push_str("&quot;"),
                '\'' => out.push_str("&#39;"),
                other => out.push(other),
            }
        }
    } else {
        out.push_str(slice);
    }
}

fn render_merged_spans(
    original: &str,
    merged: &[(usize, usize)],
    pre_tag: &str,
    post_tag: &str,
    html_escape: bool,
) -> String {
    if merged.is_empty() {
        return if html_escape {
            escape_html(original)
        } else {
            original.to_owned()
        };
    }

    let extra = merged
        .len()
        .saturating_mul(pre_tag.len().saturating_add(post_tag.len()));
    let mut out = String::with_capacity(original.len().saturating_add(extra));
    let mut cursor = 0_usize;
    for &(start, end) in merged {
        if let Some(prefix) = original.get(cursor..start) {
            push_text_slice(&mut out, prefix, html_escape);
        }
        out.push_str(pre_tag);
        if let Some(matched_slice) = original.get(start..end) {
            push_text_slice(&mut out, matched_slice, html_escape);
        }
        out.push_str(post_tag);
        cursor = end;
    }
    if let Some(tail) = original.get(cursor..) {
        push_text_slice(&mut out, tail, html_escape);
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn highlights_kana_folded_and_ascii_typo_terms() {
        let terms = vec!["まぐかっぷ".to_owned(), "陶器".to_owned()];
        let res = highlight_text("陶器 マグカップ 300ml", &terms, "<em>", "</em>");
        assert_eq!(res, "<em>陶器</em> <em>マグカップ</em> 300ml");

        let typo_terms = vec!["macbook".to_owned()];
        let res2 = highlight_text(
            "Apple MacBook Pro 14インチ",
            &typo_terms,
            "<mark>",
            "</mark>",
        );
        assert_eq!(res2, "Apple <mark>MacBook</mark> Pro 14インチ");
    }

    #[test]
    fn merges_overlapping_cjk_bigram_spans() {
        let terms = vec!["無線".to_owned(), "線イ".to_owned(), "イヤ".to_owned()];
        let res = highlight_text("高音質 無線イヤホン", &terms, "<em>", "</em>");
        assert_eq!(res, "高音質 <em>無線イヤ</em>ホン");
    }

    #[test]
    fn highlights_halfwidth_katakana_dakuten_and_nfd_clusters() {
        let terms = vec!["まぐかっぷ".to_owned()];
        assert_eq!(
            highlight_text("陶器 ﾏｸﾞｶｯﾌﾟ 300ml", &terms, "<em>", "</em>"),
            "陶器 <em>ﾏｸﾞｶｯﾌﾟ</em> 300ml"
        );

        let mut plan = HighlightPlan::new();
        plan.add_prefix("まぐ");
        assert_eq!(
            plan.highlight("陶器 ﾏｸﾞｶｯﾌﾟ 300ml", "<em>", "</em>"),
            "陶器 <em>ﾏｸﾞ</em>ｶｯﾌﾟ 300ml"
        );

        let nfd = "か\u{3099}っこう";
        let nfd_terms = vec!["がっこう".to_owned()];
        assert_eq!(
            highlight_text(nfd, &nfd_terms, "<em>", "</em>"),
            "<em>か\u{3099}っこう</em>"
        );
    }

    #[test]
    fn highlight_plan_highlights_only_matched_prefix() {
        let mut plan = HighlightPlan::new();
        plan.add_prefix("福岡市");
        assert_eq!(
            plan.highlight("福岡市城南区", "<em>", "</em>"),
            "<em>福岡市</em>城南区"
        );
        assert_eq!(plan.highlight("福岡県", "<em>", "</em>"), "福岡県");

        let mut zip_plan = HighlightPlan::new();
        zip_plan.add_prefix("100");
        assert_eq!(
            zip_plan.highlight("1000001", "<em>", "</em>"),
            "<em>100</em>0001"
        );
        assert_eq!(zip_plan.highlight("8140100", "<em>", "</em>"), "8140100");

        let mut kana_plan = HighlightPlan::new();
        kana_plan.add_prefix("しぶや");
        assert_eq!(
            kana_plan.highlight("シブヤク", "<em>", "</em>"),
            "<em>シブヤ</em>ク"
        );

        let mut ascii_plan = HighlightPlan::new();
        ascii_plan.add_prefix("mac");
        assert_eq!(
            ascii_plan.highlight("Apple MacBook Pro", "<mark>", "</mark>"),
            "Apple <mark>Mac</mark>Book Pro"
        );
    }

    #[test]
    fn highlight_plan_matches_kanji_bigrams_and_avoids_mid_word_false_positives() {
        let mut bigram_plan = HighlightPlan::new();
        bigram_plan.add_exact_term("財布");
        assert_eq!(
            bigram_plan.highlight("本革長財布", "<em>", "</em>"),
            "本革長<em>財布</em>"
        );

        let mut single_kanji_prefix = HighlightPlan::new();
        single_kanji_prefix.add_prefix("岡");
        assert_eq!(
            single_kanji_prefix.highlight("福岡市城南区", "<em>", "</em>"),
            "福<em>岡</em>市城南区"
        );
        assert_eq!(
            single_kanji_prefix.highlight("岡山県", "<em>", "</em>"),
            "<em>岡</em>山県"
        );

        let mut exact_short = HighlightPlan::new();
        exact_short.add_exact_term("in");
        exact_short.add_exact_term("stock");
        assert_eq!(
            exact_short.highlight("Main Window in Stock", "<em>", "</em>"),
            "Main Window <em>in</em> <em>Stock</em>"
        );
    }

    #[test]
    fn highlight_field_reports_partial_full_none_fully_highlighted_and_escapes_html() {
        let mut plan = HighlightPlan::with_total_query_tokens(2);
        plan.add_group("macbook", ["macbook".to_owned()], None);
        plan.add_group("pro", ["pro".to_owned()], None);

        let full = plan.highlight_field("MacBook Pro", "<em>", "</em>");
        assert_eq!(full.value, "<em>MacBook</em> <em>Pro</em>");
        assert_eq!(full.match_level, HighlightMatchLevel::Full);
        assert_eq!(full.matched_words, vec!["macbook", "pro"]);
        assert_eq!(full.fully_highlighted, Some(true));

        let partial = plan.highlight_field("<b>MacBook & Air</b>", "<em>", "</em>");
        assert_eq!(
            partial.value,
            "&lt;b&gt;<em>MacBook</em> &amp; Air&lt;/b&gt;"
        );
        assert_eq!(partial.match_level, HighlightMatchLevel::Partial);
        assert_eq!(partial.matched_words, vec!["macbook"]);
        assert_eq!(partial.fully_highlighted, Some(false));

        let none = plan.highlight_field("ThinkPad <X1>", "<em>", "</em>");
        assert_eq!(none.value, "ThinkPad &lt;X1&gt;");
        assert_eq!(none.match_level, HighlightMatchLevel::None);
        assert_eq!(none.matched_words, Vec::<String>::new());
        assert_eq!(none.fully_highlighted, None);
    }
}
