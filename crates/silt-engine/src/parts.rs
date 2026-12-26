#![forbid(unsafe_code)]
//! Whole words inside of a longer term.
//!
//! Terms go on where a word ends: `usb-c`, `iphone15pro`, and `くまのぬいぐるみ` are one term each. Tokens
//! before the last one of a query do not match as a prefix, because `car` would find `cardboard`. If the
//! characters around a word tell where it starts and ends, it is more than that, so it matches at every
//! position:
//!
//! | Term | Parts | Not a part |
//! | --- | --- | --- |
//! | `4k-hdr10-monitor` | `4k`, `4k-hdr`, `hdr`, `hdr10`, `monitor` | `mon`, `10` |
//! | `iphone15pro` | `iphone`, `iphone15` | `15`, `pro` |
//! | `くまのえほん` | `くま` | `の` |
//! | `ねこのえさ` | `ねこ`, `えさ` | `こ` |
//!
//! Parts at the start of a term come from the vocabulary, and all others from the infix dictionary
//! ([`crate::infix`]).

use std::ops::RangeInclusive;

use crate::infix::is_ascii_infix_token;
use crate::text::{is_ascii_connector, is_kana_char};

/// Fewest characters of a part. Single letters and kana mean something else in every word.
const MIN_PART_CHARS: usize = 2;

/// The particle that links two nouns. Others are too often in the middle of a word (`ひとで`, `みなと`).
const LINKING_PARTICLE: &str = "の";

/// What follows a part, in ascending order.
const BEHIND_LETTER: &[RangeInclusive<char>] = &['-'..='-', '0'..='9', '_'..='_'];
const BEHIND_DIGIT: &[RangeInclusive<char>] = &['-'..='-', '_'..='_', 'a'..='z'];
const BEHIND_KANA: &[RangeInclusive<char>] = &[RangeInclusive::new('の', 'の')];

/// Returns whether `text` is ASCII with a letter. Numbers are no parts, so that `1234` does not match
/// inside of `03-1234`.
fn is_ascii_part(text: &str) -> bool {
    text.len() >= MIN_PART_CHARS
        && text.is_ascii()
        && text.bytes().any(|byte| byte.is_ascii_lowercase())
}

/// Returns whether `text` is two kana. More of them match anywhere inside of a run already.
pub(crate) fn is_kana_pair(text: &str) -> bool {
    text.chars().count() == MIN_PART_CHARS && text.chars().all(is_kana_char)
}

/// Returns whether the normalized `token` can be a part of a longer term.
pub(crate) fn is_part(token: &str) -> bool {
    let is_kana = token.chars().count() >= MIN_PART_CHARS && token.chars().all(is_kana_char);
    is_kana || is_ascii_part(token)
}

/// Returns whether `token` is only found inside of a term where a word starts, and not anywhere else.
/// These tokens are too short for that, or start with a number.
pub(crate) fn is_inner_part(token: &str) -> bool {
    is_kana_pair(token) || (is_ascii_part(token) && !is_ascii_infix_token(token))
}

/// Returns what stands in front of `token` where it is found inside of a term.
pub(crate) fn leads(token: &str) -> &'static [&'static str] {
    if !is_inner_part(token) {
        &[""]
    } else if token.is_ascii() {
        &["-", "_"]
    } else {
        &[LINKING_PARTICLE]
    }
}

/// Returns whether `suffix`, the end of an ASCII term, starts with a connector and the word behind it.
pub(crate) fn starts_with_connected_part(suffix: &str) -> bool {
    let word = suffix.strip_prefix(is_ascii_connector);
    word.is_some_and(is_ascii_part)
}

/// Returns whether a term with the characters `head` in front of a lead of `token` ends a word there. The
/// `の` in `いのしし` links nothing.
pub(crate) fn may_precede(head: &str, token: &str) -> bool {
    !is_kana_pair(token) || head.chars().count() >= MIN_PART_CHARS
}

/// Returns the characters that can follow the part `token` in a term, in ascending order.
pub(crate) fn followers(token: &str) -> &'static [RangeInclusive<char>] {
    match token.chars().next_back() {
        _ if !is_part(token) => &[],
        Some(last) if last.is_ascii_digit() => BEHIND_DIGIT,
        Some(last) if last.is_ascii_lowercase() => BEHIND_LETTER,
        Some(last) if is_kana_char(last) => BEHIND_KANA,
        _ => &[],
    }
}

