#![forbid(unsafe_code)]
//! 128-document block-compressed posting lists using delta encoding and bitpacking.
//!
//! Block wire layout (`docs/format-spec.md`, Little-Endian):
//! - Header (16 bytes): `last_doc_id: u32`, `doc_count: u16`, `max_tf: u16`,
//!   `max_block_score: f32`, `byte_len: u32`.
//! - Payload (`byte_len` bytes): three bitpacked `u32` streams (`doc_id_deltas`,
//!   `field_masks`, and per-set-bit `field_tfs_minus_one`).

use crate::error::{Result, SiltError};
use crate::format::{read_f32_le, read_u16_le, read_u32_le};
use crate::types::{DocId, write_slice};

/// Maximum number of documents encoded in a single compressed posting block.
pub const BLOCK_DOCS: usize = 128;

/// Fixed byte length of each compressed posting block header.
pub const BLOCK_HEADER_SIZE: usize = 16;

/// Decoded 16-byte posting block header.
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct BlockHeader {
    /// Highest [`DocId`] contained in this block.
    pub last_doc_id: DocId,
    /// Number of postings in this block (`1..=128`).
    pub doc_count: u16,
    /// Maximum total term frequency across documents in this block.
    pub max_tf: u16,
    /// Upper-bound BM25F score for any document in this block (used by Block-Max WAND).
    pub max_block_score: f32,
    /// Byte length of the compressed payload immediately following this header.
    pub byte_len: u32,
}

impl BlockHeader {
    /// Encodes the block header into 16 Little-Endian bytes.
    #[must_use]
    pub fn encode(&self) -> [u8; BLOCK_HEADER_SIZE] {
        let mut buf = [0_u8; BLOCK_HEADER_SIZE];
        write_slice(&mut buf, 0, &self.last_doc_id.as_u32().to_le_bytes());
        write_slice(&mut buf, 4, &self.doc_count.to_le_bytes());
        write_slice(&mut buf, 6, &self.max_tf.to_le_bytes());
        write_slice(&mut buf, 8, &self.max_block_score.to_le_bytes());
        write_slice(&mut buf, 12, &self.byte_len.to_le_bytes());
        buf
    }

    /// Decodes and validates a 16-byte block header.
    ///
    /// # Errors
    /// Returns [`SiltError::InvalidFormat`] on truncation or invalid `doc_count`.
    pub fn decode(bytes: &[u8]) -> Result<Self> {
        let slice = bytes
            .get(0..BLOCK_HEADER_SIZE)
            .ok_or_else(|| SiltError::InvalidFormat("truncated posting block header".to_owned()))?;
        let last_doc_id = DocId(read_u32_le(slice, 0)?);
        let doc_count = read_u16_le(slice, 4)?;
        let max_docs = u16::try_from(BLOCK_DOCS).unwrap_or(128);
        if doc_count == 0 || doc_count > max_docs {
            return Err(SiltError::InvalidFormat(format!(
                "invalid posting block doc_count: {doc_count}"
            )));
        }
        let max_tf = read_u16_le(slice, 6)?;
        let max_block_score = read_f32_le(slice, 8)?;
        if !max_block_score.is_finite() || max_block_score < 0.0 {
            return Err(SiltError::InvalidFormat(
                "invalid non-finite or negative max_block_score".to_owned(),
            ));
        }
        let byte_len = read_u32_le(slice, 12)?;
        Ok(Self {
            last_doc_id,
            doc_count,
            max_tf,
            max_block_score,
            byte_len,
        })
    }
}

/// Uncompressed posting entry for a single `(term, doc)` pair, used during encoding.
#[derive(Debug, Clone, PartialEq)]
pub struct PostingInput {
    /// Internal zero-based document ID (must be strictly ascending within a posting list).
    pub doc_id: DocId,
    /// Bitmask of [`crate::FieldId`]s where the term occurred (`bit f` = `FieldId(f)`).
    pub field_mask: u16,
    /// Per-field term frequencies in ascending `FieldId` order (length == `field_mask.count_ones()`).
    pub field_tfs: Vec<u32>,
    /// Precomputed exact BM25F score for this posting (used to compute `max_block_score`).
    pub score: f64,
}

/// Reusable decoded posting block buffer to avoid per-block heap allocations during queries.
#[derive(Debug, Default, Clone)]
pub struct DecodedBlock {
    /// Decoded absolute [`DocId`]s in this block.
    pub doc_ids: Vec<DocId>,
    /// Decoded per-doc field bitmasks.
    pub field_masks: Vec<u16>,
    /// Decoded per-set-bit field term frequencies (exact, >= 1).
    pub field_tfs: Vec<u32>,
    /// Scratch buffer for raw bitpacked `u32` values.
    raw_scratch: Vec<u32>,
}

