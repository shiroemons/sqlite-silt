#![forbid(unsafe_code)]
//! `.silt` v1 binary format layout, section TOC, CRC32C checksums, and metadata schema.
//!
//! All multi-byte integers and IEEE-754 floats are encoded in Little-Endian byte order,
//! and every section starts at an 8-byte aligned file offset (`docs/format-spec.md`).

use std::collections::BTreeMap;

use serde::{Deserialize, Serialize};
use serde_json::Value;

use crate::error::{Result, SiltError};
use crate::infix::InfixScripts;
use crate::merchandising::{BoostNorm, MerchandisingRule};
use crate::query::SearchPolicy;
use crate::types::{ByteOffset, FieldId, write_slice};
use crate::{FOOTER_MAGIC, FOOTER_SIZE, FORMAT_MAGIC, FORMAT_MAJOR, FORMAT_MINOR, HEADER_SIZE};

pub mod terms;

/// Fixed byte size of a single TOC entry (`section_kind`, `crc32c`, `offset`, `len`).
pub const TOC_ENTRY_SIZE: usize = 24;

/// 通常の [`SectionKind::TermTable`] で 1 語が占めるバイト数。
pub const TERM_ENTRY_SIZE: usize = 24;

/// Reserved Fast Field column name storing external `i64` document IDs.
pub const EXTERNAL_ID_COLUMN: &str = "__external_id";

/// Castagnoli CRC32C reversed polynomial (`x^32 + x^28 + ... + 1`).
const CRC32C_POLY: u32 = 0x82F6_3B78;

/// Precomputed 256-entry lookup table for Castagnoli CRC32C.
const CRC32C_TABLE: [u32; 256] = build_crc32c_table();

const fn build_crc32c_table() -> [u32; 256] {
    let mut table = [0_u32; 256];
    let mut idx = 0_usize;
    while idx < 256 {
        #[expect(
            clippy::cast_possible_truncation,
            reason = "idx is strictly in 0..256 so casting to u32 never truncates"
        )]
        let mut crc = idx as u32;
        let mut bit = 0_u8;
        while bit < 8 {
            if (crc & 1) != 0 {
                crc = (crc >> 1) ^ CRC32C_POLY;
            } else {
                crc >>= 1;
            }
            bit = bit.saturating_add(1);
        }
        #[expect(
            clippy::indexing_slicing,
            reason = "const CRC32C table initialization with loop invariant idx < 256"
        )]
        {
            table[idx] = crc;
        }
        idx = idx.saturating_add(1);
    }
    table
}

/// Computes the Castagnoli CRC32C checksum of `data`.
#[must_use]
pub fn crc32c(data: &[u8]) -> u32 {
    crc32c_update(0, data)
}

/// Tables for checksumming [`CRC_LANES`] bytes per step; entry `k` advances a byte by `k` more bytes.
static CRC32C_LANES: [[u32; 256]; CRC_LANES] = build_crc32c_lanes();

/// Bytes folded into the checksum per step.
const CRC_LANES: usize = 16;

const fn build_crc32c_lanes() -> [[u32; 256]; CRC_LANES] {
    let mut lanes = [CRC32C_TABLE; CRC_LANES];
    let mut lane = 1_usize;
    while lane < CRC_LANES {
        let mut idx = 0_usize;
        while idx < 256 {
            #[expect(
                clippy::indexing_slicing,
                reason = "const table initialization with loop invariants lane < CRC_LANES and idx < 256"
            )]
            {
                let prev = lanes[lane.saturating_sub(1)][idx];
                lanes[lane][idx] = (prev >> 8) ^ CRC32C_TABLE[(prev & 0xFF) as usize];
            }
            idx = idx.saturating_add(1);
        }
        lane = lane.saturating_add(1);
    }
    lanes
}

/// Updates an existing Castagnoli CRC32C checksum with additional `data`.
#[must_use]
pub fn crc32c_update(prev_crc: u32, data: &[u8]) -> u32 {
    let mut crc = !prev_crc;
    let (steps, tail) = data.as_chunks::<CRC_LANES>();
    for step in steps {
        let mut mixed = *step;
        for (byte, prev) in mixed.iter_mut().zip(crc.to_le_bytes()) {
            *byte ^= prev;
        }
        crc = CRC32C_LANES
            .iter()
            .rev()
            .zip(mixed)
            .fold(0, |acc, (lane, byte)| {
                acc ^ lane.get(usize::from(byte)).copied().unwrap_or(0)
            });
    }
    for &byte in tail {
        let idx = usize::from(((crc ^ u32::from(byte)) & 0xFF) as u8);
        let entry = CRC32C_TABLE.get(idx).copied().unwrap_or(0);
        crc = (crc >> 8) ^ entry;
    }
    !crc
}

