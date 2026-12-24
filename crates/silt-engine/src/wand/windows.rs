#![forbid(unsafe_code)]
//! Window-at-a-time scoring for queries whose candidates cover a good part of the index.
//!
//! Visiting one document at a time means moving and re-sorting every cursor for each candidate. Here
//! the doc-id space is cut into windows instead, and each group adds its scores for a whole window to
//! a flat array, so a posting costs one array write. Hits, scores, and tie-breaking are identical to
//! [`super::block_max_wand`].

use super::{
    DocFilter, EXHAUSTED_DOC, FirstHits, GroupCursor, PostingScorer, RetrievalContext, TermCursor,
    WAND_EPS, WIDE_GROUP_TERMS, WandHit, WandStats,
};
use crate::error::{Result, SiltError};
use crate::postings::{BLOCK_DOCS, BlockHeader, DecodedBlock};
use crate::types::{DocId, to_index};

/// Fewest candidates for which setting up the window buffers pays off.
const MIN_CANDIDATES: u64 = 4_096;

/// Sparsest candidates (documents per candidate) for which clearing every window pays off.
const MAX_DOCS_PER_CANDIDATE: u64 = 64;

/// Documents in the first window, and in every window when all groups have few terms. The buffers then
/// stay in the CPU cache, and a Top-K threshold is available early.
const FIRST_SPAN: u32 = 4_096;

/// Documents the windows grow to when a group is wide, so that its many terms are visited fewer times.
const WIDE_SPAN: u32 = 65_536;

/// Most groups that are scored in windows. Longer queries keep to one document at a time, whose memory
/// use does not depend on a window.
const MAX_GROUPS: usize = 64;

/// Most scores buffered at once (4 MiB). Windows of queries with many groups stay smaller to respect it.
const MAX_BUFFERED_SCORES: u32 = 8 * WIDE_SPAN;

/// Seeking to single documents beats scanning a window once fewer than one in this many is needed.
const SEEK_RATIO: usize = 16;

/// Returns `true` when `groups` lead to enough candidates for window-at-a-time scoring.
pub(super) fn pays_off(groups: &[GroupCursor<'_>], doc_count: u32, max_allowed: u64) -> bool {
    if groups.len() > MAX_GROUPS {
        return false;
    }
    let postings: u64 = groups
        .iter()
        .flat_map(|group| &group.terms)
        .map(TermCursor::remaining_postings)
        .sum();
    let candidates = postings.min(max_allowed);
    candidates >= MIN_CANDIDATES
        && candidates.saturating_mul(MAX_DOCS_PER_CANDIDATE) >= u64::from(doc_count)
}

/// Offers every document that `first` may still keep to it.
pub(super) fn offer_first<S: PostingScorer, F: DocFilter>(
    groups: Vec<GroupCursor<'_>>,
    first: &mut FirstHits<()>,
    ctx: &RetrievalContext<'_, S, F>,
    stats: &mut WandStats,
) -> Result<()> {
    WindowScorer::new(groups, ctx).run(first, stats)
}

/// Passes every document with a positive score to `visit`, in ascending `doc_id` order.
pub(super) fn visit_all_hits<S: PostingScorer, F: DocFilter>(
    groups: Vec<GroupCursor<'_>>,
    ctx: &RetrievalContext<'_, S, F>,
    stats: &mut WandStats,
    visit: impl FnMut(WandHit) -> Result<()>,
) -> Result<()> {
    let mut sink = AllHitsSink {
        visit,
        failure: None,
    };
    WindowScorer::new(groups, ctx).run(&mut sink, stats)?;
    sink.failure.map_or(Ok(()), Err)
}

/// Receives scored documents in ascending `doc_id` order.
trait HitSink {
    /// Lowest score that can still be kept.
    fn floor(&self) -> f64;
    /// Highest score that can still be kept.
    fn ceiling(&self) -> f64;
    fn push(&mut self, doc_id: DocId, score: f64);
}

impl HitSink for FirstHits<()> {
    fn floor(&self) -> f64 {
        self.floor
    }

    fn ceiling(&self) -> f64 {
        self.ceiling
    }

    fn push(&mut self, doc_id: DocId, score: f64) {
        Self::push(self, doc_id, score, ());
    }
}

/// Passes all hits on until that fails.
struct AllHitsSink<V> {
    visit: V,
    failure: Option<SiltError>,
}

impl<V: FnMut(WandHit) -> Result<()>> HitSink for AllHitsSink<V> {
    fn floor(&self) -> f64 {
        0.0
    }

    fn ceiling(&self) -> f64 {
        f64::INFINITY
    }

    fn push(&mut self, doc_id: DocId, score: f64) {
        if self.failure.is_none() {
            self.failure = (self.visit)(WandHit {
                doc_id,
                score,
                terms: Vec::new(),
            })
            .err();
        }
    }
}

/// Documents `base..end`. Buffers are indexed from `base`.
#[derive(Debug, Clone, Copy)]
struct DocWindow {
    base: u32,
    end: u32,
}

impl DocWindow {
    fn docs(self) -> usize {
        to_index(self.end.saturating_sub(self.base))
    }
}

/// Buffers for the documents of the current window.
struct Buffers {
    capacity: usize,
    /// Best score per group and document, one run of `capacity` documents per group.
    scores: Vec<f64>,
    /// Documents that may still become hits.
    allowed: Vec<u64>,
    /// Documents that some group has scored.
    seen: Vec<u64>,
    /// Documents that were taken out of `seen` and still have scores.
    scored: Vec<u64>,
}

/// The part of [`Buffers`] that belongs to one group.
struct GroupBuffers<'b> {
    scores: &'b mut [f64],
    allowed: &'b [u64],
    seen: &'b mut [u64],
}