impl DecodedBlock {
    /// Clears all vectors while preserving allocated capacity.
    pub fn clear(&mut self) {
        self.doc_ids.clear();
        self.field_masks.clear();
        self.field_tfs.clear();
        self.raw_scratch.clear();
    }
}

/// Encodes a strictly increasing slice of [`PostingInput`]s into 128-doc compressed blocks.
///
/// Returns `(encoded_bytes, block_count, max_term_score)`.
///
/// # Errors
/// Returns [`SiltError::InvalidFormat`] if `doc_id`s are not strictly increasing,
/// `field_mask` is zero, or `field_tfs.len()` does not match `field_mask.count_ones()`.
pub fn encode_posting_list(postings: &[PostingInput]) -> Result<(Vec<u8>, u32, f64)> {
    let mut encoder = PostingListEncoder::default();
    for block in postings.chunks(BLOCK_DOCS) {
        encoder.push_block(block)?;
    }
    Ok((encoder.out, encoder.block_count, encoder.max_term_score))
}

/// Encodes a posting list block by block, so that its postings do not have to be in memory at once.
#[derive(Debug, Default)]
pub(crate) struct PostingListEncoder {
    pub(crate) out: Vec<u8>,
    pub(crate) block_count: u32,
    pub(crate) max_term_score: f64,
    prev_doc_id: Option<u32>,
    deltas: Vec<u32>,
    masks: Vec<u32>,
    tfs_minus_one: Vec<u32>,
    payload: Vec<u8>,
}

impl PostingListEncoder {
    /// Appends a `block` of [`BLOCK_DOCS`] postings, or fewer if it is the last one.
    ///
    /// # Errors
    /// See [`encode_posting_list`].
    pub(crate) fn push_block(&mut self, block: &[PostingInput]) -> Result<()> {
        self.deltas.clear();
        self.masks.clear();
        self.tfs_minus_one.clear();
        self.payload.clear();

        let mut max_tf_u32 = 0_u32;
        let mut max_block_score = 0.0_f64;
        let mut last_doc_id = DocId(0);

        for entry in block {
            let cur = entry.doc_id.as_u32();
            let delta = match self.prev_doc_id {
                None => cur,
                Some(prev) => {
                    if cur <= prev {
                        return Err(SiltError::InvalidFormat(format!(
                            "non-monotonic doc_id in posting list: {cur} after {prev}"
                        )));
                    }
                    cur.saturating_sub(prev).saturating_sub(1)
                }
            };
            self.prev_doc_id = Some(cur);
            last_doc_id = entry.doc_id;

            let expected_fields = usize::try_from(entry.field_mask.count_ones()).unwrap_or(0);
            if expected_fields == 0 || entry.field_tfs.len() != expected_fields {
                return Err(SiltError::InvalidFormat(
                    "posting field_mask set-bit count does not match field_tfs length".to_owned(),
                ));
            }

            self.deltas.push(delta);
            self.masks.push(u32::from(entry.field_mask));

            let mut total_tf = 0_u32;
            for &tf in &entry.field_tfs {
                if tf == 0 {
                    return Err(SiltError::InvalidFormat(
                        "posting field term frequency must be >= 1".to_owned(),
                    ));
                }
                total_tf = total_tf.saturating_add(tf);
                self.tfs_minus_one.push(tf.saturating_sub(1));
            }
            max_tf_u32 = max_tf_u32.max(total_tf);
            max_block_score = max_block_score.max(entry.score);
        }

        self.max_term_score = self.max_term_score.max(max_block_score);

        pack_u32_stream(&self.deltas, &mut self.payload);
        pack_u32_stream(&self.masks, &mut self.payload);
        pack_u32_stream(&self.tfs_minus_one, &mut self.payload);

        let doc_count = u16::try_from(block.len()).map_err(|_| {
            SiltError::InvalidFormat("posting block chunk exceeds u16::MAX".to_owned())
        })?;
        let max_tf = u16::try_from(max_tf_u32).unwrap_or(u16::MAX);
        let byte_len = u32::try_from(self.payload.len()).map_err(|_| {
            SiltError::InvalidFormat("posting block payload exceeds u32::MAX".to_owned())
        })?;

        let header = BlockHeader {
            last_doc_id,
            doc_count,
            max_tf,
            max_block_score: ceil_f64_to_f32(max_block_score),
            byte_len,
        };
        self.out.extend_from_slice(&header.encode());
        self.out.extend_from_slice(&self.payload);
        self.block_count = self.block_count.saturating_add(1);
        Ok(())
    }
}

/// Decodes a single compressed block payload into `out`, validating all invariants.
///
/// `prev_last_doc_id` is `None` for the first block of a posting list and `Some(last)`
/// for subsequent blocks.
///
/// # Errors
/// Returns [`SiltError::InvalidFormat`] on truncation, corrupt bit widths, overflow, or
/// mismatch against `header.last_doc_id` / `header.byte_len`.
pub fn decode_block(
    header: BlockHeader,
    payload: &[u8],
    prev_last_doc_id: Option<DocId>,
    out: &mut DecodedBlock,
) -> Result<()> {
    let start = decode_doc_ids(header, payload, prev_last_doc_id, out)?;
    decode_frequencies(header, payload, start, out)
}

