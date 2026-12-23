#![forbid(unsafe_code)]
//! Read-only `.silt` v1 index reader and 6-stage search pipeline.
//!
//! Combines FST typo/prefix/synonym expansion, Roaring Bitmap filters and `and_cardinality`
//! facets, numeric Fast Field range filters, Block-Max WAND Top-K retrieval, and full
//! merchandising (business boosts, affinity, rules, diversity, pinning, and explain).

use std::borrow::Cow;
use std::collections::{BTreeMap, BTreeSet, HashMap, HashSet};
use std::ops::Bound;
use std::panic::{AssertUnwindSafe, catch_unwind};
#[cfg(all(feature = "mmap", not(target_family = "wasm")))]
use std::path::Path;
use std::sync::OnceLock;

use fst::Map;
use roaring::RoaringBitmap;
use serde::{Deserialize, Serialize};

use crate::automaton::{TokenExpandOptions, VocabMatch, expand_vocabulary};
use crate::crypto::{SiltKey, decrypt_silt_bytes, is_encrypted_silt};
use crate::error::{Result, SiltError};
use crate::facets::FacetStore;
use crate::filter::{FilterExpr, FilterValue, OptionalFilterGroup, parse_algolia_filters};
use crate::format::{
    EXTERNAL_ID_COLUMN, FacetFieldMeta, FastFieldKind, FileFooter, FileHeader,
    HierarchicalFacetMeta, IndexMetadata, RenderingContent, SectionKind, TERM_ENTRY_SIZE,
    TOC_ENTRY_SIZE, TermTableEntry, TextFieldMeta, TocEntry, compute_schema_hash, crc32c,
    field_length_column_name, read_f32_le, read_i64_le, read_u32_le, read_u64_le,
};
use crate::geo::{
    AroundPrecision, AroundRadius, BoundedPolygon, GEO_LAT_COLUMN, GEO_LNG_COLUMN, GeoBoundingBox,
    GeoOrigin, GeoPoint, RadiusFilter, compute_minimum_around_radius_cutoff,
};
use crate::highlight::{
    DEFAULT_HIGHLIGHT_POST_TAG, DEFAULT_HIGHLIGHT_PRE_TAG, DEFAULT_SNIPPET_ELLIPSIS_TEXT,
    HighlightNode, HighlightPlan, PartialMatches, SnippetNode, parse_snippet_attribute_spec,
};
use crate::infix::{InfixScripts, KanaInfixDictionary};
use crate::language::{apply_stop_word_removal, expand_plural_and_variant_forms};
use crate::merchandising::{
    BoostNorm, EvaluatedRules, apply_organic_diversity, evaluate_rules_with_options,
    parse_affinity_entries,
};
#[cfg(all(feature = "mmap", not(target_family = "wasm")))]
use crate::mmap::MappedFile;
use crate::positions::{filter_bitmap_by_phrase, validate_positions_section};
use crate::postings::{BLOCK_HEADER_SIZE, BlockHeader, decode_block_doc_ids_masked};
use crate::query::{
    FacetBucket, FacetSortOrder, FacetStats, FilterPredicate, MatchKind, NumericRange, Query,
    QueryType, RankingInfo, RatingFacetSpec, RemoveWordsIfNoResults, ScoreExplain, SearchHit,
    SearchPolicy, SearchResponse, SortOrder, TypoToleranceMode, attach_geo_ranking_info,
    build_ranking_info, generate_query_id, relevancy_score_threshold,
};
use crate::stored::{StoredDocsReader, parse_stored_fields};
use crate::text::{
    DEFAULT_MIN_WORD_SIZE_1_TYPO, DEFAULT_MIN_WORD_SIZE_2_TYPOS, ParsedAdvancedQuery,
    QueryTokenSpec, max_typo_distance_with_thresholds, normalize_text, parse_advanced_query,
    text_contains_exact_phrase, tokenize_query,
};
use crate::types::{ByteOffset, DocId, FieldId, TermId};
use crate::wand::{
    BitmapFilter, GroupCursor, PostingScorer, Rarity, TermCursor, WandHit, WandStats,
    block_max_wand, first_by_score_with_ties, score_bitmap_docs, score_single_doc,
};
use crate::{FOOTER_SIZE, HEADER_SIZE};

/// Backing byte storage for an immutable `.silt` snapshot.
#[derive(Debug)]
enum IndexBacking {
    #[cfg(all(feature = "mmap", not(target_family = "wasm")))]
    Mapped(MappedFile),
    Owned(Vec<u8>),
    /// Plaintext bytes decrypted in memory from an encrypted `.silt` envelope; automatically
    /// zeroized from RAM when the [`Index`] is dropped.
    Decrypted(zeroize::Zeroizing<Vec<u8>>),
}

impl IndexBacking {
    fn as_bytes(&self) -> &[u8] {
        match self {
            #[cfg(all(feature = "mmap", not(target_family = "wasm")))]
            Self::Mapped(mapped) => mapped.as_bytes(),
            Self::Owned(vec) => vec.as_slice(),
            Self::Decrypted(vec) => vec.as_slice(),
        }
    }

    const fn is_decrypted(&self) -> bool {
        matches!(self, Self::Decrypted(_))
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

/// Optional [`SectionKind::KanaInfix`] section.
///
/// Its checksum is computed on first use instead of on open, so cold opens stay O(1) and queries
/// that never need the dictionary never pay for it.
#[derive(Debug)]
struct KanaInfixSection {
    range: ByteRange,
    scripts: InfixScripts,
    expected_crc32c: u32,
    actual_crc32c: OnceLock<u32>,
}

/// Optional stored documents, in whichever of the two section kinds the index carries.
#[derive(Debug, Clone, Copy)]
struct StoredSection {
    range: ByteRange,
    compressed: bool,
}

impl StoredSection {
    fn parse(
        bytes: &[u8],
        sections: &BTreeMap<SectionKind, ByteRange>,
        doc_count: u32,
    ) -> Result<Option<Self>> {
        let plain = sections.get(&SectionKind::StoredDocs);
        let compressed = sections.get(&SectionKind::CompressedStoredDocs);
        let section = match (plain, compressed) {
            (None, None) => return Ok(None),
            (Some(_), Some(_)) => {
                return Err(SiltError::InvalidFormat(
                    "both plain and compressed stored_docs sections are present".to_owned(),
                ));
            }
            (Some(&range), None) => Self {
                range,
                compressed: false,
            },
            (None, Some(&range)) => Self {
                range,
                compressed: true,
            },
        };
        section.reader(bytes, doc_count)?;
        Ok(Some(section))
    }

    fn reader(self, bytes: &[u8], doc_count: u32) -> Result<StoredDocsReader<'_>> {
        StoredDocsReader::new(self.range.slice(bytes)?, self.compressed, doc_count)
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

/// Validated numeric Fast Field column descriptor.
#[derive(Debug, Clone, Copy)]
struct RuntimeFastColumn {
    kind: FastFieldKind,
    range: ByteRange,
}

/// Resolved explicit sort clause.
#[derive(Debug, Clone, Copy)]
enum ResolvedSort {
    Score(SortOrder),
    FastField(RuntimeFastColumn, SortOrder),
    GeoDistance(SortOrder),
}

/// Business boost clause on an existing Fast Field column.
#[derive(Debug, Clone, Copy)]
struct ResolvedBoost {
    col: RuntimeFastColumn,
    norm: BoostNorm,
    weight: f64,
}

/// Comparable Fast Field or geo-distance value preserving exact precision.
#[derive(Debug, Clone, Copy)]
enum SortKey {
    I64(i64),
    F64(f64),
    GeoDist(Option<u64>),
}

impl SortKey {
    fn cmp_with_order(self, other: Self, order: SortOrder) -> std::cmp::Ordering {
        match (self, other) {
            (Self::GeoDist(Some(a)), Self::GeoDist(Some(b))) => match order {
                SortOrder::Asc => a.cmp(&b),
                SortOrder::Desc => b.cmp(&a),
            },
            // Missing geo coordinates always sort last regardless of direction.
            (Self::GeoDist(Some(_)), Self::GeoDist(None)) => std::cmp::Ordering::Less,
            (Self::GeoDist(None), Self::GeoDist(Some(_))) => std::cmp::Ordering::Greater,
            (Self::GeoDist(None), Self::GeoDist(None)) => std::cmp::Ordering::Equal,
            (a, b) => match order {
                SortOrder::Asc => a.cmp_asc(b),
                SortOrder::Desc => b.cmp_asc(a),
            },
        }
    }

    fn cmp_asc(self, other: Self) -> std::cmp::Ordering {
        match (self, other) {
            (Self::I64(a), Self::I64(b)) => a.cmp(&b),
            (Self::F64(a), Self::F64(b)) => a.total_cmp(&b),
            (Self::I64(a), Self::F64(b)) => i64_to_f64(a).total_cmp(&b),
            (Self::F64(a), Self::I64(b)) => a.total_cmp(&i64_to_f64(b)),
            (Self::GeoDist(a), Self::GeoDist(b)) => a.cmp(&b),
            (Self::GeoDist(_), _) => std::cmp::Ordering::Greater,
            (_, Self::GeoDist(_)) => std::cmp::Ordering::Less,
        }
    }
}

/// Prepared geographic filter evaluated against `__geo_lat` / `__geo_lng` columns.
enum PreparedGeoFilter {
    Shapes {
        boxes: Vec<GeoBoundingBox>,
        polygons: Vec<BoundedPolygon>,
    },
    Radius(RadiusFilter),
    MinimumRadius {
        center: GeoPoint,
        min_radius_meters: u64,
        target_k: usize,
    },
}

enum GeoFilterPlan {
    Unfiltered,
    Unsatisfiable,
    Filter(PreparedGeoFilter),
}

/// Prepared query filter state combining Roaring facet bitmap, numeric range predicates,
/// optional composite boolean [`FilterExpr`], and optional geographic spatial filter.
struct PreparedFilters {
    facet_allowed: Option<RoaringBitmap>,
    range_filters: Vec<(RuntimeFastColumn, NumericRange)>,
    filter_expr: Option<FilterExpr>,
    geo_filter: Option<PreparedGeoFilter>,
}

type ResolvedOptionalGroup<'a> = Vec<(Option<&'a RoaringBitmap>, f64, bool)>;

/// Re-ranked organic candidate carrying final score and optional explanation.
#[derive(Debug, Clone)]
struct RankedCandidate {
    doc_id: DocId,
    external_id: i64,
    score: f64,
    /// Boxed because most queries leave both empty, and sorting moves the whole candidate.
    explain: Option<Box<ScoreExplain>>,
    ranking_info: Option<Box<RankingInfo>>,
}

impl RankedCandidate {
    fn into_hit(self, pinned: bool) -> SearchHit {
        SearchHit {
            doc_id: self.doc_id,
            external_id: self.external_id,
            score: self.score,
            pinned,
            explain: self.explain.map(|explain| *explain),
            ranking_info: self.ranking_info.map(|info| *info),
            fields: None,
            highlights: None,
            highlight_result: None,
            snippet_result: None,
        }
    }
}

/// Bundled facet buckets, numeric stats, and cumulative rating counts over a matched bitmap.
struct FacetAggregations {
    facets: BTreeMap<String, Vec<FacetBucket>>,
    facets_stats: BTreeMap<String, FacetStats>,
    rating_facets: BTreeMap<String, Vec<FacetBucket>>,
}

/// Stage 3–4 candidate retrieval output (total eligible hits, facet buckets, numeric stats, Top-K organic hits).
struct RetrievalResult {
    total_hits: u64,
    facets: BTreeMap<String, Vec<FacetBucket>>,
    facets_stats: BTreeMap<String, FacetStats>,
    rating_facets: BTreeMap<String, Vec<FacetBucket>>,
    candidates: Vec<WandHit>,
}

/// Combined Stage 3–5 output after retrieval, re-ranking, and optional `distinct` deduplication.
struct RankedStageResult {
    total_hits: u64,
    facets: BTreeMap<String, Vec<FacetBucket>>,
    facets_stats: BTreeMap<String, FacetStats>,
    rating_facets: BTreeMap<String, Vec<FacetBucket>>,
    organic: Vec<RankedCandidate>,
}

#[derive(Debug, Clone)]
struct ExpandedTermItem {
    matched: VocabMatch,
    entry: TermTableEntry,
    field_mask: u16,
}

/// Vocabulary terms matched by one query token.
#[derive(Debug, Clone)]
struct ExpandedGroup {
    query_term: String,
    /// Whether the token also matches the start of longer terms (`query_type`).
    allow_prefix: bool,
    terms: Vec<ExpandedTermItem>,
}

/// Number of documents that a term counts as being in at least, by how it matched the token.
///
/// A term that only resembles the token never counts as rarer than a closer match. Otherwise
/// `saori-machi` would outrank every document about `machi`, and `koharu` those about `ohara` while
/// `ohar` is typed.
#[derive(Debug, Default)]
struct MinFrequencies {
    prefix: u32,
    infix: u32,
    typo1: u32,
    typo2: u32,
}

impl MinFrequencies {
    fn new(terms: &[ExpandedTermItem]) -> Self {
        let (mut exact, mut prefix, mut infix, mut typo1) = (0, 0, 0, 0);
        for item in terms {
            let highest = match item.matched.kind {
                MatchKind::Exact => &mut exact,
                MatchKind::Prefix => &mut prefix,
                MatchKind::Infix => &mut infix,
                MatchKind::Typo1 => &mut typo1,
                MatchKind::Typo2 | MatchKind::Synonym => continue,
            };
            *highest = item.entry.df.max(*highest);
        }
        let up_to_prefix = prefix.max(exact);
        let up_to_infix = infix.max(up_to_prefix);
        Self {
            prefix: exact,
            infix: up_to_prefix,
            typo1: up_to_infix,
            typo2: typo1.max(up_to_infix),
        }
    }

    /// Synonyms mean the same as the token, so they keep their own rarity.
    const fn of(&self, kind: MatchKind) -> u32 {
        match kind {
            MatchKind::Exact | MatchKind::Synonym => 0,
            MatchKind::Prefix => self.prefix,
            MatchKind::Infix => self.infix,
            MatchKind::Typo1 => self.typo1,
            MatchKind::Typo2 => self.typo2,
        }
    }
}

/// Resolved query text execution plan after applying `restrict_searchable_attributes`,
/// `typo_tolerance`, `query_type`, `match_all_terms`, `optional_words`, and
/// `remove_words_if_no_results`.
struct ResolvedTextPlan {
    active_tokens: Vec<String>,
    expanded_groups: Vec<ExpandedGroup>,
    total_expanded_terms: usize,
    precomputed_eligible: Option<RoaringBitmap>,
    uses_field_mask: bool,
}

/// Diagnostic summary returned by [`Index::info`] (and `silt inspect`).
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[expect(
    clippy::struct_excessive_bools,
    reason = "each flag reports one independent optional capability in the info JSON"
)]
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
    /// Categorical facet fields backed by Roaring Bitmaps.
    pub facet_fields: Vec<FacetFieldMeta>,
    /// Optional string dictionaries for string / `string[]` facet fields.
    #[serde(default)]
    pub facet_dictionaries: BTreeMap<String, Vec<String>>,
    /// Optional hierarchical facet trees grouping ordered string facet levels (`lvl0`, `lvl1`, ...).
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub hierarchical_facets: Vec<HierarchicalFacetMeta>,
    /// User-defined numeric Fast Field names sorted alphabetically.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub fast_fields: Vec<String>,
    /// Field names stored in the optional `StoredDocs` section.
    #[serde(default)]
    pub stored_fields: Vec<String>,
    /// Optional default grouping attribute used by `Query::distinct`.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub attribute_for_distinct: Option<String>,
    /// Optional Algolia-compatible `renderingContent` metadata (`facetOrdering`).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub rendering_content: Option<RenderingContent>,
    /// TOC entries recorded in the file.
    pub sections: Vec<TocEntry>,
    /// `true` when this index stores geographic `_geoloc` coordinate Fast Fields (`__geo_lat`/`__geo_lng`).
    #[serde(default)]
    pub has_geo: bool,
    /// `true` when this index includes optional positional postings (`SectionKind::Positions = 8`).
    #[serde(default)]
    pub has_positions: bool,
    /// `true` when this index matches inside kana compounds (`SectionKind::KanaInfix = 9`).
    #[serde(default)]
    pub has_kana_infix: bool,
    /// `true` when this index matches inside ASCII words (`SectionKind::KanaInfix = 9`).
    #[serde(default)]
    pub has_ascii_infix: bool,
    /// `true` when this index was decrypted from a `SILTENC\0` encrypted envelope.
    #[serde(default)]
    pub encrypted: bool,
}

/// Document ids gathered from short posting lists before they are merged into a bitmap.
const SHORT_LIST_BATCH_DOCS: usize = 65_536;

/// Fewest postings for which a flat bit array over all documents pays for being cleared.
const DENSE_COLLECT_MIN_POSTINGS: u64 = 4_096;

/// Sparsest group (documents per posting) that is still gathered in the flat bit array.
const DENSE_COLLECT_DOCS_PER_POSTING: u64 = 256;

/// Smallest buffer of [`select_top_k`], so that a tiny `top_k` does not trim after every few documents.
const MIN_TOP_K_BUFFER: usize = 1_024;

/// Sparsest result set (documents per hit) for which numeric columns are scanned as a whole.
const COLUMN_SCAN_DOCS_PER_HIT: u64 = 4;

/// Cost of finding the group of one document in a hash map, in document reads.
const DISTINCT_HASH_READS: u64 = 20;

/// Reusable scratch buffers for low-allocation hot query execution.
#[derive(Debug, Default)]
pub struct SearchScratch {
    raw_deltas: Vec<u32>,
    mask_scratch: Vec<u32>,
    doc_ids: Vec<u32>,
    dense_bits: Vec<u8>,
}

impl SearchScratch {
    /// Creates an empty reusable scratch buffer set.
    #[must_use]
    pub fn new() -> Self {
        Self::default()
    }

    fn clear(&mut self) {
        self.raw_deltas.clear();
        self.mask_scratch.clear();
        self.doc_ids.clear();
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
    facets_range: Option<ByteRange>,
    stored_docs: Option<StoredSection>,
    positions_range: Option<ByteRange>,
    kana_infix: Option<KanaInfixSection>,
    facet_store: FacetStore,
    facet_name_to_id: HashMap<String, FieldId>,
    facet_label_to_id: HashMap<String, HashMap<String, i64>>,
    external_id_range: ByteRange,
    external_id_fallback: OnceLock<HashMap<i64, DocId>>,
    fast_field_bounds: OnceLock<BTreeMap<String, (f64, f64)>>,
    fast_columns: HashMap<String, RuntimeFastColumn>,
    geo_lat_col: Option<RuntimeFastColumn>,
    geo_lng_col: Option<RuntimeFastColumn>,
    text_fields: Vec<RuntimeTextField>,
}

impl Index {
    /// Opens an immutable `.silt` file via `mmap` and performs O(1) structural validation.
    ///
    /// Returns [`SiltError::EncryptionKeyRequired`] if the file is an encrypted `SILTENC\0`
    /// envelope (use [`Index::open_with_key`] instead).
    ///
    /// # Errors
    /// Returns [`SiltError`] if the file cannot be mapped, requires a key, or violates any `.silt` v1 invariant.
    #[cfg(all(feature = "mmap", not(target_family = "wasm")))]
    pub fn open(path: impl AsRef<Path>) -> Result<Self> {
        let mapped = MappedFile::open(path)?;
        if is_encrypted_silt(mapped.as_bytes()) {
            return Err(SiltError::EncryptionKeyRequired);
        }
        Self::parse(IndexBacking::Mapped(mapped))
    }

    /// Opens an immutable `.silt` file (encrypted `SILTENC\0` or plaintext `SILTIDX\0`).
    ///
    /// Encrypted files are authenticated and decrypted into a `zeroize::Zeroizing` in-memory
    /// buffer (plaintext never touches disk and is wiped from RAM on drop). Plaintext files are
    /// mapped read-only via `mmap`.
    ///
    /// # Errors
    /// Returns [`SiltError`] if the file cannot be read, decryption fails, or structural checks fail.
    #[cfg(all(feature = "mmap", not(target_family = "wasm")))]
    pub fn open_with_key(path: impl AsRef<Path>, key: &SiltKey) -> Result<Self> {
        let mapped = MappedFile::open(path)?;
        if is_encrypted_silt(mapped.as_bytes()) {
            let plain = decrypt_silt_bytes(mapped.as_bytes(), key)?;
            Self::parse(IndexBacking::Decrypted(plain))
        } else {
            Self::parse(IndexBacking::Mapped(mapped))
        }
    }

    /// Parses and validates a plaintext `.silt` v1 image from an owned byte vector.
    ///
    /// Returns [`SiltError::EncryptionKeyRequired`] if `bytes` is an encrypted `SILTENC\0`
    /// envelope (use [`Index::from_bytes_with_key`] instead).
    ///
    /// # Errors
    /// Returns [`SiltError`] if the buffer requires a key or violates any `.silt` v1 invariant.
    pub fn from_bytes(bytes: Vec<u8>) -> Result<Self> {
        if is_encrypted_silt(&bytes) {
            return Err(SiltError::EncryptionKeyRequired);
        }
        Self::parse(IndexBacking::Owned(bytes))
    }

    /// Parses and validates an encrypted (`SILTENC\0`) or plaintext (`SILTIDX\0`) `.silt` buffer.
    ///
    /// Works on all targets including WebAssembly (`wasm32-unknown-unknown`), iOS, and Android.
    ///
    /// # Errors
    /// Returns [`SiltError`] if decryption or structural validation fails.
    pub fn from_bytes_with_key(bytes: Vec<u8>, key: &SiltKey) -> Result<Self> {
        if is_encrypted_silt(&bytes) {
            let plain = decrypt_silt_bytes(&bytes, key)?;
            Self::parse(IndexBacking::Decrypted(plain))
        } else {
            Self::parse(IndexBacking::Owned(bytes))
        }
    }