impl Buffers {
    fn new(capacity: u32, group_count: usize) -> Self {
        let words = to_index(capacity.div_ceil(64));
        let capacity = to_index(capacity);
        Self {
            capacity,
            scores: vec![0.0; capacity.saturating_mul(group_count)],
            allowed: vec![0; words],
            seen: vec![0; words],
            scored: vec![0; words],
        }
    }

    fn group(&mut self, idx: usize) -> GroupBuffers<'_> {
        let start = idx.saturating_mul(self.capacity);
        let end = start.saturating_add(self.capacity);
        GroupBuffers {
            scores: self.scores.get_mut(start..end).unwrap_or(&mut []),
            allowed: &self.allowed,
            seen: &mut self.seen,
        }
    }

    /// Adds up the scores that `groups` gave the document at `slot`, in the order of `groups`.
    fn total(&self, groups: impl Iterator<Item = usize>, slot: u32) -> f64 {
        groups
            .filter_map(|idx| {
                let start = idx.saturating_mul(self.capacity);
                self.scores.get(start.saturating_add(to_index(slot)))
            })
            .fold(0.0, |total, score| total + score)
    }

    /// Forgets seen documents that stay below `threshold` even with `remaining` on top of the scores
    /// from the groups in `done`, and returns how many are left.
    fn drop_hopeless(&mut self, done: &[usize], remaining: f64, threshold: f64) -> Result<usize> {
        self.note_scored();
        let mut seen = std::mem::take(&mut self.seen);
        let mut left = 0_u32;
        for (start, word) in (0_u32..).step_by(64).zip(&mut seen) {
            for_each_bit(&[*word], |bit| {
                let so_far = self.total(done.iter().copied(), start.saturating_add(bit));
                if so_far + remaining + WAND_EPS < threshold {
                    *word &= !(1_u64 << bit);
                }
                Ok(())
            })?;
            left = left.saturating_add(word.count_ones());
        }
        self.seen = seen;
        Ok(to_index(left))
    }

    /// Takes out the seen documents that exceed `ceiling` with the scores from the groups in `done`
    /// alone, as further groups can only add to that.
    fn drop_exceeding(&mut self, done: &[usize], ceiling: f64) -> Result<()> {
        self.note_scored();
        let mut seen = std::mem::take(&mut self.seen);
        let mut allowed = std::mem::take(&mut self.allowed);
        for ((start, seen), allowed) in (0_u32..).step_by(64).zip(&mut seen).zip(&mut allowed) {
            let mut exceeding = 0_u64;
            for_each_bit(&[*seen], |bit| {
                let so_far = self.total(done.iter().copied(), start.saturating_add(bit));
                if so_far > ceiling + WAND_EPS {
                    exceeding |= 1_u64 << bit;
                }
                Ok(())
            })?;
            *seen &= !exceeding;
            *allowed &= !exceeding;
        }
        self.seen = seen;
        self.allowed = allowed;
        Ok(())
    }

    /// Remembers which scores have to be cleared before documents are taken out of `seen`.
    fn note_scored(&mut self) {
        for (scored, seen) in self.scored.iter_mut().zip(&self.seen) {
            *scored |= seen;
        }
    }

    /// Forgets everything about the current window.
    ///
    /// Few documents of a window are scored when the query has filters or rare terms, so only the scores
    /// around those are cleared.
    fn clear(&mut self) {
        self.note_scored();
        let mut start = 0_usize;
        for words in self.scored.chunk_by(|a, b| (*a == 0) == (*b == 0)) {
            let end = start.saturating_add(words.len().saturating_mul(64));
            if words.first().is_some_and(|&word| word != 0) {
                for run in self.scores.chunks_mut(self.capacity) {
                    let end = end.min(run.len());
                    run.get_mut(start..end).unwrap_or(&mut []).fill(0.0);
                }
            }
            start = end;
        }
        self.scored.fill(0);
        self.seen.fill(0);
    }
}

/// Terms of one query token.
///
/// A short token can match thousands of terms that occur in a document or two. Looking at all their
/// cursors again for every window would cost more than scoring them, so the terms of a wide group
/// wait until a window reaches their first document.
struct WindowGroup<'a> {
    terms: Vec<TermCursor<'a>>,
    /// Indices of the terms that the windows have reached and that can still give a score.
    active: Vec<usize>,
    /// The other terms by ascending first document, starting at `next_waiting`.
    waiting: Vec<WaitingTerm>,
    next_waiting: usize,
}

#[derive(Clone, Copy)]
struct WaitingTerm {
    term_idx: usize,
    first_doc: u32,
    upper_bound: f64,
    /// Highest upper bound of this and all later terms.
    rest_upper_bound: f64,
}