/// Decodes only the [`DocId`]s of a block into `out`, and returns where in `payload` the part for
/// [`decode_frequencies`] starts.
///
/// # Errors
/// See [`decode_block`].
#[inline]
pub(crate) fn decode_doc_ids(
    header: BlockHeader,
    payload: &[u8],
    prev_last_doc_id: Option<DocId>,
    out: &mut DecodedBlock,
) -> Result<usize> {
    check_payload_len(header, payload)?;
    out.clear();
    let count = usize::from(header.doc_count);
    let consumed = unpack_u32_stream(payload, count, &mut out.raw_scratch)?;
    deltas_to_doc_ids(&mut out.raw_scratch, prev_last_doc_id, header.last_doc_id)?;
    out.doc_ids
        .extend(out.raw_scratch.iter().map(|&doc_id| DocId(doc_id)));
    Ok(consumed)
}

/// Decodes the field masks and term frequencies of the block whose [`DocId`]s are in `out` already.
///
/// # Errors
/// See [`decode_block`].
#[inline]
pub(crate) fn decode_frequencies(
    header: BlockHeader,
    payload: &[u8],
    start: usize,
    out: &mut DecodedBlock,
) -> Result<()> {
    let count = usize::from(header.doc_count);
    let truncated = |stream: &str| SiltError::InvalidFormat(format!("truncated {stream} stream"));

    // Checks are folded over the block to keep the loops free of branches.
    let rest = payload
        .get(start..)
        .ok_or_else(|| truncated("field_mask"))?;
    let mut cursor = start.saturating_add(unpack_u32_stream(rest, count, &mut out.raw_scratch)?);
    let mut all_bits = 0_u32;
    let mut has_empty_mask = false;
    let mut total_tf_entries = 0_u32;
    for &raw_mask in &out.raw_scratch {
        all_bits |= raw_mask;
        has_empty_mask |= raw_mask == 0;
        total_tf_entries = total_tf_entries.saturating_add(raw_mask.count_ones());
    }
    if all_bits > u32::from(u16::MAX) {
        return Err(SiltError::InvalidFormat(
            "field_mask value exceeds u16::MAX".to_owned(),
        ));
    }
    if has_empty_mask {
        return Err(SiltError::InvalidFormat(
            "decoded posting has zero field_mask".to_owned(),
        ));
    }
    out.field_masks.extend(
        out.raw_scratch
            .iter()
            .map(|&raw_mask| u16::try_from(raw_mask).unwrap_or(u16::MAX)),
    );

    // Stored as tf - 1
    let rest = payload.get(cursor..).ok_or_else(|| truncated("field_tf"))?;
    let tf_entries = usize::try_from(total_tf_entries).unwrap_or(usize::MAX);
    cursor = cursor.saturating_add(unpack_u32_stream(rest, tf_entries, &mut out.field_tfs)?);
    if cursor != payload.len() {
        return Err(SiltError::InvalidFormat(format!(
            "trailing bytes in posting block payload: consumed {cursor} of {}",
            payload.len()
        )));
    }
    let mut overflow = false;
    for tf in &mut out.field_tfs {
        overflow |= *tf == u32::MAX;
        *tf = tf.saturating_add(1);
    }
    if overflow {
        return Err(SiltError::InvalidFormat("field_tf overflow".to_owned()));
    }
    Ok(())
}

fn check_payload_len(header: BlockHeader, payload: &[u8]) -> Result<()> {
    if usize::try_from(header.byte_len).is_ok_and(|expected| expected == payload.len()) {
        return Ok(());
    }
    Err(SiltError::InvalidFormat(format!(
        "block payload length mismatch: got {}, expected {}",
        payload.len(),
        header.byte_len
    )))
}

/// Reads the first [`DocId`] of a posting list from the payload of its first block without decoding
/// the rest. [`decode_block`] validates the block before any of its postings are scored.
///
/// # Errors
/// Returns [`SiltError::InvalidFormat`] on truncation or a corrupt bit width.
pub(crate) fn first_doc_id(payload: &[u8]) -> Result<DocId> {
    let truncated = || SiltError::InvalidFormat("truncated doc_id stream".to_owned());
    let (&bit_width, packed) = payload.split_first().ok_or_else(truncated)?;
    if bit_width > 32 {
        return Err(SiltError::InvalidFormat(format!(
            "invalid bitpack width: {bit_width} (max 32)"
        )));
    }
    let mut value = 0_u64;
    for (idx, shift) in (0..u32::from(bit_width)).step_by(8).enumerate() {
        let byte = packed.get(idx).copied().ok_or_else(truncated)?;
        value |= u64::from(byte) << shift;
    }
    let mask = (1_u64 << u32::from(bit_width)).saturating_sub(1);
    Ok(DocId(u32::try_from(value & mask).unwrap_or(0)))
}

