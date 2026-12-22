#![forbid(unsafe_code)]
//! Deterministic Japanese + ASCII text normalization, tokenization, and edit distance.

use unicode_normalization::UnicodeNormalization;
use unicode_normalization::char::canonical_combining_class;

/// Character class used by the `ja_en_default` tokenizer.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum CharClass {
    AsciiAlnum,
    Hiragana,
    Kanji,
    OtherAlnum,
    Delimiter,
}

/// Normalizes input text according to `ja_en_default`:
/// - Unicode NFKC normalization (folds full-width ASCII, half-width Katakana, compatibility forms)
/// - Lowercase folding
/// - Katakana (`ァ..=ヶ`) to Hiragana (`ぁ..=ゖ`) folding
#[must_use]
pub fn normalize_text(input: &str) -> String {
    let mut out = String::with_capacity(input.len());
    for ch in input.nfkc() {
        for lower in ch.to_lowercase() {
            out.push(fold_katakana_to_hiragana(lower));
        }
    }
    out
}

/// Folds standard Katakana codepoints (`U+30A1..=U+30F6`) to Hiragana (`U+3041..=U+3096`).
#[must_use]
pub const fn fold_katakana_to_hiragana(ch: char) -> char {
    let code = ch as u32;
    if code >= 0x30A1 && code <= 0x30F6 {
        let shifted = code.saturating_sub(0x60);
        if let Some(hira) = char::from_u32(shifted) {
            return hira;
        }
    }
    ch
}

/// Returns `true` for normalized kana (Hiragana after Katakana folding, or the long vowel mark `ー`).
pub(crate) const fn is_kana_char(ch: char) -> bool {
    matches!(ch, '\u{3041}'..='\u{3096}' | '\u{30FC}')
}

/// Returns `true` for CJK ideographs and `々` treated as Kanji by `ja_en_default`.
pub(crate) const fn is_kanji_char(ch: char) -> bool {
    matches!(
        ch,
        '\u{4E00}'..='\u{9FFF}'
            | '\u{3400}'..='\u{4DBF}'
            | '\u{F900}'..='\u{FAFF}'
            | '\u{3005}'
    )
}

fn classify_char(ch: char) -> CharClass {
    if ch.is_ascii_lowercase() || ch.is_ascii_digit() {
        CharClass::AsciiAlnum
    } else if is_kana_char(ch) {
        CharClass::Hiragana
    } else if is_kanji_char(ch) {
        CharClass::Kanji
    } else if ch.is_alphanumeric() {
        CharClass::OtherAlnum
    } else {
        CharClass::Delimiter
    }
}

const fn is_ascii_connector(ch: char) -> bool {
    matches!(ch, '-' | '_')
}

/// Tokenizes normalized text into character-class runs, optionally adding CJK 2-grams
/// for Kanji runs of 3 or more characters (used during document indexing).
fn tokenize_inner(input: &str, emit_kanji_bigrams: bool) -> Vec<String> {
    let normalized = normalize_text(input);
    let chars: Vec<char> = normalized.chars().collect();
    let mut tokens = Vec::new();
    let mut i = 0_usize;

    while let Some(&ch) = chars.get(i) {
        let class = classify_char(ch);
        if class == CharClass::Delimiter {
            i = i.saturating_add(1);
            continue;
        }

        let start = i;
        i = i.saturating_add(1);
        while let Some(&next) = chars.get(i) {
            let next_class = classify_char(next);
            if next_class == class {
                i = i.saturating_add(1);
                continue;
            }
            // Keep internal `-` or `_` inside ASCII/alphanumeric model numbers (e.g. `wh-1000xm5`).
            if class == CharClass::AsciiAlnum
                && is_ascii_connector(next)
                && chars
                    .get(i.saturating_add(1))
                    .is_some_and(|&after| classify_char(after) == CharClass::AsciiAlnum)
            {
                i = i.saturating_add(1);
                continue;
            }
            break;
        }

        if let Some(slice) = chars.get(start..i) {
            let run: String = slice.iter().collect();
            tokens.push(run);

            if emit_kanji_bigrams && class == CharClass::Kanji && slice.len() >= 3 {
                for pair in slice.windows(2) {
                    let bigram: String = pair.iter().collect();
                    tokens.push(bigram);
                }
            }
        }
    }

    tokens
}

