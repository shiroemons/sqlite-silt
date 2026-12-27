#![forbid(unsafe_code)]
//! Block-Max WAND Top-K retrieval over 128-doc compressed posting blocks.
//!
//! Skips entire 128-doc blocks whose `max_block_score` upper bound cannot beat the current K-th
//! threshold while preserving 100% exact Top-K hits and tie-breaking (`score DESC, DocId ASC`).

mod selected;
#[cfg(test)]
mod testing;
mod windows;

use std::borrow::Cow;
use std::cmp::Ordering;
use std::collections::BinaryHeap;

use roaring::RoaringBitmap;

use crate::error::{Result, SiltError};
use crate::format::TermTableEntry;
use crate::postings::{
    BLOCK_DOCS, BLOCK_HEADER_SIZE, BlockHeader, DecodedBlock, decode_block, first_doc_id,
};
use crate::query::{MatchKind, SortOrder, TermExplain};
use crate::types::{DocId, to_index};

/// Sentinel value representing an exhausted posting cursor.
const EXHAUSTED_DOC: u32 = u32::MAX;

/// Floating-point safety margin so WAND never prunes a tie-breaking candidate.
const WAND_EPS: f64 = 1e-7;

/// Diagnostic counters proving Block-Max WAND block-skipping behavior.
#[derive(Debug, Default, Clone, Copy, PartialEq, Eq)]
pub struct WandStats {
    /// Number of 128-doc blocks skipped without decoding their compressed payloads.
    pub blocks_skipped: u64,
    /// Number of 128-doc blocks decoded.
    pub blocks_decoded: u64,
    /// Number of candidate documents scored.
    pub docs_scored: u64,
    /// Number of documents whose stored text was read to find a phrase.
    pub phrase_docs_read: u64,
    /// Number of times the documents of a query token were looked up before scoring.
    pub tokens_looked_up: u64,
}

/// Callback trait computing exact BM25F score for a single `(doc_id, field_mask, field_tfs)` posting.
pub trait PostingScorer {
    /// Returns exact BM25F score for `doc_id` given `field_mask`, `field_tfs`, and `idf`.
    ///
    /// # Errors
    /// Returns [`SiltError::InvalidFormat`] on out-of-bounds field length reads.
    fn score_posting(
        &self,
        doc_id: DocId,
        field_mask: u16,
        field_tfs: &[u32],
        idf: f64,
    ) -> Result<f64>;

    /// Returns exact BM25F score restricted to text fields set in `allowed_field_mask`.
    ///
    /// # Errors
    /// Returns [`SiltError::InvalidFormat`] on out-of-bounds field length reads.
    fn score_posting_masked(
        &self,
        doc_id: DocId,
        field_mask: u16,
        field_tfs: &[u32],
        idf: f64,
        allowed_field_mask: u16,
    ) -> Result<f64> {
        if (field_mask & allowed_field_mask) == 0 {
            return Ok(0.0);
        }
        self.score_posting(doc_id, field_mask, field_tfs, idf)
    }

    /// Returns the number of documents in the index, or `u32::MAX` when it is unknown. Without it,
    /// retrieval cannot tell how dense the postings are and visits one document at a time.
    #[must_use]
    fn doc_count(&self) -> u32 {
        u32::MAX
    }
}

/// Callback predicate determining whether a candidate [`DocId`] passes query filters.
pub trait DocFilter {
    /// Returns `true` if `doc_id` is allowed.
    ///
    /// # Errors
    /// Returns [`SiltError::InvalidFormat`] if reading a Fast Field fails.
    fn allows(&self, doc_id: DocId) -> Result<bool>;

    /// Optionally returns the smallest allowed `doc_id >= target` (for fast bitmap skipping).
    #[must_use]
    fn next_allowed(&self, target: u32) -> Option<u32> {
        Some(target)
    }

    /// Returns `true` when `next_allowed(doc_id) == Some(doc_id)` already guarantees `allows(doc_id)`.
    #[must_use]
    fn next_allowed_is_exact(&self) -> bool {
        false
    }

    /// Returns an upper bound on the number of allowed documents.
    #[must_use]
    fn max_allowed(&self) -> u64 {
        u64::MAX
    }

    /// Sets bit `i` of `words` when document `base + i` may be allowed and clears it otherwise.
    /// Callers still ask [`Self::allows`] unless [`Self::next_allowed_is_exact`] holds.
    fn fill_window(&self, _base: u32, words: &mut [u64]) {
        words.fill(u64::MAX);
    }

    /// Returns the allowed documents if that is all there is to know about them.
    #[must_use]
    fn allowed_docs(&self) -> Option<&RoaringBitmap> {
        None
    }
}

fn fill_window_from_bitmap(bitmap: Option<&RoaringBitmap>, base: u32, words: &mut [u64]) {
    let Some(bitmap) = bitmap else {
        words.fill(u64::MAX);
        return;
    };
    words.fill(0);
    let bits = u64::try_from(words.len())
        .unwrap_or(u64::MAX)
        .saturating_mul(64);
    let last = u64::from(base).saturating_add(bits).saturating_sub(1);
    let docs = bitmap.range(base..=u32::try_from(last).unwrap_or(u32::MAX));
    // `for_each` reads whole containers, while a `for` loop looks for the next one after every document.
    docs.for_each(|doc_id| {
        let slot = doc_id.saturating_sub(base);
        if let Some(word) = words.get_mut(to_index(slot >> 6)) {
            *word |= 1_u64 << (slot & 63);
        }
    });
}

/// Filter backed solely by an optional [`RoaringBitmap`], avoiding redundant checks after `next_allowed`.
#[derive(Debug, Clone, Copy)]
pub struct BitmapFilter<'a> {
    /// Optional Roaring bitmap of allowed document IDs.
    pub allowed_bitmap: Option<&'a RoaringBitmap>,
}

impl DocFilter for BitmapFilter<'_> {
    fn allows(&self, doc_id: DocId) -> Result<bool> {
        Ok(self
            .allowed_bitmap
            .is_none_or(|bm| bm.contains(doc_id.as_u32())))
    }

    fn next_allowed(&self, target: u32) -> Option<u32> {
        self.allowed_bitmap.map_or(Some(target), |bm| {
            if bm.contains(target) {
                Some(target)
            } else {
                bm.range(target..).next()
            }
        })
    }

    fn next_allowed_is_exact(&self) -> bool {
        true
    }

    fn max_allowed(&self) -> u64 {
        self.allowed_bitmap.map_or(u64::MAX, RoaringBitmap::len)
    }

    fn fill_window(&self, base: u32, words: &mut [u64]) {
        fill_window_from_bitmap(self.allowed_bitmap, base, words);
    }

    fn allowed_docs(&self) -> Option<&RoaringBitmap> {
        self.allowed_bitmap
    }
}

/// Filter allowing every document.
#[derive(Debug, Default, Clone, Copy)]
pub struct AllowAllFilter;

impl DocFilter for AllowAllFilter {
    fn allows(&self, _doc_id: DocId) -> Result<bool> {
        Ok(true)
    }
}

/// Filter backed by an optional [`RoaringBitmap`] plus optional numeric predicate closure.
pub struct BitmapAndPredicateFilter<'a, F> {
    /// Optional Roaring bitmap of candidate docs passing facet filters.
    pub allowed_bitmap: Option<&'a RoaringBitmap>,
    /// Additional predicate (e.g. Fast Field numeric range checks).
    pub predicate: F,
}

impl<F> std::fmt::Debug for BitmapAndPredicateFilter<'_, F> {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("BitmapAndPredicateFilter")
            .field("has_bitmap", &self.allowed_bitmap.is_some())
            .finish_non_exhaustive()
    }
}

