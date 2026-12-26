#![forbid(unsafe_code)]
//! FST automata for trailing-token prefix search and staged Damerau-Levenshtein typo tolerance.
//!
//! Both [`PrefixAutomaton`] and [`DamerauLevenshteinAutomaton`] operate directly on UTF-8 byte
//! transitions inside `fst::Map` with stack-allocated states (zero per-transition heap allocation).

use std::collections::{BTreeMap, HashMap};
use std::ops::Range;
use std::panic::{AssertUnwindSafe, catch_unwind};

use fst::raw::{Fst, Node};
use fst::{Automaton, IntoStreamer, Map, Streamer};

use crate::error::{Result, SiltError};
use crate::parts::followers;
use crate::query::MatchKind;
use crate::text::{damerau_levenshtein_within, is_kanji_char, max_typo_distance};
use crate::types::{CharSpan, TermId};

/// Maximum Unicode character length supported by the stack-allocated DFA state.
const MAX_DFA_CHARS: usize = 31;

/// DP cells kept on each side of the diagonal, which limits the supported edit distance.
const BAND_HALF: usize = 2;

/// DP cells kept per row.
const BAND: usize = 2 * BAND_HALF + 1;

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

/// Compact UTF-8 state for [`DamerauLevenshteinAutomaton`].
///
/// A DP cell is at least as large as its distance from the diagonal, so only the five cells
/// around the diagonal can be within the edit limit. The others are not stored.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub struct DamerauState {
    /// OSA DP row `chars - 1` (used for adjacent transposition checks).
    prev2: [u8; BAND],
    /// OSA DP row `chars` (current distance row after the last complete char).
    prev1: [u8; BAND],
    /// Number of complete characters consumed.
    chars: u32,
    /// Previous Unicode scalar value (for adjacent transposition).
    last_char: u32,
    /// In-progress character.
    utf8: Utf8Decoder,
    /// `true` once no suffix can ever reach edit distance `<= max_dist`.
    dead: bool,
}

impl DamerauState {
    const DEAD: Self = Self {
        prev2: [u8::MAX; BAND],
        prev1: [u8::MAX; BAND],
        chars: 0,
        last_char: NO_CHAR,
        utf8: Utf8Decoder::IDLE,
        dead: true,
    };
}

/// Not a Unicode scalar value, so it never equals a query character.
const NO_CHAR: u32 = u32::MAX;

/// Decodes UTF-8 one byte at a time.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
struct Utf8Decoder {
    /// Bits of the character read so far.
    bits: u32,
    /// Continuation bytes still missing.
    pending: u8,
}

/// Result of feeding one byte to a [`Utf8Decoder`].
enum Utf8Step {
    Char(u32),
    Partial(Utf8Decoder),
    Invalid,
}

impl Utf8Decoder {
    const IDLE: Self = Self {
        bits: 0,
        pending: 0,
    };

    fn feed(self, byte: u8) -> Utf8Step {
        let (bits, pending) = if self.pending == 0 {
            match byte {
                0x00..=0x7F => return Utf8Step::Char(u32::from(byte)),
                0xC2..=0xDF => (u32::from(byte & 0x1F), 1),
                0xE0..=0xEF => (u32::from(byte & 0x0F), 2),
                0xF0..=0xF4 => (u32::from(byte & 0x07), 3),
                _ => return Utf8Step::Invalid,
            }
        } else if byte & 0xC0 == 0x80 {
            let bits = (self.bits << 6) | u32::from(byte & 0x3F);
            (bits, self.pending.saturating_sub(1))
        } else {
            return Utf8Step::Invalid;
        };
        if pending == 0 {
            Utf8Step::Char(bits)
        } else {
            Utf8Step::Partial(Self { bits, pending })
        }
    }
}

/// UTF-8 Optimal String Alignment (restricted Damerau-Levenshtein) FST automaton.
///
/// Counts insertion, deletion, substitution, and adjacent character transposition each as cost `1`
/// on Unicode scalar values, pruning dead FST subtries immediately.
#[derive(Debug, Clone)]
pub struct DamerauLevenshteinAutomaton {
    query: [u32; MAX_DFA_CHARS],
    query_len: usize,
    max_dist: u8,
}