    /// Returns `true` if this index was opened by decrypting a `SILTENC\0` encrypted envelope.
    #[must_use]
    pub const fn is_encrypted(&self) -> bool {
        self.backing.is_decrypted()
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
        let facets_range = sections.get(&SectionKind::RoaringFacets).copied();
        let stored_docs = StoredSection::parse(bytes, &sections, header.doc_count)?;
        let positions_range = sections.get(&SectionKind::Positions).copied();
        if let Some(range) = positions_range {
            validate_positions_section(range.slice(bytes)?, header.term_count)?;
        }

        let meta_bytes = meta_range.slice(bytes)?;
        if compute_schema_hash(meta_bytes) != header.schema_hash {
            return Err(SiltError::InvalidFormat(
                "metadata schema_hash mismatch".to_owned(),
            ));
        }
        let metadata: IndexMetadata = serde_json::from_slice(meta_bytes)
            .map_err(|err| SiltError::InvalidFormat(format!("invalid metadata JSON: {err}")))?;
        validate_metadata(&metadata)?;
        let kana_infix = parse_kana_infix_section(
            bytes,
            &toc,
            &sections,
            header.term_count,
            metadata.infix_scripts.unwrap_or(InfixScripts::KANA),
        )?;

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

        let (facet_store, facet_name_to_id, facet_label_to_id) =
            parse_facets_and_labels(bytes, facets_range, &metadata)?;

        let (external_id_range, fast_columns, text_fields) =
            validate_fast_fields(&header, &metadata, fast_fields_range)?;
        let (geo_lat_col, geo_lng_col) = detect_geo_columns(&fast_columns);

        Ok(Self {
            backing,
            header,
            footer,
            toc,
            metadata,
            vocab_range,
            term_table_range,
            postings_range,
            facets_range,
            stored_docs,
            positions_range,
            kana_infix,
            facet_store,
            facet_name_to_id,
            facet_label_to_id,
            external_id_range,
            external_id_fallback: OnceLock::new(),
            fast_field_bounds: OnceLock::new(),
            fast_columns,
            geo_lat_col,
            geo_lng_col,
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
            facet_fields: self.metadata.facet_fields.clone(),
            facet_dictionaries: self.metadata.facet_dictionaries.clone(),
            hierarchical_facets: self.metadata.hierarchical_facets.clone(),
            fast_fields: self.fast_field_names(),
            stored_fields: self.metadata.stored_fields.clone(),
            attribute_for_distinct: self.metadata.attribute_for_distinct.clone(),
            rendering_content: self.metadata.rendering_content.clone(),
            sections: self.toc.clone(),
            has_geo: self.has_geo(),
            has_positions: self.has_positions(),
            has_kana_infix: self.has_kana_infix(),
            has_ascii_infix: self.has_ascii_infix(),
            encrypted: self.backing.is_decrypted(),
        }
    }

    /// Returns `true` when this index stores geographic `_geoloc` columns (`__geo_lat`/`__geo_lng`).
    #[must_use]
    pub const fn has_geo(&self) -> bool {
        self.geo_lat_col.is_some() && self.geo_lng_col.is_some()
    }

    /// Returns `true` when this index contains the optional positional postings section
    /// (`SectionKind::Positions = 8`).
    #[must_use]
    pub const fn has_positions(&self) -> bool {
        self.positions_range.is_some()
    }

    /// Returns `true` when this index contains the kana suffixes of the optional infix dictionary
    /// (`SectionKind::KanaInfix = 9`).
    #[must_use]
    pub const fn has_kana_infix(&self) -> bool {
        match &self.kana_infix {
            Some(section) => section.scripts.kana,
            None => false,
        }
    }

    /// Returns `true` when this index contains the ASCII suffixes of the optional infix dictionary
    /// (`SectionKind::KanaInfix = 9`).
    #[must_use]
    pub const fn has_ascii_infix(&self) -> bool {
        match &self.kana_infix {
            Some(section) => section.scripts.ascii,
            None => false,
        }
    }

    /// Returns the infix dictionary if it can contain matches for `token`.
    ///
    /// Checking the script first keeps the checksum of the section unread for all other tokens.
    fn infix_dictionary_for_token(&self, token: &str) -> Result<Option<KanaInfixDictionary<'_>>> {
        let Some(section) = &self.kana_infix else {
            return Ok(None);
        };
        if !section.scripts.match_token(token) {
            return Ok(None);
        }
        let bytes = section.range.slice(self.backing.as_bytes())?;
        let actual = *section.actual_crc32c.get_or_init(|| crc32c(bytes));
        if actual != section.expected_crc32c {
            return Err(SiltError::ChecksumMismatch {
                expected: section.expected_crc32c,
                actual,
            });
        }
        KanaInfixDictionary::parse(bytes, self.header.term_count).map(Some)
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

    /// Returns user-defined numeric Fast Field names sorted alphabetically (excluding internal
    /// `__external_id` and `__dl_*` columns).
    #[must_use]
    pub fn fast_field_names(&self) -> Vec<String> {
        let mut names: Vec<String> = self
            .fast_columns
            .keys()
            .filter(|name| !name.starts_with("__"))
            .cloned()
            .collect();
        names.sort();
        names
    }

    /// Returns the metadata stored in this index: its fields, facet labels, synonyms and rules.
    #[must_use]
    pub const fn metadata(&self) -> &IndexMetadata {
        &self.metadata
    }

    /// Computes finite `(min, max)` bounds for every user-defined numeric Fast Field.
    ///
    /// Reads every value on the first call only, because an index never changes.
    ///
    /// # Errors
    /// Returns [`SiltError::InvalidFormat`] if any Fast Field byte range is out of bounds.
    pub fn fast_field_bounds(&self) -> Result<BTreeMap<String, (f64, f64)>> {
        if let Some(bounds) = self.fast_field_bounds.get() {
            return Ok(bounds.clone());
        }
        let bounds = self.scan_fast_field_bounds()?;
        Ok(self.fast_field_bounds.get_or_init(|| bounds).clone())
    }

    fn scan_fast_field_bounds(&self) -> Result<BTreeMap<String, (f64, f64)>> {
        let mut bounds = BTreeMap::new();
        if self.header.doc_count == 0 {
            return Ok(bounds);
        }
        let bytes = self.backing.as_bytes();
        for (name, &col) in &self.fast_columns {
            if name.starts_with("__") {
                continue;
            }
            let slice = col.range.slice(bytes)?;
            let mut min_v = f64::INFINITY;
            let mut max_v = f64::NEG_INFINITY;
            let mut record = |v: f64| {
                if v.is_finite() {
                    min_v = min_v.min(v);
                    max_v = max_v.max(v);
                }
            };
            match col.kind {
                FastFieldKind::I64 => {
                    for &arr in slice.as_chunks::<8>().0 {
                        record(i64_to_f64(i64::from_le_bytes(arr)));
                    }
                }
                FastFieldKind::U32 => {
                    for &arr in slice.as_chunks::<4>().0 {
                        record(f64::from(u32::from_le_bytes(arr)));
                    }
                }
                FastFieldKind::F32 => {
                    for &arr in slice.as_chunks::<4>().0 {
                        record(f64::from(f32::from_le_bytes(arr)));
                    }
                }
                FastFieldKind::F64 => {
                    for &arr in slice.as_chunks::<8>().0 {
                        record(f64::from_bits(u64::from_le_bytes(arr)));
                    }
                }
            }
            if min_v.is_finite() && max_v.is_finite() {
                bounds.insert(name.clone(), (min_v, max_v));
            }
        }
        Ok(bounds)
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

    /// Executes a full 6-stage search query using freshly allocated scratch buffers.
    ///
    /// # Errors
    /// Returns [`SiltError::InvalidQuery`] on invalid query parameters or
    /// [`SiltError::InvalidFormat`] if on-disk structures are corrupted.
    pub fn search(&self, query: &Query) -> Result<SearchResponse> {
        let mut scratch = SearchScratch::new();
        self.search_with_scratch(query, &mut scratch)
    }

    /// Executes a full 6-stage search query reusing caller-provided [`SearchScratch`] buffers.
    ///
    /// # Errors
    /// Returns [`SiltError::InvalidQuery`] on invalid query parameters or
    /// [`SiltError::InvalidFormat`] if on-disk structures are corrupted.
    pub fn search_with_scratch(
        &self,
        query: &Query,
        scratch: &mut SearchScratch,
    ) -> Result<SearchResponse> {
        let (response, _stats) = self.search_with_stats(query, scratch)?;
        Ok(response)
    }

    /// Executes a search query after enforcing `policy` bounds and attribute allowlists.
    ///
    /// # Errors
    /// Returns [`SiltError::InvalidQuery`] if `query` violates `policy` or is malformed, or
    /// [`SiltError::InvalidFormat`] if on-disk structures are corrupted.
    pub fn search_with_policy(
        &self,
        query: &Query,
        policy: &SearchPolicy,
    ) -> Result<SearchResponse> {
        let mut scratch = SearchScratch::new();
        self.search_with_policy_and_scratch(query, policy, &mut scratch)
    }

    /// Executes a policy-enforced search query reusing caller-provided [`SearchScratch`] buffers.
    ///
    /// # Errors
    /// Returns [`SiltError::InvalidQuery`] if `query` violates `policy` or is malformed, or
    /// [`SiltError::InvalidFormat`] if on-disk structures are corrupted.
    pub fn search_with_policy_and_scratch(
        &self,
        query: &Query,
        policy: &SearchPolicy,
        scratch: &mut SearchScratch,
    ) -> Result<SearchResponse> {
        let constrained = policy.apply(query)?;
        let mut resp = self.search_with_scratch(&constrained, scratch)?;
        if let Some(allowlist) = &policy.allowed_attributes {
            for hit in &mut resp.hits {
                if let Some(highlights) = &mut hit.highlights {
                    highlights.retain(|field, _| allowlist.iter().any(|allowed| allowed == field));
                }
                if let Some(highlight_result) = &mut hit.highlight_result {
                    highlight_result
                        .retain(|field, _| allowlist.iter().any(|allowed| allowed == field));
                }
                if let Some(snippet_result) = &mut hit.snippet_result {
                    snippet_result
                        .retain(|field, _| allowlist.iter().any(|allowed| allowed == field));
                }
            }
        }
        Ok(resp)
    }

    /// Executes a full 6-stage search query and returns Block-Max WAND pruning statistics.
    ///
    /// # Errors
    /// Returns [`SiltError::InvalidQuery`] on invalid query parameters or
    /// [`SiltError::InvalidFormat`] if on-disk structures are corrupted.
    pub fn search_with_stats(
        &self,
        query: &Query,
        scratch: &mut SearchScratch,
    ) -> Result<(SearchResponse, WandStats)> {
        query.validate()?;
        scratch.clear();

        let mut stats = WandStats::default();
        let normalized_q = normalize_text(&query.q);
        let rules = evaluate_rules_with_options(
            &self.metadata.rules,
            &normalized_q,
            &query.exclude,
            query.enable_rules,
            &query.rule_contexts,
        );
        let mut excluded_bm = self.resolve_excluded_bitmap(&rules)?;
        let affinities = parse_affinity_entries(&query.affinity)?;
        let resolved_affinities = self.resolve_affinity_bitmaps(&affinities)?;
        let resolved_optional = self.resolve_optional_filter_groups(&query.optional_filters)?;
        let resolved_sorts = self.resolve_sort_specs(query)?;
        let prepared = self.prepare_filters(query)?;

        let parsed_query = parse_query_tokens(query);
        if !parsed_query.excluded_tokens.is_empty() || !parsed_query.excluded_phrases.is_empty() {
            let (allowed_field_mask, _) = self.resolve_text_field_masks(query);
            self.extend_excluded_with_query_exclusions(
                &mut excluded_bm,
                &parsed_query.excluded_tokens,
                &parsed_query.excluded_phrases,
                allowed_field_mask,
                scratch,
            )?;
        }

        let text_plan = self.resolve_text_plan(
            query,
            &parsed_query,
            prepared.as_ref(),
            &excluded_bm,
            scratch,
            &mut stats,
        )?;

        let applied_relevancy_strictness =
            compute_applied_relevancy_strictness(query, !text_plan.active_tokens.is_empty());

        let needs_rerank = query_needs_rerank(query, &rules, &resolved_sorts);
        let distinct_target = self.resolve_distinct_target(query);

        let mut ranked_stage = if let Some((distinct_field, distinct_max)) = distinct_target {
            self.retrieve_and_rerank_distinct(
                query,
                &text_plan,
                prepared.as_ref(),
                &excluded_bm,
                &resolved_affinities,
                &resolved_optional,
                &rules,
                &resolved_sorts,
                applied_relevancy_strictness,
                distinct_field,
                distinct_max,
                scratch,
                &mut stats,
            )?
        } else {
            self.retrieve_and_rerank_standard(
                query,
                &text_plan,
                prepared.as_ref(),
                &excluded_bm,
                &resolved_affinities,
                &resolved_optional,
                &rules,
                &resolved_sorts,
                applied_relevancy_strictness,
                needs_rerank,
                scratch,
                &mut stats,
            )?
        };

        // Stage 6a: Apply top-window organic diversity before pinning.
        if let Some(div) = &query.diversity {
            ranked_stage.organic = apply_organic_diversity(ranked_stage.organic, div, |cand| {
                self.lookup_facet_value(&div.field, cand.doc_id)
            })?;
        }

        // Stage 6b: Apply pinning (deduplicated from organic, `exclude` always overrides `pin`).
        let combined = self.apply_pinning(
            query,
            std::mem::take(&mut ranked_stage.organic),
            &text_plan.active_tokens,
            &text_plan.expanded_groups,
            &rules,
            &resolved_affinities,
            &resolved_optional,
            prepared.as_ref(),
        )?;

        let response = self.finalize_search_response(
            query,
            combined,
            &text_plan,
            ranked_stage,
            rules,
            applied_relevancy_strictness,
        )?;
        Ok((response, stats))
    }

    fn finalize_search_response(
        &self,
        query: &Query,
        combined: Vec<SearchHit>,
        text_plan: &ResolvedTextPlan,
        ranked_stage: RankedStageResult,
        rules: EvaluatedRules,
        applied_relevancy_strictness: Option<u32>,
    ) -> Result<SearchResponse> {
        let mut hits: Vec<SearchHit> = combined
            .into_iter()
            .skip(query.offset)
            .take(query.limit)
            .collect();

        if query.attributes_to_retrieve.is_some()
            || query.highlight
            || query.attributes_to_snippet.is_some()
        {
            self.populate_stored_and_highlights(
                query,
                &text_plan.active_tokens,
                &text_plan.expanded_groups,
                &mut hits,
            )?;
        }

        let query_id = if query.click_analytics {
            Some(generate_query_id()?)
        } else {
            None
        };

        Ok(SearchResponse {
            hits,
            total_hits: ranked_stage.total_hits,
            facets: ranked_stage.facets,
            facets_stats: ranked_stage.facets_stats,
            rating_facets: ranked_stage.rating_facets,
            rendering_content: self.metadata.rendering_content.clone(),
            user_data: rules.user_data,
            applied_rules: rules.applied_rules,
            query_id,
            applied_relevancy_strictness,
        })
    }

    #[expect(
        clippy::too_many_arguments,
        reason = "standard Stage 3-5 pipeline combines retrieval and re-ranking inputs"
    )]
    fn retrieve_and_rerank_standard(
        &self,
        query: &Query,
        text_plan: &ResolvedTextPlan,
        prepared: Option<&PreparedFilters>,
        excluded_bm: &RoaringBitmap,
        resolved_affinities: &[(Option<&RoaringBitmap>, f64)],
        resolved_optional: &[ResolvedOptionalGroup<'_>],
        rules: &EvaluatedRules,
        resolved_sorts: &[ResolvedSort],
        applied_relevancy_strictness: Option<u32>,
        needs_rerank: bool,
        scratch: &mut SearchScratch,
        stats: &mut WandStats,
    ) -> Result<RankedStageResult> {
        let modifies_scores = modifies_scores(query, rules);
        let retrieval = match prepared {
            Some(filters) if text_plan.active_tokens.is_empty() => self
                .retrieve_browse_candidates(
                    query,
                    filters,
                    excluded_bm,
                    modifies_scores,
                    resolved_sorts,
                    needs_rerank,
                )?,
            Some(filters) if !text_plan.expanded_groups.is_empty() => self
                .retrieve_text_candidates(
                    query,
                    text_plan,
                    filters,
                    excluded_bm,
                    resolved_sorts,
                    applied_relevancy_strictness,
                    modifies_scores,
                    needs_rerank,
                    scratch,
                    stats,
                )?,
            _ => RetrievalResult {
                total_hits: 0,
                facets: self.empty_facet_map(&query.facets),
                facets_stats: BTreeMap::new(),
                rating_facets: empty_rating_facet_map(&query.rating_facets),
                candidates: Vec::new(),
            },
        };
        let mut organic = self.rerank_organic(
            query,
            &text_plan.active_tokens,
            retrieval.candidates,
            resolved_affinities,
            resolved_optional,
            rules,
            resolved_sorts,
            needs_rerank,
        )?;
        if !resolved_sorts.is_empty()
            && query.candidate_limit > 0
            && organic.len() > query.candidate_limit
        {
            organic.truncate(query.candidate_limit);
        }
        Ok(RankedStageResult {
            total_hits: retrieval.total_hits,
            facets: retrieval.facets,
            facets_stats: retrieval.facets_stats,
            rating_facets: retrieval.rating_facets,
            organic,
        })
    }

    #[expect(
        clippy::too_many_arguments,
        reason = "distinct deduplication combines retrieval, full-set re-ranking, and post-dedup facet aggregation"
    )]
    fn retrieve_and_rerank_distinct(
        &self,
        query: &Query,
        text_plan: &ResolvedTextPlan,
        prepared: Option<&PreparedFilters>,
        excluded_bm: &RoaringBitmap,
        resolved_affinities: &[(Option<&RoaringBitmap>, f64)],
        resolved_optional: &[ResolvedOptionalGroup<'_>],
        rules: &EvaluatedRules,
        resolved_sorts: &[ResolvedSort],
        applied_relevancy_strictness: Option<u32>,
        distinct_field: &str,
        distinct_max: usize,
        scratch: &mut SearchScratch,
        stats: &mut WandStats,
    ) -> Result<RankedStageResult> {
        let Some(filters) = prepared else {
            return Ok(RankedStageResult {
                total_hits: 0,
                facets: self.empty_facet_map(&query.facets),
                facets_stats: BTreeMap::new(),
                rating_facets: empty_rating_facet_map(&query.rating_facets),
                organic: Vec::new(),
            });
        };
        if !text_plan.active_tokens.is_empty() && text_plan.expanded_groups.is_empty() {
            return Ok(RankedStageResult {
                total_hits: 0,
                facets: self.empty_facet_map(&query.facets),
                facets_stats: BTreeMap::new(),
                rating_facets: empty_rating_facet_map(&query.rating_facets),
                organic: Vec::new(),
            });
        }

        let (eligible, raw_hits) = if text_plan.active_tokens.is_empty() {
            let eligible = self.compute_browse_eligible_bitmap(filters, excluded_bm)?;
            let raw: Vec<WandHit> = eligible
                .iter()
                .map(|raw_id| WandHit {
                    doc_id: DocId(raw_id),
                    score: 0.0,
                    terms: Vec::new(),
                })
                .collect();
            (Cow::Owned(eligible), raw)
        } else {
            let eligible = if let Some(ref pre) = text_plan.precomputed_eligible {
                Cow::Borrowed(pre)
            } else {
                let matched = self.collect_matched_doc_ids(&text_plan.expanded_groups, scratch)?;
                Cow::Owned(self.apply_filters_to_bitmap(matched, filters, excluded_bm)?)
            };
            let cursors = self.build_group_cursors(&text_plan.expanded_groups)?;
            let want_term_details = query.explain || query.get_ranking_info;
            let raw = score_bitmap_docs(cursors, &eligible, self, want_term_details, stats)?;
            if let Some(strictness) = applied_relevancy_strictness
                && strictness > 0
            {
                let (relevant, raw) = filter_wand_hits_by_strictness(raw, strictness)?;
                (Cow::Owned(relevant), raw)
            } else {
                (eligible, raw)
            }
        };

        if raw_hits.is_empty() {
            return Ok(RankedStageResult {
                total_hits: 0,
                facets: self.empty_facet_map(&query.facets),
                facets_stats: BTreeMap::new(),
                rating_facets: empty_rating_facet_map(&query.rating_facets),
                organic: Vec::new(),
            });
        }

        let ranked = self.rerank_organic(
            query,
            &text_plan.active_tokens,
            raw_hits,
            resolved_affinities,
            resolved_optional,
            rules,
            resolved_sorts,
            true,
        )?;

        let (deduped_organic, deduped_bitmap) =
            self.deduplicate_ranked(ranked, &eligible, distinct_field, distinct_max)?;
        let total_hits = deduped_bitmap.len();
        let agg = self.compute_all_aggregations(&deduped_bitmap, query)?;

        let mut organic = deduped_organic;
        if query.candidate_limit > 0 && organic.len() > query.candidate_limit {
            organic.truncate(query.candidate_limit);
        }
        Ok(RankedStageResult {
            total_hits,
            facets: agg.facets,
            facets_stats: agg.facets_stats,
            rating_facets: agg.rating_facets,
            organic,
        })
    }

    /// Keeps the first `distinct_max` candidates per value of `distinct_field`. Candidates without a
    /// facet value are never grouped.
    fn deduplicate_ranked(
        &self,
        mut ranked: Vec<RankedCandidate>,
        eligible: &RoaringBitmap,
        distinct_field: &str,
        distinct_max: usize,
    ) -> Result<(Vec<RankedCandidate>, RoaringBitmap)> {
        if let Some(&field_id) = self.facet_name_to_id.get(distinct_field) {
            let facets_sec = self.facets_section_slice()?;
            let entries = self.facet_store.entries_for_field(field_id);
            let saving = self
                .bitmap_intersection_cost(eligible.len(), entries.len())
                .saturating_add(eligible.len().saturating_mul(DISTINCT_HASH_READS));
            if let Some(ordinals) =
                self.facet_store
                    .ordinals(facets_sec, field_id, self.header.doc_count, saving)
            {
                let mut counts = vec![0_usize; entries.len()];
                ranked.retain(|cand| {
                    counts
                        .get_mut(ordinals.entry_of(cand.doc_id))
                        .is_none_or(|count| admit_to_group(count, distinct_max))
                });
            } else {
                let mut doc_to_val: HashMap<u32, i64> = HashMap::with_capacity(
                    usize::try_from(eligible.len()).unwrap_or(0).min(65_536),
                );
                for entry in entries {
                    for raw_id in eligible & entry.bitmap(facets_sec)? {
                        doc_to_val.entry(raw_id).or_insert(entry.value_key);
                    }
                }
                let mut counts: HashMap<i64, usize> = HashMap::new();
                ranked.retain(|cand| {
                    doc_to_val.get(&cand.doc_id.as_u32()).is_none_or(|&value| {
                        admit_to_group(counts.entry(value).or_insert(0), distinct_max)
                    })
                });
            }
        } else if let Some(&col) = self.fast_columns.get(distinct_field) {
            let mut counts: HashMap<u64, usize> = HashMap::new();
            let mut kept = Vec::new();
            for cand in ranked {
                let value = self.read_fast_value_f64(col, cand.doc_id)?;
                let count = counts.entry(canonical_f64_bits(value)).or_insert(0);
                if admit_to_group(count, distinct_max) {
                    kept.push(cand);
                }
            }
            ranked = kept;
        }

        let mut kept_ids: Vec<u32> = ranked.iter().map(|cand| cand.doc_id.as_u32()).collect();
        kept_ids.sort_unstable();
        let kept_bitmap = RoaringBitmap::from_sorted_iter(kept_ids)
            .map_err(|_| SiltError::InvalidFormat("duplicate ranked document".to_owned()))?;
        Ok((ranked, kept_bitmap))
    }

    fn apply_filters_to_bitmap(
        &self,
        mut matched: RoaringBitmap,
        filters: &PreparedFilters,
        excluded_bm: &RoaringBitmap,
    ) -> Result<RoaringBitmap> {
        if let Some(ref allowed) = filters.facet_allowed {
            matched &= allowed;
        }
        subtract_docs(&mut matched, excluded_bm);
        if !filters.range_filters.is_empty() {
            matched = self.filter_bitmap_by_ranges(&matched, &filters.range_filters)?;
        }
        if let Some(ref expr) = filters.filter_expr {
            matched = self.eval_filter_expr_scoped(expr, Some(&matched))?;
        }
        if let Some(ref gf) = filters.geo_filter {
            matched = self.filter_bitmap_by_geo(&matched, gf)?;
        }
        Ok(matched)
    }

    fn compute_browse_eligible_bitmap(
        &self,
        filters: &PreparedFilters,
        excluded_bm: &RoaringBitmap,
    ) -> Result<RoaringBitmap> {
        let mut eligible = match (
            &filters.facet_allowed,
            filters.range_filters.is_empty(),
            &filters.filter_expr,
        ) {
            (None, true, Some(expr)) => self.eval_filter_expr_scoped(expr, None)?,
            (Some(bm), true, expr_opt) => {
                if let Some(expr) = expr_opt {
                    self.eval_filter_expr_scoped(expr, Some(bm))?
                } else {
                    bm.clone()
                }
            }
            (Some(bm), false, expr_opt) => {
                let ranged = self.filter_bitmap_by_ranges(bm, &filters.range_filters)?;
                if let Some(expr) = expr_opt {
                    self.eval_filter_expr_scoped(expr, Some(&ranged))?
                } else {
                    ranged
                }
            }
            (None, true, None) => all_docs_bitmap(self.header.doc_count),
            (None, false, expr_opt) => {
                let ranged = self.scan_ranges(&filters.range_filters)?;
                if let Some(expr) = expr_opt {
                    self.eval_filter_expr_scoped(expr, Some(&ranged))?
                } else {
                    ranged
                }
            }
        };

        subtract_docs(&mut eligible, excluded_bm);
        if let Some(ref gf) = filters.geo_filter {
            eligible = self.filter_bitmap_by_geo(&eligible, gf)?;
        }
        Ok(eligible)
    }

    fn resolve_text_field_masks(&self, query: &Query) -> (u16, u16) {
        let allowed = match &query.restrict_searchable_attributes {
            None => u16::MAX,
            Some(attrs) if attrs.iter().any(|a| a == "*") => u16::MAX,
            Some(attrs) => {
                let mut mask = 0_u16;
                for tf in &self.metadata.text_fields {
                    if attrs.iter().any(|a| a == &tf.name) {
                        mask |= 1_u16 << tf.id.as_u16();
                    }
                }
                mask
            }
        };
        let mut disable_typo = 0_u16;
        if !query.disable_typo_tolerance_on_attributes.is_empty() {
            for tf in &self.metadata.text_fields {
                if query
                    .disable_typo_tolerance_on_attributes
                    .iter()
                    .any(|a| a == &tf.name)
                {
                    disable_typo |= 1_u16 << tf.id.as_u16();
                }
            }
        }
        (allowed, disable_typo)
    }

    /// Returns the fields in which a match counts. Fields without weight add nothing to the score, so
    /// a document that matches only there is no hit. Phrases and exclusions still look at them.
    fn scoring_field_mask(&self) -> u16 {
        let fields = self.metadata.text_fields.iter();
        fields
            .filter(|field| field.weight <= 0.0)
            .fold(u16::MAX, |mask, field| mask & !(1_u16 << field.id.as_u16()))
    }

    fn resolve_text_plan(
        &self,
        query: &Query,
        parsed: &ParsedAdvancedQuery,
        prepared: Option<&PreparedFilters>,
        excluded_bm: &RoaringBitmap,
        scratch: &mut SearchScratch,
        stats: &mut WandStats,
    ) -> Result<ResolvedTextPlan> {
        let query_tokens = &parsed.positive_tokens;
        if query_tokens.is_empty() {
            return Ok(ResolvedTextPlan {
                active_tokens: Vec::new(),
                expanded_groups: Vec::new(),
                total_expanded_terms: 0,
                precomputed_eligible: None,
                uses_field_mask: false,
            });
        }
        let active_strings: Vec<String> = query_tokens.iter().map(|t| t.text.clone()).collect();
        let (allowed_field_mask, disable_typo_field_mask) = self.resolve_text_field_masks(query);
        let uses_field_mask = allowed_field_mask & self.scoring_field_mask() != u16::MAX
            || disable_typo_field_mask != 0;

        if allowed_field_mask == 0 || prepared.is_none() {
            return Ok(ResolvedTextPlan {
                active_tokens: active_strings,
                expanded_groups: Vec::new(),
                total_expanded_terms: 0,
                precomputed_eligible: None,
                uses_field_mask,
            });
        }

        let optional_set = build_optional_word_set(&query.optional_words);
        let use_and = query.uses_and_matching();
        let has_phrases = !parsed.phrases.is_empty();
        let needs_precompute = use_and
            || has_phrases
            || matches!(
                query.typo_tolerance,
                TypoToleranceMode::Min | TypoToleranceMode::Strict
            );

        if !needs_precompute {
            let (expanded_groups, total_expanded_terms, _) = self.expand_query_groups_configured(
                query,
                query_tokens,
                None,
                allowed_field_mask,
                disable_typo_field_mask,
                &optional_set,
                true,
            )?;
            return Ok(ResolvedTextPlan {
                active_tokens: active_strings,
                expanded_groups,
                total_expanded_terms,
                precomputed_eligible: None,
                uses_field_mask,
            });
        }

        let Some(filters) = prepared else {
            return Ok(ResolvedTextPlan {
                active_tokens: active_strings,
                expanded_groups: Vec::new(),
                total_expanded_terms: 0,
                precomputed_eligible: None,
                uses_field_mask,
            });
        };

        let slices = build_fallback_slices(
            query_tokens.len(),
            use_and,
            query.remove_words_if_no_results,
        );
        for (start, end, force_all_optional) in slices {
            let active = query_tokens.get(start..end).unwrap_or(&[]);
            if active.is_empty() {
                continue;
            }
            if let Some(plan) = self.try_resolve_slice(
                query,
                active,
                &parsed.phrases,
                force_all_optional,
                allowed_field_mask,
                disable_typo_field_mask,
                uses_field_mask,
                &optional_set,
                filters,
                excluded_bm,
                scratch,
                stats,
            )? {
                return Ok(plan);
            }
        }

        Ok(ResolvedTextPlan {
            active_tokens: active_strings,
            expanded_groups: Vec::new(),
            total_expanded_terms: 0,
            precomputed_eligible: Some(RoaringBitmap::new()),
            uses_field_mask,
        })
    }

    #[expect(
        clippy::too_many_arguments,
        reason = "slice evaluation combines typo tiering, phrases, field masks, optional words, filters, and WAND stats"
    )]
    fn try_resolve_slice(
        &self,
        query: &Query,
        active: &[QueryTokenSpec],
        phrases: &[Vec<String>],
        force_all_optional: bool,
        allowed_field_mask: u16,
        disable_typo_field_mask: u16,
        uses_field_mask: bool,
        optional_set: &HashSet<String>,
        filters: &PreparedFilters,
        excluded_bm: &RoaringBitmap,
        scratch: &mut SearchScratch,
        stats: &mut WandStats,
    ) -> Result<Option<ResolvedTextPlan>> {
        let caps: &[Option<usize>] = match query.typo_tolerance {
            TypoToleranceMode::True => &[None],
            TypoToleranceMode::False => &[Some(0)],
            TypoToleranceMode::Min => &[Some(0), Some(1), Some(2)],
            TypoToleranceMode::Strict => &[Some(0), Some(2)],
        };

        for &cap in caps {
            let (expanded_groups, total_expanded_terms, per_group_required) = self
                .expand_query_groups_configured(
                    query,
                    active,
                    cap,
                    allowed_field_mask,
                    disable_typo_field_mask,
                    optional_set,
                    force_all_optional,
                )?;
            let Some(matched) = self.collect_matched_doc_ids_by_mode(
                &expanded_groups,
                &per_group_required,
                scratch,
            )?
            else {
                continue;
            };
            let mut eligible = self.apply_filters_to_bitmap(matched, filters, excluded_bm)?;
            if eligible.is_empty() {
                continue;
            }
            if !phrases.is_empty() {
                eligible =
                    self.apply_phrases_to_bitmap(eligible, phrases, allowed_field_mask, scratch)?;
                if eligible.is_empty() {
                    continue;
                }
            }
            if query.typo_tolerance == TypoToleranceMode::Strict && cap != Some(0) {
                eligible = self.filter_strict_min_typos(&expanded_groups, &eligible, stats)?;
                if eligible.is_empty() {
                    continue;
                }
            }
            return Ok(Some(ResolvedTextPlan {
                active_tokens: active.iter().map(|t| t.text.clone()).collect(),
                expanded_groups,
                total_expanded_terms,
                precomputed_eligible: Some(eligible),
                uses_field_mask,
            }));
        }

        Ok(None)
    }