impl<F> DocFilter for BitmapAndPredicateFilter<'_, F>
where
    F: Fn(DocId) -> Result<bool>,
{
    fn allows(&self, doc_id: DocId) -> Result<bool> {
        if let Some(bm) = self.allowed_bitmap
            && !bm.contains(doc_id.as_u32())
        {
            return Ok(false);
        }
        (self.predicate)(doc_id)
    }

    fn next_allowed(&self, target: u32) -> Option<u32> {
        self.allowed_bitmap.map_or(Some(target), |bm| {
            if bm.contains(target) {
                Some(target)
            } else {
                bm.range(target..).next()
            }
        })
    }

    fn max_allowed(&self) -> u64 {
        self.allowed_bitmap.map_or(u64::MAX, RoaringBitmap::len)
    }

    fn fill_window(&self, base: u32, words: &mut [u64]) {
        fill_window_from_bitmap(self.allowed_bitmap, base, words);
    }
}

/// Single-term compressed posting list cursor supporting shallow block skipping and lazy decoding.
#[derive(Debug)]
pub struct TermCursor<'a> {
    /// Present only when the query reports matched terms.
    matched_term: Cow<'a, str>,
    match_kind: MatchKind,
    decay: f64,
    idf: f64,
    /// Turns the maximum scores stored in the index into bounds for the scores of this cursor.
    bound_weight: f64,
    term_upper_bound: f64,
    posting_bytes: &'a [u8],
    block_count: u32,
    cur_block_idx: u32,
    cur_block_offset: usize,
    cur_header: Option<BlockHeader>,
    prev_block_last: Option<DocId>,
    decoded: DecodedBlock,
    block_decoded: bool,
    pos_in_block: usize,
    tf_cursor: usize,
    cur_doc_id: u32,
    allowed_field_mask: u16,
}

/// Inverse document frequency of a term that occurs in `df` of `doc_count` documents.
fn idf(df: u32, doc_count: u32) -> f64 {
    if df == 0 {
        return 0.0;
    }
    let (df, doc_count) = (f64::from(df), f64::from(doc_count));
    ((doc_count - df + 0.5) / (df + 0.5)).ln_1p()
}

/// How much the rarity of a term adds to its scores.
#[derive(Debug, Clone, Copy, PartialEq)]
pub(crate) struct Rarity {
    idf: f64,
    /// Share of the term's own [`idf`], which the maximum scores in the index are based on.
    share: f64,
}

impl Rarity {
    /// Rates a term in `df` of `doc_count` documents as if it occurred in at least `min_df`.
    pub(crate) fn new(df: u32, min_df: u32, doc_count: u32) -> Self {
        let own = idf(df, doc_count);
        if df >= min_df || own <= 0.0 {
            return Self {
                idf: own,
                share: 1.0,
            };
        }
        let idf = idf(min_df, doc_count);
        Self {
            idf,
            share: idf / own,
        }
    }

    /// Same rarity for a posting list whose maximum scores are based on an inverse document frequency
    /// of 1.
    pub(crate) const fn for_unit_scores(self) -> Self {
        Self {
            idf: self.idf,
            share: self.idf,
        }
    }
}

impl<'a> TermCursor<'a> {
    /// Initializes a cursor positioned at the first document of a term's posting list.
    ///
    /// The first block is decoded, and counted in `_stats`, once a document in it is scored.
    ///
    /// # Errors
    /// Returns [`SiltError::InvalidFormat`] if the first block is malformed.
    pub fn new(
        matched_term: String,
        match_kind: MatchKind,
        entry: TermTableEntry,
        posting_bytes: &'a [u8],
        doc_count: u32,
        _stats: &mut WandStats,
    ) -> Result<Self> {
        let matched_term = Cow::Owned(matched_term);
        let rarity = Rarity::new(entry.df, 0, doc_count);
        Self::open(matched_term, match_kind, entry, posting_bytes, rarity)
    }

    /// Same as [`Self::new`] for a borrowed term, which is empty unless the caller reports it, and
    /// its [`Rarity`].
    ///
    /// Only the first document ID is read. The block is decoded when a document in it is scored, so
    /// terms that cannot reach the Top-K never pay for it.
    pub(crate) fn open(
        matched_term: Cow<'a, str>,
        match_kind: MatchKind,
        entry: TermTableEntry,
        posting_bytes: &'a [u8],
        rarity: Rarity,
    ) -> Result<Self> {
        let decay = match_kind.decay();
        let bound_weight = decay * rarity.share;
        // `max_score_q16` is quantized with ceiling (`score * 256`), so adding 1/256 guarantees
        // a strict upper bound even under float rounding.
        let term_upper_bound = (f64::from(entry.max_score_q16) + 1.0) / 256.0 * bound_weight;

        let mut cursor = Self {
            matched_term,
            match_kind,
            decay,
            idf: rarity.idf,
            bound_weight,
            term_upper_bound,
            posting_bytes,
            block_count: entry.block_count,
            cur_block_idx: 0,
            cur_block_offset: 0,
            cur_header: None,
            prev_block_last: None,
            decoded: DecodedBlock::default(),
            block_decoded: false,
            pos_in_block: 0,
            tf_cursor: 0,
            cur_doc_id: EXHAUSTED_DOC,
            allowed_field_mask: u16::MAX,
        };

        if entry.df == 0 || entry.block_count == 0 {
            return Ok(cursor);
        }

        cursor.load_block_header(0, 0, None)?;
        if let Some(header) = cursor.cur_header {
            let first = if header.doc_count == 1 {
                header.last_doc_id
            } else {
                first_doc_id(cursor.block_payload(header)?)?
            };
            cursor.cur_doc_id = first.as_u32();
        }
        Ok(cursor)
    }

    /// Restricts this cursor to match and score only text fields whose bits are set in `mask`.
    #[must_use]
    pub const fn with_allowed_field_mask(mut self, mask: u16) -> Self {
        self.allowed_field_mask = mask;
        if mask == 0 {
            self.cur_doc_id = EXHAUSTED_DOC;
            self.cur_header = None;
        }
        self
    }

    /// Moves to `doc_id` and returns the mask of its text fields that contain the term.
    pub(crate) fn field_mask_at(&mut self, doc_id: DocId) -> Result<u16> {
        let mut stats = WandStats::default();
        self.advance_to(doc_id.as_u32(), 0.0, &AllowAllFilter, &mut stats)?;
        if self.cur_doc_id != doc_id.as_u32() {
            return Ok(0);
        }
        self.decode_current_block(&mut stats)?;
        let mask = self.decoded.field_masks.get(self.pos_in_block).copied();
        mask.ok_or_else(|| SiltError::InvalidFormat("missing decoded field_mask".to_owned()))
    }

    const fn doc_id(&self) -> u32 {
        self.cur_doc_id
    }

    const fn term_upper_bound(&self) -> f64 {
        self.term_upper_bound
    }

    fn load_block_header(
        &mut self,
        block_idx: u32,
        offset: usize,
        prev_last: Option<DocId>,
    ) -> Result<()> {
        if block_idx >= self.block_count {
            self.cur_header = None;
            self.cur_doc_id = EXHAUSTED_DOC;
            self.block_decoded = false;
            return Ok(());
        }
        let slice = self
            .posting_bytes
            .get(offset..)
            .ok_or_else(|| SiltError::InvalidFormat("truncated posting block header".to_owned()))?;
        let header = BlockHeader::decode(slice)?;
        let payload_len = usize::try_from(header.byte_len)
            .map_err(|_| SiltError::InvalidFormat("block byte_len overflow".to_owned()))?;
        let end = offset
            .checked_add(BLOCK_HEADER_SIZE)
            .and_then(|v| v.checked_add(payload_len))
            .ok_or_else(|| SiltError::InvalidFormat("block end offset overflow".to_owned()))?;
        if end > self.posting_bytes.len() {
            return Err(SiltError::InvalidFormat(
                "posting block payload exceeds posting_len".to_owned(),
            ));
        }

        self.cur_block_idx = block_idx;
        self.cur_block_offset = offset;
        self.cur_header = Some(header);
        self.prev_block_last = prev_last;
        self.block_decoded = false;
        self.pos_in_block = 0;
        self.tf_cursor = 0;
        Ok(())
    }

