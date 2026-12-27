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

use std::collections::{BTreeMap, HashMap, HashSet};

use serde::{Deserialize, Serialize};

use crate::ascii_substring;
use crate::infix::infix_span;
use crate::parts::starts_with_word;
use crate::spelling::spellings_at;
use crate::text::{
    SpannedTokens, TokenRun, is_kanji_char, normalize_text, normalize_with_char_spans,
    tokenize_with_spans,
};
use crate::types::CharSpan;

/// Default opening highlight tag when `Query::highlight_pre_tag` is omitted.
pub const DEFAULT_HIGHLIGHT_PRE_TAG: &str = "<em>";

/// Default closing highlight tag when `Query::highlight_post_tag` is omitted.
pub const DEFAULT_HIGHLIGHT_POST_TAG: &str = "</em>";

/// Default maximum word/token count per snippet when `:N` is omitted in `attributes_to_snippet`.
pub const DEFAULT_SNIPPET_WORDS: usize = 10;

/// Default ellipsis text inserted around truncated snippets when `Query::snippet_ellipsis_text` is omitted.
pub const DEFAULT_SNIPPET_ELLIPSIS_TEXT: &str = "\u{2026}";

/// Parses an Algolia `attributesToSnippet` entry such as `"description:20"` or `"title"` into
/// `(attribute_pattern, max_words)`.
#[must_use]
pub fn parse_snippet_attribute_spec(raw: &str) -> (&str, usize) {
    if let Some((attr, count_str)) = raw.rsplit_once(':')
        && !attr.is_empty()
        && let Ok(count) = count_str.trim().parse::<usize>()
    {
        return (attr, count);
    }
    (raw, DEFAULT_SNIPPET_WORDS)
}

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

/// Structured snippet result for a single string value (Algolia `_snippetResult` leaf).
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct SnippetField {
    /// HTML-escaped truncated snippet with matched spans wrapped in `pre_tag` / `post_tag` and
    /// HTML-escaped ellipsis markers at truncated boundaries.
    pub value: String,
    /// Match coverage level (`"none"`, `"partial"`, or `"full"`).
    pub match_level: HighlightMatchLevel,
}