impl<'a> WindowGroup<'a> {
    fn new(terms: Vec<TermCursor<'a>>) -> Self {
        let mut group = Self {
            active: Vec::new(),
            waiting: Vec::new(),
            next_waiting: 0,
            terms,
        };
        if group.terms.len() < WIDE_GROUP_TERMS {
            group.active.extend(0..group.terms.len());
            return group;
        }
        let terms = group.terms.iter().enumerate();
        let mut waiting: Vec<WaitingTerm> = terms
            .filter(|(_, tc)| tc.cur_header.is_some())
            .map(|(term_idx, tc)| WaitingTerm {
                term_idx,
                first_doc: tc.doc_id(),
                upper_bound: tc.term_upper_bound,
                rest_upper_bound: 0.0,
            })
            .collect();
        waiting.sort_unstable_by_key(|term| term.first_doc);
        let mut rest = 0.0_f64;
        for term in waiting.iter_mut().rev() {
            rest = rest.max(term.upper_bound);
            term.rest_upper_bound = rest;
        }
        group.waiting = waiting;
        group
    }

    const fn is_wide(&self) -> bool {
        self.active.len() >= WIDE_GROUP_TERMS
    }

    fn first_waiting(&self) -> Option<&WaitingTerm> {
        self.waiting.get(self.next_waiting)
    }

    fn active_terms(&self) -> impl Iterator<Item = &TermCursor<'a>> {
        self.active.iter().filter_map(|&idx| self.terms.get(idx))
    }

    fn for_each_active(
        &mut self,
        mut visit: impl FnMut(&mut TermCursor<'a>) -> Result<()>,
    ) -> Result<()> {
        for &idx in &self.active {
            if let Some(tc) = self.terms.get_mut(idx) {
                visit(tc)?;
            }
        }
        Ok(())
    }

    /// Drops terms without postings left and returns the highest score the others can still give.
    fn drop_finished(&mut self) -> f64 {
        let waiting = self.first_waiting().map_or(0.0, |t| t.rest_upper_bound);
        let mut upper_bound = waiting;
        let terms = &self.terms;
        self.active.retain(|&idx| {
            let Some(tc) = terms.get(idx).filter(|tc| tc.cur_header.is_some()) else {
                return false;
            };
            upper_bound = upper_bound.max(tc.term_upper_bound);
            true
        });
        upper_bound
    }

    /// Drops terms that cannot give a document `min_score`, as far as they are next in line, and
    /// returns the lowest document that the others can score.
    fn drop_weak(&mut self, min_score: f64) -> u32 {
        let is_strong = |upper_bound: f64| upper_bound + WAND_EPS >= min_score;
        while (self.first_waiting()).is_some_and(|t| !is_strong(t.upper_bound)) {
            self.next_waiting = self.next_waiting.saturating_add(1);
        }
        let mut next_doc = self.first_waiting().map_or(EXHAUSTED_DOC, |t| t.first_doc);
        let terms = &self.terms;
        self.active.retain(|&idx| {
            let term = terms.get(idx);
            let Some(tc) = term.filter(|tc| is_strong(tc.term_upper_bound)) else {
                return false;
            };
            next_doc = next_doc.min(tc.doc_id());
            true
        });
        next_doc
    }

    /// Activates the terms that start before `end`, except those that cannot give `min_score`.
    fn activate_before(&mut self, end: u32, min_score: f64) {
        while let Some(term) = self.first_waiting().copied()
            && term.first_doc < end
        {
            if term.upper_bound + WAND_EPS >= min_score {
                self.active.push(term.term_idx);
            }
            self.next_waiting = self.next_waiting.saturating_add(1);
        }
    }
}

struct WindowScorer<'r, 'a, S, F> {
    ctx: &'r RetrievalContext<'r, S, F>,
    /// In query order, because summing in that order keeps scores identical to the other paths.
    groups: Vec<WindowGroup<'a>>,
    /// Highest score each group can still give a document.
    uppers: Vec<f64>,
    /// Group indices by descending upper bound.
    order: Vec<usize>,
    /// Documents in the next window.
    span: u32,
    max_span: u32,
    buffers: Buffers,
    /// Lends its allocations to terms while they decode, as most need them for one window only.
    spare: DecodedBlock,
}

impl<'r, 'a, S: PostingScorer, F: DocFilter> WindowScorer<'r, 'a, S, F> {
    fn new(mut groups: Vec<GroupCursor<'a>>, ctx: &'r RetrievalContext<'r, S, F>) -> Self {
        groups.sort_by_key(GroupCursor::query_pos);
        let any_wide = (groups.iter()).any(|group| group.terms.len() >= WIDE_GROUP_TERMS);
        let max_span = max_span(groups.len(), any_wide, ctx.scorer.doc_count());
        let groups: Vec<WindowGroup<'a>> = groups
            .into_iter()
            .map(|group| WindowGroup::new(group.terms))
            .collect();
        Self {
            ctx,
            uppers: vec![0.0; groups.len()],
            order: (0..groups.len()).collect(),
            span: FIRST_SPAN,
            max_span,
            buffers: Buffers::new(max_span, groups.len()),
            spare: DecodedBlock::default(),
            groups,
        }
    }

    fn run<K: HitSink>(&mut self, sink: &mut K, stats: &mut WandStats) -> Result<()> {
        // A block can reach past the window it was opened in, so progress is tracked separately.
        let mut resume = 0_u32;
        while let Some(window) = self.next_window(resume, sink.floor())? {
            resume = window.end;
            let threshold = sink.floor();
            if threshold > 0.0 {
                self.tighten_uppers(window)?;
            }
            let total_upper: f64 = self.uppers.iter().sum();
            if total_upper + WAND_EPS >= threshold {
                self.score_groups(window, total_upper, threshold, sink.ceiling(), stats)?;
                self.emit(window, sink, stats)?;
            }
            for group in &mut self.groups {
                group.for_each_active(|tc| tc.skip_blocks_before(window.end, stats))?;
            }
        }
        Ok(())
    }