    fn extend_excluded_with_query_exclusions(
        &self,
        excluded_bm: &mut RoaringBitmap,
        excluded_tokens: &[String],
        excluded_phrases: &[Vec<String>],
        allowed_field_mask: u16,
        scratch: &mut SearchScratch,
    ) -> Result<()> {
        if allowed_field_mask == 0 {
            return Ok(());
        }
        for tok in excluded_tokens {
            if let Some((term_id, entry)) = self.lookup_term(tok)?
                && entry.df > 0
                && entry.block_count > 0
            {
                let item = ExpandedTermItem {
                    matched: VocabMatch {
                        term: Some(tok.clone()),
                        term_id,
                        kind: MatchKind::Exact,
                        matched_chars: None,
                    },
                    entry,
                    field_mask: allowed_field_mask,
                };
                *excluded_bm |= self.collect_group_doc_ids(std::slice::from_ref(&item), scratch)?;
            }
        }
        for phrase in excluded_phrases {
            let matched = self.match_phrase_bitmap(phrase, None, allowed_field_mask, scratch)?;
            *excluded_bm |= matched;
        }
        Ok(())
    }

    fn apply_phrases_to_bitmap(
        &self,
        mut eligible: RoaringBitmap,
        phrases: &[Vec<String>],
        allowed_field_mask: u16,
        scratch: &mut SearchScratch,
    ) -> Result<RoaringBitmap> {
        for phrase in phrases {
            if eligible.is_empty() {
                break;
            }
            eligible =
                self.match_phrase_bitmap(phrase, Some(&eligible), allowed_field_mask, scratch)?;
        }
        Ok(eligible)
    }

    fn match_phrase_bitmap(
        &self,
        phrase: &[String],
        scope: Option<&RoaringBitmap>,
        allowed_field_mask: u16,
        scratch: &mut SearchScratch,
    ) -> Result<RoaringBitmap> {
        if phrase.is_empty() || allowed_field_mask == 0 {
            return Ok(RoaringBitmap::new());
        }
        let mut term_ids = Vec::with_capacity(phrase.len());
        let mut candidate: Option<RoaringBitmap> = None;

        for tok in phrase {
            let Some((term_id, entry)) = self.lookup_term(tok)? else {
                return Ok(RoaringBitmap::new());
            };
            if entry.df == 0 || entry.block_count == 0 {
                return Ok(RoaringBitmap::new());
            }
            term_ids.push(term_id);
            let item = ExpandedTermItem {
                matched: VocabMatch {
                    term: Some(tok.clone()),
                    term_id,
                    kind: MatchKind::Exact,
                    matched_chars: None,
                },
                entry,
                field_mask: allowed_field_mask,
            };
            let mut bm = self.collect_group_doc_ids(std::slice::from_ref(&item), scratch)?;
            if let Some(narrowed) = candidate.as_ref().or(scope) {
                bm &= narrowed;
            }
            if bm.is_empty() {
                return Ok(RoaringBitmap::new());
            }
            candidate = Some(bm);
        }

        let Some(candidate_bm) = candidate else {
            return Ok(RoaringBitmap::new());
        };
        if phrase.len() == 1 || candidate_bm.is_empty() {
            return Ok(candidate_bm);
        }

        // Fast exact positional verification when `SectionKind::Positions` is present.
        if let Some(pos_range) = self.positions_range {
            let pos_sec = pos_range.slice(self.backing.as_bytes())?;
            return filter_bitmap_by_phrase(
                pos_sec,
                self.header.term_count,
                &term_ids,
                &candidate_bm,
                allowed_field_mask,
            );
        }

        // Backward-compatible fallback for v1 indexes without `SectionKind::Positions`:
        // verify exact adjacency on StoredDocs if all allowed text fields are stored,
        // otherwise fall back safely to exact token co-occurrence.
        if self.all_allowed_text_fields_stored(allowed_field_mask)
            && let Some(mut stored) = self.stored_docs_reader()?
        {
            let allowed_names: Vec<&str> = self
                .metadata
                .text_fields
                .iter()
                .filter(|tf| (allowed_field_mask & (1_u16 << tf.id.as_u16())) != 0)
                .map(|tf| tf.name.as_str())
                .collect();
            let mut kept = Vec::new();
            for raw_id in &candidate_bm {
                let doc_map = parse_stored_fields(stored.json(DocId(raw_id))?, |name| {
                    allowed_names.contains(&name)
                })?;
                let matched = allowed_names
                    .iter()
                    .filter_map(|&name| doc_map.get(name)?.as_str())
                    .any(|text| text_contains_exact_phrase(text, phrase));
                if matched {
                    kept.push(raw_id);
                }
            }
            return RoaringBitmap::from_sorted_iter(kept).map_err(|_| {
                SiltError::InvalidFormat("failed to build fallback phrase bitmap".to_owned())
            });
        }

        Ok(candidate_bm)
    }

    fn all_allowed_text_fields_stored(&self, allowed_field_mask: u16) -> bool {
        self.metadata
            .text_fields
            .iter()
            .filter(|tf| (allowed_field_mask & (1_u16 << tf.id.as_u16())) != 0)
            .all(|tf| self.metadata.stored_fields.iter().any(|s| s == &tf.name))
    }

    fn filter_strict_min_typos(
        &self,
        expanded_groups: &[ExpandedGroup],
        eligible: &RoaringBitmap,
        stats: &mut WandStats,
    ) -> Result<RoaringBitmap> {
        let cursors = self.build_group_cursors(expanded_groups)?;
        let scored = score_bitmap_docs(cursors, eligible, self, true, stats)?;
        let mut min_typos = u32::MAX;
        let mut doc_typos: Vec<(u32, u32)> = Vec::with_capacity(scored.len());
        for hit in scored {
            let typos: u32 = hit
                .terms
                .iter()
                .map(|t| t.match_kind.typo_distance())
                .fold(0_u32, u32::saturating_add);
            min_typos = min_typos.min(typos);
            doc_typos.push((hit.doc_id.as_u32(), typos));
        }
        let mut kept = Vec::new();
        for (raw_id, typos) in doc_typos {
            if typos == min_typos {
                kept.push(raw_id);
            }
        }
        RoaringBitmap::from_sorted_iter(kept)
            .map_err(|_| SiltError::InvalidFormat("failed to build strict typo bitmap".to_owned()))
    }