/// Recursive snippet tree mirroring stored strings, string arrays (`string[]`), and nested JSON
/// objects for Algolia `_snippetResult` parity.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(untagged)]
pub enum SnippetNode {
    /// Snippeted scalar string value.
    Field(SnippetField),
    /// Snippeted array elements.
    Array(Vec<Self>),
    /// Snippeted nested object.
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

fn single_kanji_char(term: &str) -> Option<char> {
    let mut chars = term.chars();
    let first = chars.next()?;
    (chars.next().is_none() && is_kanji_char(first)).then_some(first)
}

/// Terms that matched a query token only in part.
#[derive(Debug, Clone, Default)]
pub(crate) struct PartialMatches {
    /// 引用した漢字一文字は複合語内の一致対象に含めない。
    pub(crate) exact_only: bool,
    /// `Some(allow_prefix)` when the token matched inside compounds as written. The part to highlight
    /// follows from the document text alone, so these terms are not listed one by one.
    pub(crate) infix_prefix: Option<bool>,
    /// Highlight short or purely numeric fragments only in fields that opt in.
    pub(crate) ascii_substring: bool,
    /// Whether a longer term that starts with the token has to end a word behind it.
    pub(crate) only_whole_words: bool,
    /// Matched characters per compound that matched with typos.
    pub(crate) typo_terms: HashMap<String, CharSpan>,
    /// The token joined with its neighbors.
    pub(crate) joined: Vec<JoinedMatch>,
    /// The token as several words.
    pub(crate) split: Vec<SplitMatch>,
}

/// A query token joined with its neighbors.
#[derive(Debug, Clone)]
pub(crate) struct JoinedMatch {
    pub(crate) text: String,
    pub(crate) allow_prefix: bool,
    /// Whether it also matches inside of longer terms.
    pub(crate) is_inside: bool,
}

impl JoinedMatch {
    /// Adds the original byte spans of the parts of `run` that match.
    fn collect_spans(&self, run: &TokenRun, spans: &mut Vec<(usize, usize)>) {
        let chars = self.text.chars().count();
        // One or two kanji match at every place of a run, like its 2-grams do.
        if run.is_kanji && chars <= 2 {
            for (byte_start, _) in run.text.match_indices(self.text.as_str()) {
                let start = run
                    .text
                    .get(..byte_start)
                    .map_or(0, |head| head.chars().count());
                spans.extend(byte_span(run, start, chars));
            }
            return;
        }
        if starts_with_word(&run.text, &self.text, self.allow_prefix) {
            spans.extend(byte_span(run, 0, chars));
        } else if self.is_inside
            && let Some(inside) = infix_span(&run.text, &self.text, self.allow_prefix)
        {
            spans.extend(byte_span(run, inside.start, inside.len));
        }
    }
}

/// A query token that documents have as several words.
#[derive(Debug, Clone)]
pub(crate) struct SplitMatch {
    pub(crate) parts: Vec<String>,
    /// Whether the last part is only the start of a word.
    pub(crate) is_open: bool,
}

impl SplitMatch {
    /// Returns the original byte spans of the parts if `tokens` have them from the run at `start` on.
    fn spans(&self, tokens: &SpannedTokens, start: usize) -> Option<Vec<(usize, usize)>> {
        let places = (start..).zip(&self.parts);
        let mut spans = Vec::with_capacity(self.parts.len());
        for (place, part) in places {
            let is_last = spans.len().saturating_add(1) == self.parts.len();
            let is_open = self.is_open && is_last;
            let spellings = spellings_at(&tokens.spellings, place, |(last_run, _)| *last_run);
            let mut runs =
                (tokens.runs.get(place).into_iter()).chain(spellings.iter().map(|(_, run)| run));
            spans.push(runs.find_map(|run| part_span(run, part, is_open))?);
        }
        Some(spans)
    }
}

/// Returns the original byte span of `part` if it is a term of `run`, or its start if `is_open`.
fn part_span(run: &TokenRun, part: &str, is_open: bool) -> Option<(usize, usize)> {
    let part_chars = part.chars().count();
    if run.text == part || (is_open && run.text.starts_with(part)) {
        return byte_span(run, 0, part_chars);
    }
    // Two kanji also are a term of their own inside of a longer run.
    let is_pair = run.is_kanji && part_chars == 2;
    let head = run.text.split(part).next();
    let head = head.filter(|head| is_pair && head.len() < run.text.len())?;
    byte_span(run, head.chars().count(), part_chars)
}

/// Returns the original byte span of `len` characters of `run` from `start` on.
fn byte_span(run: &TokenRun, start: usize, len: usize) -> Option<(usize, usize)> {
    let last = start.saturating_add(len).checked_sub(1)?;
    let &(orig_start, _) = run.char_spans.get(start)?;
    let &(_, orig_end) = run.char_spans.get(last)?;
    (orig_start < orig_end).then_some((orig_start, orig_end))
}

#[derive(Debug, Clone)]
struct HighlightGroup {
    query_token: String,
    exact_terms: HashSet<String>,
    prefix: Option<PrefixEntry>,
    partial: PartialMatches,
    /// Single-character Kanji terms (from the query token, exact/synonym matches, or prefix)
    /// highlighted at any position inside multi-character Kanji runs.
    single_kanji_chars: Vec<char>,
}

impl HighlightGroup {
    /// Returns the original byte span of the matched part when `run` is a partially matched compound.
    fn partial_match_span(&self, run: &TokenRun) -> Option<(usize, usize)> {
        let typo_span = self.partial.typo_terms.get(run.text.as_str()).copied();
        let span = typo_span
            .or_else(|| {
                self.partial
                    .ascii_substring
                    .then(|| ascii_substring::span(&run.text, &self.query_token))
                    .flatten()
            })
            .or_else(|| infix_span(&run.text, &self.query_token, self.partial.infix_prefix?))?;
        byte_span(run, span.start, span.len)
    }

    /// Collects the spans of all places in `tokens` where the token stands as several words. Returns
    /// whether there is one.
    fn collect_split_spans(&self, tokens: &SpannedTokens, spans: &mut Vec<(usize, usize)>) -> bool {
        let before = spans.len();
        for word in &self.partial.split {
            for start in 0..tokens.runs.len() {
                spans.extend(word.spans(tokens, start).into_iter().flatten());
            }
        }
        spans.len() > before
    }

