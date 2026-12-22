#![forbid(unsafe_code)]
//! FST automata for trailing-token prefix search and staged Damerau-Levenshtein typo tolerance.
//!
//! Both [`PrefixAutomaton`] and [`DamerauLevenshteinAutomaton`] operate directly on UTF-8 byte
//! transitions inside `fst::Map` with stack-allocated states (zero per-transition heap allocation).

use std::collections::BTreeMap;
use std::ops::Range;
use std::panic::{AssertUnwindSafe, catch_unwind};

use fst::raw::Fst;
use fst::{Automaton, IntoStreamer, Map, Streamer};

use crate::error::{Result, SiltError};
use crate::query::MatchKind;
use crate::text::{damerau_levenshtein_within, max_typo_distance};
use crate::types::{CharSpan, TermId};

/// Maximum Unicode character length supported by the stack-allocated DFA state.
const MAX_DFA_CHARS: usize = 31;

/// Fixed DP row width (`MAX_DFA_CHARS + 1`).
const MAX_ROW_LEN: usize = MAX_DFA_CHARS + 1;

/// Zero-allocation FST automaton matching all UTF-8 keys with a given byte prefix.
#[derive(Debug, Clone)]
pub struct PrefixAutomaton<'a> {
    prefix: &'a [u8],
}

impl<'a> PrefixAutomaton<'a> {
    /// Creates a new prefix automaton for `prefix`.
    #[must_use]
    pub const fn new(prefix: &'a str) -> Self {
        Self {
            prefix: prefix.as_bytes(),
        }
    }
}

/// State of [`PrefixAutomaton`]: `Some(matched_bytes)` while matching or past prefix, `None` if dead.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum PrefixState {
    /// Currently matched `matched` bytes of prefix (saturating at `prefix.len()`).
    Matching(usize),
    /// Prefix mismatch; this branch cannot match.
    Dead,
}

impl Automaton for PrefixAutomaton<'_> {
    type State = PrefixState;

    fn start(&self) -> Self::State {
        PrefixState::Matching(0)
    }

    fn is_match(&self, state: &Self::State) -> bool {
        matches!(*state, PrefixState::Matching(n) if n >= self.prefix.len())
    }

    fn can_match(&self, state: &Self::State) -> bool {
        !matches!(*state, PrefixState::Dead)
    }

    fn will_always_match(&self, state: &Self::State) -> bool {
        matches!(*state, PrefixState::Matching(n) if n >= self.prefix.len())
    }

    fn accept(&self, state: &Self::State, byte: u8) -> Self::State {
        match *state {
            PrefixState::Dead => PrefixState::Dead,
            PrefixState::Matching(matched) => {
                if matched >= self.prefix.len() {
                    PrefixState::Matching(matched)
                } else if self.prefix.get(matched) == Some(&byte) {
                    PrefixState::Matching(matched.saturating_add(1))
                } else {
                    PrefixState::Dead
                }
            }
        }
    }
}

/// Stack-allocated UTF-8 state for [`DamerauLevenshteinAutomaton`].
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct DamerauState {
    /// OSA DP row `i - 2` (used for adjacent transposition checks).
    prev2: [u8; MAX_ROW_LEN],
    /// OSA DP row `i - 1` (current distance row after last complete char).
    prev1: [u8; MAX_ROW_LEN],
    /// Previous decoded Unicode scalar value (for adjacent transposition).
    last_char: Option<char>,
    /// In-progress UTF-8 bytes for the current Unicode scalar value.
    utf8_buf: [u8; 4],
    /// Number of bytes buffered in `utf8_buf` (`0..=4`).
    utf8_len: u8,
    /// Expected UTF-8 byte length for the in-progress character (`0` when idle).
    utf8_expected: u8,
    /// `true` once no suffix can ever reach edit distance `<= max_dist`.
    dead: bool,
}

impl DamerauState {
    const fn dead() -> Self {
        Self {
            prev2: [u8::MAX; MAX_ROW_LEN],
            prev1: [u8::MAX; MAX_ROW_LEN],
            last_char: None,
            utf8_buf: [0; 4],
            utf8_len: 0,
            utf8_expected: 0,
            dead: true,
        }
    }
}

