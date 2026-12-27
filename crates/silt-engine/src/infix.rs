#![forbid(unsafe_code)]
//! Optional infix dictionary (`SectionKind::KanaInfix = 9`) for matching inside words.
//!
//! These are kana compounds (`カップ` -> `マグカップ`, `ヘッドホン` -> `ワイヤレスヘッドホン`),
//! ASCII words (`book` -> `macbook`, `shirt` -> `t-shirt`), and kanji compounds (`美術館` ->
//! `国立美術館`).
//!
//! Kana runs carry no word boundaries, so `マグカップ` is indexed as one term and only reachable
//! from its first character. The same goes for closed English compounds such as `macbook`. Indexing
//! every suffix as an ordinary term would fix recall but inflate postings and document lengths
//! (hurting latency and BM25F ranking). This section instead maps `suffix -> TermId`s, leaving
//! postings, term statistics, and field lengths untouched: a query resolves to the original
//! compound terms and reads only their existing posting lists.
//!
//! Whole words inside of a term ([`crate::parts`]) are looked up here as well. They can be shorter,
//! because the character in front of them is a part of the key (`-hdr`, `のえさ`).
//!
//! Kanji runs are indexed with their 2-grams, which cover queries of two characters. Longer ones
//! would have to be put together from several 2-grams that do not tell whether they belong together,
//! so they use this section as well.
//!
//! The section was introduced for kana, which is where its name comes from. Readers that only know
//! some of the scripts never look up tokens of the others, so they open the extended section
//! unchanged.
//!
//! Wire layout (Little-Endian, 8-byte aligned section start, CRC32C protected in TOC & Footer):
//! - `fst_len: u64`
//! - `fst_len` bytes: `fst::Map` of key -> `u64` byte offset into the term lists.
//!   - Kana: every suffix is a key of its own.
//!   - ASCII and kanji: a key is the shortest head (4+ ASCII characters or 3+ kanji) that at most 128 suffixes
//!     share. When more suffixes agree in all their bytes, or a suffix is shorter than that (`-tv`),
//!     the key is the suffix followed by `NUL`. No such key is a prefix of another, so each suffix
//!     belongs to exactly one.
//! - Term lists: LEB128 `count` (`>= 1`), then `count` LEB128 values (first `TermId` is absolute,
//!   subsequent ones are strictly positive deltas).

use fst::raw::{Fst, Node};
use fst::{IntoStreamer, Map, MapBuilder, Streamer};
use serde::{Deserialize, Serialize};

use crate::automaton::{
    ExpandedVocabMatch, PrefixAutomaton, TokenExpandOptions, VocabMatch, collect_typo_matches,
    guard_fst, resolved_matches, utf8_key,
};
use crate::error::{Result, SiltError};
use crate::format::{read_u64_le, read_varint, write_varint};
use crate::parts::{self, starts_with_connected_part, starts_with_word};
use crate::query::MatchKind;
use crate::text::{is_kana_char, is_kanji_char};
use crate::types::{ByteOffset, CharSpan, TermId};

/// Minimum characters in a query token (and in an indexed suffix) for kana infix matching.
///
/// Two-character kana fragments (`いす` in `あいすくりーむ`) are mostly accidental matches.
pub const MIN_KANA_INFIX_CHARS: usize = 3;

/// Maximum characters in a vocabulary term whose suffixes are indexed.
///
/// Suffix storage grows quadratically with term length, so unpunctuated kana prose is left out.
pub const MAX_KANA_INFIX_TERM_CHARS: usize = 64;

/// Letters that a query token and an indexed suffix must start with for ASCII infix matching.
///
/// English is written with spaces, so three-letter fragments (`red` in `wired`, `art` in `smart`)
/// are mostly accidental matches. Digits do not count, which keeps numbers and codes out.
pub const MIN_ASCII_INFIX_LETTERS: usize = 4;

/// Maximum characters in an ASCII vocabulary term whose suffixes are indexed.
///
/// Leaves out hex digests (32 characters and more) and UUIDs (36), whose suffixes are never
/// searched for but cannot share storage with anything.
pub const MAX_ASCII_INFIX_TERM_CHARS: usize = 31;

/// Minimum characters in a query token (and in an indexed suffix) for kanji infix matching.
///
/// Two characters are a 2-gram, which is indexed as a term of its own.
pub const MIN_KANJI_INFIX_CHARS: usize = 3;

/// Maximum characters in a kanji vocabulary term whose suffixes are indexed.
///
/// Compounds, names of institutions, and addresses are shorter. Longer runs are Chinese prose or
/// lists without separators.
pub const MAX_KANJI_INFIX_TERM_CHARS: usize = 64;

/// How the suffixes of a script are grouped under shared keys.
#[derive(Debug, Clone, Copy)]
struct BucketLayout {
    /// UTF-8 length of every character of the script, by which keys get longer.
    char_bytes: usize,
    /// Characters of the shortest key.
    min_key_chars: usize,
    /// Characters of the longest term. Its suffixes, and so all keys, are shorter.
    max_term_chars: usize,
}

const ASCII_BUCKETS: BucketLayout = BucketLayout {
    char_bytes: 1,
    min_key_chars: MIN_ASCII_INFIX_LETTERS,
    max_term_chars: MAX_ASCII_INFIX_TERM_CHARS,
};

const KANJI_BUCKETS: BucketLayout = BucketLayout {
    // Every character that `is_kanji_char` accepts lies between `U+0800` and `U+FFFF`.
    char_bytes: 3,
    min_key_chars: MIN_KANJI_INFIX_CHARS,
    max_term_chars: MAX_KANJI_INFIX_TERM_CHARS,
};

impl BucketLayout {
    /// Returns the UTF-8 length of a key with this many `chars`.
    const fn key_bytes(self, chars: usize) -> usize {
        chars.saturating_mul(self.char_bytes)
    }
}

/// Most suffixes that share one ASCII or kanji key.
///
/// Larger buckets take less space. Queries that end inside a bucket compare the token with every
/// term in it, which this limit keeps cheap.
const MAX_BUCKET_TERMS: usize = 128;

const FST_LEN_BYTES: usize = 8;

/// Longest term the reader follows, bounding the traversal of corrupted FST nodes.
pub(crate) const MAX_TERM_BYTES: usize = 65_535;

/// Scripts whose terms can be matched from the middle.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub struct InfixScripts {
    /// Kana compounds (`カップ` -> `マグカップ`).
    #[serde(default)]
    pub kana: bool,
    /// ASCII words (`book` -> `macbook`).
    #[serde(default)]
    pub ascii: bool,
    /// Kanji compounds (`美術館` -> `国立美術館`). Left out of the metadata when `false`, so indexes
    /// without them stay identical to those of older versions.
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub kanji: bool,
}

impl InfixScripts {
    /// Every supported script.
    pub const ALL: Self = Self {
        kana: true,
        ascii: true,
        kanji: true,
    };

    /// No script.
    pub const NONE: Self = Self {
        kana: false,
        ascii: false,
        kanji: false,
    };

    /// Kana only, as in every index written before ASCII words were supported.
    pub const KANA: Self = Self {
        kana: true,
        ..Self::NONE
    };

    /// ASCII words only.
    pub const ASCII: Self = Self {
        ascii: true,
        ..Self::NONE
    };