    #[expect(
        clippy::too_many_arguments,
        reason = "token expansion combines query controls, typo cap, field masks, and optional word flags"
    )]
    fn expand_query_groups_configured(
        &self,
        query: &Query,
        query_tokens: &[QueryTokenSpec],
        typo_cap: Option<usize>,
        allowed_field_mask: u16,
        disable_typo_field_mask: u16,
        optional_set: &HashSet<String>,
        force_all_optional: bool,
    ) -> Result<(Vec<ExpandedGroup>, usize, Vec<bool>)> {
        let vocab_bytes = self.vocab_range.slice(self.backing.as_bytes())?;
        let fst_map = Map::new(vocab_bytes)
            .map_err(|err| SiltError::InvalidFormat(format!("invalid FST vocabulary: {err}")))?;

        let min_1 = query
            .min_word_size_for_1_typo
            .unwrap_or(DEFAULT_MIN_WORD_SIZE_1_TYPO);
        let min_2 = query
            .min_word_size_for_2_typos
            .unwrap_or(DEFAULT_MIN_WORD_SIZE_2_TYPOS);
        let plural_langs = query.ignore_plurals.resolve(&query.query_languages);
        let allowed_field_mask = allowed_field_mask & self.scoring_field_mask();

        let mut expanded_groups = Vec::with_capacity(query_tokens.len());
        let mut per_group_required = Vec::with_capacity(query_tokens.len());
        let mut total_expanded_terms = 0_usize;

        for (idx, token_spec) in query_tokens.iter().enumerate() {
            let token = &token_spec.text;
            let is_trailing = idx.saturating_add(1) == query_tokens.len();
            let allow_prefix = if token_spec.exact_only {
                false
            } else {
                match query.query_type {
                    QueryType::PrefixLast => is_trailing,
                    QueryType::PrefixAll => true,
                    QueryType::PrefixNone => false,
                }
            };
            let base_typo = if token_spec.exact_only {
                0
            } else {
                match query.typo_tolerance {
                    TypoToleranceMode::False => 0,
                    TypoToleranceMode::True
                    | TypoToleranceMode::Min
                    | TypoToleranceMode::Strict => {
                        max_typo_distance_with_thresholds(token.chars().count(), min_1, min_2)
                    }
                }
            };
            let max_typo_dist = typo_cap.map_or(base_typo, |cap| base_typo.min(cap));
            let enable_synonyms = query.enable_synonyms && !token_spec.exact_only;
            let extra_variants = if !token_spec.exact_only && plural_langs.any() {
                expand_plural_and_variant_forms(token, plural_langs)
            } else {
                Vec::new()
            };

            let expand_options = TokenExpandOptions {
                allow_prefix,
                max_typo_dist,
                enable_synonyms,
            };
            let mut matches = expand_vocabulary(
                &fst_map,
                token,
                expand_options,
                &self.metadata.synonyms,
                &extra_variants,
                self.header.term_count,
                query.explain,
            )?;
            if !token_spec.exact_only
                && let Some(dictionary) = self.infix_dictionary_for_token(token)?
            {
                dictionary.extend_vocab_matches(
                    &fst_map,
                    token,
                    expand_options,
                    query.explain,
                    &mut matches,
                )?;
            }

            let mut with_entries = Vec::with_capacity(matches.len());
            for m in matches {
                let field_mask =
                    effective_term_field_mask(m.kind, allowed_field_mask, disable_typo_field_mask);
                if field_mask == 0 {
                    continue;
                }
                let entry = self.read_term_entry(m.term_id)?;
                if entry.df > 0 && entry.block_count > 0 {
                    with_entries.push(ExpandedTermItem {
                        matched: m,
                        entry,
                        field_mask,
                    });
                }
            }

            let is_required = !force_all_optional
                && (token_spec.from_phrase || !optional_set.contains(token.as_str()));
            total_expanded_terms = total_expanded_terms.saturating_add(with_entries.len());
            if !with_entries.is_empty() || is_required {
                expanded_groups.push(ExpandedGroup {
                    query_term: token.clone(),
                    allow_prefix,
                    terms: with_entries,
                });
                per_group_required.push(is_required);
            }
        }

        Ok((expanded_groups, total_expanded_terms, per_group_required))
    }

    #[expect(
        clippy::too_many_arguments,
        reason = "text retrieval combines resolved text plan, prepared filters, exclusions, sort, strictness, scratch, and WAND stats"
    )]
    fn retrieve_text_candidates(
        &self,
        query: &Query,
        text_plan: &ResolvedTextPlan,
        filters: &PreparedFilters,
        excluded_bm: &RoaringBitmap,
        resolved_sorts: &[ResolvedSort],
        applied_relevancy_strictness: Option<u32>,
        modifies_scores: bool,
        needs_rerank: bool,
        scratch: &mut SearchScratch,
        stats: &mut WandStats,
    ) -> Result<RetrievalResult> {
        let expanded_groups = &text_plan.expanded_groups;
        if let Some(strictness) = applied_relevancy_strictness
            && strictness > 0
        {
            return self.retrieve_strictness_filtered_candidates(
                query,
                text_plan,
                filters,
                excluded_bm,
                resolved_sorts,
                strictness,
                modifies_scores,
                scratch,
                stats,
            );
        }
        let restricts_candidates = text_plan.precomputed_eligible.is_some()
            || text_plan.uses_field_mask
            || filters.facet_allowed.is_some()
            || !filters.range_filters.is_empty()
            || filters.filter_expr.is_some()
            || filters.geo_filter.is_some()
            || !excluded_bm.is_empty()
            || !orders_by_score_first(resolved_sorts);
        let need_matched_bitmap = restricts_candidates
            || !query.facets.is_empty()
            || !query.facet_stats.is_empty()
            || !query.rating_facets.is_empty()
            || text_plan.total_expanded_terms > 1;

        let (total_hits, facets, facets_stats, rating_facets, matched) = if need_matched_bitmap {
            let matched = if let Some(ref pre) = text_plan.precomputed_eligible {
                Cow::Borrowed(pre)
            } else {
                let raw_matched = self.collect_matched_doc_ids(expanded_groups, scratch)?;
                Cow::Owned(self.apply_filters_to_bitmap(raw_matched, filters, excluded_bm)?)
            };
            let hits_count = matched.len();
            let agg = self.compute_all_aggregations(&matched, query)?;
            (
                hits_count,
                agg.facets,
                agg.facets_stats,
                agg.rating_facets,
                Some(matched),
            )
        } else {
            let single_df = expanded_groups
                .first()
                .and_then(|group| group.terms.first())
                .map_or(0, |item| u64::from(item.entry.df));
            (
                single_df,
                BTreeMap::new(),
                BTreeMap::new(),
                BTreeMap::new(),
                None,
            )
        };

        let top_k = if total_hits == 0 {
            0
        } else {
            compute_retrieval_top_k(query, total_hits, needs_rerank)
        };
        if top_k == 0 {
            return Ok(RetrievalResult {
                total_hits,
                facets,
                facets_stats,
                rating_facets,
                candidates: Vec::new(),
            });
        }

        let want_term_details = query.explain || query.get_ranking_info;
        let candidates = self.retrieve_scored_text_candidates(
            query,
            expanded_groups,
            matched.as_deref(),
            restricts_candidates,
            resolved_sorts,
            modifies_scores,
            top_k,
            want_term_details,
            stats,
        )?;

        Ok(RetrievalResult {
            total_hits,
            facets,
            facets_stats,
            rating_facets,
            candidates,
        })
    }

    #[expect(
        clippy::too_many_arguments,
        reason = "relevancy strictness retrieval needs text plan, filters, exclusions, sort, strictness, scratch, and stats"
    )]
    fn retrieve_strictness_filtered_candidates(
        &self,
        query: &Query,
        text_plan: &ResolvedTextPlan,
        filters: &PreparedFilters,
        excluded_bm: &RoaringBitmap,
        resolved_sorts: &[ResolvedSort],
        strictness: u32,
        modifies_scores: bool,
        scratch: &mut SearchScratch,
        stats: &mut WandStats,
    ) -> Result<RetrievalResult> {
        let matched = if let Some(ref pre) = text_plan.precomputed_eligible {
            Cow::Borrowed(pre)
        } else {
            let raw_matched = self.collect_matched_doc_ids(&text_plan.expanded_groups, scratch)?;
            Cow::Owned(self.apply_filters_to_bitmap(raw_matched, filters, excluded_bm)?)
        };
        if matched.is_empty() {
            return Ok(RetrievalResult {
                total_hits: 0,
                facets: self.empty_facet_map(&query.facets),
                facets_stats: BTreeMap::new(),
                rating_facets: empty_rating_facet_map(&query.rating_facets),
                candidates: Vec::new(),
            });
        }
        let cursors = self.build_group_cursors(&text_plan.expanded_groups)?;
        let want_term_details = query.explain || query.get_ranking_info;
        let scored = score_bitmap_docs(cursors, &matched, self, want_term_details, stats)?;
        let (filtered_bm, mut candidates) = filter_wand_hits_by_strictness(scored, strictness)?;
        let total_hits = filtered_bm.len();
        let agg = self.compute_all_aggregations(&filtered_bm, query)?;
        // Often most matches are relevant enough. Re-ranking all of them only to drop those past the
        // limit would cost several times as much as scoring them.
        let top_k = compute_retrieval_top_k(query, total_hits, true);
        if candidates.len() > top_k {
            let selected = self.first_in_sort_order(query, &filtered_bm, resolved_sorts, top_k)?;
            candidates.retain(|hit| selected.contains(hit.doc_id.as_u32()));
            if !modifies_scores {
                self.truncate_in_sort_order(query, &mut candidates, resolved_sorts, top_k)?;
            }
        }
        Ok(RetrievalResult {
            total_hits,
            facets: agg.facets,
            facets_stats: agg.facets_stats,
            rating_facets: agg.rating_facets,
            candidates,
        })
    }

    #[expect(
        clippy::too_many_arguments,
        reason = "dispatches text candidate scoring across sorted and WAND retrieval paths"
    )]
    fn retrieve_scored_text_candidates(
        &self,
        query: &Query,
        expanded_groups: &[ExpandedGroup],
        matched: Option<&RoaringBitmap>,
        restricts_candidates: bool,
        resolved_sorts: &[ResolvedSort],
        modifies_scores: bool,
        top_k: usize,
        want_term_details: bool,
        stats: &mut WandStats,
    ) -> Result<Vec<WandHit>> {
        let doc_filter = BitmapFilter {
            // Without restrictions this is the union of the very posting lists that are scored, so
            // testing candidates against it could never reject one.
            allowed_bitmap: matched.filter(|_| restricts_candidates),
        };
        if let Some(matched) = matched
            && !orders_by_score_first(resolved_sorts)
        {
            return self.score_sorted_candidates(
                query,
                matched,
                expanded_groups,
                resolved_sorts,
                modifies_scores,
                top_k,
                want_term_details,
                stats,
            );
        }
        let group_cursors = self.build_group_cursors(expanded_groups)?;
        let order = match resolved_sorts {
            [ResolvedSort::Score(SortOrder::Asc), ..] => SortOrder::Asc,
            [ResolvedSort::Score(SortOrder::Desc), _, ..] => SortOrder::Desc,
            // The best scores come first and equal ones by `doc_id`, so no ties are left to decide.
            _ => {
                return block_max_wand(
                    group_cursors,
                    top_k,
                    self,
                    &doc_filter,
                    want_term_details,
                    stats,
                );
            }
        };
        let mut hits = first_by_score_with_ties(
            group_cursors,
            top_k,
            order,
            self,
            &doc_filter,
            want_term_details,
            stats,
        )?;
        self.truncate_in_sort_order(query, &mut hits, resolved_sorts, top_k)?;
        Ok(hits)
    }

    fn retrieve_browse_candidates(
        &self,
        query: &Query,
        filters: &PreparedFilters,
        excluded_bm: &RoaringBitmap,
        modifies_scores: bool,
        resolved_sorts: &[ResolvedSort],
        needs_rerank: bool,
    ) -> Result<RetrievalResult> {
        let eligible = self.compute_browse_eligible_bitmap(filters, excluded_bm)?;

        let total_hits = eligible.len();
        let agg = self.compute_all_aggregations(&eligible, query)?;
        let top_k = compute_retrieval_top_k(query, total_hits, needs_rerank);

        let candidates = self
            .select_browse_candidates(query, &eligible, resolved_sorts, modifies_scores, top_k)?
            .into_iter()
            .map(|doc_id| WandHit {
                doc_id,
                score: 0.0,
                terms: Vec::new(),
            })
            .collect();

        Ok(RetrievalResult {
            total_hits,
            facets: agg.facets,
            facets_stats: agg.facets_stats,
            rating_facets: agg.rating_facets,
            candidates,
        })
    }

    /// Returns the documents that take part in re-ranking: the first `top_k` in sort order, and those
    /// tied with the last one if the final scores still have to decide between them.
    fn select_browse_candidates(
        &self,
        query: &Query,
        eligible: &RoaringBitmap,
        resolved_sorts: &[ResolvedSort],
        modifies_scores: bool,
        top_k: usize,
    ) -> Result<Vec<DocId>> {
        let score_matters =
            modifies_scores && !matches!(resolved_sorts.first(), Some(ResolvedSort::Score(_)));
        // Without text all documents have the same text score, so clauses on it decide nothing.
        let decides =
            |sort: &&ResolvedSort| score_matters || !matches!(sort, ResolvedSort::Score(_));
        let sorts: Vec<ResolvedSort> = resolved_sorts.iter().filter(decides).copied().collect();
        if sorts.is_empty() {
            return Ok(eligible.iter().take(top_k).map(DocId).collect());
        }
        let selection =
            self.select_top_k_by_fast_sort(query, eligible, &sorts, top_k, score_matters)?;
        Ok(selection.chosen.into_iter().chain(selection.tied).collect())
    }

    #[expect(
        clippy::too_many_arguments,
        reason = "re-ranking combines organic candidates, active tokens, affinities, optional filters, rules, and sort specs"
    )]
    fn rerank_organic(
        &self,
        query: &Query,
        active_tokens: &[String],
        organic_raw: Vec<WandHit>,
        resolved_affinities: &[(Option<&RoaringBitmap>, f64)],
        resolved_optional: &[ResolvedOptionalGroup<'_>],
        rules: &EvaluatedRules,
        resolved_sorts: &[ResolvedSort],
        needs_rerank: bool,
    ) -> Result<Vec<RankedCandidate>> {
        let boosts = self.resolve_business_boosts(&query.boost);
        let mut ranked = Vec::with_capacity(organic_raw.len());
        for hit in organic_raw {
            let external_id = self.read_external_id(hit.doc_id)?;
            let business_boost = self.compute_business_boost(hit.doc_id, &boosts)?;
            let affinity_boost = compute_affinity_boost(hit.doc_id, resolved_affinities);
            let (optional_filter_boost, optional_filter_matches) =
                compute_optional_filter_boost_and_count(
                    hit.doc_id,
                    resolved_optional,
                    query.sum_or_filters_scores,
                );
            let rule_boost = rules.rule_boosts.get(&external_id).copied().unwrap_or(0.0);
            let rule_penalty = rules
                .rule_penalties
                .get(&external_id)
                .copied()
                .unwrap_or(0.0);
            let total =
                hit.score + business_boost + affinity_boost + optional_filter_boost + rule_boost
                    - rule_penalty;

            let ranking_info = if query.get_ranking_info {
                let mut ri = build_ranking_info(
                    active_tokens,
                    &hit.terms,
                    optional_filter_matches,
                    false,
                    rule_boost,
                    total,
                );
                if query.has_geo_params() {
                    attach_geo_ranking_info(&mut ri, query, self.read_geo_point(hit.doc_id)?);
                }
                Some(ri)
            } else {
                None
            };
            let explain = query.explain.then_some(ScoreExplain {
                text_score: hit.score,
                business_boost,
                affinity_boost,
                optional_filter_boost,
                rule_boost,
                rule_penalty,
                total,
                terms: hit.terms,
            });
            ranked.push(RankedCandidate {
                doc_id: hit.doc_id,
                external_id,
                score: total,
                explain: explain.map(Box::new),
                ranking_info: ranking_info.map(Box::new),
            });
        }

        if !resolved_sorts.is_empty() {
            let mut keys = Vec::with_capacity(ranked.len().saturating_mul(resolved_sorts.len()));
            for cand in &ranked {
                self.append_sort_keys(query, cand.doc_id, cand.score, resolved_sorts, &mut keys)?;
            }
            let mut rows: Vec<(usize, RankedCandidate)> = ranked.into_iter().enumerate().collect();
            rows.sort_by(|(row_a, a), (row_b, b)| {
                compare_sort_rows(&keys, *row_a, *row_b, resolved_sorts)
                    .then_with(|| b.score.total_cmp(&a.score))
                    .then_with(|| a.doc_id.cmp(&b.doc_id))
            });
            return Ok(rows.into_iter().map(|(_, cand)| cand).collect());
        }

        if needs_rerank {
            ranked.sort_unstable_by(|a, b| {
                b.score
                    .total_cmp(&a.score)
                    .then_with(|| a.doc_id.cmp(&b.doc_id))
            });
        }
        Ok(ranked)
    }

    #[expect(
        clippy::too_many_arguments,
        reason = "pinning combines organic hits, active tokens, expanded terms, rules, affinities, optional filters, and mandatory filters"
    )]
    fn apply_pinning(
        &self,
        query: &Query,
        organic: Vec<RankedCandidate>,
        active_tokens: &[String],
        expanded_groups: &[ExpandedGroup],
        rules: &EvaluatedRules,
        resolved_affinities: &[(Option<&RoaringBitmap>, f64)],
        resolved_optional: &[ResolvedOptionalGroup<'_>],
        prepared_filters: Option<&PreparedFilters>,
    ) -> Result<Vec<SearchHit>> {
        if query.pin.is_empty() {
            return Ok(organic
                .into_iter()
                .map(|cand| cand.into_hit(false))
                .collect());
        }

        let organic_by_ext: HashMap<i64, &RankedCandidate> = organic
            .iter()
            .map(|cand| (cand.external_id, cand))
            .collect();

        let mut pinned_hits = Vec::new();
        let mut pinned_set = BTreeSet::new();

        for &pin_ext_id in &query.pin {
            if rules.excluded_external_ids.contains(&pin_ext_id) || !pinned_set.insert(pin_ext_id) {
                continue;
            }
            let Some(doc_id) = self.lookup_doc_id_by_external_id(pin_ext_id)? else {
                continue;
            };
            if !query.pin_ignore_filters {
                let Some(filters) = prepared_filters else {
                    continue;
                };
                if !self.doc_passes_filters(doc_id, filters)? {
                    continue;
                }
            }

            if let Some(&existing) = organic_by_ext.get(&pin_ext_id) {
                let mut hit = existing.clone().into_hit(true);
                if let Some(info) = &mut hit.ranking_info {
                    info.promoted = true;
                }
                pinned_hits.push(hit);
            } else {
                pinned_hits.push(self.score_unranked_pinned_doc(
                    query,
                    doc_id,
                    pin_ext_id,
                    active_tokens,
                    expanded_groups,
                    rules,
                    resolved_affinities,
                    resolved_optional,
                )?);
            }
        }

        let mut final_hits = pinned_hits;
        final_hits.extend(
            organic
                .into_iter()
                .filter(|cand| !pinned_set.contains(&cand.external_id))
                .map(|cand| cand.into_hit(false)),
        );
        Ok(final_hits)
    }

    #[expect(
        clippy::too_many_arguments,
        reason = "scoring a pinned document outside organic Top-K requires query, active tokens, expanded terms, rules, affinities, and optional filters"
    )]
    fn score_unranked_pinned_doc(
        &self,
        query: &Query,
        doc_id: DocId,
        pin_ext_id: i64,
        active_tokens: &[String],
        expanded_groups: &[ExpandedGroup],
        rules: &EvaluatedRules,
        resolved_affinities: &[(Option<&RoaringBitmap>, f64)],
        resolved_optional: &[ResolvedOptionalGroup<'_>],
    ) -> Result<SearchHit> {
        let want_term_details = query.explain || query.get_ranking_info;
        let (text_score, term_explains) = if expanded_groups.is_empty() {
            (0.0, Vec::new())
        } else {
            let cursors = self.build_group_cursors(expanded_groups)?;
            score_single_doc(cursors, doc_id, self, want_term_details)?
        };
        let boosts = self.resolve_business_boosts(&query.boost);
        let business_boost = self.compute_business_boost(doc_id, &boosts)?;
        let affinity_boost = compute_affinity_boost(doc_id, resolved_affinities);
        let (optional_filter_boost, optional_filter_matches) =
            compute_optional_filter_boost_and_count(
                doc_id,
                resolved_optional,
                query.sum_or_filters_scores,
            );
        let rule_boost = rules.rule_boosts.get(&pin_ext_id).copied().unwrap_or(0.0);
        let rule_penalty = rules
            .rule_penalties
            .get(&pin_ext_id)
            .copied()
            .unwrap_or(0.0);
        let total =
            text_score + business_boost + affinity_boost + optional_filter_boost + rule_boost
                - rule_penalty;

        let ranking_info = if query.get_ranking_info {
            let mut ri = build_ranking_info(
                active_tokens,
                &term_explains,
                optional_filter_matches,
                true,
                rule_boost,
                total,
            );
            if query.has_geo_params() {
                attach_geo_ranking_info(&mut ri, query, self.read_geo_point(doc_id)?);
            }
            Some(ri)
        } else {
            None
        };
        let explain = query.explain.then_some(ScoreExplain {
            text_score,
            business_boost,
            affinity_boost,
            optional_filter_boost,
            rule_boost,
            rule_penalty,
            total,
            terms: term_explains,
        });
        Ok(SearchHit {
            doc_id,
            external_id: pin_ext_id,
            score: total,
            pinned: true,
            explain,
            ranking_info,
            fields: None,
            highlights: None,
            highlight_result: None,
            snippet_result: None,
        })
    }

    fn build_group_cursors<'a>(
        &'a self,
        expanded_groups: &'a [ExpandedGroup],
    ) -> Result<Vec<GroupCursor<'a>>> {
        let postings_sec = self.postings_range.slice(self.backing.as_bytes())?;
        let mut group_cursors = Vec::with_capacity(expanded_groups.len());
        let doc_count = self.header.doc_count;
        for (query_pos, group) in expanded_groups.iter().enumerate() {
            let mut term_cursors = Vec::with_capacity(group.terms.len());
            let min_frequencies = MinFrequencies::new(&group.terms);
            // Terms of a broad token mostly share a handful of frequencies, often the same in a row.
            let mut last_df = (0_u32, 0_u32);
            let mut last_rarity = Rarity::new(0, 0, doc_count);
            for item in &group.terms {
                let rel = ByteRange::from_offset_len(
                    item.entry.posting_offset,
                    u64::from(item.entry.posting_len),
                    postings_sec.len(),
                )?;
                let pbytes = rel.slice(postings_sec)?;
                let min_df = min_frequencies.of(item.matched.kind);
                if last_df != (item.entry.df, min_df) {
                    last_df = (item.entry.df, min_df);
                    last_rarity = Rarity::new(item.entry.df, min_df, doc_count);
                }
                let tc = TermCursor::open(
                    Cow::Borrowed(item.matched.term.as_deref().unwrap_or_default()),
                    item.matched.kind,
                    item.entry,
                    pbytes,
                    last_rarity,
                )?
                .with_allowed_field_mask(item.field_mask);
                term_cursors.push(tc);
            }
            group_cursors.push(GroupCursor::new(
                query_pos,
                group.query_term.clone(),
                term_cursors,
            ));
        }
        Ok(group_cursors)
    }

    fn prepare_filters(&self, query: &Query) -> Result<Option<PreparedFilters>> {
        let mut facet_allowed: Option<RoaringBitmap> = None;
        let mut range_filters = Vec::new();
        let facets_sec = self.facets_section_slice()?;

        for (field, predicate) in &query.filter {
            match predicate {
                FilterPredicate::In(values) => {
                    if values.is_empty() {
                        return Ok(None);
                    }
                    let Some(&field_id) = self.facet_name_to_id.get(field) else {
                        return Ok(None);
                    };
                    let mut field_union = RoaringBitmap::new();
                    for &val in values {
                        if let Some(bm) = self.facet_store.get_bitmap(facets_sec, field_id, val)? {
                            field_union |= bm;
                        }
                    }
                    if field_union.is_empty() {
                        return Ok(None);
                    }
                    match facet_allowed.as_mut() {
                        Some(existing) => {
                            *existing &= &field_union;
                            if existing.is_empty() {
                                return Ok(None);
                            }
                        }
                        None => facet_allowed = Some(field_union),
                    }
                }
                FilterPredicate::InStrings(labels) => {
                    if labels.is_empty() {
                        return Ok(None);
                    }
                    let Some(&field_id) = self.facet_name_to_id.get(field) else {
                        return Ok(None);
                    };
                    let Some(label_map) = self.facet_label_to_id.get(field) else {
                        return Ok(None);
                    };
                    let mut field_union = RoaringBitmap::new();
                    for label in labels {
                        if let Some(&val_id) = label_map.get(label)
                            && let Some(bm) =
                                self.facet_store.get_bitmap(facets_sec, field_id, val_id)?
                        {
                            field_union |= bm;
                        }
                    }
                    if field_union.is_empty() {
                        return Ok(None);
                    }
                    match facet_allowed.as_mut() {
                        Some(existing) => {
                            *existing &= &field_union;
                            if existing.is_empty() {
                                return Ok(None);
                            }
                        }
                        None => facet_allowed = Some(field_union),
                    }
                }
                FilterPredicate::Range(range) => {
                    let Some(&col) = self.fast_columns.get(field) else {
                        return Ok(None);
                    };
                    range_filters.push((col, *range));
                }
            }
        }

        let mut expr_parts = Vec::new();
        if let Some(expr) = &query.filter_expr {
            expr_parts.push(expr.clone());
        }
        if let Some(raw_filters) = &query.filters
            && let Some(parsed) = parse_algolia_filters(raw_filters)?
        {
            expr_parts.push(parsed);
        }
        let filter_expr = FilterExpr::and_all(expr_parts);
        let geo_filter = match self.prepare_geo_filter(query) {
            GeoFilterPlan::Unfiltered => None,
            GeoFilterPlan::Unsatisfiable => return Ok(None),
            GeoFilterPlan::Filter(f) => Some(f),
        };

        Ok(Some(PreparedFilters {
            facet_allowed,
            range_filters,
            filter_expr,
            geo_filter,
        }))
    }

    fn prepare_geo_filter(&self, query: &Query) -> GeoFilterPlan {
        if !query.inside_bounding_box.is_empty() || !query.inside_polygon.is_empty() {
            if !self.has_geo() {
                return GeoFilterPlan::Unsatisfiable;
            }
            return GeoFilterPlan::Filter(PreparedGeoFilter::Shapes {
                boxes: query.inside_bounding_box.clone(),
                polygons: query
                    .inside_polygon
                    .iter()
                    .cloned()
                    .map(BoundedPolygon::new)
                    .collect(),
            });
        }
        let Some(center) = query.around_lat_lng else {
            return GeoFilterPlan::Unfiltered;
        };
        match query.around_radius {
            Some(AroundRadius::Meters(max_radius_meters)) => {
                if !self.has_geo() {
                    return GeoFilterPlan::Unsatisfiable;
                }
                GeoFilterPlan::Filter(PreparedGeoFilter::Radius(RadiusFilter::new(
                    center,
                    max_radius_meters,
                )))
            }
            Some(AroundRadius::All) => GeoFilterPlan::Unfiltered,
            None => {
                if let Some(min_radius_meters) = query.minimum_around_radius {
                    if !self.has_geo() {
                        return GeoFilterPlan::Unsatisfiable;
                    }
                    GeoFilterPlan::Filter(PreparedGeoFilter::MinimumRadius {
                        center,
                        min_radius_meters,
                        target_k: query.limit.max(1),
                    })
                } else {
                    GeoFilterPlan::Unfiltered
                }
            }
        }
    }

    fn doc_passes_filters(&self, doc_id: DocId, filters: &PreparedFilters) -> Result<bool> {
        if let Some(ref bm) = filters.facet_allowed
            && !bm.contains(doc_id.as_u32())
        {
            return Ok(false);
        }
        if !self.matches_ranges(doc_id, &filters.range_filters)? {
            return Ok(false);
        }
        if let Some(ref expr) = filters.filter_expr
            && !self.doc_matches_filter_expr(doc_id, expr)?
        {
            return Ok(false);
        }
        if let Some(ref gf) = filters.geo_filter
            && !self.doc_matches_geo_filter(doc_id, gf)?
        {
            return Ok(false);
        }
        Ok(true)
    }

    fn read_geo_point(&self, doc_id: DocId) -> Result<Option<GeoPoint>> {
        let (Some(lat_col), Some(lng_col)) = (self.geo_lat_col, self.geo_lng_col) else {
            return Ok(None);
        };
        let lat = self.read_fast_value_f64(lat_col, doc_id)?;
        let lng = self.read_fast_value_f64(lng_col, doc_id)?;
        let pt = GeoPoint::new(lat, lng);
        Ok(pt.is_valid().then_some(pt))
    }

    fn doc_matches_geo_filter(&self, doc_id: DocId, gf: &PreparedGeoFilter) -> Result<bool> {
        let Some(pt) = self.read_geo_point(doc_id)? else {
            return Ok(false);
        };
        match gf {
            PreparedGeoFilter::Shapes { boxes, polygons } => {
                if !boxes.is_empty() && !boxes.iter().any(|b| b.contains(pt)) {
                    return Ok(false);
                }
                if !polygons.is_empty() && !polygons.iter().any(|p| p.contains(pt)) {
                    return Ok(false);
                }
                Ok(true)
            }
            PreparedGeoFilter::Radius(circle) => Ok(circle.contains(pt)),
            PreparedGeoFilter::MinimumRadius {
                center,
                min_radius_meters,
                ..
            } => Ok(GeoOrigin::new(*center).distance_u64(pt) <= *min_radius_meters),
        }
    }

    fn filter_bitmap_by_geo(
        &self,
        source: &RoaringBitmap,
        gf: &PreparedGeoFilter,
    ) -> Result<RoaringBitmap> {
        let (Some(lat_col), Some(lng_col)) = (self.geo_lat_col, self.geo_lng_col) else {
            return Ok(RoaringBitmap::new());
        };
        let bytes = self.backing.as_bytes();
        let lat_slice = lat_col.range.slice(bytes)?;
        let lng_slice = lng_col.range.slice(bytes)?;

        let cap = usize::try_from(source.len()).unwrap_or(0).min(65_536);
        let read_pt = |raw_id: u32| -> Result<Option<GeoPoint>> {
            if raw_id >= self.header.doc_count {
                return Err(SiltError::InvalidFormat(format!(
                    "doc_id {raw_id} out of bounds"
                )));
            }
            let doc_usize = usize::try_from(raw_id)
                .map_err(|_| SiltError::InvalidFormat("doc_id usize overflow".to_owned()))?;
            let offset = doc_usize
                .checked_mul(8)
                .ok_or_else(|| SiltError::InvalidFormat("geo column offset overflow".to_owned()))?;
            let lat = f64::from_bits(read_u64_le(lat_slice, offset)?);
            let lng = f64::from_bits(read_u64_le(lng_slice, offset)?);
            let pt = GeoPoint::new(lat, lng);
            Ok(pt.is_valid().then_some(pt))
        };

        let mut kept = Vec::with_capacity(cap);
        match gf {
            PreparedGeoFilter::Shapes { boxes, polygons } => {
                for raw_id in source {
                    let Some(pt) = read_pt(raw_id)? else {
                        continue;
                    };
                    if !boxes.is_empty() && !boxes.iter().any(|b| b.contains(pt)) {
                        continue;
                    }
                    if !polygons.is_empty() && !polygons.iter().any(|p| p.contains(pt)) {
                        continue;
                    }
                    kept.push(raw_id);
                }
            }
            PreparedGeoFilter::Radius(circle) => {
                for raw_id in source {
                    let Some(pt) = read_pt(raw_id)? else {
                        continue;
                    };
                    if circle.contains(pt) {
                        kept.push(raw_id);
                    }
                }
            }
            PreparedGeoFilter::MinimumRadius {
                center,
                min_radius_meters,
                target_k,
            } => {
                let mut doc_dists: Vec<(u32, u64)> = Vec::with_capacity(cap);
                let mut dists: Vec<u64> = Vec::with_capacity(cap);
                let origin = GeoOrigin::new(*center);
                for raw_id in source {
                    let Some(pt) = read_pt(raw_id)? else {
                        continue;
                    };
                    let d = origin.distance_u64(pt);
                    doc_dists.push((raw_id, d));
                    dists.push(d);
                }
                let cutoff =
                    compute_minimum_around_radius_cutoff(&mut dists, *min_radius_meters, *target_k);
                for (raw_id, d) in doc_dists {
                    if d <= cutoff {
                        kept.push(raw_id);
                    }
                }
            }
        }

        RoaringBitmap::from_sorted_iter(kept)
            .map_err(|_| SiltError::InvalidFormat("failed to build geo-filtered bitmap".to_owned()))
    }

    fn resolve_facet_bitmap<'a>(
        &'a self,
        facets_sec: &'a [u8],
        field: &str,
        value: &FilterValue,
    ) -> Result<Option<&'a RoaringBitmap>> {
        let Some(&field_id) = self.facet_name_to_id.get(field) else {
            return Ok(None);
        };
        if let Some(label_map) = self.facet_label_to_id.get(field) {
            let label = value.to_label();
            let Some(&val_id) = label_map.get(&label) else {
                return Ok(None);
            };
            return self.facet_store.get_bitmap(facets_sec, field_id, val_id);
        }
        let Some(int_key) = value.as_int_key() else {
            return Ok(None);
        };
        self.facet_store.get_bitmap(facets_sec, field_id, int_key)
    }

    fn eval_filter_expr_scoped(
        &self,
        expr: &FilterExpr,
        scope: Option<&RoaringBitmap>,
    ) -> Result<RoaringBitmap> {
        if let Some(bm) = scope
            && bm.is_empty()
        {
            return Ok(RoaringBitmap::new());
        }

        match expr {
            FilterExpr::And { filters } => {
                if filters.is_empty() {
                    return Ok(scope.map_or_else(
                        || all_docs_bitmap(self.header.doc_count),
                        RoaringBitmap::clone,
                    ));
                }

                // Evaluate positive Roaring facet clauses before `NOT` and Fast Field numeric scans
                // so `scope` shrinks as early as possible.
                let mut positive_non_numeric = Vec::new();
                let mut negated_children = Vec::new();
                let mut numeric_children = Vec::new();
                for child in filters {
                    if child.is_numeric_leaf() {
                        numeric_children.push(child);
                    } else if matches!(child, FilterExpr::Not { .. }) {
                        negated_children.push(child);
                    } else {
                        positive_non_numeric.push(child);
                    }
                }

                let mut current: Option<RoaringBitmap> = None;
                for child in positive_non_numeric
                    .into_iter()
                    .chain(negated_children)
                    .chain(numeric_children)
                {
                    let next = self.eval_filter_expr_scoped(child, current.as_ref().or(scope))?;
                    if next.is_empty() {
                        return Ok(RoaringBitmap::new());
                    }
                    current = Some(next);
                }

                Ok(current.unwrap_or_else(|| all_docs_bitmap(self.header.doc_count)))
            }
            FilterExpr::Or { filters } => {
                let mut union = RoaringBitmap::new();
                for child in filters {
                    let part = self.eval_filter_expr_scoped(child, scope)?;
                    union |= part;
                }
                Ok(union)
            }
            FilterExpr::Not { filter } => {
                let mut base = scope.map_or_else(
                    || all_docs_bitmap(self.header.doc_count),
                    RoaringBitmap::clone,
                );
                let excluded = self.eval_filter_expr_scoped(filter, Some(&base))?;
                subtract_docs(&mut base, &excluded);
                Ok(base)
            }
            FilterExpr::Facet { field, value } => {
                let facets_sec = self.facets_section_slice()?;
                let Some(bm) = self.resolve_facet_bitmap(facets_sec, field, value)? else {
                    return Ok(RoaringBitmap::new());
                };
                Ok(scope.map_or_else(|| bm.clone(), |s| s & bm))
            }
            FilterExpr::Numeric { field, cmp, value } => {
                self.eval_numeric_predicate_scoped(field, scope, |v| cmp.matches(v, *value))
            }
            FilterExpr::NumericRange { field, gte, lte } => {
                self.eval_numeric_predicate_scoped(field, scope, |v| v >= *gte && v <= *lte)
            }
        }
    }

    fn eval_numeric_predicate_scoped(
        &self,
        field: &str,
        scope: Option<&RoaringBitmap>,
        pred: impl Fn(f64) -> bool,
    ) -> Result<RoaringBitmap> {
        let Some(&col) = self.fast_columns.get(field) else {
            return Ok(RoaringBitmap::new());
        };
        let Some(scope) = scope else {
            let mut bits = self.all_docs_bits();
            self.retain_column_matches(col, &mut bits, pred)?;
            return Ok(RoaringBitmap::from_lsb0_bytes(0, &bits));
        };
        if self.prefers_column_scan(scope.len()) {
            let mut bits = self.all_docs_bits();
            self.retain_column_matches(col, &mut bits, pred)?;
            return Ok(RoaringBitmap::from_lsb0_bytes(0, &bits) & scope);
        }

        let mut kept = Vec::with_capacity(usize::try_from(scope.len()).unwrap_or(0));
        for raw_id in scope {
            if pred(self.read_fast_value_f64(col, DocId(raw_id))?) {
                kept.push(raw_id);
            }
        }
        RoaringBitmap::from_sorted_iter(kept)
            .map_err(|_| SiltError::InvalidFormat("failed to build filtered bitmap".to_owned()))
    }

    fn doc_matches_filter_expr(&self, doc_id: DocId, expr: &FilterExpr) -> Result<bool> {
        match expr {
            FilterExpr::And { filters } => {
                for child in filters {
                    if !self.doc_matches_filter_expr(doc_id, child)? {
                        return Ok(false);
                    }
                }
                Ok(true)
            }
            FilterExpr::Or { filters } => {
                for child in filters {
                    if self.doc_matches_filter_expr(doc_id, child)? {
                        return Ok(true);
                    }
                }
                Ok(false)
            }
            FilterExpr::Not { filter } => Ok(!self.doc_matches_filter_expr(doc_id, filter)?),
            FilterExpr::Facet { field, value } => {
                let facets_sec = self.facets_section_slice()?;
                let bm = self.resolve_facet_bitmap(facets_sec, field, value)?;
                Ok(bm.is_some_and(|b| b.contains(doc_id.as_u32())))
            }
            FilterExpr::Numeric { field, cmp, value } => {
                let Some(&col) = self.fast_columns.get(field) else {
                    return Ok(false);
                };
                let v = self.read_fast_value_f64(col, doc_id)?;
                Ok(cmp.matches(v, *value))
            }
            FilterExpr::NumericRange { field, gte, lte } => {
                let Some(&col) = self.fast_columns.get(field) else {
                    return Ok(false);
                };
                let v = self.read_fast_value_f64(col, doc_id)?;
                Ok(v >= *gte && v <= *lte)
            }
        }
    }

    fn resolve_optional_filter_groups<'a>(
        &'a self,
        groups: &[OptionalFilterGroup],
    ) -> Result<Vec<ResolvedOptionalGroup<'a>>> {
        if groups.is_empty() {
            return Ok(Vec::new());
        }
        let facets_sec = self.facets_section_slice()?;
        let mut out = Vec::with_capacity(groups.len());
        for group in groups {
            let mut resolved_group = Vec::with_capacity(group.filters.len());
            for clause in &group.filters {
                let bm = self.resolve_facet_bitmap(facets_sec, &clause.field, &clause.value)?;
                resolved_group.push((bm, clause.score, clause.negate));
            }
            out.push(resolved_group);
        }
        Ok(out)
    }

    fn resolve_excluded_bitmap(&self, rules: &EvaluatedRules) -> Result<RoaringBitmap> {
        let mut bm = RoaringBitmap::new();
        for &ext_id in &rules.excluded_external_ids {
            if let Some(doc_id) = self.lookup_doc_id_by_external_id(ext_id)? {
                bm.insert(doc_id.as_u32());
            }
        }
        Ok(bm)
    }

    fn resolve_affinity_bitmaps<'a>(
        &'a self,
        affinities: &[(&str, i64, f64)],
    ) -> Result<Vec<(Option<&'a RoaringBitmap>, f64)>> {
        let facets_sec = self.facets_section_slice()?;
        let mut out = Vec::with_capacity(affinities.len());
        for &(field, val, weight) in affinities {
            let bm = if let Some(&field_id) = self.facet_name_to_id.get(field) {
                self.facet_store.get_bitmap(facets_sec, field_id, val)?
            } else {
                None
            };
            out.push((bm, weight));
        }
        Ok(out)
    }

    /// Looks up the column of every boosted field once, so that scoring a document does not have to.
    fn resolve_business_boosts(&self, boosts: &BTreeMap<String, f64>) -> Vec<ResolvedBoost> {
        let norms = &self.metadata.fast_field_norms;
        boosts
            .iter()
            .filter_map(|(field, &weight)| {
                Some(ResolvedBoost {
                    col: *self.fast_columns.get(field)?,
                    norm: norms.get(field).copied().unwrap_or(BoostNorm::Log1p),
                    weight,
                })
            })
            .collect()
    }

    fn compute_business_boost(&self, doc_id: DocId, boosts: &[ResolvedBoost]) -> Result<f64> {
        let mut sum = 0.0_f64;
        for boost in boosts {
            let raw = self.read_fast_value_f64(boost.col, doc_id)?;
            sum = boost.weight.mul_add(boost.norm.apply(raw), sum);
        }
        Ok(sum)
    }

    fn lookup_facet_value(&self, field_name: &str, doc_id: DocId) -> Result<Option<i64>> {
        let Some(&field_id) = self.facet_name_to_id.get(field_name) else {
            return Ok(None);
        };
        let facets_sec = self.facets_section_slice()?;
        let entries = self.facet_store.entries_for_field(field_id);
        let saving = u64::try_from(entries.len()).unwrap_or(u64::MAX);
        if let Some(ordinals) =
            self.facet_store
                .ordinals(facets_sec, field_id, self.header.doc_count, saving)
        {
            return Ok(entries
                .get(ordinals.entry_of(doc_id))
                .map(|entry| entry.value_key));
        }
        let target = doc_id.as_u32();
        for entry in entries {
            let bm = entry.bitmap(facets_sec)?;
            if bm.contains(target) {
                return Ok(Some(entry.value_key));
            }
        }
        Ok(None)
    }

    fn lookup_doc_id_by_external_id(&self, external_id: i64) -> Result<Option<DocId>> {
        if self.header.doc_count == 0 {
            return Ok(None);
        }
        if self.metadata.external_ids_sorted {
            let mut lo = 0_u32;
            let mut hi = self.header.doc_count;
            while lo < hi {
                let mid = lo.saturating_add(hi.saturating_sub(lo) / 2);
                let val = self.read_external_id(DocId(mid))?;
                match val.cmp(&external_id) {
                    std::cmp::Ordering::Equal => return Ok(Some(DocId(mid))),
                    std::cmp::Ordering::Less => lo = mid.saturating_add(1),
                    std::cmp::Ordering::Greater => hi = mid,
                }
            }
            return Ok(None);
        }

        if let Some(map) = self.external_id_fallback.get() {
            return Ok(map.get(&external_id).copied());
        }

        let mut map = HashMap::with_capacity(usize::try_from(self.header.doc_count).unwrap_or(0));
        for raw_id in 0..self.header.doc_count {
            let doc_id = DocId(raw_id);
            let ext = self.read_external_id(doc_id)?;
            map.insert(ext, doc_id);
        }
        let _ = self.external_id_fallback.set(map);
        Ok(self
            .external_id_fallback
            .get()
            .and_then(|m| m.get(&external_id).copied()))
    }

    /// Returns every document in the posting lists of `entries`.
    fn collect_group_doc_ids(
        &self,
        entries: &[ExpandedTermItem],
        scratch: &mut SearchScratch,
    ) -> Result<RoaringBitmap> {
        let postings_sec = self.postings_range.slice(self.backing.as_bytes())?;
        // Long lists are gathered in one flat bit array, because converting it once is cheaper than
        // building and merging a compressed bitmap per term.
        let postings: u64 = entries.iter().map(|item| u64::from(item.entry.df)).sum();
        let doc_count = self.header.doc_count;
        let dense = postings >= DENSE_COLLECT_MIN_POSTINGS
            && postings.saturating_mul(DENSE_COLLECT_DOCS_PER_POSTING) >= u64::from(doc_count);
        if dense {
            let bytes = usize::try_from(doc_count.div_ceil(8)).unwrap_or(0);
            scratch.dense_bits.clear();
            scratch.dense_bits.resize(bytes, 0);
        }

        let mut group_bm = RoaringBitmap::new();
        let mut short_lists: Vec<u32> = Vec::new();
        for item in entries {
            let rel = ByteRange::from_offset_len(
                item.entry.posting_offset,
                u64::from(item.entry.posting_len),
                postings_sec.len(),
            )?;
            let posting_bytes = rel.slice(postings_sec)?;
            scratch.doc_ids.clear();

            let mut cursor = 0_usize;
            let mut prev_last: Option<DocId> = None;

            for _ in 0..item.entry.block_count {
                let hdr_slice = posting_bytes.get(cursor..).ok_or_else(|| {
                    SiltError::InvalidFormat("truncated posting block".to_owned())
                })?;
                let header = BlockHeader::decode(hdr_slice)?;
                cursor = cursor.saturating_add(BLOCK_HEADER_SIZE);

                let payload_len = usize::try_from(header.byte_len).map_err(|_| {
                    SiltError::InvalidFormat("posting block byte_len overflow".to_owned())
                })?;
                let payload_end = cursor.checked_add(payload_len).ok_or_else(|| {
                    SiltError::InvalidFormat("posting block end overflow".to_owned())
                })?;
                let payload = posting_bytes.get(cursor..payload_end).ok_or_else(|| {
                    SiltError::InvalidFormat("truncated posting block payload".to_owned())
                })?;
                cursor = payload_end;

                decode_block_doc_ids_masked(
                    header,
                    payload,
                    prev_last,
                    item.field_mask,
                    &mut scratch.raw_deltas,
                    &mut scratch.mask_scratch,
                    &mut scratch.doc_ids,
                )?;
                prev_last = Some(header.last_doc_id);
            }

            if dense {
                set_bits(&mut scratch.dense_bits, &scratch.doc_ids)?;
                continue;
            }
            if item.entry.block_count <= 1 {
                if !scratch.doc_ids.is_sorted_by(|a, b| a < b) {
                    return Err(SiltError::InvalidFormat(
                        "non-monotonic doc_ids in posting list".to_owned(),
                    ));
                }
                short_lists.extend_from_slice(&scratch.doc_ids);
                if short_lists.len() >= SHORT_LIST_BATCH_DOCS {
                    merge_doc_ids(&mut group_bm, &mut short_lists)?;
                }
                continue;
            }
            let term_bm = RoaringBitmap::from_sorted_iter(scratch.doc_ids.iter().copied())
                .map_err(|_| {
                    SiltError::InvalidFormat("non-monotonic doc_ids in posting list".to_owned())
                })?;
            group_bm |= term_bm;
        }
        if dense {
            return Ok(RoaringBitmap::from_lsb0_bytes(0, &scratch.dense_bits));
        }
        merge_doc_ids(&mut group_bm, &mut short_lists)?;
        Ok(group_bm)
    }

    fn collect_matched_doc_ids(
        &self,
        expanded_groups: &[ExpandedGroup],
        scratch: &mut SearchScratch,
    ) -> Result<RoaringBitmap> {
        let mut union_bm = RoaringBitmap::new();
        for group in expanded_groups {
            union_bm |= self.collect_group_doc_ids(&group.terms, scratch)?;
        }
        Ok(union_bm)
    }

    fn collect_matched_doc_ids_by_mode(
        &self,
        expanded_groups: &[ExpandedGroup],
        per_group_required: &[bool],
        scratch: &mut SearchScratch,
    ) -> Result<Option<RoaringBitmap>> {
        let has_required = per_group_required.iter().any(|&req| req);
        if !has_required {
            let union = self.collect_matched_doc_ids(expanded_groups, scratch)?;
            return Ok((!union.is_empty()).then_some(union));
        }

        let mut intersected: Option<RoaringBitmap> = None;
        for (group, &is_req) in expanded_groups.iter().zip(per_group_required.iter()) {
            if !is_req {
                continue;
            }
            if group.terms.is_empty() {
                return Ok(None);
            }
            let group_bm = self.collect_group_doc_ids(&group.terms, scratch)?;
            if group_bm.is_empty() {
                return Ok(None);
            }
            match intersected.as_mut() {
                Some(acc) => {
                    *acc &= &group_bm;
                    if acc.is_empty() {
                        return Ok(None);
                    }
                }
                None => intersected = Some(group_bm),
            }
        }
        Ok(intersected.filter(|bm| !bm.is_empty()))
    }

    /// Returns `true` when scanning a whole numeric column beats reading it for `docs` documents only.
    fn prefers_column_scan(&self, docs: u64) -> bool {
        docs.saturating_mul(COLUMN_SCAN_DOCS_PER_HIT) >= u64::from(self.header.doc_count)
    }

    /// Returns one set bit per document, ready to be narrowed by [`Self::retain_column_matches`].
    fn all_docs_bits(&self) -> Vec<u8> {
        let bytes = usize::try_from(self.header.doc_count.div_ceil(8)).unwrap_or(0);
        vec![u8::MAX; bytes]
    }

    /// Clears the bit of every document whose value in `col` is not accepted.
    ///
    /// The value type is resolved once per column instead of once per document, which leaves a loop
    /// the compiler can vectorize.
    fn retain_column_matches(
        &self,
        col: RuntimeFastColumn,
        bits: &mut [u8],
        accepts: impl Fn(f64) -> bool,
    ) -> Result<()> {
        let column = col.range.slice(self.backing.as_bytes())?;
        match col.kind {
            FastFieldKind::I64 => retain_bits(column, bits, |raw| {
                accepts(i64_to_f64(i64::from_le_bytes(raw)))
            }),
            FastFieldKind::U32 => retain_bits(column, bits, |raw| {
                accepts(f64::from(u32::from_le_bytes(raw)))
            }),
            FastFieldKind::F32 => retain_bits(column, bits, |raw| {
                accepts(f64::from(f32::from_le_bytes(raw)))
            }),
            FastFieldKind::F64 => {
                retain_bits(column, bits, |raw| accepts(f64::from_le_bytes(raw)));
            }
        }
        Ok(())
    }

    /// Calls `visit` with the value of `col` for every document of `docs`, in document order.
    ///
    /// Like [`Self::retain_column_matches`], resolves the value type once per column.
    fn for_each_value(
        &self,
        col: RuntimeFastColumn,
        docs: &RoaringBitmap,
        mut visit: impl FnMut(f64),
    ) -> Result<()> {
        let column = col.range.slice(self.backing.as_bytes())?;
        match col.kind {
            FastFieldKind::I64 => visit_elements(column, docs, |raw| {
                visit(i64_to_f64(i64::from_le_bytes(raw)));
            }),
            FastFieldKind::U32 => visit_elements(column, docs, |raw| {
                visit(f64::from(u32::from_le_bytes(raw)));
            }),
            FastFieldKind::F32 => visit_elements(column, docs, |raw| {
                visit(f64::from(f32::from_le_bytes(raw)));
            }),
            FastFieldKind::F64 => {
                visit_elements(column, docs, |raw| visit(f64::from_le_bytes(raw)))
            }
        }
    }

    /// Returns every document inside all `range_filters`.
    fn scan_ranges(
        &self,
        range_filters: &[(RuntimeFastColumn, NumericRange)],
    ) -> Result<RoaringBitmap> {
        let mut bits = self.all_docs_bits();
        for &(col, range) in range_filters {
            // Comparisons with NaN are false, so an absent bound rejects nothing. Same result as
            // `NumericRange::matches`, without a branch per bound.
            let [gte, gt, lte, lt, ne] = [range.gte, range.gt, range.lte, range.lt, range.ne]
                .map(|bound| bound.unwrap_or(f64::NAN));
            self.retain_column_matches(col, &mut bits, |value| {
                let rejected = u8::from(value < gte)
                    | u8::from(value <= gt)
                    | u8::from(value > lte)
                    | u8::from(value >= lt)
                    | (u8::from(value >= ne) & u8::from(value <= ne));
                rejected == 0
            })?;
        }
        Ok(RoaringBitmap::from_lsb0_bytes(0, &bits))
    }

    fn filter_bitmap_by_ranges(
        &self,
        source: &RoaringBitmap,
        range_filters: &[(RuntimeFastColumn, NumericRange)],
    ) -> Result<RoaringBitmap> {
        if self.prefers_column_scan(source.len()) {
            return Ok(self.scan_ranges(range_filters)? & source);
        }

        let bytes = self.backing.as_bytes();
        let mut prepared_cols = Vec::with_capacity(range_filters.len());
        for &(col, range) in range_filters {
            let slice = col.range.slice(bytes)?;
            prepared_cols.push((col.kind, slice, range));
        }

        let mut kept = Vec::with_capacity(usize::try_from(source.len()).unwrap_or(0).min(65_536));
        for raw_id in source {
            if raw_id >= self.header.doc_count {
                return Err(SiltError::InvalidFormat(format!(
                    "doc_id {raw_id} out of bounds"
                )));
            }
            let doc_usize = usize::try_from(raw_id)
                .map_err(|_| SiltError::InvalidFormat("doc_id usize overflow".to_owned()))?;
            let mut ok = true;
            for &(kind, slice, range) in &prepared_cols {
                let elem = usize::try_from(kind.element_size()).unwrap_or(8);
                let offset = doc_usize.checked_mul(elem).ok_or_else(|| {
                    SiltError::InvalidFormat("fast field offset overflow".to_owned())
                })?;
                let val = match kind {
                    FastFieldKind::I64 => i64_to_f64(read_i64_le(slice, offset)?),
                    FastFieldKind::U32 => f64::from(read_u32_le(slice, offset)?),
                    FastFieldKind::F32 => f64::from(read_f32_le(slice, offset)?),
                    FastFieldKind::F64 => f64::from_bits(read_u64_le(slice, offset)?),
                };
                if !range.matches(val) {
                    ok = false;
                    break;
                }
            }
            if ok {
                kept.push(raw_id);
            }
        }
        RoaringBitmap::from_sorted_iter(kept)
            .map_err(|_| SiltError::InvalidFormat("failed to build filtered bitmap".to_owned()))
    }

    fn matches_ranges(
        &self,
        doc_id: DocId,
        range_filters: &[(RuntimeFastColumn, NumericRange)],
    ) -> Result<bool> {
        for &(col, range) in range_filters {
            let val = self.read_fast_value_f64(col, doc_id)?;
            if !range.matches(val) {
                return Ok(false);
            }
        }
        Ok(true)
    }

    fn compute_all_aggregations(
        &self,
        matched: &RoaringBitmap,
        query: &Query,
    ) -> Result<FacetAggregations> {
        let facets = self.compute_facets(
            matched,
            &query.facets,
            query.facet_limit,
            query.facet_query.as_deref(),
            query.sort_facet_values_by,
        )?;
        let facets_stats = self.compute_facets_stats(matched, &query.facet_stats)?;
        let rating_facets = self.compute_rating_facets(matched, &query.rating_facets)?;
        Ok(FacetAggregations {
            facets,
            facets_stats,
            rating_facets,
        })
    }

    /// Estimates what intersecting `matched_docs` documents with the bitmaps of `values` facet values
    /// costs, in document reads.
    ///
    /// Sparse results are stored as sorted lists and have to be merged with the list of every value.
    /// Otherwise the bitmaps decide, whose cost stops growing once they become lists as well.
    fn bitmap_intersection_cost(&self, matched_docs: u64, values: usize) -> u64 {
        let docs = u64::from(self.header.doc_count);
        let values = u64::try_from(values).unwrap_or(u64::MAX);
        let lists = matched_docs < docs / 16 && values > 16;
        let intersect = if lists {
            values.saturating_mul(matched_docs).saturating_add(docs) / 2
        } else {
            values.saturating_mul(docs / 512).min(docs / 4)
        };
        intersect.saturating_add(values.saturating_mul(32))
    }

    /// Counts `matched` per facet value with one read per document, or returns `None` when
    /// intersecting it with the bitmap of every value is the better choice.
    fn count_by_ordinal(
        &self,
        matched: &RoaringBitmap,
        field_id: FieldId,
        values: usize,
    ) -> Result<Option<Vec<u64>>> {
        let saving = self
            .bitmap_intersection_cost(matched.len(), values)
            .saturating_sub(matched.len());
        if saving == 0 || matched.len() == u64::from(self.header.doc_count) {
            return Ok(None);
        }
        let facets_sec = self.facets_section_slice()?;
        let Some(ordinals) =
            self.facet_store
                .ordinals(facets_sec, field_id, self.header.doc_count, saving)
        else {
            return Ok(None);
        };
        Ok(Some(ordinals.count(matched, values)))
    }

    fn compute_facets(
        &self,
        matched: &RoaringBitmap,
        requested: &[String],
        facet_limit: usize,
        facet_query: Option<&str>,
        sort_by: FacetSortOrder,
    ) -> Result<BTreeMap<String, Vec<FacetBucket>>> {
        let mut out = BTreeMap::new();
        if requested.is_empty() {
            return Ok(out);
        }
        let facets_sec = self.facets_section_slice()?;
        let matches_all_docs = matched.len() == u64::from(self.header.doc_count);
        let norm_fq = facet_query
            .map(|q| normalize_text(q.trim()))
            .filter(|q| !q.is_empty());

        for field_name in requested {
            let mut counted = Vec::new();
            let dict = self.metadata.facet_dictionaries.get(field_name);
            if let Some(&field_id) = self.facet_name_to_id.get(field_name) {
                let entries = self.facet_store.entries_for_field(field_id);
                let counts = self.count_by_ordinal(matched, field_id, entries.len())?;
                for (idx, entry) in entries.iter().enumerate() {
                    let known_count = counts
                        .as_ref()
                        .map(|counts| counts.get(idx).copied().unwrap_or(0));
                    if known_count == Some(0) {
                        continue;
                    }
                    let label = dict.and_then(|labels| {
                        usize::try_from(entry.value_key)
                            .ok()
                            .and_then(|idx| labels.get(idx))
                    });
                    if let Some(ref needle) = norm_fq {
                        let matched_label = label.map_or_else(
                            || normalize_text(&entry.value_key.to_string()).contains(needle),
                            |lbl| normalize_text(lbl).contains(needle),
                        );
                        if !matched_label {
                            continue;
                        }
                    }
                    let count = match known_count {
                        Some(count) => count,
                        None if matches_all_docs => entry.bitmap(facets_sec)?.len(),
                        None => matched.intersection_len(entry.bitmap(facets_sec)?),
                    };
                    if count > 0 {
                        counted.push(CountedFacetValue {
                            value: entry.value_key,
                            label,
                            count,
                        });
                    }
                }
            }
            out.insert(
                field_name.clone(),
                top_facet_buckets(counted, sort_by, facet_limit),
            );
        }

        Ok(out)
    }

    fn compute_rating_facets(
        &self,
        matched: &RoaringBitmap,
        specs: &[RatingFacetSpec],
    ) -> Result<BTreeMap<String, Vec<FacetBucket>>> {
        let mut out = BTreeMap::new();
        if specs.is_empty() {
            return Ok(out);
        }
        if matched.is_empty() {
            return Ok(empty_rating_facet_map(specs));
        }
        let facets_sec = self.facets_section_slice()?;

        for spec in specs {
            let max_stars = usize::try_from(spec.max).unwrap_or(5);
            let mut counts = vec![0_u64; max_stars];

            if let Some(&col) = self.fast_columns.get(&spec.field) {
                let highest = f64::from(spec.max);
                self.for_each_value(col, matched, |value| {
                    if value.is_finite() && value >= 1.0 {
                        #[expect(
                            clippy::cast_possible_truncation,
                            clippy::cast_sign_loss,
                            reason = "the value is at least one and at most `spec.max`"
                        )]
                        let stars = value.min(highest) as usize;
                        if let Some(slot) = counts.get_mut(stars.saturating_sub(1)) {
                            *slot = slot.saturating_add(1);
                        }
                    }
                })?;
                // A value also counts for every threshold below the highest one it reaches.
                let mut reached = 0_u64;
                for slot in counts.iter_mut().rev() {
                    reached = reached.saturating_add(*slot);
                    *slot = reached;
                }
            } else if !self.metadata.facet_dictionaries.contains_key(&spec.field)
                && let Some(&field_id) = self.facet_name_to_id.get(&spec.field)
            {
                for entry in self.facet_store.entries_for_field(field_id) {
                    if entry.value_key < 1 {
                        continue;
                    }
                    let bm = entry.bitmap(facets_sec)?;
                    let c = matched.intersection_len(bm);
                    if c == 0 {
                        continue;
                    }
                    for (idx, slot) in counts.iter_mut().enumerate() {
                        let threshold = i64::try_from(idx.saturating_add(1)).unwrap_or(i64::MAX);
                        if entry.value_key >= threshold {
                            *slot = slot.saturating_add(c);
                        }
                    }
                }
            }

            let mut buckets = Vec::with_capacity(max_stars);
            for (idx, count) in counts.into_iter().enumerate() {
                if count > 0 {
                    let star = i64::try_from(idx.saturating_add(1)).unwrap_or(i64::MAX);
                    buckets.push(FacetBucket {
                        value: star,
                        label: None,
                        count,
                    });
                }
            }
            out.insert(spec.field.clone(), buckets);
        }

        Ok(out)
    }

    fn compute_facets_stats(
        &self,
        matched: &RoaringBitmap,
        requested: &[String],
    ) -> Result<BTreeMap<String, FacetStats>> {
        let mut out = BTreeMap::new();
        if requested.is_empty() || matched.is_empty() {
            return Ok(out);
        }

        let target_fields: Vec<String> = if requested.iter().any(|f| f == "*") {
            self.fast_field_names()
        } else {
            let mut dedup = BTreeSet::new();
            for field in requested {
                if !field.starts_with("__") && self.fast_columns.contains_key(field) {
                    dedup.insert(field.clone());
                }
            }
            dedup.into_iter().collect()
        };

        if target_fields.is_empty() {
            return Ok(out);
        }

        for field_name in target_fields {
            let Some(&col) = self.fast_columns.get(&field_name) else {
                continue;
            };

            let mut min_v = f64::INFINITY;
            let mut max_v = f64::NEG_INFINITY;
            let mut sum = 0.0_f64;
            let mut count = 0_u64;

            self.for_each_value(col, matched, |value| {
                if value.is_finite() {
                    min_v = min_v.min(value);
                    max_v = max_v.max(value);
                    sum += value;
                    count = count.saturating_add(1);
                }
            })?;

            if count > 0 && min_v.is_finite() && max_v.is_finite() {
                out.insert(
                    field_name,
                    FacetStats {
                        min: min_v,
                        max: max_v,
                        avg: sum / u64_to_f64(count),
                        sum,
                    },
                );
            }
        }

        Ok(out)
    }

    fn resolve_distinct_target<'a>(&'a self, query: &'a Query) -> Option<(&'a str, usize)> {
        query
            .resolve_distinct(self.metadata.attribute_for_distinct.as_deref())
            .filter(|&(field, _)| {
                self.facet_name_to_id.contains_key(field) || self.fast_columns.contains_key(field)
            })
    }

    /// Scores the documents that take part in re-ranking: the first `top_k` in sort order, and those
    /// tied with the last one if the final scores still have to decide between them.
    #[expect(
        clippy::too_many_arguments,
        reason = "sorted candidate scoring requires query, matched bitmap, expanded terms, sorts, top_k, and stats"
    )]
    fn score_sorted_candidates(
        &self,
        query: &Query,
        matched: &RoaringBitmap,
        expanded_groups: &[ExpandedGroup],
        resolved_sorts: &[ResolvedSort],
        modifies_scores: bool,
        top_k: usize,
        want_explain: bool,
        stats: &mut WandStats,
    ) -> Result<Vec<WandHit>> {
        let selected = self.first_in_sort_order(query, matched, resolved_sorts, top_k)?;
        // One pass over all selected documents: preparing the cursors again for each of them would
        // multiply the cost of a token that expands to thousands of terms.
        let cursors = self.build_group_cursors(expanded_groups)?;
        let mut hits = score_bitmap_docs(cursors, &selected, self, want_explain, stats)?;
        if !modifies_scores {
            self.truncate_in_sort_order(query, &mut hits, resolved_sorts, top_k)?;
        }
        Ok(hits)
    }

    /// Returns the first `top_k` of `matched` in sort order, and those tied with the last one as far
    /// as scores are not needed to tell.
    fn first_in_sort_order(
        &self,
        query: &Query,
        matched: &RoaringBitmap,
        resolved_sorts: &[ResolvedSort],
        top_k: usize,
    ) -> Result<RoaringBitmap> {
        let selection =
            self.select_top_k_by_fast_sort(query, matched, resolved_sorts, top_k, true)?;
        let doc_ids = selection.chosen.iter().chain(&selection.tied);
        Ok(doc_ids.map(|doc_id| doc_id.as_u32()).collect())
    }

    /// Cuts `hits`, which are in `doc_id` order, to the first `top_k` in sort order by text scores.
    fn truncate_in_sort_order(
        &self,
        query: &Query,
        hits: &mut Vec<WandHit>,
        resolved_sorts: &[ResolvedSort],
        top_k: usize,
    ) -> Result<()> {
        if hits.len() <= top_k {
            return Ok(());
        }
        let mut keys = Vec::with_capacity(hits.len().saturating_mul(resolved_sorts.len()));
        for hit in hits.iter() {
            self.append_sort_keys(query, hit.doc_id, hit.score, resolved_sorts, &mut keys)?;
        }
        let score = |row: usize| hits.get(row).map_or(0.0, |hit| hit.score);
        let mut rows: Vec<usize> = (0..hits.len()).collect();
        rows.select_nth_unstable_by(top_k, |&a, &b| {
            compare_sort_rows(&keys, a, b, resolved_sorts)
                .then_with(|| score(b).total_cmp(&score(a)))
                .then_with(|| a.cmp(&b))
        });
        rows.truncate(top_k);
        rows.sort_unstable();
        let mut kept_rows = rows.into_iter().peekable();
        let mut row = 0_usize;
        hits.retain(|_| {
            let keep = kept_rows.next_if_eq(&row).is_some();
            row = row.saturating_add(1);
            keep
        });
        Ok(())
    }

    fn empty_facet_map(&self, requested_facets: &[String]) -> BTreeMap<String, Vec<FacetBucket>> {
        let mut facets = BTreeMap::new();
        for field in requested_facets {
            facets.insert(field.clone(), Vec::new());
        }
        let _ = self.header.doc_count;
        facets
    }

    /// Reads the stored field map for `doc_id` from the optional stored documents section.
    ///
    /// Returns `Ok(None)` when the index was built without stored fields.
    ///
    /// # Errors
    /// Returns [`SiltError::InvalidFormat`] if the stored document section or offsets are corrupt.
    pub fn read_stored_doc(
        &self,
        doc_id: DocId,
    ) -> Result<Option<BTreeMap<String, serde_json::Value>>> {
        let Some(mut stored) = self.stored_docs_reader()? else {
            return Ok(None);
        };
        if doc_id.as_u32() >= self.header.doc_count {
            return Err(SiltError::InvalidFormat(format!(
                "doc_id {} out of bounds",
                doc_id.as_u32()
            )));
        }
        parse_stored_fields(stored.json(doc_id)?, |_| true).map(Some)
    }

    fn stored_docs_reader(&self) -> Result<Option<StoredDocsReader<'_>>> {
        self.stored_docs
            .map(|section| section.reader(self.backing.as_bytes(), self.header.doc_count))
            .transpose()
    }

    fn populate_stored_and_highlights(
        &self,
        query: &Query,
        query_tokens: &[String],
        expanded_groups: &[ExpandedGroup],
        hits: &mut [SearchHit],
    ) -> Result<()> {
        if hits.is_empty() {
            return Ok(());
        }
        let Some(mut stored) = self.stored_docs_reader()? else {
            return Ok(());
        };
        let pre_tag = query
            .highlight_pre_tag
            .as_deref()
            .unwrap_or(DEFAULT_HIGHLIGHT_PRE_TAG);
        let post_tag = query
            .highlight_post_tag
            .as_deref()
            .unwrap_or(DEFAULT_HIGHLIGHT_POST_TAG);
        let ellipsis = query
            .snippet_ellipsis_text
            .as_deref()
            .unwrap_or(DEFAULT_SNIPPET_ELLIPSIS_TEXT);

        let snippet_spec = query
            .attributes_to_snippet
            .as_deref()
            .map(SnippetSelector::parse)
            .filter(|spec| !spec.is_empty_explicit());

        let highlight_plan = if query.highlight || snippet_spec.is_some() {
            build_highlight_plan(query_tokens, expanded_groups)
        } else {
            HighlightPlan::new()
        };

        let retrieve_spec = query
            .attributes_to_retrieve
            .as_deref()
            .map(AttributeSelector::parse);
        let highlight_spec = query
            .attributes_to_highlight
            .as_deref()
            .map(AttributeSelector::parse)
            .or_else(|| retrieve_spec.clone());

        let retrieves = |name: &str| {
            retrieve_spec
                .as_ref()
                .is_some_and(|spec| spec.includes_top_level(name))
        };
        let highlights = |name: &str| {
            query.highlight
                && highlight_spec
                    .as_ref()
                    .is_none_or(|spec| spec.reads_field(name))
        };
        let snippets = |name: &str| {
            snippet_spec
                .as_ref()
                .is_some_and(|spec| spec.reads_field(name))
        };

        for hit in hits {
            let mut doc_map = parse_stored_fields(stored.json(hit.doc_id)?, |name| {
                retrieves(name) || highlights(name) || snippets(name)
            })?;
            if query.highlight {
                let (highlighted, highlight_result) = build_hit_highlights(
                    &doc_map,
                    &highlight_plan,
                    highlight_spec.as_ref(),
                    pre_tag,
                    post_tag,
                );
                hit.highlights = Some(highlighted);
                hit.highlight_result = Some(highlight_result);
            }
            if let Some(ref spec) = snippet_spec {
                hit.snippet_result = Some(build_hit_snippets(
                    &doc_map,
                    &highlight_plan,
                    spec,
                    pre_tag,
                    post_tag,
                    ellipsis,
                ));
            }
            if retrieve_spec.is_some() {
                if query.highlight || snippet_spec.is_some() {
                    doc_map.retain(|name, _| retrieves(name));
                }
                hit.fields = Some(doc_map);
            }
        }
        Ok(())
    }

    fn facets_section_slice(&self) -> Result<&[u8]> {
        self.facets_range
            .map_or(Ok(&[]), |r| r.slice(self.backing.as_bytes()))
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

    fn resolve_sort_specs(&self, query: &Query) -> Result<Vec<ResolvedSort>> {
        if query.sort.is_empty() {
            if query.around_lat_lng.is_some() {
                return Ok(vec![ResolvedSort::GeoDistance(SortOrder::Asc)]);
            }
            return Ok(Vec::new());
        }
        let mut resolved = Vec::with_capacity(query.sort.len());
        for spec in &query.sort {
            if spec.field == "_score" {
                resolved.push(ResolvedSort::Score(spec.order));
                continue;
            }
            if spec.field == "_geo" {
                resolved.push(ResolvedSort::GeoDistance(spec.order));
                continue;
            }
            let Some(&col) = self.fast_columns.get(&spec.field) else {
                return Err(SiltError::InvalidQuery(format!(
                    "unknown sort field `{}` (must be a numeric Fast Field, `_geo`, or `_score`)",
                    spec.field
                )));
            };
            resolved.push(ResolvedSort::FastField(col, spec.order));
        }
        Ok(resolved)
    }

    fn read_fast_sort_key(&self, col: RuntimeFastColumn, doc_id: DocId) -> Result<SortKey> {
        if doc_id.as_u32() >= self.header.doc_count {
            return Err(SiltError::InvalidFormat(format!(
                "doc_id {} out of bounds",
                doc_id.as_u32()
            )));
        }
        let bytes = self.backing.as_bytes();
        let slice = col.range.slice(bytes)?;
        let elem = usize::try_from(col.kind.element_size()).unwrap_or(8);
        let offset = doc_id
            .as_usize()
            .checked_mul(elem)
            .ok_or_else(|| SiltError::InvalidFormat("fast field offset overflow".to_owned()))?;
        match col.kind {
            FastFieldKind::I64 => Ok(SortKey::I64(read_i64_le(slice, offset)?)),
            FastFieldKind::U32 => Ok(SortKey::I64(i64::from(read_u32_le(slice, offset)?))),
            FastFieldKind::F32 => Ok(SortKey::F64(f64::from(read_f32_le(slice, offset)?))),
            FastFieldKind::F64 => Ok(SortKey::F64(f64::from_bits(read_u64_le(slice, offset)?))),
        }
    }

    /// Appends one key per sort clause to `keys`, so that callers keep the keys of all documents in a
    /// single allocation.
    fn append_sort_keys(
        &self,
        query: &Query,
        doc_id: DocId,
        score: f64,
        resolved_sorts: &[ResolvedSort],
        keys: &mut Vec<SortKey>,
    ) -> Result<()> {
        for &spec in resolved_sorts {
            keys.push(match spec {
                ResolvedSort::Score(_) => SortKey::F64(score),
                ResolvedSort::FastField(col, _) => self.read_fast_sort_key(col, doc_id)?,
                ResolvedSort::GeoDistance(_) => {
                    let origin = query.around_lat_lng.map(GeoOrigin::new);
                    SortKey::GeoDist(self.bucketed_geo_distance(query, origin, doc_id)?)
                }
            });
        }
        Ok(())
    }

    /// Returns the distance from `origin`, the query center, rounded to the query precision, or `None`
    /// when the query has no center or the document has no location.
    fn bucketed_geo_distance(
        &self,
        query: &Query,
        origin: Option<GeoOrigin>,
        doc_id: DocId,
    ) -> Result<Option<u64>> {
        let Some(origin) = origin else {
            return Ok(None);
        };
        let Some(point) = self.read_geo_point(doc_id)? else {
            return Ok(None);
        };
        let default_precision = AroundPrecision::default();
        let precision = query
            .around_precision
            .as_ref()
            .unwrap_or(&default_precision);
        let (bucketed, _) = precision.quantize(origin.distance_u64(point));
        Ok(Some(bucketed))
    }

    /// Selects the Top-K documents by the leading sort clauses that do not depend on scores.
    ///
    /// Each clause only decides between the documents that the clauses before it left tied at the cut,
    /// so memory grows with `top_k` and those ties instead of with all matches.
    fn select_top_k_by_fast_sort(
        &self,
        query: &Query,
        matched: &RoaringBitmap,
        resolved_sorts: &[ResolvedSort],
        top_k: usize,
        collect_ties: bool,
    ) -> Result<SortSelection> {
        if top_k == 0 || matched.is_empty() {
            return Ok(SortSelection::default());
        }
        let fast_only: Vec<ResolvedSort> = resolved_sorts
            .iter()
            .take_while(|s| {
                matches!(
                    s,
                    ResolvedSort::FastField(_, _) | ResolvedSort::GeoDistance(_)
                )
            })
            .copied()
            .collect();
        if let [] | [_] = fast_only.as_slice() {
            let undecided = ResolvedSort::Score(SortOrder::Desc);
            let spec = fast_only.first().copied().unwrap_or(undecided);
            return self.select_top_k_by_single_key(query, matched, spec, top_k, collect_ties);
        }

        let mut selection = SortSelection::default();
        if usize::try_from(matched.len()).is_ok_and(|total| total <= top_k) {
            selection.chosen.extend(matched.iter().map(DocId));
        } else {
            let mut undecided = Cow::Borrowed(matched);
            let mut specs = fast_only.iter().peekable();
            while let Some(&spec) = specs.next() {
                let is_last = specs.peek().is_none();
                let room = top_k.saturating_sub(selection.chosen.len());
                let mut step = self.select_top_k_by_single_key(
                    query,
                    &undecided,
                    spec,
                    room,
                    collect_ties || !is_last,
                )?;
                if is_last || step.tied.is_empty() {
                    selection.chosen.append(&mut step.chosen);
                    selection.tied = step.tied;
                    break;
                }
                let at_cut = self.split_off_ties_with_last(query, &mut step.chosen, spec)?;
                selection.chosen.append(&mut step.chosen);
                let doc_ids = at_cut
                    .iter()
                    .chain(&step.tied)
                    .map(|doc_id| doc_id.as_u32());
                let ties = RoaringBitmap::from_sorted_iter(doc_ids)
                    .map_err(|_| SiltError::InvalidFormat("unsorted tied doc_ids".to_owned()))?;
                undecided = Cow::Owned(ties);
            }
        }
        self.sort_by_fast_keys(query, &mut selection.chosen, &fast_only)?;
        Ok(selection)
    }

    /// Splits off the documents of the sorted, non-empty `chosen` that `spec` ranks equal to the last.
    fn split_off_ties_with_last(
        &self,
        query: &Query,
        chosen: &mut Vec<DocId>,
        spec: ResolvedSort,
    ) -> Result<Vec<DocId>> {
        let mut keys = Vec::with_capacity(chosen.len());
        for &doc_id in chosen.iter() {
            self.append_sort_keys(query, doc_id, 0.0, &[spec], &mut keys)?;
        }
        let last = chosen.len().saturating_sub(1);
        let first_tie = (0..last)
            .find(|&row| compare_sort_rows(&keys, row, last, &[spec]).is_eq())
            .unwrap_or(last);
        Ok(chosen.split_off(first_tie))
    }

    /// Sorts `doc_ids` by clauses that do not depend on scores, with ties broken by document id.
    fn sort_by_fast_keys(
        &self,
        query: &Query,
        doc_ids: &mut Vec<DocId>,
        sorts: &[ResolvedSort],
    ) -> Result<()> {
        let mut keys = Vec::with_capacity(doc_ids.len().saturating_mul(sorts.len()));
        for &doc_id in doc_ids.iter() {
            self.append_sort_keys(query, doc_id, 0.0, sorts, &mut keys)?;
        }
        let mut order: Vec<(usize, DocId)> = doc_ids.iter().copied().enumerate().collect();
        order.sort_unstable_by(|a, b| {
            compare_sort_rows(&keys, a.0, b.0, sorts).then_with(|| a.1.cmp(&b.1))
        });
        doc_ids.clear();
        doc_ids.extend(order.into_iter().map(|(_, doc_id)| doc_id));
        Ok(())
    }

    /// Selects the Top-K documents for one sort clause while holding only `O(top_k)` entries.
    ///
    /// Every key is mapped to a `u64` whose ascending order is the requested one, so sorting a million
    /// documents neither allocates per document nor compares enum values.
    fn select_top_k_by_single_key(
        &self,
        query: &Query,
        matched: &RoaringBitmap,
        spec: ResolvedSort,
        top_k: usize,
        collect_ties: bool,
    ) -> Result<SortSelection> {
        match spec {
            ResolvedSort::FastField(col, order) => {
                let column = col.range.slice(self.backing.as_bytes())?;
                let descending = matches!(order, SortOrder::Desc);
                let directed = |key: u64| if descending { !key } else { key };
                let offset = |raw_id: u32, size: usize| {
                    usize::try_from(raw_id)
                        .unwrap_or(usize::MAX)
                        .saturating_mul(size)
                };
                match col.kind {
                    FastFieldKind::I64 => select_top_k(matched, top_k, collect_ties, |raw_id| {
                        let value = read_i64_le(column, offset(raw_id, 8))?;
                        Ok(directed(i64_order_key(value)))
                    }),
                    FastFieldKind::U32 => select_top_k(matched, top_k, collect_ties, |raw_id| {
                        let value = read_u32_le(column, offset(raw_id, 4))?;
                        Ok(directed(u64::from(value)))
                    }),
                    FastFieldKind::F32 => select_top_k(matched, top_k, collect_ties, |raw_id| {
                        let value = read_f32_le(column, offset(raw_id, 4))?;
                        Ok(directed(f64_order_key(f64::from(value))))
                    }),
                    FastFieldKind::F64 => select_top_k(matched, top_k, collect_ties, |raw_id| {
                        let value = f64::from_bits(read_u64_le(column, offset(raw_id, 8))?);
                        Ok(directed(f64_order_key(value)))
                    }),
                }
            }
            ResolvedSort::GeoDistance(order) => {
                let farthest = u64::MAX.saturating_sub(1);
                let origin = query.around_lat_lng.map(GeoOrigin::new);
                select_top_k(matched, top_k, collect_ties, |raw_id| {
                    let doc_id = DocId(raw_id);
                    // Documents without a location come last in both directions.
                    let Some(distance) = self.bucketed_geo_distance(query, origin, doc_id)? else {
                        return Ok(u64::MAX);
                    };
                    let near = distance.min(farthest);
                    Ok(match order {
                        SortOrder::Asc => near,
                        SortOrder::Desc => farthest.saturating_sub(near),
                    })
                })
            }
            ResolvedSort::Score(_) => select_top_k(matched, top_k, collect_ties, |_| Ok(0)),
        }
    }

    fn read_fast_value_f64(&self, col: RuntimeFastColumn, doc_id: DocId) -> Result<f64> {
        if doc_id.as_u32() >= self.header.doc_count {
            return Err(SiltError::InvalidFormat(format!(
                "doc_id {} out of bounds",
                doc_id.as_u32()
            )));
        }
        let bytes = self.backing.as_bytes();
        let slice = col.range.slice(bytes)?;
        let elem = usize::try_from(col.kind.element_size()).unwrap_or(8);
        let offset = doc_id
            .as_usize()
            .checked_mul(elem)
            .ok_or_else(|| SiltError::InvalidFormat("fast field offset overflow".to_owned()))?;
        match col.kind {
            FastFieldKind::I64 => Ok(i64_to_f64(read_i64_le(slice, offset)?)),
            FastFieldKind::U32 => Ok(f64::from(read_u32_le(slice, offset)?)),
            FastFieldKind::F32 => Ok(f64::from(read_f32_le(slice, offset)?)),
            FastFieldKind::F64 => Ok(f64::from_bits(read_u64_le(slice, offset)?)),
        }
    }

    fn find_text_field(&self, field_id: FieldId) -> Option<&RuntimeTextField> {
        let idx = usize::from(field_id.as_u16());
        if let Some(field) = self.text_fields.get(idx)
            && field.id == field_id
        {
            return Some(field);
        }
        self.text_fields.iter().find(|f| f.id == field_id)
    }
}

