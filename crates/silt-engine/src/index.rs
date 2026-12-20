#![forbid(unsafe_code)]
//! Read-only `.silt` v1 index reader and BM25F search execution.
//!
//! Performs O(1) header/TOC/Fast-Field validation on [`Index::open`] and uses reusable
//! [`SearchScratch`] buffers on the hot query path to minimize allocations.

use std::collections::{BTreeMap, HashMap};
use std::panic::{AssertUnwindSafe, catch_unwind};
use std::path::Path;

use fst::Map;
use serde::{Deserialize, Serialize};

use crate::error::{Result, SiltError};
use crate::format::{
    EXTERNAL_ID_COLUMN, FastFieldKind, FileFooter, FileHeader, IndexMetadata, SectionKind,
    TERM_ENTRY_SIZE, TOC_ENTRY_SIZE, TermTableEntry, TextFieldMeta, TocEntry, compute_schema_hash,
    crc32c, field_length_column_name, read_i64_le, read_u32_le,
};
use crate::mmap::MappedFile;
use crate::postings::{BLOCK_HEADER_SIZE, BlockHeader, DecodedBlock, decode_block};
use crate::query::{MatchKind, Query, ScoreExplain, SearchHit, SearchResponse, TermExplain};
use crate::text::tokenize_query;
use crate::types::{ByteOffset, DocId, FieldId, TermId};
use crate::{FOOTER_SIZE, HEADER_SIZE};

/// Backing byte storage for an immutable `.silt` snapshot.
#[derive(Debug)]
enum IndexBacking {
    Mapped(MappedFile),
    Owned(Vec<u8>),
}

impl IndexBacking {
    fn as_bytes(&self) -> &[u8] {
        match self {
            Self::Mapped(mapped) => mapped.as_bytes(),
            Self::Owned(vec) => vec.as_slice(),
        }
    }
}

/// Validated byte span `[start, end)` within the index file.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
struct ByteRange {
    start: usize,
    end: usize,
}

impl ByteRange {
    fn from_offset_len(offset: ByteOffset, len: u64, upper_bound: usize) -> Result<Self> {
        let start = usize::try_from(offset.as_u64())
            .map_err(|_| SiltError::InvalidFormat("section offset exceeds usize".to_owned()))?;
        let len_usize = usize::try_from(len)
            .map_err(|_| SiltError::InvalidFormat("section length exceeds usize".to_owned()))?;
        let end = start
            .checked_add(len_usize)
            .ok_or_else(|| SiltError::InvalidFormat("section range overflow".to_owned()))?;
        if end > upper_bound {
            return Err(SiltError::InvalidFormat(format!(
                "section span {start}..{end} exceeds bound {upper_bound}"
            )));
        }
        Ok(Self { start, end })
    }

    fn slice(self, bytes: &[u8]) -> Result<&[u8]> {
        bytes
            .get(self.start..self.end)
            .ok_or_else(|| SiltError::InvalidFormat("byte range out of bounds".to_owned()))
    }
}

/// Validated per-text-field runtime descriptor for fast BM25F scoring.
#[derive(Debug, Clone)]
struct RuntimeTextField {
    id: FieldId,
    weight: f64,
    avg_length: f64,
    dl_range: ByteRange,
}

/// Diagnostic summary returned by [`Index::info`] (and `silt inspect`).
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct IndexInfo {
    /// Format major version.
    pub format_major: u16,
    /// Format minor version.
    pub format_minor: u16,
    /// Total indexed documents.
    pub doc_count: u32,
    /// Total unique vocabulary terms.
    pub term_count: u32,
    /// Total `.silt` file size in bytes.
    pub file_bytes: u64,
    /// Lowercase hex encoding of the 128-bit schema fingerprint.
    pub schema_hash_hex: String,
    /// Tokenizer preset identifier.
    pub tokenizer_preset: String,
    /// BM25F `k1` parameter.
    pub bm25_k1: f64,
    /// BM25F `b` parameter.
    pub bm25_b: f64,
    /// Indexed text fields with weights and average lengths.
    pub text_fields: Vec<TextFieldMeta>,
    /// TOC entries recorded in the file.
    pub sections: Vec<TocEntry>,
}