    /// Collects all matched original byte spans within `run` for this query group.
    fn collect_run_spans(&self, run: &TokenRun, spans: &mut Vec<(usize, usize)>) -> bool {
        let before = spans.len();

        // 1. Whole-run exact / typo / synonym match.
        if self.exact_terms.contains(run.text.as_str())
            && let (Some(&(orig_start, _)), Some(&(_, orig_end))) =
                (run.char_spans.first(), run.char_spans.last())
            && orig_start < orig_end
        {
            spans.push((orig_start, orig_end));
        }

        // 2. Whole-run prefix match (highlight only the matched prefix characters).
        if let Some(ref prefix) = self.prefix
            && prefix.char_len > 0
            && starts_with_word(&run.text, &prefix.term, !self.partial.only_whole_words)
            && let (Some(&(orig_start, _)), Some(&(_, orig_end))) = (
                run.char_spans.first(),
                run.char_spans.get(prefix.char_len.saturating_sub(1)),
            )
            && orig_start < orig_end
        {
            spans.push((orig_start, orig_end));
        }

        // 3. Infix match (highlight only the matched part of the compound). A run that matched as a
        //    whole or by its prefix is not an infix match, even if the token occurs in it again.
        if spans.len() == before
            && let Some(span) = self.partial_match_span(run)
        {
            spans.push(span);
        }

        // 4. The token joined with its neighbors, which matches like a single one.
        for joined in &self.partial.joined {
            joined.collect_spans(run, spans);
        }

        // 5. Indexed Kanji 2-gram matches for Kanji runs of 3+ characters.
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

                if self.exact_terms.contains(bigram)
                    && let (Some(&(orig_start, _)), Some(&(_, orig_end))) = (
                        run.char_spans.get(idx),
                        run.char_spans.get(idx.saturating_add(1)),
                    )
                    && orig_start < orig_end
                {
                    spans.push((orig_start, orig_end));
                }

                if let Some(ref prefix) = self.prefix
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
                }
            }
        }

        // 6. Single-character Kanji matches at any position inside Kanji runs
        //    (e.g., `"駅"` highlights `"東京<em>駅</em>"`, `"御茶ノ水<em>駅</em>"`, `"渋谷<em>駅</em>"`).
        if run.is_kanji && !self.single_kanji_chars.is_empty() {
            for (ch_idx, ch) in run.text.chars().enumerate() {
                if self.single_kanji_chars.contains(&ch)
                    && let Some(&(orig_start, orig_end)) = run.char_spans.get(ch_idx)
                    && orig_start < orig_end
                {
                    spans.push((orig_start, orig_end));
                }
            }
        }

        spans.len() > before
    }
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
/// - Infix matches highlight only the matched part of the compound (e.g. `"カップ"` on
///   `"マグカップ"` -> `"マグ<em>カップ</em>"`).
#[derive(Debug, Clone, Default)]
pub(crate) struct HighlightPlan {
    // 同じ語でも出現位置で一致候補が変わるため、グループ数と検索語の種類数は一致しない。
    total_query_tokens: usize,
    groups: Vec<HighlightGroup>,
}

/// Merged match spans, matched query tokens, and whether the spans cover every token.
type SpanAnalysis = (Vec<(usize, usize)>, Vec<String>, bool);

impl HighlightPlan {
    /// Creates an empty highlight plan.
    #[cfg(test)]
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

