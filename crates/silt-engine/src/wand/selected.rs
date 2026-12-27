#![forbid(unsafe_code)]
//! Term-at-a-time scoring of documents that are known beforehand.
//!
//! A token such as 市 expands to thousands of terms with more than a million postings. Windows go through
//! them in small steps, and decode the block of a term again for every window that it reaches into. Known
//! documents need a single pass over the posting lists instead, and most blocks turn out to hold none of
//! them as soon as their document ids are decoded. Hits, scores, and tie-breaking are identical to
//! [`super::block_max_wand`].

use std::iter::repeat_n;

use roaring::RoaringBitmap;

use super::{
    DocFilter, FirstByScore, FirstHits, GroupCursor, MIN_WINDOW_DOCS, PostingScorer,
    RetrievalContext, TermCursor, WAND_EPS, WIDE_GROUP_TERMS, WandStats, windows,
};
use crate::error::{Result, SiltError};
use crate::postings::{
    BLOCK_DOCS, BLOCK_HEADER_SIZE, BlockHeader, DecodedBlock, decode_block_doc_ids_masked,
    decode_doc_ids, decode_frequencies,
};
use crate::query::SortOrder;
use crate::types::{DocId, to_index};

/// Share of the highest possible score that the last document to keep reaches in most queries.
const LIKELY_SHARE: f64 = 0.8;

/// Documents that are scored before all others, so that a threshold is available for those.
const FIRST_DOCS: usize = 4_096;

