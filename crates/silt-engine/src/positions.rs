#![forbid(unsafe_code)]
//! Optional positional postings section (`SectionKind::Positions = 8`) for exact `"phrase"` search.
//!
//! Wire layout (Little-Endian, 8-byte aligned section start, CRC32C protected in TOC & Footer):
//! - Offset table: `(term_count + 1) * 8` bytes of LE `u64` offsets relative to the payload base
//!   immediately following the offset table.
//! - Per-term payload (`payload[offsets[term_id]..offsets[term_id + 1]]`):
//!   - Empty slice when no positions are recorded for the term.
//!   - Otherwise:
//!     - `entry_count: u32` (LE) — number of `(doc_id, field_id)` pairs sorted ascending by
//!       `(doc_id, field_id)`.
//!     - Bitpacked `doc_id_deltas` (`entry_count` values; first is absolute `doc_id`, subsequent
//!       are `doc_id[i] - doc_id[i - 1]`).
//!     - Bitpacked `field_ids` (`entry_count` values, each `< 16`).
//!     - Bitpacked `pos_counts_minus_one` (`entry_count` values; `count = val + 1`).
//!     - Bitpacked `pos_deltas` (`sum(count)` values; within each `(doc_id, field_id)`, first
//!       position is absolute `pos[0]`, subsequent are `pos[j] - pos[j - 1] - 1`).

use std::collections::HashMap;
use std::ops::Range;

use roaring::RoaringBitmap;

use crate::error::{Result, SiltError};
use crate::filter::filter_docs;
use crate::format::{read_u32_le, read_u64_le};
use crate::postings::{PACKED_BLOCK_LEN, PackedU32s, pack_u32_stream};
use crate::types::{DocId, FieldId, TermId, to_index};

/// Single `(doc_id, field_id)` positional entry used when encoding `SectionKind::Positions`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct PositionEntryInput {
    /// Internal zero-based document identifier.
    pub doc_id: DocId,
    /// Zero-based text field identifier (`0..16`).
    pub field_id: FieldId,
    /// Strictly increasing zero-based token positions within `(doc_id, field_id)`.
    pub positions: Vec<u32>,
}

/// Encodes a single term's sorted `(doc_id, field_id, positions)` entries into compact bitpacked bytes.
///
/// # Errors
/// Returns [`SiltError::InvalidFormat`] if entries are not sorted, `field_id >= 16`, or any
/// entry has empty / non-monotonic positions.
pub fn encode_term_positions(entries: &[PositionEntryInput]) -> Result<Vec<u8>> {
    let mut term = TermPositions::default();
    for entry in entries {
        term.push(entry.doc_id, entry.field_id, &entry.positions)?;
    }
    Ok(term.encode())
}

/// Positions of a single term, gathered in the order of documents and fields.
///
/// Takes twelve bytes for an entry with one position. A large catalog has tens of millions of those, all
/// of which stay in memory until the last document is read.
#[derive(Debug, Clone, Default)]
pub struct TermPositions {
    entry_count: u32,
    last_key: Option<EntryKey>,
    /// For each entry the document delta, the number of positions less one together with the field, and
    /// the position deltas.
    stream: Vec<u32>,
}

impl TermPositions {
    /// Adds the ascending `positions` of the term in one field of a document.
    ///
    /// # Errors
    /// Returns [`SiltError::InvalidFormat`] if the entry does not follow the previous one, `field_id >= 16`,
    /// or `positions` is empty or not strictly increasing.
    pub fn push(&mut self, doc_id: DocId, field_id: FieldId, positions: &[u32]) -> Result<()> {
        if field_id.as_u16() >= 16 {
            return Err(SiltError::InvalidFormat(format!(
                "positional field_id {} exceeds 15",
                field_id.as_u16()
            )));
        }
        let key = EntryKey::new(doc_id, field_id);
        if self.last_key.is_some_and(|last| key <= last) {
            return Err(SiltError::InvalidFormat(
                "positional entries must be strictly sorted by (doc_id, field_id)".to_owned(),
            ));
        }
        let Some(repeats) = positions.len().checked_sub(1) else {
            return Err(SiltError::InvalidFormat(
                "positional entry must contain at least one position".to_owned(),
            ));
        };
        if !positions.is_sorted_by(|a, b| a < b) {
            return Err(SiltError::InvalidFormat(
                "positions within a (doc_id, field_id) must be strictly increasing".to_owned(),
            ));
        }
        let repeats_and_field = u32::try_from(repeats)
            .ok()
            .filter(|repeats| repeats.leading_zeros() >= EntryKey::FIELD_BITS)
            .map(|repeats| (repeats << EntryKey::FIELD_BITS) | u32::from(field_id.as_u16()))
            .ok_or_else(|| {
                SiltError::InvalidFormat("position count per entry exceeds 2^28".to_owned())
            })?;
        self.entry_count = self.entry_count.checked_add(1).ok_or_else(|| {
            SiltError::InvalidFormat("positional entry count exceeds u32::MAX".to_owned())
        })?;

        let last_doc = self.last_key.map_or(0, |last| last.doc_id().as_u32());
        self.last_key = Some(key);
        self.stream
            .extend([doc_id.as_u32().saturating_sub(last_doc), repeats_and_field]);
        let mut next = 0_u32;
        self.stream.extend(positions.iter().map(|&position| {
            let delta = position.saturating_sub(next);
            next = position.saturating_add(1);
            delta
        }));
        Ok(())
    }