/// UTF-8 Optimal String Alignment (restricted Damerau-Levenshtein) FST automaton.
///
/// Counts insertion, deletion, substitution, and adjacent character transposition each as cost `1`
/// on Unicode scalar values, pruning dead FST subtries immediately.
#[derive(Debug, Clone)]
pub struct DamerauLevenshteinAutomaton {
    query: [char; MAX_DFA_CHARS],
    query_len: usize,
    max_dist: u8,
}

impl DamerauLevenshteinAutomaton {
    /// Builds a Damerau-Levenshtein automaton if `query` has `<= 31` Unicode chars.
    ///
    /// Returns `None` if `query` exceeds the stack-allocated length limit (callers fall back to
    /// streaming verification).
    #[must_use]
    pub fn new(query_str: &str, max_dist: u8) -> Option<Self> {
        let mut query = ['\0'; MAX_DFA_CHARS];
        let mut len = 0_usize;
        for ch in query_str.chars() {
            let slot = query.get_mut(len)?;
            *slot = ch;
            len = len.saturating_add(1);
        }
        Some(Self {
            query,
            query_len: len,
            max_dist,
        })
    }

    fn advance_char(&self, state: &DamerauState, cur_char: char) -> DamerauState {
        let cap = self.max_dist.saturating_add(1);
        let row_len = self.query_len.saturating_add(1);
        let mut curr = [cap; MAX_ROW_LEN];

        let prev1_0 = state.prev1.first().copied().unwrap_or(cap);
        if let Some(slot) = curr.first_mut() {
            *slot = prev1_0.saturating_add(1).min(cap);
        }

        let mut curr_min = curr.first().copied().unwrap_or(cap);
        let mut prev1_min = prev1_0;

        for idx in 0..self.query_len {
            let col = idx.saturating_add(1);
            let q_ch = self.query.get(idx).copied().unwrap_or('\0');
            let cost = u8::from(cur_char != q_ch);

            let up = state.prev1.get(col).copied().unwrap_or(cap);
            prev1_min = prev1_min.min(up);

            let del = up.saturating_add(1);
            let ins = curr.get(idx).copied().unwrap_or(cap).saturating_add(1);
            let sub = state
                .prev1
                .get(idx)
                .copied()
                .unwrap_or(cap)
                .saturating_add(cost);
            let mut best = del.min(ins).min(sub);

            if idx > 0
                && let Some(prev_char) = state.last_char
                && prev_char == q_ch
                && self.query.get(idx.saturating_sub(1)) == Some(&cur_char)
            {
                let trans = state
                    .prev2
                    .get(idx.saturating_sub(1))
                    .copied()
                    .unwrap_or(cap)
                    .saturating_add(1);
                best = best.min(trans);
            }

            best = best.min(cap);
            if let Some(slot) = curr.get_mut(col) {
                *slot = best;
            }
            curr_min = curr_min.min(best);
        }

        // Exact pruning invariant: the next char can only reach `<= max_dist` either from
        // `curr` (requires `curr_min <= max_dist`) or via transposition from `state.prev1`
        // (requires `prev1_min + 1 <= max_dist`, i.e., `prev1_min < max_dist`).
        let dead = curr_min > self.max_dist && prev1_min >= self.max_dist;
        let _ = row_len;

        DamerauState {
            prev2: state.prev1,
            prev1: curr,
            last_char: Some(cur_char),
            utf8_buf: [0; 4],
            utf8_len: 0,
            utf8_expected: 0,
            dead,
        }
    }
}

impl Automaton for DamerauLevenshteinAutomaton {
    type State = DamerauState;

    fn start(&self) -> Self::State {
        let cap = self.max_dist.saturating_add(1);
        let mut prev1 = [cap; MAX_ROW_LEN];
        for col in 0..=self.query_len {
            let val = u8::try_from(col).unwrap_or(cap).min(cap);
            if let Some(slot) = prev1.get_mut(col) {
                *slot = val;
            }
        }
        DamerauState {
            prev2: [cap; MAX_ROW_LEN],
            prev1,
            last_char: None,
            utf8_buf: [0; 4],
            utf8_len: 0,
            utf8_expected: 0,
            dead: false,
        }
    }