    /// Moves on from the current block, whose header is `header`.
    fn load_next_block_header(&mut self, header: BlockHeader) -> Result<()> {
        let offset = Self::offset_after(self.cur_block_offset, header)?;
        let block_idx = self.cur_block_idx.saturating_add(1);
        self.load_block_header(block_idx, offset, Some(header.last_doc_id))
    }

    /// Returns where the block after the one at `offset` starts.
    fn offset_after(offset: usize, header: BlockHeader) -> Result<usize> {
        let payload_len = usize::try_from(header.byte_len)
            .map_err(|_| SiltError::InvalidFormat("block byte_len overflow".to_owned()))?;
        offset
            .checked_add(BLOCK_HEADER_SIZE)
            .and_then(|v| v.checked_add(payload_len))
            .ok_or_else(|| SiltError::InvalidFormat("block offset overflow".to_owned()))
    }

    /// Returns the compressed payload of the current block, whose header is `header`.
    fn block_payload(&self, header: BlockHeader) -> Result<&'a [u8]> {
        let start = self.cur_block_offset.saturating_add(BLOCK_HEADER_SIZE);
        let len = usize::try_from(header.byte_len)
            .map_err(|_| SiltError::InvalidFormat("block byte_len overflow".to_owned()))?;
        self.posting_bytes
            .get(start..start.saturating_add(len))
            .ok_or_else(|| SiltError::InvalidFormat("truncated block payload".to_owned()))
    }

    fn decode_current_block(&mut self, stats: &mut WandStats) -> Result<()> {
        let Some(header) = self.cur_header else {
            self.cur_doc_id = EXHAUSTED_DOC;
            return Ok(());
        };
        if self.block_decoded {
            return Ok(());
        }

        let payload = self.block_payload(header)?;
        decode_block(header, payload, self.prev_block_last, &mut self.decoded)?;
        self.block_decoded = true;
        self.pos_in_block = 0;
        self.tf_cursor = 0;
        self.cur_doc_id = self
            .decoded
            .doc_ids
            .first()
            .copied()
            .map_or(EXHAUSTED_DOC, DocId::as_u32);
        stats.blocks_decoded = stats.blocks_decoded.saturating_add(1);
        Ok(())
    }

    /// Shallowly inspects the block containing `target` without decoding payloads or mutating cursor position.
    ///
    /// Returns `(block_max_score_decayed, valid_until_doc_id)`.
    fn shallow_block_max_at(&self, target: u32) -> Result<(f64, u32)> {
        if self.cur_doc_id == EXHAUSTED_DOC {
            return Ok((0.0, EXHAUSTED_DOC));
        }
        if target < self.cur_doc_id {
            return Ok((0.0, self.cur_doc_id.saturating_sub(1)));
        }

        let mut block_idx = self.cur_block_idx;
        let mut offset = self.cur_block_offset;
        let mut header_opt = self.cur_header;

        while let Some(header) = header_opt {
            if header.last_doc_id.as_u32() >= target {
                return Ok((
                    f64::from(header.max_block_score) * self.bound_weight,
                    header.last_doc_id.as_u32(),
                ));
            }
            offset = Self::offset_after(offset, header)?;
            block_idx = block_idx.saturating_add(1);
            if block_idx >= self.block_count {
                return Ok((0.0, EXHAUSTED_DOC));
            }
            let slice = self.posting_bytes.get(offset..).ok_or_else(|| {
                SiltError::InvalidFormat("truncated posting block header".to_owned())
            })?;
            header_opt = Some(BlockHeader::decode(slice)?);
        }

        Ok((0.0, EXHAUSTED_DOC))
    }

    #[inline]
    fn seek_within_decoded_block(&mut self, target: u32) {
        if let Some(&cur) = self.decoded.doc_ids.get(self.pos_in_block)
            && cur.as_u32() >= target
        {
            self.cur_doc_id = cur.as_u32();
            return;
        }
        let next_pos = self.pos_in_block.saturating_add(1);
        let new_pos = if self
            .decoded
            .doc_ids
            .get(next_pos)
            .is_some_and(|d| d.as_u32() >= target)
        {
            if let Some(&mask) = self.decoded.field_masks.get(self.pos_in_block) {
                self.tf_cursor = self
                    .tf_cursor
                    .saturating_add(usize::try_from(mask.count_ones()).unwrap_or(0));
            }
            next_pos
        } else {
            let remaining_docs = self.decoded.doc_ids.get(self.pos_in_block..).unwrap_or(&[]);
            let rel_pos = remaining_docs.partition_point(|d| d.as_u32() < target);
            let pos = self.pos_in_block.saturating_add(rel_pos);
            if let Some(skipped_masks) = self.decoded.field_masks.get(self.pos_in_block..pos) {
                for &mask in skipped_masks {
                    self.tf_cursor = self
                        .tf_cursor
                        .saturating_add(usize::try_from(mask.count_ones()).unwrap_or(0));
                }
            }
            pos
        };
        self.pos_in_block = new_pos;
        self.cur_doc_id = self
            .decoded
            .doc_ids
            .get(self.pos_in_block)
            .copied()
            .map_or(EXHAUSTED_DOC, DocId::as_u32);
    }

    /// Advances the cursor to the first document `>= target`, skipping whole blocks without decoding
    /// whenever a block ends before `target`, contains no allowed docs, or cannot meet `min_score`.
    fn advance_to<F: DocFilter>(
        &mut self,
        target: u32,
        min_score: f64,
        filter: &F,
        stats: &mut WandStats,
    ) -> Result<()> {
        if self.cur_doc_id == EXHAUSTED_DOC {
            return Ok(());
        }
        if let Some(header) = self.cur_header {
            let bmax = f64::from(header.max_block_score) * self.bound_weight;
            if bmax + WAND_EPS >= min_score {
                if self.cur_doc_id >= target {
                    return Ok(());
                }
                if self.block_decoded && target <= header.last_doc_id.as_u32() {
                    self.seek_within_decoded_block(target);
                    return Ok(());
                }
            }
        }

        let mut seek_target = target;

        // Shallow block skip without decoding compressed payloads.
        while let Some(header) = self.cur_header {
            let last = header.last_doc_id.as_u32();
            let bmax = f64::from(header.max_block_score) * self.bound_weight;

            let min_doc_in_block = self
                .prev_block_last
                .map_or(0, |d| d.as_u32().saturating_add(1));
            let probe = seek_target.max(min_doc_in_block);
            let next_ok = filter.next_allowed(probe);
            let no_allowed_in_block = next_ok.is_none_or(|ok| ok > last);
            if let Some(ok) = next_ok
                && ok > seek_target
            {
                seek_target = ok;
            }

            if last >= seek_target && !no_allowed_in_block && bmax + WAND_EPS >= min_score {
                break;
            }

            if !self.block_decoded {
                stats.blocks_skipped = stats.blocks_skipped.saturating_add(1);
            }
            if next_ok.is_none() {
                self.cur_header = None;
                self.cur_doc_id = EXHAUSTED_DOC;
                return Ok(());
            }
            self.load_next_block_header(header)?;
        }

        if self.cur_header.is_none() {
            self.cur_doc_id = EXHAUSTED_DOC;
            return Ok(());
        }

        if !self.block_decoded {
            self.decode_current_block(stats)?;
        }

        self.seek_within_decoded_block(seek_target);
        Ok(())
    }

    /// Computes exact BM25F score if this cursor is positioned on `doc_id`, whose block the caller has
    /// decoded ([`Self::decode_current_block`]).
    #[inline]
    fn score_at<S: PostingScorer>(&self, doc_id: DocId, scorer: &S) -> Result<Option<(f64, f64)>> {
        if self.cur_doc_id != doc_id.as_u32() {
            return Ok(None);
        }
        let mask = self
            .decoded
            .field_masks
            .get(self.pos_in_block)
            .copied()
            .ok_or_else(|| SiltError::InvalidFormat("missing decoded field_mask".to_owned()))?;
        if (mask & self.allowed_field_mask) == 0 {
            return Ok(None);
        }
        let tf_count = usize::try_from(mask.count_ones()).unwrap_or(0);
        let tfs = self
            .decoded
            .field_tfs
            .get(self.tf_cursor..self.tf_cursor.saturating_add(tf_count))
            .ok_or_else(|| SiltError::InvalidFormat("missing decoded field_tfs".to_owned()))?;
        let bm25f =
            scorer.score_posting_masked(doc_id, mask, tfs, self.idf, self.allowed_field_mask)?;
        if bm25f <= 0.0 {
            return Ok(None);
        }
        Ok(Some((bm25f, bm25f * self.decay)))
    }
}