/// Offers every allowed document to `first` if that is less work than to go through windows. Returns
/// `false` without doing anything otherwise.
pub(super) fn offer_allowed<S: PostingScorer, F: DocFilter>(
    groups: &[GroupCursor<'_>],
    first: &mut FirstHits<()>,
    ctx: &RetrievalContext<'_, S, F>,
    stats: &mut WandStats,
) -> Result<bool> {
    let Some(allowed) = ctx.filter.allowed_docs() else {
        return Ok(false);
    };
    let tokens = Tokens::new(groups, ctx.scorer.doc_count());
    if !tokens.fit_into_memory(allowed.len()) || !tokens.beat_windows(allowed.len(), 0.0) {
        return Ok(false);
    }
    let docs: Vec<DocId> = allowed.iter().map(DocId).collect();
    tokens.offer(&docs, first, None, ctx.scorer, stats)?;
    Ok(true)
}

/// Passes the scores of all `matched` documents to `visit` in `doc_id` order if that is less work than to
/// go through windows. Returns `false` without doing anything otherwise.
pub(super) fn visit_matched<S: PostingScorer>(
    groups: &[GroupCursor<'_>],
    matched: &RoaringBitmap,
    scorer: &S,
    stats: &mut WandStats,
    mut visit: impl FnMut(DocId, f64) -> Result<()>,
) -> Result<bool> {
    let tokens = Tokens::new(groups, scorer.doc_count());
    if !tokens.fit_into_memory(matched.len()) || !tokens.beat_seeking(groups, matched.len()) {
        return Ok(false);
    }
    let docs: Vec<DocId> = matched.iter().map(DocId).collect();
    tokens.check_range(&docs)?;
    let mut scorer = DocScorer::new(scorer);
    let mut rest = docs.as_slice();
    while let Some((batch, later)) = tokens.split_batch(rest, usize::MAX) {
        for (doc_id, total) in tokens
            .score_batch(batch, 0.0, 0.0, &mut scorer, stats)?
            .into_totals()
        {
            if total > 0.0 {
                visit(doc_id, total)?;
            }
        }
        rest = later;
    }
    Ok(true)
}

/// Offers the documents that can be the first ones to `first` if these are few enough. Returns `true` if no
/// other document can be kept after that. Otherwise `first` tells how much a document has to score at least.
pub(super) fn offer_best<S: PostingScorer, F: DocFilter>(
    groups: &[GroupCursor<'_>],
    wanted: FirstByScore,
    first: &mut FirstHits<()>,
    ctx: &RetrievalContext<'_, S, F>,
    stats: &mut WandStats,
) -> Result<bool> {
    if wanted.order != SortOrder::Desc || groups.len() < 2 || !groups.iter().any(is_wide) {
        return Ok(false);
    }
    let tokens = Tokens::new(groups, ctx.scorer.doc_count());
    // A few documents are scored sooner than the strongest ones are looked for.
    let few = u64::try_from(FIRST_DOCS).unwrap_or(u64::MAX);
    let any_rare = split_rarest(&tokens.by_postings, tokens.likely_floor())
        .is_some_and(|(rarest, _)| postings_of(rarest) <= few);
    if any_rare {
        return Ok(tokens.offer_rarest(first, ctx, stats)?
            || tokens.offer_strongest(wanted, first, ctx, stats)?);
    }
    Ok(tokens.offer_strongest(wanted, first, ctx, stats)?
        || tokens.offer_rarest(first, ctx, stats)?)
}

/// Splits `tokens` after as few of them as it takes for the others not to reach `floor`. Returns `None` if
/// it takes all.
fn split_rarest<'t, 'g, 'a>(
    tokens: &'t [Token<'g, 'a>],
    floor: f64,
) -> Option<(&'t [Token<'g, 'a>], &'t [Token<'g, 'a>])> {
    (1..tokens.len())
        .filter_map(|count| tokens.split_at_checked(count))
        .find(|(_, others)| cannot_reach(others, floor))
}

/// Returns `true` if documents that only match `tokens` score less than `floor`.
fn cannot_reach(tokens: &[Token<'_, '_>], floor: f64) -> bool {
    upper_bound(tokens) + WAND_EPS < floor
}

/// Returns the highest score that `tokens` can give a document together.
fn upper_bound(tokens: &[Token<'_, '_>]) -> f64 {
    let upper_bounds = tokens.iter().map(|token| token.group.term_upper_bound());
    upper_bounds.sum()
}

fn postings_of(tokens: &[Token<'_, '_>]) -> u64 {
    tokens.iter().map(|token| token.postings).sum()
}

const fn is_wide(group: &GroupCursor<'_>) -> bool {
    group.terms.len() >= WIDE_GROUP_TERMS
}

/// Returns the allowed documents that match `tokens`, in ascending order.
fn docs_of(tokens: &[Token<'_, '_>], filter: &impl DocFilter) -> Result<Vec<DocId>> {
    let postings = usize::try_from(postings_of(tokens)).unwrap_or(0);
    let mut ids = Vec::with_capacity(postings);
    let (mut deltas, mut masks) = (Vec::new(), Vec::new());
    for term in tokens.iter().flat_map(|token| &token.group.terms) {
        term.for_each_block(|block| {
            decode_block_doc_ids_masked(
                block.header,
                block.payload,
                block.prev_last,
                term.allowed_field_mask,
                &mut deltas,
                &mut masks,
                &mut ids,
            )?;
            Ok(true)
        })?;
    }
    ids.sort_unstable();
    ids.dedup();
    let mut failure = None;
    ids.retain(|&raw_id| {
        filter.allows(DocId(raw_id)).unwrap_or_else(|error| {
            failure = Some(error);
            false
        })
    });
    if let Some(error) = failure {
        return Err(error);
    }
    Ok(ids.into_iter().map(DocId).collect())
}

/// Returns the terms of `group` that can give a document at least `min_score`.
fn strong_terms<'t, 'a>(
    group: &'t GroupCursor<'a>,
    min_score: f64,
) -> impl Iterator<Item = &'t TermCursor<'a>> {
    let terms = group.terms.iter();
    terms.filter(move |term| term.term_upper_bound() + WAND_EPS >= min_score)
}

fn strong_postings(group: &GroupCursor<'_>, min_score: f64) -> u64 {
    let terms = strong_terms(group, min_score);
    terms.map(TermCursor::remaining_postings).sum()
}

/// Returns how many bytes the sets take at most that a search holds at once.
pub(super) fn max_set_bytes(doc_count: u32) -> usize {
    DocSet::word_count(doc_count)
        .saturating_mul(size_of::<u64>())
        .saturating_mul(2)
}

/// One bit for every document of the index.
struct DocSet(Vec<u64>);

impl DocSet {
    fn new(doc_count: u32) -> Self {
        Self(vec![0; Self::word_count(doc_count)])
    }

    fn word_count(doc_count: u32) -> usize {
        to_index(doc_count.div_ceil(64))
    }

    #[inline]
    fn insert(&mut self, doc_id: DocId) {
        if let Some(word) = self.0.get_mut(doc_id.as_usize() >> 6) {
            *word |= 1 << (doc_id.as_u32() & 63);
        }
    }

    fn len(&self) -> u64 {
        self.0.iter().map(|word| u64::from(word.count_ones())).sum()
    }

    fn keep_common(&mut self, other: &Self) {
        for (word, other) in self.0.iter_mut().zip(&other.0) {
            *word &= other;
        }
    }

    fn keep_allowed(&mut self, filter: &impl DocFilter) -> Result<()> {
        for (base, word) in (0_u32..).step_by(64).zip(&mut self.0) {
            for_each_doc(base, *word, |doc_id| {
                if !filter.allows(doc_id)? {
                    *word &= !(1 << (doc_id.as_u32() & 63));
                }
                Ok(())
            })?;
        }
        Ok(())
    }

    /// Returns the sets of 64 documents each that are not empty, with the first of these documents.
    fn words(&self) -> impl Iterator<Item = (u32, u64)> {
        let words = (0_u32..).step_by(64).zip(self.0.iter().copied());
        words.filter(|&(_, word)| word != 0)
    }
}

/// Passes the documents of `word` to `visit`, the lowest bit of which stands for `base`.
fn for_each_doc(
    base: u32,
    mut word: u64,
    mut visit: impl FnMut(DocId) -> Result<()>,
) -> Result<()> {
    while word != 0 {
        visit(DocId(base.saturating_add(word.trailing_zeros())))?;
        word &= word.wrapping_sub(1);
    }
    Ok(())
}

struct Token<'g, 'a> {
    group: &'g GroupCursor<'a>,
    /// Place of its score among those of a document.
    place: usize,
    postings: u64,
}

/// A token without which a document cannot reach some score.
struct NeededToken<'g, 'a> {
    group: &'g GroupCursor<'a>,
    /// What a term has to give the document at least.
    min_score: f64,
    /// Postings of the terms that can.
    postings: u64,
}

struct Tokens<'g, 'a> {
    by_postings: Vec<Token<'g, 'a>>,
    doc_count: u32,
}

impl<'g, 'a> Tokens<'g, 'a> {
    /// `groups` have to be in query order.
    fn new(groups: &'g [GroupCursor<'a>], doc_count: u32) -> Self {
        let tokens = groups.iter().enumerate().map(|(place, group)| Token {
            group,
            place,
            postings: group.terms.iter().map(TermCursor::remaining_postings).sum(),
        });
        let mut by_postings: Vec<_> = tokens.collect();
        by_postings.sort_by_key(|token| token.postings);
        Self {
            by_postings,
            doc_count,
        }
    }

    /// Returns what the last document to keep scores in most queries.
    fn likely_floor(&self) -> f64 {
        upper_bound(&self.by_postings) * LIKELY_SHARE
    }

    /// Offers the documents of the rarest tokens to `first` if that promises to be less work than to go
    /// through windows. Returns `true` if no other document can be kept after that.
    ///
    /// The best documents usually contain every token, so they are among those of the rarest one. That is
    /// certain once the last of them scores higher than all the other tokens can together.
    fn offer_rarest<S: PostingScorer, F: DocFilter>(
        &self,
        first: &mut FirstHits<()>,
        ctx: &RetrievalContext<'_, S, F>,
        stats: &mut WandStats,
    ) -> Result<bool> {
        let likely_floor = self.likely_floor();
        let Some((rarest, others)) = split_rarest(&self.by_postings, likely_floor) else {
            return Ok(false);
        };
        let postings = postings_of(rarest);
        if !self.fit_into_memory(postings) || !self.beat_windows(postings, likely_floor) {
            return Ok(false);
        }
        let docs = docs_of(rarest, ctx.filter)?;
        let needed = Some(upper_bound(others) + WAND_EPS);
        if !self.offer(&docs, first, needed, ctx.scorer, stats)? {
            return Ok(false);
        }
        let floor = first.lowest_kept();
        if cannot_reach(others, floor) {
            return Ok(true);
        }

        // Now it is certain how much a document has to score. The next tokens may rule out all others.
        let Some((added, _)) = split_rarest(others, floor) else {
            return Ok(false);
        };
        let more = postings_of(added);
        if !self.fit_into_memory(postings.saturating_add(more)) || !self.beat_windows(more, floor) {
            return Ok(false);
        }
        let mut more = docs_of(added, ctx.filter)?;
        more.retain(|doc_id| docs.binary_search(doc_id).is_err());
        self.offer(&more, first, None, ctx.scorer, stats)?;
        Ok(true)
    }

    /// Offers the documents with the strongest terms to `first` as long as few enough of them can be among
    /// the first ones. Returns `true` if no other document can be kept after that. Otherwise `first` is
    /// empty, but may have a higher floor.
    ///
    /// To reach a score, a document needs a strong term for every token that the others cannot make up
    /// for. The search guesses a high score, and lowers it until some documents may reach it. Once enough
    /// of these do, they are the first ones. Until then, the last one to keep tells how much a document has
    /// to score at least, and the next guess is that or something in between.
    fn offer_strongest<S: PostingScorer, F: DocFilter>(
        &self,
        wanted: FirstByScore,
        first: &mut FirstHits<()>,
        ctx: &RetrievalContext<'_, S, F>,
        stats: &mut WandStats,
    ) -> Result<bool> {
        /// More guesses than any query needs that this pays off for.
        const MAX_GUESSES: usize = 24;
        /// Documents that are enough to find out how good a guess is.
        const SAMPLE_DOCS: u64 = 16_384;

        // Without much to decode again, windows are the better way to leave out weak terms.
        let (_, again) = self.work(0, 0.0);
        if again < postings_of(&self.by_postings) {
            return Ok(false);
        }
        let top_k = u64::try_from(wanted.top_k).unwrap_or(u64::MAX);
        let enough = top_k.saturating_mul(2);
        let sample = SAMPLE_DOCS.max(top_k.saturating_mul(16));
        // All of this is lost if no guess turns out to be right.
        let mut budget = (self.window_work(0.0) / 10).saturating_mul(3);
        // Hits from another way of retrieval would come up again.
        *first = FirstHits::restart(wanted, first.lowest_kept());
        let mut next_guess = self.guess_below(upper_bound(&self.by_postings), first.floor);
        let mut last_postings = 0_u64;
        for _ in 0..MAX_GUESSES {
            let Some(guess) = next_guess else {
                break;
            };
            let needed = self.needed(guess);
            let Some(rarest) = needed.first() else {
                break;
            };
            let floor = first.floor;
            let too_few = |docs: u64| floor <= 0.0 && docs < enough;
            let postings: u64 = needed.iter().map(|token| token.postings).sum();
            // No other terms than for the last guess lead to the same documents.
            if too_few(rarest.postings) || (floor <= 0.0 && postings == last_postings) {
                next_guess = self.guess_below(guess, floor);
                continue;
            }
            last_postings = postings;

            // This guess is the last one if it is certain that enough documents score as much. What the
            // others took does not matter anymore then.
            let certain = floor >= guess;
            let limit = if certain {
                self.window_work(guess)
            } else {
                budget
            };
            if rarest.postings > limit {
                break;
            }
            let (docs, read) = self.docs_with(&needed, ctx.filter)?;
            let left = limit.saturating_sub(read);
            let count = docs.len();
            if too_few(count) {
                budget = left;
                next_guess = self.guess_below(guess, floor);
                continue;
            }
            let all = certain || count / 2 <= sample;
            let scored = if all { count } else { sample };
            let Some(left) = left.checked_sub(self.scoring_work(scored, guess)) else {
                break;
            };
            if !certain {
                budget = left;
            }
            let mut found = FirstHits::restart(wanted, floor);
            self.offer_set(&docs, scored, guess, &mut found, ctx.scorer, stats)?;
            let reached = found.lowest_kept();
            if all && reached >= guess {
                *first = found;
                return Ok(true);
            }
            // Scores below the guess may be too low, so these documents have to be scored again.
            *first = FirstHits::restart(wanted, reached);
            next_guess = self.guess_below(guess, reached);
        }
        Ok(false)
    }

    /// Returns the next score to try after `guess` if the last document to keep scores at least `reached`,
    /// or `None` if there are too many documents to look at.
    fn guess_below(&self, guess: f64, reached: f64) -> Option<f64> {
        /// Factor from a guess that too few documents may reach to the next one.
        const STEP: f64 = 0.95;
        /// Share of a guess from which on something in between is not worth another round.
        const CLOSE: f64 = 0.9;
        /// Documents that are few enough to be scored without a better guess.
        const FEW_DOCS: u64 = 16_384;
        /// Documents that are few enough to look at if they still may not be the first ones.
        const SOME_DOCS: u64 = 65_536;

        if reached <= 0.0 {
            return Some(guess * STEP);
        }
        let at_reached = self.likely_docs(reached);
        if reached >= guess * CLOSE || at_reached.is_some_and(|docs| docs <= FEW_DOCS) {
            return Some(reached);
        }
        // Something in between has to bring in other documents, but leave out many.
        let between = f64::midpoint(guess, reached);
        let limit = at_reached.map_or(SOME_DOCS, |docs| docs / 2);
        let at_between = self.likely_docs(between);
        if at_between > self.likely_docs(guess) && at_between.is_some_and(|docs| docs <= limit) {
            Some(between)
        } else {
            at_reached.map(|_| reached)
        }
    }

    /// Returns about how many documents may reach `score` if their tokens are independent of each other, or
    /// `None` if they need no token.
    fn likely_docs(&self, score: f64) -> Option<u64> {
        let doc_count = u64::from(self.doc_count).max(1);
        let postings = self.needed(score).into_iter().map(|token| token.postings);
        postings.reduce(|docs, postings| {
            let both = docs.saturating_mul(postings.min(doc_count));
            both.checked_div(doc_count).unwrap_or(docs)
        })
    }

    /// Returns what a term of `token` has to give a document at least for it to reach `score`, or `None` if
    /// the other tokens can do that alone.
    fn needed_from(&self, token: &Token<'_, '_>, score: f64) -> Option<f64> {
        let others = upper_bound(&self.by_postings) - token.group.term_upper_bound();
        (others + WAND_EPS < score).then_some(score - others)
    }

    /// Returns the tokens that a document needs to reach `score`, those that the fewest can have first.
    fn needed(&self, score: f64) -> Vec<NeededToken<'g, 'a>> {
        let mut needed: Vec<_> = (self.by_postings.iter())
            .filter_map(|token| {
                let min_score = self.needed_from(token, score)?;
                Some(NeededToken {
                    group: token.group,
                    min_score,
                    postings: strong_postings(token.group, min_score),
                })
            })
            .collect();
        needed.sort_by_key(|token| token.postings);
        needed
    }

    /// Returns about how much work it is to find the documents that score at least `floor` in windows, as
    /// the number of postings that are decoded meanwhile.
    fn window_work(&self, floor: f64) -> u64 {
        /// Work for a posting that a window decodes and scores.
        const POSTING: u64 = 2;

        let (_, again) = self.work(0, floor);
        let once: u64 = self.postings_for(floor).sum();
        once.saturating_mul(POSTING).saturating_add(again)
    }

    /// Same as [`Self::window_work`] to score `docs` documents that may reach `guess`.
    fn scoring_work(&self, docs: u64, guess: f64) -> u64 {
        /// Work for a document whose scores are looked up and added up.
        const DOC: u64 = 32;

        // Every document is in one block of a term at most, and hardly ever in many terms of a token.
        let most = docs.saturating_mul(u64::try_from(BLOCK_DOCS).unwrap_or(u64::MAX));
        let read = self.postings_for(guess).map(|postings| postings.min(most));
        read.sum::<u64>().saturating_add(docs.saturating_mul(DOC))
    }

    /// Returns the postings of the terms of every token that can matter for a document to reach `score`.
    fn postings_for(&self, score: f64) -> impl Iterator<Item = u64> {
        self.by_postings.iter().map(move |token| {
            let min_score = self.needed_from(token, score).unwrap_or(0.0);
            strong_postings(token.group, min_score)
        })
    }

    /// Returns the allowed documents that have a strong enough term for each of the `needed` tokens, and
    /// maybe some that only have one for the first of them. Also returns how many postings that took.
    fn docs_with(
        &self,
        needed: &[NeededToken<'_, '_>],
        filter: &impl DocFilter,
    ) -> Result<(DocSet, u64)> {
        /// Postings that are read in the time that it takes to score a document.
        const DOC: u64 = 64;

        let mut docs: Option<DocSet> = None;
        let mut read = 0_u64;
        let (mut deltas, mut masks, mut ids) = (Vec::new(), Vec::new(), Vec::new());
        for token in needed {
            // A few documents are scored sooner than they are looked for among many others.
            if (docs.as_ref()).is_some_and(|docs| docs.len().saturating_mul(DOC) < token.postings) {
                break;
            }
            read = read.saturating_add(token.postings);
            let mut of_token = DocSet::new(self.doc_count);
            for term in strong_terms(token.group, token.min_score) {
                term.for_each_block(|block| {
                    if term.block_upper_bound(block.header) + WAND_EPS < token.min_score {
                        return Ok(true);
                    }
                    let last = block.header.last_doc_id;
                    self.check_range(&[last])?;
                    if block.header.doc_count == 1 && term.allowed_field_mask == u16::MAX {
                        of_token.insert(last);
                        return Ok(true);
                    }
                    ids.clear();
                    decode_block_doc_ids_masked(
                        block.header,
                        block.payload,
                        block.prev_last,
                        term.allowed_field_mask,
                        &mut deltas,
                        &mut masks,
                        &mut ids,
                    )?;
                    for &raw_id in &ids {
                        of_token.insert(DocId(raw_id));
                    }
                    Ok(true)
                })?;
            }
            if let Some(docs) = &docs {
                of_token.keep_common(docs);
            }
            docs = Some(of_token);
        }
        let mut docs = docs.unwrap_or_else(|| DocSet::new(self.doc_count));
        docs.keep_allowed(filter)?;
        Ok((docs, read))
    }

    /// Scores the first of `docs`, about `limit`, and offers them to `first`. Scores of less than `guess` may
    /// turn out too low, as terms that are too weak for that are left out.
    fn offer_set<S: PostingScorer>(
        &self,
        docs: &DocSet,
        limit: u64,
        guess: f64,
        first: &mut FirstHits<()>,
        scorer: &S,
        stats: &mut WandStats,
    ) -> Result<()> {
        let mut scorer = DocScorer::new(scorer);
        let mut left = usize::try_from(limit).unwrap_or(usize::MAX);
        let most = self.most_rows().max(64);
        // Without a floor, a small batch comes first, so that there is one for the others.
        let mut batch_docs = if first.floor > 0.0 {
            most
        } else {
            FIRST_DOCS.min(most)
        };
        let mut ids = Vec::with_capacity(most.min(left));
        let mut words = docs.words().peekable();
        while let Some((base, word)) = words.next() {
            for_each_doc(base, word, |doc_id| {
                ids.push(doc_id);
                Ok(())
            })?;
            let is_full = ids.len().saturating_add(64) > batch_docs || ids.len() >= left;
            if words.peek().is_some() && !is_full {
                continue;
            }
            let mut rest = ids.as_slice();
            while let Some((batch, later)) = self.split_batch(rest, usize::MAX) {
                self.offer_batch(batch, first, guess, None, &mut scorer, stats)?;
                rest = later;
            }
            left = left.saturating_sub(ids.len());
            if left == 0 {
                break;
            }
            ids.clear();
            batch_docs = most;
        }
        Ok(())
    }

    /// Returns `true` if it is less work to read all posting lists once and to score `docs` documents than
    /// to find those that score at least `floor` in windows.
    fn beat_windows(&self, docs: u64, floor: f64) -> bool {
        let (once, again) = self.work(docs, floor);
        once < again
    }

    /// Same as [`Self::beat_windows`] if exactly `docs` documents have to be scored, for which windows may
    /// not be worth it either. Wide groups are then read in windows of their own around each document.
    fn beat_seeking(&self, groups: &[GroupCursor<'_>], docs: u64) -> bool {
        /// Work per posting in such a window, as the number of postings that are decoded meanwhile.
        const POSTING: u64 = 3;

        let (once, mut again) = self.work(docs, 0.0);
        if !windows::pays_off(groups, self.doc_count, docs) {
            let doc_count = u64::from(self.doc_count);
            let nearby = docs
                .saturating_mul(u64::from(MIN_WINDOW_DOCS))
                .min(doc_count);
            let wide = self.by_postings.iter().filter(|token| is_wide(token.group));
            let postings: u64 = wide.map(|token| token.postings).sum();
            let read = postings.saturating_mul(nearby).checked_div(doc_count);
            again = again.saturating_add(read.unwrap_or(0).saturating_mul(POSTING));
        }
        once < again
    }

    /// Returns the work to read all posting lists once and to score `docs` documents, and what windows need
    /// to decode the blocks of wide groups again for each of them that a block reaches into.
    fn work(&self, docs: u64, floor: f64) -> (u64, u64) {
        /// Work that a block takes, and a document, as the number of postings that are decoded meanwhile.
        const BLOCK: u64 = 32;
        const DOC: u64 = 10;

        let total = upper_bound(&self.by_postings);
        let (mut once, mut again) = (docs.saturating_mul(DOC), 0_u64);
        for Token { group, .. } in &self.by_postings {
            let others = total - group.term_upper_bound();
            for term in &group.terms {
                let blocks = u64::from(term.block_count);
                let postings = term.remaining_postings();
                once = once
                    .saturating_add(postings)
                    .saturating_add(blocks.saturating_mul(BLOCK));
                // Windows leave out terms that are too weak.
                if is_wide(group) && term.term_upper_bound() + others + WAND_EPS >= floor {
                    let block = postings.min(u64::try_from(BLOCK_DOCS).unwrap_or(u64::MAX));
                    let work = block.saturating_add(BLOCK);
                    let times = term.times_decoded_again(self.doc_count);
                    again = again.saturating_add(times.saturating_mul(work));
                }
            }
        }
        (once, again)
    }

    /// Returns `true` if it is certain that all of this needs no more memory than windows may take, which
    /// the search has reserved: a quarter for the ids of `docs` documents, and the rest for a batch of them.
    fn fit_into_memory(&self, docs: u64) -> bool {
        let ids = usize::try_from(docs)
            .unwrap_or(usize::MAX)
            .saturating_mul(size_of::<DocId>());
        ids <= self.window_bytes() / 4
    }

    fn window_bytes(&self) -> usize {
        windows::max_score_bytes(self.by_postings.len(), true, self.doc_count)
    }

    fn check_range(&self, docs: &[DocId]) -> Result<()> {
        if docs.last().is_some_and(|id| id.as_u32() >= self.doc_count) {
            return Err(SiltError::InvalidFormat(
                "posting list continues past doc_count".to_owned(),
            ));
        }
        Ok(())
    }

    /// Scores `docs`, which have to ascend, and offers those that match to `first`.
    ///
    /// With `needed`, this is only worth the effort if as many of them as `first` keeps score higher than
    /// that. Returns `false` without going on once the first documents make this unlikely.
    fn offer<S: PostingScorer>(
        &self,
        docs: &[DocId],
        first: &mut FirstHits<()>,
        needed: Option<f64>,
        scorer: &S,
        stats: &mut WandStats,
    ) -> Result<bool> {
        self.check_range(docs)?;
        let mut scorer = DocScorer::new(scorer);
        let mut rest = if first.floor <= 0.0
            && docs.len() > FIRST_DOCS.saturating_mul(2)
            && let Some((batch, later)) = self.split_batch(docs, FIRST_DOCS)
        {
            let enough = self.offer_batch(batch, first, 0.0, needed, &mut scorer, stats)?;
            let likely = (enough.saturating_mul(docs.len()))
                .checked_div(batch.len())
                .unwrap_or(0);
            // Documents are not in random order, so there may be twice as many.
            if needed.is_some() && likely.saturating_mul(2) < first.top_k {
                return Ok(false);
            }
            later
        } else {
            docs
        };
        while let Some((batch, later)) = self.split_batch(rest, usize::MAX) {
            self.offer_batch(batch, first, 0.0, needed, &mut scorer, stats)?;
            rest = later;
        }
        Ok(true)
    }

    /// Splits off the first documents, at most `limit`, whose scores and places fit into memory. Returns
    /// `None` without any documents.
    fn split_batch<'d>(
        &self,
        docs: &'d [DocId],
        limit: usize,
    ) -> Option<(&'d [DocId], &'d [DocId])> {
        let start = docs.first()?.as_usize();
        let window = self.window_bytes();
        let word = size_of::<u64>().saturating_add(size_of::<u32>());
        let words = (window / 4).checked_div(word).unwrap_or(0);
        let end = start.saturating_add(words.saturating_mul(64));
        let near = docs.partition_point(|doc_id| doc_id.as_usize() < end);
        docs.split_at_checked(near.min(self.most_rows()).min(limit).max(1))
    }

    /// Returns how many documents a batch has at most.
    fn most_rows(&self) -> usize {
        // Scores and the id, which takes as much as a score while hopeless documents are left out
        let row = size_of::<f64>().saturating_mul(self.by_postings.len().saturating_add(1));
        (self.window_bytes() / 2).checked_div(row).unwrap_or(0)
    }

    /// Returns how many of the documents score higher than `needed`. Scores of less than `guess` may turn out
    /// too low.
    fn offer_batch<S: PostingScorer>(
        &self,
        docs: &[DocId],
        first: &mut FirstHits<()>,
        guess: f64,
        needed: Option<f64>,
        scorer: &mut DocScorer<'_, S>,
        stats: &mut WandStats,
    ) -> Result<usize> {
        let batch = self.score_batch(docs, first.floor, guess, scorer, stats)?;
        let mut enough = 0_usize;
        for (doc_id, total) in batch.into_totals() {
            if total > 0.0 && (first.floor..=first.ceiling).contains(&total) {
                first.push(doc_id, total, ());
            }
            enough =
                enough.saturating_add(usize::from(needed.is_some_and(|needed| total > needed)));
        }
        Ok(enough)
    }

    /// Scores `docs` except for some of those that score less than `floor`. Scores of less than `guess` may
    /// turn out too low.
    fn score_batch<S: PostingScorer>(
        &self,
        docs: &[DocId],
        floor: f64,
        guess: f64,
        scorer: &mut DocScorer<'_, S>,
        stats: &mut WandStats,
    ) -> Result<Batch> {
        let count = u64::try_from(docs.len()).unwrap_or(u64::MAX);
        stats.docs_scored = stats.docs_scored.saturating_add(count);
        let mut batch = Batch::new(docs.to_vec(), self.by_postings.len());
        let mut remaining = self.by_postings.as_slice();
        // The rarest token first, so that few documents are left for those that take the most work
        while let Some((token, later)) = remaining.split_first() {
            if batch.docs.is_empty() {
                break;
            }
            let for_guess = self.needed_from(token, guess).unwrap_or(0.0);
            let for_floor = floor - batch.best_total - upper_bound(later);
            let min_score = for_guess.max(for_floor);
            for term in &token.group.terms {
                if term.term_upper_bound() + WAND_EPS >= min_score {
                    scorer.score_term(term, min_score, &mut batch, token.place, stats)?;
                }
            }
            if floor > 0.0 {
                batch.add_up(floor - upper_bound(later));
            }
            remaining = later;
        }
        Ok(batch)
    }
}

/// Ascending documents with their scores, which can be found by document id.
struct Batch {
    docs: Vec<DocId>,
    /// Best score of every token, one run of tokens in query order per document.
    scores: Vec<f64>,
    tokens: usize,
    /// Highest score of a document so far.
    best_total: f64,
    /// Word of the bit set over all documents that `bits` starts with.
    first_word: usize,
    bits: Vec<u64>,
    /// How many documents come before each word of `bits`.
    before: Vec<u32>,
}

impl Batch {
    fn new(docs: Vec<DocId>, tokens: usize) -> Self {
        let mut batch = Self {
            scores: vec![0.0; docs.len().saturating_mul(tokens)],
            docs,
            tokens,
            best_total: 0.0,
            first_word: 0,
            bits: Vec::new(),
            before: Vec::new(),
        };
        batch.number_docs();
        batch
    }

    fn number_docs(&mut self) {
        let word_of = |doc_id: Option<&DocId>| doc_id.map_or(0, |doc_id| doc_id.as_usize() >> 6);
        self.first_word = word_of(self.docs.first());
        let words = word_of(self.docs.last()).saturating_sub(self.first_word);
        self.bits.clear();
        self.bits.resize(words.saturating_add(1), 0);
        for doc_id in &self.docs {
            let word = (doc_id.as_usize() >> 6).saturating_sub(self.first_word);
            if let Some(word) = self.bits.get_mut(word) {
                *word |= 1 << (doc_id.as_u32() & 63);
            }
        }
        self.before.clear();
        self.before.reserve(self.bits.len());
        let mut count = 0_u32;
        for word in &self.bits {
            self.before.push(count);
            count = count.saturating_add(word.count_ones());
        }
    }

    #[inline]
    fn position(&self, doc_id: DocId) -> Option<usize> {
        let word_idx = (doc_id.as_usize() >> 6).checked_sub(self.first_word)?;
        let word = *self.bits.get(word_idx)?;
        let bit = 1_u64 << (doc_id.as_u32() & 63);
        if word & bit == 0 {
            return None;
        }
        let earlier = (word & bit.wrapping_sub(1)).count_ones();
        Some(to_index(self.before.get(word_idx)?.saturating_add(earlier)))
    }

    /// Finds the highest score so far, and forgets the documents below `min_total`.
    fn add_up(&mut self, min_total: f64) {
        self.best_total = 0.0;
        let mut hopeless = 0_usize;
        for scores in self.scores.chunks_exact(self.tokens) {
            let total = total(scores);
            self.best_total = self.best_total.max(total);
            hopeless = hopeless.saturating_add(usize::from(total + WAND_EPS < min_total));
        }
        // Numbering the documents again only pays off if that leaves out many of them.
        if hopeless < self.docs.len() / 4 {
            return;
        }
        // Both lists shrink in place, so that they never take more memory than at the start.
        let (tokens, mut rows) = (self.tokens, 0_usize);
        let mut kept = Vec::with_capacity(self.docs.len());
        kept.extend(
            (self.scores.chunks_exact(tokens)).map(|scores| total(scores) + WAND_EPS >= min_total),
        );
        self.docs.retain(|_| {
            let keep = kept.get(rows).copied().unwrap_or(false);
            rows = rows.saturating_add(1);
            keep
        });
        let mut kept = kept.into_iter().flat_map(|keep| repeat_n(keep, tokens));
        self.scores.retain(|_| kept.next().unwrap_or(false));
        self.number_docs();
    }

    fn into_totals(self) -> impl Iterator<Item = (DocId, f64)> {
        let mut scores = self.scores.into_iter();
        self.docs.into_iter().map(move |doc_id| {
            let of_doc = scores.by_ref().take(self.tokens);
            (doc_id, of_doc.fold(0.0, |total, score| total + score))
        })
    }
}

/// Summing in query order keeps scores identical to the other ways of retrieval.
fn total(scores: &[f64]) -> f64 {
    scores.iter().fold(0.0, |total, score| total + score)
}

struct DocScorer<'s, S> {
    scorer: &'s S,
    decoded: DecodedBlock,
}