impl DamerauLevenshteinAutomaton {
    /// Builds a Damerau-Levenshtein automaton if `query` has `<= 31` Unicode chars and `max_dist`
    /// is at most `2`.
    ///
    /// Returns `None` beyond these limits (callers fall back to streaming verification).
    #[must_use]
    pub fn new(query_str: &str, max_dist: u8) -> Option<Self> {
        if usize::from(max_dist) > BAND_HALF {
            return None;
        }
        let mut query = [NO_CHAR; MAX_DFA_CHARS];
        let mut len = 0_usize;
        for ch in query_str.chars() {
            let slot = query.get_mut(len)?;
            *slot = u32::from(ch);
            len = len.saturating_add(1);
        }
        Some(Self {
            query,
            query_len: len,
            max_dist,
        })
    }

    /// Returns the first query position holding `cur_char`, or [`OTHER_CLASS`].
    fn char_class(&self, cur_char: u32) -> usize {
        self.query
            .iter()
            .take(self.query_len)
            .position(|&q_ch| q_ch == cur_char)
            .unwrap_or(OTHER_CLASS)
    }

    /// Returns the edit distance between the query and the consumed key when it is within the limit.
    fn distance(&self, state: &DamerauState) -> Option<u8> {
        if state.dead || state.utf8.pending != 0 {
            return None;
        }
        let chars = usize::try_from(state.chars).ok()?;
        let cell = self
            .query_len
            .saturating_add(BAND_HALF)
            .checked_sub(chars)?;
        state
            .prev1
            .get(cell)
            .copied()
            .filter(|&dist| dist <= self.max_dist)
    }

    fn advance_char(&self, state: &DamerauState, cur_char: u32) -> DamerauState {
        let cap = self.max_dist.saturating_add(1);
        let row = usize::try_from(state.chars)
            .unwrap_or(usize::MAX)
            .saturating_add(1);
        let mut curr = [cap; BAND];
        let mut left = cap;
        let mut curr_min = cap;

        // Cell `k` of row `r` holds DP column `r + k - BAND_HALF`. The cell above is therefore at
        // `k + 1` of the previous row, while diagonal and transposition cells stay at `k`.
        for (k, slot) in curr.iter_mut().enumerate() {
            let Some(col) = row.saturating_add(k).checked_sub(BAND_HALF) else {
                continue;
            };
            if col > self.query_len {
                break;
            }
            let up = state.prev1.get(k.saturating_add(1)).copied().unwrap_or(cap);
            let mut best = up.min(left).saturating_add(1);
            if let Some(idx) = col.checked_sub(1) {
                let q_ch = self.query.get(idx).copied().unwrap_or(NO_CHAR);
                let diagonal = state.prev1.get(k).copied().unwrap_or(cap);
                best = best.min(diagonal.saturating_add(u8::from(cur_char != q_ch)));
                if q_ch == state.last_char
                    && let Some(before) = idx.checked_sub(1)
                    && self.query.get(before) == Some(&cur_char)
                {
                    let swapped = state.prev2.get(k).copied().unwrap_or(cap);
                    best = best.min(swapped.saturating_add(1));
                }
            }
            best = best.min(cap);
            *slot = best;
            left = best;
            curr_min = curr_min.min(best);
        }

        // Exact pruning invariant: the next char can only reach `<= max_dist` either from
        // `curr` (requires `curr_min <= max_dist`) or via transposition from `state.prev1`
        // (requires `prev1_min + 1 <= max_dist`, i.e., `prev1_min < max_dist`).
        let prev1_min = state.prev1.iter().copied().min().unwrap_or(cap);
        DamerauState {
            prev2: state.prev1,
            prev1: curr,
            chars: state.chars.saturating_add(1),
            last_char: cur_char,
            utf8: Utf8Decoder::IDLE,
            dead: curr_min > self.max_dist && prev1_min >= self.max_dist,
        }
    }
}

impl Automaton for DamerauLevenshteinAutomaton {
    type State = DamerauState;

    fn start(&self) -> Self::State {
        let cap = self.max_dist.saturating_add(1);
        let mut prev1 = [cap; BAND];
        for (k, slot) in prev1.iter_mut().enumerate() {
            if let Some(col) = k.checked_sub(BAND_HALF)
                && col <= self.query_len
            {
                *slot = u8::try_from(col).unwrap_or(cap).min(cap);
            }
        }
        DamerauState {
            prev2: [cap; BAND],
            prev1,
            dead: false,
            ..DamerauState::DEAD
        }
    }