    fn is_match(&self, state: &Self::State) -> bool {
        !state.dead
            && state.utf8_len == 0
            && state.prev1.get(self.query_len).copied().unwrap_or(u8::MAX) <= self.max_dist
    }

    fn can_match(&self, state: &Self::State) -> bool {
        !state.dead
    }

    fn accept(&self, state: &Self::State, byte: u8) -> Self::State {
        if state.dead {
            return DamerauState::dead();
        }

        let mut next = *state;
        if next.utf8_len == 0 {
            let expected = match byte {
                0x00..=0x7F => 1,
                0xC2..=0xDF => 2,
                0xE0..=0xEF => 3,
                0xF0..=0xF4 => 4,
                _ => return DamerauState::dead(),
            };
            next.utf8_buf[0] = byte;
            next.utf8_len = 1;
            next.utf8_expected = expected;
        } else {
            if (byte & 0xC0) != 0x80 {
                return DamerauState::dead();
            }
            let pos = usize::from(next.utf8_len);
            if let Some(slot) = next.utf8_buf.get_mut(pos) {
                *slot = byte;
            } else {
                return DamerauState::dead();
            }
            next.utf8_len = next.utf8_len.saturating_add(1);
        }

        if next.utf8_len < next.utf8_expected {
            return next;
        }

        let char_len = usize::from(next.utf8_len);
        let Some(slice) = next.utf8_buf.get(0..char_len) else {
            return DamerauState::dead();
        };
        let Ok(s) = std::str::from_utf8(slice) else {
            return DamerauState::dead();
        };
        let Some(ch) = s.chars().next() else {
            return DamerauState::dead();
        };

        self.advance_char(&next, ch)
    }
}

/// Single FST-expanded vocabulary match for a query token.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ExpandedVocabMatch {
    /// Matched normalized UTF-8 vocabulary term; `None` for prefix and kana infix matches collected
    /// without their text ([`crate::infix::KanaInfixDictionary::extend_matches`]).
    pub term: Option<String>,
    /// Term identifier mapped in the FST.
    pub term_id: TermId,
    /// Best match kind (highest decay) achieved for this vocabulary term.
    pub kind: MatchKind,
    /// Matched characters inside `term` when only an inner part of it matched
    /// (kana infix matches); `None` when the whole term or its prefix matched, or `term` is `None`.
    pub matched_chars: Option<CharSpan>,
}

/// Per-token expansion controls for [`expand_fst_token_with_options`].
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct TokenExpandOptions {
    /// Whether prefix expansion (`MatchKind::Prefix`) is enabled for this token.
    pub allow_prefix: bool,
    /// Maximum Damerau-Levenshtein edit distance (`0`, `1`, or `2`) allowed for this token.
    pub max_typo_dist: usize,
    /// Whether configured synonyms (`MatchKind::Synonym`) are expanded for this token.
    pub enable_synonyms: bool,
}

/// Expands a single normalized query token against `fst_map` using default staged typo thresholds
/// (`4` / `8`), trailing prefix, and synonym expansion.
///
/// Deduplicates terms by keeping the highest-decay [`MatchKind`].
///
/// # Errors
/// Returns [`SiltError::InvalidFormat`] if FST traversal encounters corrupted bytes or out-of-range
/// term IDs.
pub fn expand_fst_token(
    fst_map: &Map<&[u8]>,
    token: &str,
    is_trailing: bool,
    synonyms: &BTreeMap<String, Vec<String>>,
    term_count: u32,
) -> Result<Vec<ExpandedVocabMatch>> {
    expand_fst_token_with_options(
        fst_map,
        token,
        TokenExpandOptions {
            allow_prefix: is_trailing,
            max_typo_dist: max_typo_distance(token.chars().count()),
            enable_synonyms: true,
        },
        synonyms,
        term_count,
    )
}

