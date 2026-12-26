#![forbid(unsafe_code)]
//! Read-only `.silt` v1 index reader and 6-stage search pipeline.
//!
//! Combines FST typo/prefix/synonym expansion, Roaring Bitmap filters and `and_cardinality`
//! facets, numeric Fast Field range filters, Block-Max WAND Top-K retrieval, and full
//! merchandising (business boosts, affinity, rules, diversity, pinning, and explain).

mod candidates;
mod memory;
mod once;
mod spacing;
mod synonyms;

use std::borrow::Cow;
use std::cell::Cell;
use std::collections::hash_map::Entry;
use std::collections::{BTreeMap, BTreeSet, HashMap, HashSet};
use std::ops::Bound;
use std::panic::{AssertUnwindSafe, catch_unwind};
#[cfg(all(feature = "mmap", not(target_family = "wasm")))]
use std::path::Path;
use std::sync::{Arc, OnceLock};

use fst::Map;
use roaring::RoaringBitmap;
use serde::{Deserialize, Serialize};

use crate::automaton::{
    TokenExpandOptions, VocabMatch, expand_vocabulary, terms_ending_with_kanji, word_start_ids,
};
use crate::budget::{MemoryBudget, MemoryReservation};
use crate::crypto::{SiltKey, decrypt_silt_bytes, is_encrypted_silt};
use crate::defaults::{IndexDefaults, SearchDefaults};
use crate::error::{Result, SiltError};
use crate::facets::{FacetEntry, FacetStore};
use crate::filter::{
    ColumnTest, FilterExpr, FilterValue, OptionalFilterGroup, ValueTest, doc_id_bitmap,
    filter_docs, subtract_docs, visit_docs, visit_elements,
};
use crate::format::{
    EXTERNAL_ID_COLUMN, FacetFieldMeta, FastFieldKind, FileFooter, FileHeader,
    HierarchicalFacetMeta, IndexMetadata, RenderingContent, SectionKind, TERM_ENTRY_SIZE,
    TOC_ENTRY_SIZE, TermTableEntry, TextFieldMeta, TocEntry, compute_schema_hash, crc32c,
    field_length_column_name, read_f32_le, read_i64_le, read_u32_le, read_u64_le,
};
use crate::geo::{
    AroundPrecision, AroundRadius, BoundedPolygon, GEO_LAT_COLUMN, GEO_LNG_COLUMN, GeoBoundingBox,
    GeoBounds, GeoOrigin, GeoPoint, NearestDistances, RadiusFilter,
};
use crate::highlight::{
    DEFAULT_HIGHLIGHT_POST_TAG, DEFAULT_HIGHLIGHT_PRE_TAG, DEFAULT_SNIPPET_ELLIPSIS_TEXT,
    HighlightNode, HighlightPlan, JoinedMatch, PartialMatches, SnippetNode, SplitMatch,
    parse_snippet_attribute_spec,
};
use crate::infix::{
    InfixScripts, KanaInfixDictionary, TermReader, is_kana_infix_token, is_kanji_infix_token,
};
use crate::language::expand_plural_and_variant_forms;
use crate::merchandising::{
    BoostNorm, EvaluatedRules, RuleTriggers, apply_organic_diversity, evaluate_rules_with_triggers,
    parse_affinity_entries,
};
#[cfg(all(feature = "mmap", not(target_family = "wasm")))]
use crate::mmap::MappedFile;
use crate::positions::{filter_bitmap_by_phrase, validate_positions_section};
use crate::postings::{BLOCK_HEADER_SIZE, BlockHeader, decode_block_doc_ids_masked};
use crate::query::{
    FacetBucket, FacetSortOrder, FacetStats, FilterPredicate, GEO_ATTRIBUTE, MatchKind,
    ParsedQuery, Query, QueryType, RatingFacetSpec, RemoveWordsIfNoResults, ScoreExplain,
    SearchHit, SearchPolicy, SearchResponse, SortOrder, TermExplain, TypoToleranceMode,
    attach_geo_ranking_info, build_ranking_info, generate_query_id, relevancy_score_threshold,
};
use crate::stored::{StoredDocsReader, any_stored_text, parse_stored_fields};
use crate::text::{
    DEFAULT_MIN_WORD_SIZE_1_TYPO, DEFAULT_MIN_WORD_SIZE_2_TYPOS, ParsedAdvancedQuery,
    QueryTokenSpec, is_single_kanji, max_typo_distance_with_thresholds, normalize_into,
    normalize_text, text_contains_exact_phrase, tokenize_query,
};
use crate::types::{ByteOffset, DocId, FieldId, Number, TermId, i64_to_f64, to_index, u64_to_f64};
use crate::wand::{
    BitmapFilter, FirstByScore, GroupCursor, PostingScorer, Rarity, TermCursor, WandStats,
    docs_with_fewest_typos, score_bitmap_docs, visit_first_by_score, visit_scored_docs,
};
use crate::{FOOTER_SIZE, HEADER_SIZE};
use candidates::{
    Candidate, CandidateOrder, ColumnValues, DistinctGroups, FirstCandidates, FirstPerGroup,
    SortValue, ValueNumbers,
};
use memory::relevancy_bytes;
use once::TryOnceLock;
use spacing::{JoinedToken, SplitWord};
use synonyms::SynonymRun;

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

/// Locations of all documents.
#[derive(Clone, Copy)]
struct GeoPoints<'a> {
    lat: &'a [[u8; 8]],
    lng: &'a [[u8; 8]],
}

impl GeoPoints<'_> {
    /// Returns the location of `doc_id`, or `None` if it has none.
    fn get(self, doc_id: DocId) -> Result<Option<GeoPoint>> {
        let point = self.unchecked(doc_id)?;
        Ok(point.is_valid().then_some(point))
    }

    /// Returns the stored coordinates of `doc_id`, which are invalid if it has no location.
    #[inline]
    fn unchecked(self, doc_id: DocId) -> Result<GeoPoint> {
        let idx = doc_id.as_usize();
        let (Some(&lat), Some(&lng)) = (self.lat.get(idx), self.lng.get(idx)) else {
            return Err(SiltError::InvalidFormat(format!(
                "doc_id {} out of bounds",
                doc_id.as_u32()
            )));
        };
        Ok(GeoPoint::new(
            f64::from_le_bytes(lat),
            f64::from_le_bytes(lng),
        ))
    }
}

/// Distances of documents from the center of a query.
struct Distances<'a> {
    points: Option<GeoPoints<'a>>,
    origin: Option<GeoOrigin>,
    precision: Option<&'a AroundPrecision>,
    default_precision: AroundPrecision,
}

impl Distances<'_> {
    /// Returns the distance of `doc_id` rounded to the precision of the query, or `None` when the query
    /// has no center or the document has no location.
    fn rounded(&self, doc_id: DocId) -> Result<Option<u64>> {
        let (Some(points), Some(origin)) = (self.points, self.origin) else {
            return Ok(None);
        };
        let precision = self.precision.unwrap_or(&self.default_precision);
        let distance = |point| precision.quantize(origin.distance_u64(point)).0;
        Ok(points.get(doc_id)?.map(distance))
    }
}

/// Prepared geographic filter evaluated against `__geo_lat` / `__geo_lng` columns.
enum PreparedGeoFilter {
    Shapes {
        boxes: Vec<GeoBoundingBox>,
        polygons: Vec<BoundedPolygon>,
    },
    Radius(RadiusFilter),
    /// The radius grows beyond the minimum until it holds `target_k` documents.
    MinimumRadius {
        center: GeoPoint,
        min_radius_meters: u64,
        target_k: usize,
        /// How far it has grown for the documents that it was last applied to. This starts with the
        /// minimum.
        grown: Cell<RadiusFilter>,
    },
}

impl PreparedGeoFilter {
    #[inline]
    fn contains(&self, point: GeoPoint) -> bool {
        match self {
            Self::Shapes { boxes, polygons } => {
                (boxes.is_empty() || boxes.iter().any(|area| area.contains(point)))
                    && (polygons.is_empty() || polygons.iter().any(|area| area.contains(point)))
            }
            Self::Radius(circle) => circle.contains(point),
            Self::MinimumRadius { grown, .. } => grown.get().contains(point),
        }
    }

    /// Returns coordinates that cover every point inside, unless that depends on the documents.
    fn bounds(&self) -> Option<GeoBounds> {
        match self {
            Self::Shapes { boxes, polygons } => {
                let boxes = boxes.iter().map(|area| area.bounds());
                let polygons = polygons.iter().map(BoundedPolygon::bounds);
                match (
                    boxes.reduce(GeoBounds::cover),
                    polygons.reduce(GeoBounds::cover),
                ) {
                    (Some(boxes), Some(polygons)) => Some(boxes.intersect(polygons)),
                    (boxes, polygons) => boxes.or(polygons),
                }
            }
            Self::Radius(circle) => Some(circle.bounds()),
            Self::MinimumRadius { .. } => None,
        }
    }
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
    column_tests: Vec<(RuntimeFastColumn, ColumnTest)>,
    filter_expr: Option<FilterExpr>,
    geo_filter: Option<PreparedGeoFilter>,
}

type ResolvedOptionalGroup<'a> = Vec<(Option<&'a RoaringBitmap>, f64, bool)>;

/// Everything besides the text that adds to the score of a document.
struct ScoreModifiers<'a> {
    boosts: Vec<ResolvedBoost>,
    affinities: Vec<(Option<&'a RoaringBitmap>, f64)>,
    optional_groups: Vec<ResolvedOptionalGroup<'a>>,
    sum_or_filters_scores: bool,
    rules: &'a EvaluatedRules,
}

/// What the score of a document is made of.
struct ScoreParts {
    text: f64,
    business: f64,
    affinity: f64,
    optional_filter: f64,
    optional_filter_matches: u32,
    rule_boost: f64,
    rule_penalty: f64,
}

impl ScoreParts {
    fn total(&self) -> Result<f64> {
        crate::query::checked_score(
            self.text + self.business + self.affinity + self.optional_filter + self.rule_boost
                - self.rule_penalty,
        )
    }
}

/// What decides which documents a query returns and in which order.
struct SearchPlan<'a> {
    query: &'a Query,
    text: &'a ResolvedTextPlan,
    filters: &'a PreparedFilters,
    excluded: &'a RoaringBitmap,
    sorts: &'a [ResolvedSort],
    /// How the sort clauses order candidates.
    order: &'a CandidateOrder<'a>,
    /// How far documents are away, if a sort clause depends on it.
    distances: Option<Distances<'a>>,
    modifiers: &'a ScoreModifiers<'a>,
    /// Whether anything besides the text adds to scores.
    modifies_scores: bool,
    relevancy_strictness: u32,
    /// What the search has reserved already, before it knows how many documents match.
    reserved_bytes: usize,
}

/// How many documents matched, and what was counted over all of them.
struct MatchSummary {
    total_hits: u64,
    facets: BTreeMap<String, Vec<FacetBucket>>,
    facets_stats: BTreeMap<String, FacetStats>,
    rating_facets: BTreeMap<String, Vec<FacetBucket>>,
}

impl MatchSummary {
    fn empty(query: &Query) -> Self {
        Self {
            total_hits: 0,
            facets: (query.facets.iter())
                .map(|field| (field.clone(), Vec::new()))
                .collect(),
            facets_stats: BTreeMap::new(),
            rating_facets: empty_rating_facet_map(&query.rating_facets),
        }
    }
}

/// How a term matches a query token.
#[derive(Debug, Clone)]
enum TermSource {
    /// The token matches the term itself.
    Token,
    /// The token matches it together with its neighbors, see [`JoinedToken`].
    Joined,
    /// Documents have the token, or a synonym of it, as several words. This is not a term of the index.
    Split(Box<SplitWord>),
}

#[derive(Debug, Clone)]
struct ExpandedTermItem {
    matched: VocabMatch,
    entry: TermTableEntry,
    field_mask: u16,
    source: TermSource,
}

impl ExpandedTermItem {
    /// Returns the posting list, which only words that documents have split bring along.
    fn posting_bytes<'a>(&'a self, postings_section: &'a [u8]) -> Result<&'a [u8]> {
        if let TermSource::Split(word) = &self.source {
            return Ok(&word.postings);
        }
        let range = ByteRange::from_offset_len(
            self.entry.posting_offset,
            u64::from(self.entry.posting_len),
            postings_section.len(),
        )?;
        range.slice(postings_section)
    }
}

/// What a token matches together with its neighbors in the query.
#[derive(Debug, Clone, Default, PartialEq, Eq, Hash)]
struct Neighbors {
    /// The token joined with its neighbors.
    joined: Vec<JoinedToken>,
    /// Synonyms of several words that the token is one of.
    synonyms: Vec<String>,
}

/// Vocabulary terms matched by one query token.
#[derive(Debug, Clone)]
struct ExpandedGroup {
    query_term: String,
    /// 引用された語は、前方一致の設定にかかわらず完全一致だけを強調する。
    exact_only: bool,
    /// Whether the token also matches the start of longer terms ([`TextRequest::expand_options`]).
    allow_prefix: bool,
    /// The token joined with its neighbors.
    joined: Vec<JoinedToken>,
    terms: Vec<ExpandedTermItem>,
}

/// Number of documents that a term counts as being in at least, by how it matched the token.
///
/// A term that only resembles the token never counts as rarer than a closer match. Otherwise
/// `saori-machi` would outrank every document about `machi`, and `koharu` those about `ohara` while
/// `ohar` is typed.
#[derive(Debug, Default)]
struct MinFrequencies {
    spacing: u32,
    prefix: u32,
    infix: u32,
    typo1: u32,
    typo2: u32,
}

impl MinFrequencies {
    fn new(terms: &[ExpandedTermItem]) -> Self {
        let (mut exact, mut spacing, mut prefix, mut infix, mut typo1) = (0, 0, 0, 0, 0);
        for item in terms {
            let highest = match item.matched.kind {
                MatchKind::Exact => &mut exact,
                MatchKind::Spacing => &mut spacing,
                MatchKind::Prefix => &mut prefix,
                MatchKind::Infix => &mut infix,
                MatchKind::Typo1 => &mut typo1,
                MatchKind::Typo2 | MatchKind::Synonym => continue,
            };
            *highest = item.entry.df.max(*highest);
        }
        let up_to_spacing = spacing.max(exact);
        let up_to_prefix = prefix.max(up_to_spacing);
        let up_to_infix = infix.max(up_to_prefix);
        Self {
            spacing: exact,
            prefix: up_to_spacing,
            infix: up_to_prefix,
            typo1: up_to_infix,
            typo2: typo1.max(up_to_infix),
        }
    }