/// A normalized character-class token run together with original UTF-8 byte spans per character.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct TokenRun {
    pub(crate) text: String,
    pub(crate) char_spans: Vec<(usize, usize)>,
    pub(crate) is_kanji: bool,
}

/// Returns `true` when `ch` can combine with the preceding character under Unicode NFKC
/// (combining marks, half-width Katakana voiced/semi-voiced marks `ﾞ`/`ﾟ`, or Hangul Jamo V/T).
fn attaches_to_prev_nfkc_cluster(ch: char) -> bool {
    if matches!(ch, '\u{FF9E}' | '\u{FF9F}' | '\u{1161}'..='\u{1175}' | '\u{11A8}'..='\u{11C2}') {
        return true;
    }
    if canonical_combining_class(ch) != 0 {
        return true;
    }
    ch.nfkd()
        .next()
        .is_some_and(|first| canonical_combining_class(first) != 0)
}

/// Normalizes `input` identically to [`normalize_text`] while recording the original UTF-8 byte
/// span `(orig_start, orig_end)` for every emitted normalized character.
///
/// Groups combining sequences (such as half-width Katakana `ｸﾞ` or NFD `か\u{3099}`) before
/// applying NFKC so voiced/accented characters compose identically to whole-string normalization.
#[must_use]
pub(crate) fn normalize_with_char_spans(input: &str) -> Vec<(char, usize, usize)> {
    let mut out = Vec::with_capacity(input.len());
    let mut iter = input.char_indices().peekable();

    while let Some((cluster_start, _)) = iter.next() {
        let mut cluster_end = iter
            .peek()
            .map_or(input.len(), |&(next_start, _)| next_start);

        while let Some(&(_, next_ch)) = iter.peek() {
            if !attaches_to_prev_nfkc_cluster(next_ch) {
                break;
            }
            let _ = iter.next();
            cluster_end = iter
                .peek()
                .map_or(input.len(), |&(after_start, _)| after_start);
        }

        if let Some(cluster_slice) = input.get(cluster_start..cluster_end) {
            let norm_piece = normalize_text(cluster_slice);
            for norm_ch in norm_piece.chars() {
                out.push((norm_ch, cluster_start, cluster_end));
            }
        }
    }

    out
}

/// Tokenizes `input` into character-class runs matching [`tokenize_document`], preserving each
/// normalized character's byte span in `input` for accurate match highlighting.
#[must_use]
pub(crate) fn tokenize_with_spans(input: &str) -> Vec<TokenRun> {
    let norm_chars = normalize_with_char_spans(input);
    let mut runs = Vec::new();
    let mut i = 0_usize;

    while let Some(&(ch, _, _)) = norm_chars.get(i) {
        let class = classify_char(ch);
        if class == CharClass::Delimiter {
            i = i.saturating_add(1);
            continue;
        }

        let start = i;
        i = i.saturating_add(1);
        while let Some(&(next, _, _)) = norm_chars.get(i) {
            let next_class = classify_char(next);
            if next_class == class {
                i = i.saturating_add(1);
                continue;
            }
            if class == CharClass::AsciiAlnum
                && is_ascii_connector(next)
                && norm_chars
                    .get(i.saturating_add(1))
                    .is_some_and(|&(after, _, _)| classify_char(after) == CharClass::AsciiAlnum)
            {
                i = i.saturating_add(1);
                continue;
            }
            break;
        }

        if let Some(slice) = norm_chars.get(start..i) {
            let mut text = String::with_capacity(slice.len());
            let mut char_spans = Vec::with_capacity(slice.len());
            for &(c, orig_start, orig_end) in slice {
                text.push(c);
                char_spans.push((orig_start, orig_end));
            }
            runs.push(TokenRun {
                text,
                char_spans,
                is_kanji: class == CharClass::Kanji,
            });
        }
    }

    runs
}