impl PostingScorer for Index {
    fn doc_count(&self) -> u32 {
        self.header.doc_count
    }

    fn score_posting(
        &self,
        doc_id: DocId,
        field_mask: u16,
        field_tfs: &[u32],
        idf: f64,
    ) -> Result<f64> {
        self.score_posting_masked(doc_id, field_mask, field_tfs, idf, u16::MAX)
    }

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
        if doc_id.as_u32() >= self.header.doc_count {
            return Err(SiltError::InvalidFormat(format!(
                "posting doc_id {} exceeds doc_count {}",
                doc_id.as_u32(),
                self.header.doc_count
            )));
        }
        let k1 = self.metadata.bm25_k1;
        let b = self.metadata.bm25_b;
        let one_minus_b = 1.0 - b;
        let bytes = self.backing.as_bytes();
        let doc_offset = doc_id
            .as_usize()
            .checked_mul(4)
            .ok_or_else(|| SiltError::InvalidFormat("field length offset overflow".to_owned()))?;

        let mut weighted_tf = 0.0_f64;
        let mut remaining = field_mask;
        let mut tf_idx = 0_usize;

        while remaining != 0 {
            let bit = u16::try_from(remaining.trailing_zeros()).unwrap_or(0);
            remaining &= remaining.saturating_sub(1);
            let tf = field_tfs.get(tf_idx).copied().ok_or_else(|| {
                SiltError::InvalidFormat("missing field_tf entry in block".to_owned())
            })?;
            tf_idx = tf_idx.saturating_add(1);

            if (allowed_field_mask & (1_u16 << bit)) == 0 {
                continue;
            }
            if let Some(field) = self.find_text_field(FieldId(bit))
                && field.avg_length > 0.0
            {
                let col = field.dl_range.slice(bytes)?;
                let dl = f64::from(read_u32_le(col, doc_offset)?);
                let norm = b.mul_add(dl / field.avg_length, one_minus_b);
                if norm > 0.0 {
                    weighted_tf += field.weight * f64::from(tf) / norm;
                }
            }
        }