    /// Returns the bitpacked entries, or nothing if there are none.
    #[must_use]
    pub fn encode(&self) -> Vec<u8> {
        if self.entry_count == 0 {
            return Vec::new();
        }
        let entries = to_index(self.entry_count);
        let mut doc_deltas = Vec::with_capacity(entries);
        let mut field_ids = Vec::with_capacity(entries);
        let mut pos_counts_minus_one = Vec::with_capacity(entries);
        let mut pos_deltas = Vec::with_capacity(entries);
        let mut rest = self.stream.as_slice();
        while let [doc_delta, repeats_and_field, tail @ ..] = rest {
            let repeats = repeats_and_field >> EntryKey::FIELD_BITS;
            doc_deltas.push(*doc_delta);
            field_ids.push(repeats_and_field & 0xF);
            pos_counts_minus_one.push(repeats);
            let count = to_index(repeats).saturating_add(1).min(tail.len());
            let (positions, next) = tail.split_at(count);
            pos_deltas.extend_from_slice(positions);
            rest = next;
        }

        let mut out = self.entry_count.to_le_bytes().to_vec();
        pack_u32_stream(&doc_deltas, &mut out);
        pack_u32_stream(&field_ids, &mut out);
        pack_u32_stream(&pos_counts_minus_one, &mut out);
        pack_u32_stream(&pos_deltas, &mut out);
        out
    }
}

/// Assembles the full `SectionKind::Positions` section bytes from per-term encoded payloads.
///
/// # Errors
/// Returns [`SiltError::InvalidFormat`] if payload offsets overflow `u64`.
pub fn encode_positions_section(per_term_encoded: &[Vec<u8>]) -> Result<Vec<u8>> {
    let table_entries = per_term_encoded.len().saturating_add(1);
    let table_bytes = table_entries
        .checked_mul(8)
        .ok_or_else(|| SiltError::InvalidFormat("positions table size overflow".to_owned()))?;
    let payload_total: usize = per_term_encoded.iter().map(Vec::len).sum();
    let mut out = Vec::with_capacity(table_bytes.saturating_add(payload_total));

    let mut cur_offset = 0_u64;
    out.extend_from_slice(&cur_offset.to_le_bytes());
    for chunk in per_term_encoded {
        let len_u64 = u64::try_from(chunk.len())
            .map_err(|_| SiltError::InvalidFormat("positions chunk exceeds u64".to_owned()))?;
        cur_offset = cur_offset
            .checked_add(len_u64)
            .ok_or_else(|| SiltError::InvalidFormat("positions offset overflow".to_owned()))?;
        out.extend_from_slice(&cur_offset.to_le_bytes());
    }
    for chunk in per_term_encoded {
        out.extend_from_slice(chunk);
    }
    Ok(out)
}

/// Validates the header offset table of a `SectionKind::Positions` slice in O(1) time.
///
/// # Errors
/// Returns [`SiltError::InvalidFormat`] if truncated or tail offset exceeds section length.
pub fn validate_positions_section(sec: &[u8], term_count: u32) -> Result<()> {
    let table_entries = usize::try_from(term_count)
        .ok()
        .and_then(|n| n.checked_add(1))
        .ok_or_else(|| SiltError::InvalidFormat("positions term_count overflow".to_owned()))?;
    let table_bytes = table_entries
        .checked_mul(8)
        .ok_or_else(|| SiltError::InvalidFormat("positions table size overflow".to_owned()))?;
    if sec.len() < table_bytes {
        return Err(SiltError::InvalidFormat(format!(
            "positions section too small: {} bytes (need at least {table_bytes})",
            sec.len()
        )));
    }
    let first_off = read_u64_le(sec, 0)?;
    if first_off != 0 {
        return Err(SiltError::InvalidFormat(format!(
            "positions first offset must be 0 (got {first_off})"
        )));
    }
    let last_pos = usize::try_from(term_count)
        .ok()
        .and_then(|n| n.checked_mul(8))
        .ok_or_else(|| SiltError::InvalidFormat("positions tail offset overflow".to_owned()))?;
    let total_payload = usize::try_from(read_u64_le(sec, last_pos)?)
        .map_err(|_| SiltError::InvalidFormat("positions payload length overflow".to_owned()))?;
    let required = table_bytes
        .checked_add(total_payload)
        .ok_or_else(|| SiltError::InvalidFormat("positions section length overflow".to_owned()))?;
    if required > sec.len() {
        return Err(SiltError::InvalidFormat(format!(
            "positions payload length {required} exceeds section length {}",
            sec.len()
        )));
    }
    Ok(())
}

/// Decodes positional lists for `term_id` restricted to documents in `candidate_docs` and text
/// fields set in `allowed_field_mask`.
///
/// Returns a map `(doc_id_u32, field_id_u16) -> sorted Vec<u32>` of positions.
///
/// # Errors
/// Returns [`SiltError::InvalidFormat`] if the section bytes are corrupt or truncated.
pub fn decode_term_positions_for_candidates(
    sec: &[u8],
    term_count: u32,
    term_id: TermId,
    candidate_docs: &RoaringBitmap,
    allowed_field_mask: u16,
) -> Result<HashMap<(u32, u16), Vec<u32>>> {
    let mut out = HashMap::new();
    if candidate_docs.is_empty() || allowed_field_mask == 0 {
        return Ok(out);
    }
    let Some(slice) = term_positions_slice(sec, term_count, term_id)? else {
        return Ok(out);
    };
    let mut entries = TermEntries::parse(slice)?;
    while let Some(key) = entries.current_key() {
        let (doc_id, field_id) = (key.doc_id(), key.field_id());
        if candidate_docs.contains(doc_id.as_u32()) && is_allowed(field_id, allowed_field_mask) {
            let mut positions = Vec::new();
            entries.open_positions();
            while let Some(position) = entries.positions.next()? {
                positions.push(position);
            }
            out.insert((doc_id.as_u32(), field_id.as_u16()), positions);
        }
        entries.advance()?;
    }
    Ok(out)
}