/// Computes a deterministic 128-bit schema fingerprint over canonical metadata JSON bytes.
#[must_use]
pub fn compute_schema_hash(metadata_json: &[u8]) -> [u8; 16] {
    let mut states = [*b"SLT0", *b"SLT1", *b"SLT2", *b"SLT3"].map(|seed| !crc32c(&seed));
    let (steps, tail) = metadata_json.as_chunks::<CRC_LANES>();
    for step in steps {
        // Only the first four bytes mix with the previous CRC. The remaining
        // twelve table lookups are identical for all four v1 seeds.
        let lanes = CRC32C_LANES.iter().rev().zip(step);
        let shared = lanes
            .clone()
            .skip(size_of::<u32>())
            .fold(0, |acc, (lane, &byte)| {
                acc ^ lane.get(usize::from(byte)).copied().unwrap_or(0)
            });
        for state in &mut states {
            *state = lanes.clone().zip(state.to_le_bytes()).fold(
                shared,
                |acc, ((lane, &byte), prev)| {
                    acc ^ lane.get(usize::from(byte ^ prev)).copied().unwrap_or(0)
                },
            );
        }
    }
    let mut out = [0_u8; 16];
    for (dest, state) in out.as_chunks_mut::<4>().0.iter_mut().zip(states) {
        *dest = crc32c_update(!state, tail).to_le_bytes();
    }
    out
}

/// Rounds `offset` up to the next 8-byte boundary, returning `None` on overflow.
#[must_use]
pub const fn align_up_8(offset: u64) -> Option<u64> {
    match offset.checked_add(7) {
        Some(added) => Some(added & !7_u64),
        None => None,
    }
}

/// Returns the Fast Field column name storing document token lengths for `field_id`.
#[must_use]
pub fn field_length_column_name(field_id: FieldId) -> String {
    format!("__dl_{}", field_id.as_u16())
}

/// Quantizes a non-negative BM25F score into an upper-bound `u16` (`score * 256`, ceiling).
#[must_use]
pub fn quantize_max_score_q16(score: f64) -> u16 {
    if !score.is_finite() || score <= 0.0 {
        return 0;
    }
    let scaled = (score * 256.0).ceil();
    if scaled >= f64::from(u16::MAX) {
        return u16::MAX;
    }
    #[expect(
        clippy::cast_possible_truncation,
        clippy::cast_sign_loss,
        reason = "scaled is finite, non-negative, and strictly clamped below u16::MAX"
    )]
    let q = scaled as u16;
    q
}

/// Section kind identifiers stored in the `.silt` TOC.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash, Serialize, Deserialize)]
#[repr(u32)]
pub enum SectionKind {
    /// Canonical JSON metadata & schema section.
    Metadata = 1,
    /// FST vocabulary mapping normalized UTF-8 terms to `TermId`.
    Vocabulary = 2,
    /// Fixed-width array indexed by `TermId`.
    TermTable = 3,
    /// 128-doc block-compressed posting lists.
    Postings = 4,
    /// Serialized Roaring Bitmap facet directory and payloads.
    RoaringFacets = 5,
    /// Columnar dense Fast Fields indexed by `DocId`.
    FastFields = 6,
    /// Optional stored document fields for attribute retrieval and highlighting.
    StoredDocs = 7,
    /// Optional per-term positional postings for exact `"phrase"` search (`advancedSyntax`).
    Positions = 8,
    /// Optional suffix dictionary for matching inside kana compounds (`カップ` -> `マグカップ`) and
    /// ASCII words (`book` -> `macbook`).
    KanaInfix = 9,
    /// Optional stored document fields in LZ4 blocks; replaces `StoredDocs` when compression is on.
    CompressedStoredDocs = 10,
    /// Optional map from field and ASCII trigram to vocabulary term IDs.
    AsciiSubstring = 11,
    /// 短い転置リストが多い語彙向けの固定長表。通常の語の表と排他。
    CompactTermTable = 12,
    /// 宣言型を保ったまま、整数を列ごとに幅を選んで格納する。通常の数値列と排他。
    CompactFastFields = 13,
}

// Leave the full scan to explicit verification so opening only needs to check the boundaries.
pub(crate) fn verify_offsets(kind: SectionKind, section: &[u8], count: u32) -> Result<()> {
    let table_len = usize::try_from(count)
        .ok()
        .and_then(|n| n.checked_add(1))
        .and_then(|n| n.checked_mul(8))
        .ok_or_else(|| SiltError::InvalidFormat(format!("{kind:?} offset table too large")))?;
    let (table, payload) = section
        .split_at_checked(table_len)
        .ok_or_else(|| SiltError::InvalidFormat(format!("{kind:?} offset table truncated")))?;
    let mut previous = 0;
    for (index, raw) in table.as_chunks::<8>().0.iter().enumerate() {
        let offset = usize::try_from(u64::from_le_bytes(*raw))
            .map_err(|_| SiltError::InvalidFormat(format!("{kind:?} offset {index} too large")))?;
        if (index == 0 && offset != 0) || offset < previous || offset > payload.len() {
            return Err(SiltError::InvalidFormat(format!(
                "{kind:?} offset {index} invalid: {offset} after {previous}, payload length {}",
                payload.len()
            )));
        }
        previous = offset;
    }
    if previous != payload.len() {
        return Err(SiltError::InvalidFormat(format!(
            "{kind:?} offsets do not cover the payload"
        )));
    }
    Ok(())
}