/// Reusable scratch buffers for zero-allocation hot query execution.
#[derive(Debug, Default)]
pub struct SearchScratch {
    block: DecodedBlock,
    doc_scores: HashMap<DocId, f64>,
    doc_terms: HashMap<DocId, Vec<TermExplain>>,
    candidates: Vec<(DocId, f64)>,
}

impl SearchScratch {
    /// Creates an empty reusable scratch buffer set.
    #[must_use]
    pub fn new() -> Self {
        Self::default()
    }

    fn clear(&mut self) {
        self.block.clear();
        self.doc_scores.clear();
        self.doc_terms.clear();
        self.candidates.clear();
    }
}

/// Read-only `.silt` v1 search index backed by `mmap` (or owned bytes in tests).
#[derive(Debug)]
pub struct Index {
    backing: IndexBacking,
    header: FileHeader,
    footer: FileFooter,
    toc: Vec<TocEntry>,
    metadata: IndexMetadata,
    vocab_range: ByteRange,
    term_table_range: ByteRange,
    postings_range: ByteRange,
    external_id_range: ByteRange,
    text_fields: Vec<RuntimeTextField>,
}

impl Index {
    /// Opens an immutable `.silt` file via `mmap` and performs O(1) structural validation.
    ///
    /// # Errors
    /// Returns [`SiltError`] if the file cannot be mapped or violates any `.silt` v1 invariant.
    pub fn open(path: impl AsRef<Path>) -> Result<Self> {
        let mapped = MappedFile::open(path)?;
        Self::parse(IndexBacking::Mapped(mapped))
    }

    /// Parses and validates a `.silt` v1 image from an owned byte vector.
    ///
    /// # Errors
    /// Returns [`SiltError`] if the buffer violates any `.silt` v1 invariant.
    pub fn from_bytes(bytes: Vec<u8>) -> Result<Self> {
        Self::parse(IndexBacking::Owned(bytes))
    }