const fn is_allowed(field_id: FieldId, allowed_field_mask: u16) -> bool {
    allowed_field_mask & (1_u16 << field_id.as_u16()) != 0
}

/// Document and field of an entry, in the order of the entries of a term.
#[derive(Debug, Default, Clone, Copy, PartialEq, Eq, PartialOrd, Ord)]
struct EntryKey(u64);

impl EntryKey {
    const FIELD_BITS: u32 = 4;

    fn new(doc_id: DocId, field_id: FieldId) -> Self {
        Self((u64::from(doc_id.as_u32()) << Self::FIELD_BITS) | u64::from(field_id.as_u16()))
    }

    fn doc_id(self) -> DocId {
        DocId(u32::try_from(self.0 >> Self::FIELD_BITS).unwrap_or(u32::MAX))
    }

    fn field_id(self) -> FieldId {
        FieldId(u16::try_from(self.0 & 0xF).unwrap_or(0))
    }

    const fn next(self) -> Self {
        Self(self.0.saturating_add(1))
    }
}

/// Entries of one term in ascending order.
///
/// Only one block of them is decoded at a time. The lengths in a corrupted file say nothing about how
/// much memory unpacking them all would take.
#[derive(Debug)]
struct TermEntries<'a> {
    doc_deltas: PackedU32s<'a>,
    field_ids: PackedU32s<'a>,
    pos_counts_minus_one: PackedU32s<'a>,
    pos_deltas: PackedU32s<'a>,
    /// Entries behind the decoded block.
    entries_left: usize,
    next_block: usize,
    keys: [EntryKey; PACKED_BLOCK_LEN],
    /// End of the positions of each entry in `pos_deltas`, where those of the next one start.
    position_ends: [usize; PACKED_BLOCK_LEN],
    /// Start of the positions of the first entry.
    block_position: usize,
    /// Number of entries in the decoded block.
    block_len: usize,
    /// The current entry inside of the block.
    current: usize,
    /// Positions of the entry that [`Self::open_positions`] was called for.
    positions: PositionList<'a>,
}

impl<'a> TermEntries<'a> {
    /// Checks that the streams of `slice` fill it exactly and moves to the first entry.
    fn parse(slice: &'a [u8]) -> Result<Self> {
        let entry_count = usize::try_from(read_u32_le(slice, 0)?)
            .map_err(|_| SiltError::InvalidFormat("positions entry_count overflow".to_owned()))?;
        let rest = slice.get(4..).unwrap_or(&[]);
        let (doc_deltas, rest) = PackedU32s::split_from(rest, entry_count)?;
        let (field_ids, rest) = PackedU32s::split_from(rest, entry_count)?;
        let (pos_counts_minus_one, rest) = PackedU32s::split_from(rest, entry_count)?;
        let position_count = usize::try_from(pos_counts_minus_one.sum(entry_count))
            .ok()
            .and_then(|repeated| repeated.checked_add(entry_count))
            .ok_or_else(|| SiltError::InvalidFormat("total position count overflow".to_owned()))?;
        let (pos_deltas, rest) = PackedU32s::split_from(rest, position_count)?;
        if !rest.is_empty() {
            return Err(SiltError::InvalidFormat(format!(
                "{} trailing bytes in positions term slice of {}",
                rest.len(),
                slice.len()
            )));
        }
        let mut entries = Self {
            doc_deltas,
            field_ids,
            pos_counts_minus_one,
            pos_deltas,
            entries_left: entry_count,
            next_block: 0,
            keys: [EntryKey::default(); PACKED_BLOCK_LEN],
            position_ends: [0; PACKED_BLOCK_LEN],
            block_position: 0,
            block_len: 0,
            current: 0,
            positions: PositionList {
                deltas: pos_deltas,
                start: 0,
                next: 0,
                end: 0,
                last: None,
            },
        };
        entries.decode_next_block()?;
        Ok(entries)
    }

