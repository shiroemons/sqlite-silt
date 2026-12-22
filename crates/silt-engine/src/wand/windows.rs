#![forbid(unsafe_code)]
//! Window-at-a-time scoring for queries whose candidates cover a good part of the index.
//!
//! Visiting one document at a time means moving and re-sorting every cursor for each candidate. Here
//! the doc-id space is cut into windows instead, and each group adds its scores for a whole window to
//! a flat array, so a posting costs one array write. Hits, scores, and tie-breaking are identical to
//! [`super::block_max_wand`].

use std::collections::BinaryHeap;

use super::{
    DocFilter, EXHAUSTED_DOC, GroupCursor, PostingScorer, RetrievalContext, TermCursor, WAND_EPS,
    WIDE_GROUP_TERMS, WandHit, WandStats,
};
use crate::error::{Result, SiltError};
use crate::postings::{BLOCK_DOCS, BlockHeader, DecodedBlock};
use crate::types::DocId;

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

/// Returns the best `top_k` documents in no particular order, followed by those that score as much as
/// the last one if `keep_ties` is set.
pub(super) fn best_hits<S: PostingScorer, F: DocFilter>(
    groups: Vec<GroupCursor<'_>>,
    top_k: usize,
    keep_ties: bool,
    ctx: &RetrievalContext<'_, S, F>,
    stats: &mut WandStats,
) -> Result<Vec<WandHit>> {
    let mut sink = TopKSink::new(top_k, keep_ties);
    WindowScorer::new(groups, ctx).run(&mut sink, stats)?;
    let tied = sink.tied.unwrap_or_default().into_iter();
    let tied = tied.map(|doc_id| (sink.threshold, doc_id));
    let best = sink.heap.into_iter();
    let best = best.map(|(inverted, doc_id)| (f64::from_bits(!inverted), doc_id));
    Ok(best
        .chain(tied)
        .map(|(score, doc_id)| WandHit {
            doc_id: DocId(doc_id),
            score,
            terms: Vec::new(),
        })
        .collect())
}

/// Returns every document with a positive score in ascending `doc_id` order.
pub(super) fn all_hits<S: PostingScorer, F: DocFilter>(
    groups: Vec<GroupCursor<'_>>,
    ctx: &RetrievalContext<'_, S, F>,
    stats: &mut WandStats,
) -> Result<Vec<WandHit>> {
    let mut sink = AllHitsSink(Vec::new());
    WindowScorer::new(groups, ctx).run(&mut sink, stats)?;
    Ok(sink.0)
}

/// Receives scored documents in ascending `doc_id` order.
trait HitSink {
    /// Lowest score that can still be kept.
    fn threshold(&self) -> f64;
    fn push(&mut self, doc_id: DocId, score: f64);
}

/// Keeps the best `top_k` hits. Scores are positive, so their inverted bits order the worst hit first.
struct TopKSink {
    heap: BinaryHeap<(u64, u32)>,
    top_k: usize,
    threshold: f64,
    /// On request, documents that score exactly `threshold` but are not among the best.
    tied: Option<Vec<u32>>,
}

impl TopKSink {
    fn new(top_k: usize, keep_ties: bool) -> Self {
        Self {
            heap: BinaryHeap::new(),
            top_k,
            threshold: 0.0,
            tied: keep_ties.then(Vec::new),
        }
    }
}

impl HitSink for TopKSink {
    fn threshold(&self) -> f64 {
        self.threshold
    }

    fn push(&mut self, doc_id: DocId, score: f64) {
        let entry = (!score.to_bits(), doc_id.as_u32());
        let rejected = if self.heap.len() < self.top_k {
            self.heap.push(entry);
            None
        } else {
            match self.heap.peek_mut() {
                Some(mut worst) if entry < *worst => Some(std::mem::replace(&mut *worst, entry)),
                _ => Some(entry),
            }
        };
        let Some(&(inverted, _)) = self.heap.peek() else {
            return;
        };
        if self.heap.len() >= self.top_k {
            let threshold = f64::from_bits(!inverted);
            if threshold > self.threshold
                && let Some(tied) = &mut self.tied
            {
                tied.clear();
            }
            self.threshold = threshold;
        }
        if let Some(tied) = &mut self.tied
            && let Some((score, doc_id)) = rejected
            && score == inverted
        {
            tied.push(doc_id);
        }
    }
}

struct AllHitsSink(Vec<WandHit>);