impl SectionKind {
    /// Decodes a raw `u32` section tag into a [`SectionKind`].
    ///
    /// # Errors
    /// Returns [`SiltError::InvalidFormat`] if `raw` does not match a known v1 section kind.
    pub fn from_u32(raw: u32) -> Result<Self> {
        match raw {
            1 => Ok(Self::Metadata),
            2 => Ok(Self::Vocabulary),
            3 => Ok(Self::TermTable),
            4 => Ok(Self::Postings),
            5 => Ok(Self::RoaringFacets),
            6 => Ok(Self::FastFields),
            7 => Ok(Self::StoredDocs),
            8 => Ok(Self::Positions),
            9 => Ok(Self::KanaInfix),
            10 => Ok(Self::CompressedStoredDocs),
            11 => Ok(Self::AsciiSubstring),
            12 => Ok(Self::CompactTermTable),
            13 => Ok(Self::CompactFastFields),
            other => Err(SiltError::InvalidFormat(format!(
                "unknown TOC section kind: {other}"
            ))),
        }
    }

    /// Returns the raw `u32` tag for binary encoding.
    #[must_use]
    pub const fn as_u32(self) -> u32 {
        self as u32
    }
}

/// Decoded 64-byte `.silt` v1 file header.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct FileHeader {
    /// Format major version (must be `1`).
    pub format_major: u16,
    /// Format minor version (`0` in v1.0).
    pub format_minor: u16,
    /// Reserved flags (must be `0` in v1).
    pub flags: u32,
    /// Total number of indexed documents (`DocId` in `0..doc_count`).
    pub doc_count: u32,
    /// Total number of unique vocabulary terms (`TermId` in `0..term_count`).
    pub term_count: u32,
    /// 8-byte aligned byte offset of the TOC section.
    pub toc_offset: ByteOffset,
    /// Byte length of the TOC section.
    pub toc_len: u64,
    /// 128-bit fingerprint of canonical metadata JSON.
    pub schema_hash: [u8; 16],
    /// Reserved field (must be `0` in v1).
    pub reserved: u32,
    /// CRC32C of header bytes `0..60`.
    pub header_crc32c: u32,
}

impl FileHeader {
    /// Constructs a v1.0 header and computes `header_crc32c` automatically.
    #[must_use]
    pub fn new_v1(
        doc_count: u32,
        term_count: u32,
        toc_offset: ByteOffset,
        toc_len: u64,
        schema_hash: [u8; 16],
    ) -> Self {
        let mut header = Self {
            format_major: FORMAT_MAJOR,
            format_minor: FORMAT_MINOR,
            flags: 0,
            doc_count,
            term_count,
            toc_offset,
            toc_len,
            schema_hash,
            reserved: 0,
            header_crc32c: 0,
        };
        let encoded = header.encode();
        let crc_bytes = encoded.get(60..64).unwrap_or(&[0; 4]);
        header.header_crc32c = read_u32_le(crc_bytes, 0).unwrap_or(0);
        header
    }

    /// Encodes the header into its fixed 64-byte Little-Endian representation,
    /// recomputing `header_crc32c` over bytes `0..60`.
    #[must_use]
    pub fn encode(&self) -> [u8; HEADER_SIZE] {
        let mut buf = [0_u8; HEADER_SIZE];
        write_slice(&mut buf, 0, &FORMAT_MAGIC);
        write_slice(&mut buf, 8, &self.format_major.to_le_bytes());
        write_slice(&mut buf, 10, &self.format_minor.to_le_bytes());
        write_slice(&mut buf, 12, &self.flags.to_le_bytes());
        write_slice(&mut buf, 16, &self.doc_count.to_le_bytes());
        write_slice(&mut buf, 20, &self.term_count.to_le_bytes());
        write_slice(&mut buf, 24, &self.toc_offset.as_u64().to_le_bytes());
        write_slice(&mut buf, 32, &self.toc_len.to_le_bytes());
        write_slice(&mut buf, 40, &self.schema_hash);
        write_slice(&mut buf, 56, &self.reserved.to_le_bytes());
        let crc = crc32c(buf.get(0..60).unwrap_or(&[]));
        write_slice(&mut buf, 60, &crc.to_le_bytes());
        buf
    }