    fn parse(backing: IndexBacking) -> Result<Self> {
        let bytes = backing.as_bytes();
        let min_len = HEADER_SIZE.saturating_add(FOOTER_SIZE);
        if bytes.len() < min_len {
            return Err(SiltError::InvalidFormat(format!(
                "file too small: {} bytes (minimum {min_len})",
                bytes.len()
            )));
        }

        let payload_end = bytes.len().saturating_sub(FOOTER_SIZE);
        let header = FileHeader::decode(bytes)?;
        let footer = FileFooter::decode(
            bytes
                .get(payload_end..)
                .ok_or_else(|| SiltError::InvalidFormat("missing file footer".to_owned()))?,
        )?;

        if footer.toc_offset != header.toc_offset {
            return Err(SiltError::InvalidFormat(
                "footer toc_offset does not match header toc_offset".to_owned(),
            ));
        }

        let (toc, sections) = parse_and_validate_toc(bytes, &header, payload_end)?;
        let meta_range = require_section(&sections, SectionKind::Metadata)?;
        let vocab_range = require_section(&sections, SectionKind::Vocabulary)?;
        let term_table_range = require_section(&sections, SectionKind::TermTable)?;
        let postings_range = require_section(&sections, SectionKind::Postings)?;
        let fast_fields_range = require_section(&sections, SectionKind::FastFields)?;

        let meta_bytes = meta_range.slice(bytes)?;
        if compute_schema_hash(meta_bytes) != header.schema_hash {
            return Err(SiltError::InvalidFormat(
                "metadata schema_hash mismatch".to_owned(),
            ));
        }
        let metadata: IndexMetadata = serde_json::from_slice(meta_bytes)
            .map_err(|err| SiltError::InvalidFormat(format!("invalid metadata JSON: {err}")))?;
        validate_metadata(&metadata)?;

        // Validate FST vocabulary checksum and header/footer so corrupted FST bytes
        // are rejected cleanly on open instead of panicking during traversal.
        let vocab_bytes = vocab_range.slice(bytes)?;
        if let Some(vocab_entry) = toc.iter().find(|e| e.kind == SectionKind::Vocabulary) {
            let actual_crc = crc32c(vocab_bytes);
            if actual_crc != vocab_entry.crc32c {
                return Err(SiltError::ChecksumMismatch {
                    expected: vocab_entry.crc32c,
                    actual: actual_crc,
                });
            }
        }
        let _fst = Map::new(vocab_bytes)
            .map_err(|err| SiltError::InvalidFormat(format!("invalid FST vocabulary: {err}")))?;

        // Validate TermTable exact byte size.
        let expected_term_bytes = u64::from(header.term_count)
            .checked_mul(u64::try_from(TERM_ENTRY_SIZE).unwrap_or(24))
            .ok_or_else(|| SiltError::InvalidFormat("term table size overflow".to_owned()))?;
        let actual_term_bytes =
            u64::try_from(term_table_range.end.saturating_sub(term_table_range.start)).unwrap_or(0);
        if actual_term_bytes != expected_term_bytes {
            return Err(SiltError::InvalidFormat(format!(
                "term table length mismatch: got {actual_term_bytes}, expected {expected_term_bytes}"
            )));
        }

        let (external_id_range, text_fields) =
            validate_fast_fields(&header, &metadata, fast_fields_range)?;

        Ok(Self {
            backing,
            header,
            footer,
            toc,
            metadata,
            vocab_range,
            term_table_range,
            postings_range,
            external_id_range,
            text_fields,
        })
    }

    /// Verifies the full payload CRC32C and every individual TOC section's CRC32C.
    ///
    /// # Errors
    /// Returns [`SiltError::ChecksumMismatch`] or [`SiltError::InvalidFormat`] on corruption.
    pub fn verify_payload(&self) -> Result<()> {
        let bytes = self.backing.as_bytes();
        let payload_end = bytes.len().saturating_sub(FOOTER_SIZE);
        let payload = bytes
            .get(0..payload_end)
            .ok_or_else(|| SiltError::InvalidFormat("missing payload slice".to_owned()))?;
        let computed = crc32c(payload);
        if computed != self.footer.payload_crc32c {
            return Err(SiltError::ChecksumMismatch {
                expected: self.footer.payload_crc32c,
                actual: computed,
            });
        }

        for entry in &self.toc {
            let range = ByteRange::from_offset_len(entry.offset, entry.len, payload_end)?;
            let sec_crc = crc32c(range.slice(bytes)?);
            if sec_crc != entry.crc32c {
                return Err(SiltError::ChecksumMismatch {
                    expected: entry.crc32c,
                    actual: sec_crc,
                });
            }
        }

        Ok(())
    }

    /// Returns diagnostic metadata describing this index snapshot.
    #[must_use]
    pub fn info(&self) -> IndexInfo {
        let mut schema_hash_hex = String::with_capacity(32);
        for byte in self.header.schema_hash {
            use std::fmt::Write;
            let _ = write!(&mut schema_hash_hex, "{byte:02x}");
        }

        IndexInfo {
            format_major: self.header.format_major,
            format_minor: self.header.format_minor,
            doc_count: self.header.doc_count,
            term_count: self.header.term_count,
            file_bytes: u64::try_from(self.backing.as_bytes().len()).unwrap_or(0),
            schema_hash_hex,
            tokenizer_preset: self.metadata.tokenizer_preset.clone(),
            bm25_k1: self.metadata.bm25_k1,
            bm25_b: self.metadata.bm25_b,
            text_fields: self.metadata.text_fields.clone(),
            sections: self.toc.clone(),
        }
    }