/// Tokenizes document text for indexing together with zero-based token run positions.
///
/// Each character-class run increments the position counter by `1`; Kanji 2-grams derived from
/// 3+ character Kanji runs share their parent run's position so exact phrase search matches
/// adjacent words seamlessly across both English and Japanese text.
#[must_use]
pub fn tokenize_document_with_positions(input: &str) -> Vec<(String, u32)> {
    let normalized = normalize_text(input);
    let chars: Vec<char> = normalized.chars().collect();
    let mut tokens = Vec::new();
    let mut i = 0_usize;
    let mut pos = 0_u32;

    while let Some(&ch) = chars.get(i) {
        let class = classify_char(ch);
        if class == CharClass::Delimiter {
            i = i.saturating_add(1);
            continue;
        }

        let start = i;
        i = i.saturating_add(1);
        while let Some(&next) = chars.get(i) {
            let next_class = classify_char(next);
            if next_class == class {
                i = i.saturating_add(1);
                continue;
            }
            if class == CharClass::AsciiAlnum
                && is_ascii_connector(next)
                && chars
                    .get(i.saturating_add(1))
                    .is_some_and(|&after| classify_char(after) == CharClass::AsciiAlnum)
            {
                i = i.saturating_add(1);
                continue;
            }
            break;
        }

        if let Some(slice) = chars.get(start..i) {
            let run: String = slice.iter().collect();
            tokens.push((run, pos));

            if class == CharClass::Kanji && slice.len() >= 3 {
                for pair in slice.windows(2) {
                    let bigram: String = pair.iter().collect();
                    tokens.push((bigram, pos));
                }
            }
            pos = pos.saturating_add(1);
        }
    }

    tokens
}

/// Checks whether `text` contains the exact consecutive normalized token `phrase` when tokenized
/// identically to [`tokenize_document_with_positions`].
#[must_use]
pub fn text_contains_exact_phrase(text: &str, phrase: &[String]) -> bool {
    if phrase.is_empty() {
        return false;
    }
    let positioned = tokenize_document_with_positions(text);
    if positioned.is_empty() {
        return false;
    }
    let Some(first_term) = phrase.first() else {
        return false;
    };
    if phrase.len() == 1 {
        return positioned.iter().any(|(t, _)| t == first_term);
    }

    for (tok, start_pos) in &positioned {
        if tok != first_term {
            continue;
        }
        let mut all_match = true;
        for (offset, target_tok) in phrase.iter().enumerate().skip(1) {
            let Ok(off_u32) = u32::try_from(offset) else {
                all_match = false;
                break;
            };
            let Some(need_pos) = start_pos.checked_add(off_u32) else {
                all_match = false;
                break;
            };
            if !positioned
                .iter()
                .any(|(t, p)| *p == need_pos && t == target_tok)
            {
                all_match = false;
                break;
            }
        }
        if all_match {
            return true;
        }
    }
    false
}

/// Single positive token produced by [`parse_advanced_query`].
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct QueryTokenSpec {
    /// Normalized query token string.
    pub text: String,
    /// When `true`, typo tolerance and prefix expansion are disabled for this token (quoted term/phrase).
    pub exact_only: bool,
    /// When `true`, this token originated inside a quoted phrase.
    pub from_phrase: bool,
}

/// Parsed representation of a query string with Algolia `advancedSyntax` enabled (`"phrase"` and `-term`).
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct ParsedAdvancedQuery {
    /// Positive query tokens (including tokens from positive quoted phrases for scoring & highlighting).
    pub positive_tokens: Vec<QueryTokenSpec>,
    /// Required exact multi-token phrases (`len >= 2`).
    pub phrases: Vec<Vec<String>>,
    /// Single-token `-term` exclusions.
    pub excluded_tokens: Vec<String>,
    /// Multi-token `-"exact phrase"` exclusions (`len >= 2`).
    pub excluded_phrases: Vec<Vec<String>>,
}