    fn is_match(&self, state: &Self::State) -> bool {
        self.distance(state).is_some()
    }

    fn can_match(&self, state: &Self::State) -> bool {
        !state.dead
    }

    fn accept(&self, state: &Self::State, byte: u8) -> Self::State {
        if state.dead {
            return DamerauState::DEAD;
        }
        match state.utf8.feed(byte) {
            Utf8Step::Char(ch) => self.advance_char(state, ch),
            Utf8Step::Partial(utf8) => DamerauState { utf8, ..*state },
            Utf8Step::Invalid => DamerauState::DEAD,
        }
    }
}

/// Character classes: one per query position plus one for every other character.
const CLASSES: usize = MAX_DFA_CHARS + 1;

/// Class of characters that do not occur in the query.
const OTHER_CLASS: usize = MAX_DFA_CHARS;

/// Transition that has not been computed yet.
const UNKNOWN_STATE: u32 = u32::MAX;

/// Transition table of a [`DamerauLevenshteinAutomaton`], filled in while a dictionary is walked.
///
/// All characters outside the query behave the same, so even a walk over a large dictionary visits
/// only a few hundred distinct states and rarely has to compute a DP row.
struct TypoTable<'a> {
    dfa: &'a DamerauLevenshteinAutomaton,
    states: Vec<DamerauState>,
    ids: HashMap<DamerauState, u32>,
    /// State after reading a character of `class` in `state`, at `state * CLASSES + class`.
    next: Vec<u32>,
    /// What may follow each state, computed when a walk first gets there.
    followers: Vec<Option<Followers>>,
    /// Distinct characters of the query in ascending order.
    alphabet: Vec<char>,
    /// Backs [`Followers::Only`].
    query_chars: Vec<QueryChar>,
    ascii_class: [u8; 128],
}

/// Characters that can follow a state without ending the walk.
#[derive(Debug, Clone)]
enum Followers {
    /// Any character, because there is an edit left to spend on it.
    Any,
    /// Only the characters at these positions of [`TypoTable::query_chars`], in ascending order.
    Only(Range<usize>),
}

/// A character of the query and the state it leads to.
#[derive(Debug, Clone, Copy)]
struct QueryChar {
    utf8: [u8; 4],
    len: usize,
    state: u32,
}

impl QueryChar {
    fn bytes(&self) -> &[u8] {
        self.utf8.get(..self.len).unwrap_or(&[])
    }
}

/// Position in a [`TypoTable`] plus the bytes of an unfinished character.
#[derive(Debug, Clone, Copy)]
struct TypoCursor {
    state: u32,
    utf8: Utf8Decoder,
}

impl TypoCursor {
    /// State `0` of every [`TypoTable`] is [`DamerauState::DEAD`].
    const DEAD: Self = Self {
        state: 0,
        utf8: Utf8Decoder::IDLE,
    };

    const fn is_dead(self) -> bool {
        self.state == Self::DEAD.state
    }
}

impl<'a> TypoTable<'a> {
    fn new(dfa: &'a DamerauLevenshteinAutomaton) -> Self {
        let mut ascii_class = [0; 128];
        for (code, slot) in (0_u32..).zip(&mut ascii_class) {
            *slot = u8::try_from(dfa.char_class(code)).unwrap_or(0);
        }
        let query = dfa.query.iter().copied();
        let mut alphabet: Vec<char> = query.filter_map(char::from_u32).collect();
        alphabet.sort_unstable();
        alphabet.dedup();
        Self {
            dfa,
            states: vec![DamerauState::DEAD],
            ids: HashMap::new(),
            next: vec![TypoCursor::DEAD.state; CLASSES],
            followers: vec![None],
            alphabet,
            query_chars: Vec::new(),
            ascii_class,
        }
    }

    fn start(&mut self) -> TypoCursor {
        TypoCursor {
            state: self.state_id(self.dfa.start()),
            utf8: Utf8Decoder::IDLE,
        }
    }