impl<'s, S: PostingScorer> DocScorer<'s, S> {
    fn new(scorer: &'s S) -> Self {
        Self {
            scorer,
            decoded: DecodedBlock::default(),
        }
    }

    /// Raises the score at `place` of each document of `batch` to the one that `term` gives it. Blocks that
    /// cannot give any `min_score` stay compressed.
    fn score_term(
        &mut self,
        term: &TermCursor<'_>,
        min_score: f64,
        batch: &mut Batch,
        place: usize,
        stats: &mut WandStats,
    ) -> Result<()> {
        let mut passed = 0_usize;
        term.for_each_block(|block| {
            let last = block.header.last_doc_id;
            let rest = batch.docs.get(passed..).unwrap_or(&[]);
            let Some(&next) = rest.first() else {
                return Ok(false);
            };
            if next <= last {
                passed = passed.saturating_add(rest.partition_point(|&doc_id| doc_id <= last));
            }
            // Most terms of a wide group occur in one document only.
            let may_match = match block.header.doc_count {
                1 => batch.position(last).is_some(),
                _ => next <= last,
            };
            if may_match && term.block_upper_bound(block.header) + WAND_EPS >= min_score {
                self.score_block(term, &block, batch, place)?;
                stats.blocks_decoded = stats.blocks_decoded.saturating_add(1);
            } else {
                stats.blocks_skipped = stats.blocks_skipped.saturating_add(1);
            }
            Ok(true)
        })
    }