/// Decodes only the [`DocId`] stream from a compressed posting block (skipping `field_masks` and
/// `field_tfs`), appending decoded `u32` doc IDs into `out_doc_ids`.
///
/// # Errors
/// Returns [`SiltError::InvalidFormat`] on truncation, corrupt bit widths, overflow, or
/// mismatch against `header.last_doc_id`.
pub fn decode_block_doc_ids(
    header: BlockHeader,
    payload: &[u8],
    prev_last_doc_id: Option<DocId>,
    raw_scratch: &mut Vec<u32>,
    out_doc_ids: &mut Vec<u32>,
) -> Result<()> {
    check_payload_len(header, payload)?;

    // Most terms of a large vocabulary occur in one document only.
    if header.doc_count == 1 && prev_last_doc_id.is_none() {
        if first_doc_id(payload)? != header.last_doc_id {
            return Err(last_doc_id_mismatch());
        }
        out_doc_ids.push(header.last_doc_id.as_u32());
        return Ok(());
    }

    let count = usize::from(header.doc_count);
    let _consumed = unpack_u32_stream(payload, count, raw_scratch)?;
    deltas_to_doc_ids(raw_scratch, prev_last_doc_id, header.last_doc_id)?;
    out_doc_ids.extend_from_slice(raw_scratch);
    Ok(())
}

/// Replaces document id deltas with the ids they encode, which have to end at `last_doc_id`.
fn deltas_to_doc_ids(
    values: &mut [u32],
    prev_last_doc_id: Option<DocId>,
    last_doc_id: DocId,
) -> Result<()> {
    let mut next_min =
        prev_last_doc_id.map_or(0, |last| u64::from(last.as_u32()).saturating_add(1));
    // Sums inside a group do not wait for the one before it, so the processor can overlap them.
    let (groups, rest) = values.as_chunks_mut::<4>();
    for group in groups {
        let [first, second, third, fourth] = group.map(|delta| u64::from(delta).wrapping_add(1));
        let second = first.wrapping_add(second);
        let third_and_fourth = third.wrapping_add(fourth);
        let ends = [
            first,
            second,
            second.wrapping_add(third),
            second.wrapping_add(third_and_fourth),
        ];
        let base = next_min.wrapping_sub(1);
        *group = ends.map(|end| masked_u32(base.wrapping_add(end), u64::from(u32::MAX)));
        next_min = next_min.wrapping_add(second.wrapping_add(third_and_fourth));
    }
    for value in rest {
        let doc_id = next_min.wrapping_add(u64::from(*value));
        next_min = doc_id.wrapping_add(1);
        *value = masked_u32(doc_id, u64::from(u32::MAX));
    }
    // Ids only grow, so a correct last id proves that none of them left the `u32` range.
    let expected = u64::from(last_doc_id.as_u32()).saturating_add(1);
    if values.is_empty() || next_min != expected {
        return Err(last_doc_id_mismatch());
    }
    Ok(())
}

fn last_doc_id_mismatch() -> SiltError {
    SiltError::InvalidFormat("decoded block last_doc_id does not match block header".to_owned())
}

/// Decodes [`DocId`]s from a compressed posting block whose `field_mask` intersects
/// `allowed_field_mask`, skipping `field_tfs` decoding completely.
///
/// When `allowed_field_mask == u16::MAX`, falls back to [`decode_block_doc_ids`] directly.
///
/// # Errors
/// Returns [`SiltError::InvalidFormat`] on truncation, corrupt bit widths, or overflow.
pub fn decode_block_doc_ids_masked(
    header: BlockHeader,
    payload: &[u8],
    prev_last_doc_id: Option<DocId>,
    allowed_field_mask: u16,
    raw_scratch: &mut Vec<u32>,
    mask_scratch: &mut Vec<u32>,
    out_doc_ids: &mut Vec<u32>,
) -> Result<()> {
    if allowed_field_mask == u16::MAX {
        return decode_block_doc_ids(header, payload, prev_last_doc_id, raw_scratch, out_doc_ids);
    }
    if allowed_field_mask == 0 {
        return Ok(());
    }

    check_payload_len(header, payload)?;

    let count = usize::from(header.doc_count);
    let consumed = unpack_u32_stream(payload, count, raw_scratch)?;
    let _mask_consumed = unpack_u32_stream(
        payload
            .get(consumed..)
            .ok_or_else(|| SiltError::InvalidFormat("truncated field_mask stream".to_owned()))?,
        count,
        mask_scratch,
    )?;

    deltas_to_doc_ids(raw_scratch, prev_last_doc_id, header.last_doc_id)?;

    out_doc_ids.reserve(count);
    for (&doc_id, &raw_mask) in raw_scratch.iter().zip(mask_scratch.iter()) {
        let mask = u16::try_from(raw_mask).map_err(|_| {
            SiltError::InvalidFormat("field_mask value exceeds u16::MAX".to_owned())
        })?;
        if (mask & allowed_field_mask) != 0 {
            out_doc_ids.push(doc_id);
        }
    }
    Ok(())
}