impl HitSink for AllHitsSink {
    fn threshold(&self) -> f64 {
        0.0
    }

    fn push(&mut self, doc_id: DocId, score: f64) {
        self.0.push(WandHit {
            doc_id,
            score,
            terms: Vec::new(),
        });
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

    /// Clears the first `docs` documents of every group, which are the only ones in use.
    fn clear(&mut self, docs: usize) {
        for run in self.scores.chunks_mut(self.capacity) {
            run.get_mut(..docs).unwrap_or(&mut []).fill(0.0);
        }
        self.seen.fill(0);
    }
}

struct WindowScorer<'r, 'a, S, F> {
    ctx: &'r RetrievalContext<'r, S, F>,
    /// In query order, because summing in that order keeps scores identical to the other paths.
    groups: Vec<GroupCursor<'a>>,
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
        groups.sort_by_key(|group| group.query_pos);
        let max_span = max_span(groups.len(), groups.iter().any(is_wide));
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
        while let Some(window) = self.next_window(resume, sink.threshold())? {
            resume = window.end;
            let threshold = sink.threshold();
            if threshold > 0.0 {
                self.tighten_uppers(window)?;
            }
            let total_upper: f64 = self.uppers.iter().sum();
            if total_upper + WAND_EPS >= threshold {
                self.score_groups(window, total_upper, threshold, stats)?;
                self.emit(window, sink, stats)?;
            }
            for tc in self.groups.iter_mut().flat_map(|group| &mut group.terms) {
                tc.skip_blocks_before(window.end, stats)?;
            }
        }
        Ok(())
    }