/// Expands a single normalized query token against `fst_map` with explicit prefix, typo distance,
/// and synonym toggles.
///
/// # Errors
/// Returns [`SiltError::InvalidFormat`] if FST traversal encounters corrupted bytes or out-of-range
/// term IDs.
pub fn expand_fst_token_with_options(
    fst_map: &Map<&[u8]>,
    token: &str,
    options: TokenExpandOptions,
    synonyms: &BTreeMap<String, Vec<String>>,
    term_count: u32,
) -> Result<Vec<ExpandedVocabMatch>> {
    expand_fst_token_with_variants(fst_map, token, options, synonyms, &[], term_count)
}

/// Expands a single normalized query token against `fst_map` with explicit prefix, typo distance,
/// synonym toggles, and extra exact-decay language variants (such as `ignorePlurals` forms).
///
/// # Errors
/// Returns [`SiltError::InvalidFormat`] if FST traversal encounters corrupted bytes or out-of-range
/// term IDs.
pub fn expand_fst_token_with_variants(
    fst_map: &Map<&[u8]>,
    token: &str,
    options: TokenExpandOptions,
    synonyms: &BTreeMap<String, Vec<String>>,
    extra_exact_variants: &[String],
    term_count: u32,
) -> Result<Vec<ExpandedVocabMatch>> {
    expand_vocabulary(
        fst_map,
        token,
        options,
        synonyms,
        extra_exact_variants,
        term_count,
        true,
    )
}

/// Same as [`expand_fst_token_with_variants`], but leaves `term` empty for prefix matches unless
/// `resolve_prefix_terms` is set. A short prefix covers tens of thousands of terms, and only
/// `explain` output ever reads their text.
pub(crate) fn expand_vocabulary(
    fst_map: &Map<&[u8]>,
    token: &str,
    options: TokenExpandOptions,
    synonyms: &BTreeMap<String, Vec<String>>,
    extra_exact_variants: &[String],
    term_count: u32,
    resolve_prefix_terms: bool,
) -> Result<Vec<ExpandedVocabMatch>> {
    let mut matches: Vec<ExpandedVocabMatch> = Vec::new();
    let mut add = |term: Option<String>, term_id: TermId, kind: MatchKind| {
        matches.push(ExpandedVocabMatch {
            term,
            term_id,
            kind,
            matched_chars: None,
        });
    };

    // 1. Exact lookup (original token + any exact-decay language variants)
    let exact_forms = std::iter::once(token).chain(extra_exact_variants.iter().map(String::as_str));
    for form in exact_forms {
        if let Some(term_id) = lookup_term(fst_map, form, term_count)? {
            add(Some(form.to_owned()), term_id, MatchKind::Exact);
        }
    }

    // 2. Prefix search (when allowed by `QueryType`)
    if options.allow_prefix && resolve_prefix_terms {
        let automaton = PrefixAutomaton::new(token);
        for (term, term_id) in collect_fst_matches(fst_map, automaton, term_count)? {
            add(Some(term), term_id, MatchKind::Prefix);
        }
    } else if options.allow_prefix {
        for term_id in prefix_term_ids(fst_map.as_fst(), token, term_count)? {
            add(None, TermId(term_id), MatchKind::Prefix);
        }
    }

    // 3. Staged Damerau-Levenshtein DFA
    let max_dist = options.max_typo_dist.min(2);
    if max_dist > 0 {
        let max_dist_u8 = u8::try_from(max_dist).unwrap_or(2);
        if let Some(dfa) = DamerauLevenshteinAutomaton::new(token, max_dist_u8) {
            for (term, term_id) in collect_fst_matches(fst_map, dfa, term_count)? {
                if let Some(kind) = classify_typo_kind(token, &term, max_dist) {
                    add(Some(term), term_id, kind);
                }
            }
        } else {
            // Long token fallback (> 31 chars): stream FST linearly.
            let long_matches = collect_long_typo_fallback(fst_map, token, max_dist, term_count)?;
            for (term, term_id, kind) in long_matches {
                add(Some(term), term_id, kind);
            }
        }
    }

    // 4. Synonym expansion (`decay = 0.60`)
    if options.enable_synonyms
        && let Some(syns) = synonyms.get(token)
    {
        for syn in syns {
            if let Some(term_id) = lookup_term(fst_map, syn, term_count)? {
                add(Some(syn.clone()), term_id, MatchKind::Synonym);
            }
        }
    }

    // Keep the highest decay per term. Ids follow the term order, so the result is ordered by term
    // too. The sort is stable, which lets the earlier source win on equal decay.
    matches.sort_by(|a, b| {
        a.term_id
            .cmp(&b.term_id)
            .then_with(|| b.kind.decay().total_cmp(&a.kind.decay()))
    });
    matches.dedup_by_key(|m| m.term_id);
    Ok(matches)
}