    /// Returns the next window from `resume` on that can hold a hit, or `None` when there is none.
    fn next_window(&mut self, resume: u32, threshold: f64) -> Result<Option<DocWindow>> {
        for (group, upper) in self.groups.iter_mut().zip(&mut self.uppers) {
            *upper = group.drop_finished();
        }
        let total_upper: f64 = self.uppers.iter().sum();
        if total_upper + WAND_EPS < threshold {
            return Ok(None);
        }
        let mut next_doc = EXHAUSTED_DOC;
        for (group, upper) in self.groups.iter_mut().zip(&self.uppers) {
            // The threshold only rises, so a term that is too weak now stays so.
            next_doc = next_doc.min(group.drop_weak(threshold - (total_upper - upper)));
        }
        if next_doc == EXHAUSTED_DOC {
            return Ok(None);
        }
        let next_doc = next_doc.max(resume);
        if next_doc >= self.ctx.scorer.doc_count() {
            // Also guarantees progress: only a corrupt list still has blocks past the last document.
            return Err(SiltError::InvalidFormat(
                "posting list continues past doc_count".to_owned(),
            ));
        }
        let Some(base) = self.ctx.filter.next_allowed(next_doc) else {
            return Ok(None);
        };
        let end = base.saturating_add(self.span);
        self.span = self.span.saturating_mul(2).min(self.max_span);
        for (group, upper) in self.groups.iter_mut().zip(&self.uppers) {
            group.activate_before(end, threshold - (total_upper - upper));
        }
        Ok(Some(DocWindow { base, end }))
    }

    /// Lowers the upper bounds to what the blocks inside `window` allow. Wide groups keep theirs, as
    /// looking at the blocks of every term costs more than it saves.
    fn tighten_uppers(&mut self, window: DocWindow) -> Result<()> {
        for (group, upper) in self.groups.iter().zip(&mut self.uppers) {
            if !group.is_wide() {
                *upper = 0.0;
                for tc in group.active_terms() {
                    *upper = upper.max(tc.window_upper_bound(window)?);
                }
            }
        }
        Ok(())
    }

    fn score_groups(
        &mut self,
        window: DocWindow,
        total_upper: f64,
        threshold: f64,
        ceiling: f64,
        stats: &mut WandStats,
    ) -> Result<()> {
        let filter = self.ctx.filter;
        filter.fill_window(window.base, &mut self.buffers.allowed);
        // Strongest group first: once the others cannot reach the threshold together, their postings
        // only matter for documents that were already seen.
        self.order.sort_by(|&a, &b| {
            let upper = |idx: usize| self.uppers.get(idx).copied().unwrap_or(0.0);
            upper(b).total_cmp(&upper(a))
        });
        let mut remaining = total_upper;
        for (rank, &idx) in self.order.iter().enumerate() {
            let (Some(group), Some(&upper)) = (self.groups.get_mut(idx), self.uppers.get(idx))
            else {
                continue;
            };
            let min_score = threshold - (total_upper - upper);
            if remaining + WAND_EPS < threshold {
                let done = self.order.get(..rank).unwrap_or(&[]);
                let left = self.buffers.drop_hopeless(done, remaining, threshold)?;
                if left == 0 {
                    return Ok(());
                }
                if !group.is_wide() && left < window.docs() / SEEK_RATIO {
                    let mut buffers = self.buffers.group(idx);
                    group.for_each_active(|tc| {
                        tc.score_seen(window, min_score, self.ctx.scorer, &mut buffers, stats)
                    })?;
                    remaining -= upper;
                    continue;
                }
                let Buffers { allowed, seen, .. } = &mut self.buffers;
                allowed.copy_from_slice(seen);
            }
            let wide = group.is_wide();
            let mut buffers = self.buffers.group(idx);
            let spare = &mut self.spare;
            group.for_each_active(|tc| {
                if !tc.block_decoded {
                    std::mem::swap(&mut tc.decoded, spare);
                }
                tc.score_window(window, min_score, self.ctx.scorer, &mut buffers, stats)?;
                // Most terms of a wide group are rare, so their block reaches into the next window.
                // Decoding it again there is cheaper than a set of buffers for each of the terms.
                tc.block_decoded &= !wide;
                if !tc.block_decoded {
                    std::mem::swap(&mut tc.decoded, spare);
                }
                Ok(())
            })?;
            remaining -= upper;
            let scored = rank.saturating_add(1);
            if ceiling < f64::INFINITY
                && scored < self.order.len()
                && let Some(done) = self.order.get(..scored)
            {
                self.buffers.drop_exceeding(done, ceiling)?;
            }
        }
        Ok(())
    }

    /// Hands the scored documents of `window` to `sink` and clears the buffers for the next one.
    fn emit<K: HitSink>(
        &mut self,
        window: DocWindow,
        sink: &mut K,
        stats: &mut WandStats,
    ) -> Result<()> {
        let buffers = &self.buffers;
        let scored: u64 = (buffers.seen.iter())
            .map(|word| u64::from(word.count_ones()))
            .sum();
        stats.docs_scored = stats.docs_scored.saturating_add(scored);
        // Most queries are a single word, which leaves nothing to add up.
        if let [_] = self.groups.as_slice() {
            let score = |slot| buffers.scores.get(to_index(slot)).copied().unwrap_or(0.0);
            self.offer(window, score, sink)?;
        } else {
            let group_count = self.groups.len();
            self.offer(window, |slot| buffers.total(0..group_count, slot), sink)?;
        }
        self.buffers.clear();
        Ok(())
    }