    /// Kanji compounds only.
    pub const KANJI: Self = Self {
        kanji: true,
        ..Self::NONE
    };

    /// Returns `true` when `token` is eligible for infix matching in one of these scripts.
    #[must_use]
    pub fn match_token(self, token: &str) -> bool {
        let is_inner_part = parts::is_inner_part(token);
        if token.is_ascii() {
            return self.ascii && (is_inner_part || is_ascii_infix_token(token));
        }
        (self.kana && (is_inner_part || is_kana_infix_token(token)))
            || (self.kanji && is_kanji_infix_token(token))
    }

    /// Yields every indexed proper suffix of a normalized vocabulary `term`, longest first.
    pub fn suffixes(self, term: &str) -> impl Iterator<Item = &str> {
        let kana = self.kana.then(|| kana_infix_suffixes(term));
        let ascii = self.ascii.then(|| ascii_infix_suffixes(term));
        let kanji = self.kanji.then(|| kanji_infix_suffixes(term));
        let kana = kana.into_iter().flatten();
        kana.chain(ascii.into_iter().flatten())
            .chain(kanji.into_iter().flatten())
    }
}

/// Returns `true` when `token` is eligible for kana infix matching.
#[must_use]
pub fn is_kana_infix_token(token: &str) -> bool {
    token.chars().count() >= MIN_KANA_INFIX_CHARS && token.chars().all(is_kana_char)
}

/// Returns `true` when `token` is eligible for ASCII infix matching.
#[must_use]
pub fn is_ascii_infix_token(token: &str) -> bool {
    let head = token.as_bytes().first_chunk::<MIN_ASCII_INFIX_LETTERS>();
    token.is_ascii() && head.is_some_and(|head| head.iter().all(u8::is_ascii_lowercase))
}

/// Returns `true` when `token` is eligible for kanji infix matching.
///
/// Such a token matches inside a longer run whatever [`QueryType`](crate::query::QueryType) says,
/// because shorter ones do as well: they are 2-grams, which are indexed for every position of a run.
#[must_use]
pub fn is_kanji_infix_token(token: &str) -> bool {
    token.chars().count() >= MIN_KANJI_INFIX_CHARS && token.chars().all(is_kanji_char)
}

/// Yields every indexed proper suffix of a normalized vocabulary `term`, longest first.
///
/// Yields nothing for non-kana terms. Suffixes that start with a character that cannot begin a
/// Japanese word (small kana, `ー`, `ん`) are skipped.
pub fn kana_infix_suffixes(term: &str) -> impl Iterator<Item = &str> {
    let char_count = term.chars().count();
    let eligible = char_count <= MAX_KANA_INFIX_TERM_CHARS && term.chars().all(is_kana_char);
    let suffix_count = if eligible {
        char_count.saturating_sub(MIN_KANA_INFIX_CHARS)
    } else {
        0
    };
    term.char_indices()
        .skip(1)
        .take(suffix_count)
        .filter(|&(_, ch)| can_start_kana_word(ch))
        .filter_map(|(byte_idx, _)| term.get(byte_idx..))
}

/// Yields every indexed proper suffix of a normalized kanji `term`, longest first.
///
/// Yields nothing for other terms. Suffixes that start with the iteration mark `々`, which only
/// repeats the character before it, are skipped.
pub fn kanji_infix_suffixes(term: &str) -> impl Iterator<Item = &str> {
    let char_count = term.chars().count();
    let eligible = char_count <= MAX_KANJI_INFIX_TERM_CHARS && term.chars().all(is_kanji_char);
    let suffix_count = if eligible {
        char_count.saturating_sub(MIN_KANJI_INFIX_CHARS)
    } else {
        0
    };
    term.char_indices()
        .skip(1)
        .take(suffix_count)
        .filter(|&(_, ch)| ch != '々')
        .filter_map(|(byte_idx, _)| term.get(byte_idx..))
}

/// Yields every indexed proper suffix of a normalized ASCII `term`, longest first.
///
/// A suffix starts with [`MIN_ASCII_INFIX_LETTERS`] letters and runs to the end of the term, so
/// `galaxybook4-pro` is found by `book`, `book4`, and `book4-pro`. Words behind a hyphen or underscore
/// can be shorter. Their suffixes start with that character (`-hdr` of `4k-hdr`), which sets them apart
/// from the middle of a word.
pub fn ascii_infix_suffixes(term: &str) -> impl Iterator<Item = &str> {
    let eligible = term.len() <= MAX_ASCII_INFIX_TERM_CHARS && term.is_ascii();
    let starts = if eligible { 1..term.len() } else { 0..0 };
    starts
        .filter_map(|start| term.get(start..))
        .filter(|&suffix| is_ascii_infix_token(suffix) || starts_with_connected_part(suffix))
}

/// Returns the characters of a normalized `term` that [`MatchKind::Infix`] matches for `token`: the
/// leftmost place where an indexed suffix has it as a whole word, or starts with it when `allow_prefix`
/// is set.
pub(crate) fn infix_span(term: &str, token: &str, allow_prefix: bool) -> Option<CharSpan> {
    let leads = parts::leads(token);
    InfixScripts::ALL.suffixes(term).find_map(|suffix| {
        let head = term.get(..term.len().checked_sub(suffix.len())?)?;
        let lead = leads.iter().find(|&lead| {
            let word = suffix.strip_prefix(lead);
            word.is_some_and(|word| starts_with_word(word, token, allow_prefix))
        })?;
        parts::may_precede(head, token).then(|| CharSpan {
            start: head.chars().count().saturating_add(lead.chars().count()),
            len: token.chars().count(),
        })
    })
}

const fn can_start_kana_word(ch: char) -> bool {
    !matches!(
        ch,
        'ー' | 'ん'
            | 'っ'
            | 'ゃ'
            | 'ゅ'
            | 'ょ'
            | 'ゎ'
            | 'ぁ'
            | 'ぃ'
            | 'ぅ'
            | 'ぇ'
            | 'ぉ'
            | 'ゕ'
            | 'ゖ'
    )
}

/// Encodes the `SectionKind::KanaInfix` section with only the kana suffixes of `terms`, where
/// `terms[i]` has `TermId(i)`.
///
/// # Errors
/// Returns [`SiltError::InvalidFormat`] if the vocabulary exceeds `u32` or FST construction fails.
pub fn encode_kana_infix_section<'a>(terms: impl IntoIterator<Item = &'a str>) -> Result<Vec<u8>> {
    encode_infix_section(terms, InfixScripts::KANA)
}