    fn state_id(&mut self, state: DamerauState) -> u32 {
        if state.dead {
            return TypoCursor::DEAD.state;
        }
        if let Some(&id) = self.ids.get(&state) {
            return id;
        }
        let id = u32::try_from(self.states.len()).unwrap_or(TypoCursor::DEAD.state);
        self.states.push(state);
        self.next
            .resize(self.states.len().saturating_mul(CLASSES), UNKNOWN_STATE);
        self.followers.push(None);
        self.ids.insert(state, id);
        id
    }

    fn accept(&mut self, cursor: TypoCursor, byte: u8) -> TypoCursor {
        match cursor.utf8.feed(byte) {
            Utf8Step::Char(ch) => TypoCursor {
                state: self.advance(cursor.state, ch),
                utf8: Utf8Decoder::IDLE,
            },
            Utf8Step::Partial(utf8) => TypoCursor { utf8, ..cursor },
            Utf8Step::Invalid => TypoCursor::DEAD,
        }
    }

    fn advance(&mut self, state: u32, cur_char: u32) -> u32 {
        let class = usize::try_from(cur_char)
            .ok()
            .and_then(|code| self.ascii_class.get(code))
            .map_or_else(
                || self.dfa.char_class(cur_char),
                |&class| usize::from(class),
            );
        self.advance_class(state, class)
    }

    fn advance_class(&mut self, state: u32, class: usize) -> u32 {
        let from = usize::try_from(state).unwrap_or(0);
        let slot = from.saturating_mul(CLASSES).saturating_add(class);
        match self.next.get(slot) {
            Some(&next) if next != UNKNOWN_STATE => next,
            _ => self.compute(from, class, slot),
        }
    }

    #[cold]
    fn compute(&mut self, from: usize, class: usize, slot: usize) -> u32 {
        let Some(state) = self.states.get(from).copied() else {
            return TypoCursor::DEAD.state;
        };
        let class_char = self.dfa.query.get(class).copied().unwrap_or(NO_CHAR);
        let next = self.state_id(self.dfa.advance_char(&state, class_char));
        if let Some(cell) = self.next.get_mut(slot) {
            *cell = next;
        }
        next
    }

    /// Returns what can follow `cursor`. Inside a character that is always [`Followers::Any`], as only
    /// states that accept any character are walked byte by byte.
    fn followers(&mut self, cursor: TypoCursor) -> Followers {
        let state = usize::try_from(cursor.state).unwrap_or(0);
        if cursor.utf8.pending != 0 {
            return Followers::Any;
        }
        if let Some(Some(known)) = self.followers.get(state) {
            return known.clone();
        }
        let followers = self.compute_followers(cursor.state);
        if let Some(slot) = self.followers.get_mut(state) {
            *slot = Some(followers.clone());
        }
        followers
    }

    #[cold]
    fn compute_followers(&mut self, state: u32) -> Followers {
        if self.advance_class(state, OTHER_CLASS) != TypoCursor::DEAD.state {
            return Followers::Any;
        }
        let start = self.query_chars.len();
        for ch in self.alphabet.clone() {
            let next = self.advance(state, u32::from(ch));
            if next != TypoCursor::DEAD.state {
                let mut utf8 = [0; 4];
                let len = ch.encode_utf8(&mut utf8).len();
                self.query_chars.push(QueryChar {
                    utf8,
                    len,
                    state: next,
                });
            }
        }
        Followers::Only(start..self.query_chars.len())
    }

    /// Returns the edit distance of the key read so far when it is within the limit.
    fn distance(&self, cursor: TypoCursor) -> Option<u8> {
        if cursor.utf8.pending != 0 {
            return None;
        }
        let state = self.states.get(usize::try_from(cursor.state).ok()?)?;
        self.dfa.distance(state)
    }
}

/// One node on the current path of [`walk_typos`].
struct WalkFrame<'f> {
    node: Node<'f>,
    output: u64,
    cursor: TypoCursor,
    /// Length of the key that leads here.
    key_len: usize,
    followers: Followers,
    /// Next transition to look at when any character may follow.
    next: usize,
}