    fn offer<K: HitSink>(
        &self,
        window: DocWindow,
        total_at: impl Fn(u32) -> f64,
        sink: &mut K,
    ) -> Result<()> {
        let filter = self.ctx.filter;
        let (mut floor, mut ceiling) = (sink.floor(), sink.ceiling());
        for_each_bit(&self.buffers.seen, |slot| {
            let total = total_at(slot);
            let doc_id = DocId(window.base.saturating_add(slot));
            if total > 0.0
                && (floor..=ceiling).contains(&total)
                && (filter.next_allowed_is_exact() || filter.allows(doc_id)?)
            {
                sink.push(doc_id, total);
                (floor, ceiling) = (sink.floor(), sink.ceiling());
            }
            Ok(())
        })
    }
}

impl TermCursor<'_> {
    /// Postings from the current block on, assuming that every later block is full.
    fn remaining_postings(&self) -> u64 {
        let later = self.block_count.saturating_sub(self.cur_block_idx);
        self.cur_header.map_or(0, |header| {
            u64::from(later.saturating_sub(1))
                .saturating_mul(u64::try_from(BLOCK_DOCS).unwrap_or(u64::MAX))
                .saturating_add(u64::from(header.doc_count))
        })
    }

    /// Moves on from the current block, whose header is `header`. Until the next one is decoded, the
    /// cursor stands on the lowest document it can hold.
    fn enter_next_block(&mut self, header: BlockHeader) -> Result<()> {
        self.load_next_block_header(header)?;
        if self.cur_header.is_some() {
            self.cur_doc_id = header.last_doc_id.as_u32().saturating_add(1);
        }
        Ok(())
    }

    fn block_upper_bound(&self, header: BlockHeader) -> f64 {
        f64::from(header.max_block_score) * self.bound_weight
    }

    fn skip_blocks_before(&mut self, target: u32, stats: &mut WandStats) -> Result<()> {
        while let Some(header) = self.cur_header
            && header.last_doc_id.as_u32() < target
        {
            if !self.block_decoded {
                stats.blocks_skipped = stats.blocks_skipped.saturating_add(1);
            }
            self.enter_next_block(header)?;
        }
        Ok(())
    }

    /// Returns the highest score this term can give a document of `window`.
    fn window_upper_bound(&self, window: DocWindow) -> Result<f64> {
        let mut upper = 0.0_f64;
        let mut first = self.doc_id();
        let mut offset = self.cur_block_offset;
        let mut block_idx = self.cur_block_idx;
        let mut probe = self.cur_header;
        while let Some(header) = probe
            && first < window.end
        {
            let last = header.last_doc_id.as_u32();
            if last >= window.base {
                upper = upper.max(self.block_upper_bound(header));
            }
            first = last.saturating_add(1);
            offset = Self::offset_after(offset, header)?;
            block_idx = block_idx.saturating_add(1);
            probe = if block_idx < self.block_count {
                let bytes = self.posting_bytes.get(offset..).ok_or_else(|| {
                    SiltError::InvalidFormat("truncated posting block header".to_owned())
                })?;
                Some(BlockHeader::decode(bytes)?)
            } else {
                None
            };
        }
        Ok(upper)
    }

    /// Scores the allowed documents of `window`. Blocks without any, and blocks that cannot give a
    /// document `min_score`, stay compressed.
    fn score_window<S: PostingScorer>(
        &mut self,
        window: DocWindow,
        min_score: f64,
        scorer: &S,
        buffers: &mut GroupBuffers<'_>,
        stats: &mut WandStats,
    ) -> Result<()> {
        self.skip_blocks_before(window.base, stats)?;
        while let Some(header) = self.cur_header {
            let first = self.doc_id().max(window.base);
            if first >= window.end {
                break;
            }
            let last = header.last_doc_id.as_u32();
            let last_inside = last.min(window.end.saturating_sub(1));
            let useful = self.block_upper_bound(header) + WAND_EPS >= min_score
                && any_bit_set(
                    buffers.allowed,
                    first.saturating_sub(window.base),
                    last_inside.saturating_sub(window.base),
                );
            if useful {
                self.decode_current_block(stats)?;
                self.score_decoded(window, scorer, buffers)?;
            }
            if last >= window.end {
                break;
            }
            if !self.block_decoded {
                stats.blocks_skipped = stats.blocks_skipped.saturating_add(1);
            }
            self.enter_next_block(header)?;
        }
        Ok(())
    }

    /// Scores the decoded postings up to the end of `window`.
    #[inline]
    fn score_decoded<S: PostingScorer>(
        &mut self,
        window: DocWindow,
        scorer: &S,
        buffers: &mut GroupBuffers<'_>,
    ) -> Result<()> {
        let decoded = &self.decoded;
        let doc_ids = decoded.doc_ids.get(self.pos_in_block..).unwrap_or(&[]);
        let masks = decoded.field_masks.get(self.pos_in_block..).unwrap_or(&[]);
        let mut tf_rest = decoded.field_tfs.get(self.tf_cursor..).unwrap_or(&[]);
        let mut consumed = 0_usize;
        for (&doc_id, &mask) in doc_ids.iter().zip(masks) {
            if doc_id.as_u32() >= window.end {
                break;
            }
            consumed = consumed.saturating_add(1);
            let (tfs, rest) = tf_rest
                .split_at_checked(to_index(mask.count_ones()))
                .ok_or_else(|| SiltError::InvalidFormat("missing decoded field_tfs".to_owned()))?;
            tf_rest = rest;
            let Some(slot) = doc_id.as_u32().checked_sub(window.base) else {
                continue;
            };
            let (word, bit) = (to_index(slot >> 6), 1_u64 << (slot & 63));
            if mask & self.allowed_field_mask == 0
                || buffers.allowed.get(word).is_none_or(|bits| bits & bit == 0)
            {
                continue;
            }
            let field_mask = self.allowed_field_mask;
            let bm25f = scorer.score_posting_masked(doc_id, mask, tfs, self.idf, field_mask)?;
            if bm25f > 0.0
                && let Some(best) = buffers.scores.get_mut(to_index(slot))
                && let Some(bits) = buffers.seen.get_mut(word)
            {
                *best = best.max(bm25f * self.decay);
                *bits |= bit;
            }
        }
        self.tf_cursor = decoded.field_tfs.len().saturating_sub(tf_rest.len());
        self.pos_in_block = self.pos_in_block.saturating_add(consumed);
        self.cur_doc_id = doc_ids
            .get(consumed)
            .map_or(EXHAUSTED_DOC, |doc_id| doc_id.as_u32());
        Ok(())
    }

    /// Scores only documents that were already seen, seeking from one to the next.
    fn score_seen<S: PostingScorer>(
        &mut self,
        window: DocWindow,
        min_score: f64,
        scorer: &S,
        buffers: &mut GroupBuffers<'_>,
        stats: &mut WandStats,
    ) -> Result<()> {
        for_each_bit(buffers.seen, |slot| {
            let target = window.base.saturating_add(slot);
            self.skip_blocks_before(target, stats)?;
            let Some(header) = self.cur_header else {
                return Ok(());
            };
            if self.doc_id() > target || self.block_upper_bound(header) + WAND_EPS < min_score {
                return Ok(());
            }
            self.decode_current_block(stats)?;
            self.seek_within_decoded_block(target);
            if let Some((_, contribution)) = self.score_at(DocId(target), scorer)?
                && let Some(best) = buffers.scores.get_mut(to_index(slot))
            {
                *best = best.max(contribution);
            }
            Ok(())
        })
    }
}