        if weighted_tf <= 0.0 {
            return Ok(0.0);
        }
        Ok(idf * (weighted_tf * (k1 + 1.0)) / (weighted_tf + k1))
    }
}

fn parse_kana_infix_section(
    bytes: &[u8],
    toc: &[TocEntry],
    sections: &BTreeMap<SectionKind, ByteRange>,
    term_count: u32,
    scripts: InfixScripts,
) -> Result<Option<KanaInfixSection>> {
    let Some((&range, entry)) = sections
        .get(&SectionKind::KanaInfix)
        .zip(toc.iter().find(|e| e.kind == SectionKind::KanaInfix))
    else {
        return Ok(None);
    };
    KanaInfixDictionary::parse(range.slice(bytes)?, term_count)?;
    Ok(Some(KanaInfixSection {
        range,
        scripts,
        expected_crc32c: entry.crc32c,
        actual_crc32c: OnceLock::new(),
    }))
}

#[derive(Debug, Clone)]
struct AttributeSelector {
    explicit_empty: bool,
    select_all: bool,
    includes: BTreeSet<String>,
    excludes: BTreeSet<String>,
    nested_includes: BTreeMap<String, Vec<String>>,
}

impl AttributeSelector {
    fn parse(raw: &[String]) -> Self {
        if raw.is_empty() {
            return Self {
                explicit_empty: true,
                select_all: false,
                includes: BTreeSet::new(),
                excludes: BTreeSet::new(),
                nested_includes: BTreeMap::new(),
            };
        }
        let mut select_all = false;
        let mut includes = BTreeSet::new();
        let mut excludes = BTreeSet::new();
        let mut nested_includes: BTreeMap<String, Vec<String>> = BTreeMap::new();

        for item in raw {
            if item == "*" {
                select_all = true;
            } else if let Some(excluded) = item.strip_prefix('-') {
                if !excluded.is_empty() {
                    excludes.insert(excluded.to_owned());
                }
            } else if let Some((root, rest)) = item.split_once('.') {
                if !root.is_empty() && !rest.is_empty() {
                    nested_includes
                        .entry(root.to_owned())
                        .or_default()
                        .push(rest.to_owned());
                }
            } else if !item.is_empty() {
                includes.insert(item.clone());
            }
        }

        if includes.is_empty() && nested_includes.is_empty() && !excludes.is_empty() {
            select_all = true;
        }

        Self {
            explicit_empty: false,
            select_all,
            includes,
            excludes,
            nested_includes,
        }
    }