    /// Moves to the first entry of the next block, or behind the last entry if there is none.
    fn decode_next_block(&mut self) -> Result<()> {
        let previous = self.block_keys().last().copied();
        self.block_position = self
            .block_len
            .checked_sub(1)
            .and_then(|last| self.position_ends.get(last))
            .copied()
            .unwrap_or(0);
        self.current = 0;
        self.block_len = self.entries_left.min(PACKED_BLOCK_LEN);
        self.entries_left = self.entries_left.saturating_sub(self.block_len);
        let block = self.next_block;
        self.next_block = block.saturating_add(1);
        let mut values = [0_u32; PACKED_BLOCK_LEN];
        let values = values.get_mut(..self.block_len).unwrap_or(&mut []);
        let keys = self.keys.get_mut(..self.block_len).unwrap_or(&mut []);

        self.doc_deltas.read_block(block, values);
        let mut doc_id = previous.map_or(0, |key| u64::from(key.doc_id().as_u32()));
        for (key, &delta) in keys.iter_mut().zip(&*values) {
            doc_id = doc_id.saturating_add(u64::from(delta));
            key.0 = doc_id << EntryKey::FIELD_BITS;
        }
        if doc_id > u64::from(u32::MAX) {
            return Err(SiltError::InvalidFormat(
                "positions doc_id overflow".to_owned(),
            ));
        }

        self.field_ids.read_block(block, values);
        let mut all_bits = 0_u32;
        for (key, &field_id) in keys.iter_mut().zip(&*values) {
            all_bits |= field_id;
            key.0 |= u64::from(field_id);
        }
        if all_bits >> EntryKey::FIELD_BITS != 0 {
            return Err(SiltError::InvalidFormat(
                "positions field_id exceeds 15".to_owned(),
            ));
        }
        // Also ends the walk early when streams without any bytes claim billions of entries.
        let follows_previous = keys
            .first()
            .is_none_or(|&first| previous.is_none_or(|previous| previous < first));
        let ascending = keys
            .iter()
            .zip(keys.iter().skip(1))
            .fold(follows_previous, |ascending, (key, next)| {
                ascending && key < next
            });
        if !ascending {
            return Err(SiltError::InvalidFormat(
                "positions entries are not strictly ascending".to_owned(),
            ));
        }

        self.pos_counts_minus_one.read_block(block, values);
        let mut end = self.block_position;
        for (slot, &count_minus_one) in self.position_ends.iter_mut().zip(&*values) {
            end = end
                .saturating_add(to_index(count_minus_one))
                .saturating_add(1);
            *slot = end;
        }
        Ok(())
    }

    fn block_keys(&self) -> &[EntryKey] {
        self.keys.get(..self.block_len).unwrap_or(&[])
    }

    fn current_key(&self) -> Option<EntryKey> {
        self.block_keys().get(self.current).copied()
    }

    /// Moves to the next entry, or behind the last one.
    fn advance(&mut self) -> Result<()> {
        self.current = self.current.saturating_add(1);
        if self.current >= self.block_len {
            self.decode_next_block()?;
        }
        Ok(())
    }

    /// Moves to the first entry that is not before `key` and returns its key.
    fn advance_to(&mut self, key: EntryKey) -> Result<Option<EntryKey>> {
        loop {
            let keys = self.block_keys();
            match keys.last() {
                None => return Ok(None),
                Some(&last) if last < key => self.decode_next_block()?,
                Some(_) => {
                    let rest = keys.get(self.current..).unwrap_or(&[]);
                    let skipped = rest.iter().take_while(|&&entry| entry < key).count();
                    self.current = self.current.saturating_add(skipped);
                    return Ok(self.current_key());
                }
            }
        }
    }

    /// Moves `positions` to the first position of the current entry.
    fn open_positions(&mut self) {
        let start = self
            .current
            .checked_sub(1)
            .map_or(Some(self.block_position), |before| {
                self.position_ends.get(before).copied()
            });
        let (start, end) = start
            .zip(self.position_ends.get(self.current).copied())
            .unwrap_or((0, 0));
        self.positions = PositionList {
            deltas: self.pos_deltas,
            start,
            next: start,
            end,
            last: None,
        };
    }
}

/// Ascending token positions of an entry, decoded as they are read.
#[derive(Debug, Clone, Copy)]
struct PositionList<'a> {
    deltas: PackedU32s<'a>,
    start: usize,
    next: usize,
    end: usize,
    last: Option<u32>,
}

impl PositionList<'_> {
    fn next(&mut self) -> Result<Option<u32>> {
        if self.next >= self.end {
            return Ok(None);
        }
        let delta = self.deltas.get(self.next);
        let position = self
            .last
            .map_or(Some(delta), |last| {
                last.checked_add(1).and_then(|next| next.checked_add(delta))
            })
            .ok_or_else(|| SiltError::InvalidFormat("position delta overflow".to_owned()))?;
        self.next = self.next.saturating_add(1);
        self.last = Some(position);
        Ok(self.last)
    }

    /// Returns the first position that is not before `target`, which must not decrease between calls.
    fn seek(&mut self, target: u32) -> Result<Option<u32>> {
        if self.last.is_some_and(|last| last >= target) {
            return Ok(self.last);
        }
        if self.deltas.is_all_zero() {
            // The positions are `0, 1, 2, ...`, and nothing in the file limits how many there are.
            let count = self.end.saturating_sub(self.start);
            let found = usize::try_from(target).is_ok_and(|target| target < count);
            return Ok(found.then_some(target));
        }
        while let Some(position) = self.next()? {
            if position >= target {
                return Ok(Some(position));
            }
        }
        Ok(None)
    }
}

fn term_positions_slice(sec: &[u8], term_count: u32, term_id: TermId) -> Result<Option<&[u8]>> {
    if term_id.as_u32() >= term_count {
        return Err(SiltError::InvalidFormat(format!(
            "positions term_id {} out of bounds (term_count={term_count})",
            term_id.as_u32()
        )));
    }
    let table_entries = usize::try_from(term_count)
        .ok()
        .and_then(|n| n.checked_add(1))
        .ok_or_else(|| SiltError::InvalidFormat("positions term_count overflow".to_owned()))?;
    let payload_base = table_entries
        .checked_mul(8)
        .ok_or_else(|| SiltError::InvalidFormat("positions table size overflow".to_owned()))?;
    let off_pos = usize::try_from(term_id.as_u32())
        .ok()
        .and_then(|i| i.checked_mul(8))
        .ok_or_else(|| SiltError::InvalidFormat("positions term offset overflow".to_owned()))?;

    let rel_start = usize::try_from(read_u64_le(sec, off_pos)?)
        .map_err(|_| SiltError::InvalidFormat("positions start exceeds usize".to_owned()))?;
    let rel_end = usize::try_from(read_u64_le(sec, off_pos.saturating_add(8))?)
        .map_err(|_| SiltError::InvalidFormat("positions end exceeds usize".to_owned()))?;
    if rel_start > rel_end {
        return Err(SiltError::InvalidFormat(
            "positions offsets are non-monotonic".to_owned(),
        ));
    }
    if rel_start == rel_end {
        return Ok(None);
    }
    let abs_start = payload_base
        .checked_add(rel_start)
        .ok_or_else(|| SiltError::InvalidFormat("positions abs_start overflow".to_owned()))?;
    let abs_end = payload_base
        .checked_add(rel_end)
        .ok_or_else(|| SiltError::InvalidFormat("positions abs_end overflow".to_owned()))?;
    let slice = sec
        .get(abs_start..abs_end)
        .ok_or_else(|| SiltError::InvalidFormat("positions term slice out of bounds".to_owned()))?;
    Ok(Some(slice))
}

