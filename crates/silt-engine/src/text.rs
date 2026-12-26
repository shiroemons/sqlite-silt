#![forbid(unsafe_code)]
//! Deterministic Japanese + ASCII text normalization, tokenization, and edit distance.

use std::ops::Range;

use unicode_normalization::UnicodeNormalization;
use unicode_normalization::char::canonical_combining_class;

use crate::spelling::{other_spellings, spellings_at};

/// Character class used by the `ja_en_default` tokenizer.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum CharClass {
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
    normalize_into(input, &mut out);
    out
}

/// Replaces the content of `out` with what [`normalize_text`] returns for `input`, so that callers
/// with many short texts can share one buffer.
pub(crate) fn normalize_into(input: &str, out: &mut String) {
    normalize_with(input, out, fold_katakana_to_hiragana);
}

/// Same as [`normalize_text`], but katakana stay what they are.
fn normalize_except_katakana(input: &str) -> String {
    let mut out = String::with_capacity(input.len());
    normalize_with(input, &mut out, |ch| ch);
    out
}

fn normalize_with(input: &str, out: &mut String, fold: impl Fn(char) -> char) {
    out.clear();
    let mut previous = (0, 0);
    for (start, ch) in input.char_indices() {
        let Some(normalized) = normalize_simple_char(ch) else {
            // A combining mark changes the character before it, so that one is taken back.
            let (input_start, out_len) = previous;
            out.truncate(out_len);
            normalize_any(input.get(input_start..).unwrap_or(""), out, fold);
            return;
        };
        previous = (start, out.len());
        out.push(fold(normalized));
    }
}

fn normalize_any(input: &str, out: &mut String, fold: impl Fn(char) -> char) {
    for ch in input.nfkc() {
        for lower in ch.to_lowercase() {
            out.push(fold(lower));
        }
    }
}

/// Returns the normalized form, except for the folding of katakana, of a character that has a single one
/// and never combines with the character before it, which spares most Japanese and English text the
/// Unicode tables.
const fn normalize_simple_char(ch: char) -> Option<char> {
    match ch {
        '\0'..='\x7F' => Some(ch.to_ascii_lowercase()),
        // Hiragana, Katakana, `・`, `ー`, unified ideographs, and `、。〃々「」『』【】`.
        '\u{3041}'..='\u{3096}'
        | '\u{30A1}'..='\u{30FC}'
        | '\u{4E00}'..='\u{9FFF}'
        | '\u{3001}'..='\u{3003}'
        | '\u{3005}'
        | '\u{300C}'..='\u{3011}' => Some(ch),
        '\u{3000}' => Some(' '),
        // Full-width ASCII.
        '\u{FF01}'..='\u{FF5E}' => match char::from_u32((ch as u32).saturating_sub(0xFEE0)) {
            Some(ascii) => Some(ascii.to_ascii_lowercase()),
            None => None,
        },
        _ => None,
    }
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

/// Returns `true` for a term of one kanji. Documents have it inside of longer words as well (`鍋` in `土鍋`).
pub(crate) fn is_single_kanji(term: &str) -> bool {
    let mut chars = term.chars();
    chars.next().is_some_and(is_kanji_char) && chars.next().is_none()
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

/// Returns the character class of a normalized term, whose characters are all of the same one.
pub(crate) fn class_of_run(term: &str) -> Option<CharClass> {
    let class = term.chars().next().map(classify_char);
    class.filter(|&class| class != CharClass::Delimiter)
}

pub(crate) const fn is_ascii_connector(ch: char) -> bool {
    matches!(ch, '-' | '_')
}

/// Adjacent characters of one class, which become a token.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct Run {
    pub(crate) class: CharClass,
    /// The place of the characters in the normalized text.
    pub(crate) chars: Range<usize>,
}

/// Splits normalized characters into [`Run`]s. Katakana count as hiragana, whether they are folded or not.
fn token_runs(chars: &[char]) -> impl Iterator<Item = Run> {
    let mut next = 0_usize;
    std::iter::from_fn(move || {
        let class_of = |ch: char| classify_char(fold_katakana_to_hiragana(ch));
        let class_at = |idx: usize| chars.get(idx).copied().map(class_of);
        while class_at(next)? == CharClass::Delimiter {
            next = next.saturating_add(1);
        }
        let start = next;
        let class = class_at(start)?;
        next = next.saturating_add(1);
        while let Some(&ch) = chars.get(next) {
            // Keep internal `-` or `_` inside ASCII/alphanumeric model numbers (e.g. `wh-1000xm5`).
            let connects = class == CharClass::AsciiAlnum
                && is_ascii_connector(ch)
                && class_at(next.saturating_add(1)) == Some(CharClass::AsciiAlnum);
            if !connects && class_of(ch) != class {
                break;
            }
            next = next.saturating_add(1);
        }
        let chars = start..next;
        Some(Run { class, chars })
    })
}

/// A normalized character-class token run together with original UTF-8 byte spans per character.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct TokenRun {
    pub(crate) text: String,
    pub(crate) char_spans: Vec<(usize, usize)>,
    pub(crate) is_kanji: bool,
}