/// Runs an FST traversal, converting a panic on corrupted bytes into an error.
fn guard_fst<T>(traverse: impl FnOnce() -> T) -> Result<T> {
    catch_unwind(AssertUnwindSafe(traverse))
        .map_err(|_| SiltError::InvalidFormat("corrupted FST traversal state".to_owned()))
}

fn lookup_term(fst_map: &Map<&[u8]>, term: &str, term_count: u32) -> Result<Option<TermId>> {
    guard_fst(|| fst_map.get(term))?
        .map(|raw_id| validate_term_id(raw_id, term_count))
        .transpose()
}

/// Returns the ids of all terms starting with `prefix`.
///
/// Ids are assigned in ascending term order, so these terms own one contiguous range, and finding its
/// two ends costs `O(term length)` no matter how many terms are in between.
fn prefix_term_ids(fst: &Fst<&[u8]>, prefix: &str, term_count: u32) -> Result<Range<u32>> {
    let Some((first, last)) = guard_fst(|| prefix_value_bounds(fst, prefix.as_bytes()))? else {
        return Ok(0..0);
    };
    let first = validate_term_id(first, term_count)?.as_u32();
    let last = validate_term_id(last, term_count)?.as_u32();
    Ok(first..last.saturating_add(1))
}

/// Returns the values of the first and last key starting with `prefix`.
fn prefix_value_bounds(fst: &Fst<&[u8]>, prefix: &[u8]) -> Option<(u64, u64)> {
    let mut node = fst.root();
    let mut output = 0_u64;
    for &byte in prefix {
        let transition = node.transition(node.find_input(byte)?);
        output = output.saturating_add(transition.out.value());
        node = fst.node(transition.addr);
    }

    let mut first_node = node;
    let mut first = output;
    while !first_node.is_final() {
        if first_node.is_empty() {
            return None;
        }
        let transition = first_node.transition(0);
        first = first.saturating_add(transition.out.value());
        first_node = fst.node(transition.addr);
    }
    first = first.saturating_add(first_node.final_output().value());

    let mut last = output;
    while let Some(last_transition) = node.len().checked_sub(1) {
        let transition = node.transition(last_transition);
        last = last.saturating_add(transition.out.value());
        node = fst.node(transition.addr);
    }
    Some((first, last.saturating_add(node.final_output().value())))
}

fn collect_fst_matches<A: Automaton>(
    fst_map: &Map<&[u8]>,
    automaton: A,
    term_count: u32,
) -> Result<Vec<(String, TermId)>> {
    let raw_pairs = catch_unwind(AssertUnwindSafe(|| {
        let mut stream = fst_map.search(automaton).into_stream();
        let mut out = Vec::new();
        while let Some((k, v)) = stream.next() {
            out.push((k.to_vec(), v));
        }
        out
    }))
    .map_err(|_| SiltError::InvalidFormat("corrupted FST automaton traversal".to_owned()))?;

    let mut out = Vec::with_capacity(raw_pairs.len());
    for (key_bytes, raw_id) in raw_pairs {
        let term = String::from_utf8(key_bytes)
            .map_err(|_| SiltError::InvalidFormat("non-UTF-8 term in FST".to_owned()))?;
        let term_id = validate_term_id(raw_id, term_count)?;
        out.push((term, term_id));
    }
    Ok(out)
}