/// Parses `input` according to Algolia `advancedSyntax`:
/// - `"exact phrase"` requires exact consecutive token order within a single text field.
/// - `"word"` requires exact matching (disabling typo & prefix expansion for that token).
/// - `-term` excludes documents matching `term` (only when `-` starts a whitespace-delimited token,
///   preserving hyphens inside model numbers such as `WH-1000XM5`).
/// - `-"exact phrase"` excludes documents matching the exact phrase.
#[must_use]
pub fn parse_advanced_query(input: &str) -> ParsedAdvancedQuery {
    let mut parsed = ParsedAdvancedQuery::default();
    let chars: Vec<char> = input.chars().collect();
    let mut i = 0_usize;

    while let Some(&ch) = chars.get(i) {
        if ch.is_whitespace() {
            i = i.saturating_add(1);
            continue;
        }

        // Handle leading `-` exclusion (`-term` or `-"phrase"`).
        if ch == '-' {
            let next = chars.get(i.saturating_add(1)).copied();
            if next == Some('"') {
                i = i.saturating_add(2);
                let inner = consume_quoted_segment(&chars, &mut i);
                let toks = tokenize_query(&inner);
                if toks.len() == 1 {
                    if let Some(tok) = toks.into_iter().next() {
                        parsed.excluded_tokens.push(tok);
                    }
                } else if toks.len() >= 2 {
                    parsed.excluded_phrases.push(toks);
                }
                continue;
            }
            if next.is_some_and(|c| !c.is_whitespace() && c != '-') {
                i = i.saturating_add(1);
                let word = consume_unquoted_segment(&chars, &mut i);
                let toks = tokenize_query(&word);
                if toks.len() == 1 {
                    if let Some(tok) = toks.into_iter().next() {
                        parsed.excluded_tokens.push(tok);
                    }
                } else if toks.len() >= 2 {
                    parsed.excluded_phrases.push(toks);
                }
                continue;
            }
            // Bare `-` or `--` delimiter: skip it.
            i = i.saturating_add(1);
            continue;
        }

        // Handle quoted positive phrase (`"exact phrase"` or `"word"`).
        if ch == '"' {
            i = i.saturating_add(1);
            let inner = consume_quoted_segment(&chars, &mut i);
            let toks = tokenize_query(&inner);
            if toks.len() >= 2 {
                parsed.phrases.push(toks.clone());
            }
            for tok in toks {
                parsed.positive_tokens.push(QueryTokenSpec {
                    text: tok,
                    exact_only: true,
                    from_phrase: true,
                });
            }
            continue;
        }

        let word = consume_unquoted_segment(&chars, &mut i);
        for tok in tokenize_query(&word) {
            parsed.positive_tokens.push(QueryTokenSpec {
                text: tok,
                exact_only: false,
                from_phrase: false,
            });
        }
    }

    parsed
}

fn consume_quoted_segment(chars: &[char], idx: &mut usize) -> String {
    let mut out = String::new();
    while let Some(&c) = chars.get(*idx) {
        if c == '\\'
            && let Some(&escaped) = chars.get(idx.saturating_add(1))
        {
            out.push(escaped);
            *idx = idx.saturating_add(2);
            continue;
        }
        if c == '"' {
            *idx = idx.saturating_add(1);
            break;
        }
        out.push(c);
        *idx = idx.saturating_add(1);
    }
    out
}

fn consume_unquoted_segment(chars: &[char], idx: &mut usize) -> String {
    let mut out = String::new();
    while let Some(&c) = chars.get(*idx) {
        if c.is_whitespace() || c == '"' {
            break;
        }
        out.push(c);
        *idx = idx.saturating_add(1);
    }
    out
}

/// Tokenizes document text for indexing (character-class runs + 2-grams for 3+ char Kanji runs).
#[must_use]
pub fn tokenize_document(input: &str) -> Vec<String> {
    tokenize_inner(input, true)
}

/// Tokenizes a user search query (character-class runs without expanding into extra 2-grams).
#[must_use]
pub fn tokenize_query(input: &str) -> Vec<String> {
    tokenize_inner(input, false)
}