/// Bitpacks `values` into `out`, prefixed by a 1-byte `bit_width` (`0..=32`).
pub(crate) fn pack_u32_stream(values: &[u32], out: &mut Vec<u8>) {
    let max_val = values.iter().copied().max().unwrap_or(0);
    let bit_width_u32 = 32_u32.saturating_sub(max_val.leading_zeros());
    let bit_width = u8::try_from(bit_width_u32).unwrap_or(32);
    out.push(bit_width);

    if bit_width == 0 || values.is_empty() {
        return;
    }

    let mut acc = 0_u64;
    let mut acc_bits = 0_u32;

    for &val in values {
        acc |= u64::from(val) << acc_bits;
        acc_bits = acc_bits.saturating_add(u32::from(bit_width));
        while acc_bits >= 8 {
            out.push((acc & 0xFF) as u8);
            acc >>= 8;
            acc_bits = acc_bits.saturating_sub(8);
        }
    }

    if acc_bits > 0 {
        out.push((acc & 0xFF) as u8);
    }
}

/// Values that [`PackedU32s::read_block`] reads at once.
pub(crate) const PACKED_BLOCK_LEN: usize = 128;

/// Bitpacked `u32` values that are unpacked where they are needed.
#[derive(Debug, Clone, Copy)]
pub(crate) struct PackedU32s<'a> {
    packed: &'a [u8],
    bit_width: u8,
}

impl<'a> PackedU32s<'a> {
    /// Splits a stream of `count` values written by [`pack_u32_stream`] off the front of `input`.
    pub(crate) fn split_from(input: &'a [u8], count: usize) -> Result<(Self, &'a [u8])> {
        let Some((&bit_width, body)) = input.split_first() else {
            return Err(SiltError::InvalidFormat(
                "unexpected EOF reading bitpacked stream width".to_owned(),
            ));
        };
        if bit_width > 32 {
            return Err(SiltError::InvalidFormat(format!(
                "invalid bitpack width: {bit_width} (max 32)"
            )));
        }
        let total_bits = count.checked_mul(usize::from(bit_width)).ok_or_else(|| {
            SiltError::InvalidFormat("bitpacked stream bit-length overflow".to_owned())
        })?;
        let (packed, rest) = body
            .split_at_checked(total_bits.div_ceil(8))
            .ok_or_else(|| SiltError::InvalidFormat("truncated bitpacked stream".to_owned()))?;
        Ok((Self { packed, bit_width }, rest))
    }

    /// Returns `true` when every value is zero. Such a stream takes no space, so its length is the only
    /// one that the size of the file does not limit.
    pub(crate) const fn is_all_zero(self) -> bool {
        self.bit_width == 0
    }

    /// Fills `out` with the values of block `block`, where all blocks are [`PACKED_BLOCK_LEN`] long.
    pub(crate) fn read_block(self, block: usize, out: &mut [u32]) {
        // The length is a multiple of eight, so every block starts at a whole byte.
        let block_bytes = usize::from(self.bit_width).saturating_mul(PACKED_BLOCK_LEN / 8);
        let start = block.saturating_mul(block_bytes);
        unpack(self.packed.get(start..).unwrap_or(&[]), self.bit_width, out);
    }

    /// Adds up the first `count` values.
    pub(crate) fn sum(self, count: usize) -> u64 {
        if self.is_all_zero() {
            return 0;
        }
        let mut values = [0_u32; PACKED_BLOCK_LEN];
        let mut total = 0_u64;
        let mut left = count;
        for block in 0..count.div_ceil(PACKED_BLOCK_LEN) {
            let values = values
                .get_mut(..left.min(PACKED_BLOCK_LEN))
                .unwrap_or(&mut []);
            self.read_block(block, values);
            total = values.iter().fold(total, |total, &value| {
                total.saturating_add(u64::from(value))
            });
            left = left.saturating_sub(PACKED_BLOCK_LEN);
        }
        total
    }

    /// Returns the value at `idx`, or an arbitrary one past the end.
    #[inline]
    pub(crate) fn get(self, idx: usize) -> u32 {
        let mask = (1_u64 << self.bit_width).saturating_sub(1);
        let bit = idx.saturating_mul(usize::from(self.bit_width));
        masked_u32(load_u64_padded(self.packed, bit >> 3) >> (bit & 7), mask)
    }
}