    /// Decodes and validates a 64-byte `.silt` header.
    ///
    /// # Errors
    /// Returns [`SiltError::InvalidFormat`], [`SiltError::UnsupportedVersion`], or
    /// [`SiltError::ChecksumMismatch`] if any invariant fails.
    pub fn decode(bytes: &[u8]) -> Result<Self> {
        let header_slice = bytes.get(0..HEADER_SIZE).ok_or_else(|| {
            SiltError::InvalidFormat(format!(
                "truncated header: got {} bytes, need {HEADER_SIZE}",
                bytes.len()
            ))
        })?;

        let magic = header_slice
            .get(0..8)
            .ok_or_else(|| SiltError::InvalidFormat("missing header magic".to_owned()))?;
        if magic != FORMAT_MAGIC {
            return Err(SiltError::InvalidFormat(
                "invalid header magic bytes".to_owned(),
            ));
        }

        let format_major = read_u16_le(header_slice, 8)?;
        if format_major != FORMAT_MAJOR {
            return Err(SiltError::UnsupportedVersion {
                found: format_major,
                expected: FORMAT_MAJOR,
            });
        }
        let format_minor = read_u16_le(header_slice, 10)?;
        let flags = read_u32_le(header_slice, 12)?;
        if flags != 0 {
            return Err(SiltError::InvalidFormat(format!(
                "unsupported non-zero header flags: {flags:#x}"
            )));
        }
        let doc_count = read_u32_le(header_slice, 16)?;
        let term_count = read_u32_le(header_slice, 20)?;
        let toc_offset = ByteOffset(read_u64_le(header_slice, 24)?);
        let toc_len = read_u64_le(header_slice, 32)?;
        let schema_hash_slice = header_slice
            .get(40..56)
            .ok_or_else(|| SiltError::InvalidFormat("missing schema_hash".to_owned()))?;
        let mut schema_hash = [0_u8; 16];
        schema_hash.copy_from_slice(schema_hash_slice);
        let reserved = read_u32_le(header_slice, 56)?;
        if reserved != 0 {
            return Err(SiltError::InvalidFormat(format!(
                "non-zero header reserved field: {reserved:#x}"
            )));
        }
        let stored_crc = read_u32_le(header_slice, 60)?;
        let computed_crc = crc32c(
            header_slice
                .get(0..60)
                .ok_or_else(|| SiltError::InvalidFormat("missing header CRC span".to_owned()))?,
        );
        if stored_crc != computed_crc {
            return Err(SiltError::ChecksumMismatch {
                expected: stored_crc,
                actual: computed_crc,
            });
        }

        Ok(Self {
            format_major,
            format_minor,
            flags,
            doc_count,
            term_count,
            toc_offset,
            toc_len,
            schema_hash,
            reserved,
            header_crc32c: stored_crc,
        })
    }
}

/// Decoded 16-byte `.silt` v1 file footer.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct FileFooter {
    /// CRC32C of the entire file excluding the 16-byte footer (`0..file_len - 16`).
    pub payload_crc32c: u32,
    /// Copy of `header.toc_offset` for tail verification.
    pub toc_offset: ByteOffset,
}

impl FileFooter {
    /// Encodes the footer into its fixed 16-byte Little-Endian representation.
    #[must_use]
    pub fn encode(&self) -> [u8; FOOTER_SIZE] {
        let mut buf = [0_u8; FOOTER_SIZE];
        write_slice(&mut buf, 0, &self.payload_crc32c.to_le_bytes());
        write_slice(&mut buf, 4, &self.toc_offset.as_u64().to_le_bytes());
        write_slice(&mut buf, 12, &FOOTER_MAGIC);
        buf
    }

    /// Decodes and validates a 16-byte `.silt` footer.
    ///
    /// # Errors
    /// Returns [`SiltError::InvalidFormat`] if the slice is truncated or magic mismatches.
    pub fn decode(bytes: &[u8]) -> Result<Self> {
        let slice = bytes.get(0..FOOTER_SIZE).ok_or_else(|| {
            SiltError::InvalidFormat(format!(
                "truncated footer: got {} bytes, need {FOOTER_SIZE}",
                bytes.len()
            ))
        })?;
        let magic = slice
            .get(12..16)
            .ok_or_else(|| SiltError::InvalidFormat("missing footer magic".to_owned()))?;
        if magic != FOOTER_MAGIC {
            return Err(SiltError::InvalidFormat(
                "invalid footer magic bytes".to_owned(),
            ));
        }
        let payload_crc32c = read_u32_le(slice, 0)?;
        let toc_offset = ByteOffset(read_u64_le(slice, 4)?);
        Ok(Self {
            payload_crc32c,
            toc_offset,
        })
    }
}

/// Single 24-byte TOC entry describing a file section.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub struct TocEntry {
    /// Section type.
    pub kind: SectionKind,
    /// CRC32C checksum covering `offset..offset + len`.
    pub crc32c: u32,
    /// 8-byte aligned byte offset from start of file.
    pub offset: ByteOffset,
    /// Exact byte length of the section payload (excluding trailing alignment padding).
    pub len: u64,
}

impl TocEntry {
    /// Encodes the TOC entry into 24 Little-Endian bytes.
    #[must_use]
    pub fn encode(&self) -> [u8; TOC_ENTRY_SIZE] {
        let mut buf = [0_u8; TOC_ENTRY_SIZE];
        write_slice(&mut buf, 0, &self.kind.as_u32().to_le_bytes());
        write_slice(&mut buf, 4, &self.crc32c.to_le_bytes());
        write_slice(&mut buf, 8, &self.offset.as_u64().to_le_bytes());
        write_slice(&mut buf, 16, &self.len.to_le_bytes());
        buf
    }

    /// Decodes a 24-byte TOC entry.
    ///
    /// # Errors
    /// Returns [`SiltError::InvalidFormat`] on truncation or unknown section kind.
    pub fn decode(bytes: &[u8]) -> Result<Self> {
        let slice = bytes
            .get(0..TOC_ENTRY_SIZE)
            .ok_or_else(|| SiltError::InvalidFormat("truncated TOC entry".to_owned()))?;
        let kind = SectionKind::from_u32(read_u32_le(slice, 0)?)?;
        let crc32c = read_u32_le(slice, 4)?;
        let offset = ByteOffset(read_u64_le(slice, 8)?);
        let len = read_u64_le(slice, 16)?;
        Ok(Self {
            kind,
            crc32c,
            offset,
            len,
        })
    }
}

