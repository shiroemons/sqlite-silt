#![forbid(unsafe_code)]
//! UTF-8 safe match highlighting over normalized Japanese and ASCII text.
//!
//! Maps matched normalized terms (exact, prefix, typo-expanded, or synonym) back onto original
//! character byte spans so queries such as `"まぐかっぷ"` highlight `"マグカップ"`,
//! `"mabcook"` (typo -> `"macbook"`) highlights `"MacBook"`, and prefix queries such as
//! `"福岡市"` highlight `"<em>福岡市</em>城南区"` rather than the entire expanded token.

use std::collections::HashSet;

use crate::text::{normalize_text, normalize_with_char_spans, tokenize_with_spans};

/// Default opening highlight tag when `Query::highlight_pre_tag` is omitted.
pub const DEFAULT_HIGHLIGHT_PRE_TAG: &str = "<em>";

/// Default closing highlight tag when `Query::highlight_post_tag` is omitted.
pub const DEFAULT_HIGHLIGHT_POST_TAG: &str = "</em>";

#[derive(Debug, Clone)]
struct PrefixEntry {
    term: String,
    char_len: usize,
}

/// Precomputed token-aware highlight plan derived once per query from expanded match groups.
///
/// Separates full-token matches (`Exact`, `Typo1`, `Typo2`, `Synonym`) from trailing-token
/// `Prefix` matches so:
/// - Prefix matches highlight only the matched prefix length inside matching tokens (e.g.
///   `"福岡市"` on `"福岡市城南区"` -> `"<em>福岡市</em>城南区"`, `"100"` on `"1000001"` ->
///   `"<em>100</em>0001"`).
/// - Short non-prefix tokens do not highlight unrelated substrings inside other tokens (e.g.
///   `"10"` does not highlight inside `"8140100"`).
/// - Kanji runs of 3+ characters also match indexed 2-grams identically to `tokenize_document`.
#[derive(Debug, Clone, Default)]
pub(crate) struct HighlightPlan {
    exact_terms: HashSet<String>,
    prefixes: Vec<PrefixEntry>,
}

impl HighlightPlan {
    /// Creates an empty highlight plan.
    #[must_use]
    pub(crate) fn new() -> Self {
        Self::default()
    }

    /// Registers a full-token normalized term (exact, typo-expanded, or synonym match).
    pub(crate) fn add_exact_term(&mut self, term: &str) {
        let norm = normalize_text(term);
        if !norm.is_empty() {
            self.exact_terms.insert(norm);
        }
    }

    /// Registers a trailing-token normalized prefix (only the prefix itself is highlighted).
    pub(crate) fn add_prefix(&mut self, prefix: &str) {
        let norm = normalize_text(prefix);
        if norm.is_empty() || self.prefixes.iter().any(|p| p.term == norm) {
            return;
        }
        let char_len = norm.chars().count();
        self.prefixes.push(PrefixEntry {
            term: norm,
            char_len,
        });
    }

    /// Returns `true` when no highlight targets were registered.
    #[must_use]
    pub(crate) fn is_empty(&self) -> bool {
        self.exact_terms.is_empty() && self.prefixes.is_empty()
    }

    /// Highlights matched tokens and prefixes inside `original`, wrapping merged spans with
    /// `pre_tag` and `post_tag`.
    #[must_use]
    pub(crate) fn highlight(&self, original: &str, pre_tag: &str, post_tag: &str) -> String {
        if original.is_empty() || self.is_empty() {
            return original.to_owned();
        }

        let runs = tokenize_with_spans(original);
        let mut spans: Vec<(usize, usize)> = Vec::new();

        for run in &runs {
            // 1. Whole-run exact / typo / synonym match.
            if self.exact_terms.contains(run.text.as_str())
                && let (Some(&(orig_start, _)), Some(&(_, orig_end))) =
                    (run.char_spans.first(), run.char_spans.last())
                && orig_start < orig_end
            {
                spans.push((orig_start, orig_end));
            }

            // 2. Whole-run prefix match (highlight only the matched prefix characters).
            for prefix in &self.prefixes {
                if prefix.char_len > 0
                    && run.text.starts_with(prefix.term.as_str())
                    && let (Some(&(orig_start, _)), Some(&(_, orig_end))) = (
                        run.char_spans.first(),
                        run.char_spans.get(prefix.char_len.saturating_sub(1)),
                    )
                    && orig_start < orig_end
                {
                    spans.push((orig_start, orig_end));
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

                    if self.exact_terms.contains(bigram)
                        && let (Some(&(orig_start, _)), Some(&(_, orig_end))) = (
                            run.char_spans.get(idx),
                            run.char_spans.get(idx.saturating_add(1)),
                        )
                        && orig_start < orig_end
                    {
                        spans.push((orig_start, orig_end));
                    }

                    for prefix in &self.prefixes {
                        if prefix.char_len > 0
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
            }
        }

        merge_and_render_spans(original, spans, pre_tag, post_tag)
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
    if original.is_empty() || matched_terms.is_empty() {
        return original.to_owned();
    }

    let norm_chars = normalize_with_char_spans(original);
    if norm_chars.is_empty() {
        return original.to_owned();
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
        return original.to_owned();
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

    merge_and_render_spans(original, spans, pre_tag, post_tag)
}

fn merge_and_render_spans(
    original: &str,
    mut spans: Vec<(usize, usize)>,
    pre_tag: &str,
    post_tag: &str,
) -> String {
    if spans.is_empty() {
        return original.to_owned();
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

    let extra = merged
        .len()
        .saturating_mul(pre_tag.len().saturating_add(post_tag.len()));
    let mut out = String::with_capacity(original.len().saturating_add(extra));
    let mut cursor = 0_usize;
    for (start, end) in merged {
        if let Some(prefix) = original.get(cursor..start) {
            out.push_str(prefix);
        }
        out.push_str(pre_tag);
        if let Some(matched_slice) = original.get(start..end) {
            out.push_str(matched_slice);
        }
        out.push_str(post_tag);
        cursor = end;
    }
    if let Some(tail) = original.get(cursor..) {
        out.push_str(tail);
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
}
