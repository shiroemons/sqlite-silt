#![forbid(unsafe_code)]
//! UTF-8 safe match highlighting over normalized Japanese and ASCII text.
//!
//! Maps matched normalized terms (exact, prefix, typo-expanded, or synonym) back onto original
//! character byte spans so queries such as `"まぐかっぷ"` highlight `"マグカップ"` and
//! `"mabcook"` (typo -> `"macbook"`) highlights `"MacBook"`.

use crate::text::normalize_text;

/// Default opening highlight tag when `Query::highlight_pre_tag` is omitted.
pub const DEFAULT_HIGHLIGHT_PRE_TAG: &str = "<em>";

/// Default closing highlight tag when `Query::highlight_post_tag` is omitted.
pub const DEFAULT_HIGHLIGHT_POST_TAG: &str = "</em>";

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

    // Build normalized string alongside a per-byte mapping back to original UTF-8 character spans.
    let mut norm_str = String::with_capacity(original.len());
    let mut norm_byte_to_orig_span: Vec<(usize, usize)> = Vec::with_capacity(original.len());

    let mut orig_iter = original.char_indices().peekable();
    while let Some((orig_start, ch)) = orig_iter.next() {
        let orig_end = orig_iter
            .peek()
            .map_or(original.len(), |&(next_start, _)| next_start);
        let mut buf = [0_u8; 4];
        let ch_str = ch.encode_utf8(&mut buf);
        let norm_piece = normalize_text(ch_str);
        if norm_piece.is_empty() {
            continue;
        }
        norm_str.push_str(&norm_piece);
        for _ in 0..norm_piece.len() {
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
}