/// Checks whether a sequence of per-term sorted position slices contains consecutive positions
/// `p, p + 1, ..., p + m - 1` (where `m = term_positions.len()`).
#[must_use]
pub fn has_consecutive_phrase(term_positions: &[&[u32]]) -> bool {
    let Some(first_list) = term_positions.first() else {
        return false;
    };
    if term_positions.len() == 1 {
        return !first_list.is_empty();
    }
    for &start_pos in *first_list {
        let mut all_match = true;
        for (offset, list) in term_positions.iter().enumerate().skip(1) {
            let Ok(off_u32) = u32::try_from(offset) else {
                all_match = false;
                break;
            };
            let Some(target) = start_pos.checked_add(off_u32) else {
                all_match = false;
                break;
            };
            if list.binary_search(&target).is_err() {
                all_match = false;
                break;
            }
        }
        if all_match {
            return true;
        }
    }
    false
}

/// Filters `candidate_docs` to documents containing the exact consecutive phrase `phrase_term_ids`
/// inside at least one text field enabled in `allowed_field_mask`.
///
/// # Errors
/// Returns [`SiltError::InvalidFormat`] on corrupt positional data.
pub fn filter_bitmap_by_phrase(
    sec: &[u8],
    term_count: u32,
    phrase_term_ids: &[TermId],
    candidate_docs: &RoaringBitmap,
    allowed_field_mask: u16,
) -> Result<RoaringBitmap> {
    if candidate_docs.is_empty() || phrase_term_ids.is_empty() || allowed_field_mask == 0 {
        return Ok(RoaringBitmap::new());
    }
    let mut terms = Vec::with_capacity(phrase_term_ids.len());
    for &term_id in phrase_term_ids {
        let Some(slice) = term_positions_slice(sec, term_count, term_id)? else {
            return Ok(RoaringBitmap::new());
        };
        terms.push(TermEntries::parse(slice)?);
    }

    filter_docs(candidate_docs, |raw_doc_id| {
        contains_phrase(&mut terms, DocId(raw_doc_id), allowed_field_mask)
    })
}