/// Returns how many of `doc_count` documents a window may grow to for `group_count` groups.
fn max_span(group_count: usize, any_wide: bool, doc_count: u32) -> u32 {
    if !any_wide {
        return FIRST_SPAN;
    }
    let groups = u32::try_from(group_count).unwrap_or(u32::MAX);
    let all_docs = (doc_count.checked_next_multiple_of(FIRST_SPAN)).unwrap_or(WIDE_SPAN);
    MAX_BUFFERED_SCORES
        .checked_div(groups)
        .unwrap_or(WIDE_SPAN)
        .min(all_docs)
        .clamp(FIRST_SPAN, WIDE_SPAN)
}

/// Returns at most how many bytes the scores of a window take for `group_count` groups.
pub(super) fn max_score_bytes(group_count: usize, any_wide: bool, doc_count: u32) -> usize {
    to_index(max_span(group_count, any_wide, doc_count))
        .saturating_mul(group_count.min(MAX_GROUPS))
        .saturating_mul(size_of::<f64>())
}

/// Returns `true` if `words` has a bit set at a position in `first..=last`.
fn any_bit_set(words: &[u64], first: u32, last: u32) -> bool {
    let head = u64::MAX << (first & 63);
    let tail = u64::MAX >> 63_u32.saturating_sub(last & 63);
    match words.get(to_index(first >> 6)..=to_index(last >> 6)) {
        None => true,
        Some([]) => false,
        Some([only]) => only & head & tail != 0,
        Some([start, middle @ .., stop]) => {
            start & head != 0 || stop & tail != 0 || middle.iter().any(|&word| word != 0)
        }
    }
}

