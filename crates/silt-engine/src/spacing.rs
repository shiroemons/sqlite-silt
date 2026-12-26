#![forbid(unsafe_code)]
//! Words that are written with a separator in one place and without it in another.
//!
//! Every separator starts a new term, so `Mac Book Pro` is three terms and `MacBookPro` is one. A search
//! for either finds the other one as well:
//!
//! - A query word is split into two or three parts that documents have one after the other
//!   (`macbookpro` finds `Mac Book Pro`). This takes the positions of the terms.
//! - Two or three neighboring query words are joined to one (`wi fi` finds `Wi-Fi`).
//!
//! Terms already end where one script meets another, so all of this is about words of one script.

use crate::spelling::respelled_words;
use crate::text::{CharClass, QueryTokenSpec, class_of_run, is_ascii_connector, is_single_kanji};

/// Most words that a word is split into, and most that are joined to one.
const MAX_WORDS: usize = 3;

/// Fewest characters of a word that is split. Shorter ones consist of parts that hardly mean anything.
const MIN_CHARS: usize = 4;

/// Same as [`MIN_CHARS`] for kanji, which mean something on their own (`林太郎` finds `林 太郎`).
const MIN_KANJI: usize = 2;

/// Most characters of a word that is split.
const MAX_CHARS: usize = 64;

/// Fewest characters of the last part to look for longer words that start with it.
pub(crate) const MIN_OPEN_PART_CHARS: usize = 2;

/// Most terms that the last part of a word may be the start of. With more, the word has to be typed
/// further before documents that have its parts are found.
pub(crate) const MAX_OPEN_PART_TERMS: usize = 4_096;

/// Same as [`MAX_OPEN_PART_TERMS`] for the documents of these terms, each counted per term.
pub(crate) const MAX_OPEN_PART_POSTINGS: u64 = 1 << 18;

/// Returns whether `word` is long enough to be split anywhere.
pub(crate) fn is_long_enough(word: &str) -> bool {
    let fewest = match class_of_run(word) {
        Some(CharClass::Kanji) => MIN_KANJI,
        Some(_) => MIN_CHARS,
        None => return false,
    };
    (fewest..=MAX_CHARS).contains(&word.chars().count())
}

/// Returns whether joined or respelled words that make up `word` may also be the start of a longer one.
pub(crate) fn may_be_longer(word: &str) -> bool {
    is_long_enough(word) || is_single_kanji(word)
}

/// A place where a word can be split.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) struct Cut {
    /// Byte offset at which the part before ends.
    pub(crate) end: usize,
    /// Byte offset at which the part behind starts. A hyphen or underscore in between is left out.
    pub(crate) start: usize,
}

/// Returns the places where the normalized `word` can be split, in ascending order.
///
/// Words that are not [long enough](is_long_enough) are only split between a number and its unit or name
/// (`5kg`, `ps5`).
pub(crate) fn cuts(word: &str) -> Vec<Cut> {
    let anywhere = is_long_enough(word);
    let is_short = word.len() < MIN_CHARS && class_of_run(word) == Some(CharClass::AsciiAlnum);
    if !anywhere && !is_short {
        return Vec::new();
    }
    let chars = word.char_indices().zip(word.chars().skip(1));
    let cuts = chars.filter_map(|((offset, ch), next)| {
        let start = offset.saturating_add(ch.len_utf8());
        if is_ascii_connector(ch) {
            return anywhere.then_some(Cut { end: offset, start });
        }
        let end = start;
        let is_place = if anywhere {
            !is_ascii_connector(next) && separates(ch, next)
        } else {
            // A single letter before a number is not split off, because `a 4` hardly ever is `A4`.
            (ch.is_ascii_digit() && next.is_ascii_lowercase())
                || (ch.is_ascii_lowercase() && next.is_ascii_digit() && end > 1)
        };
        is_place.then_some(Cut { end, start })
    });
    cuts.collect()
}

/// Returns whether words can meet between `before` and `behind` without a separator. Two numbers cannot:
/// `XC90 2020` has nothing to do with `XC902020`.
const fn separates(before: char, behind: char) -> bool {
    !(before.is_ascii_digit() && behind.is_ascii_digit())
}

/// Neighboring query words written as one, or a query word in another spelling.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct JoinedWords {
    pub(crate) text: String,
    /// Position of the last one in the query.
    pub(crate) last: usize,
}