/// Groups expanding to at least this many terms are scored window by window, because checking every
/// term cursor again for each candidate document would cost `O(documents * terms)`.
const WIDE_GROUP_TERMS: usize = 32;

/// First window span in documents; kept small so a Top-K threshold is available early.
const MIN_WINDOW_DOCS: u32 = 4_096;

/// Largest window span in documents, bounding the memory held by one wide group.
const MAX_WINDOW_DOCS: u32 = 65_536;

/// Returns about how many bytes it takes at most to score `doc_count` documents by groups of terms, each
/// term given by the number of its postings.
pub(crate) fn max_scoring_bytes(
    doc_count: u32,
    groups: impl Iterator<Item = impl Iterator<Item = u32>>,
) -> usize {
    /// Document id, field mask, and the frequency in one or two fields, each also in packed form.
    const DECODED_POSTING_BYTES: usize = 24;

    let (mut group_count, mut any_wide) = (0_usize, false);
    let (mut cursors, mut own_windows) = (0_usize, 0_usize);
    for group in groups {
        group_count = group_count.saturating_add(1);
        let (mut terms, mut postings) = (0_usize, 0_usize);
        for df in group.map(to_index) {
            terms = terms.saturating_add(1);
            postings = postings.saturating_add(df);
            let decoded = df.min(BLOCK_DOCS).saturating_mul(DECODED_POSTING_BYTES);
            cursors = cursors.saturating_add(size_of::<TermCursor<'_>>().saturating_add(decoded));
        }
        if terms >= WIDE_GROUP_TERMS {
            any_wide = true;
            let docs = postings.min(to_index(doc_count.min(MAX_WINDOW_DOCS)));
            own_windows = own_windows.saturating_add(docs.saturating_mul(size_of::<WindowDoc>()));
        }
    }
    let shared_window = windows::max_score_bytes(group_count, any_wide, doc_count);
    let sets = match (group_count, any_wide) {
        (2.., true) => selected::max_set_bytes(doc_count),
        _ => 0,
    };
    (cursors.saturating_add(shared_window.max(own_windows))).saturating_add(sets)
}

/// Scorer and document filter shared by every cursor movement of one retrieval.
struct RetrievalContext<'a, S, F> {
    scorer: &'a S,
    filter: &'a F,
}

/// Best-scoring term of a group for one document. Terms are visited in ascending order and only a
/// higher contribution replaces the current best, so ties keep the lexicographically smallest term.
#[derive(Debug, Clone, Copy)]
struct BestTerm {
    term_idx: usize,
    bm25f: f64,
    contribution: f64,
}

/// One document of a [`ScoreWindow`].
#[derive(Debug, Clone, Copy)]
struct WindowDoc {
    doc_id: DocId,
    best: BestTerm,
}

/// Documents of a wide group within the current doc-id window, ordered by ascending `doc_id`.
#[derive(Debug)]
struct ScoreWindow {
    docs: Vec<WindowDoc>,
    pos: usize,
    span: u32,
}

impl ScoreWindow {
    const fn new() -> Self {
        Self {
            docs: Vec::new(),
            pos: 0,
            span: MIN_WINDOW_DOCS,
        }
    }

    /// Moves to the first remaining document `>= target` that can still reach `min_score`.
    fn seek(&mut self, target: u32, min_score: f64) -> Option<u32> {
        while let Some(doc) = self.docs.get(self.pos) {
            if doc.doc_id.as_u32() >= target && doc.best.contribution + WAND_EPS >= min_score {
                return Some(doc.doc_id.as_u32());
            }
            self.pos = self.pos.saturating_add(1);
        }
        None
    }

    /// Returns the scored document at the current position when it is `doc_id`.
    fn current(&self, doc_id: DocId) -> Option<&WindowDoc> {
        self.docs.get(self.pos).filter(|doc| doc.doc_id == doc_id)
    }

    /// Returns `(score_bound, valid_until_doc_id)` at `target`, using `upper_bound` past the window.
    #[inline(never)]
    fn score_bound_at(&self, target: u32, upper_bound: f64) -> (f64, u32) {
        let remaining = self.docs.get(self.pos..).unwrap_or(&[]);
        let next = remaining.partition_point(|doc| doc.doc_id.as_u32() < target);
        match remaining.get(next) {
            Some(doc) if doc.doc_id.as_u32() == target => (doc.best.contribution, target),
            Some(doc) => (0.0, doc.doc_id.as_u32().saturating_sub(1)),
            None => (upper_bound, EXHAUSTED_DOC),
        }
    }

    /// Scores every posting of `terms` in the window starting at `start` and keeps the best term per
    /// document. Postings are folded in term order, exactly like [`GroupCursor::score_at`].
    fn fill<S: PostingScorer, F: DocFilter>(
        &mut self,
        terms: &mut [TermCursor<'_>],
        start: u32,
        min_score: f64,
        ctx: &RetrievalContext<'_, S, F>,
        stats: &mut WandStats,
    ) -> Result<()> {
        let end = start.saturating_add(self.span);
        self.span = self.span.saturating_mul(2).min(MAX_WINDOW_DOCS);
        self.pos = 0;
        self.docs.clear();
        for (term_idx, tc) in terms.iter_mut().enumerate() {
            while tc.doc_id() < end {
                let doc_id = DocId(tc.doc_id());
                if ctx.filter.allows(doc_id)? {
                    tc.decode_current_block(stats)?;
                    if let Some((bm25f, contribution)) = tc.score_at(doc_id, ctx.scorer)? {
                        self.docs.push(WindowDoc {
                            doc_id,
                            best: BestTerm {
                                term_idx,
                                bm25f,
                                contribution,
                            },
                        });
                    }
                }
                tc.advance_to(
                    doc_id.as_u32().saturating_add(1),
                    min_score,
                    ctx.filter,
                    stats,
                )?;
            }
        }
        // The sort must be stable so equal documents stay in term order for the fold below.
        self.docs.sort_by_key(|doc| doc.doc_id);
        self.docs.dedup_by(|next, best| {
            if next.doc_id != best.doc_id {
                return false;
            }
            if next.best.contribution > best.best.contribution {
                *best = *next;
            }
            true
        });
        Ok(())
    }
}

/// Cursor representing one query token group (combining exact/prefix/typo expansions via `max`).
#[derive(Debug)]
pub struct GroupCursor<'a> {
    query_pos: usize,
    query_term: String,
    terms: Vec<TermCursor<'a>>,
    term_upper_bound: f64,
    cur_doc_id: u32,
    /// Boxed because groups are re-sorted for every candidate and few of them have a window.
    window: Option<Box<ScoreWindow>>,
}

