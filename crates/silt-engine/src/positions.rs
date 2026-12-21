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

use roaring::RoaringBitmap;

use crate::error::{Result, SiltError};
use crate::format::{read_u32_le, read_u64_le};
use crate::postings::{pack_u32_stream, unpack_u32_stream};
use crate::types::{DocId, FieldId, TermId};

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
    if entries.is_empty() {
        return Ok(Vec::new());
    }
    let entry_count = u32::try_from(entries.len()).map_err(|_| {
        SiltError::InvalidFormat("positional entry count exceeds u32::MAX".to_owned())
    })?;

    let mut doc_deltas = Vec::with_capacity(entries.len());
    let mut field_ids = Vec::with_capacity(entries.len());
    let mut pos_counts_minus_one = Vec::with_capacity(entries.len());
    let mut pos_deltas = Vec::new();

    let mut prev_key: Option<(u32, u16)> = None;
    let mut prev_doc: Option<u32> = None;

    for entry in entries {
        let doc_u32 = entry.doc_id.as_u32();
        let field_u16 = entry.field_id.as_u16();
        if field_u16 >= 16 {
            return Err(SiltError::InvalidFormat(format!(
                "positional field_id {field_u16} exceeds 15"
            )));
        }
        if let Some(prev) = prev_key
            && (doc_u32, field_u16) <= prev
        {
            return Err(SiltError::InvalidFormat(
                "positional entries must be strictly sorted by (doc_id, field_id)".to_owned(),
            ));
        }
        prev_key = Some((doc_u32, field_u16));

        if entry.positions.is_empty() {
            return Err(SiltError::InvalidFormat(
                "positional entry must contain at least one position".to_owned(),
            ));
        }
        let pos_count = u32::try_from(entry.positions.len()).map_err(|_| {
            SiltError::InvalidFormat("position count per entry exceeds u32::MAX".to_owned())
        })?;

        let doc_delta = prev_doc.map_or(doc_u32, |p| doc_u32.saturating_sub(p));
        prev_doc = Some(doc_u32);

        doc_deltas.push(doc_delta);
        field_ids.push(u32::from(field_u16));
        pos_counts_minus_one.push(pos_count.saturating_sub(1));

        let mut prev_pos: Option<u32> = None;
        for &pos in &entry.positions {
            let delta = match prev_pos {
                None => pos,
                Some(p) => {
                    if pos <= p {
                        return Err(SiltError::InvalidFormat(
                            "positions within a (doc_id, field_id) must be strictly increasing"
                                .to_owned(),
                        ));
                    }
                    pos.saturating_sub(p).saturating_sub(1)
                }
            };
            prev_pos = Some(pos);
            pos_deltas.push(delta);
        }
    }

    let mut out = Vec::new();
    out.extend_from_slice(&entry_count.to_le_bytes());
    pack_u32_stream(&doc_deltas, &mut out);
    pack_u32_stream(&field_ids, &mut out);
    pack_u32_stream(&pos_counts_minus_one, &mut out);
    pack_u32_stream(&pos_deltas, &mut out);
    Ok(out)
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
    let (doc_deltas, field_ids, pos_counts_m1, pos_deltas) = unpack_term_position_streams(slice)?;

    let mut prev_doc: Option<u32> = None;
    let mut pos_cursor = 0_usize;
    for ((&doc_delta, &raw_field), &c_m1) in doc_deltas
        .iter()
        .zip(field_ids.iter())
        .zip(pos_counts_m1.iter())
    {
        let doc_id = match prev_doc {
            None => doc_delta,
            Some(p) => p
                .checked_add(doc_delta)
                .ok_or_else(|| SiltError::InvalidFormat("positions doc_id overflow".to_owned()))?,
        };
        prev_doc = Some(doc_id);

        let field_u16 = u16::try_from(raw_field)
            .map_err(|_| SiltError::InvalidFormat("positions field_id exceeds u16".to_owned()))?;
        if field_u16 >= 16 {
            return Err(SiltError::InvalidFormat(format!(
                "positions field_id {field_u16} exceeds 15"
            )));
        }

        let count = usize::try_from(c_m1).unwrap_or(0).saturating_add(1);
        let pos_slice = pos_deltas
            .get(pos_cursor..pos_cursor.saturating_add(count))
            .ok_or_else(|| {
                SiltError::InvalidFormat("positions delta slice out of bounds".to_owned())
            })?;
        pos_cursor = pos_cursor.saturating_add(count);

        if !candidate_docs.contains(doc_id) || (allowed_field_mask & (1_u16 << field_u16)) == 0 {
            continue;
        }

        let mut positions = Vec::with_capacity(count);
        let mut prev_pos: Option<u32> = None;
        for &delta in pos_slice {
            let pos = match prev_pos {
                None => delta,
                Some(p) => p
                    .checked_add(1)
                    .and_then(|v| v.checked_add(delta))
                    .ok_or_else(|| {
                        SiltError::InvalidFormat("position delta overflow".to_owned())
                    })?,
            };
            prev_pos = Some(pos);
            positions.push(pos);
        }
        out.insert((doc_id, field_u16), positions);
    }

    Ok(out)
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