fn collect_long_typo_fallback(
    fst_map: &Map<&[u8]>,
    token: &str,
    max_dist: usize,
    term_count: u32,
) -> Result<Vec<(String, TermId, MatchKind)>> {
    let raw_pairs = catch_unwind(AssertUnwindSafe(|| {
        let mut stream = fst_map.stream();
        let mut out = Vec::new();
        while let Some((k, v)) = stream.next() {
            if let Ok(s) = std::str::from_utf8(k)
                && let Some(kind) = classify_typo_kind(token, s, max_dist)
            {
                out.push((s.to_owned(), v, kind));
            }
        }
        out
    }))
    .map_err(|_| SiltError::InvalidFormat("corrupted FST stream traversal".to_owned()))?;

    let mut out = Vec::with_capacity(raw_pairs.len());
    for (term, raw_id, kind) in raw_pairs {
        let term_id = validate_term_id(raw_id, term_count)?;
        out.push((term, term_id, kind));
    }
    Ok(out)
}

pub(crate) fn classify_typo_kind(
    token: &str,
    candidate: &str,
    max_dist: usize,
) -> Option<MatchKind> {
    if candidate == token {
        return Some(MatchKind::Exact);
    }
    match damerau_levenshtein_within(token, candidate, max_dist) {
        Some(1) => Some(MatchKind::Typo1),
        Some(2) => Some(MatchKind::Typo2),
        _ => None,
    }
}

fn validate_term_id(raw_id: u64, term_count: u32) -> Result<TermId> {
    let id = u32::try_from(raw_id)
        .map_err(|_| SiltError::InvalidFormat("FST TermId exceeds u32::MAX".to_owned()))?;
    if id >= term_count {
        return Err(SiltError::InvalidFormat(format!(
            "FST TermId {id} out of bounds (term_count={term_count})"
        )));
    }
    Ok(TermId(id))
}

#[cfg(test)]
mod tests {
    use std::collections::BTreeSet;

    use fst::MapBuilder;

    use super::*;

    fn build_test_fst(terms: &[&str]) -> Map<Vec<u8>> {
        let mut sorted: Vec<&str> = terms.to_vec();
        sorted.sort_unstable();
        sorted.dedup();
        let mut builder = MapBuilder::memory();
        for (idx, term) in sorted.iter().enumerate() {
            builder
                .insert(term.as_bytes(), u64::try_from(idx).unwrap())
                .unwrap();
        }
        Map::new(builder.into_inner().unwrap()).unwrap()
    }