    /// Appends a per-query-token match group (exact/typo/synonym terms, optional trailing prefix,
    /// and the matched characters of partially matched compounds).
    pub(crate) fn add_group(
        &mut self,
        query_token: &str,
        exact_terms: impl IntoIterator<Item = String>,
        prefix: Option<&str>,
        partial: PartialMatches,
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
        let has_partial = partial.infix_prefix.is_some()
            || partial.ascii_substring
            || !partial.typo_terms.is_empty()
            || !partial.joined.is_empty()
            || !partial.split.is_empty();
        if exact_set.is_empty() && prefix_entry.is_none() && !has_partial {
            return;
        }
        let mut single_kanji_chars = Vec::new();
        let mut push_kanji = |term: &str| {
            if let Some(ch) = single_kanji_char(term)
                && !single_kanji_chars.contains(&ch)
            {
                single_kanji_chars.push(ch);
            }
        };
        if !partial.exact_only {
            push_kanji(&norm_token);
            for term in &exact_set {
                push_kanji(term);
            }
            if let Some(ref p) = prefix_entry {
                push_kanji(&p.term);
            }
        }
        self.groups.push(HighlightGroup {
            query_token: norm_token,
            exact_terms: exact_set,
            prefix: prefix_entry,
            partial,
            single_kanji_chars,
        });
    }

    /// Registers a standalone full-token normalized term (convenience helper for unit tests).
    #[cfg(test)]
    pub(crate) fn add_exact_term(&mut self, term: &str) {
        self.add_group(term, [term.to_owned()], None, PartialMatches::default());
    }

    /// Registers a standalone trailing-token normalized prefix (convenience helper for unit tests).
    #[cfg(test)]
    pub(crate) fn add_prefix(&mut self, prefix: &str) {
        self.add_group(
            prefix,
            std::iter::empty(),
            Some(prefix),
            PartialMatches::default(),
        );
    }

    /// Returns `true` when no highlight targets were registered.
    #[must_use]
    pub(crate) const fn is_empty(&self) -> bool {
        self.groups.is_empty()
    }

    /// Highlights `original` for both result formats while analyzing it only once: the unescaped
    /// text of `SearchHit::highlights` and the field returned by [`Self::highlight_field`].
    #[must_use]
    pub(crate) fn highlight_text_and_field(
        &self,
        original: &str,
        pre_tag: &str,
        post_tag: &str,
    ) -> (String, HighlightField) {
        let analysis = self.analyze_spans(original);
        let text = render_merged_spans(original, &analysis.0, pre_tag, post_tag, false);
        (
            text,
            self.render_field(original, analysis, pre_tag, post_tag),
        )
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
        self.render_field(original, self.analyze_spans(original), pre_tag, post_tag)
    }

    const fn match_level(&self, matched_tokens: usize) -> HighlightMatchLevel {
        if matched_tokens == 0 {
            HighlightMatchLevel::None
        } else if matched_tokens == self.total_query_tokens {
            HighlightMatchLevel::Full
        } else {
            HighlightMatchLevel::Partial
        }
    }