    fn score_block(
        &mut self,
        term: &TermCursor<'_>,
        block: &Block<'_>,
        batch: &mut Batch,
        place: usize,
    ) -> Result<()> {
        let missing = || SiltError::InvalidFormat("missing decoded posting".to_owned());
        let decoded = &mut self.decoded;
        let frequencies = decode_doc_ids(block.header, block.payload, block.prev_last, decoded)?;
        // Postings before this one are part of `tf_start`.
        let mut counted = 0_usize;
        let mut tf_start = 0_usize;
        for idx in 0..decoded.doc_ids.len() {
            let doc_id = *decoded.doc_ids.get(idx).ok_or_else(missing)?;
            let Some(position) = batch.position(doc_id) else {
                continue;
            };
            if decoded.field_masks.is_empty() {
                decode_frequencies(block.header, block.payload, frequencies, decoded)?;
            }
            let before = decoded.field_masks.get(counted..idx);
            for mask in before.ok_or_else(missing)? {
                tf_start = tf_start.saturating_add(to_index(mask.count_ones()));
            }
            counted = idx;
            let mask = *decoded.field_masks.get(idx).ok_or_else(missing)?;
            let tf_end = tf_start.saturating_add(to_index(mask.count_ones()));
            let tfs = decoded.field_tfs.get(tf_start..tf_end);
            let score = self.scorer.score_posting_masked(
                doc_id,
                mask,
                tfs.ok_or_else(missing)?,
                term.idf,
                term.allowed_field_mask,
            )?;
            let slot = position.saturating_mul(batch.tokens).saturating_add(place);
            if score > 0.0
                && let Some(best) = batch.scores.get_mut(slot)
            {
                *best = best.max(score * term.decay);
            }
        }
        Ok(())
    }
}