    /// Returns the next window from `resume` on that can hold a hit, or `None` when there is none.
    fn next_window(&mut self, resume: u32, threshold: f64) -> Result<Option<DocWindow>> {
        for (group, upper) in self.groups.iter_mut().zip(&mut self.uppers) {
            group.terms.retain(|tc| tc.cur_header.is_some());
            let bounds = group.terms.iter().map(|tc| tc.term_upper_bound);
            *upper = bounds.fold(0.0, f64::max);
        }
        let total_upper: f64 = self.uppers.iter().sum();
        if total_upper + WAND_EPS < threshold {
            return Ok(None);
        }
        let mut next_doc = EXHAUSTED_DOC;
        for (group, upper) in self.groups.iter_mut().zip(&self.uppers) {
            // The threshold only rises, so a term that is too weak now stays so.
            let min_score = threshold - (total_upper - upper);
            group
                .terms
                .retain(|tc| tc.term_upper_bound + WAND_EPS >= min_score);
            next_doc = group
                .terms
                .iter()
                .map(TermCursor::doc_id)
                .fold(next_doc, u32::min);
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
        Ok(Some(DocWindow { base, end }))
    }

    /// Lowers the upper bounds to what the blocks inside `window` allow. Wide groups keep theirs, as
    /// looking at the blocks of every term costs more than it saves.
    fn tighten_uppers(&mut self, window: DocWindow) -> Result<()> {
        for (group, upper) in self.groups.iter().zip(&mut self.uppers) {
            if !is_wide(group) {
                *upper = 0.0;
                for tc in &group.terms {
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
                if !is_wide(group) && left < window.docs() / SEEK_RATIO {
                    let mut buffers = self.buffers.group(idx);
                    for tc in &mut group.terms {
                        tc.score_seen(window, min_score, self.ctx.scorer, &mut buffers, stats)?;
                    }
                    remaining -= upper;
                    continue;
                }
                let Buffers { allowed, seen, .. } = &mut self.buffers;
                allowed.copy_from_slice(seen);
            }
            let wide = is_wide(group);
            let mut buffers = self.buffers.group(idx);
            for tc in &mut group.terms {
                if !tc.block_decoded {
                    std::mem::swap(&mut tc.decoded, &mut self.spare);
                }
                tc.score_window(window, min_score, self.ctx.scorer, &mut buffers, stats)?;
                // Most terms of a wide group are rare, so their block reaches into the next window.
                // Decoding it again there is cheaper than a set of buffers for each of the terms.
                tc.block_decoded &= !wide;
                if !tc.block_decoded {
                    std::mem::swap(&mut tc.decoded, &mut self.spare);
                }
            }
            remaining -= upper;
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
        let filter = self.ctx.filter;
        let buffers = &self.buffers;
        for_each_bit(&buffers.seen, |slot| {
            let doc_id = DocId(window.base.saturating_add(slot));
            let total = buffers.total(0..self.groups.len(), slot);
            stats.docs_scored = stats.docs_scored.saturating_add(1);
            if total > 0.0
                && total >= sink.threshold()
                && (filter.next_allowed_is_exact() || filter.allows(doc_id)?)
            {
                sink.push(doc_id, total);
            }
            Ok(())
        })?;
        self.buffers.clear(window.docs());
        Ok(())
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
        f64::from(header.max_block_score) * self.decay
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

/// Returns how many documents a window may grow to for `group_count` groups.
fn max_span(group_count: usize, any_wide: bool) -> u32 {
    if !any_wide {
        return FIRST_SPAN;
    }
    let groups = u32::try_from(group_count).unwrap_or(u32::MAX);
    MAX_BUFFERED_SCORES
        .checked_div(groups)
        .unwrap_or(WIDE_SPAN)
        .clamp(FIRST_SPAN, WIDE_SPAN)
}

const fn is_wide(group: &GroupCursor<'_>) -> bool {
    group.terms.len() >= WIDE_GROUP_TERMS
}

fn to_index(value: u32) -> usize {
    usize::try_from(value).unwrap_or(usize::MAX)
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
    use super::super::AllowAllFilter;
    use super::*;
    use crate::format::TermTableEntry;
    use crate::postings::{PostingInput, encode_posting_list};
    use crate::query::MatchKind;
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
    fn top_k_sink_keeps_the_best_scores_and_the_first_of_equal_ones() {
        let hits = [(1, 0.5), (2, 2.0), (3, 0.5), (4, 1.0), (5, 0.5), (6, 1.0)];
        let best_and_tied = |top_k: usize, keep_ties: bool| {
            let mut sink = TopKSink::new(top_k, keep_ties);
            for (doc_id, score) in hits {
                sink.push(DocId(doc_id), score);
            }
            let best = sink.heap.into_sorted_vec();
            let best: Vec<u32> = best.iter().map(|&(_, doc_id)| doc_id).collect();
            (sink.threshold, best, sink.tied)
        };
        let expected: [(usize, f64, &[u32], &[u32]); 6] = [
            (1, 2.0, &[2], &[]),
            // The ties at 0.5 are forgotten once the last place takes a score of 1.0.
            (2, 1.0, &[2, 4], &[6]),
            (3, 1.0, &[2, 4, 6], &[]),
            (4, 0.5, &[2, 4, 6, 1], &[5, 3]),
            (5, 0.5, &[2, 4, 6, 1, 3], &[5]),
            (6, 0.5, &[2, 4, 6, 1, 3, 5], &[]),
        ];
        for (top_k, threshold, best, tied) in expected {
            let (got_threshold, got_best, got_tied) = best_and_tied(top_k, true);
            assert!((got_threshold - threshold).abs() < f64::EPSILON, "{top_k}");
            assert_eq!(got_best, best, "{top_k}");
            assert_eq!(got_tied.unwrap(), tied, "{top_k}");
            assert_eq!(best_and_tied(top_k, false).1, best, "{top_k}");
        }
    }

    #[test]
    fn window_buffers_stay_bounded_for_long_queries() {
        for group_count in 1..=MAX_GROUPS {
            for any_wide in [false, true] {
                let scores = to_index(max_span(group_count, any_wide)) * group_count;
                assert!(scores <= to_index(MAX_BUFFERED_SCORES));
            }
        }
        assert_eq!(max_span(1, true), WIDE_SPAN);
    }

    /// Scores every posting by its term frequency in an index of the given size.
    struct TfScorer(u32);

    impl PostingScorer for TfScorer {
        fn score_posting(&self, _: DocId, _: u16, tfs: &[u32], _: f64) -> Result<f64> {
            Ok(tfs.iter().copied().map(f64::from).sum())
        }

        fn doc_count(&self) -> u32 {
            self.0
        }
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
        let term = TermCursor::new(None, MatchKind::Exact, entry, bytes, doc_count)?;
        let groups = vec![GroupCursor::new(0, String::new(), vec![term])];
        assert!(pays_off(&groups, doc_count, u64::MAX));
        let ctx = RetrievalContext {
            scorer: &TfScorer(doc_count),
            filter: &AllowAllFilter,
        };
        let mut hits = best_hits(groups, 3, false, &ctx, &mut WandStats::default())?;
        hits.sort_unstable_by_key(|hit| hit.doc_id);
        Ok(hits.iter().map(|hit| hit.doc_id.as_u32()).collect())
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