impl<'a> GroupCursor<'a> {
    /// Creates a query-token group cursor from its expanded [`TermCursor`]s, in ascending term order.
    #[must_use]
    pub fn new(query_pos: usize, query_term: String, terms: Vec<TermCursor<'a>>) -> Self {
        let mut upper = 0.0_f64;
        let mut min_doc = EXHAUSTED_DOC;
        for tc in &terms {
            upper = upper.max(tc.term_upper_bound());
            min_doc = min_doc.min(tc.doc_id());
        }
        Self {
            query_pos,
            query_term,
            terms,
            term_upper_bound: upper,
            cur_doc_id: min_doc,
            window: None,
        }
    }

    const fn query_pos(&self) -> usize {
        self.query_pos
    }

    const fn doc_id(&self) -> u32 {
        self.cur_doc_id
    }

    const fn term_upper_bound(&self) -> f64 {
        self.term_upper_bound
    }

    /// Readies the group for a retrieval that visits many documents. A wide group switches to windowed
    /// scoring, which decodes blocks as it reaches them; any other group decodes the current block of
    /// every term, so that scoring only reads.
    fn prepare<S: PostingScorer, F: DocFilter>(
        &mut self,
        ctx: &RetrievalContext<'_, S, F>,
        stats: &mut WandStats,
    ) -> Result<()> {
        if self.window.is_some() {
            return Ok(());
        }
        if self.terms.len() < WIDE_GROUP_TERMS {
            for tc in &mut self.terms {
                tc.decode_current_block(stats)?;
            }
            return Ok(());
        }
        self.window = Some(Box::new(ScoreWindow::new()));
        self.advance_to(0, 0.0, ctx, stats)
    }

    fn shallow_block_max_at(&self, target: u32) -> Result<(f64, u32)> {
        if self.cur_doc_id == EXHAUSTED_DOC {
            return Ok((0.0, EXHAUSTED_DOC));
        }
        if let Some(window) = &self.window {
            return Ok(window.score_bound_at(target, self.term_upper_bound));
        }
        let mut max_score = 0.0_f64;
        let mut min_valid_until = EXHAUSTED_DOC;
        for tc in &self.terms {
            if tc.doc_id() == EXHAUSTED_DOC {
                continue;
            }
            let (b_score, b_until) = tc.shallow_block_max_at(target)?;
            max_score = max_score.max(b_score);
            min_valid_until = min_valid_until.min(b_until);
        }
        Ok((max_score, min_valid_until))
    }

    fn advance_to<S: PostingScorer, F: DocFilter>(
        &mut self,
        target: u32,
        min_score: f64,
        ctx: &RetrievalContext<'_, S, F>,
        stats: &mut WandStats,
    ) -> Result<()> {
        if self.cur_doc_id == EXHAUSTED_DOC {
            return Ok(());
        }
        if self.window.is_some() {
            return self.advance_window(target, min_score, ctx, stats);
        }
        self.advance_terms(target, min_score, ctx.filter, stats)
    }

    fn advance_terms<F: DocFilter>(
        &mut self,
        target: u32,
        min_score: f64,
        filter: &F,
        stats: &mut WandStats,
    ) -> Result<()> {
        let mut min_doc = EXHAUSTED_DOC;
        for tc in &mut self.terms {
            tc.advance_to(target, min_score, filter, stats)?;
            min_doc = min_doc.min(tc.doc_id());
        }
        self.cur_doc_id = min_doc;
        Ok(())
    }

    /// Kept out of line so groups with few terms stay on the short path above.
    #[inline(never)]
    fn advance_window<S: PostingScorer, F: DocFilter>(
        &mut self,
        target: u32,
        min_score: f64,
        ctx: &RetrievalContext<'_, S, F>,
        stats: &mut WandStats,
    ) -> Result<()> {
        while let Some(window) = self.window.as_mut() {
            if let Some(doc) = window.seek(target, min_score) {
                self.cur_doc_id = doc;
                return Ok(());
            }
            self.advance_terms(target, min_score, ctx.filter, stats)?;
            if self.cur_doc_id == EXHAUSTED_DOC {
                return Ok(());
            }
            if let Some(window) = self.window.as_mut() {
                window.fill(&mut self.terms, self.cur_doc_id, min_score, ctx, stats)?;
            }
        }
        Ok(())
    }

    /// Decodes the blocks needed to score document `target` in a group that was not [prepared].
    ///
    /// [prepared]: Self::prepare
    fn decode_terms_at(&mut self, target: u32, stats: &mut WandStats) -> Result<()> {
        for tc in &mut self.terms {
            if tc.doc_id() == target {
                tc.decode_current_block(stats)?;
            }
        }
        Ok(())
    }

    /// Returns the best-scoring term for `doc_id`.
    #[inline]
    fn best_term_at<S: PostingScorer>(
        &self,
        doc_id: DocId,
        scorer: &S,
    ) -> Result<Option<BestTerm>> {
        if let Some(window) = &self.window {
            return Ok(window.current(doc_id).map(|doc| doc.best));
        }
        let mut best: Option<BestTerm> = None;
        for (term_idx, tc) in self.terms.iter().enumerate() {
            let Some((bm25f, contribution)) = tc.score_at(doc_id, scorer)? else {
                continue;
            };
            if best.is_none_or(|prev| contribution > prev.contribution) {
                best = Some(BestTerm {
                    term_idx,
                    bm25f,
                    contribution,
                });
            }
        }
        Ok(best)
    }

    fn score_at<S: PostingScorer>(
        &self,
        doc_id: DocId,
        scorer: &S,
        want_explain: bool,
    ) -> Result<Option<(f64, Option<TermExplain>)>> {
        if self.cur_doc_id != doc_id.as_u32() {
            return Ok(None);
        }
        let Some(best) = self.best_term_at(doc_id, scorer)? else {
            return Ok(None);
        };
        let explain = if want_explain {
            self.terms.get(best.term_idx).map(|chosen| TermExplain {
                query_term: self.query_term.clone(),
                matched_term: chosen.matched_term.clone().into_owned(),
                match_kind: chosen.match_kind,
                decay: chosen.decay,
                bm25f: best.bm25f,
                contribution: best.contribution,
            })
        } else {
            None
        };
        Ok(Some((best.contribution, explain)))
    }
}

/// Top-K candidate returned by [`block_max_wand`].
#[derive(Debug, Clone)]
pub struct WandHit {
    /// Internal zero-based document identifier.
    pub doc_id: DocId,
    /// Exact BM25F text relevance score.
    pub score: f64,
    /// Per-query-token explanations (populated only when `want_explain` is `true`).
    pub terms: Vec<TermExplain>,
}

/// Executes exact Block-Max WAND over `groups` to retrieve the Top-`top_k` documents passing `filter`.
///
/// # Errors
/// Returns [`SiltError::InvalidFormat`] if any posting block or Fast Field is malformed.
pub fn block_max_wand<S: PostingScorer, F: DocFilter>(
    groups: Vec<GroupCursor<'_>>,
    top_k: usize,
    scorer: &S,
    filter: &F,
    want_explain: bool,
    stats: &mut WandStats,
) -> Result<Vec<WandHit>> {
    let ctx = RetrievalContext { scorer, filter };
    let wanted = FirstByScore {
        order: SortOrder::Desc,
        top_k,
        keep_ties: false,
    };
    let mut hits = Vec::new();
    retrieve_first(groups, wanted, &ctx, want_explain, stats, |hit| {
        hits.push(hit);
        Ok(())
    })?;
    hits.sort_unstable_by(|a, b| {
        b.score
            .total_cmp(&a.score)
            .then_with(|| a.doc_id.cmp(&b.doc_id))
    });
    Ok(hits)
}