/// Encodes the `SectionKind::KanaInfix` section with the suffixes that `scripts` selects from
/// `terms`, where `terms[i]` has `TermId(i)`.
///
/// # Errors
/// Returns [`SiltError::InvalidFormat`] if the vocabulary exceeds `u32` or FST construction fails.
pub fn encode_infix_section<'a>(
    terms: impl IntoIterator<Item = &'a str>,
    scripts: InfixScripts,
) -> Result<Vec<u8>> {
    let mut kana: Vec<SuffixOfTerm<'_>> = Vec::new();
    let mut ascii: Vec<SuffixOfTerm<'_>> = Vec::new();
    let mut kanji: Vec<SuffixOfTerm<'_>> = Vec::new();
    for (idx, term) in terms.into_iter().enumerate() {
        let term_id = u32::try_from(idx)
            .map(TermId)
            .map_err(|_| SiltError::InvalidFormat("infix TermId exceeds u32::MAX".to_owned()))?;
        if scripts.kana {
            kana.extend(kana_infix_suffixes(term).map(|suffix| (suffix, term_id)));
        }
        if scripts.ascii {
            ascii.extend(ascii_infix_suffixes(term).map(|suffix| (suffix, term_id)));
        }
        if scripts.kanji {
            kanji.extend(kanji_infix_suffixes(term).map(|suffix| (suffix, term_id)));
        }
    }
    kana.sort_unstable();
    ascii.sort_unstable();
    kanji.sort_unstable();

    // Keys must be added in ascending byte order: ASCII, kana, and kanji. The only kanji before kana
    // is `々`, with which no suffix starts.
    let mut writer = SectionWriter::new();
    writer.add_buckets(&ascii, 0, ASCII_BUCKETS)?;
    for group in kana.chunk_by(|a, b| a.0 == b.0) {
        if let Some(&(suffix, _)) = group.first() {
            writer.add_list(suffix, group)?;
        }
    }
    writer.add_buckets(&kanji, 0, KANJI_BUCKETS)?;
    writer.finish()
}

type SuffixOfTerm<'a> = (&'a str, TermId);

struct SectionWriter {
    fst_builder: MapBuilder<Vec<u8>>,
    term_lists: Vec<u8>,
}

impl SectionWriter {
    fn new() -> Self {
        Self {
            fst_builder: MapBuilder::memory(),
            term_lists: Vec::new(),
        }
    }

    /// Adds sorted `suffixes` of one script that agree in their first `key_chars` characters.
    ///
    /// Suffixes are grouped under their first characters, and a group is split by the next character
    /// only while it is larger than [`MAX_BUCKET_TERMS`]. Compared with one key per suffix, this
    /// takes about a third of the space for ASCII. The recursion ends with the longest suffix.
    fn add_buckets(
        &mut self,
        suffixes: &[SuffixOfTerm<'_>],
        key_chars: usize,
        layout: BucketLayout,
    ) -> Result<()> {
        let Some(&(first, _)) = suffixes.first() else {
            return Ok(());
        };
        let key_len = layout.key_bytes(key_chars);
        if key_chars >= layout.min_key_chars && suffixes.len() <= MAX_BUCKET_TERMS {
            return self.add_list(head(first, key_len), suffixes);
        }
        let next_chars = key_chars.saturating_add(1);
        let next_len = layout.key_bytes(next_chars);
        for group in suffixes.chunk_by(|a, b| head(a.0, next_len) == head(b.0, next_len)) {
            match group.first() {
                Some(&(suffix, _)) if suffix.len() == key_len => {
                    self.add_list(&complete_suffix_key(suffix), group)?;
                }
                _ => self.add_buckets(group, next_chars, layout)?,
            }
        }
        Ok(())
    }

    /// Adds `key` with the ids of all terms in `suffixes`.
    fn add_list(&mut self, key: &str, suffixes: &[SuffixOfTerm<'_>]) -> Result<()> {
        let mut term_ids: Vec<u32> = suffixes.iter().map(|(_, id)| id.as_u32()).collect();
        term_ids.sort_unstable();
        term_ids.dedup();

        let offset = u64::try_from(self.term_lists.len())
            .map_err(|_| SiltError::InvalidFormat("infix term lists exceed u64::MAX".to_owned()))?;
        self.fst_builder.insert(key, offset).map_err(fst_error)?;
        let count = u32::try_from(term_ids.len())
            .map_err(|_| SiltError::InvalidFormat("infix term list exceeds u32::MAX".to_owned()))?;
        write_varint(count, &mut self.term_lists);
        let mut prev = 0_u32;
        for id in term_ids {
            write_varint(id.saturating_sub(prev), &mut self.term_lists);
            prev = id;
        }
        Ok(())
    }

    fn finish(self) -> Result<Vec<u8>> {
        let fst_bytes = self.fst_builder.into_inner().map_err(fst_error)?;
        let fst_len = u64::try_from(fst_bytes.len())
            .map_err(|_| SiltError::InvalidFormat("infix FST exceeds u64::MAX".to_owned()))?;
        let mut out = Vec::with_capacity(
            FST_LEN_BYTES
                .saturating_add(fst_bytes.len())
                .saturating_add(self.term_lists.len()),
        );
        out.extend_from_slice(&fst_len.to_le_bytes());
        out.extend_from_slice(&fst_bytes);
        out.extend_from_slice(&self.term_lists);
        Ok(out)
    }
}

/// Returns the first `len` bytes of `suffix`, or all of it if it is shorter.
fn head(suffix: &str, len: usize) -> &str {
    suffix.get(..len).unwrap_or(suffix)
}

/// Returns the key of the terms that end with `suffix`, for suffixes whose group had to be split.
///
/// `NUL` never occurs in a term and sorts before every other byte.
fn complete_suffix_key(suffix: &str) -> String {
    format!("{suffix}\0")
}

#[expect(
    clippy::needless_pass_by_value,
    reason = "used as a `map_err` callback, which passes the error by value"
)]
fn fst_error(err: fst::Error) -> SiltError {
    SiltError::InvalidFormat(format!("infix FST build: {err}"))
}

/// Zero-copy reader over a `SectionKind::KanaInfix` section.
pub struct KanaInfixDictionary<'a> {
    suffixes: Map<&'a [u8]>,
    term_lists: &'a [u8],
    term_count: u32,
}

impl std::fmt::Debug for KanaInfixDictionary<'_> {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("KanaInfixDictionary")
            .field("suffix_count", &self.suffixes.len())
            .field("term_count", &self.term_count)
            .finish_non_exhaustive()
    }
}

/// Best infix match found so far for a single vocabulary term.
#[derive(Debug, Clone, Copy)]
struct InfixCandidate {
    term_id: TermId,
    kind: MatchKind,
    /// UTF-8 length of the matched suffix, which locates it at the end of the term; `None` for ASCII
    /// and kanji matches, whose keys do not tell where the suffix starts.
    suffix_bytes: Option<usize>,
    /// Characters matched from the start of the suffix.
    matched_chars: usize,
}

impl<'a> KanaInfixDictionary<'a> {
    /// Validates the section layout in O(1) and returns a reader; term lists are validated on read.
    ///
    /// # Errors
    /// Returns [`SiltError::InvalidFormat`] if the section is truncated or its FST is malformed.
    pub fn parse(section: &'a [u8], term_count: u32) -> Result<Self> {
        let fst_len = usize::try_from(read_u64_le(section, 0)?)
            .map_err(|_| SiltError::InvalidFormat("infix FST length overflow".to_owned()))?;
        let body = section.get(FST_LEN_BYTES..).unwrap_or(&[]);
        let (fst_bytes, term_lists) = body
            .split_at_checked(fst_len)
            .ok_or_else(|| SiltError::InvalidFormat("infix FST length out of bounds".to_owned()))?;
        let suffixes = Map::new(fst_bytes)
            .map_err(|err| SiltError::InvalidFormat(format!("invalid infix FST: {err}")))?;
        Ok(Self {
            suffixes,
            term_lists,
            term_count,
        })
    }