/// Returns `true` when `terms` follow each other in an allowed field of `doc_id`. Has to be called with
/// ascending documents.
fn contains_phrase(
    terms: &mut [TermEntries<'_>],
    doc_id: DocId,
    allowed_field_mask: u16,
) -> Result<bool> {
    let mut key = EntryKey::new(doc_id, FieldId(0));
    loop {
        // Find the next field with all terms. One of them lacking `key` moves the search on.
        let sought = key;
        for term in &mut *terms {
            match term.advance_to(key)? {
                Some(found) if found.doc_id() == doc_id => key = found,
                _ => return Ok(false),
            }
        }
        if key != sought && terms.len() > 1 {
            continue;
        }
        if is_allowed(key.field_id(), allowed_field_mask) && are_consecutive(terms)? {
            return Ok(true);
        }
        key = key.next();
    }
}

/// Returns `true` when the current entries hold positions `p, p + 1, p + 2, ...` in the order of
/// `terms`.
fn are_consecutive(terms: &mut [TermEntries<'_>]) -> Result<bool> {
    for term in &mut *terms {
        term.open_positions();
    }
    Ok(next_start(terms, 0)?.is_some())
}

/// Returns the first position from `start` on at which `terms` follow each other in the current entry,
/// whose positions are open. `start` must not decrease between calls.
fn next_start(terms: &mut [TermEntries<'_>], mut start: u32) -> Result<Option<u32>> {
    loop {
        let sought = start;
        for (offset, term) in (0_u32..).zip(&mut *terms) {
            let Some(wanted) = start.checked_add(offset) else {
                return Ok(None);
            };
            match term.positions.seek(wanted)? {
                Some(position) => start = position.saturating_sub(offset),
                None => return Ok(None),
            }
        }
        if start == sought {
            return Ok(Some(start));
        }
    }
}

/// Most times that a phrase counts in one field. More hardly change the score, and nothing in a corrupted
/// file limits how many positions it claims to have.
pub(crate) const MAX_PHRASE_COUNT: u32 = 1_000;

/// Calls `visit` with every document and field that contain the phrase `term_ids`, in ascending order, and
/// with how often they do.
///
/// # Errors
/// Returns [`SiltError::InvalidFormat`] on corrupt positional data, and the errors of `visit`.
pub(crate) fn visit_phrase(
    sec: &[u8],
    term_count: u32,
    term_ids: &[TermId],
    mut visit: impl FnMut(DocId, FieldId, u32) -> Result<()>,
) -> Result<()> {
    let Some(mut terms) = open_terms(sec, term_count, term_ids)? else {
        return Ok(());
    };
    let mut key = EntryKey::default();
    while let Some(common) = advance_to_common(&mut terms, key)? {
        let mut count = 0_u32;
        visit_starts(&mut terms, |_| count = count.saturating_add(1))?;
        if count > 0 {
            visit(common.doc_id(), common.field_id(), count)?;
        }
        key = common.next();
    }
    Ok(())
}

/// A place where a phrase goes on if one of several terms is there.
struct OpenPhrase {
    key: EntryKey,
    /// Position behind the known part of the phrase.
    position: u32,
    goes_on: bool,
}

/// Returns how many places [`visit_open_phrase`] should look at together if at most `docs` documents have
/// the phrase.
///
/// Every batch reads the last terms again, so documents that have the phrase about once fit into a single
/// one. How often documents repeat a word is not known before. Without a limit, a search could need far
/// more memory for these places than for the documents that it finds.
pub(crate) fn open_phrase_batch(docs: u32) -> usize {
    to_index(docs).max(16 * 1024)
}

/// Returns the most bytes that [`visit_open_phrase`] needs for a `batch` of places.
pub(crate) fn open_phrase_bytes(batch: usize) -> usize {
    // The last field can go beyond the batch, and a list that grows has up to twice the room.
    batch
        .saturating_add(to_index(MAX_PHRASE_COUNT))
        .saturating_mul(size_of::<OpenPhrase>())
        .saturating_mul(2)
}

/// Same as [`visit_phrase`] for the phrases that start with `head` and end with any of the `last` terms.
/// `last_docs` are the documents of these. Looks at a `batch` of places together, see
/// [`open_phrase_batch`].
///
/// # Errors
/// Returns [`SiltError::InvalidFormat`] on corrupt positional data, and the errors of `visit`.
pub(crate) fn visit_open_phrase(
    sec: &[u8],
    term_count: u32,
    head: &[TermId],
    last: Range<u32>,
    last_docs: &RoaringBitmap,
    batch: usize,
    mut visit: impl FnMut(DocId, FieldId, u32) -> Result<()>,
) -> Result<()> {
    let Some(mut terms) = open_terms(sec, term_count, head)? else {
        return Ok(());
    };
    let head_len = u32::try_from(head.len()).unwrap_or(u32::MAX);
    let mut phrases: Vec<OpenPhrase> = Vec::new();
    let mut key = EntryKey::default();
    while let Some(common) = advance_to_common(&mut terms, key)? {
        let Some(doc_id) = last_docs.range(common.doc_id().as_u32()..).next() else {
            break;
        };
        if doc_id != common.doc_id().as_u32() {
            key = EntryKey::new(DocId(doc_id), FieldId(0));
            continue;
        }
        visit_starts(&mut terms, |start| {
            phrases.extend(start.checked_add(head_len).map(|position| OpenPhrase {
                key: common,
                position,
                goes_on: false,
            }));
        })?;
        key = common.next();
        if phrases.len() >= batch {
            finish_open_phrases(sec, term_count, last.clone(), &mut phrases, &mut visit)?;
        }
    }

    finish_open_phrases(sec, term_count, last, &mut phrases, &mut visit)
}

/// Calls `visit` for the `phrases` that go on with any of the `last` terms, and takes all of them out.
fn finish_open_phrases(
    sec: &[u8],
    term_count: u32,
    last: Range<u32>,
    phrases: &mut Vec<OpenPhrase>,
    visit: &mut impl FnMut(DocId, FieldId, u32) -> Result<()>,
) -> Result<()> {
    for term_id in last {
        if phrases.is_empty() {
            return Ok(());
        }
        let Some(slice) = term_positions_slice(sec, term_count, TermId(term_id))? else {
            continue;
        };
        find_continuations(&mut TermEntries::parse(slice)?, phrases)?;
    }

    phrases.retain(|phrase| phrase.goes_on);
    for in_field in phrases.chunk_by(|phrase, next| phrase.key == next.key) {
        if let Some(phrase) = in_field.first() {
            let count = u32::try_from(in_field.len()).unwrap_or(u32::MAX);
            visit(phrase.key.doc_id(), phrase.key.field_id(), count)?;
        }
    }
    phrases.clear();
    Ok(())
}

/// Marks the `phrases` that go on with `term`.
fn find_continuations(term: &mut TermEntries<'_>, phrases: &mut [OpenPhrase]) -> Result<()> {
    let mut rest = phrases;
    while let Some(key) = rest.first().map(|phrase| phrase.key) {
        let Some(found) = term.advance_to(key)? else {
            return Ok(());
        };
        if found == key {
            term.open_positions();
            for phrase in rest.iter_mut().take_while(|phrase| phrase.key == key) {
                phrase.goes_on |= term.positions.seek(phrase.position)? == Some(phrase.position);
            }
        }
        let passed = rest.partition_point(|phrase| phrase.key < found.max(key.next()));
        rest = rest.get_mut(passed..).unwrap_or_default();
    }
    Ok(())
}

/// Returns the entries of `term_ids`, or `None` if one of the terms has none.
fn open_terms<'a>(
    sec: &'a [u8],
    term_count: u32,
    term_ids: &[TermId],
) -> Result<Option<Vec<TermEntries<'a>>>> {
    let mut terms = Vec::with_capacity(term_ids.len());
    for &term_id in term_ids {
        let Some(slice) = term_positions_slice(sec, term_count, term_id)? else {
            return Ok(None);
        };
        terms.push(TermEntries::parse(slice)?);
    }
    Ok((!terms.is_empty()).then_some(terms))
}

/// Moves all `terms` to the first entry that they have in common and that is not before `key`.
fn advance_to_common(terms: &mut [TermEntries<'_>], mut key: EntryKey) -> Result<Option<EntryKey>> {
    loop {
        let sought = key;
        for term in &mut *terms {
            match term.advance_to(key)? {
                Some(found) => key = found,
                None => return Ok(None),
            }
        }
        if key == sought {
            return Ok(Some(key));
        }
    }
}

/// Calls `visit` with the first [`MAX_PHRASE_COUNT`] positions at which `terms` follow each other in the
/// current entry.
fn visit_starts(terms: &mut [TermEntries<'_>], mut visit: impl FnMut(u32)) -> Result<()> {
    for term in &mut *terms {
        term.open_positions();
    }
    let mut from = 0_u32;
    for _ in 0..MAX_PHRASE_COUNT {
        let Some(start) = next_start(terms, from)? else {
            return Ok(());
        };
        visit(start);
        let Some(next) = start.checked_add(1) else {
            return Ok(());
        };
        from = next;
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn encodes_decodes_and_matches_exact_phrases() {
        // Doc 0, field 0: "ceramic coffee mug" -> ceramic@0, coffee@1, mug@2
        // Doc 1, field 0: "coffee ceramic mug" -> coffee@0, ceramic@1, mug@2
        // Doc 2, field 0: "ceramic" @0, field 1: "coffee" @1 (cross-field must NOT match)
        let ceramic = encode_term_positions(&[
            PositionEntryInput {
                doc_id: DocId(0),
                field_id: FieldId(0),
                positions: vec![0],
            },
            PositionEntryInput {
                doc_id: DocId(1),
                field_id: FieldId(0),
                positions: vec![1],
            },
            PositionEntryInput {
                doc_id: DocId(2),
                field_id: FieldId(0),
                positions: vec![0],
            },
        ])
        .unwrap();
        let coffee = encode_term_positions(&[
            PositionEntryInput {
                doc_id: DocId(0),
                field_id: FieldId(0),
                positions: vec![1],
            },
            PositionEntryInput {
                doc_id: DocId(1),
                field_id: FieldId(0),
                positions: vec![0],
            },
            PositionEntryInput {
                doc_id: DocId(2),
                field_id: FieldId(1),
                positions: vec![1],
            },
        ])
        .unwrap();
        let mug = encode_term_positions(&[
            PositionEntryInput {
                doc_id: DocId(0),
                field_id: FieldId(0),
                positions: vec![2],
            },
            PositionEntryInput {
                doc_id: DocId(1),
                field_id: FieldId(0),
                positions: vec![2],
            },
        ])
        .unwrap();

        let sec = encode_positions_section(&[ceramic, coffee, mug]).unwrap();
        validate_positions_section(&sec, 3).unwrap();

        let mut all_docs = RoaringBitmap::new();
        all_docs.insert_range(0..3);

        // "ceramic coffee" -> only doc 0 matches!
        let m1 =
            filter_bitmap_by_phrase(&sec, 3, &[TermId(0), TermId(1)], &all_docs, u16::MAX).unwrap();
        assert_eq!(m1.iter().collect::<Vec<_>>(), vec![0]);

        // "ceramic mug" -> only doc 1 matches (ceramic@1, mug@2)!
        let m2 =
            filter_bitmap_by_phrase(&sec, 3, &[TermId(0), TermId(2)], &all_docs, u16::MAX).unwrap();
        assert_eq!(m2.iter().collect::<Vec<_>>(), vec![1]);

        // "ceramic coffee mug" -> only doc 0 matches!
        let m3 = filter_bitmap_by_phrase(
            &sec,
            3,
            &[TermId(0), TermId(1), TermId(2)],
            &all_docs,
            u16::MAX,
        )
        .unwrap();
        assert_eq!(m3.iter().collect::<Vec<_>>(), vec![0]);
    }

    /// Unpacks every candidate and compares whole position lists.
    fn filter_by_unpacking(
        sec: &[u8],
        term_count: u32,
        phrase: &[TermId],
        candidates: &RoaringBitmap,
        mask: u16,
    ) -> Vec<u32> {
        let decode = |&term_id: &TermId| {
            decode_term_positions_for_candidates(sec, term_count, term_id, candidates, mask)
        };
        let terms: Vec<_> = phrase.iter().map(|id| decode(id).unwrap()).collect();
        let in_field = |doc_id: u32, field_id: u16| {
            let lists: Option<Vec<&[u32]>> = terms
                .iter()
                .map(|term| term.get(&(doc_id, field_id)).map(Vec::as_slice))
                .collect();
            lists.is_some_and(|lists| has_consecutive_phrase(&lists))
        };
        let docs = candidates.iter();
        docs.filter(|&doc_id| (0..16).any(|field_id| in_field(doc_id, field_id)))
            .collect()
    }

    #[test]
    fn phrase_filter_agrees_with_unpacked_positions() {
        let mut state = 7_u64;
        let mut random = |below: u64| {
            state = state.wrapping_mul(6_364_136_223_846_793_005) ^ (state >> 29) ^ 0x9E37;
            (state >> 33) % below
        };
        for (doc_count, tokens_per_field) in [(40, 3), (300, 12), (60, 200)] {
            // A small vocabulary makes terms repeat, also right after themselves.
            let mut entries = vec![Vec::<PositionEntryInput>::new(); 4];
            for doc in 0..doc_count {
                for field in [0_u16, 1, 5] {
                    let mut positions = vec![Vec::new(); entries.len()];
                    for position in 0..u32::try_from(random(tokens_per_field)).unwrap() {
                        let term = usize::try_from(random(6)).unwrap();
                        if let Some(list) = positions.get_mut(term) {
                            list.push(position);
                        }
                    }
                    for (term, positions) in entries.iter_mut().zip(positions) {
                        if !positions.is_empty() {
                            term.push(PositionEntryInput {
                                doc_id: DocId(doc),
                                field_id: FieldId(field),
                                positions,
                            });
                        }
                    }
                }
            }
            let encoded: Vec<_> = entries
                .iter()
                .map(|term| encode_term_positions(term).unwrap())
                .collect();
            let sec = encode_positions_section(&encoded).unwrap();
            let all: RoaringBitmap = (0..doc_count).collect();
            for (term_id, term) in (0..).map(TermId).zip(&entries) {
                let decoded =
                    decode_term_positions_for_candidates(&sec, 4, term_id, &all, u16::MAX);
                let expected = term.iter().map(|entry| {
                    let key = (entry.doc_id.as_u32(), entry.field_id.as_u16());
                    (key, entry.positions.clone())
                });
                assert_eq!(decoded.unwrap(), expected.collect());
            }
            let some: RoaringBitmap = (0..doc_count).filter(|_| random(4) == 0).collect();

            let mut matched = 0;
            for phrase in [
                &[0, 1][..],
                &[1, 0],
                &[2, 2],
                &[3],
                &[0, 1, 2],
                &[1, 1, 3, 1],
            ] {
                let phrase: Vec<TermId> = phrase.iter().map(|&id| TermId(id)).collect();
                for candidates in [&all, &some] {
                    for mask in [u16::MAX, 0b1, 0b10_0010] {
                        let found = filter_bitmap_by_phrase(&sec, 4, &phrase, candidates, mask);
                        let found: Vec<u32> = found.unwrap().iter().collect();
                        let expected = filter_by_unpacking(&sec, 4, &phrase, candidates, mask);
                        assert_eq!(found, expected, "{phrase:?} mask {mask:#b}");
                        matched += found.len();
                    }
                }
            }
            assert!(matched > 0);
        }
    }

    #[test]
    fn claimed_lengths_do_not_decide_how_much_is_read() {
        let docs = RoaringBitmap::from_iter([0, 1]);
        let phrase = [TermId(0), TermId(0)];

        // Streams of width zero claim four billion entries without taking any space.
        let mut term = u32::MAX.to_le_bytes().to_vec();
        term.extend_from_slice(&[0, 0, 0, 0]);
        let sec = encode_positions_section(&[term]).unwrap();
        assert!(filter_bitmap_by_phrase(&sec, 1, &phrase, &docs, u16::MAX).is_err());

        // A single entry claims four billion occurrences next to each other.
        let mut term = 1_u32.to_le_bytes().to_vec();
        term.extend_from_slice(&[0, 0, 32]);
        term.extend_from_slice(&(u32::MAX - 1).to_le_bytes());
        term.push(0);
        let sec = encode_positions_section(&[term]).unwrap();
        let found = filter_bitmap_by_phrase(&sec, 1, &phrase, &docs, u16::MAX).unwrap();
        assert_eq!(found, RoaringBitmap::from_iter([0]));
    }

    #[test]
    fn open_phrases_do_not_depend_on_the_batch() {
        // Term 0 is at the even positions of every field. One of the terms 1 to 3 follows, or none.
        let follows = |doc: u32, place: u32| 1 + (doc + place) % 4;
        let mut entries: [Vec<PositionEntryInput>; 4] = std::array::from_fn(|_| Vec::new());
        let mut expected = Vec::new();
        let mut last_docs = RoaringBitmap::new();
        for doc in 0..60 {
            for field in 0..3 {
                let places = (doc * 7 + u32::from(field) * 5) % 23;
                let mut add = |term: usize, positions: Vec<u32>| {
                    if !positions.is_empty() {
                        entries[term].push(PositionEntryInput {
                            doc_id: DocId(doc),
                            field_id: FieldId(field),
                            positions,
                        });
                    }
                };
                add(0, (0..places).map(|place| place * 2).collect());
                for term in 1..4 {
                    let found = (0..places).filter(|&place| follows(doc, place) == term);
                    add(
                        usize::try_from(term).unwrap(),
                        found.map(|place| place * 2 + 1).collect(),
                    );
                }
                // The phrase goes on with term 2 or 3.
                let found = (0..places).filter(|&place| matches!(follows(doc, place), 2 | 3));
                let count = u32::try_from(found.count()).unwrap();
                if count > 0 {
                    expected.push((doc, field, count));
                    last_docs.insert(doc);
                }
            }
        }
        let terms = entries.map(|entries| encode_term_positions(&entries).unwrap());
        let sec = encode_positions_section(&terms).unwrap();
        assert!(expected.len() > 100);
        for batch in [1, 2, 7, 64, 1_000, usize::MAX] {
            let mut found = Vec::new();
            visit_open_phrase(
                &sec,
                4,
                &[TermId(0)],
                2..4,
                &last_docs,
                batch,
                |doc, field, count| {
                    found.push((doc.as_u32(), field.as_u16(), count));
                    Ok(())
                },
            )
            .unwrap();
            assert_eq!(found, expected, "batch {batch}");
        }
    }
}