type UnpackedPositionStreams = (Vec<u32>, Vec<u32>, Vec<u32>, Vec<u32>);

fn unpack_term_position_streams(slice: &[u8]) -> Result<UnpackedPositionStreams> {
    let entry_count_u32 = read_u32_le(slice, 0)?;
    let entry_count = usize::try_from(entry_count_u32)
        .map_err(|_| SiltError::InvalidFormat("positions entry_count overflow".to_owned()))?;
    if entry_count == 0 {
        return Ok((Vec::new(), Vec::new(), Vec::new(), Vec::new()));
    }

    let mut cursor = 4_usize;
    let mut doc_deltas = Vec::with_capacity(entry_count);
    let consumed = unpack_u32_stream(
        slice
            .get(cursor..)
            .ok_or_else(|| SiltError::InvalidFormat("truncated positions doc stream".to_owned()))?,
        entry_count,
        &mut doc_deltas,
    )?;
    cursor = cursor.saturating_add(consumed);

    let mut field_ids = Vec::with_capacity(entry_count);
    let consumed = unpack_u32_stream(
        slice.get(cursor..).ok_or_else(|| {
            SiltError::InvalidFormat("truncated positions field stream".to_owned())
        })?,
        entry_count,
        &mut field_ids,
    )?;
    cursor = cursor.saturating_add(consumed);

    let mut pos_counts_m1 = Vec::with_capacity(entry_count);
    let consumed = unpack_u32_stream(
        slice.get(cursor..).ok_or_else(|| {
            SiltError::InvalidFormat("truncated positions count stream".to_owned())
        })?,
        entry_count,
        &mut pos_counts_m1,
    )?;
    cursor = cursor.saturating_add(consumed);

    let mut total_positions = 0_usize;
    for &c_m1 in &pos_counts_m1 {
        let count = usize::try_from(c_m1)
            .ok()
            .and_then(|v| v.checked_add(1))
            .ok_or_else(|| SiltError::InvalidFormat("position count overflow".to_owned()))?;
        total_positions = total_positions
            .checked_add(count)
            .ok_or_else(|| SiltError::InvalidFormat("total position count overflow".to_owned()))?;
    }

    let mut pos_deltas = Vec::with_capacity(total_positions);
    let consumed = unpack_u32_stream(
        slice.get(cursor..).ok_or_else(|| {
            SiltError::InvalidFormat("truncated positions delta stream".to_owned())
        })?,
        total_positions,
        &mut pos_deltas,
    )?;
    cursor = cursor.saturating_add(consumed);
    if cursor != slice.len() {
        return Err(SiltError::InvalidFormat(format!(
            "trailing bytes in positions term slice: consumed {cursor} of {}",
            slice.len()
        )));
    }

    Ok((doc_deltas, field_ids, pos_counts_m1, pos_deltas))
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
    let mut per_term_maps = Vec::with_capacity(phrase_term_ids.len());
    for &term_id in phrase_term_ids {
        let map = decode_term_positions_for_candidates(
            sec,
            term_count,
            term_id,
            candidate_docs,
            allowed_field_mask,
        )?;
        if map.is_empty() {
            return Ok(RoaringBitmap::new());
        }
        per_term_maps.push(map);
    }

    let mut kept = Vec::new();
    let mut slices: Vec<&[u32]> = Vec::with_capacity(per_term_maps.len());

    for raw_doc_id in candidate_docs {
        let mut matched_doc = false;
        let mut remaining_fields = allowed_field_mask;
        while remaining_fields != 0 {
            let field_u16 = u16::try_from(remaining_fields.trailing_zeros()).unwrap_or(0);
            remaining_fields &= remaining_fields.saturating_sub(1);

            slices.clear();
            let mut all_present = true;
            for map in &per_term_maps {
                if let Some(pos_list) = map.get(&(raw_doc_id, field_u16)) {
                    slices.push(pos_list.as_slice());
                } else {
                    all_present = false;
                    break;
                }
            }
            if all_present && has_consecutive_phrase(&slices) {
                matched_doc = true;
                break;
            }
        }
        if matched_doc {
            kept.push(raw_doc_id);
        }
    }

    RoaringBitmap::from_sorted_iter(kept)
        .map_err(|_| SiltError::InvalidFormat("failed to build phrase-filtered bitmap".to_owned()))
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
}