/// Unpacks `count` bitpacked `u32` values from `input` into `out`, returning bytes consumed.
pub(crate) fn unpack_u32_stream(input: &[u8], count: usize, out: &mut Vec<u32>) -> Result<usize> {
    out.clear();
    let Some(&bit_width) = input.first() else {
        return Err(SiltError::InvalidFormat(
            "unexpected EOF reading bitpacked stream width".to_owned(),
        ));
    };
    if bit_width > 32 {
        return Err(SiltError::InvalidFormat(format!(
            "invalid bitpack width: {bit_width} (max 32)"
        )));
    }
    if bit_width == 0 {
        out.resize(count, 0);
        return Ok(1);
    }

    let total_bits = count.checked_mul(usize::from(bit_width)).ok_or_else(|| {
        SiltError::InvalidFormat("bitpacked stream bit-length overflow".to_owned())
    })?;
    let payload_bytes = total_bits.saturating_add(7) / 8;
    let total_bytes = 1_usize.checked_add(payload_bytes).ok_or_else(|| {
        SiltError::InvalidFormat("bitpacked stream byte-length overflow".to_owned())
    })?;

    let packed = input
        .get(1..total_bytes)
        .ok_or_else(|| SiltError::InvalidFormat("truncated bitpacked stream".to_owned()))?;

    out.resize(count, 0);
    unpack(packed, bit_width, out);
    Ok(total_bytes)
}

/// Fills `out` with the first values of `packed`.
fn unpack(packed: &[u8], bit_width: u8, out: &mut [u32]) {
    match bit_width {
        0 => out.fill(0),
        1 => unpack_groups::<1>(packed, out),
        2 => unpack_groups::<2>(packed, out),
        3 => unpack_groups::<3>(packed, out),
        4 => unpack_groups::<4>(packed, out),
        5 => unpack_groups::<5>(packed, out),
        6 => unpack_groups::<6>(packed, out),
        7 => unpack_groups::<7>(packed, out),
        8 => unpack_groups::<8>(packed, out),
        9 => unpack_wide_groups::<9>(packed, out),
        10 => unpack_wide_groups::<10>(packed, out),
        11 => unpack_wide_groups::<11>(packed, out),
        12 => unpack_wide_groups::<12>(packed, out),
        13 => unpack_wide_groups::<13>(packed, out),
        14 => unpack_wide_groups::<14>(packed, out),
        15 => unpack_wide_groups::<15>(packed, out),
        16 => unpack_wide_groups::<16>(packed, out),
        17 => unpack_wide_groups::<17>(packed, out),
        18 => unpack_wide_groups::<18>(packed, out),
        19 => unpack_wide_groups::<19>(packed, out),
        20 => unpack_wide_groups::<20>(packed, out),
        _ => unpack_each(packed, bit_width, out),
    }
}

/// Unpacks values of at most eight bits. Eight of them span exactly `WIDTH` bytes, so one 64-bit load
/// covers a group, and a width known at compile time lets the shifts be vectorized.
fn unpack_groups<const WIDTH: usize>(packed: &[u8], out: &mut [u32]) {
    let mask = (1_u64 << WIDTH).saturating_sub(1);
    let (groups, rest) = out.as_chunks_mut::<8>();
    let mut offset = 0_usize;
    for slots in groups {
        let word = load_u64_padded(packed, offset);
        for (idx, slot) in slots.iter_mut().enumerate() {
            *slot = masked_u32(word >> idx.saturating_mul(WIDTH), mask);
        }
        offset = offset.saturating_add(WIDTH);
    }
    let word = load_u64_padded(packed, offset);
    for (idx, slot) in rest.iter_mut().enumerate() {
        *slot = masked_u32(word >> idx.saturating_mul(WIDTH), mask);
    }
}

/// Unpacks values of more than eight bits, of which a 64-bit load covers one at least. Eight of them span
/// exactly `WIDTH` bytes, so that a width known at compile time leaves no shift or offset to calculate.
fn unpack_wide_groups<const WIDTH: usize>(packed: &[u8], out: &mut [u32]) {
    /// Bytes that the loads for a group of the widest values reach into.
    const GROUP_BYTES: usize = 40;

    let mask = (1_u64 << WIDTH).saturating_sub(1);
    let bit_width = u8::try_from(WIDTH).unwrap_or(u8::MAX);
    let (groups, rest) = out.as_chunks_mut::<8>();
    let mut packed = packed;
    for slots in groups {
        if let Some(bytes) = packed.first_chunk::<GROUP_BYTES>() {
            for (idx, slot) in slots.iter_mut().enumerate() {
                let bit = idx.saturating_mul(WIDTH);
                *slot = masked_u32(load_u64_padded(bytes, bit >> 3) >> (bit & 7), mask);
            }
        } else {
            // The end of the stream is too short for whole loads.
            unpack_each(packed, bit_width, slots);
        }
        packed = packed.get(WIDTH..).unwrap_or(&[]);
    }
    unpack_each(packed, bit_width, rest);
}