    /// Returns the total number of indexed documents.
    #[must_use]
    pub const fn doc_count(&self) -> u32 {
        self.header.doc_count
    }

    /// Returns the total number of unique normalized terms in the FST vocabulary.
    #[must_use]
    pub const fn term_count(&self) -> u32 {
        self.header.term_count
    }

    /// Looks up a normalized UTF-8 term in the FST vocabulary and loads its [`TermTableEntry`].
    ///
    /// # Errors
    /// Returns [`SiltError::InvalidFormat`] if the FST or `TermTable` data is malformed.
    pub fn lookup_term(&self, normalized_term: &str) -> Result<Option<(TermId, TermTableEntry)>> {
        let bytes = self.backing.as_bytes();
        let vocab_bytes = self.vocab_range.slice(bytes)?;
        let fst_map = Map::new(vocab_bytes)
            .map_err(|err| SiltError::InvalidFormat(format!("invalid FST vocabulary: {err}")))?;
        let raw_opt = catch_unwind(AssertUnwindSafe(|| fst_map.get(normalized_term)))
            .map_err(|_| SiltError::InvalidFormat("corrupted FST traversal state".to_owned()))?;
        let Some(raw_id) = raw_opt else {
            return Ok(None);
        };
        let term_id_u32 = u32::try_from(raw_id)
            .map_err(|_| SiltError::InvalidFormat("FST TermId exceeds u32::MAX".to_owned()))?;
        if term_id_u32 >= self.header.term_count {
            return Err(SiltError::InvalidFormat(format!(
                "FST TermId {term_id_u32} out of bounds (term_count={})",
                self.header.term_count
            )));
        }
        let entry = self.read_term_entry(TermId(term_id_u32))?;
        Ok(Some((TermId(term_id_u32), entry)))
    }

    /// Executes a BM25F search query using freshly allocated scratch buffers.
    ///
    /// # Errors
    /// Returns [`SiltError::InvalidQuery`] on invalid query parameters or
    /// [`SiltError::InvalidFormat`] if on-disk posting structures are corrupted.
    pub fn search(&self, query: &Query) -> Result<SearchResponse> {
        let mut scratch = SearchScratch::new();
        self.search_with_scratch(query, &mut scratch)
    }

    /// Executes a BM25F search query reusing caller-provided [`SearchScratch`] buffers.
    ///
    /// # Errors
    /// Returns [`SiltError::InvalidQuery`] on invalid query parameters or
    /// [`SiltError::InvalidFormat`] if on-disk posting structures are corrupted.
    pub fn search_with_scratch(
        &self,
        query: &Query,
        scratch: &mut SearchScratch,
    ) -> Result<SearchResponse> {
        query.validate()?;
        scratch.clear();

        let query_tokens = tokenize_query(&query.q);
        if query_tokens.is_empty() {
            return self.build_empty_query_response(query);
        }

        for token in &query_tokens {
            let Some((_term_id, entry)) = self.lookup_term(token)? else {
                continue;
            };
            self.score_term_postings(token, entry, query.explain, scratch)?;
        }

        scratch.candidates.reserve(scratch.doc_scores.len());
        for (&doc_id, &score) in &scratch.doc_scores {
            scratch.candidates.push((doc_id, score));
        }

        let total_hits = u64::try_from(scratch.candidates.len()).unwrap_or(u64::MAX);
        scratch
            .candidates
            .sort_by(|a, b| b.1.total_cmp(&a.1).then_with(|| a.0.cmp(&b.0)));

        if query.candidate_limit > 0 && scratch.candidates.len() > query.candidate_limit {
            scratch.candidates.truncate(query.candidate_limit);
        }

        let mut hits = Vec::new();
        for &(doc_id, score) in scratch
            .candidates
            .iter()
            .skip(query.offset)
            .take(query.limit)
        {
            let external_id = self.read_external_id(doc_id)?;
            let explain = if query.explain {
                let terms = scratch.doc_terms.remove(&doc_id).unwrap_or_default();
                Some(ScoreExplain {
                    text_score: score,
                    business_boost: 0.0,
                    affinity_boost: 0.0,
                    rule_boost: 0.0,
                    rule_penalty: 0.0,
                    total: score,
                    terms,
                })
            } else {
                None
            };

            hits.push(SearchHit {
                doc_id,
                external_id,
                score,
                pinned: false,
                explain,
            });
        }

        Ok(SearchResponse {
            hits,
            total_hits,
            facets: BTreeMap::new(),
        })
    }