/// Single 24-byte Term Table entry indexed by [`crate::TermId`].
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct TermTableEntry {
    /// Document frequency of this term across the index.
    pub df: u32,
    /// Byte length of this term's posting list inside the `Postings` section.
    pub posting_len: u32,
    /// Byte offset relative to the start of the `Postings` section.
    pub posting_offset: ByteOffset,
    /// Quantized upper-bound BM25F score (`score * 256`, ceiling).
    pub max_score_q16: u16,
    /// Reserved padding (must be `0`).
    pub reserved: u16,
    /// Number of 128-doc blocks in this term's posting list.
    pub block_count: u32,
}

impl TermTableEntry {
    /// Encodes the Term Table entry into 24 Little-Endian bytes.
    #[must_use]
    pub fn encode(&self) -> [u8; TERM_ENTRY_SIZE] {
        let mut buf = [0_u8; TERM_ENTRY_SIZE];
        write_slice(&mut buf, 0, &self.df.to_le_bytes());
        write_slice(&mut buf, 4, &self.posting_len.to_le_bytes());
        write_slice(&mut buf, 8, &self.posting_offset.as_u64().to_le_bytes());
        write_slice(&mut buf, 16, &self.max_score_q16.to_le_bytes());
        write_slice(&mut buf, 18, &self.reserved.to_le_bytes());
        write_slice(&mut buf, 20, &self.block_count.to_le_bytes());
        buf
    }

    /// Decodes a 24-byte Term Table entry.
    ///
    /// # Errors
    /// Returns [`SiltError::InvalidFormat`] on truncation or non-zero reserved bits.
    pub fn decode(bytes: &[u8]) -> Result<Self> {
        let slice = bytes
            .get(0..TERM_ENTRY_SIZE)
            .ok_or_else(|| SiltError::InvalidFormat("truncated TermTable entry".to_owned()))?;
        let df = read_u32_le(slice, 0)?;
        let posting_len = read_u32_le(slice, 4)?;
        let posting_offset = ByteOffset(read_u64_le(slice, 8)?);
        let max_score_q16 = read_u16_le(slice, 16)?;
        let reserved = read_u16_le(slice, 18)?;
        if reserved != 0 {
            return Err(SiltError::InvalidFormat(format!(
                "non-zero TermTable reserved field: {reserved:#x}"
            )));
        }
        let block_count = read_u32_le(slice, 20)?;
        Ok(Self {
            df,
            posting_len,
            posting_offset,
            max_score_q16,
            reserved,
            block_count,
        })
    }
}

/// Scalar element type stored in a columnar Fast Field array.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum FastFieldKind {
    /// Little-Endian signed 64-bit integer (8 bytes).
    I64,
    /// Little-Endian unsigned 32-bit integer (4 bytes).
    U32,
    /// Little-Endian IEEE-754 32-bit float (4 bytes).
    F32,
    /// Little-Endian IEEE-754 64-bit float (8 bytes).
    F64,
}

impl FastFieldKind {
    /// Returns the fixed byte size per document for this column type.
    #[must_use]
    pub const fn element_size(self) -> u64 {
        match self {
            Self::I64 | Self::F64 => 8,
            Self::U32 | Self::F32 => 4,
        }
    }
}

/// Metadata for a single indexed text field stored in [`IndexMetadata`].
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct TextFieldMeta {
    /// Strong field identifier (`0..num_text_fields`).
    pub id: FieldId,
    /// Schema field name (e.g., `"title"`).
    pub name: String,
    /// Relative BM25F field weight.
    pub weight: f64,
    /// Average token length of this field across all documents.
    pub avg_length: f64,
    /// Whether to match substrings inside normalized ASCII terms in this field.
    // Keep indexes built under the original field name readable.
    #[serde(
        default,
        alias = "sku_infix",
        skip_serializing_if = "std::ops::Not::not"
    )]
    pub ascii_substring: bool,
}

/// 通常と軽量のどちらの形式でも列名と宣言型は共通。
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct FastFieldMeta {
    /// Column name (e.g., `"__external_id"`, `"__dl_0"`, `"price_yen"`).
    pub name: String,
    /// Scalar element type.
    pub kind: FastFieldKind,
    /// 8-byte aligned offset relative to the start of the `FastFields` section.
    pub offset: ByteOffset,
    /// 実際のバイト数。短縮した整数列では宣言型から計算した長さより短くなる。
    pub len: u64,
}

/// 宣言型はメタデータに残し、検索で使う幅はオープン時に一度だけ解決する。
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum ColumnKind {
    I64,
    U32,
    U16,
    U8,
    F32,
    F64,
}

impl ColumnKind {
    pub(crate) fn resolve(col: &FastFieldMeta, docs: u32, compact: bool) -> Result<Self> {
        let n = u64::from(docs);
        if col.len == n.saturating_mul(col.kind.element_size()) {
            return Ok(match col.kind {
                FastFieldKind::I64 => Self::I64,
                FastFieldKind::U32 => Self::U32,
                FastFieldKind::F32 => Self::F32,
                FastFieldKind::F64 => Self::F64,
            });
        }
        if compact && n != 0 && matches!(col.kind, FastFieldKind::I64 | FastFieldKind::U32) {
            if col.len == n {
                return Ok(Self::U8);
            }
            if col.len == n.saturating_mul(2) {
                return Ok(Self::U16);
            }
            if col.len == n.saturating_mul(4) {
                return Ok(Self::U32);
            }
        }
        Err(SiltError::InvalidFormat(format!(
            "fast field `{}` has invalid byte length {} for {docs} documents",
            col.name, col.len
        )))
    }