    const fn is_empty_explicit(&self) -> bool {
        self.explicit_empty
    }

    fn includes_top_level(&self, field: &str) -> bool {
        if self.excludes.contains(field) {
            return false;
        }
        self.select_all || self.includes.contains(field)
    }

    /// Returns `true` when this selector reads any part of `field`.
    fn reads_field(&self, field: &str) -> bool {
        self.includes_top_level(field)
            || (self.nested_includes.contains_key(field) && !self.excludes.contains(field))
    }

    fn nested_paths_for(&self, field: &str) -> Option<Vec<&str>> {
        if self.includes_top_level(field) || self.excludes.contains(field) {
            return None;
        }
        self.nested_includes
            .get(field)
            .map(|paths| paths.iter().map(String::as_str).collect())
    }
}

fn build_hit_highlights(
    doc_map: &BTreeMap<String, serde_json::Value>,
    highlight_plan: &HighlightPlan,
    highlight_spec: Option<&AttributeSelector>,
    pre_tag: &str,
    post_tag: &str,
) -> (BTreeMap<String, String>, BTreeMap<String, HighlightNode>) {
    let mut highlighted = BTreeMap::new();
    let mut highlight_result = BTreeMap::new();
    for (field, val) in doc_map {
        if let Some(spec) = highlight_spec {
            if spec.is_empty_explicit() {
                continue;
            }
            if let Some(sub_paths) = spec.nested_paths_for(field) {
                if let Some(node) =
                    highlight_nested_paths(highlight_plan, val, &sub_paths, pre_tag, post_tag)
                {
                    highlight_result.insert(field.clone(), node);
                }
                continue;
            }
            if !spec.includes_top_level(field) {
                continue;
            }
        }
        if let Some(raw_str) = val.as_str() {
            let (text, result) =
                highlight_plan.highlight_text_and_field(raw_str, pre_tag, post_tag);
            highlighted.insert(field.clone(), text);
            highlight_result.insert(field.clone(), HighlightNode::Field(result));
        } else if let Some(node) = highlight_plan.highlight_json_value(val, pre_tag, post_tag) {
            highlight_result.insert(field.clone(), node);
        }
    }
    (highlighted, highlight_result)
}

fn build_hit_snippets(
    doc_map: &BTreeMap<String, serde_json::Value>,
    highlight_plan: &HighlightPlan,
    spec: &SnippetSelector,
    pre_tag: &str,
    post_tag: &str,
    ellipsis: &str,
) -> BTreeMap<String, SnippetNode> {
    let mut snippet_result = BTreeMap::new();
    for (field, val) in doc_map {
        if let Some(sub_paths) = spec.nested_paths_for(field) {
            if let Some(node) =
                snippet_nested_paths(highlight_plan, val, &sub_paths, pre_tag, post_tag, ellipsis)
            {
                snippet_result.insert(field.clone(), node);
            }
            continue;
        }
        if let Some(max_words) = spec.words_for_top_level(field)
            && let Some(node) =
                highlight_plan.snippet_json_value(val, max_words, pre_tag, post_tag, ellipsis)
        {
            snippet_result.insert(field.clone(), node);
        }
    }
    snippet_result
}

fn highlight_nested_paths(
    plan: &HighlightPlan,
    value: &serde_json::Value,
    sub_paths: &[&str],
    pre_tag: &str,
    post_tag: &str,
) -> Option<HighlightNode> {
    let serde_json::Value::Object(map) = value else {
        return None;
    };
    let mut out = BTreeMap::new();
    for path in sub_paths {
        if let Some((head, tail)) = path.split_once('.') {
            if let Some(child_val) = map.get(head)
                && let Some(node) =
                    highlight_nested_paths(plan, child_val, &[tail], pre_tag, post_tag)
            {
                merge_highlight_node(&mut out, head, node);
            }
        } else if let Some(child_val) = map.get(*path)
            && let Some(node) = plan.highlight_json_value(child_val, pre_tag, post_tag)
        {
            out.insert((*path).to_owned(), node);
        }
    }
    (!out.is_empty()).then_some(HighlightNode::Object(out))
}

fn merge_highlight_node(
    target: &mut BTreeMap<String, HighlightNode>,
    key: &str,
    node: HighlightNode,
) {
    if let (Some(HighlightNode::Object(existing)), HighlightNode::Object(incoming)) =
        (target.get_mut(key), &node)
    {
        for (k, v) in incoming {
            existing.insert(k.clone(), v.clone());
        }
        return;
    }
    target.insert(key.to_owned(), node);
}

#[derive(Debug, Clone)]
struct SnippetSelector {
    explicit_empty: bool,
    wildcard_words: Option<usize>,
    includes: BTreeMap<String, usize>,
    excludes: BTreeSet<String>,
    nested_includes: BTreeMap<String, Vec<(String, usize)>>,
}

impl SnippetSelector {
    fn parse(raw: &[String]) -> Self {
        if raw.is_empty() {
            return Self {
                explicit_empty: true,
                wildcard_words: None,
                includes: BTreeMap::new(),
                excludes: BTreeSet::new(),
                nested_includes: BTreeMap::new(),
            };
        }
        let mut wildcard_words = None;
        let mut includes = BTreeMap::new();
        let mut excludes = BTreeSet::new();
        let mut nested_includes: BTreeMap<String, Vec<(String, usize)>> = BTreeMap::new();

        for item in raw {
            let (attr_part, words) = parse_snippet_attribute_spec(item);
            if attr_part == "*" {
                wildcard_words = Some(words);
            } else if let Some(excluded) = attr_part.strip_prefix('-') {
                if !excluded.is_empty() {
                    excludes.insert(excluded.to_owned());
                }
            } else if let Some((root, rest)) = attr_part.split_once('.') {
                if !root.is_empty() && !rest.is_empty() {
                    nested_includes
                        .entry(root.to_owned())
                        .or_default()
                        .push((rest.to_owned(), words));
                }
            } else if !attr_part.is_empty() {
                includes.insert(attr_part.to_owned(), words);
            }
        }

        Self {
            explicit_empty: false,
            wildcard_words,
            includes,
            excludes,
            nested_includes,
        }
    }

    const fn is_empty_explicit(&self) -> bool {
        self.explicit_empty
    }

    fn words_for_top_level(&self, field: &str) -> Option<usize> {
        if self.excludes.contains(field) {
            return None;
        }
        self.includes.get(field).copied().or(self.wildcard_words)
    }

    /// Returns `true` when this selector reads any part of `field`.
    fn reads_field(&self, field: &str) -> bool {
        self.words_for_top_level(field).is_some()
            || (self.nested_includes.contains_key(field) && !self.excludes.contains(field))
    }

    fn nested_paths_for(&self, field: &str) -> Option<Vec<(&str, usize)>> {
        if self.words_for_top_level(field).is_some() || self.excludes.contains(field) {
            return None;
        }
        self.nested_includes.get(field).map(|paths| {
            paths
                .iter()
                .map(|(path, words)| (path.as_str(), *words))
                .collect()
        })
    }
}

fn snippet_nested_paths(
    plan: &HighlightPlan,
    value: &serde_json::Value,
    sub_paths: &[(&str, usize)],
    pre_tag: &str,
    post_tag: &str,
    ellipsis: &str,
) -> Option<SnippetNode> {
    let serde_json::Value::Object(map) = value else {
        return None;
    };
    let mut out = BTreeMap::new();
    for &(path, words) in sub_paths {
        if let Some((head, tail)) = path.split_once('.') {
            if let Some(child_val) = map.get(head)
                && let Some(node) = snippet_nested_paths(
                    plan,
                    child_val,
                    &[(tail, words)],
                    pre_tag,
                    post_tag,
                    ellipsis,
                )
            {
                merge_snippet_node(&mut out, head, node);
            }
        } else if let Some(child_val) = map.get(path)
            && let Some(node) =
                plan.snippet_json_value(child_val, words, pre_tag, post_tag, ellipsis)
        {
            out.insert(path.to_owned(), node);
        }
    }
    (!out.is_empty()).then_some(SnippetNode::Object(out))
}

fn merge_snippet_node(target: &mut BTreeMap<String, SnippetNode>, key: &str, node: SnippetNode) {
    if let (Some(SnippetNode::Object(existing)), SnippetNode::Object(incoming)) =
        (target.get_mut(key), &node)
    {
        for (k, v) in incoming {
            existing.insert(k.clone(), v.clone());
        }
        return;
    }
    target.insert(key.to_owned(), node);
}

fn build_highlight_plan(
    query_tokens: &[String],
    expanded_groups: &[ExpandedGroup],
) -> HighlightPlan {
    let unique_query_tokens: BTreeSet<&str> = query_tokens.iter().map(String::as_str).collect();
    let mut plan = HighlightPlan::with_total_query_tokens(unique_query_tokens.len());
    for group in expanded_groups {
        let query_term = group.query_term.as_str();
        let mut exact_terms = Vec::new();
        let mut has_prefix_match = false;
        let mut partial = PartialMatches::default();
        for item in &group.terms {
            // Prefix and infix matches are highlighted through the query term itself, and usually
            // carry no term text.
            match item.matched.kind {
                MatchKind::Infix => {
                    partial.infix_prefix = Some(group.allow_prefix);
                    continue;
                }
                MatchKind::Prefix => {
                    has_prefix_match = true;
                    continue;
                }
                MatchKind::Exact | MatchKind::Typo1 | MatchKind::Typo2 | MatchKind::Synonym => {}
            }
            let Some(term) = &item.matched.term else {
                continue;
            };
            if let Some(span) = item.matched.matched_chars {
                partial.typo_terms.insert(term.clone(), span);
            } else {
                exact_terms.push(term.clone());
            }
        }
        let prefix = (has_prefix_match && !query_term.is_empty()).then_some(query_term);
        plan.add_group(query_term, exact_terms, prefix, partial);
    }
    plan
}

const fn effective_term_field_mask(
    kind: MatchKind,
    allowed_field_mask: u16,
    disable_typo_field_mask: u16,
) -> u16 {
    match kind {
        MatchKind::Typo1 | MatchKind::Typo2 => allowed_field_mask & !disable_typo_field_mask,
        MatchKind::Exact | MatchKind::Prefix | MatchKind::Synonym | MatchKind::Infix => {
            allowed_field_mask
        }
    }
}