    fn build_empty_query_response(&self, query: &Query) -> Result<SearchResponse> {
        let total_docs = usize::try_from(self.header.doc_count).unwrap_or(0);
        let pool_len = if query.candidate_limit > 0 {
            total_docs.min(query.candidate_limit)
        } else {
            total_docs
        };

        let mut hits = Vec::new();
        for idx in query.offset..pool_len {
            if hits.len() >= query.limit {
                break;
            }
            let doc_id_u32 = u32::try_from(idx)
                .map_err(|_| SiltError::InvalidFormat("doc_id exceeds u32::MAX".to_owned()))?;
            let doc_id = DocId(doc_id_u32);
            let external_id = self.read_external_id(doc_id)?;
            let explain = query.explain.then_some(ScoreExplain {
                text_score: 0.0,
                business_boost: 0.0,
                affinity_boost: 0.0,
                rule_boost: 0.0,
                rule_penalty: 0.0,
                total: 0.0,
                terms: Vec::new(),
            });
            hits.push(SearchHit {
                doc_id,
                external_id,
                score: 0.0,
                pinned: false,
                explain,
            });
        }

        Ok(SearchResponse {
            hits,
            total_hits: u64::from(self.header.doc_count),
            facets: BTreeMap::new(),
        })
    }

    fn read_term_entry(&self, term_id: TermId) -> Result<TermTableEntry> {
        let bytes = self.backing.as_bytes();
        let table = self.term_table_range.slice(bytes)?;
        let offset = usize::try_from(term_id.as_u32())
            .ok()
            .and_then(|idx| idx.checked_mul(TERM_ENTRY_SIZE))
            .ok_or_else(|| SiltError::InvalidFormat("term table offset overflow".to_owned()))?;
        let slice = table
            .get(offset..offset.saturating_add(TERM_ENTRY_SIZE))
            .ok_or_else(|| SiltError::InvalidFormat("term table entry out of bounds".to_owned()))?;
        TermTableEntry::decode(slice)
    }

    fn read_external_id(&self, doc_id: DocId) -> Result<i64> {
        if doc_id.as_u32() >= self.header.doc_count {
            return Err(SiltError::InvalidFormat(format!(
                "doc_id {} out of bounds (doc_count={})",
                doc_id.as_u32(),
                self.header.doc_count
            )));
        }
        let bytes = self.backing.as_bytes();
        let col = self.external_id_range.slice(bytes)?;
        let offset = doc_id
            .as_usize()
            .checked_mul(8)
            .ok_or_else(|| SiltError::InvalidFormat("external_id offset overflow".to_owned()))?;
        read_i64_le(col, offset)
    }

    fn read_field_length(&self, field: &RuntimeTextField, doc_id: DocId) -> Result<u32> {
        let bytes = self.backing.as_bytes();
        let col = field.dl_range.slice(bytes)?;
        let offset = doc_id
            .as_usize()
            .checked_mul(4)
            .ok_or_else(|| SiltError::InvalidFormat("field length offset overflow".to_owned()))?;
        read_u32_le(col, offset)
    }