/// Retrieves the first `top_k` documents by score in the given order, and every one tied with the last.
///
/// The ties let the caller decide between them by further clauses. Hits are in `doc_id` order.
///
/// Descending order prunes like [`block_max_wand`]. Ascending order has to visit every document, but
/// stops scoring one as soon as it has too much.
///
/// # Errors
/// Returns [`SiltError::InvalidFormat`] if any posting block or Fast Field is malformed.
pub fn first_by_score_with_ties<S: PostingScorer, F: DocFilter>(
    groups: Vec<GroupCursor<'_>>,
    top_k: usize,
    order: SortOrder,
    scorer: &S,
    filter: &F,
    want_explain: bool,
    stats: &mut WandStats,
) -> Result<Vec<WandHit>> {
    let ctx = RetrievalContext { scorer, filter };
    let wanted = FirstByScore {
        order,
        top_k,
        keep_ties: true,
    };
    let mut hits = Vec::new();
    retrieve_first(groups, wanted, &ctx, want_explain, stats, |hit| {
        hits.push(hit);
        Ok(())
    })?;
    hits.sort_unstable_by_key(|hit| hit.doc_id);
    Ok(hits)
}

/// Passes the documents that are `wanted` to `visit`, in no particular order.
///
/// All documents in the index can be tied, so callers should keep only what they need of each.
///
/// # Errors
/// Returns [`SiltError::InvalidFormat`] if any posting block or Fast Field is malformed, or an error of
/// `visit`.
pub(crate) fn visit_first_by_score<S: PostingScorer, F: DocFilter>(
    groups: Vec<GroupCursor<'_>>,
    wanted: FirstByScore,
    scorer: &S,
    filter: &F,
    stats: &mut WandStats,
    visit: impl FnMut(WandHit) -> Result<()>,
) -> Result<()> {
    let ctx = RetrievalContext { scorer, filter };
    retrieve_first(groups, wanted, &ctx, false, stats, visit)
}

/// Passes the documents that are `wanted` to `visit`, in no particular order. Pruning never skips a
/// document that can reach the threshold, so none is missed.
fn retrieve_first<S: PostingScorer, F: DocFilter>(
    mut groups: Vec<GroupCursor<'_>>,
    wanted: FirstByScore,
    ctx: &RetrievalContext<'_, S, F>,
    want_explain: bool,
    stats: &mut WandStats,
    visit: impl FnMut(WandHit) -> Result<()>,
) -> Result<()> {
    if wanted.top_k == 0 {
        return Ok(());
    }
    let mut floor = 0.0;
    if !want_explain {
        groups.sort_by_key(GroupCursor::query_pos);
        let mut first = FirstHits::new(wanted);
        if selected::offer_allowed(&groups, &mut first, ctx, stats)?
            || selected::offer_best(&groups, wanted, &mut first, ctx, stats)?
        {
            return first.into_hits(|()| Vec::new()).try_for_each(visit);
        }
        floor = first.lowest_kept();
        if windows::pays_off(&groups, ctx.scorer.doc_count(), ctx.filter.max_allowed()) {
            let mut first = FirstHits::restart(wanted, floor);
            windows::offer_first(groups, &mut first, ctx, stats)?;
            return first.into_hits(|()| Vec::new()).try_for_each(visit);
        }
    }
    let first = FirstHits::restart(wanted, floor);
    let first = visit_documents(groups, first, ctx, want_explain, stats)?;
    first.into_hits(|terms| terms).try_for_each(visit)
}

/// Offers the documents that `best` may still keep to it, one at a time, and returns it. This is the
/// better way when few documents are visited, and the only one to explain them.
fn visit_documents<S: PostingScorer, F: DocFilter>(
    mut groups: Vec<GroupCursor<'_>>,
    mut best: FirstHits<Vec<TermExplain>>,
    ctx: &RetrievalContext<'_, S, F>,
    want_explain: bool,
    stats: &mut WandStats,
) -> Result<FirstHits<Vec<TermExplain>>> {
    let RetrievalContext { scorer, filter } = *ctx;
    prepare_groups(&mut groups, ctx, stats)?;
    groups.retain(|g| g.doc_id() != EXHAUSTED_DOC);
    if groups.is_empty() {
        return Ok(best);
    }

    loop {
        groups.retain(|g| g.doc_id() != EXHAUSTED_DOC);
        if groups.is_empty() {
            break;
        }
        groups.sort_by_key(GroupCursor::doc_id);

        let threshold = best.floor;
        let total_upper: f64 = groups.iter().map(GroupCursor::term_upper_bound).sum();
        let Some((pivot_idx, pivot_doc)) = find_pivot(&groups, threshold) else {
            break;
        };

        if let Some(next_ok) = filter.next_allowed(pivot_doc) {
            if next_ok > pivot_doc {
                advance_prefix(
                    &mut groups,
                    pivot_idx.saturating_add(1),
                    next_ok,
                    threshold,
                    total_upper,
                    ctx,
                    stats,
                )?;
                continue;
            }
        } else {
            break;
        }

        let aligned_end = extend_aligned(&groups, pivot_idx, pivot_doc);
        let (block_upper_sum, min_block_end) =
            compute_block_upper(&groups, aligned_end.saturating_add(1), pivot_doc)?;

        if block_upper_sum + WAND_EPS < threshold {
            let next_after = groups
                .get(aligned_end.saturating_add(1))
                .map_or(EXHAUSTED_DOC, GroupCursor::doc_id);
            let skip_target = min_block_end
                .saturating_add(1)
                .min(next_after)
                .max(pivot_doc.saturating_add(1));
            advance_prefix(
                &mut groups,
                aligned_end.saturating_add(1),
                skip_target,
                threshold,
                total_upper,
                ctx,
                stats,
            )?;
            continue;
        }

        let first_doc = groups.first().map_or(EXHAUSTED_DOC, GroupCursor::doc_id);
        if first_doc == pivot_doc {
            let doc_id = DocId(pivot_doc);
            if filter.next_allowed_is_exact() || filter.allows(doc_id)? {
                score_and_insert(
                    &groups,
                    aligned_end.saturating_add(1),
                    doc_id,
                    scorer,
                    want_explain,
                    &mut best,
                    stats,
                )?;
            }
            let new_threshold = best.floor;
            advance_prefix(
                &mut groups,
                aligned_end.saturating_add(1),
                pivot_doc.saturating_add(1),
                new_threshold,
                total_upper,
                ctx,
                stats,
            )?;
        } else {
            advance_prefix(
                &mut groups,
                pivot_idx,
                pivot_doc,
                threshold,
                total_upper,
                ctx,
                stats,
            )?;
        }
    }

    Ok(best)
}