    /// Synonyms mean the same as the token, so they keep their own rarity.
    const fn of(&self, kind: MatchKind) -> u32 {
        match kind {
            MatchKind::Exact | MatchKind::Synonym => 0,
            MatchKind::Spacing => self.spacing,
            MatchKind::Prefix => self.prefix,
            MatchKind::Infix => self.infix,
            MatchKind::Typo1 => self.typo1,
            MatchKind::Typo2 => self.typo2,
        }
    }
}

/// The text part of a query with everything that all attempts to match it share.
struct TextRequest<'q> {
    query: &'q Query,
    parsed: &'q ParsedAdvancedQuery,
    /// Most documents whose stored text may be read to find phrases.
    max_phrase_docs: u64,
    optional_words: HashSet<String>,
    /// Text fields that phrases and excluded words are looked for in.
    allowed_field_mask: u16,
    /// The allowed text fields that count towards the score.
    scoring_field_mask: u16,
    /// Text fields that only match without typos.
    disable_typo_field_mask: u16,
    uses_field_mask: bool,
    /// Neighboring words that are one word in the index ([`Index::known_joined_words`]).
    known_joined_words: HashSet<String>,
    /// Neighboring words that have synonyms as a whole.
    synonym_runs: Vec<SynonymRun>,
    /// Scripts in which the index matches inside compounds.
    infix_scripts: InfixScripts,
}

impl TextRequest<'_> {
    /// Returns a plan for `active` tokens that matches no term yet.
    fn plan(&self, active: &[QueryTokenSpec]) -> ResolvedTextPlan {
        ResolvedTextPlan {
            active_tokens: active.iter().map(|token| token.text.clone()).collect(),
            expanded_groups: Vec::new(),
            total_expanded_terms: 0,
            precomputed_eligible: None,
            uses_field_mask: self.uses_field_mask,
        }
    }

    /// Returns what the token at `position` of `attempt` matches together with its neighbors.
    fn neighbors(&self, attempt: Attempt<'_>, position: usize) -> Neighbors {
        Neighbors {
            joined: self.joined_tokens(attempt, position),
            synonyms: self.run_synonyms(attempt, position),
        }
    }

    /// Returns whether a document has to match `token` in `attempt`.
    fn requires(&self, attempt: Attempt<'_>, token: &QueryTokenSpec) -> bool {
        !attempt.any_token
            && (token.from_phrase || !self.optional_words.contains(token.text.as_str()))
    }

    /// Returns whether `token` matches anywhere in a longer run of its script, wherever it stands in
    /// the query. Runs of kana and kanji have no word boundaries, so a user cannot tell a word at the
    /// start of a run from a whole one.
    fn matches_inside_runs(&self, token: &QueryTokenSpec) -> bool {
        if token.exact_only {
            return false;
        }
        // One or two kanji match through the 2-grams of a run whatever `query_type` says, and so do more.
        let kanji = is_single_kanji(&token.text)
            || (self.infix_scripts.kanji && is_kanji_infix_token(&token.text));
        let kana = self.infix_scripts.kana && self.query.query_type != QueryType::PrefixNone;
        kanji || (kana && is_kana_infix_token(&token.text))
    }

    /// Returns what the `token` at `position` of `attempt` may match besides itself.
    fn expand_options(
        &self,
        attempt: Attempt<'_>,
        position: usize,
        token: &QueryTokenSpec,
    ) -> TokenExpandOptions {
        if token.exact_only {
            return NO_EXPANSION;
        }
        let query = self.query;
        let allow_prefix = match query.query_type {
            QueryType::PrefixLast => position.saturating_add(1) == attempt.tokens.len(),
            QueryType::PrefixAll => true,
            QueryType::PrefixNone => false,
        } || self.matches_inside_runs(token);
        let max_typo_dist = match query.typo_tolerance {
            TypoToleranceMode::False => 0,
            TypoToleranceMode::True | TypoToleranceMode::Min | TypoToleranceMode::Strict => {
                max_typo_distance_with_thresholds(
                    token.text.chars().count(),
                    (query.min_word_size_for_1_typo).unwrap_or(DEFAULT_MIN_WORD_SIZE_1_TYPO),
                    (query.min_word_size_for_2_typos).unwrap_or(DEFAULT_MIN_WORD_SIZE_2_TYPOS),
                )
            }
        };
        TokenExpandOptions {
            allow_prefix,
            max_typo_dist: (attempt.typo_cap).map_or(max_typo_dist, |cap| max_typo_dist.min(cap)),
            enable_synonyms: query.enable_synonyms,
        }
    }
}

/// One way to match a query: with some of its tokens and a number of typos.
#[derive(Clone, Copy)]
struct Attempt<'q> {
    tokens: &'q [QueryTokenSpec],
    /// Most typos in a token. `None` leaves the number to the length of each token.
    typo_cap: Option<usize>,
    /// Whether any token is enough, even if the query requires some of them.
    any_token: bool,
}

/// Matches a token with nothing but itself.
const NO_EXPANSION: TokenExpandOptions = TokenExpandOptions {
    allow_prefix: false,
    max_typo_dist: 0,
    enable_synonyms: false,
};

/// Everything that decides which documents a token matches.
#[derive(PartialEq, Eq, Hash)]
struct TokenKey<'q> {
    text: &'q str,
    /// Whether only `text` itself counts, and no other form of the word.
    exact_only: bool,
    options: TokenExpandOptions,
    /// What depends on the other tokens of the attempt.
    neighbors: Neighbors,
    /// Text fields that count.
    field_mask: u16,
}

/// Documents that match a token.
struct TokenDocs {
    docs: RoaringBitmap,
    /// The last slice of the query that asked for them.
    used_in: usize,
}

/// What the attempts to match a query have found out so far.
///
/// They leave out more and more tokens or allow more typos, so most of them look for the same tokens and
/// find the same documents again.
#[derive(Default)]
struct EarlierAttempts<'q> {
    /// Documents that no attempt can return. Checking a document takes longer than finding it.
    ruled_out: RoaringBitmap,
    token_docs: HashMap<TokenKey<'q>, TokenDocs>,
    /// Size of all `token_docs`.
    token_docs_bytes: usize,
    slice: usize,
}

impl<'q> EarlierAttempts<'q> {
    /// Most bytes of `token_docs`, which is enough for about 60 common words in a million documents.
    const MAX_TOKEN_DOCS_BYTES: usize = 8 * 1024 * 1024;

    /// Returns the documents that match `token`. Calls `look_up` only if they are not known.
    fn docs_of(
        &mut self,
        token: TokenKey<'q>,
        look_up: impl FnOnce() -> Result<RoaringBitmap>,
    ) -> Result<Cow<'_, RoaringBitmap>> {
        match self.token_docs.entry(token) {
            Entry::Occupied(known) => {
                let known = known.into_mut();
                known.used_in = self.slice;
                Ok(Cow::Borrowed(&known.docs))
            }
            Entry::Vacant(unknown) => {
                let docs = look_up()?;
                let bytes = self.token_docs_bytes.saturating_add(docs.serialized_size());
                if bytes > Self::MAX_TOKEN_DOCS_BYTES {
                    return Ok(Cow::Owned(docs));
                }
                self.token_docs_bytes = bytes;
                let used_in = self.slice;
                Ok(Cow::Borrowed(
                    &unknown.insert(TokenDocs { docs, used_in }).docs,
                ))
            }
        }
    }

    /// Goes on to the next slice of the query and forgets what the last one did not ask for. No slice has
    /// words that the one before did not have, so at most its last word has to be looked up again.
    fn next_slice(&mut self) {
        self.token_docs
            .retain(|_, token| token.used_in == self.slice);
        let sizes = self.token_docs.values();
        self.token_docs_bytes = sizes.map(|token| token.docs.serialized_size()).sum();
        self.slice = self.slice.saturating_add(1);
    }

    /// Frees the memory of `token_docs`. Further attempts have to look up their tokens again.
    fn forget_token_docs(&mut self) {
        self.token_docs = HashMap::new();
        self.token_docs_bytes = 0;
    }
}

/// Returns the documents that match `token`, from the `earlier` attempts if there are any.
fn token_docs<'e, 'q>(
    earlier: Option<&'e mut EarlierAttempts<'q>>,
    token: TokenKey<'q>,
    look_up: impl FnOnce() -> Result<RoaringBitmap>,
) -> Result<Cow<'e, RoaringBitmap>> {
    match earlier {
        Some(earlier) => earlier.docs_of(token, look_up),
        None => look_up().map(Cow::Owned),
    }
}

/// Vocabulary terms matched by several query tokens.
struct ExpandedTokens {
    groups: Vec<ExpandedGroup>,
    total_terms: usize,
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
    /// Values for what queries leave out. [`Index::info_with_policy`] lowers those that are larger than
    /// the policy allows.
    #[serde(default, skip_serializing_if = "SearchDefaults::is_empty")]
    pub search_defaults: SearchDefaults,
    /// Search defaults in this index that have no effect, because only a later version knows them.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub ignored_search_defaults: Vec<String>,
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
    /// `true` when this index matches inside kanji compounds (`SectionKind::KanaInfix = 9`).
    #[serde(default)]
    pub has_kanji_infix: bool,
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

/// Documents of one list whose bits are set at once. The list of a common word can have all documents,
/// and these stay in the CPU cache.
const DENSE_COLLECT_BATCH_DOCS: usize = 4_096;

/// Average distance between documents up to which their bits are gathered word by word.
const DENSE_LIST_DOC_GAP: usize = 4;

/// Smallest buffer of [`select_top_k`], so that a tiny `top_k` does not trim after every few documents.
const MIN_TOP_K_BUFFER: usize = 1_024;

/// Sparsest result set (documents per hit) for which numeric columns are scanned as a whole.
const COLUMN_SCAN_DOCS_PER_HIT: u64 = 4;

/// Weight of listing the group of one document for a single search, in document reads. The list also takes
/// four bytes per document of the index each time, so switching to a column that all searches share is
/// worth more than the time it saves.
const DISTINCT_LIST_READS: u64 = 20;

/// Reusable scratch buffers for low-allocation hot query execution.
#[derive(Debug, Default)]
pub struct SearchScratch {
    raw_deltas: Vec<u32>,
    mask_scratch: Vec<u32>,
    doc_ids: Vec<u32>,
    dense_bits: Vec<u8>,
    /// What the running search has of the budget that it shares with others.
    memory: Option<MemoryReservation>,
}

impl SearchScratch {
    /// Creates an empty reusable scratch buffer set.
    #[must_use]
    pub fn new() -> Self {
        Self::default()
    }

    /// Creates buffers for searches that share `budget` with others at the same time.
    ///
    /// Most searches do not need enough memory to count. One that does waits until the others leave it
    /// enough, and fails with [`SiltError::Busy`] if that takes too long.
    #[must_use]
    pub fn with_memory_budget(budget: &Arc<MemoryBudget>) -> Self {
        Self {
            memory: Some(budget.reservation()),
            ..Self::default()
        }
    }

    /// Waits until the running search may use `bytes` in total, if it shares a budget with others.
    fn reserve(&mut self, bytes: usize) -> Result<()> {
        (self.memory.as_mut()).map_or(Ok(()), |memory| memory.grow_to(bytes))
    }

    fn clear(&mut self) {
        self.raw_deltas.clear();
        self.mask_scratch.clear();
        self.doc_ids.clear();
    }
}

#[derive(Debug)]
struct ExternalIds {
    last: HashMap<i64, DocId>,
    // 重複を許していた旧索引だけが追加の文書 ID を必要とする。
    earlier: HashMap<i64, Vec<DocId>>,
}

/// Read-only `.silt` v1 search index backed by `mmap` (or owned bytes in tests).
#[derive(Debug)]
pub struct Index {
    backing: IndexBacking,
    header: FileHeader,
    footer: FileFooter,
    toc: Vec<TocEntry>,
    metadata: IndexMetadata,
    /// In a box, so that the fields which every score needs stay close together. Otherwise CPUs need
    /// more instructions to load them.
    pub(crate) defaults: Box<IndexDefaults>,
    rule_triggers: RuleTriggers,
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
    external_id_fallback: TryOnceLock<ExternalIds>,
    fast_field_bounds: OnceLock<BTreeMap<String, (f64, f64)>>,
    fast_columns: HashMap<String, RuntimeFastColumn>,
    /// Latitudes and longitudes, both `F64`.
    geo_columns: Option<(RuntimeFastColumn, RuntimeFastColumn)>,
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

        let metadata = parse_metadata(meta_range.slice(bytes)?, &header)?;
        let defaults = Box::new(IndexDefaults::from_metadata(&metadata.search_defaults));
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
        let geo_columns = detect_geo_columns(&fast_columns);

        Ok(Self {
            backing,
            header,
            footer,
            toc,
            rule_triggers: RuleTriggers::new(&metadata.rules),
            metadata,
            defaults,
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
            external_id_fallback: TryOnceLock::new(),
            fast_field_bounds: OnceLock::new(),
            fast_columns,
            geo_columns,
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
            search_defaults: self.defaults.known.clone(),
            ignored_search_defaults: self.defaults.ignored.clone(),
            sections: self.toc.clone(),
            has_geo: self.has_geo(),
            has_positions: self.has_positions(),
            has_kana_infix: self.has_kana_infix(),
            has_ascii_infix: self.has_ascii_infix(),
            has_kanji_infix: self.has_kanji_infix(),
            encrypted: self.backing.is_decrypted(),
        }
    }