/// Default minimum token character length for 1-typo Damerau-Levenshtein matching.
pub const DEFAULT_MIN_WORD_SIZE_1_TYPO: usize = 4;

/// Default minimum token character length for 2-typo Damerau-Levenshtein matching.
pub const DEFAULT_MIN_WORD_SIZE_2_TYPOS: usize = 8;

/// Returns the default maximum Damerau-Levenshtein edit distance for a query token
/// of `char_len` Unicode characters, per `docs/query-spec.md`.
#[must_use]
pub const fn max_typo_distance(char_len: usize) -> usize {
    max_typo_distance_with_thresholds(
        char_len,
        DEFAULT_MIN_WORD_SIZE_1_TYPO,
        DEFAULT_MIN_WORD_SIZE_2_TYPOS,
    )
}

/// Returns the maximum Damerau-Levenshtein edit distance (`0`, `1`, or `2`) for a query token of
/// `char_len` characters using custom `min_1` (`minWordSizefor1Typo`) and `min_2`
/// (`minWordSizefor2Typos`) thresholds.
#[must_use]
pub const fn max_typo_distance_with_thresholds(
    char_len: usize,
    min_1: usize,
    min_2: usize,
) -> usize {
    if min_2 > 0 && char_len >= min_2 {
        2
    } else if min_1 > 0 && char_len >= min_1 {
        1
    } else {
        0
    }
}