    fn score_term_postings(
        &self,
        token: &str,
        entry: TermTableEntry,
        want_explain: bool,
        scratch: &mut SearchScratch,
    ) -> Result<()> {
        if entry.df == 0 || entry.block_count == 0 {
            return Ok(());
        }

        let bytes = self.backing.as_bytes();
        let postings_sec = self.postings_range.slice(bytes)?;
        let rel_range = ByteRange::from_offset_len(
            entry.posting_offset,
            u64::from(entry.posting_len),
            postings_sec.len(),
        )?;
        let posting_bytes = rel_range.slice(postings_sec)?;

        let n = f64::from(self.header.doc_count);
        let df = f64::from(entry.df);
        let idf = ((n - df + 0.5) / (df + 0.5)).ln_1p();
        let k1 = self.metadata.bm25_k1;
        let b = self.metadata.bm25_b;

        let mut cursor = 0_usize;
        let mut prev_last: Option<DocId> = None;

        for _ in 0..entry.block_count {
            let hdr_slice = posting_bytes
                .get(cursor..)
                .ok_or_else(|| SiltError::InvalidFormat("truncated posting block".to_owned()))?;
            let header = BlockHeader::decode(hdr_slice)?;
            cursor = cursor.saturating_add(BLOCK_HEADER_SIZE);

            let payload_len = usize::try_from(header.byte_len).map_err(|_| {
                SiltError::InvalidFormat("posting block byte_len overflow".to_owned())
            })?;
            let payload_end = cursor
                .checked_add(payload_len)
                .ok_or_else(|| SiltError::InvalidFormat("posting block end overflow".to_owned()))?;
            let payload = posting_bytes.get(cursor..payload_end).ok_or_else(|| {
                SiltError::InvalidFormat("truncated posting block payload".to_owned())
            })?;
            cursor = payload_end;

            decode_block(header, payload, prev_last, &mut scratch.block)?;
            prev_last = Some(header.last_doc_id);

            self.accumulate_decoded_block(token, idf, k1, b, want_explain, scratch)?;
        }

        if cursor != posting_bytes.len() {
            return Err(SiltError::InvalidFormat(
                "trailing bytes after final posting block".to_owned(),
            ));
        }

        Ok(())
    }

    fn accumulate_decoded_block(
        &self,
        token: &str,
        idf: f64,
        k1: f64,
        b: f64,
        want_explain: bool,
        scratch: &mut SearchScratch,
    ) -> Result<()> {
        let mut tf_idx = 0_usize;
        for (&doc_id, &field_mask) in scratch
            .block
            .doc_ids
            .iter()
            .zip(scratch.block.field_masks.iter())
        {
            if doc_id.as_u32() >= self.header.doc_count {
                return Err(SiltError::InvalidFormat(format!(
                    "posting doc_id {} exceeds doc_count {}",
                    doc_id.as_u32(),
                    self.header.doc_count
                )));
            }

            let mut weighted_tf = 0.0_f64;
            let mut remaining = field_mask;
            while remaining != 0 {
                let bit = u16::try_from(remaining.trailing_zeros()).unwrap_or(0);
                remaining &= remaining.saturating_sub(1);
                let tf = scratch
                    .block
                    .field_tfs
                    .get(tf_idx)
                    .copied()
                    .ok_or_else(|| {
                        SiltError::InvalidFormat("missing field_tf entry in block".to_owned())
                    })?;
                tf_idx = tf_idx.saturating_add(1);

                if let Some(field) = self.find_text_field(FieldId(bit))
                    && field.avg_length > 0.0
                {
                    let dl = f64::from(self.read_field_length(field, doc_id)?);
                    let norm = b.mul_add(dl / field.avg_length, 1.0 - b);
                    if norm > 0.0 {
                        weighted_tf += field.weight * f64::from(tf) / norm;
                    }
                }
            }

            if weighted_tf > 0.0 {
                let bm25f = idf * (weighted_tf * (k1 + 1.0)) / (weighted_tf + k1);
                let score_slot = scratch.doc_scores.entry(doc_id).or_insert(0.0);
                *score_slot += bm25f;

                if want_explain {
                    scratch
                        .doc_terms
                        .entry(doc_id)
                        .or_default()
                        .push(TermExplain {
                            query_term: token.to_owned(),
                            matched_term: token.to_owned(),
                            match_kind: MatchKind::Exact,
                            decay: MatchKind::Exact.decay(),
                            bm25f,
                            contribution: bm25f,
                        });
                }
            }
        }

        if tf_idx != scratch.block.field_tfs.len() {
            return Err(SiltError::InvalidFormat(
                "unconsumed field_tf entries in decoded block".to_owned(),
            ));
        }
        Ok(())
    }