/// Returns whether a term that goes on with `rest` behind `token` ends a word there.
pub(crate) fn ends_word(token: &str, rest: &str) -> bool {
    rest.chars().next().is_none_or(|next| {
        let mut followers = followers(token).iter();
        followers.any(|range| range.contains(&next))
    })
}

/// Returns whether `term` starts with `token`, which has to end a word there unless `allow_prefix`.
pub(crate) fn starts_with_word(term: &str, token: &str, allow_prefix: bool) -> bool {
    term.strip_prefix(token)
        .is_some_and(|rest| allow_prefix || ends_word(token, rest))
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::infix::infix_span;

    /// Where `token` is a part of `term`: at the start of it, or behind that many characters.
    fn place(term: &str, token: &str) -> Option<usize> {
        if starts_with_word(term, token, false) {
            return Some(0);
        }
        infix_span(term, token, false).map(|span| span.start)
    }

    #[test]
    fn words_between_connectors_are_parts() {
        for (token, start) in [
            ("4k", 0),
            ("4k-hdr", 0),
            ("4k-hdr10", 0),
            ("hdr", 3),
            ("hdr10", 3),
            ("hdr10-monitor", 3),
            ("monitor", 9),
        ] {
            assert_eq!(place("4k-hdr10-monitor", token), Some(start), "{token}");
        }
        for token in ["mon", "10", "k-hdr", "tor", "dr10", "4k-hd", "4"] {
            assert_eq!(place("4k-hdr10-monitor", token), None, "{token}");
        }
        assert_eq!(place("usb_hub", "hub"), Some(4));
        assert_eq!(place("usb_hub-2", "hub"), Some(4));
        // The first place where the word is whole.
        assert_eq!(place("xab-abc-ab", "ab"), Some(8));
    }

    #[test]
    fn letters_and_digits_end_each_other_but_only_connectors_start_a_part() {
        assert_eq!(place("iphone15pro", "iphone"), Some(0));
        assert_eq!(place("iphone15pro", "iphone15"), Some(0));
        for token in ["15", "15pro", "pro", "iphone1", "iphon"] {
            assert_eq!(place("iphone15pro", token), None, "{token}");
        }
        assert_eq!(place("cardboard", "car"), None);
        // Four letters are found anywhere, and now also if the term goes on behind them.
        assert_eq!(place("macbook-pro", "book"), Some(3));
        assert_eq!(place("macbooks-pro", "book"), None);
    }

    #[test]
    fn numbers_do_not_match_inside_of_longer_ones() {
        for token in ["03", "1234", "03-1234", "5678"] {
            assert_eq!(place("03-1234-5678", token), None, "{token}");
        }
        assert_eq!(place("300ml", "300"), None);
        assert_eq!(place("tea-300ml", "300ml"), Some(4));
    }

    #[test]
    fn kana_words_end_and_start_at_the_linking_particle() {
        assert_eq!(place("くまのぬいぐるみ", "くま"), Some(0));
        assert_eq!(place("くまの", "くま"), Some(0));
        assert_eq!(place("ねこのえさ", "えさ"), Some(3));
        assert_eq!(place("ねこのえさのふた", "えさ"), Some(3));
        for (term, token) in [
            ("くまもと", "くま"),
            ("いのしし", "しし"),
            ("ねこのえさば", "えさ"),
            ("あいすくりーむ", "いす"),
            ("このは", "こ"),
        ] {
            assert_eq!(place(term, token), None, "{token} in {term}");
        }
    }

    #[test]
    fn words_that_are_still_typed_match_where_a_part_starts() {
        let start = |term, token| infix_span(term, token, true).map(|span| span.start);
        assert_eq!(start("4k-hdr10", "hd"), Some(3));
        assert_eq!(start("ねこのえさいれ", "えさ"), Some(3));
        assert_eq!(start("wired-mouse", "ed"), None);
        assert_eq!(start("いのしし", "しし"), None);
    }

    #[test]
    fn followers_are_in_the_order_of_terms() {
        for token in ["ab", "a1", "くま"] {
            let ranges = followers(token);
            assert_ne!(ranges, []);
            assert!(ranges.is_sorted_by(|a, b| a.end() < b.start()), "{token}");
        }
        for token in ["陶器", "12", "a", "く", ""] {
            assert_eq!(followers(token), [], "{token}");
        }
    }
}