/// Returns every key within the edit distance of `dfa` in ascending order, with its value and
/// distance.
///
/// `fst`'s own stream decodes the child node of every transition before asking the automaton about
/// it. Typo automata reject almost all of them, so this walk asks first. Once the edits are used up,
/// only a few characters of the query can follow, and those are looked up instead of being searched
/// for among all transitions of the node.
fn walk_typos(fst: &Fst<&[u8]>, dfa: &DamerauLevenshteinAutomaton) -> Vec<(Vec<u8>, u64, u8)> {
    let mut out = Vec::new();
    let mut table = TypoTable::new(dfa);
    let mut key: Vec<u8> = Vec::new();
    let start = table.start();
    let mut stack = vec![WalkFrame {
        node: fst.root(),
        output: 0,
        cursor: start,
        key_len: 0,
        followers: table.followers(start),
        next: 0,
    }];
    while let Some(frame) = stack.last_mut() {
        key.truncate(frame.key_len);
        let (node, output, cursor) = match &mut frame.followers {
            Followers::Any => {
                if frame.next >= frame.node.len() {
                    stack.pop();
                    continue;
                }
                let transition = frame.node.transition(frame.next);
                frame.next = frame.next.saturating_add(1);
                let cursor = table.accept(frame.cursor, transition.inp);
                if cursor.is_dead() {
                    continue;
                }
                key.push(transition.inp);
                let node = fst.node(transition.addr);
                (node, transition.out.value(), cursor)
            }
            Followers::Only(positions) => {
                let Some(follower) = positions.next().and_then(|at| table.query_chars.get(at))
                else {
                    stack.pop();
                    continue;
                };
                let Some((node, output)) = descend(fst, frame.node, follower.bytes()) else {
                    continue;
                };
                key.extend_from_slice(follower.bytes());
                let cursor = TypoCursor {
                    state: follower.state,
                    utf8: Utf8Decoder::IDLE,
                };
                (node, output, cursor)
            }
        };
        let output = frame.output.saturating_add(output);
        if node.is_final()
            && let Some(distance) = table.distance(cursor)
        {
            let value = output.saturating_add(node.final_output().value());
            out.push((key.clone(), value, distance));
        }
        stack.push(WalkFrame {
            node,
            output,
            cursor,
            key_len: key.len(),
            followers: table.followers(cursor),
            next: 0,
        });
    }
    out
}

/// Follows `bytes` from `node` and returns the node they lead to with the sum of the outputs.
fn descend<'f>(fst: &'f Fst<&[u8]>, node: Node<'f>, bytes: &[u8]) -> Option<(Node<'f>, u64)> {
    let mut node = node;
    let mut output = 0_u64;
    for &byte in bytes {
        let transition = node.transition(node.find_input(byte)?);
        output = output.saturating_add(transition.out.value());
        node = fst.node(transition.addr);
    }
    Some((node, output))
}

/// Returns every key of `fst_map` within `max_dist` edits of `token` in ascending order, with its
/// value and match kind.
pub(crate) fn collect_typo_matches(
    fst_map: &Map<&[u8]>,
    token: &str,
    max_dist: usize,
) -> Result<Vec<(String, u64, MatchKind)>> {
    let dfa = u8::try_from(max_dist)
        .ok()
        .and_then(|dist| DamerauLevenshteinAutomaton::new(token, dist));
    let Some(dfa) = dfa else {
        // Tokens beyond the DFA limit (> 31 chars) are compared with every key.
        return guard_fst(|| {
            let mut out = Vec::new();
            let mut stream = fst_map.stream();
            while let Some((key, value)) = stream.next() {
                let term = utf8_key(key)?;
                if let Some(kind) = classify_typo_kind(token, term, max_dist) {
                    out.push((term.to_owned(), value, kind));
                }
            }
            Ok(out)
        })?;
    };
    guard_fst(|| walk_typos(fst_map.as_fst(), &dfa))?
        .into_iter()
        .map(|(key, value, distance)| {
            let term = utf8_key(&key)?.to_owned();
            let kind = match distance {
                0 => MatchKind::Exact,
                1 => MatchKind::Typo1,
                _ => MatchKind::Typo2,
            };
            Ok((term, value, kind))
        })
        .collect()
}

pub(crate) fn utf8_key(key: &[u8]) -> Result<&str> {
    std::str::from_utf8(key)
        .map_err(|_| SiltError::InvalidFormat("non-UTF-8 key in FST".to_owned()))
}