    fn find_text_field(&self, field_id: FieldId) -> Option<&RuntimeTextField> {
        self.text_fields.iter().find(|f| f.id == field_id)
    }
}

fn parse_and_validate_toc(
    bytes: &[u8],
    header: &FileHeader,
    payload_end: usize,
) -> Result<(Vec<TocEntry>, BTreeMap<SectionKind, ByteRange>)> {
    if !header.toc_offset.is_aligned_8() {
        return Err(SiltError::InvalidFormat(
            "TOC offset is not 8-byte aligned".to_owned(),
        ));
    }
    let entry_size_u64 = u64::try_from(TOC_ENTRY_SIZE).unwrap_or(24);
    if header.toc_len.checked_rem(entry_size_u64) != Some(0) {
        return Err(SiltError::InvalidFormat(format!(
            "TOC byte length {} is not a multiple of {TOC_ENTRY_SIZE}",
            header.toc_len
        )));
    }

    let toc_range = ByteRange::from_offset_len(header.toc_offset, header.toc_len, payload_end)?;
    let toc_bytes = toc_range.slice(bytes)?;
    let count = toc_bytes.len() / TOC_ENTRY_SIZE;

    let mut toc = Vec::with_capacity(count);
    let mut sections = BTreeMap::new();

    for idx in 0..count {
        let start = idx.saturating_mul(TOC_ENTRY_SIZE);
        let entry = TocEntry::decode(
            toc_bytes
                .get(start..start.saturating_add(TOC_ENTRY_SIZE))
                .ok_or_else(|| SiltError::InvalidFormat("truncated TOC slice".to_owned()))?,
        )?;
        if !entry.offset.is_aligned_8() {
            return Err(SiltError::InvalidFormat(format!(
                "section {:?} offset {} is not 8-byte aligned",
                entry.kind,
                entry.offset.as_u64()
            )));
        }
        let sec_range = ByteRange::from_offset_len(entry.offset, entry.len, payload_end)?;
        if sections.insert(entry.kind, sec_range).is_some() {
            return Err(SiltError::InvalidFormat(format!(
                "duplicate TOC section kind: {:?}",
                entry.kind
            )));
        }
        toc.push(entry);
    }

    Ok((toc, sections))
}

fn require_section(
    sections: &BTreeMap<SectionKind, ByteRange>,
    kind: SectionKind,
) -> Result<ByteRange> {
    sections
        .get(&kind)
        .copied()
        .ok_or_else(|| SiltError::InvalidFormat(format!("missing required section: {kind:?}")))
}