    /// Like [`Self::info`], but without the attributes that `policy` hides from its callers.
    ///
    /// Values that depend on all attributes are blank then: `term_count`, `file_bytes`,
    /// `schema_hash_hex`, and `sections`. Anyone could check a guess about the hidden attributes by
    /// building an index from it and comparing these. The IDs of the fields count the visible ones only.
    #[must_use]
    pub fn info_with_policy(&self, policy: &SearchPolicy) -> IndexInfo {
        let mut info = self.info();
        info.search_defaults = info.search_defaults.under(policy);
        if policy.allowed_attributes.is_none() {
            return info;
        }
        info.term_count = 0;
        info.file_bytes = 0;
        info.schema_hash_hex.clear();
        info.sections.clear();
        info.text_fields
            .retain(|field| policy.allows_attribute(&field.name));
        info.facet_fields
            .retain(|field| policy.allows_attribute(&field.name));
        for (id, field) in (0..=u16::MAX).zip(&mut info.text_fields) {
            field.id = FieldId(id);
        }
        for (id, field) in (0..=u16::MAX).zip(&mut info.facet_fields) {
            field.id = FieldId(id);
        }
        info.facet_dictionaries
            .retain(|name, _| policy.allows_attribute(name));
        info.hierarchical_facets.retain_mut(|facet| {
            facet
                .attributes
                .retain(|name| policy.allows_attribute(name));
            !facet.attributes.is_empty()
        });
        info.fast_fields
            .retain(|name| policy.allows_attribute(name));
        info.stored_fields.retain(|name| policy.returns_field(name));
        info.attribute_for_distinct
            .take_if(|name| !policy.allows_attribute(name));
        info.rendering_content = info
            .rendering_content
            .take()
            .and_then(|content| content.restricted_to(policy));
        info.search_defaults = info.search_defaults.restricted_to(policy);
        info.has_geo &= policy.allows_attribute(GEO_ATTRIBUTE);
        info
    }

    /// Returns `true` when this index stores geographic `_geoloc` columns (`__geo_lat`/`__geo_lng`).
    #[must_use]
    pub const fn has_geo(&self) -> bool {
        self.geo_columns.is_some()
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

    /// Returns `true` when this index contains the kanji suffixes of the optional infix dictionary
    /// (`SectionKind::KanaInfix = 9`).
    #[must_use]
    pub const fn has_kanji_infix(&self) -> bool {
        match &self.kana_infix {
            Some(section) => section.scripts.kanji,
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

    /// Returns the values that this index has for what queries leave out.
    #[must_use]
    pub const fn search_defaults(&self) -> &SearchDefaults {
        &self.defaults.known
    }

    /// Returns the names of the search defaults in this index that have no effect, because only a
    /// later version knows them.
    #[must_use]
    pub fn ignored_search_defaults(&self) -> &[String] {
        &self.defaults.ignored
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
        let query = self.expand_facet_stats(query, policy);
        let (mut constrained, parsed) = policy.apply_and_parse(&query)?;
        if let Some((field, _)) = self.resolve_distinct_target(&constrained)
            && !policy.allows_attribute(field)
        {
            // Only the default of the index can get here. It has no effect rather than being refused,
            // because an index without a default does not refuse the query either.
            constrained.distinct = None;
        }
        let (mut resp, _stats) = self.search_parsed(&constrained, parsed, scratch)?;
        if let Some(allowlist) = &policy.allowed_attributes {
            self.redact_response(&mut resp, policy, allowlist)?;
        }
        Ok(resp)
    }

    /// Replaces `"*"` in `facet_stats` with the numeric attributes that `policy` allows. Only the index
    /// knows them, and the policy limits their number.
    fn expand_facet_stats<'q>(&self, query: &'q Query, policy: &SearchPolicy) -> Cow<'q, Query> {
        if !query.facet_stats.iter().any(|name| name == "*") {
            return Cow::Borrowed(query);
        }
        let mut names: BTreeSet<String> = query.facet_stats.iter().cloned().collect();
        names.remove("*");
        let public = self.fast_field_names().into_iter();
        names.extend(public.filter(|name| policy.allows_attribute(name)));
        Cow::Owned(Query {
            facet_stats: names.into_iter().collect(),
            ..query.clone()
        })
    }

    /// Removes what the index adds to a response although the query did not name it, as far as the
    /// `allowlist` of `policy` does not cover it.
    fn redact_response(
        &self,
        resp: &mut SearchResponse,
        policy: &SearchPolicy,
        allowlist: &[String],
    ) -> Result<()> {
        let is_visible = |field: &String| allowlist.contains(field);
        let shows_location = allowlist.iter().any(|name| name == GEO_ATTRIBUTE);
        let returns_fields = self.metadata.stored_fields.iter().any(is_visible);
        for hit in &mut resp.hits {
            if !returns_fields {
                // Hits of an index that stores nothing do not have these parts at all.
                hit.fields = None;
                hit.highlights = None;
                hit.highlight_result = None;
                hit.snippet_result = None;
            }
            if let Some(highlights) = &mut hit.highlights {
                highlights.retain(|field, _| is_visible(field));
            }
            if let Some(highlight_result) = &mut hit.highlight_result {
                highlight_result.retain(|field, _| is_visible(field));
            }
            if let Some(snippet_result) = &mut hit.snippet_result {
                snippet_result.retain(|field, _| is_visible(field));
            }
            if let Some(explain) = &mut hit.explain {
                self.redact_matched_terms(&mut explain.terms, hit.doc_id, allowlist)?;
            }
            if let Some(ranking_info) = &mut hit.ranking_info
                && !shows_location
            {
                ranking_info.matched_geo_location = None;
            }
        }
        resp.rendering_content = resp
            .rendering_content
            .take()
            .and_then(|content| content.restricted_to(policy));
        Ok(())
    }

    /// Clears every matched word of `doc_id` that none of its text fields in `allowlist` contains.
    fn redact_matched_terms(
        &self,
        terms: &mut [TermExplain],
        doc_id: DocId,
        allowlist: &[String],
    ) -> Result<()> {
        let (mut visible, mut hidden) = (0_u16, 0_u16);
        for field in &self.metadata.text_fields {
            let mask = if allowlist.contains(&field.name) {
                &mut visible
            } else {
                &mut hidden
            };
            *mask |= 1_u16 << field.id.as_u16();
        }
        if hidden == 0 {
            return Ok(());
        }
        for term in terms {
            if self.fields_with_term(&term.matched_term, doc_id)? & visible == 0 {
                term.matched_term.clear();
            }
        }
        Ok(())
    }

    /// Returns the mask of the text fields of `doc_id` that contain the normalized `term`.
    fn fields_with_term(&self, term: &str, doc_id: DocId) -> Result<u16> {
        let Some((_, entry)) = self.lookup_term(term)? else {
            return Ok(0);
        };
        let postings_sec = self.postings_range.slice(self.backing.as_bytes())?;
        let range = ByteRange::from_offset_len(
            entry.posting_offset,
            u64::from(entry.posting_len),
            postings_sec.len(),
        )?;
        TermCursor::open(
            Cow::Borrowed(""),
            MatchKind::Exact,
            entry,
            range.slice(postings_sec)?,
            Rarity::new(entry.df, 0, self.header.doc_count),
        )?
        .field_mask_at(doc_id)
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
        self.search_parsed(query, query.parse()?, scratch)
    }

    /// Like [`Self::search_with_stats`] for a `query` that was already `parsed`.
    fn search_parsed(
        &self,
        query: &Query,
        parsed: ParsedQuery,
        scratch: &mut SearchScratch,
    ) -> Result<(SearchResponse, WandStats)> {
        scratch.clear();
        let result = self.search_with_reservation(query, parsed, scratch);
        // The buffers are kept for another search, but other threads may wait for the memory.
        if let Some(memory) = &mut scratch.memory {
            memory.shrink_to(0);
        }
        result
    }

    /// Runs a search that keeps its part of a shared [`MemoryBudget`].
    fn search_with_reservation(
        &self,
        query: &Query,
        parsed: ParsedQuery,
        scratch: &mut SearchScratch,
    ) -> Result<(SearchResponse, WandStats)> {
        let mut stats = WandStats::default();
        let normalized_q = normalize_text(&query.q);
        let rules = evaluate_rules_with_triggers(
            &self.metadata.rules,
            &self.rule_triggers,
            &normalized_q,
            query,
        );
        let mut excluded_bm = self.resolve_excluded_bitmap(&rules)?;
        let modifiers = self.resolve_score_modifiers(query, &rules)?;
        let resolved_sorts = self.resolve_sort_specs(query)?;
        let prepared = self.prepare_filters(query, parsed.filters)?;

        let request = self.text_request(query, &parsed.text, parsed.max_phrase_docs)?;
        self.extend_excluded_with_query_exclusions(
            &mut excluded_bm,
            &request,
            scratch,
            &mut stats,
        )?;
        let text_plan = self.resolve_text_plan(
            &request,
            prepared.as_ref(),
            &excluded_bm,
            scratch,
            &mut stats,
        )?;
        let reserved_bytes = self.reserve_ranking(query, &text_plan, scratch)?;

        let applied_relevancy_strictness =
            compute_applied_relevancy_strictness(query, !text_plan.active_tokens.is_empty());

        // Stages 3-5: Retrieve, score, and order the organic candidates.
        let matches_no_term =
            !text_plan.active_tokens.is_empty() && text_plan.expanded_groups.is_empty();
        let (summary, mut organic) = match prepared.as_ref() {
            Some(filters) if !matches_no_term => {
                let by_distance =
                    |sort: &ResolvedSort| matches!(sort, ResolvedSort::GeoDistance(_));
                let distances = if resolved_sorts.iter().any(by_distance) {
                    Some(self.distances(query)?)
                } else {
                    None
                };
                let plan = SearchPlan {
                    query,
                    text: &text_plan,
                    filters,
                    excluded: &excluded_bm,
                    sorts: &resolved_sorts,
                    order: &self.candidate_order(&resolved_sorts)?,
                    distances,
                    modifiers: &modifiers,
                    modifies_scores: modifies_scores(query, &rules),
                    relevancy_strictness: applied_relevancy_strictness.unwrap_or(0),
                    reserved_bytes,
                };
                if let Some(target) = self.resolve_distinct_target(query) {
                    self.retrieve_distinct(&plan, target, scratch, &mut stats)?
                } else {
                    self.retrieve_ranked(&plan, scratch, &mut stats)?
                }
            }
            _ => (MatchSummary::empty(query), Vec::new()),
        };

        // Stage 6a: Apply top-window organic diversity before pinning.
        if let Some(div) = &query.diversity {
            organic = apply_organic_diversity(organic, div, |cand| {
                self.lookup_facet_value(&div.field, cand.doc_id)
            })?;
        }

        // Stage 6b: Apply pinning (deduplicated from organic, `exclude` always overrides `pin`).
        let mut page = self.apply_pinning(
            query,
            organic,
            &text_plan.expanded_groups,
            &modifiers,
            prepared.as_ref(),
        )?;
        page.truncate(query.offset.saturating_add(query.limit));
        page.drain(..query.offset.min(page.len()));

        let hits = self.describe_hits(query, &page, &text_plan, &modifiers)?;
        let response = self.finalize_search_response(
            query,
            hits,
            &text_plan,
            summary,
            rules,
            applied_relevancy_strictness,
        )?;
        Ok((response, stats))
    }

    fn finalize_search_response(
        &self,
        query: &Query,
        mut hits: Vec<SearchHit>,
        text_plan: &ResolvedTextPlan,
        summary: MatchSummary,
        rules: EvaluatedRules,
        applied_relevancy_strictness: Option<u32>,
    ) -> Result<SearchResponse> {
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
            total_hits: summary.total_hits,
            facets: summary.facets,
            facets_stats: summary.facets_stats,
            rating_facets: summary.rating_facets,
            rendering_content: self.metadata.rendering_content.clone(),
            user_data: rules.user_data,
            applied_rules: rules.applied_rules,
            query_id,
            applied_relevancy_strictness,
            log_record: None,
        }
        .with_log_record(query))
    }

    /// Returns the organic candidates in order, as far as the response can depend on them.
    fn retrieve_ranked(
        &self,
        plan: &SearchPlan<'_>,
        scratch: &mut SearchScratch,
        stats: &mut WandStats,
    ) -> Result<(MatchSummary, Vec<Candidate>)> {
        let mut first = FirstCandidates::new(plan.order, organic_window(plan.query));
        let visit = |doc_id, text_score| {
            first.push(self.rank_candidate(plan, doc_id, text_score)?);
            Ok(())
        };
        let summary = if plan.text.active_tokens.is_empty() {
            self.visit_browse_candidates(plan, visit)?
        } else if plan.relevancy_strictness > 0 {
            self.visit_relevant_candidates(plan, scratch, stats, visit)?
        } else {
            self.visit_text_candidates(plan, scratch, stats, visit)?
        };
        Ok((summary, first.into_sorted()))
    }

    /// Like [`Self::retrieve_ranked`], but keeps only the first `max_per_value` candidates per value
    /// of `field`. The others do not count as hits either.
    fn retrieve_distinct(
        &self,
        plan: &SearchPlan<'_>,
        (field, max_per_value): (&str, usize),
        scratch: &mut SearchScratch,
        stats: &mut WandStats,
    ) -> Result<(MatchSummary, Vec<Candidate>)> {
        let has_text = !plan.text.active_tokens.is_empty();
        let matched = if has_text {
            self.matched_docs(plan, scratch)?
        } else {
            Cow::Owned(self.apply_filters(None, plan.filters, plan.excluded)?)
        };
        let match_count = usize::try_from(matched.len()).unwrap_or(usize::MAX);
        let mut groups = self.distinct_groups(field, matched.len())?;
        let bytes_for = |groups: &DistinctGroups<'_>, candidates| {
            let doc_count = to_index(self.header.doc_count);
            (groups.max_bytes(doc_count, candidates, max_per_value))
                .saturating_add(relevancy_bytes(plan, match_count))
                .saturating_add(plan.reserved_bytes)
        };
        scratch.reserve(bytes_for(&groups, 0))?;
        if let DistinctGroups::Listed(values, list) = &mut groups {
            *list = self.list_by_value(values, &matched)?;
        }
        // How many groups there are is only known in the end. Often they are few.
        let mut bytes_for_all = Some(bytes_for(&groups, match_count));
        let mut first_per_group = FirstPerGroup::new(plan.order, max_per_value);
        let mut first = FirstCandidates::new(plan.order, organic_window(plan.query));
        let mut docs = RoaringBitmap::new();
        let mut visit = |doc_id, text_score| {
            let candidate = self.rank_candidate(plan, doc_id, text_score)?;
            if let Some(group) = groups.group_of(doc_id) {
                if first_per_group.is_large()
                    && let Some(bytes) = bytes_for_all.take()
                {
                    scratch.reserve(bytes)?;
                }
                first_per_group.push(candidate, group);
            } else {
                // Documents without a value do not stand for each other.
                docs.insert(doc_id.as_u32());
                first.push(candidate);
            }
            Ok(())
        };
        if !has_text {
            visit_docs(&matched, |raw_id| visit(DocId(raw_id), 0.0))?;
        } else if plan.relevancy_strictness > 0 {
            for (doc_id, text_score) in self.score_relevant_docs(plan, &matched, stats)? {
                visit(doc_id, text_score)?;
            }
        } else {
            let cursors = self.build_group_cursors(&plan.text.expanded_groups)?;
            visit_scored_docs(cursors, &matched, self, false, stats, |hit| {
                visit(hit.doc_id, hit.score)
            })?;
        }