    /// Adds infix matches for `token` to `matches`, keeping one entry per term with the
    /// highest-decay [`MatchKind`] and preserving ascending term order.
    ///
    /// A suffix is treated as a word of its own: it matches when `token` is a whole word at its start,
    /// or when it starts with `token` and prefix matching is allowed. Typo matching against suffixes
    /// runs only when nothing else matched, so tokens that already have results never pay for it. It is
    /// limited to kana: the parts of English and kanji compounds are short, and most of them are one
    /// edit away from an unrelated word.
    ///
    /// # Errors
    /// Returns [`SiltError::InvalidFormat`] if the dictionary or vocabulary bytes are corrupted.
    pub fn extend_matches(
        &self,
        vocabulary: &Map<&[u8]>,
        token: &str,
        options: TokenExpandOptions,
        matches: &mut Vec<ExpandedVocabMatch>,
    ) -> Result<()> {
        let mut extended = matches.iter().cloned().map(VocabMatch::from).collect();
        self.extend_vocab_matches(vocabulary, token, options, true, &mut extended)?;
        *matches = resolved_matches(extended)?;
        Ok(())
    }

    /// Same as [`Self::extend_matches`], but adds [`MatchKind::Infix`] entries without `term` and
    /// `matched_chars` unless `resolve_terms` is set. Recovering the text of a term from its ID costs
    /// more than everything else here once a token matches thousands of terms.
    pub(crate) fn extend_vocab_matches(
        &self,
        vocabulary: &Map<&[u8]>,
        token: &str,
        options: TokenExpandOptions,
        resolve_terms: bool,
        matches: &mut Vec<VocabMatch>,
    ) -> Result<()> {
        if !InfixScripts::ALL.match_token(token) {
            return Ok(());
        }
        let is_kana = is_kana_infix_token(token);
        let token_chars = token.chars().count();
        let allow_prefix = options.allow_prefix;
        let mut terms = TermReader::new(vocabulary.as_fst(), self.term_count)?;
        let mut candidates = Vec::new();

        if is_kana {
            for (suffix, offset) in self.suffixes_with(token, token, allow_prefix)? {
                let kind = MatchKind::Infix;
                self.add_candidates(&mut candidates, &suffix, offset, kind, token_chars)?;
            }
        } else {
            let layout = if parts::is_kana_pair(token) {
                None
            } else if token.is_ascii() {
                Some(ASCII_BUCKETS)
            } else {
                Some(KANJI_BUCKETS)
            };
            let term_ids = self.term_ids_with(token, allow_prefix, layout, &mut terms)?;
            candidates.extend(term_ids.into_iter().map(|term_id| InfixCandidate {
                term_id,
                kind: MatchKind::Infix,
                suffix_bytes: None,
                matched_chars: token_chars,
            }));
        }

        if is_kana && matches.is_empty() && candidates.is_empty() {
            for (suffix, offset, kind) in self.search_typos(token, options.max_typo_dist.min(2))? {
                let suffix_chars = suffix.chars().count();
                let offset = ByteOffset(offset);
                self.add_candidates(&mut candidates, &suffix, offset, kind, suffix_chars)?;
            }
        }
        if candidates.is_empty() {
            return Ok(());
        }
        // Keep one candidate per term: the highest decay, then the longest suffix, i.e. the
        // leftmost occurrence. Term lists arrive as ascending runs, which a stable sort merges cheaply.
        candidates.sort_by(|a, b| {
            a.term_id
                .cmp(&b.term_id)
                .then_with(|| b.kind.decay().total_cmp(&a.kind.decay()))
                .then_with(|| b.suffix_bytes.cmp(&a.suffix_bytes))
        });
        candidates.dedup_by_key(|candidate| candidate.term_id);

        // Prefix matches can number in the thousands, so matched candidates are marked and skipped
        // instead of being removed one by one.
        let mut already_matched = vec![false; candidates.len()];
        for existing in matches.iter_mut() {
            let Ok(at) = candidates.binary_search_by_key(&existing.term_id, |c| c.term_id) else {
                continue;
            };
            if let (Some(candidate), Some(seen)) = (candidates.get(at), already_matched.get_mut(at))
            {
                *seen = true;
                if candidate.kind.decay() > existing.kind.decay() {
                    existing.matched_chars = match &existing.term {
                        Some(term) => Some(candidate.char_span(term, token, allow_prefix)?),
                        None => None,
                    };
                    existing.kind = candidate.kind;
                }
            }
        }
        matches.reserve(candidates.len());
        for (candidate, seen) in candidates.into_iter().zip(already_matched) {
            if seen {
                continue;
            }
            let (term, matched_chars) = if resolve_terms || candidate.kind != MatchKind::Infix {
                let term = terms.read(candidate.term_id)?;
                let matched_chars = candidate.char_span(&term, token, allow_prefix)?;
                (Some(term), Some(matched_chars))
            } else {
                (None, None)
            };
            matches.push(VocabMatch {
                term,
                term_id: candidate.term_id,
                kind: candidate.kind,
                also_synonym: false,
                matched_chars,
            });
        }
        // Ids are assigned in ascending term order. Both parts are sorted, so a stable sort only merges.
        matches.sort_by_key(|m| m.term_id);
        Ok(())
    }

    /// Returns the terms with `token` as a whole word inside of them, or as the start of one when
    /// `allow_prefix` is set, in ascending order. The suffixes of the script of `token` are grouped by
    /// `layout`, or not at all.
    fn term_ids_with(
        &self,
        token: &str,
        allow_prefix: bool,
        layout: Option<BucketLayout>,
        terms: &mut TermReader<'_>,
    ) -> Result<Vec<TermId>> {
        let mut term_ids = Vec::new();
        let mut candidates = Vec::new();
        for lead in parts::leads(token) {
            let sought = format!("{lead}{token}");
            let bucket = layout.map(|layout| self.bucket_around(&sought, allow_prefix, layout));
            if let Some(bucket) = bucket.transpose()?.flatten() {
                candidates.extend(self.term_ids_at(bucket)?);
                continue;
            }
            // A suffix does not tell what is in front of it, which matters for kana.
            let found = if layout.is_some() {
                &mut term_ids
            } else {
                &mut candidates
            };
            for (_, offset) in self.suffixes_with(&sought, token, allow_prefix)? {
                found.extend(self.term_ids_at(offset)?);
            }
        }
        candidates.sort_unstable();
        candidates.dedup();
        for term_id in candidates {
            if infix_span(&terms.read(term_id)?, token, allow_prefix).is_some() {
                term_ids.push(term_id);
            }
        }
        // Sorting bare ids is much cheaper than sorting the candidates made from them.
        term_ids.sort_unstable();
        term_ids.dedup();
        Ok(term_ids)
    }

    /// Returns the term list of the bucket that has all suffixes with `sought`, if it also has others.
    fn bucket_around(
        &self,
        sought: &str,
        allow_prefix: bool,
        layout: BucketLayout,
    ) -> Result<Option<ByteOffset>> {
        // Not every suffix that starts with `sought` ends a word there.
        let longest = sought.len().saturating_sub(usize::from(allow_prefix));
        let key_lens =
            (layout.min_key_chars..layout.max_term_chars).map(|chars| layout.key_bytes(chars));
        for key_len in key_lens.take_while(|&len| len <= longest) {
            let key = head(sought, key_len);
            if let Some(offset) = guard_fst(|| self.suffixes.get(key))? {
                return Ok(Some(ByteOffset(offset)));
            }
        }
        Ok(None)
    }