/// The tokens of a text with their places in it.
#[derive(Debug, Clone, Default)]
pub(crate) struct SpannedTokens {
    pub(crate) runs: Vec<TokenRun>,
    /// Other spellings of the words, each with the index of the last run that it stands for.
    pub(crate) spellings: Vec<(usize, TokenRun)>,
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
#[must_use]
pub(crate) fn normalize_with_char_spans(input: &str) -> Vec<(char, usize, usize)> {
    let mut chars = spans_of_normalized_chars(input);
    for (ch, _, _) in &mut chars {
        *ch = fold_katakana_to_hiragana(*ch);
    }
    chars
}

/// Same as [`normalize_with_char_spans`], but katakana stay what they are.
///
/// Groups combining sequences (such as half-width Katakana `ｸﾞ` or NFD `か\u{3099}`) before
/// applying NFKC so voiced/accented characters compose identically to whole-string normalization.
fn spans_of_normalized_chars(input: &str) -> Vec<(char, usize, usize)> {
    let mut out = Vec::with_capacity(input.len());
    let mut iter = input.char_indices().peekable();

    while let Some((cluster_start, ch)) = iter.next() {
        let next = iter.peek().copied();
        let mut cluster_end = next.map_or(input.len(), |(next_start, _)| next_start);
        // The next character is only certain not to combine with this one if it is simple as well.
        if let Some(normalized) = normalize_simple_char(ch)
            && next.is_none_or(|(_, next_ch)| normalize_simple_char(next_ch).is_some())
        {
            out.push((normalized, cluster_start, cluster_end));
            continue;
        }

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
            let norm_piece = normalize_except_katakana(cluster_slice);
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
pub(crate) fn tokenize_with_spans(input: &str) -> SpannedTokens {
    let spanned = spans_of_normalized_chars(input);
    let chars: Vec<char> = spanned.iter().map(|&(ch, _, _)| ch).collect();
    let span_of = |place: &Range<usize>| {
        let covered = spanned.get(place.clone()).unwrap_or_default();
        let start = covered.first().map_or(0, |&(_, start, _)| start);
        let end = covered.last().map_or(start, |&(_, _, end)| end);
        (start, end)
    };
    let runs: Vec<Run> = token_runs(&chars).collect();
    let spellings = other_spellings(&chars, &runs).into_iter();
    SpannedTokens {
        spellings: spellings
            .map(|spelling| {
                let run = TokenRun {
                    text: spelling.text(),
                    char_spans: spelling.sources().map(span_of).collect(),
                    is_kanji: spelling.class == CharClass::Kanji,
                };
                (spelling.last_run, run)
            })
            .collect(),
        runs: runs
            .iter()
            .map(|run| {
                let covered = spanned.get(run.chars.clone()).unwrap_or_default();
                TokenRun {
                    text: folded(covered.iter().map(|(ch, _, _)| ch)),
                    char_spans: covered
                        .iter()
                        .map(|&(_, start, end)| (start, end))
                        .collect(),
                    is_kanji: run.class == CharClass::Kanji,
                }
            })
            .collect(),
    }
}

fn folded<'c>(chars: impl IntoIterator<Item = &'c char>) -> String {
    let chars = chars.into_iter();
    chars.map(|&ch| fold_katakana_to_hiragana(ch)).collect()
}

/// Separates the texts of a list that is one text field. No phrase goes on from one to the next.
pub const LIST_SEPARATOR: char = '\u{1E}';

/// The tokens of one text field of a document.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct DocumentTokens {
    /// All tokens, each with its position.
    pub tokens: Vec<(String, u32)>,
    /// Length of the text for BM25F, which is the number of its tokens without other spellings. These say
    /// nothing new, so a document with such words does not rank lower for all others.
    pub length: u32,
}

/// Tokenizes document text for indexing together with zero-based token run positions.
///
/// Each character-class run increments the position counter by `1`; Kanji 2-grams derived from
/// 3+ character Kanji runs share their parent run's position so exact phrase search matches
/// adjacent words seamlessly across both English and Japanese text. Other spellings of a word
/// (`渡辺` for `渡邊`, `usb` for `U.S.B.`) have the position of the last run that they stand for. A
/// [`LIST_SEPARATOR`] takes up a position of its own.
#[must_use]
pub fn tokenize_document_field(input: &str) -> DocumentTokens {
    let chars: Vec<char> = normalize_except_katakana(input).chars().collect();
    let mut tokens = Vec::new();
    let mut spelling_tokens = 0_usize;
    let mut position = 0_u32;
    for text in chars.split(|&ch| ch == LIST_SEPARATOR) {
        let runs: Vec<Run> = token_runs(text).collect();
        let mut spellings = other_spellings(text, &runs).into_iter().peekable();
        for (idx, run) in runs.iter().enumerate() {
            let chars = text.get(run.chars.clone()).unwrap_or_default();
            tokens.push((folded(chars), position));
            if run.class == CharClass::Kanji && chars.len() >= 3 {
                let bigrams = chars
                    .windows(2)
                    .map(|pair| (pair.iter().collect(), position));
                tokens.extend(bigrams);
            }
            let own_tokens = tokens.len();
            while let Some(spelling) = spellings.next_if(|spelling| spelling.last_run == idx) {
                tokens.push((spelling.text(), position));
                let bigrams = spelling
                    .pairs()
                    .map(|pair| (pair.iter().collect(), position));
                tokens.extend(bigrams);
            }
            let added = tokens.len().saturating_sub(own_tokens);
            spelling_tokens = spelling_tokens.saturating_add(added);
            position = position.saturating_add(1);
        }
        position = position.saturating_add(1);
    }
    let length = tokens.len().saturating_sub(spelling_tokens);
    DocumentTokens {
        tokens,
        length: u32::try_from(length).unwrap_or(u32::MAX),
    }
}

/// Returns the [`tokens`](DocumentTokens::tokens) of a document text.
#[must_use]
pub fn tokenize_document_with_positions(input: &str) -> Vec<(String, u32)> {
    tokenize_document_field(input).tokens
}

/// Checks whether `text` contains the exact consecutive normalized token `phrase` when tokenized
/// identically to [`tokenize_document_with_positions`].
#[must_use]
pub fn text_contains_exact_phrase(text: &str, phrase: &[String]) -> bool {
    if phrase.is_empty() {
        return false;
    }
    let chars: Vec<char> = normalize_except_katakana(text).chars().collect();
    let mut texts = chars.split(|&ch| ch == LIST_SEPARATOR);
    texts.any(|text| {
        let runs: Vec<Run> = token_runs(text).collect();
        let spellings = other_spellings(text, &runs);
        let has_token_at = |position: usize, token: &str| {
            let run = runs.get(position);
            run.is_some_and(|run| run_yields_token(text, run, token))
                || spellings_at(&spellings, position, |other| other.last_run)
                    .iter()
                    .any(|other| other.yields_token(token))
        };
        (0..runs.len()).any(|start| {
            let mut words = (start..).zip(phrase);
            words.all(|(position, token)| has_token_at(position, token))
        })
    })
}

/// Returns `true` if [`tokenize_document_with_positions`] makes `token` out of `run` itself.
fn run_yields_token(text: &[char], run: &Run, token: &str) -> bool {
    let chars = text.get(run.chars.clone()).unwrap_or_default();
    let is_token = |chars: &[char]| {
        let chars = chars.iter().map(|&ch| fold_katakana_to_hiragana(ch));
        chars.eq(token.chars())
    };
    is_token(chars)
        || run.class == CharClass::Kanji && chars.len() >= 3 && chars.windows(2).any(is_token)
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
    /// Where its characters are in the normalized query, which is counted on with a gap behind every quoted or
    /// unquoted part. A word that starts where another one ends is written without anything in between.
    pub chars: Range<usize>,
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
                parsed.phrases.push(toks);
            }
            push_query_tokens(&inner, true, &mut parsed.positive_tokens);
            continue;
        }

        let word = consume_unquoted_segment(&chars, &mut i);
        push_query_tokens(&word, false, &mut parsed.positive_tokens);
    }

    parsed
}