/// A block of a posting list that is still compressed.
struct Block<'a> {
    header: BlockHeader,
    payload: &'a [u8],
    prev_last: Option<DocId>,
}

impl<'a> TermCursor<'a> {
    /// Returns about how many times windows decode a block of this term that an earlier one decoded, if the
    /// term belongs to a wide group.
    fn times_decoded_again(&self, doc_count: u32) -> u64 {
        let Some(header) = self.cur_header else {
            return 0;
        };
        let last = match self.block_count {
            1 => header.last_doc_id.as_u32(),
            _ => doc_count,
        };
        let ends = windows::ends_before(last).saturating_sub(windows::ends_before(self.doc_id()));
        // A block is not decoded for a window without any of its documents.
        u64::from(ends).min(self.remaining_postings().saturating_sub(1))
    }

    /// Passes the blocks of the whole posting list to `visit` until that returns `false`. The cursor stays
    /// where it is.
    fn for_each_block(&self, mut visit: impl FnMut(Block<'a>) -> Result<bool>) -> Result<()> {
        let truncated = || SiltError::InvalidFormat("truncated posting block".to_owned());
        let mut offset = 0_usize;
        let mut prev_last = None;
        for _ in 0..self.block_count {
            let bytes = self.posting_bytes.get(offset..).ok_or_else(truncated)?;
            let header = BlockHeader::decode(bytes)?;
            let start = offset.saturating_add(BLOCK_HEADER_SIZE);
            offset = Self::offset_after(offset, header)?;
            let payload = self.posting_bytes.get(start..offset);
            let block = Block {
                header,
                payload: payload.ok_or_else(truncated)?,
                prev_last,
            };
            if !visit(block)? {
                break;
            }
            prev_last = Some(header.last_doc_id);
        }
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use std::collections::BTreeMap;

    use roaring::RoaringBitmap;

    use super::super::testing::{TestTerm, TfScorer, cursors, scan};
    use super::super::{
        AllowAllFilter, BitmapAndPredicateFilter, BitmapFilter, retrieve_first, visit_scored_docs,
    };
    use super::*;
    use crate::query::MatchKind;

    const DOC_COUNT: u32 = 200_000;

    /// Pseudo-random numbers below a bound.
    fn random_numbers() -> impl FnMut(u32) -> u32 {
        let mut seed = 0x9E37_79B9_7F4A_7C15_u64;
        move |bound| {
            seed ^= seed << 13;
            seed ^= seed >> 7;
            seed ^= seed << 17;
            u32::try_from(seed.checked_rem(u64::from(bound)).unwrap()).unwrap()
        }
    }

    /// A token with many terms that reach into most windows, as a single kanji has them.
    fn broad(terms: usize, next: &mut impl FnMut(u32) -> u32) -> Vec<TestTerm> {
        let kinds = [MatchKind::Prefix, MatchKind::Infix];
        (0..terms)
            .zip(kinds.iter().cycle())
            .map(|(idx, kind)| {
                let docs = if idx.is_multiple_of(9) {
                    700
                } else {
                    next(90).max(1)
                };
                let frequencies = (0..docs).map(|_| (next(DOC_COUNT), next(5).max(1)));
                TestTerm::new(*kind, 1.0, frequencies.collect())
            })
            .collect()
    }

    fn rare(docs: u32, tf: u32, next: &mut impl FnMut(u32) -> u32) -> Vec<TestTerm> {
        let frequencies = (0..docs).map(|_| (next(DOC_COUNT), tf.saturating_add(next(3))));
        vec![TestTerm::new(MatchKind::Exact, 1.0, frequencies.collect())]
    }

    /// Returns the `wanted` documents of `totals` in `doc_id` order.
    fn first_of(totals: &BTreeMap<u32, f64>, wanted: FirstByScore) -> Vec<(u32, f64)> {
        let mut hits: Vec<(u32, f64)> = totals.iter().map(|(&doc, &score)| (doc, score)).collect();
        hits.sort_by(|a, b| match wanted.order {
            SortOrder::Desc => b.1.total_cmp(&a.1),
            SortOrder::Asc => a.1.total_cmp(&b.1),
        });
        let last = hits.iter().take(wanted.top_k).next_back().map(|hit| hit.1);
        let is_wanted = |&(rank, hit): &(usize, (u32, f64))| {
            rank < wanted.top_k || (wanted.keep_ties && Some(hit.1) == last)
        };
        let hits = hits.into_iter().enumerate().filter(is_wanted);
        let mut hits: Vec<_> = hits.map(|(_, hit)| hit).collect();
        hits.sort_by_key(|&(doc_id, _)| doc_id);
        hits
    }

    fn retrieve(
        groups: &[Vec<TestTerm>],
        wanted: FirstByScore,
        allowed: Option<&RoaringBitmap>,
    ) -> (Vec<(u32, f64)>, WandStats) {
        let allowed_bitmap = allowed;
        retrieve_with(groups, wanted, &BitmapFilter { allowed_bitmap })
    }

    fn retrieve_with(
        groups: &[Vec<TestTerm>],
        wanted: FirstByScore,
        filter: &impl DocFilter,
    ) -> (Vec<(u32, f64)>, WandStats) {
        let ctx = RetrievalContext {
            scorer: &TfScorer(DOC_COUNT),
            filter,
        };
        let mut stats = WandStats::default();
        let mut hits = Vec::new();
        retrieve_first(cursors(groups), wanted, &ctx, false, &mut stats, |hit| {
            hits.push((hit.doc_id.as_u32(), hit.score));
            Ok(())
        })
        .unwrap();
        hits.sort_by_key(|&(doc_id, _)| doc_id);
        (hits, stats)
    }

    /// A query, and what happens to it if every document is allowed.
    struct Scenario {
        name: &'static str,
        groups: Vec<Vec<TestTerm>>,
        /// Tokens whose documents are scored.
        scored: &'static [usize],
        /// Whether no other document can be kept.
        conclusive: bool,
    }

    fn scenarios() -> [Scenario; 4] {
        let mut next = random_numbers();
        let next = &mut next;
        [
            Scenario {
                name: "one round",
                groups: vec![broad(900, next), rare(1_500, 9, next)],
                scored: &[1],
                conclusive: true,
            },
            Scenario {
                name: "one round with several batches",
                groups: vec![rare(12_000, 9, next), broad(2_500, next)],
                scored: &[0],
                conclusive: true,
            },
            Scenario {
                name: "two rounds",
                groups: vec![rare(500, 4, next), broad(900, next), rare(900, 4, next)],
                scored: &[0, 2],
                conclusive: true,
            },
            Scenario {
                name: "rarest token is too weak",
                groups: vec![rare(500, 1, next), broad(900, next), broad(900, next)],
                scored: &[0],
                conclusive: false,
            },
        ]
    }

    /// Whether the rarest token rules out all other documents, needs help from the next one, or fails to,
    /// no document may be missed or scored differently.
    #[test]
    fn hits_are_the_same_as_in_a_scan_of_all_postings() {
        let everything: RoaringBitmap = (0..DOC_COUNT).collect();
        let few: RoaringBitmap = (0..DOC_COUNT).step_by(97).collect();
        let many: RoaringBitmap = (0..DOC_COUNT).filter(|doc| doc % 7 < 3).collect();

        for Scenario { name, groups, .. } in &scenarios() {
            for allowed in [None, Some(&few), Some(&many)] {
                let totals = scan(groups, allowed.unwrap_or(&everything));
                for (order, top_k, keep_ties) in [
                    (SortOrder::Desc, 1, false),
                    (SortOrder::Desc, 20, false),
                    (SortOrder::Desc, 20, true),
                    (SortOrder::Desc, 3_000, false),
                    (SortOrder::Asc, 20, false),
                ] {
                    let wanted = FirstByScore {
                        order,
                        top_k,
                        keep_ties,
                    };
                    let label = format!(
                        "{name}, {:?} allowed, {wanted:?}",
                        allowed.map(RoaringBitmap::len)
                    );
                    let (hits, _) = retrieve(groups, wanted, allowed);
                    assert_eq!(hits, first_of(&totals, wanted), "{label}");
                }
            }
        }
    }

    #[test]
    fn documents_without_the_rarest_token_are_not_scored_if_they_cannot_be_kept() {
        let everything: RoaringBitmap = (0..DOC_COUNT).collect();
        let few: RoaringBitmap = (0..DOC_COUNT).step_by(997).collect();
        let wanted = FirstByScore {
            order: SortOrder::Desc,
            top_k: 20,
            keep_ties: false,
        };
        for scenario in scenarios() {
            let ctx = RetrievalContext {
                scorer: &TfScorer(DOC_COUNT),
                filter: &BitmapFilter {
                    allowed_bitmap: None,
                },
            };
            let cursors = cursors(&scenario.groups);
            let mut stats = WandStats::default();
            let mut first = FirstHits::new(wanted);
            let conclusive = Tokens::new(&cursors, DOC_COUNT)
                .offer_rarest(&mut first, &ctx, &mut stats)
                .unwrap();
            assert_eq!(conclusive, scenario.conclusive, "{}", scenario.name);
            let with_token = |&idx: &usize| scan(&scenario.groups[idx..=idx], &everything);
            let docs: BTreeMap<u32, f64> = scenario.scored.iter().flat_map(with_token).collect();
            let docs = u64::try_from(docs.len()).unwrap();
            assert_eq!(stats.docs_scored, docs, "{}", scenario.name);

            let (_, stats) = retrieve(&scenario.groups, wanted, Some(&few));
            assert_eq!(stats.docs_scored, few.len(), "{}", scenario.name);
        }
    }

    /// Windows are better if they do not decode much again, because the terms are few or in one place.
    #[test]
    fn windows_are_used_for_terms_that_do_not_reach_into_many_of_them() {
        let mut next = random_numbers();
        let clustered = (0..900).map(|idx| {
            let docs = (0..40).map(|_| (idx * 200 + next(200), 1 + next(4)));
            TestTerm::new(MatchKind::Prefix, 1.0, docs.collect())
        });
        let groups = [clustered.collect(), rare(1_500, 9, &mut next)];
        let cursors = cursors(&groups);
        assert!(!Tokens::new(&cursors, DOC_COUNT).beat_windows(1_500, 0.0));
    }

    #[test]
    fn corrupt_posting_lists_are_reported() {
        let mut next = random_numbers();
        let mut with_rare = [broad(900, &mut next), rare(1_500, 9, &mut next)];
        let wanted = FirstByScore {
            order: SortOrder::Desc,
            top_k: 20,
            keep_ties: false,
        };
        let mut only_broad = [graded(2, 5_000, &mut next), graded(1, 5_000, &mut next)];
        for (groups, is_rare) in [(&mut with_rare, true), (&mut only_broad, false)] {
            for group in 0..2 {
                let intact = groups[group][0].bytes.clone();
                let last = intact.len() - 1;
                groups[group][0].bytes.truncate(last);
                let ctx = RetrievalContext {
                    scorer: &TfScorer(DOC_COUNT),
                    filter: &BitmapFilter {
                        allowed_bitmap: None,
                    },
                };
                let cursors = cursors(groups);
                let tokens = Tokens::new(&cursors, DOC_COUNT);
                let mut stats = WandStats::default();
                let mut first = FirstHits::new(wanted);
                let result = if is_rare {
                    tokens.offer_rarest(&mut first, &ctx, &mut stats)
                } else {
                    tokens.offer_strongest(wanted, &mut first, &ctx, &mut stats)
                };
                assert!(result.is_err(), "group {group}, rare: {is_rare}");
                groups[group][0].bytes = intact;
            }
        }
    }

    #[test]
    fn document_ids_beyond_the_index_are_reported() {
        let mut next = random_numbers();
        let stray = (0..40)
            .map(|_| (next(DOC_COUNT), 1))
            .chain([(u32::MAX - 1, 9)]);
        let stray = TestTerm::new(MatchKind::Exact, 1.0, stray.collect());
        let groups = [broad(900, &mut next), vec![stray]];
        let everything: RoaringBitmap = (0..DOC_COUNT).step_by(997).chain([DOC_COUNT]).collect();
        for allowed_bitmap in [None, Some(&everything)] {
            let ctx = RetrievalContext {
                scorer: &TfScorer(DOC_COUNT),
                filter: &BitmapFilter { allowed_bitmap },
            };
            let mut first = FirstHits::new(FirstByScore {
                order: SortOrder::Desc,
                top_k: 20,
                keep_ties: false,
            });
            let (cursors, mut stats) = (cursors(&groups), WandStats::default());
            let result = match allowed_bitmap {
                Some(_) => offer_allowed(&cursors, &mut first, &ctx, &mut stats),
                None => Tokens::new(&cursors, DOC_COUNT).offer_rarest(&mut first, &ctx, &mut stats),
            };
            assert!(result.is_err());
        }
    }

    /// The search has only reserved memory for windows.
    #[test]
    fn batches_need_no_more_memory_than_windows() {
        let mut next = random_numbers();
        let groups = [broad(40, &mut next), rare(50, 9, &mut next)];
        let cursors = cursors(&groups);
        for doc_count in [DOC_COUNT, 10_000_000, u32::MAX] {
            let tokens = Tokens::new(&cursors, doc_count);
            let window = tokens.window_bytes();
            assert!(!tokens.fit_into_memory(u64::from(doc_count)));
            for docs in [60_000, 300] {
                assert!(tokens.fit_into_memory(docs));
                let step = doc_count.checked_div(u32::try_from(docs).unwrap()).unwrap();
                let docs: Vec<DocId> = (0..doc_count).step_by(to_index(step)).map(DocId).collect();
                let (mut rest, mut seen) = (docs.as_slice(), Vec::new());
                while let Some((batch, later)) = tokens.split_batch(rest, usize::MAX) {
                    let taken = Batch::new(batch.to_vec(), groups.len());
                    let bytes = size_of_val(taken.docs.as_slice())
                        + size_of_val(taken.scores.as_slice())
                        + taken.bits.capacity() * size_of::<u64>()
                        + taken.before.capacity() * size_of::<u32>();
                    assert!(bytes <= window * 3 / 4, "{doc_count}: {bytes} of {window}");
                    seen.extend_from_slice(batch);
                    rest = later;
                }
                assert_eq!(seen, docs);
            }
        }
    }

    #[test]
    fn too_few_good_documents_are_noticed_early() {
        let mut next = random_numbers();
        let groups = [broad(900, &mut next), rare(12_000, 1, &mut next)];
        for (top_k, gives_up) in [(20, false), (10_000, true)] {
            let wanted = FirstByScore {
                order: SortOrder::Desc,
                top_k,
                keep_ties: false,
            };
            let ctx = RetrievalContext {
                scorer: &TfScorer(DOC_COUNT),
                filter: &BitmapFilter {
                    allowed_bitmap: None,
                },
            };
            let (cursors, mut stats) = (cursors(&groups), WandStats::default());
            let mut first = FirstHits::new(wanted);
            let conclusive = Tokens::new(&cursors, DOC_COUNT)
                .offer_rarest(&mut first, &ctx, &mut stats)
                .unwrap();
            assert_eq!(conclusive, !gives_up, "{top_k}");
            let first_docs = u64::try_from(FIRST_DOCS).unwrap();
            assert_eq!(stats.docs_scored == first_docs, gives_up, "{top_k}");

            let everything: RoaringBitmap = (0..DOC_COUNT).collect();
            let (hits, _) = retrieve(&groups, wanted, None);
            assert_eq!(hits, first_of(&scan(&groups, &everything), wanted));
        }
    }

    /// Few documents of all of them are left if a sort has selected them. No matter how they are scored,
    /// each has to get the score that it has in a scan.
    #[test]
    fn preselected_documents_are_scored_like_in_a_scan_of_all_postings() {
        for (step, single_pass) in [(97, true), (3, false)] {
            let matched: RoaringBitmap = (5..DOC_COUNT).step_by(step).collect();
            for Scenario { name, groups, .. } in &scenarios() {
                let scorer = &TfScorer(DOC_COUNT);
                let (mut hits, mut stats) = (Vec::new(), WandStats::default());
                let used = visit_matched(
                    &cursors(groups),
                    &matched,
                    scorer,
                    &mut stats,
                    |doc_id, score| {
                        hits.push((doc_id.as_u32(), score));
                        Ok(())
                    },
                );
                assert_eq!(used.unwrap(), single_pass, "{name}: every {step}");
                let expected: Vec<(u32, f64)> = scan(groups, &matched).into_iter().collect();
                if single_pass {
                    assert_eq!(hits, expected, "{name}: every {step}");
                    assert_eq!(stats.docs_scored, matched.len());
                }

                let mut hits = Vec::new();
                visit_scored_docs(
                    cursors(groups),
                    &matched,
                    scorer,
                    false,
                    &mut stats,
                    |hit| {
                        hits.push((hit.doc_id.as_u32(), hit.score));
                        Ok(())
                    },
                )
                .unwrap();
                assert_eq!(hits, expected, "{name}: every {step}");
            }
        }
    }

    /// A token with a few frequent terms, which decide about the first documents, and many weak ones, as a
    /// single kanji has them that is a word of its own and part of many others.
    fn graded(strong: usize, docs: u32, next: &mut impl FnMut(u32) -> u32) -> Vec<TestTerm> {
        let mut terms: Vec<TestTerm> = (0..strong)
            .map(|_| {
                let frequencies = (0..docs).map(|_| (next(DOC_COUNT), next(5).max(1)));
                TestTerm::new(MatchKind::Exact, 1.0, frequencies.collect())
            })
            .collect();
        terms.extend((0..1_200).map(|idx| {
            let docs = if idx % 9 == 0 { 700 } else { next(90).max(1) };
            let frequencies = (0..docs).map(|_| (next(DOC_COUNT), next(5).max(1)));
            TestTerm::new(MatchKind::Infix, 0.3, frequencies.collect())
        }));
        terms
    }

    /// A token with terms of 25 strengths, each of which gives all of its documents the same score.
    fn stepped(next: &mut impl FnMut(u32) -> u32) -> Vec<TestTerm> {
        (0..600)
            .zip((1..=25).cycle())
            .map(|(_, frequency)| {
                let frequencies = (0..200).map(|_| (next(DOC_COUNT), frequency));
                TestTerm::new(MatchKind::Prefix, 1.0, frequencies.collect())
            })
            .collect()
    }

    /// A broad token with a term that is much stronger than what most documents have to offer.
    fn peaked(next: &mut impl FnMut(u32) -> u32) -> Vec<TestTerm> {
        let mut terms = broad(300, next);
        terms.extend(rare(40, 30, next));
        terms
    }

    /// Queries of broad tokens only, and whether a single pass over the documents with the strongest terms is
    /// the least work for them.
    fn broad_queries() -> [(&'static str, Vec<Vec<TestTerm>>, bool); 5] {
        let mut next = random_numbers();
        let next = &mut next;
        [
            (
                "both tokens are strong in many documents",
                vec![graded(3, 6_000, next), graded(2, 5_000, next)],
                true,
            ),
            (
                "both tokens are strong in few documents",
                vec![graded(1, 4_000, next), graded(1, 6_000, next)],
                false,
            ),
            (
                "three tokens",
                vec![
                    graded(2, 6_000, next),
                    graded(3, 5_000, next),
                    graded(2, 4_000, next),
                ],
                false,
            ),
            (
                "terms of every strength",
                vec![stepped(next), stepped(next)],
                true,
            ),
            (
                "the strongest documents of the tokens are different ones",
                (0..4).map(|_| peaked(next)).collect(),
                false,
            ),
        ]
    }

    /// Whether the first guess is right, a lower one is, or none, no document may be missed or scored
    /// differently.
    #[test]
    fn strongest_documents_are_the_same_as_in_a_scan_of_all_postings() {
        let everything: RoaringBitmap = (0..DOC_COUNT).collect();
        let many: RoaringBitmap = (0..DOC_COUNT).filter(|doc| doc % 7 < 3).collect();
        let odd: RoaringBitmap = (1..DOC_COUNT).step_by(2).collect();
        let by_predicate = BitmapAndPredicateFilter {
            allowed_bitmap: None,
            predicate: |doc_id: DocId| Ok(doc_id.as_u32() % 2 == 1),
        };
        for (name, groups, _) in &broad_queries() {
            let of_all = scan(groups, &everything);
            let of_many = scan(groups, &many);
            let of_odd = scan(groups, &odd);
            for (top_k, keep_ties) in [(1, false), (20, false), (20, true), (3_000, false)] {
                let wanted = FirstByScore {
                    order: SortOrder::Desc,
                    top_k,
                    keep_ties,
                };
                let (hits, _) = retrieve(groups, wanted, None);
                assert_eq!(hits, first_of(&of_all, wanted), "{name}, {wanted:?}");
                let (hits, _) = retrieve(groups, wanted, Some(&many));
                assert_eq!(hits, first_of(&of_many, wanted), "{name}, {wanted:?}: many");
                let (hits, _) = retrieve_with(groups, wanted, &by_predicate);
                assert_eq!(hits, first_of(&of_odd, wanted), "{name}, {wanted:?}: odd");
            }
        }
    }

    #[test]
    fn few_documents_are_scored_if_the_strongest_ones_are_enough() {
        let everything: RoaringBitmap = (0..DOC_COUNT).collect();
        let wanted = FirstByScore {
            order: SortOrder::Desc,
            top_k: 20,
            keep_ties: false,
        };
        let ctx = RetrievalContext {
            scorer: &TfScorer(DOC_COUNT),
            filter: &BitmapFilter {
                allowed_bitmap: None,
            },
        };
        for (name, groups, enough) in &broad_queries() {
            let (cursors, mut stats) = (cursors(groups), WandStats::default());
            let mut first = FirstHits::new(wanted);
            let conclusive = Tokens::new(&cursors, DOC_COUNT)
                .offer_strongest(wanted, &mut first, &ctx, &mut stats)
                .unwrap();
            assert_eq!(conclusive, *enough, "{name}");
            let totals = scan(groups, &everything);
            let matched = u64::try_from(totals.len()).unwrap();
            assert!(stats.docs_scored < matched / 4, "{name}: {stats:?}");

            // What is left of a search that gives up must not rule out any of the first documents.
            let last = first_of(&totals, wanted)
                .into_iter()
                .map(|(_, score)| score);
            let last = last.fold(f64::INFINITY, f64::min);
            assert!(first.lowest_kept() <= last, "{name}");
            let kept = first.filling.len() + first.heap.len();
            assert_eq!(kept, if conclusive { wanted.top_k } else { 0 }, "{name}");
        }
    }

    /// The search relies on this for every guess, although a mistake would often stay unnoticed because it
    /// looks at more documents than it needs.
    #[test]
    fn no_document_that_reaches_a_guess_is_missed_or_scored_too_low() {
        let everything: RoaringBitmap = (0..DOC_COUNT).collect();
        let scorer = TfScorer(DOC_COUNT);
        let all = FirstByScore {
            order: SortOrder::Desc,
            top_k: to_index(DOC_COUNT),
            keep_ties: false,
        };
        let mut compared = 0;
        for (name, groups, _) in &broad_queries() {
            let totals = scan(groups, &everything);
            let cursors = cursors(groups);
            let tokens = Tokens::new(&cursors, DOC_COUNT);
            for percent in (52_u32..100).step_by(4) {
                let guess = upper_bound(&tokens.by_postings) * f64::from(percent) / 100.0;
                let needed = tokens.needed(guess);
                if needed.is_empty() {
                    continue;
                }
                let (docs, _) = tokens.docs_with(&needed, &AllowAllFilter).unwrap();
                let (mut first, mut stats) = (FirstHits::new(all), WandStats::default());
                let offered =
                    tokens.offer_set(&docs, u64::MAX, guess, &mut first, &scorer, &mut stats);
                offered.unwrap();
                let hits = first.into_hits(|()| Vec::new());
                let hits = hits.map(|hit| (hit.doc_id.as_u32(), hit.score));
                let hits: BTreeMap<u32, f64> = hits.filter(|&(_, score)| score >= guess).collect();
                let reaching = totals.iter().filter(|&(_, &score)| score >= guess);
                let reaching: BTreeMap<u32, f64> =
                    reaching.map(|(&doc, &score)| (doc, score)).collect();
                assert_eq!(hits, reaching, "{name}, {percent}%");
                compared += reaching.len();
            }
        }
        assert!(compared > 10_000, "{compared}");
    }

    /// If there are many candidates, the first of them only tell how much a document has to score. In this
    /// index, better ones come later.
    #[test]
    fn documents_after_the_first_candidates_are_found() {
        const MANY_DOCS: u32 = 2_000_000;

        let mut next = random_numbers();
        let mut group = |peak: u32| {
            let frequencies = (0..MANY_DOCS).step_by(20).map(|doc_id| {
                let is_peak = (doc_id / 20) % 128 == peak;
                let usual = if doc_id < MANY_DOCS / 2 { 97 } else { 99 };
                (doc_id, if is_peak { 100 } else { usual })
            });
            let mut terms = vec![TestTerm::new(MatchKind::Exact, 1.0, frequencies.collect())];
            terms.extend((0..1_200).map(|_| {
                let frequencies = (0..60).map(|_| (next(MANY_DOCS), 1));
                TestTerm::new(MatchKind::Infix, 0.3, frequencies.collect())
            }));
            terms
        };
        let groups = [group(7), group(77)];
        let wanted = FirstByScore {
            order: SortOrder::Desc,
            top_k: 20,
            keep_ties: false,
        };
        let ctx = RetrievalContext {
            scorer: &TfScorer(MANY_DOCS),
            filter: &AllowAllFilter,
        };
        let (mut hits, mut stats) = (Vec::new(), WandStats::default());
        retrieve_first(cursors(&groups), wanted, &ctx, false, &mut stats, |hit| {
            hits.push((hit.doc_id.as_u32(), hit.score));
            Ok(())
        })
        .unwrap();
        hits.sort_by_key(|&(doc_id, _)| doc_id);
        let everything: RoaringBitmap = (0..MANY_DOCS).collect();
        assert_eq!(hits, first_of(&scan(&groups, &everything), wanted));
    }
}