    /// Returns the keys that start with `sought`, which ends with `token`, in ascending order. The token
    /// has to end a word there unless `allow_prefix` is set.
    fn suffixes_with(
        &self,
        sought: &str,
        token: &str,
        allow_prefix: bool,
    ) -> Result<Vec<(String, ByteOffset)>> {
        if allow_prefix {
            let keys = self.suffixes.search(PrefixAutomaton::new(sought));
            return collect_keys(keys);
        }
        let complete = self.suffixes.range().ge(sought);
        let mut found = collect_keys(complete.le(complete_suffix_key(sought)))?;
        for followers in parts::followers(token) {
            let first = format!("{sought}{}", followers.start());
            // No character of a term comes behind this one, so all keys with `last` are in front of it.
            let last = format!("{sought}{}{}", followers.end(), char::MAX);
            found.extend(collect_keys(self.suffixes.range().ge(first).le(last))?);
        }
        Ok(found)
    }

    fn search_typos(&self, token: &str, max_dist: usize) -> Result<Vec<(String, u64, MatchKind)>> {
        let longest_match = MAX_KANA_INFIX_TERM_CHARS.saturating_add(max_dist);
        if max_dist == 0 || token.chars().count() > longest_match {
            return Ok(Vec::new());
        }
        collect_typo_matches(&self.suffixes, token, max_dist)
    }

    fn add_candidates(
        &self,
        candidates: &mut Vec<InfixCandidate>,
        suffix: &str,
        offset: ByteOffset,
        kind: MatchKind,
        matched_chars: usize,
    ) -> Result<()> {
        let term_ids = self.term_ids_at(offset)?;
        candidates.extend(term_ids.into_iter().map(|term_id| InfixCandidate {
            term_id,
            kind,
            suffix_bytes: Some(suffix.len()),
            matched_chars,
        }));
        Ok(())
    }

    fn term_ids_at(&self, offset: ByteOffset) -> Result<Vec<TermId>> {
        let mut rest = usize::try_from(offset.as_u64())
            .ok()
            .and_then(|start| self.term_lists.get(start..))
            .ok_or_else(|| {
                SiltError::InvalidFormat("infix term list offset out of bounds".to_owned())
            })?;
        let count = usize::try_from(read_varint(&mut rest)?).unwrap_or(usize::MAX);
        // Every entry takes at least one byte, which bounds the allocation below.
        if count == 0 || count > rest.len() {
            return Err(SiltError::InvalidFormat(
                "invalid infix term list length".to_owned(),
            ));
        }
        let mut out = Vec::with_capacity(count);
        let mut prev: Option<u32> = None;
        for _ in 0..count {
            let value = read_varint(&mut rest)?;
            let id = match prev {
                None => Some(value),
                Some(p) if value > 0 => p.checked_add(value),
                Some(_) => None,
            }
            .filter(|&id| id < self.term_count)
            .ok_or_else(|| SiltError::InvalidFormat("invalid infix TermId sequence".to_owned()))?;
            prev = Some(id);
            out.push(TermId(id));
        }
        Ok(out)
    }
}

/// Returns all keys of `keys` with the offsets of their term lists.
fn collect_keys<K, S>(keys: K) -> Result<Vec<(String, ByteOffset)>>
where
    K: for<'k> IntoStreamer<'k, Into = S, Item = (&'k [u8], u64)>,
    S: for<'k> Streamer<'k, Item = (&'k [u8], u64)>,
{
    guard_fst(|| {
        let mut keys = keys.into_stream();
        let mut out = Vec::new();
        while let Some((key, offset)) = keys.next() {
            out.push((utf8_key(key)?.to_owned(), ByteOffset(offset)));
        }
        Ok(out)
    })?
}

impl InfixCandidate {
    /// Returns the characters of `term` that `token` matched.
    fn char_span(&self, term: &str, token: &str, allow_prefix: bool) -> Result<CharSpan> {
        let mismatch =
            || SiltError::InvalidFormat("infix suffix does not belong to its term".to_owned());
        let Some(suffix_bytes) = self.suffix_bytes else {
            return infix_span(term, token, allow_prefix).ok_or_else(mismatch);
        };
        let head = term
            .len()
            .checked_sub(suffix_bytes)
            .and_then(|head_bytes| term.get(..head_bytes))
            .ok_or_else(mismatch)?;
        Ok(CharSpan {
            start: head.chars().count(),
            len: self.matched_chars,
        })
    }
}

/// Recovers vocabulary terms from `TermId`s.
///
/// Ids are assigned in ascending term order, so every FST node covers one contiguous id range. The
/// path of the previous term is kept because neighbouring ids share most of it, which matters when
/// a short token matches tens of thousands of terms.
pub(crate) struct TermReader<'f> {
    fst: &'f Fst<&'f [u8]>,
    path: Vec<PathNode<'f>>,
    key: Vec<u8>,
}

struct PathNode<'f> {
    node: Node<'f>,
    first_id: u64,
    end_id: u64,
}

impl<'f> TermReader<'f> {
    pub(crate) fn new(fst: &'f Fst<&'f [u8]>, term_count: u32) -> Result<Self> {
        let root = PathNode {
            node: guard_fst(|| fst.root())?,
            first_id: 0,
            end_id: u64::from(term_count),
        };
        Ok(Self {
            fst,
            path: vec![root],
            key: Vec::new(),
        })
    }

    pub(crate) fn read(&mut self, term_id: TermId) -> Result<String> {
        self.read_str(term_id).map(str::to_owned)
    }

    /// Reuse the key buffer when checking candidates for a contiguous match.
    pub(crate) fn read_str(&mut self, term_id: TermId) -> Result<&str> {
        let id = u64::from(term_id.as_u32());
        while self.path.len() > 1
            && self
                .path
                .last()
                .is_some_and(|last| id < last.first_id || id >= last.end_id)
        {
            self.path.pop();
        }
        self.key.truncate(self.path.len().saturating_sub(1));
        guard_fst(|| self.descend(id))?
            .ok_or_else(|| SiltError::InvalidFormat("infix TermId has no term".to_owned()))?;
        utf8_key(&self.key)
    }