        for candidate in first_per_group.into_unsorted() {
            docs.insert(candidate.doc_id.as_u32());
            first.push(candidate);
        }
        if docs.is_empty() {
            return Ok((MatchSummary::empty(plan.query), Vec::new()));
        }
        Ok((self.summarize(&docs, plan.query)?, first.into_sorted()))
    }

    /// Finds out how to look up by which value of `field` documents are grouped, for a search with `docs`
    /// matches. A list still has to be filled by [`Self::list_by_value`].
    fn distinct_groups(&self, field: &str, docs: u64) -> Result<DistinctGroups<'_>> {
        let Some(&field_id) = self.facet_name_to_id.get(field) else {
            let Some(&col) = self.fast_columns.get(field) else {
                return Ok(DistinctGroups::Listed(&[], Vec::new()));
            };
            let values = self.column_values(col)?;
            return Ok(DistinctGroups::Numbered(values, ValueNumbers::default()));
        };
        let facets_sec = self.facets_section_slice()?;
        let entries = self.facet_store.entries_for_field(field_id);
        let saving = self
            .bitmap_intersection_cost(docs, entries.len())
            .saturating_add(docs.saturating_mul(DISTINCT_LIST_READS));
        if let Some(ordinals) =
            self.facet_store
                .ordinals(facets_sec, field_id, self.header.doc_count, saving)
        {
            return Ok(DistinctGroups::Ordinals(ordinals, entries.len()));
        }
        Ok(DistinctGroups::Listed(entries, Vec::new()))
    }

    /// Returns for every document the place of its value in `values` plus one, and zero for those without.
    /// This can leave out documents that are not among the `matched` ones.
    fn list_by_value(&self, values: &[FacetEntry], matched: &RoaringBitmap) -> Result<Vec<u32>> {
        if values.is_empty() {
            return Ok(Vec::new());
        }
        let facets_sec = self.facets_section_slice()?;
        let mut groups = vec![0_u32; to_index(self.header.doc_count)];
        for (group, entry) in (1_u32..).zip(values) {
            let mut list = |raw_id| {
                // Documents with several values belong to the first of them.
                if let Some(slot @ 0) = groups.get_mut(to_index(raw_id)) {
                    *slot = group;
                }
            };
            let bitmap = entry.bitmap(facets_sec)?;
            // Nobody asks for the group of other documents, so they only have to be left out if that
            // is less work.
            if bitmap.len() <= matched.len() {
                bitmap.iter().for_each(&mut list);
            } else {
                (matched & bitmap).iter().for_each(&mut list);
            }
        }
        Ok(groups)
    }

    /// Returns the documents that match the text and pass all filters.
    fn matched_docs<'p>(
        &self,
        plan: &SearchPlan<'p>,
        scratch: &mut SearchScratch,
    ) -> Result<Cow<'p, RoaringBitmap>> {
        if let Some(eligible) = &plan.text.precomputed_eligible {
            return Ok(Cow::Borrowed(eligible));
        }
        let matched = self.collect_matched_doc_ids(&plan.text.expanded_groups, scratch)?;
        self.apply_filters(Some(matched), plan.filters, plan.excluded)
            .map(Cow::Owned)
    }

    /// Returns the documents of `scope`, or of the whole index without one, that pass all filters.
    fn apply_filters(
        &self,
        scope: Option<RoaringBitmap>,
        filters: &PreparedFilters,
        excluded: &RoaringBitmap,
    ) -> Result<RoaringBitmap> {
        let docs = self.apply_filters_per_doc(scope, filters, excluded)?;
        self.apply_minimum_radius(docs, filters)
    }

    /// Like [`Self::apply_filters`] without the minimum radius. Every other filter gives the same answer
    /// for a document whatever `scope` it is in.
    fn apply_filters_per_doc(
        &self,
        scope: Option<RoaringBitmap>,
        filters: &PreparedFilters,
        excluded: &RoaringBitmap,
    ) -> Result<RoaringBitmap> {
        let mut docs = match (scope, &filters.facet_allowed) {
            (Some(mut docs), Some(allowed)) => {
                docs &= allowed;
                Some(docs)
            }
            (docs, allowed) => docs.or_else(|| allowed.clone()),
        };
        let all_docs = || all_docs_bitmap(self.header.doc_count);
        if !excluded.is_empty() {
            subtract_docs(docs.get_or_insert_with(all_docs), excluded);
        }
        if !filters.column_tests.is_empty() {
            docs = Some(self.filter_by_columns(docs.as_ref(), &filters.column_tests)?);
        }
        if let Some(expr) = &filters.filter_expr {
            docs = Some(self.eval_filter_expr_scoped(expr, docs.as_ref())?);
        }
        let docs = docs.unwrap_or_else(all_docs);
        match &filters.geo_filter {
            None | Some(PreparedGeoFilter::MinimumRadius { .. }) => Ok(docs),
            Some(filter) => self.filter_bitmap_by_geo(&docs, filter),
        }
    }

    /// Keeps the documents within the minimum radius of a query, which grows until it holds enough of
    /// `docs`. This has to come after everything else that rules out documents.
    fn apply_minimum_radius(
        &self,
        docs: RoaringBitmap,
        filters: &PreparedFilters,
    ) -> Result<RoaringBitmap> {
        match &filters.geo_filter {
            Some(filter @ PreparedGeoFilter::MinimumRadius { .. }) => {
                self.filter_bitmap_by_geo(&docs, filter)
            }
            _ => Ok(docs),
        }
    }

    fn text_request<'q>(
        &self,
        query: &'q Query,
        parsed: &'q ParsedAdvancedQuery,
        max_phrase_docs: u64,
    ) -> Result<TextRequest<'q>> {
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
        let scoring_field_mask = allowed & self.scoring_field_mask();
        Ok(TextRequest {
            query,
            parsed,
            max_phrase_docs,
            optional_words: build_optional_word_set(&query.optional_words),
            allowed_field_mask: allowed,
            scoring_field_mask,
            disable_typo_field_mask: disable_typo,
            uses_field_mask: scoring_field_mask != u16::MAX || disable_typo != 0,
            known_joined_words: self.known_joined_words(query, &parsed.positive_tokens)?,
            synonym_runs: self.synonym_runs(query, &parsed.positive_tokens),
            infix_scripts: (self.kana_infix.as_ref())
                .map_or(InfixScripts::NONE, |section| section.scripts),
        })
    }

    /// Returns the fields in which a match counts. Fields without weight add nothing to the score, so
    /// a document that matches only there is no hit. Phrases and exclusions still look at them.
    fn scoring_field_mask(&self) -> u16 {
        let fields = self.metadata.text_fields.iter();
        fields
            .filter(|field| field.weight <= 0.0)
            .fold(u16::MAX, |mask, field| mask & !(1_u16 << field.id.as_u16()))
    }

    fn resolve_text_plan<'q>(
        &self,
        request: &TextRequest<'q>,
        prepared: Option<&PreparedFilters>,
        excluded_bm: &RoaringBitmap,
        scratch: &mut SearchScratch,
        stats: &mut WandStats,
    ) -> Result<ResolvedTextPlan> {
        let query = request.query;
        let query_tokens: &'q [QueryTokenSpec] = &request.parsed.positive_tokens;
        let Some(filters) = prepared else {
            return Ok(request.plan(query_tokens));
        };
        if query_tokens.is_empty() || request.allowed_field_mask == 0 {
            return Ok(request.plan(query_tokens));
        }

        let use_and = query.uses_and_matching();
        let needs_precompute = use_and
            || !request.parsed.phrases.is_empty()
            || matches!(
                query.typo_tolerance,
                TypoToleranceMode::Min | TypoToleranceMode::Strict
            );
        if !needs_precompute {
            self.reserve_lookup(request, false, scratch)?;
            let attempt = Attempt {
                tokens: query_tokens,
                typo_cap: None,
                any_token: true,
            };
            let expanded = self.expand_query_groups(request, attempt, Vec::new(), scratch)?;
            let mut plan = ResolvedTextPlan {
                expanded_groups: expanded.groups,
                total_expanded_terms: expanded.total_terms,
                ..request.plan(query_tokens)
            };
            if !self.late_excluded_phrases(request).is_empty() {
                let matched = self.collect_matched_doc_ids(&plan.expanded_groups, scratch)?;
                let eligible = self.apply_filters_per_doc(Some(matched), filters, excluded_bm)?;
                let eligible = self.apply_phrases(eligible, request, None, scratch, stats)?;
                plan.precomputed_eligible = Some(self.apply_minimum_radius(eligible, filters)?);
            }
            return Ok(plan);
        }

        let slices = build_fallback_slices(
            query_tokens.len(),
            use_and,
            query.remove_words_if_no_results,
        );
        let has_retries = slices.len() > 1 || typo_caps(query.typo_tolerance).len() > 1;
        self.reserve_lookup(request, has_retries, scratch)?;
        let mut earlier = has_retries.then(EarlierAttempts::default);
        for (start, end, any_token) in slices {
            let tokens = query_tokens.get(start..end).unwrap_or(&[]);
            if tokens.is_empty() {
                continue;
            }
            if let Some(plan) = self.try_resolve_slice(
                request,
                tokens,
                any_token,
                filters,
                excluded_bm,
                earlier.as_mut(),
                scratch,
                stats,
            )? {
                return Ok(plan);
            }
            if let Some(earlier) = &mut earlier {
                earlier.next_slice();
            }
        }

        Ok(ResolvedTextPlan {
            precomputed_eligible: Some(RoaringBitmap::new()),
            ..request.plan(query_tokens)
        })
    }

    /// Matches `tokens` with more and more typos until a document passes.
    ///
    /// `earlier` is there if the query can have more than one attempt.
    #[expect(
        clippy::too_many_arguments,
        reason = "slice evaluation combines the request with filters, exclusions, and reused buffers"
    )]
    fn try_resolve_slice<'q>(
        &self,
        request: &TextRequest<'q>,
        tokens: &'q [QueryTokenSpec],
        any_token: bool,
        filters: &PreparedFilters,
        excluded_bm: &RoaringBitmap,
        mut earlier: Option<&mut EarlierAttempts<'q>>,
        scratch: &mut SearchScratch,
        stats: &mut WandStats,
    ) -> Result<Option<ResolvedTextPlan>> {
        let typo_tolerance = request.query.typo_tolerance;
        for &typo_cap in typo_caps(typo_tolerance) {
            let attempt = Attempt {
                tokens,
                typo_cap,
                any_token,
            };
            let (mut matched, terms) =
                self.match_tokens(request, attempt, earlier.as_deref_mut(), scratch, stats)?;
            if let Some(earlier) = &earlier {
                subtract_docs(&mut matched, &earlier.ruled_out);
            }
            if matched.is_empty() {
                continue;
            }
            let checked = earlier.is_some().then(|| matched.clone());
            let mut eligible = self.apply_filters_per_doc(Some(matched), filters, excluded_bm)?;
            let phrase_attempts = earlier.as_deref_mut();
            eligible = self.apply_phrases(eligible, request, phrase_attempts, scratch, stats)?;
            eligible = self.apply_minimum_radius(eligible, filters)?;
            if eligible.is_empty() {
                if let (Some(earlier), Some(checked)) = (earlier.as_deref_mut(), checked) {
                    earlier.ruled_out |= checked;
                }
                continue;
            }
            let expanded = self.expand_query_groups(request, attempt, terms, scratch)?;
            if typo_tolerance == TypoToleranceMode::Strict && typo_cap != Some(0) {
                // This most likely is the last attempt, and it needs the memory for something else.
                if let Some(earlier) = earlier.as_deref_mut() {
                    earlier.forget_token_docs();
                }
                scratch.reserve(self.group_bytes(&expanded.groups))?;
                eligible = self.filter_strict_min_typos(&expanded.groups, &eligible, stats)?;
                if eligible.is_empty() {
                    continue;
                }
            }
            return Ok(Some(ResolvedTextPlan {
                expanded_groups: expanded.groups,
                total_expanded_terms: expanded.total_terms,
                precomputed_eligible: Some(eligible),
                ..request.plan(tokens)
            }));
        }

        Ok(None)
    }

    /// Returns the documents that match `attempt`: those with every token that it requires, or with any
    /// token if it requires none. Also returns the terms of the tokens that had to be looked up, by their
    /// position. Both can be incomplete if no document matches.
    fn match_tokens<'q>(
        &self,
        request: &TextRequest<'q>,
        attempt: Attempt<'q>,
        mut earlier: Option<&mut EarlierAttempts<'q>>,
        scratch: &mut SearchScratch,
        stats: &mut WandStats,
    ) -> Result<(RoaringBitmap, Vec<Option<Vec<ExpandedTermItem>>>)> {
        let requires_some = (attempt.tokens.iter()).any(|token| request.requires(attempt, token));
        let mut terms_by_position = Vec::with_capacity(attempt.tokens.len());
        let mut matched: Option<RoaringBitmap> = None;
        for (position, token) in attempt.tokens.iter().enumerate() {
            let mut terms = None;
            if !requires_some || request.requires(attempt, token) {
                let options = request.expand_options(attempt, position, token);
                let neighbors = request.neighbors(attempt, position);
                let key = TokenKey {
                    text: &token.text,
                    exact_only: token.exact_only,
                    options,
                    neighbors: neighbors.clone(),
                    field_mask: request.scoring_field_mask,
                };
                let docs = token_docs(earlier.as_deref_mut(), key, || {
                    stats.tokens_looked_up = stats.tokens_looked_up.saturating_add(1);
                    let found = self.expand_token(request, token, options, &neighbors, scratch)?;
                    self.collect_group_doc_ids(terms.insert(found), scratch)
                })?;
                let docs = match matched {
                    Some(mut matched) if requires_some => {
                        matched &= &*docs;
                        matched
                    }
                    Some(mut matched) => {
                        matched |= &*docs;
                        matched
                    }
                    None => docs.into_owned(),
                };
                if requires_some && docs.is_empty() {
                    return Ok((docs, terms_by_position));
                }
                matched = Some(docs);
            }
            terms_by_position.push(terms);
        }
        Ok((matched.unwrap_or_default(), terms_by_position))
    }

    /// Keeps the `docs` with all phrases of the query and without those that it excludes, as far as they
    /// have not been taken out yet.
    ///
    /// The excluded ones come first. The text of a document that has one is then not read again for the
    /// others.
    fn apply_phrases<'q>(
        &self,
        mut docs: RoaringBitmap,
        request: &TextRequest<'q>,
        mut earlier: Option<&mut EarlierAttempts<'q>>,
        scratch: &mut SearchScratch,
        stats: &mut WandStats,
    ) -> Result<RoaringBitmap> {
        for phrase in self.late_excluded_phrases(request) {
            if docs.is_empty() {
                return Ok(docs);
            }
            let earlier = earlier.as_deref_mut();
            let excluded =
                self.match_phrase(phrase, Some(&docs), request, earlier, scratch, stats)?;
            subtract_docs(&mut docs, &excluded);
        }
        for phrase in &request.parsed.phrases {
            if docs.is_empty() {
                return Ok(docs);
            }
            let earlier = earlier.as_deref_mut();
            docs = self.match_phrase(phrase, Some(&docs), request, earlier, scratch, stats)?;
        }
        Ok(docs)
    }

    /// Returns the excluded phrases to look for only in documents that match the rest of the query.
    ///
    /// Without positions, finding a phrase takes reading the text of every document with its words. With
    /// them, it is faster to go through the documents of its rarest word.
    fn late_excluded_phrases<'q>(&self, request: &TextRequest<'q>) -> &'q [Vec<String>] {
        if self.positions_range.is_some() || request.parsed.positive_tokens.is_empty() {
            return &[];
        }
        &request.parsed.excluded_phrases
    }

    /// Adds the documents that match an excluded word or phrase of the query to `excluded_bm`, except for
    /// [`Self::late_excluded_phrases`].
    fn extend_excluded_with_query_exclusions(
        &self,
        excluded_bm: &mut RoaringBitmap,
        request: &TextRequest<'_>,
        scratch: &mut SearchScratch,
        stats: &mut WandStats,
    ) -> Result<()> {
        let allowed_field_mask = request.allowed_field_mask;
        if allowed_field_mask == 0 {
            return Ok(());
        }
        for token in &request.parsed.excluded_tokens {
            if let Some(item) = self.exact_term(token, allowed_field_mask)? {
                *excluded_bm |= self.collect_group_doc_ids(std::slice::from_ref(&item), scratch)?;
            }
        }
        if self.late_excluded_phrases(request).is_empty() {
            for phrase in &request.parsed.excluded_phrases {
                let matched = self.match_phrase(phrase, None, request, None, scratch, stats)?;
                *excluded_bm |= matched;
            }
        }
        Ok(())
    }

    /// Returns the documents of `scope`, or of the whole index without one, that contain `phrase` in an
    /// allowed field.
    fn match_phrase<'q>(
        &self,
        phrase: &'q [String],
        scope: Option<&RoaringBitmap>,
        request: &TextRequest<'q>,
        mut earlier: Option<&mut EarlierAttempts<'q>>,
        scratch: &mut SearchScratch,
        stats: &mut WandStats,
    ) -> Result<RoaringBitmap> {
        let allowed_field_mask = request.allowed_field_mask;
        if phrase.is_empty() || allowed_field_mask == 0 {
            return Ok(RoaringBitmap::new());
        }
        let mut items = Vec::with_capacity(phrase.len());
        for token in phrase {
            let Some(item) = self.exact_term(token, allowed_field_mask)? else {
                return Ok(RoaringBitmap::new());
            };
            items.push((token, item));
        }

        // Positions also tell which documents have all of the terms, so the posting lists only have to
        // provide a set to start from.
        let positions = self.positions_range.filter(|_| items.len() > 1);
        let listed = match (positions, scope) {
            (None, _) => items.iter().collect(),
            (Some(_), None) => Vec::from_iter(items.iter().min_by_key(|(_, item)| item.entry.df)),
            (Some(_), Some(_)) => Vec::new(),
        };
        let mut candidates = scope.map(Cow::Borrowed);
        for (token, item) in listed {
            let key = TokenKey {
                text: token,
                exact_only: true,
                options: NO_EXPANSION,
                neighbors: Neighbors::default(),
                field_mask: allowed_field_mask,
            };
            let docs = token_docs(earlier.as_deref_mut(), key, || {
                stats.tokens_looked_up = stats.tokens_looked_up.saturating_add(1);
                self.collect_group_doc_ids(std::slice::from_ref(item), scratch)
            })?;
            let narrowed = match candidates {
                Some(candidates) => &*candidates & &*docs,
                None => docs.into_owned(),
            };
            if narrowed.is_empty() {
                return Ok(narrowed);
            }
            candidates = Some(Cow::Owned(narrowed));
        }
        let candidates = candidates.unwrap_or_default();

        if let Some(pos_range) = positions {
            let term_ids: Vec<TermId> =
                (items.iter().map(|(_, item)| item.matched.term_id)).collect();
            return filter_bitmap_by_phrase(
                pos_range.slice(self.backing.as_bytes())?,
                self.header.term_count,
                &term_ids,
                &candidates,
                allowed_field_mask,
            );
        }

        // Backward-compatible fallback for v1 indexes without `SectionKind::Positions`:
        // verify exact adjacency on StoredDocs if all allowed text fields are stored,
        // otherwise fall back safely to exact token co-occurrence.
        if items.len() > 1
            && self.all_allowed_text_fields_stored(allowed_field_mask)
            && let Some(mut stored) = self.stored_docs_reader()?
        {
            stats.phrase_docs_read = stats.phrase_docs_read.saturating_add(candidates.len());
            if stats.phrase_docs_read > request.max_phrase_docs {
                return Err(SiltError::InvalidQuery(format!(
                    "the phrases would have to be looked up in the text of {} documents, which exceeds \
                     policy limit {} (an index with `store_positions = true` does not read any text)",
                    stats.phrase_docs_read, request.max_phrase_docs
                )));
            }
            let allowed_names: Vec<&str> = self
                .metadata
                .text_fields
                .iter()
                .filter(|tf| (allowed_field_mask & (1_u16 << tf.id.as_u16())) != 0)
                .map(|tf| tf.name.as_str())
                .collect();
            return filter_docs(&candidates, |raw_id| {
                any_stored_text(
                    stored.json(DocId(raw_id))?,
                    |name| allowed_names.contains(&name),
                    |text| text_contains_exact_phrase(text, phrase),
                )
            });
        }

        Ok(candidates.into_owned())
    }

    /// Looks up `token` as it is, without expanding it. Returns `None` when no document has it.
    fn exact_term(&self, token: &str, field_mask: u16) -> Result<Option<ExpandedTermItem>> {
        let found = self.lookup_term(token)?;
        Ok(found
            .filter(|(_, entry)| entry.df > 0 && entry.block_count > 0)
            .map(|(term_id, entry)| ExpandedTermItem {
                matched: VocabMatch {
                    term: Some(token.to_owned()),
                    term_id,
                    kind: MatchKind::Exact,
                    also_synonym: false,
                    matched_chars: None,
                },
                entry,
                field_mask,
                source: TermSource::Token,
            }))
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
        let docs = docs_with_fewest_typos(cursors, eligible, self, stats)?;
        doc_id_bitmap(docs.into_iter())
    }

    /// Looks up the terms that each token of `attempt` matches, unless `known_terms` has them at the
    /// position of the token.
    fn expand_query_groups(
        &self,
        request: &TextRequest<'_>,
        attempt: Attempt<'_>,
        mut known_terms: Vec<Option<Vec<ExpandedTermItem>>>,
        scratch: &mut SearchScratch,
    ) -> Result<ExpandedTokens> {
        let mut groups = Vec::with_capacity(attempt.tokens.len());
        let mut total_terms = 0_usize;
        for (position, token) in attempt.tokens.iter().enumerate() {
            let options = request.expand_options(attempt, position, token);
            let neighbors = request.neighbors(attempt, position);
            let terms = match known_terms.get_mut(position).and_then(Option::take) {
                Some(terms) => terms,
                None => self.expand_token(request, token, options, &neighbors, scratch)?,
            };
            total_terms = total_terms.saturating_add(terms.len());
            if !terms.is_empty() || request.requires(attempt, token) {
                groups.push(ExpandedGroup {
                    query_term: token.text.clone(),
                    exact_only: token.exact_only,
                    allow_prefix: options.allow_prefix,
                    joined: neighbors.joined,
                    terms,
                });
            }
        }
        Ok(ExpandedTokens {
            groups,
            total_terms,
        })
    }

    /// Looks up the terms that `token` matches on its own, together with its neighbors, and as several
    /// words.
    fn expand_token(
        &self,
        request: &TextRequest<'_>,
        token: &QueryTokenSpec,
        options: TokenExpandOptions,
        neighbors: &Neighbors,
        scratch: &mut SearchScratch,
    ) -> Result<Vec<ExpandedTermItem>> {
        let query = request.query;
        let plural_langs = query.ignore_plurals.resolve(&query.query_languages);
        let extra_variants = if !token.exact_only && plural_langs.any() {
            expand_plural_and_variant_forms(&token.text, plural_langs)
        } else {
            Vec::new()
        };
        let matches = self.match_vocabulary(
            &token.text,
            options,
            &extra_variants,
            !token.exact_only,
            query.explain,
        )?;
        let mut terms = self.scorable_terms(request, matches, &TermSource::Token)?;

        for word in &neighbors.joined {
            let mut matches =
                self.match_vocabulary(&word.text, word.options, &[], true, query.explain)?;
            for matched in &mut matches {
                if matched.kind == MatchKind::Exact {
                    matched.kind = MatchKind::Spacing;
                }
            }
            terms.extend(self.scorable_terms(request, matches, &TermSource::Joined)?);
        }
        terms.extend(self.single_word_synonyms(request, &neighbors.synonyms)?);
        if *neighbors != Neighbors::default() {
            terms.sort_by(|a, b| {
                let by_decay = b.matched.kind.decay().total_cmp(&a.matched.kind.decay());
                (a.matched.term_id.cmp(&b.matched.term_id)).then(by_decay)
            });
            // 一致の優先順位は列ごとに適用する。同点なら元のトークンを優先する。
            let mut previous = None;
            let mut covered = 0;
            terms.retain_mut(|item| {
                let id = item.matched.term_id;
                if previous != Some(id) {
                    previous = Some(id);
                    covered = 0;
                }
                item.field_mask &= !covered;
                covered |= item.field_mask;
                item.field_mask != 0
            });
        }

        let run_synonyms = &neighbors.synonyms;
        terms.extend(self.phrase_synonyms(request, token, options, run_synonyms)?);
        terms.extend(self.split_token(request, token, options, scratch)?);
        Ok(terms)
    }

    /// Looks up the terms that `word` matches, also inside of them if `may_be_inside`.
    fn match_vocabulary(
        &self,
        word: &str,
        options: TokenExpandOptions,
        extra_variants: &[String],
        may_be_inside: bool,
        resolve_terms: bool,
    ) -> Result<Vec<VocabMatch>> {
        let vocab_bytes = self.vocab_range.slice(self.backing.as_bytes())?;
        let fst_map = Map::new(vocab_bytes)
            .map_err(|err| SiltError::InvalidFormat(format!("invalid FST vocabulary: {err}")))?;
        let mut matches = expand_vocabulary(
            &fst_map,
            word,
            options,
            &self.metadata.synonyms,
            extra_variants,
            self.header.term_count,
            resolve_terms,
        )?;
        if !may_be_inside {
            return Ok(matches);
        }
        if !options.allow_prefix {
            let mut terms = TermReader::new(fst_map.as_fst(), self.header.term_count);
            for ids in word_start_ids(fst_map.as_fst(), word, self.header.term_count)? {
                for term_id in ids.map(TermId) {
                    let term = resolve_terms.then(|| terms.read(term_id)).transpose()?;
                    matches.push(VocabMatch {
                        term,
                        term_id,
                        kind: MatchKind::Prefix,
                        also_synonym: false,
                        matched_chars: None,
                    });
                }
            }
            keep_closest(&mut matches);
        }
        if let Some(dictionary) = self.infix_dictionary_for_token(word)? {
            dictionary.extend_vocab_matches(
                &fst_map,
                word,
                options,
                resolve_terms,
                &mut matches,
            )?;
        }
        if is_single_kanji(word) {
            let pairs = terms_ending_with_kanji(fst_map.as_fst(), word, self.header.term_count)?;
            matches.extend(pairs.into_iter().map(|(first, term_id)| VocabMatch {
                term: resolve_terms.then(|| format!("{first}{word}")),
                term_id,
                kind: MatchKind::Infix,
                also_synonym: false,
                matched_chars: None,
            }));
            // A character twice in a row also starts with it.
            keep_closest(&mut matches);
        }
        Ok(matches)
    }

    /// Keeps the `matches` that occur in a text field where a match of their kind counts.
    fn scorable_terms(
        &self,
        request: &TextRequest<'_>,
        matches: Vec<VocabMatch>,
        source: &TermSource,
    ) -> Result<Vec<ExpandedTermItem>> {
        let mut terms = Vec::with_capacity(matches.len());
        for mut matched in matches {
            let field_mask = effective_term_field_mask(
                matched.kind,
                request.scoring_field_mask,
                request.disable_typo_field_mask,
            );
            let synonym_mask = if matched.also_synonym {
                request.scoring_field_mask & !field_mask
            } else {
                0
            };
            if field_mask | synonym_mask == 0 {
                continue;
            }
            let entry = self.read_term_entry(matched.term_id)?;
            if entry.df == 0 || entry.block_count == 0 {
                continue;
            }
            if field_mask != 0 && synonym_mask != 0 {
                terms.push(ExpandedTermItem {
                    matched: matched.clone(),
                    entry,
                    field_mask,
                    source: source.clone(),
                });
            }
            if synonym_mask != 0 {
                matched.kind = MatchKind::Synonym;
            }
            terms.push(ExpandedTermItem {
                matched,
                entry,
                field_mask: if synonym_mask != 0 {
                    synonym_mask
                } else {
                    field_mask
                },
                source: source.clone(),
            });
        }
        Ok(terms)
    }

    /// Passes the documents that take part in re-ranking to `visit`, with the scores of their text.
    fn visit_text_candidates(
        &self,
        plan: &SearchPlan<'_>,
        scratch: &mut SearchScratch,
        stats: &mut WandStats,
        mut visit: impl FnMut(DocId, f64) -> Result<()>,
    ) -> Result<MatchSummary> {
        let SearchPlan {
            query,
            text,
            filters,
            sorts,
            ..
        } = *plan;
        let restricts_candidates = text.precomputed_eligible.is_some()
            || text.uses_field_mask
            || filters.facet_allowed.is_some()
            || !filters.column_tests.is_empty()
            || filters.filter_expr.is_some()
            || filters.geo_filter.is_some()
            || !plan.excluded.is_empty()
            || !orders_by_score_first(sorts);
        let need_matched_bitmap = restricts_candidates
            || !query.facets.is_empty()
            || !query.facet_stats.is_empty()
            || !query.rating_facets.is_empty()
            || text.total_expanded_terms > 1
            // Without a limit there is nothing to select, and hits do not have to be collected for it.
            || retrieval_top_k(plan, u64::MAX) == usize::MAX;

        let (summary, matched) = if need_matched_bitmap {
            let matched = self.matched_docs(plan, scratch)?;
            (self.summarize(&matched, query)?, Some(matched))
        } else {
            let only_term = (text.expanded_groups.first()).and_then(|group| group.terms.first());
            let summary = MatchSummary {
                total_hits: only_term.map_or(0, |item| u64::from(item.entry.df)),
                ..MatchSummary::empty(query)
            };
            (summary, None)
        };

        let top_k = retrieval_top_k(plan, summary.total_hits);
        if top_k == 0 {
            return Ok(summary);
        }
        let cursors = self.build_group_cursors(&text.expanded_groups)?;
        let selected = match &matched {
            Some(matched) if selects_all(top_k, &summary) => Some(Cow::Borrowed(matched.as_ref())),
            Some(matched) if !orders_by_score_first(sorts) => {
                Some(Cow::Owned(self.first_in_sort_order(plan, matched, top_k)?))
            }
            _ => None,
        };
        if let Some(selected) = &selected {
            // One pass over all selected documents: preparing the cursors again for each of them would
            // multiply the cost of a token that expands to thousands of terms.
            visit_scored_docs(cursors, selected, self, false, stats, |hit| {
                visit(hit.doc_id, hit.score)
            })?;
            return Ok(summary);
        }

        let doc_filter = BitmapFilter {
            // Without restrictions this is the union of the very posting lists that are scored, so
            // testing candidates against it could never reject one.
            allowed_bitmap: matched.as_deref().filter(|_| restricts_candidates),
        };
        let wanted = FirstByScore {
            order: match sorts {
                [ResolvedSort::Score(SortOrder::Asc), ..] => SortOrder::Asc,
                _ => SortOrder::Desc,
            },
            top_k,
            // Among equal scores the retrieval already prefers the earlier document. Only further
            // clauses can decide otherwise.
            keep_ties: sorts.len() > 1,
        };
        let mut first = FirstCandidates::new(plan.order, top_k);
        visit_first_by_score(cursors, wanted, self, &doc_filter, stats, |hit| {
            first.push(self.candidate(plan, hit.doc_id, hit.score)?);
            Ok(())
        })?;
        for candidate in first.into_unsorted() {
            visit(candidate.doc_id, candidate.score)?;
        }
        Ok(summary)
    }

    /// Like [`Self::visit_text_candidates`], but drops documents that are not relevant enough compared
    /// to the best one. They do not count as hits either.
    fn visit_relevant_candidates(
        &self,
        plan: &SearchPlan<'_>,
        scratch: &mut SearchScratch,
        stats: &mut WandStats,
        mut visit: impl FnMut(DocId, f64) -> Result<()>,
    ) -> Result<MatchSummary> {
        let matched = self.matched_docs(plan, scratch)?;
        if matched.is_empty() {
            return Ok(MatchSummary::empty(plan.query));
        }
        let match_count = usize::try_from(matched.len()).unwrap_or(usize::MAX);
        scratch
            .reserve((plan.reserved_bytes).saturating_add(relevancy_bytes(plan, match_count)))?;
        let hits = self.score_relevant_docs(plan, &matched, stats)?;
        let relevant = doc_id_bitmap(hits.iter().map(|&(doc_id, _)| doc_id))?;
        let summary = self.summarize(&relevant, plan.query)?;
        // Often most matches are relevant enough. Re-ranking all of them only to drop those past the
        // limit would cost several times as much as scoring them.
        let top_k = retrieval_top_k(plan, summary.total_hits);
        let selected = if hits.len() > top_k {
            self.first_in_sort_order(plan, &relevant, top_k)?
        } else {
            relevant
        };
        for (doc_id, text_score) in hits {
            if selected.contains(doc_id.as_u32()) {
                visit(doc_id, text_score)?;
            }
        }
        Ok(summary)
    }

    /// Scores the `matched` documents and returns those that are relevant enough compared to the best
    /// one, in `doc_id` order.
    fn score_relevant_docs(
        &self,
        plan: &SearchPlan<'_>,
        matched: &RoaringBitmap,
        stats: &mut WandStats,
    ) -> Result<Vec<(DocId, f64)>> {
        let cursors = self.build_group_cursors(&plan.text.expanded_groups)?;
        let mut hits = Vec::with_capacity(usize::try_from(matched.len()).unwrap_or(0));
        let mut max_score = 0.0_f64;
        visit_scored_docs(cursors, matched, self, false, stats, |hit| {
            max_score = max_score.max(hit.score);
            hits.push((hit.doc_id, hit.score));
            Ok(())
        })?;
        let threshold = relevancy_score_threshold(max_score, plan.relevancy_strictness);
        hits.retain(|&(_, score)| score >= threshold);
        Ok(hits)
    }

    fn visit_browse_candidates(
        &self,
        plan: &SearchPlan<'_>,
        mut visit: impl FnMut(DocId, f64) -> Result<()>,
    ) -> Result<MatchSummary> {
        let eligible = self.apply_filters(None, plan.filters, plan.excluded)?;
        let summary = self.summarize(&eligible, plan.query)?;
        let top_k = retrieval_top_k(plan, summary.total_hits);
        if selects_all(top_k, &summary) {
            visit_docs(&eligible, |raw_id| visit(DocId(raw_id), 0.0))?;
            return Ok(summary);
        }
        for doc_id in self.select_browse_candidates(plan, &eligible, top_k)? {
            visit(doc_id, 0.0)?;
        }
        Ok(summary)
    }

    /// Returns the documents that take part in re-ranking: the first `top_k` in sort order, and those
    /// tied with the last one if the final scores still have to decide between them.
    fn select_browse_candidates(
        &self,
        plan: &SearchPlan<'_>,
        eligible: &RoaringBitmap,
        top_k: usize,
    ) -> Result<Vec<DocId>> {
        let score_matters =
            plan.modifies_scores && !matches!(plan.sorts.first(), Some(ResolvedSort::Score(_)));
        // Without text all documents have the same text score, so clauses on it decide nothing.
        let decides =
            |sort: &&ResolvedSort| score_matters || !matches!(sort, ResolvedSort::Score(_));
        let sorts: Vec<ResolvedSort> = plan.sorts.iter().filter(decides).copied().collect();
        if sorts.is_empty() {
            return Ok(eligible.iter().take(top_k).map(DocId).collect());
        }
        let selection =
            self.select_top_k_by_fast_sort(plan.query, eligible, &sorts, top_k, score_matters)?;
        Ok(selection.chosen.into_iter().chain(selection.tied).collect())
    }

    fn resolve_score_modifiers<'a>(
        &'a self,
        query: &Query,
        rules: &'a EvaluatedRules,
    ) -> Result<ScoreModifiers<'a>> {
        let affinities = parse_affinity_entries(&query.affinity)?;
        Ok(ScoreModifiers {
            boosts: self.resolve_business_boosts(&query.boost),
            affinities: self.resolve_affinity_bitmaps(&affinities)?,
            optional_groups: self.resolve_optional_filter_groups(&query.optional_filters)?,
            sum_or_filters_scores: query.sum_or_filters_scores,
            rules,
        })
    }

    fn score_parts(
        &self,
        doc_id: DocId,
        text_score: f64,
        modifiers: &ScoreModifiers<'_>,
    ) -> Result<ScoreParts> {
        let (optional_filter, optional_filter_matches) = compute_optional_filter_boost_and_count(
            doc_id,
            &modifiers.optional_groups,
            modifiers.sum_or_filters_scores,
        );
        let rules = modifiers.rules;
        let (rule_boost, rule_penalty) = if rules.has_score_modifiers() {
            let external_id = self.read_external_id(doc_id)?;
            let given = |scores: &HashMap<i64, f64>| scores.get(&external_id).copied();
            (
                given(&rules.rule_boosts).unwrap_or(0.0),
                given(&rules.rule_penalties).unwrap_or(0.0),
            )
        } else {
            (0.0, 0.0)
        };
        Ok(ScoreParts {
            text: text_score,
            business: self.compute_business_boost(doc_id, &modifiers.boosts)?,
            affinity: compute_affinity_boost(doc_id, &modifiers.affinities),
            optional_filter,
            optional_filter_matches,
            rule_boost,
            rule_penalty,
        })
    }

    /// Returns `doc_id` as a candidate with its final score.
    fn rank_candidate(
        &self,
        plan: &SearchPlan<'_>,
        doc_id: DocId,
        text_score: f64,
    ) -> Result<Candidate> {
        let score = if plan.modifies_scores {
            self.score_parts(doc_id, text_score, plan.modifiers)?
                .total()?
        } else {
            crate::query::checked_score(text_score)?
        };
        self.candidate(plan, doc_id, score)
    }

    /// Returns `doc_id` as a candidate with everything that [`SearchPlan::order`] compares.
    fn candidate(&self, plan: &SearchPlan<'_>, doc_id: DocId, score: f64) -> Result<Candidate> {
        if doc_id.as_u32() >= self.header.doc_count {
            return Err(SiltError::InvalidFormat(format!(
                "doc_id {} out of bounds",
                doc_id.as_u32()
            )));
        }
        let distance = match &plan.distances {
            Some(distances) => distances.rounded(doc_id)?,
            None => None,
        };
        // No two places on Earth are far enough apart for the conversion to fail.
        let distance = distance.and_then(|meters| u32::try_from(meters).ok());
        Ok(Candidate {
            doc_id,
            distance: distance.unwrap_or(Candidate::NO_DISTANCE),
            score,
        })
    }

    /// Puts the pinned documents in front of `organic`. Returns whether each document is pinned.
    fn apply_pinning(
        &self,
        query: &Query,
        organic: Vec<Candidate>,
        expanded_groups: &[ExpandedGroup],
        modifiers: &ScoreModifiers<'_>,
        prepared_filters: Option<&PreparedFilters>,
    ) -> Result<Vec<(Candidate, bool)>> {
        let mut pinned_ids = BTreeSet::new();
        let mut pinned = Vec::new();
        for &external_id in &query.pin {
            if modifiers.rules.excluded_external_ids.contains(&external_id)
                || !pinned_ids.insert(external_id)
            {
                continue;
            }
            let Some((doc_id, _)) = self.lookup_external_id(external_id)? else {
                continue;
            };
            let accepted = query.pin_ignore_filters
                || match prepared_filters {
                    Some(filters) => self.doc_passes_filters(doc_id, filters)?,
                    None => false,
                };
            if accepted {
                pinned.push(doc_id);
            }
        }

        let mut page = Vec::with_capacity(organic.len().saturating_add(pinned.len()));
        if !pinned.is_empty() {
            let pinned_docs = pinned.iter().map(|doc_id| doc_id.as_u32()).collect();
            let hits = if expanded_groups.is_empty() {
                Vec::new()
            } else {
                let cursors = self.build_group_cursors(expanded_groups)?;
                score_bitmap_docs(
                    cursors,
                    &pinned_docs,
                    self,
                    false,
                    &mut WandStats::default(),
                )?
            };
            for doc_id in pinned {
                let hit = hits.iter().find(|hit| hit.doc_id == doc_id);
                let text_score = hit.map_or(0.0, |hit| hit.score);
                let candidate = Candidate {
                    doc_id,
                    distance: Candidate::NO_DISTANCE,
                    score: self.score_parts(doc_id, text_score, modifiers)?.total()?,
                };
                page.push((candidate, true));
            }
        }
        for candidate in organic {
            if pinned_ids.is_empty()
                || !pinned_ids.contains(&self.read_external_id(candidate.doc_id)?)
            {
                page.push((candidate, false));
            }
        }
        Ok(page)
    }

    /// Turns the documents of a page into hits, explaining their scores if the query asks for it.
    fn describe_hits(
        &self,
        query: &Query,
        page: &[(Candidate, bool)],
        text_plan: &ResolvedTextPlan,
        modifiers: &ScoreModifiers<'_>,
    ) -> Result<Vec<SearchHit>> {
        let wants_details = query.explain || query.get_ranking_info;
        let mut text_hits = HashMap::new();
        if wants_details && !page.is_empty() && !text_plan.expanded_groups.is_empty() {
            let docs = page.iter().map(|(cand, _)| cand.doc_id.as_u32()).collect();
            let cursors = self.build_group_cursors(&text_plan.expanded_groups)?;
            let explained =
                score_bitmap_docs(cursors, &docs, self, true, &mut WandStats::default())?;
            text_hits.extend(explained.into_iter().map(|hit| (hit.doc_id, hit)));
        }

        let mut hits = Vec::with_capacity(page.len());
        for &(candidate, pinned) in page {
            let Candidate { doc_id, score, .. } = candidate;
            let mut hit = SearchHit {
                doc_id,
                external_id: self.read_external_id(doc_id)?,
                score,
                pinned,
                explain: None,
                ranking_info: None,
                fields: None,
                highlights: None,
                highlight_result: None,
                snippet_result: None,
            };
            if wants_details {
                let (text_score, terms) = text_hits
                    .remove(&doc_id)
                    .map_or_else(Default::default, |hit| (hit.score, hit.terms));
                let parts = self.score_parts(doc_id, text_score, modifiers)?;
                if query.get_ranking_info {
                    let mut info = build_ranking_info(
                        &text_plan.active_tokens,
                        &terms,
                        parts.optional_filter_matches,
                        pinned,
                        parts.rule_boost,
                        score,
                    );
                    if query.has_geo_params() {
                        attach_geo_ranking_info(&mut info, query, self.read_geo_point(doc_id)?);
                    }
                    hit.ranking_info = Some(info);
                }
                hit.explain = query.explain.then_some(ScoreExplain {
                    text_score: parts.text,
                    business_boost: parts.business,
                    affinity_boost: parts.affinity,
                    optional_filter_boost: parts.optional_filter,
                    rule_boost: parts.rule_boost,
                    rule_penalty: parts.rule_penalty,
                    total: score,
                    terms,
                });
            }
            hits.push(hit);
        }
        Ok(hits)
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
                let pbytes = item.posting_bytes(postings_sec)?;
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
                    if matches!(item.source, TermSource::Split(_)) {
                        last_rarity.for_unit_scores()
                    } else {
                        last_rarity
                    },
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

    /// Resolves all filters of `query`, where `parsed_filters` comes from its `filters`. Returns `None` if
    /// no document can pass them.
    fn prepare_filters(
        &self,
        query: &Query,
        parsed_filters: Option<FilterExpr>,
    ) -> Result<Option<PreparedFilters>> {
        let mut facet_allowed: Option<RoaringBitmap> = None;
        let mut column_tests = Vec::new();
        let facets_sec = self.facets_section_slice()?;

        for (field, predicate) in &query.filter {
            let values: Cow<'_, [i64]> = match predicate {
                FilterPredicate::In(values) => Cow::Borrowed(values),
                FilterPredicate::InStrings(labels) => {
                    let Some(ids) = self.facet_label_to_id.get(field) else {
                        return Ok(None);
                    };
                    labels
                        .iter()
                        .filter_map(|label| ids.get(label))
                        .copied()
                        .collect()
                }
                FilterPredicate::Range(range) => {
                    let Some(&col) = self.fast_columns.get(field) else {
                        return Ok(None);
                    };
                    let tests = ColumnTest::of_range(range, col.kind);
                    column_tests.extend(tests.map(|test| (col, test)));
                    continue;
                }
            };
            let Some(&field_id) = self.facet_name_to_id.get(field) else {
                return Ok(None);
            };
            let mut with_value = RoaringBitmap::new();
            for &value in values.iter() {
                if let Some(docs) = self.facet_store.get_bitmap(facets_sec, field_id, value)? {
                    with_value |= docs;
                }
            }
            if let Some(allowed) = &facet_allowed {
                with_value &= allowed;
            }
            if with_value.is_empty() {
                return Ok(None);
            }
            facet_allowed = Some(with_value);
        }

        let filter_expr = query.filter_expr.clone().into_iter().chain(parsed_filters);
        let filter_expr = FilterExpr::and_all(filter_expr.collect());
        let geo_filter = match self.prepare_geo_filter(query) {
            GeoFilterPlan::Unfiltered => None,
            GeoFilterPlan::Unsatisfiable => return Ok(None),
            GeoFilterPlan::Filter(f) => Some(f),
        };

        Ok(Some(PreparedFilters {
            facet_allowed,
            column_tests,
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
                        grown: Cell::new(RadiusFilter::new(center, min_radius_meters)),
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
        if !self.passes_tests(doc_id, &filters.column_tests)? {
            return Ok(false);
        }
        if let Some(ref expr) = filters.filter_expr
            && !self.doc_matches_filter_expr(doc_id, expr)?
        {
            return Ok(false);
        }
        if let Some(ref gf) = filters.geo_filter
            && !self
                .read_geo_point(doc_id)?
                .is_some_and(|point| gf.contains(point))
        {
            return Ok(false);
        }
        Ok(true)
    }

    fn read_geo_point(&self, doc_id: DocId) -> Result<Option<GeoPoint>> {
        self.geo_points()?
            .map_or(Ok(None), |points| points.get(doc_id))
    }

    fn geo_points(&self) -> Result<Option<GeoPoints<'_>>> {
        let Some((lat, lng)) = self.geo_columns else {
            return Ok(None);
        };
        let bytes = self.backing.as_bytes();
        Ok(Some(GeoPoints {
            lat: lat.range.slice(bytes)?.as_chunks().0,
            lng: lng.range.slice(bytes)?.as_chunks().0,
        }))
    }

    fn filter_bitmap_by_geo(
        &self,
        source: &RoaringBitmap,
        filter: &PreparedGeoFilter,
    ) -> Result<RoaringBitmap> {
        let (Some((lat_col, lng_col)), Some(points)) = (self.geo_columns, self.geo_points()?)
        else {
            return Ok(RoaringBitmap::new());
        };
        // Most areas are small compared to the index, so the columns alone rule out most documents.
        let bounds = filter
            .bounds()
            .filter(|_| self.prefers_column_scan(source.len()));
        let source = if let Some(bounds) = bounds {
            let tests = [
                (lat_col, ColumnTest::F64(ValueTest::Within(bounds.lat))),
                (lng_col, ColumnTest::F64(ValueTest::Within(bounds.lng))),
            ];
            Cow::Owned(self.filter_by_columns(Some(source), &tests)?)
        } else {
            Cow::Borrowed(source)
        };
        match filter {
            PreparedGeoFilter::Radius(circle) => filter_docs(&source, |raw_id| {
                Ok(points
                    .get(DocId(raw_id))?
                    .is_some_and(|point| circle.contains(point)))
            }),
            PreparedGeoFilter::Shapes { .. } => filter_docs(&source, |raw_id| {
                Ok(points
                    .get(DocId(raw_id))?
                    .is_some_and(|point| filter.contains(point)))
            }),
            PreparedGeoFilter::MinimumRadius {
                center,
                min_radius_meters,
                target_k,
                grown,
            } => {
                let origin = GeoOrigin::new(*center);
                let mut nearest = NearestDistances::new(*target_k);
                visit_docs(&source, |raw_id| {
                    if let Some(point) = points.get(DocId(raw_id))? {
                        nearest.push(origin.distance_u64(point));
                    }
                    Ok(())
                })?;
                let circle = RadiusFilter::new(*center, nearest.radius_from(*min_radius_meters));
                grown.set(circle);
                self.filter_bitmap_by_geo(&source, &PreparedGeoFilter::Radius(circle))
            }
        }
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
                for child in positive_non_numeric.into_iter().chain(negated_children) {
                    let next = self.eval_filter_expr_scoped(child, current.as_ref().or(scope))?;
                    if next.is_empty() {
                        return Ok(next);
                    }
                    current = Some(next);
                }
                if !numeric_children.is_empty() {
                    let scope = current.as_ref().or(scope);
                    return self.filter_by_clauses(&numeric_children, scope);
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
            FilterExpr::Numeric { .. } | FilterExpr::NumericRange { .. } => {
                self.filter_by_clauses(&[expr], scope)
            }
        }
    }

    /// Returns the documents of `scope` that pass all `clauses`, each of which is on a number.
    fn filter_by_clauses(
        &self,
        clauses: &[&FilterExpr],
        scope: Option<&RoaringBitmap>,
    ) -> Result<RoaringBitmap> {
        let mut tests: Vec<(RuntimeFastColumn, ColumnTest)> = Vec::with_capacity(clauses.len());
        for (field, range) in clauses.iter().filter_map(|expr| expr.as_numeric_range()) {
            let Some(&col) = self.fast_columns.get(field) else {
                return Ok(RoaringBitmap::new());
            };
            for test in ColumnTest::of_predicate(&range, col.kind) {
                // `price > 10 AND price < 20` is one condition, which saves reading the column twice.
                let merged = tests.iter_mut().find_map(|(other, earlier)| {
                    let merged = earlier.merge(test).filter(|_| other.range == col.range)?;
                    *earlier = merged;
                    Some(())
                });
                if merged.is_none() {
                    tests.push((col, test));
                }
            }
        }
        self.filter_by_columns(scope, &tests)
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
            FilterExpr::Numeric { .. } | FilterExpr::NumericRange { .. } => {
                let condition = expr
                    .as_numeric_range()
                    .and_then(|(field, range)| Some((self.fast_columns.get(field)?, range)));
                let Some((&col, range)) = condition else {
                    return Ok(false);
                };
                let value = self.read_number(col, doc_id)?;
                Ok(ColumnTest::of_predicate(&range, col.kind).all(|test| test.accepts(value)))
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
            if let Some((doc_id, earlier)) = self.lookup_external_id(ext_id)? {
                bm.insert(doc_id.as_u32());
                bm.extend(earlier.iter().map(|id| id.as_u32()));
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
            let raw = self.read_number(boost.col, doc_id)?.as_f64();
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

    fn lookup_external_id(&self, external_id: i64) -> Result<Option<(DocId, &[DocId])>> {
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
                    std::cmp::Ordering::Equal => return Ok(Some((DocId(mid), &[]))),
                    std::cmp::Ordering::Less => lo = mid.saturating_add(1),
                    std::cmp::Ordering::Greater => hi = mid,
                }
            }
            return Ok(None);
        }

        let map = (self.external_id_fallback).get_or_try_init(|| self.map_external_ids())?;
        Ok(map.last.get(&external_id).map(|&last| {
            (
                last,
                map.earlier.get(&external_id).map_or_default(Vec::as_slice),
            )
        }))
    }

    /// Returns the document of every external ID, for an index whose IDs are not in ascending order.
    fn map_external_ids(&self) -> Result<ExternalIds> {
        let mut map = ExternalIds {
            last: HashMap::with_capacity(to_index(self.header.doc_count)),
            earlier: HashMap::new(),
        };
        for doc_id in (0..self.header.doc_count).map(DocId) {
            let id = self.read_external_id(doc_id)?;
            if let Some(previous) = map.last.insert(id, doc_id) {
                map.earlier.entry(id).or_default().push(previous);
            }
        }
        Ok(map)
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
            let bytes = to_index(doc_count.div_ceil(64)).saturating_mul(8);
            scratch.dense_bits.clear();
            scratch.dense_bits.resize(bytes, 0);
        }

        let mut group_bm = RoaringBitmap::new();
        let mut short_lists: Vec<u32> = Vec::new();
        // 得点は一致種別ごとに異なるが、候補の収集では共通の転置リストを一度だけ読む。
        // 分割語は同じ仮の ID を持っていても転置リストが異なる。
        let lists = entries.chunk_by(|a, b| {
            a.matched.term_id == b.matched.term_id
                && !matches!(a.source, TermSource::Split(_))
                && !matches!(b.source, TermSource::Split(_))
        });
        for list in lists {
            let Some((item, rest)) = list.split_first() else {
                continue;
            };
            let field_mask = rest
                .iter()
                .fold(item.field_mask, |mask, other| mask | other.field_mask);
            let posting_bytes = item.posting_bytes(postings_sec)?;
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
                    field_mask,
                    &mut scratch.raw_deltas,
                    &mut scratch.mask_scratch,
                    &mut scratch.doc_ids,
                )?;
                prev_last = Some(header.last_doc_id);
                if dense && scratch.doc_ids.len() >= DENSE_COLLECT_BATCH_DOCS {
                    set_bits(&mut scratch.dense_bits, &scratch.doc_ids)?;
                    scratch.doc_ids.clear();
                }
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

    /// Returns `true` when scanning a whole numeric column beats reading it for `docs` documents only.
    fn prefers_column_scan(&self, docs: u64) -> bool {
        docs.saturating_mul(COLUMN_SCAN_DOCS_PER_HIT) >= u64::from(self.header.doc_count)
    }

    /// Returns one set bit per document, ready to be narrowed by [`ColumnTest::retain`].
    fn all_docs_bits(&self) -> Vec<u8> {
        let bytes = usize::try_from(self.header.doc_count.div_ceil(8)).unwrap_or(0);
        vec![u8::MAX; bytes]
    }

    /// Returns the documents of `scope`, or of the whole index without one, that pass all `tests`.
    fn filter_by_columns(
        &self,
        scope: Option<&RoaringBitmap>,
        tests: &[(RuntimeFastColumn, ColumnTest)],
    ) -> Result<RoaringBitmap> {
        let bytes = self.backing.as_bytes();
        if let Some(scope) = scope
            && !self.prefers_column_scan(scope.len())
        {
            let mut docs = Cow::Borrowed(scope);
            for (col, test) in tests {
                docs = Cow::Owned(test.select(col.range.slice(bytes)?, &docs)?);
            }
            return Ok(docs.into_owned());
        }
        let mut bits = self.all_docs_bits();
        for (col, test) in tests {
            test.retain(col.range.slice(bytes)?, &mut bits);
        }
        let mut docs = RoaringBitmap::from_lsb0_bytes(0, &bits);
        if let Some(scope) = scope {
            docs &= scope;
        }
        Ok(docs)
    }

    fn passes_tests(
        &self,
        doc_id: DocId,
        tests: &[(RuntimeFastColumn, ColumnTest)],
    ) -> Result<bool> {
        for &(col, test) in tests {
            if !test.accepts(self.read_number(col, doc_id)?) {
                return Ok(false);
            }
        }
        Ok(true)
    }

    /// Calls `visit` with every document of `docs` and its value in `col`, in document order.
    ///
    /// Like [`ColumnTest::retain`], resolves the value type once per column.
    fn for_each_value(
        &self,
        col: RuntimeFastColumn,
        docs: &RoaringBitmap,
        mut visit: impl FnMut(DocId, f64),
    ) -> Result<()> {
        let column = col.range.slice(self.backing.as_bytes())?;
        match col.kind {
            FastFieldKind::I64 => visit_elements(column, docs, |doc_id, raw| {
                visit(doc_id, i64_to_f64(i64::from_le_bytes(raw)));
            }),
            FastFieldKind::U32 => visit_elements(column, docs, |doc_id, raw| {
                visit(doc_id, f64::from(u32::from_le_bytes(raw)));
            }),
            FastFieldKind::F32 => visit_elements(column, docs, |doc_id, raw| {
                visit(doc_id, f64::from(f32::from_le_bytes(raw)));
            }),
            FastFieldKind::F64 => visit_elements(column, docs, |doc_id, raw| {
                visit(doc_id, f64::from_le_bytes(raw));
            }),
        }
    }

    fn summarize(&self, matched: &RoaringBitmap, query: &Query) -> Result<MatchSummary> {
        Ok(MatchSummary {
            total_hits: matched.len(),
            facets: self.compute_facets(
                matched,
                &query.facets,
                query.facet_limit,
                query.facet_query.as_deref(),
                query.sort_facet_values_by,
            )?,
            facets_stats: self.compute_facets_stats(matched, &query.facet_stats)?,
            rating_facets: self.compute_rating_facets(matched, &query.rating_facets)?,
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
        ordinals.count(matched, values).map(Some)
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
        let mut norm_label = String::new();

        for field_name in requested {
            if out.contains_key(field_name) {
                continue;
            }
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
                        match label {
                            Some(label) => normalize_into(label, &mut norm_label),
                            None => normalize_into(&entry.value_key.to_string(), &mut norm_label),
                        }
                        if !norm_label.contains(needle) {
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
                self.for_each_value(col, matched, |_, value| {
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
                self.facet_store.count_ratings(
                    facets_sec,
                    field_id,
                    self.doc_count(),
                    matched,
                    &mut counts,
                )?;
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

            self.for_each_value(col, matched, |_, value| {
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

    /// Returns the first `top_k` of `matched` in sort order, and those tied with the last one as far
    /// as scores are not needed to tell.
    fn first_in_sort_order(
        &self,
        plan: &SearchPlan<'_>,
        matched: &RoaringBitmap,
        top_k: usize,
    ) -> Result<RoaringBitmap> {
        let selection =
            self.select_top_k_by_fast_sort(plan.query, matched, plan.sorts, top_k, true)?;
        let doc_ids = selection.chosen.iter().chain(&selection.tied);
        Ok(doc_ids.map(|doc_id| doc_id.as_u32()).collect())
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

    /// Prepares comparing candidates by the sort clauses.
    fn candidate_order(&self, resolved_sorts: &[ResolvedSort]) -> Result<CandidateOrder<'_>> {
        let clauses = match resolved_sorts {
            // Better scores come first anyway if nothing else decides.
            [first @ .., ResolvedSort::Score(SortOrder::Desc)] => first,
            all => all,
        };
        let clauses = clauses.iter().map(|sort| {
            Ok(match *sort {
                ResolvedSort::Score(order) => (SortValue::Score, order),
                ResolvedSort::FastField(col, order) => {
                    (SortValue::Column(self.column_values(col)?), order)
                }
                ResolvedSort::GeoDistance(order) => (SortValue::Distance, order),
            })
        });
        Ok(CandidateOrder(clauses.collect::<Result<_>>()?))
    }

    fn column_values(&self, col: RuntimeFastColumn) -> Result<ColumnValues<'_>> {
        let column = col.range.slice(self.backing.as_bytes())?;
        Ok(ColumnValues::new(col.kind, column))
    }

    /// Prepares measuring how far documents are from the center of `query`.
    fn distances<'a>(&'a self, query: &'a Query) -> Result<Distances<'a>> {
        Ok(Distances {
            points: self.geo_points()?,
            origin: query.around_lat_lng.map(GeoOrigin::new),
            precision: query.around_precision.as_ref(),
            default_precision: AroundPrecision::default(),
        })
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
                let at_cut = step.chosen.split_off(step.last_tie);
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
        Ok(selection)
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
                let distances = self.distances(query)?;
                select_top_k(matched, top_k, collect_ties, |raw_id| {
                    let doc_id = DocId(raw_id);
                    // Documents without a location come last in both directions.
                    let Some(distance) = distances.rounded(doc_id)? else {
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

    fn read_number(&self, col: RuntimeFastColumn, doc_id: DocId) -> Result<Number> {
        if doc_id.as_u32() >= self.header.doc_count {
            return Err(SiltError::InvalidFormat(format!(
                "doc_id {} out of bounds",
                doc_id.as_u32()
            )));
        }
        let slice = col.range.slice(self.backing.as_bytes())?;
        let elem = usize::try_from(col.kind.element_size()).unwrap_or(8);
        let offset = doc_id
            .as_usize()
            .checked_mul(elem)
            .ok_or_else(|| SiltError::InvalidFormat("fast field offset overflow".to_owned()))?;
        Ok(match col.kind {
            FastFieldKind::I64 => read_i64_le(slice, offset)?.into(),
            FastFieldKind::U32 => read_u32_le(slice, offset)?.into(),
            FastFieldKind::F32 => f64::from(read_f32_le(slice, offset)?).into(),
            FastFieldKind::F64 => f64::from_bits(read_u64_le(slice, offset)?).into(),
        })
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
        // With a `k1` of 0, the division gives exactly 1. In another order, rounding errors would put
        // documents with the same score in an order.
        Ok(idf * ((weighted_tf * (k1 + 1.0)) / (weighted_tf + k1)))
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
                // A stored field can have this name itself, such as a column with a path.
                includes.insert(item.clone());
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
                includes.insert(attr_part.to_owned(), words);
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

/// Orders `matches` by term, and keeps the closest one of each.
fn keep_closest(matches: &mut Vec<VocabMatch>) {
    matches.sort_by(|a, b| {
        let by_decay = b.kind.decay().total_cmp(&a.kind.decay());
        a.term_id.cmp(&b.term_id).then(by_decay)
    });
    matches.dedup_by_key(|matched| matched.term_id);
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
        let mut partial = PartialMatches {
            exact_only: group.exact_only,
            only_whole_words: !group.allow_prefix,
            ..PartialMatches::default()
        };
        for item in &group.terms {
            match &item.source {
                TermSource::Token => {}
                // The joined token itself tells what to highlight, like a prefix does.
                TermSource::Joined => continue,
                TermSource::Split(word) => {
                    partial.split.push(SplitMatch {
                        parts: word.parts.clone(),
                        is_open: word.is_open,
                    });
                    continue;
                }
            }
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
                MatchKind::Exact
                | MatchKind::Spacing
                | MatchKind::Typo1
                | MatchKind::Typo2
                | MatchKind::Synonym => {}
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
        let joined = group.joined.iter().map(|word| JoinedMatch {
            text: word.text.clone(),
            allow_prefix: word.options.allow_prefix,
            is_inside: word.is_inside,
        });
        partial.joined = joined.collect();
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
        MatchKind::Exact
        | MatchKind::Spacing
        | MatchKind::Prefix
        | MatchKind::Synonym
        | MatchKind::Infix => allowed_field_mask,
    }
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

/// Returns the numbers of typos to try one after the other. `None` leaves the number to the length of
/// each word.
const fn typo_caps(mode: TypoToleranceMode) -> &'static [Option<usize>] {
    match mode {
        TypoToleranceMode::True => &[None],
        TypoToleranceMode::False => &[Some(0)],
        TypoToleranceMode::Min => &[Some(0), Some(1), Some(2)],
        TypoToleranceMode::Strict => &[Some(0), Some(2)],
    }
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
    /// The first documents in sort order, with ties broken by document id. A selection by several
    /// clauses does not sort them.
    chosen: Vec<DocId>,
    /// Where in `chosen` the documents start that sort equal to the last one.
    last_tie: usize,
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
    visit_docs(matched, |raw_id| {
        let entry = (key(raw_id)?, raw_id);
        if worst.is_some_and(|bound| entry >= bound) {
            best_rejected = best_rejected.min(entry.0);
            return Ok(());
        }
        kept.push(entry);
        if kept.len() >= trim_len {
            let (_, bound, _) = kept.select_nth_unstable(top_k);
            best_rejected = best_rejected.min(bound.0);
            worst = Some(*bound);
            kept.truncate(top_k);
        }
        Ok(())
    })?;
    kept.sort_unstable();
    if let Some(&(rejected, _)) = kept.get(top_k) {
        best_rejected = best_rejected.min(rejected);
    }
    kept.truncate(top_k);

    let last_key = kept.last().map(|&(key, _)| key);
    let last_tie = kept.partition_point(|&(key, _)| Some(key) < last_key);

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
        last_tie,
        tied,
    })
}

/// Sets the bit of every document in the ascending `doc_ids`. The length of `bits` has to be a multiple
/// of eight.
fn set_bits(bits: &mut [u8], doc_ids: &[u32]) -> Result<()> {
    let out_of_bounds =
        |doc_id| SiltError::InvalidFormat(format!("posting doc_id {doc_id} out of bounds"));
    let (Some(&first), Some(&last)) = (doc_ids.first(), doc_ids.last()) else {
        return Ok(());
    };
    let span = to_index(last.saturating_sub(first));
    if span / DENSE_LIST_DOC_GAP >= doc_ids.len() {
        for &doc_id in doc_ids {
            let slot = bits
                .get_mut(to_index(doc_id >> 3))
                .ok_or_else(|| out_of_bounds(doc_id))?;
            *slot |= 1_u8 << (doc_id & 7);
        }
        return Ok(());
    }
    // Close documents share words. Gathering their bits first avoids waiting for the word that was
    // just written.
    let (words, _) = bits.as_chunks_mut::<8>();
    let mut set = |doc_id: u32, gathered: u64| {
        let word = words
            .get_mut(to_index(doc_id >> 6))
            .ok_or_else(|| out_of_bounds(doc_id))?;
        *word = (u64::from_le_bytes(*word) | gathered).to_le_bytes();
        Ok(())
    };
    let mut gathered = 0_u64;
    let mut previous = first;
    for &doc_id in doc_ids {
        if doc_id >> 6 != previous >> 6 {
            set(previous, gathered)?;
            gathered = 0;
        }
        gathered |= 1_u64 << (doc_id & 63);
        previous = doc_id;
    }
    set(previous, gathered)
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

/// Returns how many of the first organic candidates the response can depend on.
fn organic_window(query: &Query) -> usize {
    // Diversity moves candidates back by an amount that depends on the ones behind them.
    let wanted = if query.diversity.is_some() {
        usize::MAX
    } else {
        query.offset.saturating_add(query.limit)
    };
    match query.candidate_limit {
        0 => wanted,
        limit => wanted.min(limit),
    }
}

/// Returns how many of the `total_hits` matches have to be retrieved to find those that end up first.
fn retrieval_top_k(plan: &SearchPlan<'_>, total_hits: u64) -> usize {
    let candidates = match plan.query.candidate_limit {
        _ if !plan.modifies_scores => organic_window(plan.query),
        0 => usize::MAX,
        limit => limit,
    };
    candidates.min(usize::try_from(total_hits).unwrap_or(usize::MAX))
}

/// Returns whether the first `top_k` matches are all there are.
fn selects_all(top_k: usize, summary: &MatchSummary) -> bool {
    usize::try_from(summary.total_hits).is_ok_and(|total_hits| total_hits <= top_k)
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

fn parse_metadata(bytes: &[u8], header: &FileHeader) -> Result<IndexMetadata> {
    if compute_schema_hash(bytes) != header.schema_hash {
        return Err(SiltError::InvalidFormat(
            "metadata schema_hash mismatch".to_owned(),
        ));
    }
    let metadata: IndexMetadata = serde_json::from_slice(bytes)
        .map_err(|err| SiltError::InvalidFormat(format!("invalid metadata JSON: {err}")))?;
    validate_metadata(&metadata)?;
    Ok(metadata)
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
) -> Option<(RuntimeFastColumn, RuntimeFastColumn)> {
    let column = |name| {
        let found: Option<&RuntimeFastColumn> = columns.get(name);
        found.copied().filter(|col| col.kind == FastFieldKind::F64)
    };
    column(GEO_LAT_COLUMN).zip(column(GEO_LNG_COLUMN))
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

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn set_bits_marks_dense_and_sparse_lists() {
        for gap in [1_u32, 2, 3, 5, 9, 70] {
            for len in [0_u32, 1, 2, 63, 64, 65, 200] {
                let doc_ids: Vec<u32> = (0..len).map(|idx| 7 + idx * gap + idx % gap).collect();
                let last = doc_ids.last().copied().unwrap_or(0);
                let mut bits = vec![0_u8; to_index(last / 64 + 1) * 8];
                set_bits(&mut bits, &doc_ids).unwrap();
                let found = RoaringBitmap::from_lsb0_bytes(0, &bits);
                assert_eq!(found.iter().collect::<Vec<_>>(), doc_ids);

                let short = bits.len() - 8;
                let fits = doc_ids.is_empty();
                assert_eq!(set_bits(&mut bits[..short], &doc_ids).is_ok(), fits);
            }
        }
    }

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

    #[test]
    fn earlier_attempts_remember_a_limited_amount_of_documents() {
        // Two sets of this size are slightly too large.
        let mut docs = RoaringBitmap::new();
        docs.insert_range(..u32::try_from(EarlierAttempts::MAX_TOKEN_DOCS_BYTES * 4).unwrap());
        let mut attempts = EarlierAttempts::default();
        let ask_for = |attempts: &mut EarlierAttempts<'static>, text| {
            let mut looked_up = false;
            let token = TokenKey {
                text,
                exact_only: true,
                options: NO_EXPANSION,
                neighbors: Neighbors::default(),
                field_mask: u16::MAX,
            };
            let found = attempts.docs_of(token, || {
                looked_up = true;
                Ok(docs.clone())
            });
            assert_eq!(found.unwrap().len(), docs.len());
            looked_up
        };
        assert!(ask_for(&mut attempts, "a"));
        assert!(ask_for(&mut attempts, "b"));
        assert!(!ask_for(&mut attempts, "a"));
        assert!(ask_for(&mut attempts, "b"), "remembered too much");

        // The next slice does not ask for "a", which makes room for "b".
        attempts.next_slice();
        assert!(ask_for(&mut attempts, "b"));
        attempts.next_slice();
        assert!(ask_for(&mut attempts, "b"));
        assert!(!ask_for(&mut attempts, "b"));
    }
}