fn validate_metadata(metadata: &IndexMetadata) -> Result<()> {
    if !metadata.bm25_k1.is_finite() || metadata.bm25_k1 < 0.0 {
        return Err(SiltError::InvalidFormat(
            "invalid metadata bm25_k1".to_owned(),
        ));
    }
    if !metadata.bm25_b.is_finite() || !(0.0..=1.0).contains(&metadata.bm25_b) {
        return Err(SiltError::InvalidFormat(
            "invalid metadata bm25_b".to_owned(),
        ));
    }
    if metadata.text_fields.is_empty() || metadata.text_fields.len() > 16 {
        return Err(SiltError::InvalidFormat(format!(
            "unsupported text_fields count: {} (expected 1..=16)",
            metadata.text_fields.len()
        )));
    }
    for field in &metadata.text_fields {
        if field.id.as_u16() >= 16 {
            return Err(SiltError::InvalidFormat(format!(
                "text field id {} exceeds 15 (u16 field_mask limit)",
                field.id.as_u16()
            )));
        }
        if !field.weight.is_finite()
            || field.weight < 0.0
            || !field.avg_length.is_finite()
            || field.avg_length < 0.0
        {
            return Err(SiltError::InvalidFormat(format!(
                "invalid weight or avg_length for text field `{}`",
                field.name
            )));
        }
    }
    Ok(())
}

fn validate_fast_fields(
    header: &FileHeader,
    metadata: &IndexMetadata,
    fast_fields_range: ByteRange,
) -> Result<(ByteRange, Vec<RuntimeTextField>)> {
    let section_len = fast_fields_range
        .end
        .saturating_sub(fast_fields_range.start);
    let mut columns: HashMap<&str, (FastFieldKind, ByteRange)> =
        HashMap::with_capacity(metadata.fast_fields.len());

    for col in &metadata.fast_fields {
        if !col.offset.is_aligned_8() {
            return Err(SiltError::InvalidFormat(format!(
                "fast field `{}` offset is not 8-byte aligned",
                col.name
            )));
        }
        let expected_len = u64::from(header.doc_count)
            .checked_mul(col.kind.element_size())
            .ok_or_else(|| SiltError::InvalidFormat("fast field length overflow".to_owned()))?;
        if col.len != expected_len {
            return Err(SiltError::InvalidFormat(format!(
                "fast field `{}` byte length {} != doc_count * element_size ({expected_len})",
                col.name, col.len
            )));
        }
        let rel = ByteRange::from_offset_len(col.offset, col.len, section_len)?;
        let abs = ByteRange {
            start: fast_fields_range.start.saturating_add(rel.start),
            end: fast_fields_range.start.saturating_add(rel.end),
        };
        if columns.insert(col.name.as_str(), (col.kind, abs)).is_some() {
            return Err(SiltError::InvalidFormat(format!(
                "duplicate fast field column `{}`",
                col.name
            )));
        }
    }

    let (ext_kind, external_id_range) =
        columns.get(EXTERNAL_ID_COLUMN).copied().ok_or_else(|| {
            SiltError::InvalidFormat(format!(
                "missing required fast field `{EXTERNAL_ID_COLUMN}`"
            ))
        })?;
    if ext_kind != FastFieldKind::I64 {
        return Err(SiltError::InvalidFormat(format!(
            "fast field `{EXTERNAL_ID_COLUMN}` must be I64"
        )));
    }

    let mut text_fields = Vec::with_capacity(metadata.text_fields.len());
    for tf in &metadata.text_fields {
        let dl_col = field_length_column_name(tf.id);
        let (dl_kind, dl_range) = columns.get(dl_col.as_str()).copied().ok_or_else(|| {
            SiltError::InvalidFormat(format!("missing field-length fast field `{dl_col}`"))
        })?;
        if dl_kind != FastFieldKind::U32 {
            return Err(SiltError::InvalidFormat(format!(
                "field-length fast field `{dl_col}` must be U32"
            )));
        }
        text_fields.push(RuntimeTextField {
            id: tf.id,
            weight: tf.weight,
            avg_length: tf.avg_length,
            dl_range,
        });
    }

    text_fields.sort_by_key(|field| field.id);
    if text_fields
        .windows(2)
        .any(|pair| pair.first().map(|f| f.id) == pair.get(1).map(|f| f.id))
    {
        return Err(SiltError::InvalidFormat(
            "duplicate FieldId in metadata text_fields".to_owned(),
        ));
    }

    Ok((external_id_range, text_fields))
}