/// Single FST-expanded vocabulary match for a query token.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ExpandedVocabMatch {
    /// Matched normalized UTF-8 vocabulary term.
    pub term: String,
    /// Term identifier mapped in the FST.
    pub term_id: TermId,
    /// Best match kind (highest decay) achieved for this vocabulary term.
    pub kind: MatchKind,
    /// Matched characters inside `term` when only an inner part of it matched
    /// (infix matches); `None` when the whole term or its prefix matched.
    pub matched_chars: Option<CharSpan>,
}

/// [`ExpandedVocabMatch`] whose text may be left out, because a short token matches tens of thousands
/// of terms and only `explain` output ever reads their text.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct VocabMatch {
    /// Matched term; `None` for prefix and infix matches collected without their text.
    pub(crate) term: Option<String>,
    pub(crate) term_id: TermId,
    pub(crate) kind: MatchKind,
    /// 同じ語に誤字一致が優先された場合も、誤字を許可しない列では同義語として使える。
    pub(crate) also_synonym: bool,
    /// See [`ExpandedVocabMatch::matched_chars`]; also `None` when `term` is.
    pub(crate) matched_chars: Option<CharSpan>,
}

impl From<ExpandedVocabMatch> for VocabMatch {
    fn from(resolved: ExpandedVocabMatch) -> Self {
        Self {
            term: Some(resolved.term),
            term_id: resolved.term_id,
            kind: resolved.kind,
            also_synonym: false,
            matched_chars: resolved.matched_chars,
        }
    }
}

/// Converts matches that were collected with their text.
pub(crate) fn resolved_matches(matches: Vec<VocabMatch>) -> Result<Vec<ExpandedVocabMatch>> {
    let resolved = matches.into_iter().map(|m| {
        let term = m.term.ok_or_else(|| {
            SiltError::InvalidFormat(format!("term {} has no text", m.term_id.as_u32()))
        })?;
        Ok(ExpandedVocabMatch {
            term,
            term_id: m.term_id,
            kind: m.kind,
            matched_chars: m.matched_chars,
        })
    });
    resolved.collect()
}