/// Returns the words of a query without [`parse_advanced_query`] syntax.
#[must_use]
pub fn plain_query_tokens(input: &str) -> Vec<QueryTokenSpec> {
    let mut tokens = Vec::new();
    push_query_tokens(input, false, &mut tokens);
    tokens
}

/// Appends the words of a part of a query, which is quoted or not.
fn push_query_tokens(part: &str, is_quoted: bool, tokens: &mut Vec<QueryTokenSpec>) {
    let chars: Vec<char> = normalize_text(part).chars().collect();
    let first = tokens
        .last()
        .map_or(0, |token| token.chars.end.saturating_add(1));
    tokens.extend(token_runs(&chars).map(|run| {
        QueryTokenSpec {
            text: chars
                .get(run.chars.clone())
                .unwrap_or_default()
                .iter()
                .collect(),
            exact_only: is_quoted,
            from_phrase: is_quoted,
            chars: first.saturating_add(run.chars.start)..first.saturating_add(run.chars.end),
        }
    }));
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
    let tokens = tokenize_document_with_positions(input);
    tokens.into_iter().map(|(token, _)| token).collect()
}

/// Tokenizes a user search query (character-class runs without expanding into extra 2-grams).
#[must_use]
pub fn tokenize_query(input: &str) -> Vec<String> {
    let chars: Vec<char> = normalize_text(input).chars().collect();
    token_runs(&chars)
        .filter_map(|run| Some(chars.get(run.chars)?.iter().collect()))
        .collect()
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
    use crate::types::to_index;

    #[test]
    fn normalizes_kana_and_fullwidth_ascii() {
        assert_eq!(normalize_text("マグカップ"), "まぐかっぷ");
        assert_eq!(normalize_text("ﾏｸﾞｶｯﾌﾟ"), "まぐかっぷ");
        assert_eq!(normalize_text("ＷＨ－１０００ＸＭ５"), "wh-1000xm5");
    }

    /// Normalizes without the shortcut for simple characters.
    fn normalize_with_tables(input: &str) -> String {
        let mut out = String::new();
        normalize_any(input, &mut out, fold_katakana_to_hiragana);
        out
    }

    #[test]
    fn simple_characters_normalize_like_all_others() {
        let mut simple = 0;
        for ch in '\0'..=char::MAX {
            if let Some(normalized) = normalize_simple_char(ch) {
                assert_eq!(
                    normalize_with_tables(&ch.to_string()),
                    fold_katakana_to_hiragana(normalized).to_string()
                );
                assert!(!attaches_to_prev_nfkc_cluster(ch), "{ch:?}");
                simple += 1;
            }
        }
        assert!(simple > 20_000);
    }

    #[test]
    fn mixed_characters_normalize_like_whole_strings() {
        // Combining marks, half-width Katakana, Hangul, ligatures, and characters that grow or shrink.
        let pool: Vec<char> =
            "aZ9 -カかハはガ漢々・ー、Ａｚ９～\u{3000}ｶﾊﾞﾟﾞ\u{3099}\u{309A}\u{301}éÅİßﬁ㌔㍿①각\u{1100}\u{1161}\u{11A8}😀\u{200D}"
                .chars()
                .collect();
        let mut seed = 1_u32;
        for round in 0..20_000 {
            let text: String = (0..round % 7)
                .map(|_| {
                    seed = seed.wrapping_mul(1_664_525).wrapping_add(1_013_904_223);
                    pool[to_index(seed >> 16) % pool.len()]
                })
                .collect();
            let expected = normalize_with_tables(&text);
            assert_eq!(normalize_text(&text), expected, "{text:?}");
            let spans = normalize_with_char_spans(&text);
            assert_eq!(
                spans.iter().map(|&(ch, _, _)| ch).collect::<String>(),
                expected
            );
            assert!(
                spans
                    .iter()
                    .all(|&(_, start, end)| text.get(start..end).is_some())
            );
        }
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
    fn no_phrase_goes_on_from_one_text_of_a_list_to_the_next() {
        let list = "Mac\u{1E}Book Pro\u{1E}\u{1E}長財布";
        let positions = tokenize_document_with_positions(list);
        let expected = [("mac", 0), ("book", 2), ("pro", 3), ("長財布", 6)];
        let words = positions
            .iter()
            .filter(|(word, _)| word.chars().count() > 2);
        assert!(words.map(|(word, at)| (word.as_str(), *at)).eq(expected));
        let contains =
            |words: [&str; 2]| text_contains_exact_phrase(list, &words.map(str::to_owned));
        assert!(contains(["book", "pro"]));
        assert!(!contains(["mac", "book"]));
        assert!(!contains(["pro", "長財布"]));
    }

    #[test]
    fn phrase_matching_agrees_with_document_token_positions() {
        let words = [
            "革財布",
            "長財布専用",
            "財布",
            "皿",
            "カップ",
            "mug",
            "wh-1000",
            "渡邊",
            "取り扱い",
            "第2章",
            "U.S.B.",
            "とペン",
            "7",
        ];
        let separators = ["", " ", "、", "\u{1E}"];
        let mut texts = vec![String::new()];
        for first in words {
            for second in words {
                for separator in separators {
                    texts.push(format!("{first}{separator}{second}"));
                    texts.push(format!("{first}{separator}{second} {first}"));
                }
            }
        }
        let mut phrases: Vec<Vec<String>> = Vec::new();
        for first in [
            "革財布",
            "財布",
            "長財",
            "布",
            "皿",
            "かっぷ",
            "mug",
            "wh-1000",
            "渡邊",
            "渡辺",
            "取扱",
            "第二",
            "usb",
            "とぺん",
            "7",
        ] {
            phrases.push(vec![first.to_owned()]);
            for second in [
                "財布",
                "布専",
                "皿",
                "かっぷ",
                "mug",
                "革財布",
                "渡辺",
                "取扱",
                "二章",
                "usb",
                "ぺん",
            ] {
                phrases.push(vec![first.to_owned(), second.to_owned()]);
                phrases.push(vec![first.to_owned(), second.to_owned(), first.to_owned()]);
            }
        }

        let mut matches = 0_u32;
        for text in &texts {
            let tokens = tokenize_document_with_positions(text);
            for phrase in &phrases {
                let expected = tokens.iter().any(|(_, start)| {
                    (*start..).zip(phrase).all(|(position, word)| {
                        tokens
                            .iter()
                            .any(|(token, at)| *at == position && token == word)
                    })
                });
                assert_eq!(
                    text_contains_exact_phrase(text, phrase),
                    expected,
                    "text {text:?}, phrase {phrase:?}"
                );
                matches += u32::from(expected);
            }
        }
        assert!(
            matches > 100,
            "only {matches} of the phrases occur in a text"
        );
    }

    #[test]
    fn parses_advanced_syntax_phrases_and_exclusions() {
        let parsed =
            parse_advanced_query(r#"coffee "ceramic mug" -red -"travel steel" WH-1000XM5"#);
        let words = (parsed.positive_tokens.iter())
            .map(|word| (word.text.as_str(), word.exact_only, word.from_phrase));
        let expected = [
            ("coffee", false, false),
            ("ceramic", true, true),
            ("mug", true, true),
            ("wh-1000xm5", false, false),
        ];
        assert!(words.eq(expected), "{:?}", parsed.positive_tokens);
        assert_eq!(parsed.phrases, vec![vec!["ceramic", "mug"]]);
        assert_eq!(parsed.excluded_tokens, vec!["red"]);
        assert_eq!(parsed.excluded_phrases, vec![vec!["travel", "steel"]]);
    }

    #[test]
    fn query_words_know_whether_something_is_between_them() {
        for (query, touches) in [
            ("第2章", true),
            ("第 2 章", false),
            ("第・2／章", false),
            ("\"第\"2\"章\"", false),
            ("第 -x 2 章", false),
        ] {
            let words = parse_advanced_query(query).positive_tokens;
            assert_eq!(words.len(), 3, "{query}");
            let mut pairs = words.windows(2);
            assert!(
                pairs.all(|pair| (pair[0].chars.end == pair[1].chars.start) == touches),
                "{query}: {words:?}"
            );
            assert!(words.is_sorted_by_key(|word| word.chars.start));
        }
    }
}