    pub(crate) const fn element_size(self) -> usize {
        match self {
            Self::U8 => 1,
            Self::U16 => 2,
            Self::U32 | Self::F32 => 4,
            Self::I64 | Self::F64 => 8,
        }
    }
}

/// Metadata for a single categorical facet field stored in [`SectionKind::RoaringFacets`].
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct FacetFieldMeta {
    /// Strong facet field identifier (`0..num_facet_fields`).
    pub id: FieldId,
    /// Schema field name (e.g., `"category_id"`).
    pub name: String,
}

/// Default level separator for hierarchical facets (matches Algolia `InstantSearch`).
pub const DEFAULT_HIERARCHICAL_SEPARATOR: &str = " > ";

fn default_hierarchical_separator() -> String {
    DEFAULT_HIERARCHICAL_SEPARATOR.to_owned()
}

/// Metadata describing a hierarchical facet tree composed of ordered string facet levels
/// (e.g., `["categories.lvl0", "categories.lvl1", "categories.lvl2"]`).
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct HierarchicalFacetMeta {
    /// Logical hierarchy name (e.g., `"categories"`, `"area"`).
    pub name: String,
    /// Ordered level facet field names matching [`FacetFieldMeta::name`].
    pub attributes: Vec<String>,
    /// Delimiter separating parent and child segments within each level value (default `" > "`).
    #[serde(default = "default_hierarchical_separator")]
    pub separator: String,
}

/// Ordered facet attribute list for `InstantSearch` `dynamicWidgets`
/// (`renderingContent.facetOrdering.facets`).
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct FacetOrderingFacets {
    /// Ordered facet attribute names to display in `dynamicWidgets`.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub order: Vec<String>,
}

/// Per-facet value ordering directive (`renderingContent.facetOrdering.values.<facet>`).
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct FacetOrderingValues {
    /// Optional pinned facet values displayed before remaining values.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub order: Vec<String>,
    /// Sort order for remaining values not listed in `order` (`"count"` or `"alpha"`).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub sort_remaining_by: Option<String>,
}

/// Facet display ordering metadata (`renderingContent.facetOrdering`).
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct FacetOrdering {
    /// Top-level facet attribute display order.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub facets: Option<FacetOrderingFacets>,
    /// Optional per-facet value ordering rules keyed by facet name.
    #[serde(default, skip_serializing_if = "BTreeMap::is_empty")]
    pub values: BTreeMap<String, FacetOrderingValues>,
}

/// Algolia-compatible `renderingContent` metadata powering `InstantSearch` `dynamicWidgets`.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct RenderingContent {
    /// Facet and facet-value ordering directives.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub facet_ordering: Option<FacetOrdering>,
}

impl RenderingContent {
    /// Drops the facets that queries under `policy` may not name, and returns `None` if no other is
    /// left.
    pub(crate) fn restricted_to(self, policy: &SearchPolicy) -> Option<Self> {
        let mut ordering = self.facet_ordering?;
        // An empty list would tell that the index orders facets that are hidden.
        ordering.facets.take_if(|facets| {
            facets.order.retain(|name| policy.allows_attribute(name));
            facets.order.is_empty()
        });
        ordering
            .values
            .retain(|name, _| policy.allows_attribute(name));
        (ordering.facets.is_some() || !ordering.values.is_empty()).then_some(Self {
            facet_ordering: Some(ordering),
        })
    }
}