/// Returns all ways to join the word at `position` of `words` with its neighbors, and the words that they
/// are another spelling of.
pub(crate) fn joined_words(words: &[QueryTokenSpec], position: usize) -> Vec<JoinedWords> {
    let mut joined = Vec::new();
    for count in 2..=MAX_WORDS {
        let first = position.saturating_add(1).saturating_sub(count);
        for start in first..=position {
            let last = start.saturating_add(count).saturating_sub(1);
            let Some(neighbors) = words.get(start..=last) else {
                continue;
            };
            for connector in connectors(neighbors) {
                let texts: Vec<&str> = neighbors.iter().map(|word| word.text.as_str()).collect();
                let text = texts.join(connector);
                joined.push(JoinedWords { text, last });
            }
        }
    }
    joined.extend(respelled_words(words, position));
    joined
}

/// Returns what can stand between `words` in a single term.
fn connectors(words: &[QueryTokenSpec]) -> &'static [&'static str] {
    let class = words.first().and_then(|word| class_of_run(&word.text));
    let joinable = |word: &QueryTokenSpec| !word.exact_only && class_of_run(&word.text) == class;
    if class.is_none() || !words.iter().all(joinable) {
        return &[];
    }
    let numbers_meet = words.iter().zip(words.iter().skip(1)).any(|(word, next)| {
        let ends = word.text.chars().next_back().zip(next.text.chars().next());
        ends.is_some_and(|(before, behind)| !separates(before, behind))
    });
    match (class, numbers_meet) {
        (Some(CharClass::AsciiAlnum), false) => &["", "-", "_"],
        (Some(CharClass::AsciiAlnum), true) => &["-", "_"],
        _ => &[""],
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::text::plain_query_tokens;

    fn halves(word: &str) -> Vec<(&str, &str)> {
        let cuts = cuts(word).into_iter();
        cuts.filter_map(|cut| Some((word.get(..cut.end)?, word.get(cut.start..)?)))
            .collect()
    }

    fn joined(query: &str, position: usize) -> Vec<String> {
        let words = plain_query_tokens(query);
        joined_words(&words, position)
            .into_iter()
            .map(|joined| joined.text)
            .collect()
    }

    #[test]
    fn words_are_cut_between_characters_and_at_connectors() {
        assert_eq!(
            halves("tvrack"),
            [
                ("t", "vrack"),
                ("tv", "rack"),
                ("tvr", "ack"),
                ("tvra", "ck"),
                ("tvrac", "k")
            ]
        );
        assert_eq!(halves("wi-f"), [("w", "i-f"), ("wi", "f")]);
        assert_eq!(halves("林太郎"), [("林", "太郎"), ("林太", "郎")]);
        // Short words, and digits that belong to the same number.
        assert_eq!(halves("tvs"), Vec::new());
        assert_eq!(halves("5kg"), [("5", "kg")]);
        assert_eq!(halves("5g"), [("5", "g")]);
        assert_eq!(halves("ps5"), [("ps", "5")]);
        // `a 4` and `x 5` hardly ever are one word.
        assert_eq!(halves("a4"), Vec::new());
        assert_eq!(halves("x5"), Vec::new());
        assert_eq!(halves("a-4"), Vec::new());
        assert_eq!(halves("20260"), Vec::new());
        assert_eq!(halves("300ml"), [("300", "ml"), ("300m", "l")]);
        assert_eq!(halves("03-12"), [("03", "12")]);
    }

    #[test]
    fn neighbors_of_one_script_are_joined() {
        assert_eq!(joined("wi fi", 0), ["wifi", "wi-fi", "wi_fi"]);
        assert_eq!(joined("wi fi", 1), ["wifi", "wi-fi", "wi_fi"]);
        assert_eq!(joined("ねこ みみ", 0), ["ねこみみ"]);
        assert_eq!(
            joined("a b c d", 1),
            [
                "ab", "a-b", "a_b", "bc", "b-c", "b_c", "abc", "a-b-c", "a_b_c", "bcd", "b-c-d",
                "b_c_d",
                // Initials in a row are an abbreviation, however many there are.
                "abcd"
            ]
        );
        assert_eq!(joined("ねこ cafe", 0), Vec::<String>::new());
        assert_eq!(joined("cafe", 0), Vec::<String>::new());
        // Numbers only meet with a connector.
        assert_eq!(joined("xc90 2020", 0), ["xc90-2020", "xc90_2020"]);
    }
}