/// Unpacks values of any width up to 32 bits, one at a time.
fn unpack_each(packed: &[u8], bit_width: u8, out: &mut [u32]) {
    let width = usize::from(bit_width);
    let mask = u64::MAX >> 64_u32.saturating_sub(u32::from(bit_width));
    for (idx, slot) in out.iter_mut().enumerate() {
        let bit = idx.saturating_mul(width);
        *slot = masked_u32(load_u64_padded(packed, bit >> 3) >> (bit & 7), mask);
    }
}

/// Loads eight Little-Endian bytes at `offset`, reading bytes past the end as zero.
#[inline]
fn load_u64_padded(bytes: &[u8], offset: usize) -> u64 {
    let rest = bytes.get(offset..).unwrap_or(&[]);
    if let Some(chunk) = rest.first_chunk::<8>() {
        return u64::from_le_bytes(*chunk);
    }
    let mut padded = [0_u8; 8];
    for (slot, byte) in padded.iter_mut().zip(rest) {
        *slot = *byte;
    }
    u64::from_le_bytes(padded)
}

#[inline]
#[expect(
    clippy::cast_possible_truncation,
    reason = "bitpack widths are at most 32, so the masked value always fits u32"
)]
const fn masked_u32(word: u64, mask: u64) -> u32 {
    (word & mask) as u32
}