fn parse_query_tokens(query: &Query) -> ParsedAdvancedQuery {
    let mut parsed = if query.advanced_syntax {
        parse_advanced_query(&query.q)
    } else {
        ParsedAdvancedQuery {
            positive_tokens: tokenize_query(&query.q)
                .into_iter()
                .map(|text| QueryTokenSpec {
                    text,
                    exact_only: false,
                    from_phrase: false,
                })
                .collect(),
            phrases: Vec::new(),
            excluded_tokens: Vec::new(),
            excluded_phrases: Vec::new(),
        }
    };
    let stop_langs = query.remove_stop_words.resolve(&query.query_languages);
    if stop_langs.any() {
        parsed.positive_tokens = apply_stop_word_removal(
            &parsed.positive_tokens,
            !parsed.phrases.is_empty(),
            stop_langs,
        );
    }
    parsed
}

fn build_optional_word_set(optional_words: &[String]) -> HashSet<String> {
    let mut set = HashSet::new();
    for raw in optional_words {
        for tok in tokenize_query(raw) {
            set.insert(tok);
        }
    }
    set
}

fn build_fallback_slices(
    token_count: usize,
    use_and: bool,
    mode: Option<RemoveWordsIfNoResults>,
) -> Vec<(usize, usize, bool)> {
    let mut slices = vec![(0, token_count, !use_and)];
    if !use_and || token_count <= 1 {
        return slices;
    }
    match mode {
        Some(RemoveWordsIfNoResults::LastWords) => {
            for end in (1..token_count).rev() {
                slices.push((0, end, false));
            }
        }
        Some(RemoveWordsIfNoResults::FirstWords) => {
            for start in 1..token_count {
                slices.push((start, token_count, false));
            }
        }
        Some(RemoveWordsIfNoResults::AllOptional) => {
            slices.push((0, token_count, true));
        }
        Some(RemoveWordsIfNoResults::None) | None => {}
    }
    slices
}

type ParsedFacetsIndex = (
    FacetStore,
    HashMap<String, FieldId>,
    HashMap<String, HashMap<String, i64>>,
);

fn parse_facets_and_labels(
    bytes: &[u8],
    facets_range: Option<ByteRange>,
    metadata: &IndexMetadata,
) -> Result<ParsedFacetsIndex> {
    let facet_store = match facets_range {
        Some(range) => FacetStore::parse(range.slice(bytes)?)?,
        None => FacetStore::default(),
    };
    let mut facet_name_to_id = HashMap::with_capacity(metadata.facet_fields.len());
    for ff in &metadata.facet_fields {
        if facet_name_to_id.insert(ff.name.clone(), ff.id).is_some() {
            return Err(SiltError::InvalidFormat(format!(
                "duplicate facet field `{}`",
                ff.name
            )));
        }
    }
    let facet_label_to_id = build_facet_label_index(&metadata.facet_dictionaries)?;
    Ok((facet_store, facet_name_to_id, facet_label_to_id))
}

fn build_facet_label_index(
    facet_dictionaries: &BTreeMap<String, Vec<String>>,
) -> Result<HashMap<String, HashMap<String, i64>>> {
    let mut facet_label_to_id = HashMap::with_capacity(facet_dictionaries.len());
    for (field_name, dict) in facet_dictionaries {
        let mut label_map = HashMap::with_capacity(dict.len());
        for (idx, label) in dict.iter().enumerate() {
            let id_i64 = i64::try_from(idx).map_err(|_| {
                SiltError::InvalidFormat("facet dictionary size exceeds i64".to_owned())
            })?;
            label_map.insert(label.clone(), id_i64);
        }
        facet_label_to_id.insert(field_name.clone(), label_map);
    }
    Ok(facet_label_to_id)
}

/// Compares two documents whose sort keys are stored as rows of `resolved_sorts.len()` keys.
fn compare_sort_rows(
    keys: &[SortKey],
    row_a: usize,
    row_b: usize,
    resolved_sorts: &[ResolvedSort],
) -> std::cmp::Ordering {
    let width = resolved_sorts.len();
    let row = |idx: usize| {
        let start = idx.saturating_mul(width);
        keys.get(start..start.saturating_add(width)).unwrap_or(&[])
    };
    for ((a, b), spec) in row(row_a).iter().zip(row(row_b)).zip(resolved_sorts) {
        let order = match *spec {
            ResolvedSort::Score(o)
            | ResolvedSort::FastField(_, o)
            | ResolvedSort::GeoDistance(o) => o,
        };
        let ord = a.cmp_with_order(*b, order);
        if ord != std::cmp::Ordering::Equal {
            return ord;
        }
    }
    std::cmp::Ordering::Equal
}

/// Maps an `i64` to a `u64` with the same order.
const fn i64_order_key(value: i64) -> u64 {
    value.cast_unsigned() ^ (1 << 63)
}

/// Maps an `f64` to a `u64` whose order equals [`f64::total_cmp`].
const fn f64_order_key(value: f64) -> u64 {
    let bits = value.to_bits();
    if bits >> 63 == 1 {
        !bits
    } else {
        bits | (1 << 63)
    }
}

/// Documents chosen by the sort clauses that can be evaluated before scoring.
#[derive(Debug, Default)]
struct SortSelection {
    /// The first documents in sort order, with ties broken by document id.
    chosen: Vec<DocId>,
    /// Documents left out although they sort equal to the last chosen one. Later clauses and scores
    /// may still prefer them. Only collected on request.
    tied: Vec<DocId>,
}

/// Selects the `top_k` documents with the smallest `(key, doc_id)`.
///
/// Candidates are buffered up to twice `top_k` and then cut back to the best `top_k`, which also
/// yields a bound that rejects most of the remaining documents with one comparison.
fn select_top_k(
    matched: &RoaringBitmap,
    top_k: usize,
    collect_ties: bool,
    key: impl Fn(u32) -> Result<u64>,
) -> Result<SortSelection> {
    let trim_len = top_k.saturating_mul(2).max(MIN_TOP_K_BUFFER);
    let total = usize::try_from(matched.len()).unwrap_or(usize::MAX);
    let mut kept: Vec<(u64, u32)> = Vec::with_capacity(trim_len.min(total));
    let mut worst: Option<(u64, u32)> = None;
    let mut best_rejected = u64::MAX;
    for raw_id in matched {
        let entry = (key(raw_id)?, raw_id);
        if worst.is_some_and(|bound| entry >= bound) {
            best_rejected = best_rejected.min(entry.0);
            continue;
        }
        kept.push(entry);
        if kept.len() >= trim_len {
            let (_, bound, _) = kept.select_nth_unstable(top_k);
            best_rejected = best_rejected.min(bound.0);
            worst = Some(*bound);
            kept.truncate(top_k);
        }
    }
    kept.sort_unstable();
    if let Some(&(rejected, _)) = kept.get(top_k) {
        best_rejected = best_rejected.min(rejected);
    }
    kept.truncate(top_k);

    let mut tied = Vec::new();
    if let Some(&(last_key, last_id)) = kept.last()
        && collect_ties
        && best_rejected == last_key
    {
        for raw_id in matched.range((Bound::Excluded(last_id), Bound::Unbounded)) {
            if key(raw_id)? == last_key {
                tied.push(DocId(raw_id));
            }
        }
    }
    Ok(SortSelection {
        chosen: kept.into_iter().map(|(_, raw_id)| DocId(raw_id)).collect(),
        tied,
    })
}

/// Sets the bit of every document in `doc_ids`.
fn set_bits(bits: &mut [u8], doc_ids: &[u32]) -> Result<()> {
    for &doc_id in doc_ids {
        let byte = usize::try_from(doc_id >> 3).unwrap_or(usize::MAX);
        let slot = bits.get_mut(byte).ok_or_else(|| {
            SiltError::InvalidFormat(format!("posting doc_id {doc_id} out of bounds"))
        })?;
        *slot |= 1_u8 << (doc_id & 7);
    }
    Ok(())
}

/// Merges gathered `doc_ids` into `target` at once and clears them. A broad prefix expands to
/// thousands of terms with a few documents each, and one bitmap union per term dominates there.
fn merge_doc_ids(target: &mut RoaringBitmap, doc_ids: &mut Vec<u32>) -> Result<()> {
    doc_ids.sort_unstable();
    doc_ids.dedup();
    *target |= RoaringBitmap::from_sorted_iter(doc_ids.drain(..))
        .map_err(|_| SiltError::InvalidFormat("unsorted merged doc_ids".to_owned()))?;
    Ok(())
}

fn compute_retrieval_top_k(query: &Query, total_hits: u64, needs_rerank: bool) -> usize {
    let total_usize = usize::try_from(total_hits).unwrap_or(usize::MAX);
    if needs_rerank {
        if query.candidate_limit > 0 {
            query.candidate_limit.min(total_usize)
        } else {
            total_usize
        }
    } else {
        let target_end = query.offset.saturating_add(query.limit);
        let cap = if query.candidate_limit > 0 {
            query.candidate_limit.min(target_end)
        } else {
            target_end
        };
        cap.min(total_usize)
    }
}

fn all_docs_bitmap(doc_count: u32) -> RoaringBitmap {
    let mut all = RoaringBitmap::new();
    all.insert_range(0..doc_count);
    all
}

fn compute_affinity_boost(doc_id: DocId, resolved: &[(Option<&RoaringBitmap>, f64)]) -> f64 {
    let target = doc_id.as_u32();
    let mut sum = 0.0_f64;
    for &(bm_opt, weight) in resolved {
        if bm_opt.is_some_and(|bm| bm.contains(target)) {
            sum += weight;
        }
    }
    sum
}

fn compute_optional_filter_boost_and_count(
    doc_id: DocId,
    groups: &[ResolvedOptionalGroup<'_>],
    sum_or_filters_scores: bool,
) -> (f64, u32) {
    let target = doc_id.as_u32();
    let mut total = 0.0_f64;
    let mut matched_groups = 0_u32;
    for group in groups {
        if sum_or_filters_scores {
            let mut group_matched = false;
            for &(bm_opt, score, negate) in group {
                let matched = bm_opt.is_some_and(|bm| bm.contains(target)) != negate;
                if matched {
                    total += score;
                    group_matched = true;
                }
            }
            if group_matched {
                matched_groups = matched_groups.saturating_add(1);
            }
        } else {
            let mut best: Option<f64> = None;
            for &(bm_opt, score, negate) in group {
                let matched = bm_opt.is_some_and(|bm| bm.contains(target)) != negate;
                if matched {
                    best = Some(best.map_or(score, |cur| cur.max(score)));
                }
            }
            if let Some(group_score) = best {
                total += group_score;
                matched_groups = matched_groups.saturating_add(1);
            }
        }
    }
    (total, matched_groups)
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
    let facet_names: BTreeSet<&str> = metadata
        .facet_fields
        .iter()
        .map(|f| f.name.as_str())
        .collect();
    let mut seen_hier_names = BTreeSet::new();
    for hf in &metadata.hierarchical_facets {
        if hf.name.trim().is_empty() {
            return Err(SiltError::InvalidFormat(
                "hierarchical_facets entry has empty name".to_owned(),
            ));
        }
        if !seen_hier_names.insert(hf.name.as_str()) {
            return Err(SiltError::InvalidFormat(format!(
                "duplicate hierarchical_facets entry `{}`",
                hf.name
            )));
        }
        if hf.separator.is_empty() {
            return Err(SiltError::InvalidFormat(format!(
                "hierarchical facet `{}` has empty separator",
                hf.name
            )));
        }
        if hf.attributes.is_empty() || hf.attributes.len() > 16 {
            return Err(SiltError::InvalidFormat(format!(
                "hierarchical facet `{}` must declare 1..=16 attributes (got {})",
                hf.name,
                hf.attributes.len()
            )));
        }
        let mut seen_attrs = BTreeSet::new();
        for attr in &hf.attributes {
            if !seen_attrs.insert(attr.as_str()) {
                return Err(SiltError::InvalidFormat(format!(
                    "hierarchical facet `{}` has duplicate attribute `{attr}`",
                    hf.name
                )));
            }
            if !facet_names.contains(attr.as_str()) {
                return Err(SiltError::InvalidFormat(format!(
                    "hierarchical facet `{}` references unknown facet field `{attr}`",
                    hf.name
                )));
            }
        }
    }
    for rule in &metadata.rules {
        rule.validate()?;
    }
    Ok(())
}

fn validate_fast_fields(
    header: &FileHeader,
    metadata: &IndexMetadata,
    fast_fields_range: ByteRange,
) -> Result<(
    ByteRange,
    HashMap<String, RuntimeFastColumn>,
    Vec<RuntimeTextField>,
)> {
    let section_len = fast_fields_range
        .end
        .saturating_sub(fast_fields_range.start);
    let mut columns: HashMap<String, RuntimeFastColumn> =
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
        if columns
            .insert(
                col.name.clone(),
                RuntimeFastColumn {
                    kind: col.kind,
                    range: abs,
                },
            )
            .is_some()
        {
            return Err(SiltError::InvalidFormat(format!(
                "duplicate fast field column `{}`",
                col.name
            )));
        }
    }

    let ext_col = columns.get(EXTERNAL_ID_COLUMN).copied().ok_or_else(|| {
        SiltError::InvalidFormat(format!(
            "missing required fast field `{EXTERNAL_ID_COLUMN}`"
        ))
    })?;
    if ext_col.kind != FastFieldKind::I64 {
        return Err(SiltError::InvalidFormat(format!(
            "fast field `{EXTERNAL_ID_COLUMN}` must be I64"
        )));
    }

    let mut text_fields = Vec::with_capacity(metadata.text_fields.len());
    for tf in &metadata.text_fields {
        let dl_col = field_length_column_name(tf.id);
        let col = columns.get(dl_col.as_str()).copied().ok_or_else(|| {
            SiltError::InvalidFormat(format!("missing field-length fast field `{dl_col}`"))
        })?;
        if col.kind != FastFieldKind::U32 {
            return Err(SiltError::InvalidFormat(format!(
                "field-length fast field `{dl_col}` must be U32"
            )));
        }
        text_fields.push(RuntimeTextField {
            id: tf.id,
            weight: tf.weight,
            avg_length: tf.avg_length,
            dl_range: col.range,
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

    Ok((ext_col.range, columns, text_fields))
}

fn detect_geo_columns(
    columns: &HashMap<String, RuntimeFastColumn>,
) -> (Option<RuntimeFastColumn>, Option<RuntimeFastColumn>) {
    match (
        columns.get(GEO_LAT_COLUMN).copied(),
        columns.get(GEO_LNG_COLUMN).copied(),
    ) {
        (Some(lat), Some(lng))
            if lat.kind == FastFieldKind::F64 && lng.kind == FastFieldKind::F64 =>
        {
            (Some(lat), Some(lng))
        }
        _ => (None, None),
    }
}

/// Removes every document of `excluded` from `docs`.
fn subtract_docs(docs: &mut RoaringBitmap, excluded: &RoaringBitmap) {
    #[expect(
        clippy::arithmetic_side_effects,
        reason = "RoaringBitmap SubAssign performs set difference (andnot) without integer overflow"
    )]
    {
        *docs -= excluded;
    }
}

/// Clears bit `i` of `bits` unless `accepts` holds for element `i` of `column`.
fn retain_bits<const N: usize>(column: &[u8], bits: &mut [u8], accepts: impl Fn([u8; N]) -> bool) {
    let (values, _) = column.as_chunks::<N>();
    let mut groups = values.chunks(8);
    for byte in bits {
        let mut mask = 0_u8;
        for (idx, &raw) in groups.next().unwrap_or(&[]).iter().enumerate() {
            mask |= u8::from(accepts(raw)) << idx;
        }
        *byte &= mask;
    }
}

/// Calls `visit` with element `i` of `column` for every `i` in `docs`.
fn visit_elements<const N: usize>(
    column: &[u8],
    docs: &RoaringBitmap,
    mut visit: impl FnMut([u8; N]),
) -> Result<()> {
    let (values, _) = column.as_chunks::<N>();
    for raw_id in docs {
        let value = usize::try_from(raw_id)
            .ok()
            .and_then(|idx| values.get(idx))
            .ok_or_else(|| SiltError::InvalidFormat(format!("doc_id {raw_id} out of bounds")))?;
        visit(*value);
    }
    Ok(())
}

const fn i64_to_f64(value: i64) -> f64 {
    #[expect(
        clippy::cast_precision_loss,
        reason = "Fast Field values are compared and aggregated as f64"
    )]
    let v = value as f64;
    v
}

fn compute_applied_relevancy_strictness(query: &Query, has_text_tokens: bool) -> Option<u32> {
    let strictness = query.relevancy_strictness?;
    if !query.has_virtual_replica_sort() {
        return None;
    }
    if has_text_tokens {
        Some(strictness)
    } else {
        Some(0)
    }
}

fn filter_wand_hits_by_strictness(
    scored: Vec<WandHit>,
    strictness: u32,
) -> Result<(RoaringBitmap, Vec<WandHit>)> {
    if scored.is_empty() {
        return Ok((RoaringBitmap::new(), Vec::new()));
    }
    let max_score = scored.iter().map(|h| h.score).fold(0.0_f64, f64::max);
    let threshold = relevancy_score_threshold(max_score, strictness);
    let mut kept_hits = Vec::with_capacity(scored.len());
    let mut kept_ids = Vec::with_capacity(scored.len());
    for hit in scored {
        if hit.score >= threshold {
            kept_ids.push(hit.doc_id.as_u32());
            kept_hits.push(hit);
        }
    }
    kept_ids.sort_unstable();
    let bm = RoaringBitmap::from_sorted_iter(kept_ids)
        .map_err(|_| SiltError::InvalidFormat("failed to build strictness bitmap".to_owned()))?;
    Ok((bm, kept_hits))
}

/// Returns whether anything besides text relevance contributes to the score of a document.
fn modifies_scores(query: &Query, rules: &EvaluatedRules) -> bool {
    !query.boost.is_empty()
        || !query.affinity.is_empty()
        || !query.optional_filters.is_empty()
        || rules.has_score_modifiers()
}

/// Returns whether text scores choose the candidates. Further clauses only decide between equal ones.
const fn orders_by_score_first(resolved_sorts: &[ResolvedSort]) -> bool {
    matches!(resolved_sorts, [] | [ResolvedSort::Score(_), ..])
}

fn query_needs_rerank(
    query: &Query,
    rules: &EvaluatedRules,
    resolved_sorts: &[ResolvedSort],
) -> bool {
    modifies_scores(query, rules) || query.diversity.is_some() || !resolved_sorts.is_empty()
}

fn empty_rating_facet_map(specs: &[RatingFacetSpec]) -> BTreeMap<String, Vec<FacetBucket>> {
    let mut out = BTreeMap::new();
    for spec in specs {
        out.insert(spec.field.clone(), Vec::new());
    }
    out
}

/// Facet value with matching documents, not yet known to be among those returned.
struct CountedFacetValue<'a> {
    value: i64,
    label: Option<&'a String>,
    count: u64,
}

/// Returns the first `limit` of `counted` in the requested order.
///
/// Facets such as brands or tags have far more values than a response holds, so only the values that
/// are returned are sorted by count or copied.
fn top_facet_buckets(
    mut counted: Vec<CountedFacetValue<'_>>,
    sort_by: FacetSortOrder,
    limit: usize,
) -> Vec<FacetBucket> {
    match sort_by {
        FacetSortOrder::Count => {
            let order = |a: &CountedFacetValue<'_>, b: &CountedFacetValue<'_>| {
                b.count.cmp(&a.count).then_with(|| a.value.cmp(&b.value))
            };
            if limit < counted.len() {
                counted.select_nth_unstable_by(limit, order);
                counted.truncate(limit);
            }
            counted.sort_unstable_by(order);
        }
        FacetSortOrder::Alpha => {
            counted.sort_by_cached_key(|item| {
                let name = item.label.map_or_else(
                    || Cow::Owned(item.value.to_string()),
                    |label| Cow::Borrowed(label.as_str()),
                );
                (name, item.value)
            });
            counted.truncate(limit);
        }
    }
    counted
        .into_iter()
        .map(|item| FacetBucket {
            value: item.value,
            label: item.label.cloned(),
            count: item.count,
        })
        .collect()
}

/// Counts one more document of a group, or returns `false` if the group already has `max` of them.
const fn admit_to_group(count: &mut usize, max: usize) -> bool {
    if *count >= max {
        return false;
    }
    *count = count.saturating_add(1);
    true
}

fn canonical_f64_bits(v: f64) -> u64 {
    if v == 0.0 {
        0.0_f64.to_bits()
    } else {
        v.to_bits()
    }
}

fn u64_to_f64(value: u64) -> f64 {
    u32::try_from(value).map_or_else(
        |_| {
            #[expect(
                clippy::cast_precision_loss,
                reason = "matched document counts above u32::MAX do not occur in Silt (DocId is u32)"
            )]
            let v = value as f64;
            v
        },
        f64::from,
    )
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn order_keys_sort_like_the_values_they_encode() {
        let ints = [i64::MIN, -2, -1, 0, 1, 2, i64::MAX];
        assert!(ints.is_sorted_by_key(|&value| i64_order_key(value)));

        let mut floats = vec![
            f64::NAN,
            f64::INFINITY,
            1.5,
            f64::MIN_POSITIVE,
            0.0,
            -0.0,
            -1.5,
            f64::NEG_INFINITY,
            -f64::NAN,
        ];
        floats.sort_by(f64::total_cmp);
        assert!(floats.is_sorted_by_key(|&value| f64_order_key(value)));
    }

    #[test]
    fn select_top_k_equals_a_full_sort() {
        let matched: RoaringBitmap = (0..10_000_u32).filter(|id| id % 3 != 0).collect();
        // Few distinct keys, so most comparisons fall through to the document id.
        let key = |raw_id: u32| Ok(u64::from(raw_id.wrapping_mul(2_654_435_761) >> 26));
        let mut expected: Vec<(u64, u32)> = matched
            .iter()
            .map(|raw_id| (key(raw_id).unwrap(), raw_id))
            .collect();
        expected.sort_unstable();
        for top_k in [1, 10, 511, 512, 513, 3_000, 6_665, 6_666, 6_667, 20_000] {
            let got = select_top_k(&matched, top_k, true, key).unwrap();
            let (first, rest) = expected.split_at(top_k.min(expected.len()));
            let doc_ids = |rows: &[(u64, u32)]| -> Vec<DocId> {
                rows.iter().map(|&(_, raw_id)| DocId(raw_id)).collect()
            };
            assert_eq!(got.chosen, doc_ids(first), "top_k={top_k}");
            let last_key = first.last().unwrap().0;
            let ties = rest.partition_point(|&(key, _)| key == last_key);
            assert_eq!(got.tied, doc_ids(&rest[..ties]), "top_k={top_k}");
            let without_ties = select_top_k(&matched, top_k, false, key).unwrap();
            assert_eq!(without_ties.chosen, got.chosen, "top_k={top_k}");
            assert!(without_ties.tied.is_empty(), "top_k={top_k}");
        }
    }
}