/// Computes the Optimal String Alignment (restricted Damerau-Levenshtein) distance between
/// two strings on Unicode scalar values, returning `Some(dist)` if `dist <= max_dist` and
/// `None` otherwise.
#[must_use]
pub fn damerau_levenshtein_within(left: &str, right: &str, max_dist: usize) -> Option<usize> {
    let left_len = left.chars().count();
    let right_len = right.chars().count();

    if left_len.abs_diff(right_len) > max_dist {
        return None;
    }
    if left_len == 0 {
        return (right_len <= max_dist).then_some(right_len);
    }
    if right_len == 0 {
        return (left_len <= max_dist).then_some(left_len);
    }

    // Collected only after the length checks, because dictionary scans reject most candidates there.
    let left_chars: Vec<char> = left.chars().collect();
    let right_chars: Vec<char> = right.chars().collect();
    let width = right_len.saturating_add(1);
    let mut prev2 = vec![0_usize; width];
    let mut prev1: Vec<usize> = (0..width).collect();
    let mut curr = vec![0_usize; width];

    for (idx_a, &ca) in left_chars.iter().enumerate() {
        let row_idx = idx_a.saturating_add(1);
        if let Some(slot) = curr.get_mut(0) {
            *slot = row_idx;
        }
        let mut row_min = row_idx;

        for (idx_b, &cb) in right_chars.iter().enumerate() {
            let col_idx = idx_b.saturating_add(1);
            let cost = usize::from(ca != cb);

            let del = prev1
                .get(col_idx)
                .copied()
                .unwrap_or(usize::MAX)
                .saturating_add(1);
            let ins = curr
                .get(idx_b)
                .copied()
                .unwrap_or(usize::MAX)
                .saturating_add(1);
            let sub = prev1
                .get(idx_b)
                .copied()
                .unwrap_or(usize::MAX)
                .saturating_add(cost);
            let mut best = del.min(ins).min(sub);

            if idx_a > 0
                && idx_b > 0
                && left_chars.get(idx_a.saturating_sub(1)) == Some(&cb)
                && right_chars.get(idx_b.saturating_sub(1)) == Some(&ca)
            {
                let trans = prev2
                    .get(idx_b.saturating_sub(1))
                    .copied()
                    .unwrap_or(usize::MAX)
                    .saturating_add(1);
                best = best.min(trans);
            }

            if let Some(slot) = curr.get_mut(col_idx) {
                *slot = best;
            }
            row_min = row_min.min(best);
        }

        if row_min > max_dist {
            return None;
        }

        std::mem::swap(&mut prev2, &mut prev1);
        std::mem::swap(&mut prev1, &mut curr);
    }

    let dist = prev1.get(right_len).copied()?;
    (dist <= max_dist).then_some(dist)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn normalizes_kana_and_fullwidth_ascii() {
        assert_eq!(normalize_text("マグカップ"), "まぐかっぷ");
        assert_eq!(normalize_text("ﾏｸﾞｶｯﾌﾟ"), "まぐかっぷ");
        assert_eq!(normalize_text("ＷＨ－１０００ＸＭ５"), "wh-1000xm5");
    }

    #[test]
    fn tokenizes_japanese_and_model_numbers() {
        assert_eq!(
            tokenize_document("ソニー WH-1000XM5 ワイヤレスヘッドホン"),
            vec!["そにー", "wh-1000xm5", "わいやれすへっどほん"]
        );
        assert_eq!(
            tokenize_document("本革長財布"),
            vec!["本革長財布", "本革", "革長", "長財", "財布"]
        );
        assert_eq!(tokenize_document("ホーロー鍋"), vec!["ほーろー", "鍋"]);
    }

    #[test]
    fn damerau_levenshtein_handles_adjacent_swaps() {
        assert_eq!(damerau_levenshtein_within("mabcook", "macbook", 1), Some(1));
        assert_eq!(damerau_levenshtein_within("しす", "すし", 1), Some(1));
        assert_eq!(
            damerau_levenshtein_within("まぐかっぶ", "まぐかっぷ", 1),
            Some(1)
        );
        assert_eq!(damerau_levenshtein_within("abcdef", "xyz123", 2), None);
    }

    #[test]
    fn staged_typo_distance_matches_spec() {
        assert_eq!(max_typo_distance(1), 0);
        assert_eq!(max_typo_distance(3), 0);
        assert_eq!(max_typo_distance(4), 1);
        assert_eq!(max_typo_distance(7), 1);
        assert_eq!(max_typo_distance(8), 2);
        assert_eq!(max_typo_distance(12), 2);
    }

    #[test]
    fn tokenize_with_positions_matches_tokenize_document_and_phrases() {
        let sample = "手作り 陶器 カップ 本革長財布 WH-1000XM5";
        let plain = tokenize_document(sample);
        let positioned = tokenize_document_with_positions(sample);
        let only_tokens: Vec<String> = positioned.iter().map(|(t, _)| t.clone()).collect();
        assert_eq!(only_tokens, plain);

        assert!(text_contains_exact_phrase(
            "Ceramic Coffee Mug Blue",
            &["ceramic".to_owned(), "coffee".to_owned()]
        ));
        assert!(!text_contains_exact_phrase(
            "Ceramic Coffee Mug Blue",
            &["ceramic".to_owned(), "mug".to_owned()]
        ));
        assert!(text_contains_exact_phrase(
            "手作り 陶器 カップ 美濃焼",
            &["陶器".to_owned(), "かっぷ".to_owned()]
        ));
    }

    #[test]
    fn parses_advanced_syntax_phrases_and_exclusions() {
        let parsed =
            parse_advanced_query(r#"coffee "ceramic mug" -red -"travel steel" WH-1000XM5"#);
        assert_eq!(
            parsed.positive_tokens,
            vec![
                QueryTokenSpec {
                    text: "coffee".to_owned(),
                    exact_only: false,
                    from_phrase: false,
                },
                QueryTokenSpec {
                    text: "ceramic".to_owned(),
                    exact_only: true,
                    from_phrase: true,
                },
                QueryTokenSpec {
                    text: "mug".to_owned(),
                    exact_only: true,
                    from_phrase: true,
                },
                QueryTokenSpec {
                    text: "wh-1000xm5".to_owned(),
                    exact_only: false,
                    from_phrase: false,
                },
            ]
        );
        assert_eq!(parsed.phrases, vec![vec!["ceramic", "mug"]]);
        assert_eq!(parsed.excluded_tokens, vec!["red"]);
        assert_eq!(parsed.excluded_phrases, vec![vec!["travel", "steel"]]);
    }
}