fn prepare_groups<S: PostingScorer, F: DocFilter>(
    groups: &mut [GroupCursor<'_>],
    ctx: &RetrievalContext<'_, S, F>,
    stats: &mut WandStats,
) -> Result<()> {
    for group in groups {
        group.prepare(ctx, stats)?;
    }
    Ok(())
}

fn find_pivot(groups: &[GroupCursor<'_>], threshold: f64) -> Option<(usize, u32)> {
    let mut upper_sum = 0.0_f64;
    for (idx, group) in groups.iter().enumerate() {
        upper_sum += group.term_upper_bound();
        if upper_sum + WAND_EPS >= threshold {
            let doc = group.doc_id();
            return (doc != EXHAUSTED_DOC).then_some((idx, doc));
        }
    }
    None
}

fn extend_aligned(groups: &[GroupCursor<'_>], pivot_idx: usize, pivot_doc: u32) -> usize {
    let mut end = pivot_idx;
    while let Some(next_g) = groups.get(end.saturating_add(1)) {
        if next_g.doc_id() == pivot_doc {
            end = end.saturating_add(1);
        } else {
            break;
        }
    }
    end
}

fn compute_block_upper(
    groups: &[GroupCursor<'_>],
    count: usize,
    pivot_doc: u32,
) -> Result<(f64, u32)> {
    let mut sum = 0.0_f64;
    let mut min_end = EXHAUSTED_DOC;
    for group in groups.iter().take(count) {
        let (b_max, b_end) = group.shallow_block_max_at(pivot_doc)?;
        sum += b_max;
        min_end = min_end.min(b_end);
    }
    Ok((sum, min_end))
}

fn advance_prefix<S: PostingScorer, F: DocFilter>(
    groups: &mut [GroupCursor<'_>],
    count: usize,
    target: u32,
    threshold: f64,
    total_upper: f64,
    ctx: &RetrievalContext<'_, S, F>,
    stats: &mut WandStats,
) -> Result<()> {
    for group in groups.iter_mut().take(count) {
        let min_s = (threshold - (total_upper - group.term_upper_bound())).max(0.0);
        group.advance_to(target, min_s, ctx, stats)?;
    }
    Ok(())
}

fn score_and_insert<S: PostingScorer>(
    groups: &[GroupCursor<'_>],
    count: usize,
    doc_id: DocId,
    scorer: &S,
    want_explain: bool,
    best: &mut FirstHits<Vec<TermExplain>>,
    stats: &mut WandStats,
) -> Result<()> {
    let mut total_score = 0.0_f64;
    let mut term_explains = Vec::new();

    if !want_explain && count <= 8 {
        let mut stack_buf = [(0_usize, 0.0_f64); 8];
        let mut len = 0_usize;
        for group in groups.iter().take(count) {
            if let Some((contrib, _)) = group.score_at(doc_id, scorer, false)?
                && let Some(slot) = stack_buf.get_mut(len)
            {
                *slot = (group.query_pos, contrib);
                len = len.saturating_add(1);
            }
        }
        if let Some(used) = stack_buf.get_mut(..len) {
            used.sort_unstable_by_key(|&(pos, _)| pos);
            for &(_, contrib) in used.iter() {
                total_score += contrib;
            }
        }
    } else {
        let mut ordered: Vec<(usize, f64, Option<TermExplain>)> = Vec::with_capacity(count);
        for group in groups.iter().take(count) {
            if let Some((contrib, maybe_exp)) = group.score_at(doc_id, scorer, want_explain)? {
                ordered.push((group.query_pos, contrib, maybe_exp));
            }
        }
        ordered.sort_by_key(|&(pos, _, _)| pos);
        for (_, contrib, maybe_exp) in ordered {
            total_score += contrib;
            if let Some(exp) = maybe_exp {
                term_explains.push(exp);
            }
        }
    }

    stats.docs_scored = stats.docs_scored.saturating_add(1);
    if total_score > 0.0 {
        best.push(doc_id, total_score, term_explains);
    }
    Ok(())
}

/// Evaluates exact BM25F text relevance for a single `doc_id` across `groups` (used when scoring
/// pinned documents that fall outside the Top-K organic pool).
///
/// # Errors
/// Returns [`SiltError::InvalidFormat`] if any posting block or Fast Field is malformed.
pub fn score_single_doc<S: PostingScorer>(
    mut groups: Vec<GroupCursor<'_>>,
    doc_id: DocId,
    scorer: &S,
    want_explain: bool,
) -> Result<(f64, Vec<TermExplain>)> {
    let mut stats = WandStats::default();
    let ctx = RetrievalContext {
        scorer,
        filter: &AllowAllFilter,
    };
    let target = doc_id.as_u32();

    groups.sort_by_key(GroupCursor::query_pos);
    let mut total_score = 0.0_f64;
    let mut explains = Vec::new();

    for group in &mut groups {
        group.advance_to(target, 0.0, &ctx, &mut stats)?;
        group.decode_terms_at(target, &mut stats)?;
        if let Some((contrib, maybe_exp)) = group.score_at(doc_id, scorer, want_explain)? {
            total_score += contrib;
            if let Some(exp) = maybe_exp {
                explains.push(exp);
            }
        }
    }

    Ok((total_score, explains))
}

/// Evaluates exact BM25F text relevance for every [`DocId`] in `matched` by advancing `groups`
/// monotonically in a single linear pass (used when full-set ranking is needed, such as `distinct`).
///
/// # Errors
/// Returns [`SiltError::InvalidFormat`] if any posting block or Fast Field is malformed.
pub fn score_bitmap_docs<S: PostingScorer>(
    groups: Vec<GroupCursor<'_>>,
    matched: &RoaringBitmap,
    scorer: &S,
    want_explain: bool,
    stats: &mut WandStats,
) -> Result<Vec<WandHit>> {
    let mut hits = Vec::new();
    visit_scored_docs(groups, matched, scorer, want_explain, stats, |hit| {
        hits.push(hit);
        Ok(())
    })?;
    Ok(hits)
}

/// Like [`score_bitmap_docs`], but passes the hits to `visit` in `doc_id` order instead of listing them.
///
/// Every document in the index can be a hit, so callers should keep only what they need of each.
///
/// # Errors
/// Returns [`SiltError::InvalidFormat`] if any posting block or Fast Field is malformed, or an error of
/// `visit`.
pub(crate) fn visit_scored_docs<S: PostingScorer>(
    mut groups: Vec<GroupCursor<'_>>,
    matched: &RoaringBitmap,
    scorer: &S,
    want_explain: bool,
    stats: &mut WandStats,
    mut visit: impl FnMut(WandHit) -> Result<()>,
) -> Result<()> {
    if matched.is_empty() || groups.is_empty() {
        return Ok(());
    }
    groups.sort_by_key(GroupCursor::query_pos);
    let filter = BitmapFilter {
        allowed_bitmap: Some(matched),
    };
    let ctx = RetrievalContext {
        scorer,
        filter: &filter,
    };
    if !want_explain {
        let hit = |doc_id, score| WandHit {
            doc_id,
            score,
            terms: Vec::new(),
        };
        if selected::visit_matched(&groups, matched, scorer, stats, |doc_id, score| {
            visit(hit(doc_id, score))
        })? {
            return Ok(());
        }
    }
    if !want_explain && windows::pays_off(&groups, scorer.doc_count(), matched.len()) {
        return windows::visit_all_hits(groups, &ctx, stats, visit);
    }
    prepare_groups(&mut groups, &ctx, stats)?;

    for raw_id in matched {
        let doc_id = DocId(raw_id);
        let mut total_score = 0.0_f64;
        let mut explains = Vec::new();

        for group in &mut groups {
            if group.doc_id() < raw_id {
                group.advance_to(raw_id, 0.0, &ctx, stats)?;
            }
            if group.doc_id() == raw_id
                && let Some((contrib, maybe_exp)) = group.score_at(doc_id, scorer, want_explain)?
            {
                total_score += contrib;
                if let Some(exp) = maybe_exp {
                    explains.push(exp);
                }
            }
        }

        stats.docs_scored = stats.docs_scored.saturating_add(1);
        if total_score > 0.0 {
            visit(WandHit {
                doc_id,
                score: total_score,
                terms: explains,
            })?;
        }
    }

    Ok(())
}

/// Returns the documents of `matched` that need the fewest typos, counting for every group the term that
/// scores best.
///
/// A `strict` query asks this about all of its matches, so it has to do without the explanations that
/// [`score_bitmap_docs`] builds for every one of them.
///
/// # Errors
/// Returns [`SiltError::InvalidFormat`] if any posting block or Fast Field is malformed.
pub fn docs_with_fewest_typos<S: PostingScorer>(
    mut groups: Vec<GroupCursor<'_>>,
    matched: &RoaringBitmap,
    scorer: &S,
    stats: &mut WandStats,
) -> Result<Vec<DocId>> {
    let filter = BitmapFilter {
        allowed_bitmap: Some(matched),
    };
    let ctx = RetrievalContext {
        scorer,
        filter: &filter,
    };
    prepare_groups(&mut groups, &ctx, stats)?;
    let mut fewest = u32::MAX;
    let mut docs = Vec::new();

    for raw_id in matched {
        let doc_id = DocId(raw_id);
        let mut total_score = 0.0_f64;
        let mut typos = 0_u32;
        for group in &mut groups {
            if group.doc_id() < raw_id {
                group.advance_to(raw_id, 0.0, &ctx, stats)?;
            }
            if group.doc_id() == raw_id
                && let Some(best) = group.best_term_at(doc_id, scorer)?
                && let Some(term) = group.terms.get(best.term_idx)
            {
                total_score += best.contribution;
                typos = typos.saturating_add(term.match_kind.typo_distance());
            }
        }

        stats.docs_scored = stats.docs_scored.saturating_add(1);
        if total_score > 0.0 && typos <= fewest {
            if typos < fewest {
                fewest = typos;
                docs.clear();
            }
            docs.push(doc_id);
        }
    }

    Ok(docs)
}

/// A scored document and its place in the requested order: hits with a smaller `rank` come first, and
/// equal ones by `doc_id`.
#[derive(Debug)]
struct RankedHit<T> {
    rank: u64,
    doc_id: DocId,
    details: T,
}

impl<T> PartialEq for RankedHit<T> {
    fn eq(&self, other: &Self) -> bool {
        self.cmp(other).is_eq()
    }
}

impl<T> Eq for RankedHit<T> {}

impl<T> PartialOrd for RankedHit<T> {
    fn partial_cmp(&self, other: &Self) -> Option<Ordering> {
        Some(self.cmp(other))
    }
}

impl<T> Ord for RankedHit<T> {
    fn cmp(&self, other: &Self) -> Ordering {
        (self.rank, self.doc_id).cmp(&(other.rank, other.doc_id))
    }
}

/// Documents to retrieve by score: the first `top_k` in this order, and with `keep_ties` every one that
/// scores the same as the last of them.
#[derive(Debug, Clone, Copy)]
pub(crate) struct FirstByScore {
    pub(crate) order: SortOrder,
    pub(crate) top_k: usize,
    pub(crate) keep_ties: bool,
}

/// The first `top_k` hits so far by score, and on request those that miss them only by a later clause.
struct FirstHits<T> {
    order: SortOrder,
    top_k: usize,
    /// Hits in the order they came, as long as there is a place for all of them.
    filling: Vec<RankedHit<T>>,
    /// The `top_k` first hits once there are more, with the last of them on top.
    heap: BinaryHeap<RankedHit<T>>,
    /// Hits scoring exactly as much as the last one in `heap`.
    tied: Option<Vec<RankedHit<T>>>,
    /// Scores outside `floor..=ceiling` can no longer be kept.
    floor: f64,
    ceiling: f64,
}

impl<T> FirstHits<T> {
    fn new(wanted: FirstByScore) -> Self {
        Self {
            order: wanted.order,
            top_k: wanted.top_k,
            filling: Vec::new(),
            heap: BinaryHeap::new(),
            tied: wanted.keep_ties.then(Vec::new),
            floor: 0.0,
            ceiling: f64::INFINITY,
        }
    }

    /// Returns the lowest score of the first `top_k` hits, or zero as long as there are fewer.
    fn lowest_kept(&self) -> f64 {
        if self.heap.is_empty() && self.filling.len() == self.top_k {
            let scores = self.filling.iter().map(|hit| self.score(hit.rank));
            return scores.fold(f64::INFINITY, f64::min);
        }
        self.floor
    }

    /// Starts over without the hits so far, and leaves out everything that scores less than the last one.
    fn restart(wanted: FirstByScore, floor: f64) -> Self {
        Self {
            floor,
            ..Self::new(wanted)
        }
    }

    /// Scores are positive, so their bits have the same order as they do.
    const fn rank(&self, score: f64) -> u64 {
        match self.order {
            SortOrder::Asc => score.to_bits(),
            SortOrder::Desc => !score.to_bits(),
        }
    }

    const fn score(&self, rank: u64) -> f64 {
        match self.order {
            SortOrder::Asc => f64::from_bits(rank),
            SortOrder::Desc => f64::from_bits(!rank),
        }
    }

    fn push(&mut self, doc_id: DocId, score: f64, details: T) {
        let hit = RankedHit {
            rank: self.rank(score),
            doc_id,
            details,
        };
        if self.heap.is_empty() {
            if self.filling.len() < self.top_k {
                self.filling.push(hit);
                return;
            }
            self.heap = std::mem::take(&mut self.filling).into();
        }
        let rejected = match self.heap.peek_mut() {
            Some(mut last) if hit < *last => std::mem::replace(&mut *last, hit),
            _ => hit,
        };
        let Some(last_rank) = self.heap.peek().map(|last| last.rank) else {
            return;
        };
        let limit = self.score(last_rank);
        let bound = match self.order {
            SortOrder::Asc => &mut self.ceiling,
            SortOrder::Desc => &mut self.floor,
        };
        let moved = bound.to_bits() != limit.to_bits();
        *bound = limit;
        if let Some(tied) = &mut self.tied {
            if moved {
                tied.clear();
            }
            if rejected.rank == last_rank {
                tied.push(rejected);
            }
        }
    }

    /// Returns the kept hits in no particular order.
    fn into_hits(
        mut self,
        into_terms: impl Fn(T) -> Vec<TermExplain>,
    ) -> impl Iterator<Item = WandHit> {
        let heap = std::mem::take(&mut self.heap);
        let tied = self.tied.take().unwrap_or_default();
        let filling = std::mem::take(&mut self.filling);
        filling
            .into_iter()
            .chain(heap)
            .chain(tied)
            .map(move |hit| WandHit {
                doc_id: hit.doc_id,
                score: self.score(hit.rank),
                terms: into_terms(hit.details),
            })
    }
}

#[cfg(test)]
mod tests {
    use super::{FirstByScore, FirstHits, SortOrder};
    use crate::types::DocId;

    fn kept(order: SortOrder, top_k: usize, keep_ties: bool) -> Vec<(u32, f64)> {
        let mut first = FirstHits::new(FirstByScore {
            order,
            top_k,
            keep_ties,
        });
        let scores = [2.0, 1.0, 3.0, 2.0, 1.0, 3.0, 2.0];
        for (doc_id, score) in (0_u32..).zip(scores) {
            first.push(DocId(doc_id), score, ());
        }
        let hits = first.into_hits(|()| Vec::new());
        let mut kept: Vec<_> = hits.map(|h| (h.doc_id.as_u32(), h.score)).collect();
        kept.sort_by_key(|&(doc_id, _)| doc_id);
        kept
    }

    #[test]
    fn first_hits_prefer_earlier_documents_among_equal_scores() {
        let best = [(0, 2.0), (2, 3.0), (5, 3.0)];
        assert_eq!(kept(SortOrder::Desc, 3, false), best);
        let lowest = [(0, 2.0), (1, 1.0), (4, 1.0)];
        assert_eq!(kept(SortOrder::Asc, 3, false), lowest);
    }

    #[test]
    fn first_hits_keep_every_tie_with_the_last_one_on_request() {
        let best = [(0, 2.0), (2, 3.0), (3, 2.0), (5, 3.0), (6, 2.0)];
        assert_eq!(kept(SortOrder::Desc, 3, true), best);
        let lowest = [(0, 2.0), (1, 1.0), (3, 2.0), (4, 1.0), (6, 2.0)];
        assert_eq!(kept(SortOrder::Asc, 3, true), lowest);
        // Ties of a score that is no longer the last one are dropped again.
        assert_eq!(kept(SortOrder::Asc, 1, true), [(1, 1.0), (4, 1.0)]);
    }

    #[test]
    fn first_hits_keep_everything_below_the_limit() {
        assert_eq!(kept(SortOrder::Asc, 10, true).len(), 7);
        assert_eq!(kept(SortOrder::Desc, 7, true).len(), 7);
    }
}