    /// Walks from the last kept node to the term `id`, extending `path` and `key`.
    fn descend(&mut self, id: u64) -> Option<()> {
        loop {
            let current = self.path.last()?;
            let node = &current.node;
            if current.first_id == id && node.is_final() {
                return Some(());
            }
            if self.key.len() >= MAX_TERM_BYTES {
                return None;
            }
            let relative_id = id.checked_sub(current.first_id)?;
            let mut child_idx = 0_usize;
            let mut end = node.len();
            while child_idx < end {
                let mid = child_idx.midpoint(end);
                if node.transition(mid).out.value() <= relative_id {
                    child_idx = mid.saturating_add(1);
                } else {
                    end = mid;
                }
            }
            let end_id = if child_idx < node.len() {
                let sibling = node.transition(child_idx).out.value();
                current.first_id.checked_add(sibling)?
            } else {
                current.end_id
            };
            let child = node.transition(child_idx.checked_sub(1)?);
            let first_id = current.first_id.checked_add(child.out.value())?;
            self.key.push(child.inp);
            self.path.push(PathNode {
                node: self.fst.node(child.addr),
                first_id,
                end_id,
            });
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    const TERMS: [&str; 6] = [
        "かっぷ",
        "こーひーかっぷ",
        "まぐかっぷ",
        "まぐかっぷほるだー",
        "わいやれすへっどほん",
        "陶器",
    ];

    fn vocabulary() -> Vec<u8> {
        let mut builder = MapBuilder::memory();
        for (id, term) in TERMS.iter().enumerate() {
            builder.insert(term, u64::try_from(id).unwrap()).unwrap();
        }
        builder.into_inner().unwrap()
    }

    fn expand(token: &str, allow_prefix: bool, max_typo_dist: usize) -> Vec<ExpandedVocabMatch> {
        let vocab_bytes = vocabulary();
        let vocab = Map::new(vocab_bytes.as_slice()).unwrap();
        let section = encode_kana_infix_section(TERMS).unwrap();
        let dict = KanaInfixDictionary::parse(&section, 6).unwrap();
        let mut matches = Vec::new();
        let options = TokenExpandOptions {
            allow_prefix,
            max_typo_dist,
            enable_synonyms: true,
        };
        dict.extend_matches(&vocab, token, options, &mut matches)
            .unwrap();
        matches
    }

    fn terms(matches: &[ExpandedVocabMatch]) -> Vec<&str> {
        matches.iter().map(|m| m.term.as_str()).collect()
    }

    #[test]
    fn suffixes_skip_unusable_starts_and_non_kana_terms() {
        let suffixes: Vec<&str> = kana_infix_suffixes("こーひーかっぷ").collect();
        assert_eq!(suffixes, vec!["ひーかっぷ", "かっぷ"]);
        assert_eq!(kana_infix_suffixes("かっぷ").count(), 0);
        assert_eq!(kana_infix_suffixes("陶器").count(), 0);
        assert_eq!(kana_infix_suffixes("wh-1000xm5").count(), 0);
        assert_eq!(kana_infix_suffixes(&"あ".repeat(64)).count(), 61);
        assert_eq!(kana_infix_suffixes(&"あ".repeat(65)).count(), 0);
    }

    #[test]
    fn ascii_suffixes_start_with_four_letters_or_a_connector() {
        let suffixes = |term| -> Vec<&str> { ascii_infix_suffixes(term).collect() };
        assert_eq!(suffixes("macbook"), ["acbook", "cbook", "book"]);
        assert_eq!(suffixes("t-shirt"), ["-shirt", "shirt", "hirt"]);
        assert_eq!(
            suffixes("galaxybook4-pro").iter().rev().nth(1),
            Some(&"book4-pro"),
            "the rest of the term follows the letters"
        );
        assert_eq!(suffixes("4k-hdr_10m"), ["-hdr_10m", "_10m"]);
        assert_eq!(suffixes("wh-1000xm5"), ["-1000xm5"]);
        for term in ["book", "usb-c", "8140100", "2026-12-23", "かっぷ", ""] {
            assert_eq!(suffixes(term), [""; 0], "{term}");
        }
        assert_eq!(ascii_infix_suffixes(&"a".repeat(31)).count(), 27);
        assert_eq!(ascii_infix_suffixes(&"a".repeat(32)).count(), 0);

        for token in ["book", "book4-pro"] {
            assert!(is_ascii_infix_token(token), "{token}");
        }
        for token in ["pro", "xm5", "4book", "wi-fi", "1000", "かっぷ", "bookか"] {
            assert!(!is_ascii_infix_token(token), "{token}");
        }
    }

    /// `(term, kind, matched characters)` of every match for `token` among sorted `terms`.
    fn infix_matches(
        terms: &[String],
        token: &str,
        allow_prefix: bool,
    ) -> Vec<(String, MatchKind, Option<CharSpan>)> {
        let vocab_bytes = Map::from_iter(terms.iter().zip(0_u64..))
            .unwrap()
            .into_fst()
            .into_inner();
        let vocab = Map::new(vocab_bytes.as_slice()).unwrap();
        let section =
            encode_infix_section(terms.iter().map(String::as_str), InfixScripts::ALL).unwrap();
        let term_count = u32::try_from(terms.len()).unwrap();
        let dict = KanaInfixDictionary::parse(&section, term_count).unwrap();
        let options = TokenExpandOptions {
            allow_prefix,
            max_typo_dist: 2,
            enable_synonyms: false,
        };
        let mut matches = Vec::new();
        dict.extend_matches(&vocab, token, options, &mut matches)
            .unwrap();
        let matches = matches.into_iter();
        matches.map(|m| (m.term, m.kind, m.matched_chars)).collect()
    }

    /// Enough terms that groups are split several letters deep, some of them down to the last one.
    fn crowded_ascii_terms() -> Vec<String> {
        let mut terms = vec!["まぐかっぷ".to_owned(), "wh-1000xm5".to_owned()];
        for a in 'a'..='z' {
            for b in 'a'..='n' {
                terms.push(format!("{a}{b}book"));
                terms.push(format!("{a}{b}books"));
                terms.push(format!("{a}bookshelf{b}"));
                terms.push(format!("{a}{b}-bookbook"));
                terms.push(format!("{a}boot{b}5"));
                terms.push(format!("{a}{b}book7-{a}"));
                terms.push(format!("{a}{b}-hub"));
                terms.push(format!("{a}{b}_hub{b}"));
                terms.push(format!("{a}{b}-hub_{b}{a}"));
                terms.push(format!("{a}hub{b}-h{b}7x"));
            }
        }
        terms.sort_unstable();
        terms
    }

    /// Same as [`crowded_ascii_terms`] for kanji, next to terms of the other scripts and a long one.
    fn crowded_kanji_terms() -> Vec<String> {
        let mut terms = vec![
            "まぐかっぷ".to_owned(),
            "macbook".to_owned(),
            "々美術館前".to_owned(),
            "国立美術館の前".to_owned(),
            "東".repeat(62) + "美術館",
        ];
        for a in '\u{5000}'..'\u{501A}' {
            for b in '\u{6000}'..'\u{600E}' {
                terms.push(format!("{a}{b}美術館"));
                terms.push(format!("{a}{b}美術館前"));
                terms.push(format!("{a}美術館別館{b}"));
                terms.push(format!("{a}々{b}美術館美術館"));
                terms.push(format!("{a}美術品{b}目"));
            }
        }
        terms.sort_unstable();
        terms
    }

    /// Same as [`crowded_ascii_terms`] for kana that `の` links to other words.
    fn crowded_kana_terms() -> Vec<String> {
        let mut terms = vec!["いのしし".to_owned(), "陶器".to_owned()];
        for a in 'あ'..='と' {
            for b in 'な'..='ほ' {
                terms.push(format!("{a}{b}のいす"));
                terms.push(format!("{b}{a}いす"));
                terms.push(format!("{a}{b}のいすず"));
                terms.push(format!("{a}{b}のいすのあし"));
            }
            terms.push(format!("{a}のいす"));
        }
        terms.sort_unstable();
        terms.dedup();
        terms
    }

    /// Returns the first character behind the start of `term` where `token` matches, without the
    /// dictionary or the rules it is built with.
    fn scan(term: &str, token: &str, allow_prefix: bool) -> Option<usize> {
        let last = token.chars().last().unwrap();
        let may_go_on = |next: char| match next {
            '-' | '_' => token.is_ascii(),
            '0'..='9' => last.is_ascii_lowercase(),
            'a'..='z' => last.is_ascii_digit(),
            'の' => is_kana_char(last),
            _ => false,
        };
        let starts = term.char_indices().enumerate().skip(1);
        let mut places = starts.filter(|&(start, (at, _))| {
            let (head, rest) = term.split_at(at);
            let behind = rest.strip_prefix(token);
            let ends = behind
                .is_some_and(|behind| allow_prefix || behind.chars().next().is_none_or(may_go_on));
            let is_anywhere = is_ascii_infix_token(token)
                || is_kana_infix_token(token)
                || is_kanji_infix_token(token);
            let starts = if is_anywhere {
                InfixScripts::ALL
                    .suffixes(term)
                    .any(|suffix| suffix == rest)
            } else if token.contains(|ch: char| ch.is_ascii_lowercase()) {
                head.ends_with(['-', '_'])
            } else {
                !token.is_ascii() && head.ends_with('の') && start > 2
            };
            starts && ends
        });
        places.next().map(|(start, _)| start)
    }

    /// Checks the matches for every token, with and without prefixes, against a scan of all `terms`.
    fn assert_matches_agree_with_a_scan(terms: &[String], tokens: &[&str]) {
        for &token in tokens {
            for allow_prefix in [false, true] {
                let len = token.chars().count();
                let expected: Vec<_> = terms
                    .iter()
                    .filter_map(|term| {
                        let start = scan(term, token, allow_prefix)?;
                        let chars = Some(CharSpan { start, len });
                        Some((term.clone(), MatchKind::Infix, chars))
                    })
                    .collect();
                let actual = infix_matches(terms, token, allow_prefix);
                assert_eq!(actual, expected, "{token} (prefix: {allow_prefix})");
            }
        }
    }

    #[test]
    fn words_behind_connectors_agree_with_a_scan_of_every_term() {
        let tokens = [
            "hub", "hu", "huba", "hub_aa", "hub_a", "ha7", "ha7x", "ha", "h7", "xm5", "1000xm5",
            "1000x", "10", "zz",
        ];
        let terms = crowded_ascii_terms();
        assert_matches_agree_with_a_scan(&terms, &tokens);
        assert_eq!(infix_matches(&terms, "hub", false).len(), 26 * 14 * 2);
        assert_eq!(infix_matches(&terms, "1000xm5", false).len(), 1);
    }

    #[test]
    fn linked_kana_agree_with_a_scan_of_every_term() {
        let terms = crowded_kana_terms();
        assert_matches_agree_with_a_scan(
            &terms,
            &["いす", "いすず", "あし", "しし", "すず", "のい"],
        );
        assert_eq!(infix_matches(&terms, "しし", true), []);
        let linked = terms.iter().filter(|term| term.ends_with("のあし")).count();
        assert_eq!(infix_matches(&terms, "あし", false).len(), linked);
    }

    #[test]
    fn kanji_suffixes_have_three_or_more_characters() {
        let suffixes = |term| -> Vec<&str> { kanji_infix_suffixes(term).collect() };
        assert_eq!(suffixes("国立美術館"), ["立美術館", "美術館"]);
        assert_eq!(suffixes("佐々木希望"), ["木希望"]);
        for term in [
            "美術館",
            "財布",
            "国立美術館の",
            "まぐかっぷ",
            "macbook",
            "",
        ] {
            assert_eq!(suffixes(term), [""; 0], "{term}");
        }
        assert_eq!(kanji_infix_suffixes(&"美".repeat(64)).count(), 61);
        assert_eq!(kanji_infix_suffixes(&"美".repeat(65)).count(), 0);

        for token in ["美術館", "佐々木", "国立美術館"] {
            assert!(is_kanji_infix_token(token), "{token}");
        }
        for token in ["美術", "美術館の", "かっぷ", "book", ""] {
            assert!(!is_kanji_infix_token(token), "{token}");
        }
    }

    /// The keys of a bucket are found by their length, which is the same for all kanji.
    #[test]
    fn all_kanji_have_the_same_utf8_length() {
        let mut kanji = ('\0'..=char::MAX).filter(|&ch| is_kanji_char(ch));
        assert!(kanji.all(|ch| ch.len_utf8() == KANJI_BUCKETS.char_bytes));
    }

    #[test]
    fn kanji_matches_agree_with_a_scan_of_every_term() {
        assert_matches_agree_with_a_scan(
            &crowded_kanji_terms(),
            &[
                "美術館",
                "美術館前",
                "美術館美",
                "美術館美術館",
                "美術館美術館前",
                "美術館別館",
                "美術館別館\u{6003}",
                "美術館別館\u{6003}\u{6003}",
                "美術品",
                "美術品\u{6004}目",
                "術館別",
                "館美術館",
                "\u{6005}美術館",
                "々\u{6005}美",
                "東東東美術館",
                "\u{5000}々\u{6005}",
                "水族館",
            ],
        );
    }

    #[test]
    fn kanji_tokens_never_match_with_typos() {
        let terms = ["市立図書館".to_owned()];
        assert_eq!(infix_matches(&terms, "立図書館", true).len(), 1);
        assert_eq!(infix_matches(&terms, "立図書室", true), []);
    }

    /// Versions up to v0.17.0 read the metadata of indexes without kanji suffixes unchanged.
    #[test]
    fn scripts_name_kanji_only_if_it_is_there() {
        let json = |scripts: InfixScripts| serde_json::to_string(&scripts).unwrap();
        assert_eq!(json(InfixScripts::ASCII), r#"{"kana":false,"ascii":true}"#);
        for scripts in [InfixScripts::ALL, InfixScripts::KANJI, InfixScripts::KANA] {
            let read: InfixScripts = serde_json::from_str(&json(scripts)).unwrap();
            assert_eq!(read, scripts);
        }
    }

    #[test]
    fn ascii_matches_agree_with_a_scan_of_every_term() {
        let tokens = [
            "book",
            "books",
            "bookb",
            "bookbook",
            "book7",
            "book7-a",
            "bookshelf",
            "bookshelfa",
            "bookshelfaa",
            "boot",
            "bootc5",
            "bootc55",
            "oksh",
            "shelf",
            "shelfn",
            "elfz",
            "boo5",
            "zzzz",
        ];
        assert_matches_agree_with_a_scan(&crowded_ascii_terms(), &tokens);
    }

    #[test]
    fn ascii_tokens_never_match_with_typos() {
        let terms = ["macbook".to_owned()];
        assert_eq!(infix_matches(&terms, "book", true).len(), 1);
        assert_eq!(infix_matches(&terms, "bool", true), []);
    }

    #[test]
    fn kana_matches_do_not_depend_on_other_terms() {
        for terms in [crowded_ascii_terms(), crowded_kanji_terms()] {
            let found = infix_matches(&terms, "かっぷ", true);
            assert_eq!(found.len(), 1);
            assert_eq!(found[0].0, "まぐかっぷ");
            // One typo away from the suffix.
            let with_typo = infix_matches(&terms, "くかっふ", true);
            assert_eq!(with_typo.len(), 1);
            assert_eq!(with_typo[0].1, MatchKind::Typo2);
        }
    }

    #[test]
    fn corrupted_bucket_keys_return_errors_without_panicking() {
        let terms = [
            "bookbook",
            "macbook",
            "notebooks",
            "usb-hub",
            "いすのあし",
            "国立美術館",
            "美術館別館",
        ];
        let term_count = u32::try_from(terms.len()).unwrap();
        let vocab_bytes = Map::from_iter(terms.iter().zip(0_u64..))
            .unwrap()
            .into_fst()
            .into_inner();
        let vocab = Map::new(vocab_bytes.as_slice()).unwrap();
        let section = encode_infix_section(terms, InfixScripts::ALL).unwrap();
        for idx in 0..section.len() {
            for flip in [0x01, 0x80, 0xFF] {
                let mut bad = section.clone();
                bad[idx] ^= flip;
                let Ok(dict) = KanaInfixDictionary::parse(&bad, term_count) else {
                    continue;
                };
                for (token, allow_prefix) in [
                    ("book", true),
                    ("books", true),
                    ("book", false),
                    ("美術館", true),
                    ("術館別館", true),
                    ("美術館", false),
                    ("hub", false),
                    ("hu", true),
                    ("あし", false),
                ] {
                    let options = TokenExpandOptions {
                        allow_prefix,
                        max_typo_dist: 1,
                        enable_synonyms: true,
                    };
                    let _ = dict.extend_matches(&vocab, token, options, &mut Vec::new());
                }
            }
        }
    }

    #[test]
    fn trailing_tokens_match_anywhere_and_other_tokens_only_word_endings() {
        let trailing = expand("かっぷ", true, 0);
        assert_eq!(
            terms(&trailing),
            vec!["こーひーかっぷ", "まぐかっぷ", "まぐかっぷほるだー"]
        );
        assert!(trailing.iter().all(|m| m.kind == MatchKind::Infix));
        assert_eq!(
            trailing[0].matched_chars,
            Some(CharSpan { start: 4, len: 3 })
        );
        assert_eq!(
            trailing[2].matched_chars,
            Some(CharSpan { start: 2, len: 3 })
        );

        assert_eq!(
            terms(&expand("かっぷ", false, 0)),
            vec!["こーひーかっぷ", "まぐかっぷ"]
        );
    }

    #[test]
    fn typo_matches_are_a_fallback_and_cover_the_whole_suffix() {
        let hits = expand("へっどぽん", true, 1);
        assert_eq!(terms(&hits), vec!["わいやれすへっどほん"]);
        assert_eq!(hits[0].kind, MatchKind::Typo1);
        assert_eq!(hits[0].matched_chars, Some(CharSpan { start: 5, len: 5 }));
        assert_eq!(terms(&expand("へっどぽん", true, 0)), [""; 0]);
        assert_eq!(terms(&expand("ほん", true, 2)), [""; 0]);
    }

    #[test]
    fn typo_matching_covers_tokens_beyond_the_dfa_limit() {
        let part = "かきくけこさしすせそ".repeat(4);
        let compound = format!("まぐ{part}");
        let vocab_bytes = Map::from_iter([(compound.as_str(), 0_u64)])
            .unwrap()
            .into_fst()
            .into_inner();
        let section = encode_kana_infix_section([compound.as_str()]).unwrap();
        let dict = KanaInfixDictionary::parse(&section, 1).unwrap();
        let kinds = |token: &str| -> Vec<MatchKind> {
            let vocab = Map::new(vocab_bytes.as_slice()).unwrap();
            let options = TokenExpandOptions {
                allow_prefix: true,
                max_typo_dist: 2,
                enable_synonyms: false,
            };
            let mut matches = Vec::new();
            dict.extend_matches(&vocab, token, options, &mut matches)
                .unwrap();
            matches.iter().map(|m| m.kind).collect()
        };
        assert_eq!(kinds(&part.replacen('さ', "た", 1)), [MatchKind::Typo1]);
        assert_eq!(kinds(&"た".repeat(40)), []);
        assert_eq!(kinds(&part.repeat(3)), []);
    }

    #[test]
    fn corrupted_sections_return_errors_without_panicking() {
        let vocab_bytes = vocabulary();
        let vocab = Map::new(vocab_bytes.as_slice()).unwrap();
        let section = encode_kana_infix_section(TERMS).unwrap();
        let options = TokenExpandOptions {
            allow_prefix: true,
            max_typo_dist: 1,
            enable_synonyms: true,
        };
        for len in 0..section.len() {
            if let Ok(dict) = KanaInfixDictionary::parse(&section[..len], 6) {
                let _ = dict.extend_matches(&vocab, "かっぷ", options, &mut Vec::new());
            }
        }
        for idx in 0..section.len() {
            for flip in [0x01, 0x80, 0xFF] {
                let mut bad = section.clone();
                bad[idx] ^= flip;
                if let Ok(dict) = KanaInfixDictionary::parse(&bad, 6) {
                    let _ = dict.extend_matches(&vocab, "かっぷ", options, &mut Vec::new());
                    let _ = dict.extend_matches(&vocab, "へっどぽん", options, &mut Vec::new());
                }
            }
        }
        // Valid layout whose term ids exceed the vocabulary must be rejected on read.
        let dict = KanaInfixDictionary::parse(&section, 1).unwrap();
        assert!(
            dict.extend_matches(&vocab, "かっぷ", options, &mut Vec::new())
                .is_err()
        );
    }

    #[test]
    fn term_reader_recovers_every_term_in_any_order() {
        let words = [
            "a",
            "ab",
            "abc",
            "b",
            "かっぷ",
            "かっぷる",
            "まぐ",
            "まぐかっぷ",
            "まぐろ",
            "陶器",
        ];
        let bytes = Map::from_iter(words.iter().copied().zip(0_u64..))
            .unwrap()
            .into_fst()
            .into_inner();
        let vocabulary = Map::new(bytes.as_slice()).unwrap();
        let mut reader = TermReader::new(vocabulary.as_fst(), 10).unwrap();
        let ids = (0..10_u32).chain((0..10).rev()).chain([7, 0, 7, 3, 9, 5]);
        for id in ids {
            let expected = words[usize::try_from(id).unwrap()];
            assert_eq!(reader.read(TermId(id)).unwrap(), expected);
        }
        assert!(reader.read(TermId(10)).is_err());
        assert_eq!(reader.read(TermId(4)).unwrap(), "かっぷ");
    }

    #[test]
    fn varints_round_trip_and_reject_overflow() {
        for value in [0, 1, 127, 128, 16_384, u32::MAX] {
            let mut buf = Vec::new();
            write_varint(value, &mut buf);
            let mut slice = buf.as_slice();
            assert_eq!(read_varint(&mut slice).unwrap(), value);
            assert_eq!(slice.len(), 0);
        }
        assert!(read_varint(&mut [0xFF, 0xFF, 0xFF, 0xFF, 0x7F].as_slice()).is_err());
        assert!(read_varint(&mut [0x80].as_slice()).is_err());
    }
}