/// Per-token expansion controls for [`expand_fst_token_with_options`].
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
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
    resolved_matches(expand_vocabulary(
        fst_map,
        token,
        options,
        synonyms,
        extra_exact_variants,
        term_count,
        true,
    )?)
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
) -> Result<Vec<VocabMatch>> {
    let mut matches: Vec<VocabMatch> = Vec::new();
    let mut add = |term: Option<String>, term_id: TermId, kind: MatchKind| {
        matches.push(VocabMatch {
            term,
            term_id,
            kind,
            also_synonym: false,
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
        for (term, raw_id, kind) in collect_typo_matches(fst_map, token, max_dist)? {
            add(Some(term), validate_term_id(raw_id, term_count)?, kind);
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
    matches.dedup_by(|other, best| {
        if other.term_id != best.term_id {
            return false;
        }
        best.also_synonym |= other.kind == MatchKind::Synonym;
        true
    });
    Ok(matches)
}

/// Runs an FST traversal, converting a panic on corrupted bytes into an error.
pub(crate) fn guard_fst<T>(traverse: impl FnOnce() -> T) -> Result<T> {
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
pub(crate) fn prefix_term_ids(
    fst: &Fst<&[u8]>,
    prefix: &str,
    term_count: u32,
) -> Result<Range<u32>> {
    let bounds = guard_fst(|| {
        let (node, output) = descend(fst, fst.root(), prefix.as_bytes())?;
        value_bounds(fst, node, output)
    })?;
    bounds.map_or(Ok(0..0), |bounds| term_id_range(bounds, term_count))
}

/// Returns the ids of all terms that start with `word` and go on behind the end of it
/// ([`followers`]), as ascending ranges.
pub(crate) fn word_start_ids(
    fst: &Fst<&[u8]>,
    word: &str,
    term_count: u32,
) -> Result<Vec<Range<u32>>> {
    let followers = followers(word);
    if followers.is_empty() {
        return Ok(Vec::new());
    }
    let bounds: Vec<(u64, u64)> = guard_fst(|| {
        let Some((node, output)) = descend(fst, fst.root(), word.as_bytes()) else {
            return Vec::new();
        };
        let next = followers.iter().cloned().flatten();
        let bounds = next.filter_map(|ch| {
            let (node, last) = descend(fst, node, ch.encode_utf8(&mut [0; 4]).as_bytes())?;
            value_bounds(fst, node, output.saturating_add(last))
        });
        bounds.collect()
    })?;
    let ranges = bounds.into_iter();
    ranges
        .map(|bounds| term_id_range(bounds, term_count))
        .collect()
}

fn term_id_range((first, last): (u64, u64), term_count: u32) -> Result<Range<u32>> {
    let first = validate_term_id(first, term_count)?.as_u32();
    let last = validate_term_id(last, term_count)?.as_u32();
    Ok(first..last.saturating_add(1))
}

/// Returns the values of the first and last key that lead through `node`, to which `output` belongs.
fn value_bounds<'f>(fst: &'f Fst<&[u8]>, mut node: Node<'f>, output: u64) -> Option<(u64, u64)> {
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

/// Returns the terms of two kanji that end with `kanji`, each with its first character, in ascending order.
///
/// Every run of three or more kanji is also indexed as 2-grams. Together with the terms that start with
/// `kanji`, these terms thus have all documents with the character.
pub(crate) fn terms_ending_with_kanji(
    fst: &Fst<&[u8]>,
    kanji: &str,
    term_count: u32,
) -> Result<Vec<(char, TermId)>> {
    let found = guard_fst(|| {
        let mut found = Vec::new();
        visit_kanji(fst, fst.root(), &mut |first, node, output| {
            if let Some((node, last)) = descend(fst, node, kanji.as_bytes())
                && node.is_final()
            {
                let id = output.saturating_add(last);
                found.push((first, id.saturating_add(node.final_output().value())));
            }
        });
        found
    })?;
    let ids = found.into_iter();
    ids.map(|(first, id)| Ok((first, validate_term_id(id, term_count)?)))
        .collect()
}

/// Calls `visit` for each kanji behind `node` with the node it leads to and the sum of the outputs.
fn visit_kanji<'f>(
    fst: &'f Fst<&[u8]>,
    node: Node<'f>,
    visit: &mut impl FnMut(char, Node<'f>, u64),
) {
    // All kanji take three bytes, see `is_kanji_char`.
    for first in node
        .transitions()
        .filter(|t| (0xE3..=0xEF).contains(&t.inp))
    {
        let second_node = fst.node(first.addr);
        for second in second_node.transitions() {
            let third_node = fst.node(second.addr);
            for third in third_node.transitions() {
                let bytes = [first.inp, second.inp, third.inp];
                let ch = std::str::from_utf8(&bytes)
                    .ok()
                    .and_then(|ch| ch.chars().next());
                if let Some(ch) = ch.filter(|&ch| is_kanji_char(ch)) {
                    let output = (first.out.value())
                        .saturating_add(second.out.value())
                        .saturating_add(third.out.value());
                    visit(ch, fst.node(third.addr), output);
                }
            }
        }
    }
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

fn classify_typo_kind(token: &str, candidate: &str, max_dist: usize) -> Option<MatchKind> {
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
        let prefix_terms: BTreeSet<&str> = prefix_hits.iter().map(|m| m.term.as_str()).collect();
        assert_eq!(prefix_terms, BTreeSet::from(["まぐかっぷ", "まぐかばー"]));
        assert!(prefix_hits.iter().all(|m| m.kind == MatchKind::Prefix));

        // Adjacent swap dist 1 (ASCII + JA)
        let typo_en = expand_fst_token(&map, "mabcook", false, &empty_syns, term_count).unwrap();
        assert_eq!(typo_en.len(), 1);
        assert_eq!(typo_en[0].term, "macbook");
        assert_eq!(typo_en[0].kind, MatchKind::Typo1);

        let typo_ja = expand_fst_token(&map, "まぐかっぶ", false, &empty_syns, term_count).unwrap();
        assert_eq!(typo_ja.len(), 1);
        assert_eq!(typo_ja[0].term, "まぐかっぷ");
        assert_eq!(typo_ja[0].kind, MatchKind::Typo1);

        // Dist 2 on 8+ char token
        let typo_2 = expand_fst_token(&map, "wh-1000mx5", false, &empty_syns, term_count).unwrap();
        assert!(
            typo_2
                .iter()
                .any(|m| m.term == "wh-1000xm5" && m.kind == MatchKind::Typo1)
        );
        assert!(
            typo_2
                .iter()
                .any(|m| m.term == "wf-1000xm5" && m.kind == MatchKind::Typo2)
        );

        // Synonym expansion test
        let mut syns = BTreeMap::new();
        syns.insert("らっぷとっぷ".to_owned(), vec!["macbook".to_owned()]);
        let syn_hits = expand_fst_token(&map, "らっぷとっぷ", false, &syns, term_count).unwrap();
        assert_eq!(syn_hits.len(), 1);
        assert_eq!(syn_hits[0].term, "macbook");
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
            let ids_and_kinds = |matches: &[VocabMatch]| -> Vec<(TermId, MatchKind)> {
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

    #[test]
    fn typo_matches_equal_bruteforce_on_random_strings() {
        let alphabet = ['a', 'b', 'c', 'é', 'あ', 'ん', '🍣'];
        let mut seed = 0x9E37_79B9_7F4A_7C15_u64;
        let mut next = |bound: usize| {
            seed ^= seed << 13;
            seed ^= seed >> 7;
            seed ^= seed << 17;
            usize::try_from(seed % u64::try_from(bound).unwrap()).unwrap()
        };
        let mut random_string = |max_len: usize| -> String {
            let len = 1 + next(max_len);
            (0..len).map(|_| alphabet[next(alphabet.len())]).collect()
        };
        let vocab: BTreeSet<String> = (0..3_000).map(|_| random_string(9)).collect();
        let refs: Vec<&str> = vocab.iter().map(String::as_str).collect();
        let owned_map = build_test_fst(&refs);
        let map = Map::new(owned_map.as_fst().as_bytes()).unwrap();
        let term_count = u32::try_from(refs.len()).unwrap();

        for round in 0..120 {
            let query = random_string(9);
            // Longer tokens than the automaton supports are compared with every key.
            let query = if round % 40 == 0 {
                query + &"a".repeat(MAX_DFA_CHARS)
            } else {
                query
            };
            for max_dist in 1..=2 {
                let expected: Vec<(String, u64, MatchKind)> = (0_u64..)
                    .zip(&vocab)
                    .filter_map(|(id, term)| {
                        let kind = match damerau_levenshtein_within(&query, term, max_dist)? {
                            0 => MatchKind::Exact,
                            1 => MatchKind::Typo1,
                            _ => MatchKind::Typo2,
                        };
                        Some((term.clone(), id, kind))
                    })
                    .collect();
                let got = collect_typo_matches(&map, &query, max_dist).unwrap();
                assert_eq!(got, expected, "query `{query}` distance {max_dist}");

                let limit = u8::try_from(max_dist).unwrap();
                if let Some(dfa) = DamerauLevenshteinAutomaton::new(&query, limit) {
                    let streamed: Vec<String> = collect_fst_matches(&map, dfa, term_count)
                        .unwrap()
                        .into_iter()
                        .map(|(term, _)| term)
                        .collect();
                    let terms: Vec<String> = got.into_iter().map(|(term, ..)| term).collect();
                    assert_eq!(streamed, terms, "query `{query}` distance {max_dist}");
                }
            }
        }
    }

    #[test]
    fn typo_matches_on_long_tokens_equal_the_automaton_limit_fallback() {
        let longest = "あ".repeat(MAX_DFA_CHARS);
        let beyond = "あ".repeat(MAX_DFA_CHARS + 1);
        let owned_map = build_test_fst(&[&longest, &beyond]);
        let map = Map::new(owned_map.as_fst().as_bytes()).unwrap();
        for (token, kinds) in [
            (&longest, [MatchKind::Exact, MatchKind::Typo1]),
            (&beyond, [MatchKind::Typo1, MatchKind::Exact]),
        ] {
            let got: Vec<MatchKind> = collect_typo_matches(&map, token, 2)
                .unwrap()
                .into_iter()
                .map(|(.., kind)| kind)
                .collect();
            assert_eq!(got, kinds);
        }
    }
}