fn ceil_f64_to_f32(score: f64) -> f32 {
    if !score.is_finite() || score <= 0.0 {
        return 0.0;
    }
    #[expect(
        clippy::cast_possible_truncation,
        reason = "max_block_score is an f32 upper bound bumped upward via next_up if rounding down occurred"
    )]
    let approx = score as f32;
    if f64::from(approx) < score {
        approx.next_up()
    } else {
        approx
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn encodes_and_decodes_multi_block_posting_list() {
        let mut inputs = Vec::new();
        for idx in 0_u32..300 {
            let doc_id = DocId(idx.saturating_mul(3).saturating_add(idx % 2));
            let (mask, tfs) = if idx % 5 == 0 {
                (0b101_u16, vec![2, 3])
            } else {
                (0b001_u16, vec![1])
            };
            inputs.push(PostingInput {
                doc_id,
                field_mask: mask,
                field_tfs: tfs,
                score: f64::from(idx).mul_add(0.1, 1.0),
            });
        }

        let (bytes, block_count, max_score) = encode_posting_list(&inputs).unwrap();
        assert_eq!(block_count, 3);
        assert!(max_score > 30.0);

        let mut cursor = 0_usize;
        let mut prev_last = None;
        let mut decoded = DecodedBlock::default();
        let mut reconstructed = Vec::new();

        for _ in 0..block_count {
            let header = BlockHeader::decode(&bytes[cursor..]).unwrap();
            cursor += BLOCK_HEADER_SIZE;
            let len = usize::try_from(header.byte_len).unwrap();
            decode_block(
                header,
                &bytes[cursor..cursor + len],
                prev_last,
                &mut decoded,
            )
            .unwrap();
            cursor += len;
            prev_last = Some(header.last_doc_id);

            let mut tf_cursor = 0_usize;
            for (&doc_id, &mask) in decoded.doc_ids.iter().zip(decoded.field_masks.iter()) {
                let n = usize::try_from(mask.count_ones()).unwrap();
                let tfs = decoded.field_tfs[tf_cursor..tf_cursor + n].to_vec();
                tf_cursor += n;
                reconstructed.push((doc_id, mask, tfs));
            }
        }
        assert_eq!(cursor, bytes.len());
        assert_eq!(reconstructed.len(), inputs.len());
        for (got, expected) in reconstructed.iter().zip(inputs.iter()) {
            assert_eq!(got.0, expected.doc_id);
            assert_eq!(got.1, expected.field_mask);
            assert_eq!(got.2, expected.field_tfs);
        }
    }

    #[test]
    fn first_doc_id_agrees_with_full_decoding_at_every_bit_width() {
        for bits in 0_u32..=32 {
            let first = u32::try_from((1_u64 << bits) - 1).unwrap();
            let first = DocId(first.min(u32::MAX - 1));
            let posting = |doc_id: DocId| PostingInput {
                doc_id,
                field_mask: 1,
                field_tfs: vec![1],
                score: 1.0,
            };
            let (bytes, _, _) =
                encode_posting_list(&[posting(first), posting(DocId(first.as_u32() + 1))]).unwrap();
            let header = BlockHeader::decode(&bytes).unwrap();
            let payload = &bytes[BLOCK_HEADER_SIZE..];
            let mut decoded = DecodedBlock::default();
            decode_block(header, payload, None, &mut decoded).unwrap();
            assert_eq!(first_doc_id(payload).unwrap(), decoded.doc_ids[0], "{bits}");
        }
        assert!(first_doc_id(&[]).is_err());
        assert!(first_doc_id(&[33, 0, 0, 0, 0, 0]).is_err());
        assert!(first_doc_id(&[9, 0]).is_err());
    }

    #[test]
    fn rejects_corrupt_bit_width_and_truncation() {
        let header = BlockHeader {
            last_doc_id: DocId(0),
            doc_count: 1,
            max_tf: 1,
            max_block_score: 1.0,
            byte_len: 3,
        };
        let mut decoded = DecodedBlock::default();
        assert!(decode_block(header, &[33, 0, 0], None, &mut decoded).is_err());
        assert!(decode_block(header, &[0, 0], None, &mut decoded).is_err());
    }

    #[test]
    fn unpacking_inverts_packing_at_every_width_and_length() {
        let mut seed = 0x9E37_79B9_u32;
        let mut unpacked = Vec::new();
        for width in 0_u32..=32 {
            for len in [1_usize, 7, 8, 9, 63, 127, 128] {
                let values: Vec<u32> = (0..len)
                    .map(|idx| {
                        seed = seed.wrapping_mul(1_664_525).wrapping_add(1_013_904_223);
                        // The first value uses all bits, so the stream gets exactly this width.
                        let bits = if idx == 0 { u32::MAX } else { seed };
                        bits.checked_shr(32 - width).unwrap_or(0)
                    })
                    .collect();
                let mut packed = Vec::new();
                pack_u32_stream(&values, &mut packed);
                assert_eq!(u32::from(packed[0]), width);
                let consumed = unpack_u32_stream(&packed, len, &mut unpacked).unwrap();
                assert_eq!(consumed, packed.len());
                assert_eq!(unpacked, values, "width {width} length {len}");

                packed.push(0xFF);
                unpack_u32_stream(&packed, len, &mut unpacked).unwrap();
                assert_eq!(unpacked, values, "following bytes must not leak in");
                if width > 0 {
                    let short = &packed[..packed.len() - 2];
                    assert!(unpack_u32_stream(short, len, &mut unpacked).is_err());
                }
            }
        }
    }

    #[test]
    fn packed_blocks_and_sums_agree_with_single_values() {
        for width in [0_u32, 1, 3, 8, 9, 17, 32] {
            for len in [0_usize, 1, 127, 128, 129, 300] {
                let mut seed = 0x9E37_79B9_u32;
                let mut values: Vec<u32> = (0..len)
                    .map(|_| {
                        seed = seed.wrapping_mul(1_664_525).wrapping_add(1_013_904_223);
                        seed.checked_shr(32 - width).unwrap_or(0)
                    })
                    .collect();
                if let Some(first) = values.first_mut() {
                    *first = u32::MAX.checked_shr(32 - width).unwrap_or(0);
                }
                let mut bytes = Vec::new();
                pack_u32_stream(&values, &mut bytes);
                let (packed, rest) = PackedU32s::split_from(&bytes, len).unwrap();
                assert_eq!(rest, b"");
                let single: Vec<u32> = (0..len).map(|idx| packed.get(idx)).collect();
                assert_eq!(single, values);
                assert_eq!(
                    packed.sum(len),
                    values.iter().map(|&v| u64::from(v)).sum::<u64>()
                );
                for (block, expected) in values.chunks(PACKED_BLOCK_LEN).enumerate() {
                    let mut found = vec![0; expected.len()];
                    packed.read_block(block, &mut found);
                    assert_eq!(found, expected, "width {width} length {len}");
                }
            }
        }
    }

    #[test]
    fn deltas_become_doc_ids_at_every_length() {
        for len in 1_u32..=13 {
            for previous in [None, Some(DocId(41))] {
                let mut deltas: Vec<u32> = (0..len).map(|idx| idx * idx % 7).collect();
                let mut next = previous.map_or(0, |last| last.as_u32() + 1);
                let expected: Vec<u32> = deltas
                    .iter()
                    .map(|delta| {
                        let doc_id = next + delta;
                        next = doc_id + 1;
                        doc_id
                    })
                    .collect();
                let mut values = deltas.clone();
                deltas_to_doc_ids(&mut values, previous, DocId(next - 1)).unwrap();
                assert_eq!(values, expected);
                let too_far = DocId(next);
                assert!(deltas_to_doc_ids(&mut deltas, previous, too_far).is_err());
            }
        }
    }

    #[test]
    fn doc_ids_beyond_the_u32_range_are_rejected() {
        let last = DocId(u32::MAX);
        assert!(deltas_to_doc_ids(&mut [0], Some(DocId(u32::MAX - 1)), last).is_ok());
        assert!(deltas_to_doc_ids(&mut [1], Some(DocId(u32::MAX - 1)), last).is_err());
        assert!(deltas_to_doc_ids(&mut [u32::MAX, 5], None, last).is_err());
        assert!(deltas_to_doc_ids(&mut [u32::MAX, 0, u32::MAX, 1, 0], None, last).is_err());
        assert!(deltas_to_doc_ids(&mut [], Some(last), last).is_err());
    }
}