    #[test]
    fn prefix_and_damerau_dfa_match_bruteforce_exactly() {
        let vocab = [
            "macbook",
            "macbookpro",
            "wh-1000xm5",
            "wf-1000xm5",
            "まぐかっぷ",
            "まぐかばー",
            "まぐねっと",
            "すし",
            "すしおけ",
            "陶器",
            "財布",
            "本革長財布",
            "鍋",
        ];
        let owned_map = build_test_fst(&vocab);
        let map = Map::new(owned_map.as_fst().as_bytes()).unwrap();
        let term_count = u32::try_from(vocab.len()).unwrap();

        let empty_syns = BTreeMap::new();

        // Prefix test
        let prefix_hits = expand_fst_token(&map, "まぐか", true, &empty_syns, term_count).unwrap();
        let prefix_terms: BTreeSet<&str> = prefix_hits
            .iter()
            .filter_map(|m| m.term.as_deref())
            .collect();
        assert_eq!(prefix_terms, BTreeSet::from(["まぐかっぷ", "まぐかばー"]));
        assert!(prefix_hits.iter().all(|m| m.kind == MatchKind::Prefix));

        // Adjacent swap dist 1 (ASCII + JA)
        let typo_en = expand_fst_token(&map, "mabcook", false, &empty_syns, term_count).unwrap();
        assert_eq!(typo_en.len(), 1);
        assert_eq!(typo_en[0].term.as_deref(), Some("macbook"));
        assert_eq!(typo_en[0].kind, MatchKind::Typo1);

        let typo_ja = expand_fst_token(&map, "まぐかっぶ", false, &empty_syns, term_count).unwrap();
        assert_eq!(typo_ja.len(), 1);
        assert_eq!(typo_ja[0].term.as_deref(), Some("まぐかっぷ"));
        assert_eq!(typo_ja[0].kind, MatchKind::Typo1);

        // Dist 2 on 8+ char token
        let typo_2 = expand_fst_token(&map, "wh-1000mx5", false, &empty_syns, term_count).unwrap();
        assert!(
            typo_2
                .iter()
                .any(|m| m.term.as_deref() == Some("wh-1000xm5") && m.kind == MatchKind::Typo1)
        );
        assert!(
            typo_2
                .iter()
                .any(|m| m.term.as_deref() == Some("wf-1000xm5") && m.kind == MatchKind::Typo2)
        );

        // Synonym expansion test
        let mut syns = BTreeMap::new();
        syns.insert("らっぷとっぷ".to_owned(), vec!["macbook".to_owned()]);
        let syn_hits = expand_fst_token(&map, "らっぷとっぷ", false, &syns, term_count).unwrap();
        assert_eq!(syn_hits.len(), 1);
        assert_eq!(syn_hits[0].term.as_deref(), Some("macbook"));
        assert_eq!(syn_hits[0].kind, MatchKind::Synonym);

        // Compare DamerauLevenshteinAutomaton against brute-force on every vocab term
        for query in [
            "mabcook",
            "まぐかっぶ",
            "wh-1000mx5",
            "しすおけ",
            "まぐかっぷ",
        ] {
            let max_d = max_typo_distance(query.chars().count());
            let dfa =
                DamerauLevenshteinAutomaton::new(query, u8::try_from(max_d).unwrap()).unwrap();
            let got: BTreeSet<String> = collect_fst_matches(&map, dfa, term_count)
                .unwrap()
                .into_iter()
                .map(|(t, _)| t)
                .collect();
            let expected: BTreeSet<String> = vocab
                .iter()
                .filter(|&&t| damerau_levenshtein_within(query, t, max_d).is_some())
                .map(|&t| t.to_owned())
                .collect();
            assert_eq!(got, expected, "DFA mismatch for query `{query}`");
        }
    }

    #[test]
    fn prefix_id_range_matches_a_scan_of_the_vocabulary() {
        let vocab = [
            "a",
            "ab",
            "abc",
            "abd",
            "b",
            "ba",
            "かっぷ",
            "かば",
            "かばん",
            "鍋",
            "鍋敷き",
        ];
        let owned_map = build_test_fst(&vocab);
        let map = Map::new(owned_map.as_fst().as_bytes()).unwrap();
        let term_count = u32::try_from(vocab.len()).unwrap();
        let options = TokenExpandOptions {
            allow_prefix: true,
            max_typo_dist: 0,
            enable_synonyms: false,
        };

        for prefix in [
            "", "a", "ab", "abc", "abcd", "ac", "b", "か", "かば", "鍋", "鍋敷", "z",
        ] {
            let expected: Vec<u32> = (0..term_count)
                .zip(vocab)
                .filter_map(|(id, term)| term.starts_with(prefix).then_some(id))
                .collect();
            let range = prefix_term_ids(map.as_fst(), prefix, term_count).unwrap();
            assert_eq!(range.collect::<Vec<u32>>(), expected, "prefix `{prefix}`");

            let expand = |resolve| {
                let synonyms = BTreeMap::new();
                expand_vocabulary(&map, prefix, options, &synonyms, &[], term_count, resolve)
                    .unwrap()
            };
            let (named, unnamed) = (expand(true), expand(false));
            let ids_and_kinds = |matches: &[ExpandedVocabMatch]| -> Vec<(TermId, MatchKind)> {
                matches.iter().map(|m| (m.term_id, m.kind)).collect()
            };
            assert_eq!(ids_and_kinds(&named), ids_and_kinds(&unnamed));
            assert!(named.iter().all(|m| m.term.is_some()));
        }
        assert!(
            prefix_term_ids(map.as_fst(), "鍋", 3).is_err(),
            "ids beyond the term table are rejected"
        );
    }
}