/// Calls `visit` with the position of every set bit in ascending order.
fn for_each_bit(words: &[u64], mut visit: impl FnMut(u32) -> Result<()>) -> Result<()> {
    for (start, &word) in (0_u32..).step_by(64).zip(words) {
        let mut rest = word;
        while rest != 0 {
            visit(start.saturating_add(rest.trailing_zeros()))?;
            rest &= rest.saturating_sub(1);
        }
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use std::collections::BTreeMap;

    use roaring::RoaringBitmap;

    use super::super::{AllowAllFilter, BitmapFilter, FirstByScore, Rarity};
    use super::*;
    use crate::format::{TermTableEntry, quantize_max_score_q16};
    use crate::postings::{PostingInput, encode_posting_list};
    use crate::query::{MatchKind, SortOrder};
    use crate::types::ByteOffset;

    #[test]
    fn any_bit_set_checks_exactly_the_given_range() {
        for position in [0_u32, 1, 62, 63, 64, 65, 127, 128, 190, 191] {
            let mut words = [0_u64; 3];
            words[to_index(position >> 6)] = 1 << (position & 63);
            for first in 0..192 {
                for last in first..192 {
                    let expected = (first..=last).contains(&position);
                    assert_eq!(
                        any_bit_set(&words, first, last),
                        expected,
                        "bit {position} in {first}..={last}"
                    );
                }
            }
        }
    }

    #[test]
    fn for_each_bit_visits_set_bits_in_order() {
        let positions = [0_u32, 5, 63, 64, 100, 191];
        let mut words = [0_u64; 3];
        for position in positions {
            words[to_index(position >> 6)] |= 1 << (position & 63);
        }
        let mut visited = Vec::new();
        for_each_bit(&words, |position| {
            visited.push(position);
            Ok(())
        })
        .unwrap();
        assert_eq!(visited, positions);
    }

    #[test]
    fn window_buffers_stay_bounded_for_long_queries() {
        for group_count in 1..=MAX_GROUPS {
            for any_wide in [false, true] {
                let scores = to_index(max_span(group_count, any_wide, u32::MAX)) * group_count;
                assert!(scores <= to_index(MAX_BUFFERED_SCORES));
            }
        }
        assert_eq!(max_span(1, true, u32::MAX), WIDE_SPAN);
        assert_eq!(max_span(1, true, 10_000), 3 * FIRST_SPAN);
        assert_eq!(max_span(1, true, 1), FIRST_SPAN);
    }

    /// Scores every posting by its term frequency in an index of the given size, as if the terms
    /// had an idf of one before their rarity was limited.
    struct TfScorer(u32);

    impl PostingScorer for TfScorer {
        fn score_posting(&self, _: DocId, _: u16, tfs: &[u32], idf: f64) -> Result<f64> {
            Ok(tfs.iter().copied().map(f64::from).sum::<f64>() * idf)
        }

        fn doc_count(&self) -> u32 {
            self.0
        }
    }

    const fn limited_to(share: f64) -> Rarity {
        Rarity { idf: share, share }
    }

    fn best_of_every_document(bytes: &[u8], block_count: u32, doc_count: u32) -> Result<Vec<u32>> {
        let entry = TermTableEntry {
            posting_offset: ByteOffset(0),
            posting_len: 0,
            df: 6_000,
            block_count,
            max_score_q16: 3 * 256,
            reserved: 0,
        };
        let rarity = limited_to(1.0);
        let term = TermCursor::open("".into(), MatchKind::Exact, entry, bytes, rarity)?;
        let groups = vec![GroupCursor::new(0, String::new(), vec![term])];
        assert!(pays_off(&groups, doc_count, u64::MAX));
        let ctx = RetrievalContext {
            scorer: &TfScorer(doc_count),
            filter: &AllowAllFilter,
        };
        let hits = first_hits(groups, SortOrder::Desc, 3, &ctx)?;
        Ok(hits.iter().map(|&(doc_id, _)| doc_id).collect())
    }

    /// Returns the first hits in `doc_id` order.
    fn first_hits<S: PostingScorer, F: DocFilter>(
        groups: Vec<GroupCursor<'_>>,
        order: SortOrder,
        top_k: usize,
        ctx: &RetrievalContext<'_, S, F>,
    ) -> Result<Vec<(u32, f64)>> {
        let mut first = FirstHits::new(FirstByScore {
            order,
            top_k,
            keep_ties: false,
        });
        offer_first(groups, &mut first, ctx, &mut WandStats::default())?;
        let hits = first.into_hits(|()| Vec::new());
        let mut hits: Vec<_> = hits.map(|hit| (hit.doc_id.as_u32(), hit.score)).collect();
        hits.sort_by_key(|&(doc_id, _)| doc_id);
        Ok(hits)
    }

    /// A posting list with the kind its term matched by.
    struct TestTerm {
        kind: MatchKind,
        /// Part of its rarity that counts.
        share: f64,
        bytes: Vec<u8>,
        entry: TermTableEntry,
        /// Score before decay per document.
        scores: BTreeMap<u32, f64>,
    }

    impl TestTerm {
        fn new(kind: MatchKind, share: f64, frequencies: BTreeMap<u32, u32>) -> Self {
            let postings: Vec<PostingInput> = frequencies
                .iter()
                .map(|(&doc_id, &tf)| PostingInput {
                    doc_id: DocId(doc_id),
                    field_mask: 1,
                    field_tfs: vec![tf],
                    score: f64::from(tf),
                })
                .collect();
            let (bytes, block_count, max_score) = encode_posting_list(&postings).unwrap();
            let entry = TermTableEntry {
                posting_offset: ByteOffset(0),
                posting_len: 0,
                df: u32::try_from(postings.len()).unwrap(),
                block_count,
                max_score_q16: quantize_max_score_q16(max_score),
                reserved: 0,
            };
            let frequencies = frequencies.into_iter();
            let scores = frequencies.map(|(doc, tf)| (doc, f64::from(tf) * share));
            Self {
                kind,
                share,
                bytes,
                entry,
                scores: scores.collect(),
            }
        }
    }

    fn cursors<'a>(groups: &'a [Vec<TestTerm>]) -> Vec<GroupCursor<'a>> {
        let open = |term: &'a TestTerm| {
            let rarity = limited_to(term.share);
            TermCursor::open("".into(), term.kind, term.entry, &term.bytes, rarity).unwrap()
        };
        (0..)
            .zip(groups)
            .map(|(pos, terms)| {
                GroupCursor::new(pos, String::new(), terms.iter().map(open).collect())
            })
            .collect()
    }

    /// Adds up the best term of every group for each allowed document.
    fn scan(groups: &[Vec<TestTerm>], allowed: &RoaringBitmap) -> BTreeMap<u32, f64> {
        let mut totals = BTreeMap::new();
        for terms in groups {
            let mut best: BTreeMap<u32, f64> = BTreeMap::new();
            for term in terms {
                for (&doc_id, score) in &term.scores {
                    let slot = best.entry(doc_id).or_default();
                    *slot = slot.max(score * term.kind.decay());
                }
            }
            for (doc_id, score) in best {
                if allowed.contains(doc_id) {
                    *totals.entry(doc_id).or_default() += score;
                }
            }
        }
        totals
    }

    /// Most terms of a broad token wait for the window that holds their first document. Whatever the
    /// mix of rare and frequent terms is, no document may be missed or scored differently.
    #[test]
    fn rare_terms_are_scored_like_in_a_scan_of_all_postings() {
        const DOC_COUNT: u32 = 200_000;
        let mut seed = 0x9E37_79B9_7F4A_7C15_u64;
        let mut next = |bound: u32| {
            seed ^= seed << 13;
            seed ^= seed >> 7;
            seed ^= seed << 17;
            u32::try_from(seed % u64::from(bound)).unwrap()
        };
        let kinds = [MatchKind::Prefix, MatchKind::Infix, MatchKind::Typo1];
        let shares = [1.0, 0.8, 0.35, 0.07];
        let mut group = |rare: usize, frequent: usize| -> Vec<TestTerm> {
            let mut terms = Vec::new();
            for (idx, kind) in (0..rare + frequent).zip(kinds.iter().cycle()) {
                let docs = if idx < rare { 1 + next(5) } else { 4_000 };
                let frequencies = (0..docs).map(|_| (next(DOC_COUNT), 1 + next(9)));
                let share = shares[idx % shares.len()];
                terms.push(TestTerm::new(*kind, share, frequencies.collect()));
            }
            terms
        };
        // One term per document leaves no gap at the edges of a window. The scores go up and down
        // while they rise overall, so the best terms are among the last ones.
        let staircase = (66_000..75_000).map(|doc_id| {
            let tf = 1 + doc_id * 31 % 40 + (doc_id - 66_000) / 200;
            TestTerm::new(MatchKind::Prefix, 0.35, BTreeMap::from([(doc_id, tf)]))
        });
        let queries = [
            vec![group(2_000, 0)],
            vec![group(1_500, 3)],
            vec![group(1_500, 2), group(0, 2)],
            vec![group(31, 2), group(1_000, 0), group(3, 1)],
            vec![staircase.collect()],
        ];
        let everything: RoaringBitmap = (0..DOC_COUNT).collect();
        let some: RoaringBitmap = (0..DOC_COUNT).filter(|doc| doc % 7 < 3).collect();
        // Leaves out whole windows, among them the first one.
        let ranges: RoaringBitmap = (70_000..75_000).chain(190_000..199_000).collect();

        for (query, groups) in queries.iter().enumerate() {
            for (filter_idx, allowed) in [&everything, &some, &ranges].into_iter().enumerate() {
                let filter = BitmapFilter {
                    allowed_bitmap: (filter_idx > 0).then_some(allowed),
                };
                let ctx = RetrievalContext {
                    scorer: &TfScorer(DOC_COUNT),
                    filter: &filter,
                };
                let totals = scan(groups, allowed);
                let label = format!("query {query}, filter {filter_idx}");

                let mut all = BTreeMap::new();
                visit_all_hits(cursors(groups), &ctx, &mut WandStats::default(), |hit| {
                    all.insert(hit.doc_id.as_u32(), hit.score);
                    Ok(())
                })
                .unwrap();
                assert_eq!(all, totals, "{label}");

                for (order, top_k) in [
                    (SortOrder::Desc, 1),
                    (SortOrder::Desc, 20),
                    (SortOrder::Desc, 900),
                    (SortOrder::Asc, 20),
                ] {
                    let mut expected: Vec<(u32, f64)> =
                        totals.iter().map(|(&doc, &score)| (doc, score)).collect();
                    expected.sort_by(|a, b| match order {
                        SortOrder::Desc => b.1.total_cmp(&a.1),
                        SortOrder::Asc => a.1.total_cmp(&b.1),
                    });
                    expected.truncate(top_k);
                    expected.sort_by_key(|&(doc_id, _)| doc_id);

                    let got = first_hits(cursors(groups), order, top_k, &ctx).unwrap();
                    assert_eq!(got, expected, "{label}, {order:?} {top_k}");
                }
            }
        }
    }

    #[test]
    fn corrupt_posting_lists_are_reported() {
        let postings: Vec<PostingInput> = (0..6_000)
            .map(|doc_id| PostingInput {
                doc_id: DocId(doc_id),
                field_mask: 1,
                field_tfs: vec![if doc_id % 2_500 == 7 { 3 } else { 1 }],
                score: 3.0,
            })
            .collect();
        let (bytes, blocks, _) = encode_posting_list(&postings).unwrap();
        assert_eq!(
            best_of_every_document(&bytes, blocks, 6_000).unwrap(),
            [7, 2_507, 5_007]
        );
        // The list goes on after the last document of the index.
        assert!(best_of_every_document(&bytes, blocks, 4_096).is_err());
        assert!(best_of_every_document(&bytes, blocks + 1, 6_000).is_err());
        assert!(best_of_every_document(&bytes[..bytes.len() / 2], blocks, 6_000).is_err());
    }
}