    fn render_field(
        &self,
        original: &str,
        (merged, matched_words, fully_highlighted): SpanAnalysis,
        pre_tag: &str,
        post_tag: &str,
    ) -> HighlightField {
        let match_level = self.match_level(matched_words.len());
        HighlightField {
            value: render_merged_spans(original, &merged, pre_tag, post_tag, true),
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

    /// Extracts an HTML-escaped, match-centered snippet of at most `max_words` tokens from
    /// `original` (Algolia `_snippetResult` parity).
    #[must_use]
    pub(crate) fn snippet_field(
        &self,
        original: &str,
        max_words: usize,
        pre_tag: &str,
        post_tag: &str,
        ellipsis: &str,
    ) -> SnippetField {
        if original.is_empty() {
            return SnippetField {
                value: String::new(),
                match_level: HighlightMatchLevel::None,
            };
        }

        let tokens = tokenize_with_spans(original);
        let runs = &tokens.runs;
        let (merged, matched_words, _) = if self.is_empty() {
            (Vec::new(), Vec::new(), false)
        } else {
            self.analyze_spans_of_tokens(&tokens)
        };
        let match_level = self.match_level(matched_words.len());

        if max_words == 0 {
            return SnippetField {
                value: if runs.is_empty() {
                    String::new()
                } else {
                    escape_html(ellipsis)
                },
                match_level,
            };
        }

        if runs.len() <= max_words {
            let value = render_merged_spans(original, &merged, pre_tag, post_tag, true);
            return SnippetField { value, match_level };
        }

        let run_bounds: Vec<(usize, usize)> = runs
            .iter()
            .map(|r| {
                let start = r.char_spans.first().map_or(0, |&(s, _)| s);
                let end = r.char_spans.last().map_or(start, |&(_, e)| e);
                (start, end)
            })
            .collect();

        let (win_start, win_end) = select_snippet_window(&run_bounds, &merged, max_words);

        let slice_start = if win_start == 0 {
            0
        } else {
            run_bounds.get(win_start).map_or(0, |&(s, _)| s)
        };
        let slice_end = if win_end >= run_bounds.len() {
            original.len()
        } else {
            run_bounds
                .get(win_end.saturating_sub(1))
                .map_or(original.len(), |&(_, e)| e)
        };

        let slice_text = original.get(slice_start..slice_end).unwrap_or("");
        let clipped: Vec<(usize, usize)> = merged
            .iter()
            .filter_map(|&(s, e)| {
                let cs = s.max(slice_start);
                let ce = e.min(slice_end);
                (cs < ce).then_some((
                    cs.saturating_sub(slice_start),
                    ce.saturating_sub(slice_start),
                ))
            })
            .collect();

        let body = render_merged_spans(slice_text, &clipped, pre_tag, post_tag, true);
        let esc_ellipsis = escape_html(ellipsis);
        let need_leading = win_start > 0 && !esc_ellipsis.is_empty();
        let need_trailing = win_end < run_bounds.len() && !esc_ellipsis.is_empty();

        let mut value = String::with_capacity(
            body.len()
                .saturating_add(esc_ellipsis.len().saturating_mul(2)),
        );
        if need_leading {
            value.push_str(&esc_ellipsis);
        }
        value.push_str(&body);
        if need_trailing {
            value.push_str(&esc_ellipsis);
        }

        SnippetField { value, match_level }
    }

    /// Recursively extracts snippets for a stored JSON value (`string`, `string[]`, or nested object).
    #[must_use]
    pub(crate) fn snippet_json_value(
        &self,
        value: &serde_json::Value,
        max_words: usize,
        pre_tag: &str,
        post_tag: &str,
        ellipsis: &str,
    ) -> Option<SnippetNode> {
        match value {
            serde_json::Value::String(s) => Some(SnippetNode::Field(
                self.snippet_field(s, max_words, pre_tag, post_tag, ellipsis),
            )),
            serde_json::Value::Array(items) => {
                let mut out = Vec::with_capacity(items.len());
                for item in items {
                    if let Some(node) =
                        self.snippet_json_value(item, max_words, pre_tag, post_tag, ellipsis)
                    {
                        out.push(node);
                    }
                }
                (!out.is_empty()).then_some(SnippetNode::Array(out))
            }
            serde_json::Value::Object(map) => {
                let mut out = BTreeMap::new();
                for (k, v) in map {
                    if let Some(node) =
                        self.snippet_json_value(v, max_words, pre_tag, post_tag, ellipsis)
                    {
                        out.insert(k.clone(), node);
                    }
                }
                (!out.is_empty()).then_some(SnippetNode::Object(out))
            }
            serde_json::Value::Null | serde_json::Value::Bool(_) | serde_json::Value::Number(_) => {
                None
            }
        }
    }

    fn analyze_spans(&self, original: &str) -> SpanAnalysis {
        if original.is_empty() || self.is_empty() {
            return (Vec::new(), Vec::new(), false);
        }
        self.analyze_spans_of_tokens(&tokenize_with_spans(original))
    }

    fn analyze_spans_of_tokens(&self, tokens: &SpannedTokens) -> SpanAnalysis {
        let mut spans: Vec<(usize, usize)> = Vec::new();
        let mut matched_groups = vec![false; self.groups.len()];

        let spellings = tokens.spellings.iter().map(|(_, run)| run);
        for run in tokens.runs.iter().chain(spellings) {
            for (g_idx, group) in self.groups.iter().enumerate() {
                if group.collect_run_spans(run, &mut spans)
                    && let Some(slot) = matched_groups.get_mut(g_idx)
                {
                    *slot = true;
                }
            }
        }

        for (group, matched) in self.groups.iter().zip(&mut matched_groups) {
            *matched |= group.collect_split_spans(tokens, &mut spans);
        }

        let merged = merge_spans(spans);

        let mut seen_words = HashSet::new();
        let mut matched_words = Vec::new();
        for (group, &matched) in self.groups.iter().zip(matched_groups.iter()) {
            if matched && seen_words.insert(group.query_token.as_str()) {
                matched_words.push(group.query_token.clone());
            }
        }

        let fully_highlighted = !tokens.runs.is_empty()
            && !merged.is_empty()
            && tokens.runs.iter().all(|run| {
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

/// Selects a `max_words`-token window over `run_bounds` that maximizes matched-token coverage and
/// places the first match in the window near one-third of the window width for balanced context.
fn select_snippet_window(
    run_bounds: &[(usize, usize)],
    merged_spans: &[(usize, usize)],
    max_words: usize,
) -> (usize, usize) {
    let total = run_bounds.len();
    if total <= max_words || max_words == 0 {
        return (0, total.min(max_words));
    }
    if merged_spans.is_empty() {
        return (0, max_words);
    }

    let mut run_matched = Vec::with_capacity(total);
    let mut prefix_sum = Vec::with_capacity(total.saturating_add(1));
    prefix_sum.push(0_usize);
    let mut acc = 0_usize;
    for &(rs, re) in run_bounds {
        let matched = merged_spans.iter().any(|&(ms, me)| ms < re && me > rs);
        run_matched.push(matched);
        if matched {
            acc = acc.saturating_add(1);
        }
        prefix_sum.push(acc);
    }

    if acc == 0 {
        return (0, max_words);
    }

    let target_offset = max_words / 3;
    let max_start = total.saturating_sub(max_words);
    let mut best_start = 0_usize;
    let mut best_count = 0_usize;
    let mut best_dist = usize::MAX;

    for start in 0..=max_start {
        let end = start.saturating_add(max_words);
        let count = prefix_sum
            .get(end)
            .copied()
            .unwrap_or(0)
            .saturating_sub(prefix_sum.get(start).copied().unwrap_or(0));
        if count == 0 {
            continue;
        }
        let first_rel = run_matched
            .get(start..end)
            .and_then(|slice| slice.iter().position(|&m| m))
            .unwrap_or(0);
        let dist = first_rel.abs_diff(target_offset);
        if count > best_count || (count == best_count && dist < best_dist) {
            best_count = count;
            best_dist = dist;
            best_start = start;
        }
    }

    (best_start, best_start.saturating_add(max_words))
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

    impl HighlightPlan {
        fn highlight(&self, original: &str, pre_tag: &str, post_tag: &str) -> String {
            self.highlight_text_and_field(original, pre_tag, post_tag).0
        }
    }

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
    fn highlight_plan_highlights_single_kanji_anywhere_in_kanji_runs() {
        let mut station_plan = HighlightPlan::with_total_query_tokens(1);
        station_plan.add_group(
            "駅",
            ["station".to_owned()],
            None,
            PartialMatches::default(),
        );
        assert_eq!(
            station_plan.highlight("東京駅", "<em>", "</em>"),
            "東京<em>駅</em>"
        );
        assert_eq!(
            station_plan.highlight("御茶ノ水駅", "<em>", "</em>"),
            "御茶ノ水<em>駅</em>"
        );
        assert_eq!(
            station_plan.highlight("渋谷駅", "<em>", "</em>"),
            "渋谷<em>駅</em>"
        );
        assert_eq!(
            station_plan.highlight("羽田空港第1ビル駅", "<em>", "</em>"),
            "羽田空港第1ビル<em>駅</em>"
        );
        assert_eq!(
            station_plan.highlight("Ochanomizu Station", "<em>", "</em>"),
            "Ochanomizu <em>Station</em>"
        );

        let mut tokyo_station = HighlightPlan::with_total_query_tokens(2);
        tokyo_station.add_group("東京", ["東京".to_owned()], None, PartialMatches::default());
        tokyo_station.add_group(
            "駅",
            ["station".to_owned()],
            None,
            PartialMatches::default(),
        );
        let field = tokyo_station.highlight_field("東京駅", "<em>", "</em>");
        assert_eq!(field.value, "<em>東京駅</em>");
        assert_eq!(field.match_level, HighlightMatchLevel::Full);
        assert_eq!(field.matched_words, vec!["東京", "駅"]);
        assert_eq!(field.fully_highlighted, Some(true));

        let mut syn_station = HighlightPlan::new();
        syn_station.add_group(
            "station",
            ["station".to_owned(), "駅".to_owned()],
            None,
            PartialMatches::default(),
        );
        assert_eq!(
            syn_station.highlight("渋谷駅", "<em>", "</em>"),
            "渋谷<em>駅</em>"
        );

        let mut fukuoka = HighlightPlan::new();
        fukuoka.add_prefix("岡");
        assert_eq!(fukuoka.highlight("福岡", "<em>", "</em>"), "福<em>岡</em>");

        // Non-single-kanji queries must NOT highlight partial kanji or kana characters.
        let mut multi_kanji = HighlightPlan::new();
        multi_kanji.add_exact_term("東京");
        assert_eq!(multi_kanji.highlight("京都", "<em>", "</em>"), "京都");

        let mut single_kana = HighlightPlan::new();
        single_kana.add_exact_term("の");
        assert_eq!(
            single_kana.highlight("おちゃのみず", "<em>", "</em>"),
            "おちゃのみず"
        );
    }

    #[test]
    fn highlight_field_reports_partial_full_none_fully_highlighted_and_escapes_html() {
        let mut plan = HighlightPlan::with_total_query_tokens(2);
        plan.add_group(
            "macbook",
            ["macbook".to_owned()],
            None,
            PartialMatches::default(),
        );
        plan.add_group("pro", ["pro".to_owned()], None, PartialMatches::default());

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

    #[test]
    fn snippet_field_centers_matches_handles_japanese_and_escapes_html() {
        let mut plan = HighlightPlan::with_total_query_tokens(1);
        plan.add_group(
            "macbook",
            ["macbook".to_owned()],
            None,
            PartialMatches::default(),
        );

        let long_en = "One two three four five six <b>MacBook & Pro</b> seven eight nine ten";
        let snip = plan.snippet_field(long_en, 5, "<em>", "</em>", "...");
        assert_eq!(snip.match_level, HighlightMatchLevel::Full);
        assert!(snip.value.starts_with("..."));
        assert!(snip.value.ends_with("..."));
        assert!(snip.value.contains("<em>MacBook</em>"));
        assert!(!snip.value.contains("<b>"));
        assert!(snip.value.contains("&amp;"));

        let short_en = "Apple <MacBook>";
        let full_snip = plan.snippet_field(short_en, 10, "<em>", "</em>", "...");
        assert_eq!(full_snip.value, "Apple &lt;<em>MacBook</em>&gt;");
        assert_eq!(full_snip.match_level, HighlightMatchLevel::Full);

        // XSS-safe ellipsis text escaping
        let xss_snip = plan.snippet_field(long_en, 3, "<em>", "</em>", "<script>");
        assert!(xss_snip.value.starts_with("&lt;script&gt;"));
        assert!(!xss_snip.value.contains("<script>"));

        // Japanese snippet with kana folding
        let mut ja_plan = HighlightPlan::with_total_query_tokens(1);
        ja_plan.add_group(
            "まぐかっぷ",
            ["まぐかっぷ".to_owned()],
            None,
            PartialMatches::default(),
        );
        let ja_text = "毎日 コーヒータイム 彩る 高品質 陶器 マグカップ 保温性 優れています";
        let ja_snip = ja_plan.snippet_field(ja_text, 4, "<mark>", "</mark>", "…");
        assert_eq!(ja_snip.match_level, HighlightMatchLevel::Full);
        assert!(ja_snip.value.contains("<mark>マグカップ</mark>"));
        assert!(ja_snip.value.contains('…'));
    }

    #[test]
    fn parses_snippet_attribute_specs() {
        assert_eq!(
            parse_snippet_attribute_spec("description:20"),
            ("description", 20)
        );
        assert_eq!(
            parse_snippet_attribute_spec("title"),
            ("title", DEFAULT_SNIPPET_WORDS)
        );
        assert_eq!(
            parse_snippet_attribute_spec("author.bio:15"),
            ("author.bio", 15)
        );
        assert_eq!(parse_snippet_attribute_spec("*:12"), ("*", 12));
    }
}