/// Canonical JSON metadata persisted in [`SectionKind::Metadata`].
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct IndexMetadata {
    /// Tokenizer preset identifier (e.g., `"ja_en_default"`).
    pub tokenizer_preset: String,
    /// BM25F `k1` parameter.
    pub bm25_k1: f64,
    /// BM25F `b` parameter.
    pub bm25_b: f64,
    /// Indexed text fields in ascending [`FieldId`] order.
    pub text_fields: Vec<TextFieldMeta>,
    /// Categorical facet fields backed by portable Roaring Bitmaps.
    #[serde(default)]
    pub facet_fields: Vec<FacetFieldMeta>,
    /// Optional string label dictionaries for string / `string[]` facet fields.
    ///
    /// For a string facet field `name`, integer key `i` in [`SectionKind::RoaringFacets`]
    /// corresponds to `facet_dictionaries[name][i]`.
    #[serde(default)]
    pub facet_dictionaries: BTreeMap<String, Vec<String>>,
    /// Optional hierarchical facet trees grouping ordered string facet levels (`lvl0`, `lvl1`, ...).
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub hierarchical_facets: Vec<HierarchicalFacetMeta>,
    /// Columnar Fast Fields inside [`SectionKind::FastFields`].
    pub fast_fields: Vec<FastFieldMeta>,
    /// `true` when `__external_id` is strictly ascending (enables O(log N) mmap binary search).
    #[serde(default)]
    pub external_ids_sorted: bool,
    /// Boost normalization mode per Fast Field (defaults to [`BoostNorm::Log1p`]).
    #[serde(default)]
    pub fast_field_norms: BTreeMap<String, BoostNorm>,
    /// Normalized synonym map (`term -> synonyms`, `decay = 0.60`).
    #[serde(default)]
    pub synonyms: BTreeMap<String, Vec<String>>,
    /// Default merchandising rules (`boost`, `demote`, `exclude`).
    #[serde(default)]
    pub rules: Vec<MerchandisingRule>,
    /// Field names stored in the optional [`SectionKind::StoredDocs`] section.
    #[serde(default)]
    pub stored_fields: Vec<String>,
    /// Optional default attribute name used by `Query::distinct` (facet or Fast Field name).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub attribute_for_distinct: Option<String>,
    /// Optional Algolia-compatible `renderingContent` metadata (e.g. `facetOrdering` for `dynamicWidgets`).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub rendering_content: Option<RenderingContent>,
    /// Scripts covered by [`SectionKind::KanaInfix`]; `None` stands for kana only, as in every index
    /// written up to v0.8.0.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub infix_scripts: Option<InfixScripts>,
    /// Defaults for what queries leave out ([`SearchDefaults`](crate::SearchDefaults)), by the names of
    /// the query JSON.
    ///
    /// The values have no type here, so that a value which only a later version knows does not keep
    /// this one from opening the index.
    #[serde(default, skip_serializing_if = "BTreeMap::is_empty")]
    pub search_defaults: BTreeMap<String, Value>,
}

/// Kept out of line because the reads below are inlined into every scan, where building the message
/// would take more code than the read.
#[cold]
#[inline(never)]
fn unexpected_eof(kind: &str) -> SiltError {
    SiltError::InvalidFormat(format!("unexpected EOF reading {kind}"))
}

/// Reads a Little-Endian `u16` at `offset` without panicking.
///
/// # Errors
/// Returns [`SiltError::InvalidFormat`] if out of bounds.
pub fn read_u16_le(buf: &[u8], offset: usize) -> Result<u16> {
    let slice = buf
        .get(offset..offset.saturating_add(2))
        .ok_or_else(|| unexpected_eof("u16"))?;
    let mut arr = [0_u8; 2];
    arr.copy_from_slice(slice);
    Ok(u16::from_le_bytes(arr))
}

/// Reads a Little-Endian `u32` at `offset` without panicking.
///
/// # Errors
/// Returns [`SiltError::InvalidFormat`] if out of bounds.
pub fn read_u32_le(buf: &[u8], offset: usize) -> Result<u32> {
    let slice = buf
        .get(offset..offset.saturating_add(4))
        .ok_or_else(|| unexpected_eof("u32"))?;
    let mut arr = [0_u8; 4];
    arr.copy_from_slice(slice);
    Ok(u32::from_le_bytes(arr))
}

/// Reads a Little-Endian `u64` at `offset` without panicking.
///
/// # Errors
/// Returns [`SiltError::InvalidFormat`] if out of bounds.
pub fn read_u64_le(buf: &[u8], offset: usize) -> Result<u64> {
    let slice = buf
        .get(offset..offset.saturating_add(8))
        .ok_or_else(|| unexpected_eof("u64"))?;
    let mut arr = [0_u8; 8];
    arr.copy_from_slice(slice);
    Ok(u64::from_le_bytes(arr))
}

/// Longest LEB128 encoding of a `u32`.
const MAX_VARINT_BYTES: usize = 5;

/// Appends `value` as LEB128.
pub fn write_varint(mut value: u32, out: &mut Vec<u8>) {
    loop {
        let low = u8::try_from(value & 0x7F).unwrap_or(0);
        value >>= 7;
        if value == 0 {
            out.push(low);
            return;
        }
        out.push(low | 0x80);
    }
}

/// Reads one LEB128 `u32` from the front of `input` and advances past it.
///
/// # Errors
/// Returns [`SiltError::InvalidFormat`] if the value is truncated or exceeds `u32::MAX`.
pub fn read_varint(input: &mut &[u8]) -> Result<u32> {
    let mut value = 0_u64;
    for (idx, &byte) in input.iter().take(MAX_VARINT_BYTES).enumerate() {
        value |= u64::from(byte & 0x7F) << idx.saturating_mul(7);
        if byte & 0x80 == 0 {
            *input = input.get(idx.saturating_add(1)..).unwrap_or(&[]);
            return u32::try_from(value)
                .map_err(|_| SiltError::InvalidFormat("varint overflow".to_owned()));
        }
    }
    Err(SiltError::InvalidFormat("truncated varint".to_owned()))
}

/// Reads a Little-Endian `i64` at `offset` without panicking.
///
/// # Errors
/// Returns [`SiltError::InvalidFormat`] if out of bounds.
pub fn read_i64_le(buf: &[u8], offset: usize) -> Result<i64> {
    let slice = buf
        .get(offset..offset.saturating_add(8))
        .ok_or_else(|| unexpected_eof("i64"))?;
    let mut arr = [0_u8; 8];
    arr.copy_from_slice(slice);
    Ok(i64::from_le_bytes(arr))
}

/// Reads a Little-Endian `f32` at `offset` without panicking.
///
/// # Errors
/// Returns [`SiltError::InvalidFormat`] if out of bounds.
pub fn read_f32_le(buf: &[u8], offset: usize) -> Result<f32> {
    let slice = buf
        .get(offset..offset.saturating_add(4))
        .ok_or_else(|| unexpected_eof("f32"))?;
    let mut arr = [0_u8; 4];
    arr.copy_from_slice(slice);
    Ok(f32::from_le_bytes(arr))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn only_compact_integers_accept_narrower_columns() {
        let width = |kind, len, compact| {
            let col = FastFieldMeta {
                name: "value".to_owned(),
                kind,
                offset: ByteOffset(0),
                len,
            };
            ColumnKind::resolve(&col, 3, compact)
        };
        for len in [3, 6, 12] {
            assert!(width(FastFieldKind::I64, len, true).is_ok());
            assert!(width(FastFieldKind::I64, len, false).is_err());
            assert!(width(FastFieldKind::F64, len, true).is_err());
        }
        for len in [0, 2, 4, 5, 8, 9, 13, u64::MAX] {
            assert!(width(FastFieldKind::U32, len, true).is_err());
            assert!(width(FastFieldKind::I64, len, true).is_err());
        }
        assert!(width(FastFieldKind::U32, 24, true).is_err());
        assert!(width(FastFieldKind::F32, 6, true).is_err());
    }

    #[test]
    fn earlier_substring_metadata_reads_back_with_the_current_key() -> serde_json::Result<()> {
        let field: TextFieldMeta = serde_json::from_str(
            r#"{"id":0,"name":"code","weight":1.0,"avg_length":1.0,"sku_infix":true}"#,
        )?;
        assert!(field.ascii_substring);
        let current = serde_json::to_value(field)?;
        assert_eq!(current["ascii_substring"], true);
        assert!(current.get("sku_infix").is_none());
        Ok(())
    }

    #[test]
    fn crc32c_matches_rfc3720_test_vector() {
        assert_eq!(crc32c(b"123456789"), 0xE306_9283);
        let part1 = crc32c(b"12345");
        assert_eq!(crc32c_update(part1, b"6789"), 0xE306_9283);
    }

    #[test]
    fn crc32c_is_independent_of_how_data_is_split() {
        let data: Vec<u8> = (0..200_u32).map(|i| (i * 37 % 251) as u8).collect();
        for len in 0..data.len() {
            let bytewise = data[..len].iter().fold(0, |crc, byte| {
                crc32c_update(crc, std::slice::from_ref(byte))
            });
            assert_eq!(crc32c(&data[..len]), bytewise, "len {len}");
        }
    }

    #[test]
    fn schema_hash_matches_independent_v1_checksums() -> std::result::Result<(), &'static str> {
        let bytes: Vec<u8> = (0..=255).rev().cycle().take(65_537).collect();
        for len in (0..=256).chain([4095, 4096, 4097, 65_535, 65_536, 65_537]) {
            let metadata = bytes.get(..len).ok_or("missing metadata test bytes")?;
            let expected = [*b"SLT0", *b"SLT1", *b"SLT2", *b"SLT3"]
                .map(|seed| crc32c_update(crc32c(&seed), metadata).to_le_bytes());
            assert_eq!(
                compute_schema_hash(metadata),
                expected.as_flattened(),
                "len {len}"
            );
        }
        Ok(())
    }

    #[test]
    fn header_footer_toc_term_roundtrip() {
        let hash = compute_schema_hash(b"{\"tokenizer_preset\":\"ja_en_default\"}");
        let hdr = FileHeader::new_v1(10_000, 512, ByteOffset(4096), 144, hash);
        let raw = hdr.encode();
        assert_eq!(FileHeader::decode(&raw).unwrap(), hdr);

        let ftr = FileFooter {
            payload_crc32c: 0xDEAD_BEEF,
            toc_offset: ByteOffset(4096),
        };
        assert_eq!(FileFooter::decode(&ftr.encode()).unwrap(), ftr);

        let toc = TocEntry {
            kind: SectionKind::Vocabulary,
            crc32c: 0x1234_5678,
            offset: ByteOffset(128),
            len: 512,
        };
        assert_eq!(TocEntry::decode(&toc.encode()).unwrap(), toc);

        let term = TermTableEntry {
            df: 42,
            posting_len: 128,
            posting_offset: ByteOffset(256),
            max_score_q16: 1024,
            reserved: 0,
            block_count: 1,
        };
        assert_eq!(TermTableEntry::decode(&term.encode()).unwrap(), term);
    }

    #[test]
    fn rejects_corrupted_header_crc_and_bad_version() {
        let hdr = FileHeader::new_v1(10, 5, ByteOffset(64), 24, [0; 16]);
        let mut raw = hdr.encode();
        raw[16] ^= 0x01;
        assert!(matches!(
            FileHeader::decode(&raw),
            Err(SiltError::ChecksumMismatch { .. })
        ));

        let mut bad_ver = hdr.encode();
        bad_ver[8..10].copy_from_slice(&2_u16.to_le_bytes());
        assert!(matches!(
            FileHeader::decode(&bad_ver),
            Err(SiltError::UnsupportedVersion {
                found: 2,
                expected: 1
            })
        ));
    }
}
