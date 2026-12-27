#![forbid(unsafe_code)]
//! Brute-force Reference Engine (verification oracle) without compression or WAND pruning.
//!
//! Scans every document and vocabulary term linearly to produce ground-truth hits, BM25F +
//! Top-K merchandising scores, facet counts, and `explain` breakdowns for differential testing.

use std::cmp::Ordering;
use std::collections::{BTreeMap, BTreeSet, HashMap, HashSet};

use crate::error::Result;
use crate::filter::{
    FilterExpr, FilterValue, NumericOp, OptionalFilterGroup, parse_algolia_filters,
};
use crate::format::RenderingContent;
use crate::geo::{
    AroundPrecision, AroundRadius, GeoPoint, compute_minimum_around_radius_cutoff,
    haversine_distance_u64,
};
use crate::infix::{InfixScripts, infix_span, is_kana_infix_token, is_kanji_infix_token};
use crate::language::{apply_stop_word_removal, expand_plural_and_variant_forms};
pub use crate::merchandising::{BoostNorm, MerchandisingRule as ReferenceRule, RuleAction};
use crate::merchandising::{
    EvaluatedRules, apply_organic_diversity, evaluate_rules_with_options, parse_affinity_entries,
};
use crate::parts::starts_with_word;
use crate::positions::{MAX_PHRASE_COUNT, has_consecutive_phrase};
use crate::query::{
    FacetBucket, FacetSortOrder, FacetStats, FilterPredicate, MatchKind, Query, QueryType,
    RankingInfo, RatingFacetSpec, RemoveWordsIfNoResults, ScoreExplain, SearchHit, SearchResponse,
    SortOrder, SortSpec, TermExplain, TypoToleranceMode, attach_geo_ranking_info,
    build_ranking_info, generate_query_id, relevancy_score_threshold,
};
use crate::spacing::{
    MAX_OPEN_PART_POSTINGS, MAX_OPEN_PART_TERMS, MIN_OPEN_PART_CHARS, cuts, joined_words,
    may_be_longer,
};
use crate::synth::SyntheticItem;
use crate::text::{
    DEFAULT_MIN_WORD_SIZE_1_TYPO, DEFAULT_MIN_WORD_SIZE_2_TYPOS, ParsedAdvancedQuery,
    QueryTokenSpec, damerau_levenshtein_within, is_kanji_char, is_single_kanji,
    max_typo_distance_with_thresholds, normalize_text, parse_advanced_query, plain_query_tokens,
    tokenize_document_field, tokenize_query,
};
use crate::types::{DocId, FieldId, Number, u64_to_f64};

/// Default BM25F `k1` term saturation parameter (`docs/query-spec.md`).
pub const DEFAULT_BM25_K1: f64 = 1.2;

/// Default BM25F `b` field-length normalization parameter (`docs/query-spec.md`).
pub const DEFAULT_BM25_B: f64 = 0.75;

/// Text field definition for [`ReferenceSchema`].
#[derive(Debug, Clone, PartialEq)]
pub struct ReferenceTextField {
    /// Strong field identifier.
    pub id: FieldId,
    /// Human-readable field name.
    pub name: String,
    /// Relative BM25F field weight.
    pub weight: f64,
    /// Whether substrings can match inside normalized ASCII terms in this field.
    pub ascii_substring: bool,
}

/// Schema and ranking parameters for [`ReferenceEngine`].
#[derive(Debug, Clone, PartialEq)]
#[expect(
    clippy::struct_excessive_bools,
    reason = "each flag mirrors one independent optional part of an index"
)]
pub struct ReferenceSchema {
    /// Searchable text fields with BM25F weights.
    pub text_fields: Vec<ReferenceTextField>,
    /// Boost normalization mode per Fast Field (defaults to [`BoostNorm::Log1p`]).
    pub fast_field_norms: BTreeMap<String, BoostNorm>,
    /// BM25F `k1` parameter.
    pub bm25_k1: f64,
    /// BM25F `b` parameter.
    pub bm25_b: f64,
    /// Normalized synonym map (`term -> synonyms`).
    pub synonyms: BTreeMap<String, Vec<String>>,
    /// Configured merchandising rules.
    pub rules: Vec<ReferenceRule>,
    /// Optional default attribute name used by `Query::distinct`.
    pub attribute_for_distinct: Option<String>,
    /// Optional `renderingContent` metadata (`facetOrdering`).
    pub rendering_content: Option<RenderingContent>,
    /// Enable matching inside kana compounds (`MatchKind::Infix`).
    pub kana_infix: bool,
    /// Enable matching inside ASCII words (`MatchKind::Infix`).
    pub ascii_infix: bool,
    /// Enable matching inside kanji compounds (`MatchKind::Infix`).
    pub kanji_infix: bool,
    /// Find words that documents have as several words (`MatchKind::Spacing`), as an index with positions
    /// does.
    pub store_positions: bool,
}

impl ReferenceSchema {
    /// Returns the default EC catalog schema matching `docker/examples/schema.toml` and [`SyntheticItem`].
    #[must_use]
    pub fn default_ec_catalog() -> Self {
        let mut synonyms = BTreeMap::new();
        synonyms.insert(normalize_text("まぐかっぷ"), vec![normalize_text("かっぷ")]);
        synonyms.insert(
            normalize_text("ノートパソコン"),
            vec![normalize_text("ラップトップ"), normalize_text("macbook")],
        );

        let mut fast_field_norms = BTreeMap::new();
        fast_field_norms.insert("freshness".to_owned(), BoostNorm::Linear);

        Self {
            text_fields: vec![
                ReferenceTextField {
                    id: FieldId(0),
                    name: "title".to_owned(),
                    weight: 3.0,
                    ascii_substring: false,
                },
                ReferenceTextField {
                    id: FieldId(1),
                    name: "brand_name".to_owned(),
                    weight: 2.0,
                    ascii_substring: false,
                },
                ReferenceTextField {
                    id: FieldId(2),
                    name: "description".to_owned(),
                    weight: 1.0,
                    ascii_substring: false,
                },
            ],
            fast_field_norms,
            bm25_k1: DEFAULT_BM25_K1,
            bm25_b: DEFAULT_BM25_B,
            synonyms,
            rules: Vec::new(),
            attribute_for_distinct: None,
            rendering_content: None,
            kana_infix: true,
            ascii_infix: true,
            kanji_infix: true,
            store_positions: false,
        }
    }
}

/// Uncompressed input document ingested by [`ReferenceEngine`].
#[derive(Debug, Clone, PartialEq)]
pub struct ReferenceDocument {
    /// Internal zero-based document identifier.
    pub doc_id: DocId,
    /// External primary key.
    pub external_id: i64,
    /// Raw text per [`FieldId`].
    pub text_fields: BTreeMap<FieldId, String>,
    /// Categorical integer facet values (`field_name -> i64`).
    pub facet_fields: BTreeMap<String, i64>,
    /// Categorical string / `string[]` facet values (`field_name -> labels`).
    pub string_facets: BTreeMap<String, Vec<String>>,
    /// Numeric fast field values, as integers for `i64` and `u32` columns.
    pub fast_fields: BTreeMap<String, Number>,
    /// Optional geographic coordinate (`_geoloc`).
    pub geo: Option<GeoPoint>,
}

impl ReferenceDocument {
    /// Converts a [`SyntheticItem`] into a [`ReferenceDocument`] matching [`ReferenceSchema::default_ec_catalog`].
    #[must_use]
    pub fn from_synthetic(item: &SyntheticItem) -> Self {
        let mut text_fields = BTreeMap::new();
        text_fields.insert(FieldId(0), item.title.clone());
        text_fields.insert(FieldId(1), item.brand_name.clone());
        text_fields.insert(FieldId(2), item.description.clone());

        let mut facet_fields = BTreeMap::new();
        facet_fields.insert("category_id".to_owned(), i64::from(item.category_id));
        facet_fields.insert("brand_id".to_owned(), i64::from(item.brand_id));
        facet_fields.insert("color_id".to_owned(), i64::from(item.color_id));
        facet_fields.insert("condition_id".to_owned(), i64::from(item.condition_id));

        let mut fast_fields = BTreeMap::new();
        fast_fields.insert("price_yen".to_owned(), item.price_yen.into());
        fast_fields.insert("sales_30d".to_owned(), f64::from(item.sales_30d).into());
        fast_fields.insert("freshness".to_owned(), f64::from(item.freshness).into());
        fast_fields.insert("rating_x10".to_owned(), item.rating_x10.into());

        Self {
            doc_id: item.doc_id,
            external_id: item.external_id,
            text_fields,
            facet_fields,
            string_facets: BTreeMap::new(),
            fast_fields,
            geo: None,
        }
    }
}

/// Pre-tokenized internal representation of a document inside [`ReferenceEngine`].
#[derive(Debug, Clone)]
struct IndexedDoc {
    doc_id: DocId,
    external_id: i64,
    field_term_freqs: BTreeMap<FieldId, HashMap<String, u32>>,
    field_term_positions: BTreeMap<FieldId, HashMap<String, Vec<u32>>>,
    field_lengths: BTreeMap<FieldId, u32>,
    facet_fields: BTreeMap<String, i64>,
    string_facets: BTreeMap<String, Vec<String>>,
    fast_fields: BTreeMap<String, Number>,
    geo: Option<GeoPoint>,
}

/// Expanded vocabulary match for a single query token.
#[derive(Debug, Clone)]
struct ExpandedTerm {
    term: String,
    kind: MatchKind,
    /// Document frequency that counts for the score.
    counted_df: u32,
    field_mask: u16,
    /// Frequencies per document and field of a token that documents have as several words, which is not
    /// a term of the vocabulary.
    split_tfs: Option<HashMap<(DocId, FieldId), u32>>,
}

/// Expanded token group with required/optional status.
#[derive(Debug, Clone)]
struct ReferenceTokenGroup {
    query_term: String,
    candidates: Vec<ExpandedTerm>,
    required: bool,
}

/// Stage 4 text candidate before Top-K merchandising re-ranking.
#[derive(Debug, Clone)]
struct TextCandidate {
    doc_idx: usize,
    doc_id: DocId,
    text_score: f64,
    term_explains: Vec<TermExplain>,
}

/// What a query matches, before anything but the text gives scores.
struct ReferenceMatches {
    active_tokens: Vec<String>,
    groups: Vec<ReferenceTokenGroup>,
    candidates: Vec<TextCandidate>,
    /// Meters that `minimum_around_radius` has grown to, if it decided about the candidates.
    grown_radius: Option<u64>,
}

impl ReferenceMatches {
    const fn nothing(active_tokens: Vec<String>) -> Self {
        Self {
            active_tokens,
            groups: Vec::new(),
            candidates: Vec::new(),
            grown_radius: None,
        }
    }
}

/// Scored candidate after Stage 5 merchandising re-ranking.
#[derive(Debug, Clone)]
struct ScoredCandidate {
    doc_idx: usize,
    doc_id: DocId,
    external_id: i64,
    score: f64,
    explain: Option<ScoreExplain>,
    ranking_info: Option<RankingInfo>,
}

/// Identity and score of a document while it is being ordered.
#[derive(Debug, Clone, Copy)]
struct RankKey {
    doc_idx: usize,
    doc_id: DocId,
    score: f64,
}

impl TextCandidate {
    const fn rank_key(&self) -> RankKey {
        RankKey {
            doc_idx: self.doc_idx,
            doc_id: self.doc_id,
            score: self.text_score,
        }
    }
}

impl ScoredCandidate {
    const fn rank_key(&self) -> RankKey {
        RankKey {
            doc_idx: self.doc_idx,
            doc_id: self.doc_id,
            score: self.score,
        }
    }
}

/// Feature toggles for [`ReferenceEngine::search_with_options`], enabling stage-by-stage
/// differential testing across M1 (exact BM25F), M2 (typo/prefix/facets), and M3 (full).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct ReferenceSearchOptions {
    /// Enable trailing-token prefix matching (`MatchKind::Prefix`).
    pub enable_prefix: bool,
    /// Enable staged Damerau-Levenshtein typo tolerance (`MatchKind::Typo1` / `Typo2`).
    pub enable_typo: bool,
    /// Enable configured synonym expansion (`MatchKind::Synonym`).
    pub enable_synonyms: bool,
}

impl Default for ReferenceSearchOptions {
    fn default() -> Self {
        Self {
            enable_prefix: true,
            enable_typo: true,
            enable_synonyms: true,
        }
    }
}

impl ReferenceSearchOptions {
    /// Exact-match BM25F mode matching M1 core index semantics.
    #[must_use]
    pub const fn exact_bm25f() -> Self {
        Self {
            enable_prefix: false,
            enable_typo: false,
            enable_synonyms: false,
        }
    }

    /// M2 mode: exact + trailing-token prefix + staged Damerau-Levenshtein typo tolerance
    /// (synonyms are introduced in M3).
    #[must_use]
    pub const fn m2_speed_typo_facets() -> Self {
        Self {
            enable_prefix: true,
            enable_typo: true,
            enable_synonyms: false,
        }
    }
}

/// Brute-force, uncompressed, unpruned search engine serving as the differential test oracle.
#[derive(Debug, Clone)]
pub struct ReferenceEngine {
    schema: ReferenceSchema,
    docs: Vec<IndexedDoc>,
    external_to_idx: HashMap<i64, usize>,
    avg_field_lengths: BTreeMap<FieldId, f64>,
    doc_freqs: BTreeMap<String, u32>,
    substring_fields: BTreeMap<String, u16>,
    string_facet_dicts: BTreeMap<String, Vec<String>>,
    string_facet_label_to_id: BTreeMap<String, HashMap<String, i64>>,
}

impl ReferenceEngine {
    /// Builds a [`ReferenceEngine`] from a schema and an iterator of [`ReferenceDocument`]s.
    #[must_use]
    pub fn new(
        schema: ReferenceSchema,
        documents: impl IntoIterator<Item = ReferenceDocument>,
    ) -> Self {
        let mut docs = Vec::new();
        let mut external_to_idx = HashMap::new();
        let mut field_len_totals: BTreeMap<FieldId, u64> = BTreeMap::new();
        let mut doc_freqs: BTreeMap<String, u32> = BTreeMap::new();
        let mut substring_fields = BTreeMap::new();
        let mut string_vocab: BTreeMap<String, BTreeSet<String>> = BTreeMap::new();

        for doc in documents {
            for (field, labels) in &doc.string_facets {
                let set = string_vocab.entry(field.clone()).or_default();
                for label in labels {
                    set.insert(label.clone());
                }
            }
            let mut field_term_freqs = BTreeMap::new();
            let mut field_term_positions = BTreeMap::new();
            let mut field_lengths = BTreeMap::new();
            let mut doc_unique_terms = HashSet::new();

            for field in &schema.text_fields {
                let raw = doc.text_fields.get(&field.id).map_or("", String::as_str);
                let text = tokenize_document_field(raw);
                let len = text.length;
                field_lengths.insert(field.id, len);
                let total_entry = field_len_totals.entry(field.id).or_insert(0);
                *total_entry = total_entry.saturating_add(u64::from(len));

                let mut tf_map: HashMap<String, u32> = HashMap::new();
                let mut pos_map: HashMap<String, Vec<u32>> = HashMap::new();
                for (token, pos) in text.tokens {
                    if field.ascii_substring && field.weight > 0.0 && token.is_ascii() {
                        let mask = 1_u16.checked_shl(u32::from(field.id.as_u16())).unwrap_or(0);
                        *substring_fields.entry(token.clone()).or_insert(0) |= mask;
                    }
                    let count = tf_map.entry(token.clone()).or_insert(0);
                    *count = count.saturating_add(1);
                    let pos_list = pos_map.entry(token.clone()).or_default();
                    if pos_list.last().copied() != Some(pos) {
                        pos_list.push(pos);
                    }
                    doc_unique_terms.insert(token);
                }
                field_term_freqs.insert(field.id, tf_map);
                field_term_positions.insert(field.id, pos_map);
            }

            for term in doc_unique_terms {
                let df = doc_freqs.entry(term).or_insert(0);
                *df = df.saturating_add(1);
            }

            let idx = docs.len();
            external_to_idx.insert(doc.external_id, idx);
            docs.push(IndexedDoc {
                doc_id: doc.doc_id,
                external_id: doc.external_id,
                field_term_freqs,
                field_term_positions,
                field_lengths,
                facet_fields: doc.facet_fields,
                string_facets: doc.string_facets,
                fast_fields: doc.fast_fields,
                geo: doc.geo.filter(|pt| pt.is_valid()),
            });
        }

        let mut string_facet_dicts = BTreeMap::new();
        let mut string_facet_label_to_id = BTreeMap::new();
        for (field, labels) in string_vocab {
            let list: Vec<String> = labels.into_iter().collect();
            let mut label_map = HashMap::with_capacity(list.len());
            for (idx, label) in list.iter().enumerate() {
                if let Ok(id_i64) = i64::try_from(idx) {
                    label_map.insert(label.clone(), id_i64);
                }
            }
            string_facet_dicts.insert(field.clone(), list);
            string_facet_label_to_id.insert(field, label_map);
        }

        let doc_count_f64 = u64_to_f64(u64::try_from(docs.len()).unwrap_or(u64::MAX)).max(1.0);
        let mut avg_field_lengths = BTreeMap::new();
        for field in &schema.text_fields {
            let total = field_len_totals.get(&field.id).copied().unwrap_or(0);
            avg_field_lengths.insert(field.id, u64_to_f64(total) / doc_count_f64);
        }

        Self {
            schema,
            docs,
            external_to_idx,
            avg_field_lengths,
            doc_freqs,
            substring_fields,
            string_facet_dicts,
            string_facet_label_to_id,
        }
    }

    /// Returns the number of indexed documents.
    #[must_use]
    pub const fn doc_count(&self) -> usize {
        self.docs.len()
    }

    /// Returns the number of unique normalized terms in the vocabulary.
    #[must_use]
    pub fn vocab_size(&self) -> usize {
        self.doc_freqs.len()
    }

    /// Executes a [`Query`] using brute-force scanning over all documents and vocabulary terms.
    ///
    /// # Errors
    /// Returns [`crate::SiltError::InvalidQuery`] if query validation fails.
    pub fn search(&self, query: &Query) -> Result<SearchResponse> {
        self.search_with_options(query, ReferenceSearchOptions::default())
    }

    /// Executes a [`Query`] with explicit feature toggles (e.g., exact-only BM25F for M1).
    ///
    /// # Errors
    /// Returns [`crate::SiltError::InvalidQuery`] if query validation fails.
    pub fn search_with_options(
        &self,
        query: &Query,
        options: ReferenceSearchOptions,
    ) -> Result<SearchResponse> {
        query.validate()?;

        let parsed_query = parse_reference_query_tokens(query);
        let rules = self.evaluate_rules(query);
        let affinities = parse_affinity_entries(&query.affinity)?;
        let combined_expr = build_combined_filter_expr(query)?;

        let distinct_target = query.resolve_distinct(self.schema.attribute_for_distinct.as_deref());

        let ReferenceMatches {
            active_tokens,
            groups: expanded_groups,
            candidates: mut text_candidates,
            grown_radius,
        } = self.collect_reference_candidates(
            query,
            &parsed_query,
            options,
            &rules,
            combined_expr.as_ref(),
        );

        let applied_relevancy_strictness = apply_reference_relevancy_strictness(
            query,
            !active_tokens.is_empty(),
            &mut text_candidates,
        );

        let mut facet_counts = init_facet_counts(&query.facets);
        let stats_wants_all = query.facet_stats.iter().any(|f| f == "*");
        let stats_requested: BTreeSet<&str> =
            query.facet_stats.iter().map(String::as_str).collect();
        let mut stats_acc: BTreeMap<String, (f64, f64, f64, u64)> = BTreeMap::new();
        let mut rating_acc = init_rating_acc(&query.rating_facets);

        if distinct_target.is_none() {
            self.accumulate_all_for_candidates(
                query,
                &text_candidates,
                stats_wants_all,
                &stats_requested,
                &mut facet_counts,
                &mut stats_acc,
                &mut rating_acc,
            );
        }

        let (total_hits, mut organic) =
            if let Some((distinct_field, distinct_max)) = distinct_target {
                let ranked = self.rerank_candidates(
                    query,
                    &active_tokens,
                    text_candidates,
                    &affinities,
                    &rules,
                )?;
                self.deduplicate_candidates(
                    query,
                    ranked,
                    distinct_field,
                    distinct_max,
                    stats_wants_all,
                    &stats_requested,
                    &mut facet_counts,
                    &mut stats_acc,
                    &mut rating_acc,
                )
            } else {
                self.rank_standard_candidates(
                    query,
                    &active_tokens,
                    text_candidates,
                    &affinities,
                    &rules,
                )?
            };

        if let Some(div) = &query.diversity {
            organic = apply_organic_diversity(organic, div, |cand| {
                Ok(self.docs.get(cand.doc_idx).and_then(|doc| {
                    lookup_reference_facet_value(doc, &div.field, &self.string_facet_label_to_id)
                }))
            })?;
        }

        let combined = self.apply_pinning(
            query,
            organic,
            &rules,
            &active_tokens,
            &expanded_groups,
            &affinities,
            combined_expr.as_ref(),
            grown_radius,
        )?;
        self.finalize_reference_response(
            query,
            combined,
            total_hits,
            facet_counts,
            stats_acc,
            rating_acc,
            rules,
            applied_relevancy_strictness,
        )
    }

    #[expect(
        clippy::too_many_arguments,
        reason = "finalizes reference SearchResponse from paginated hits, facet accumulators, and evaluated rules"
    )]
    fn finalize_reference_response(
        &self,
        query: &Query,
        combined: Vec<SearchHit>,
        total_hits: u64,
        facet_counts: BTreeMap<String, BTreeMap<i64, u64>>,
        stats_acc: BTreeMap<String, (f64, f64, f64, u64)>,
        rating_acc: BTreeMap<String, Vec<u64>>,
        rules: EvaluatedRules,
        applied_relevancy_strictness: Option<u32>,
    ) -> Result<SearchResponse> {
        let hits: Vec<SearchHit> = combined
            .into_iter()
            .skip(query.offset)
            .take(query.limit)
            .collect();
        let query_id = if query.click_analytics {
            Some(generate_query_id()?)
        } else {
            None
        };

        Ok(SearchResponse {
            hits,
            total_hits,
            facets: finalize_facets(
                facet_counts,
                &self.string_facet_dicts,
                query.facet_limit,
                query.facet_query.as_deref(),
                query.sort_facet_values_by,
            ),
            facets_stats: finalize_facets_stats(stats_acc),
            rating_facets: finalize_rating_facets(rating_acc),
            rendering_content: self.schema.rendering_content.clone(),
            user_data: rules.user_data,
            applied_rules: rules.applied_rules,
            query_id,
            applied_relevancy_strictness,
            log_record: None,
        }
        .with_log_record(query))
    }

    #[expect(
        clippy::too_many_arguments,
        reason = "accumulates facets, facet_stats, and rating_facets in a single scan over matched candidates"
    )]
    fn accumulate_all_for_candidates(
        &self,
        query: &Query,
        text_candidates: &[TextCandidate],
        stats_wants_all: bool,
        stats_requested: &BTreeSet<&str>,
        facet_counts: &mut BTreeMap<String, BTreeMap<i64, u64>>,
        stats_acc: &mut BTreeMap<String, (f64, f64, f64, u64)>,
        rating_acc: &mut BTreeMap<String, Vec<u64>>,
    ) {
        for cand in text_candidates {
            if let Some(doc) = self.docs.get(cand.doc_idx) {
                accumulate_facets(doc, &self.string_facet_label_to_id, facet_counts);
                if !query.facet_stats.is_empty() {
                    accumulate_facets_stats(doc, stats_wants_all, stats_requested, stats_acc);
                }
                if !query.rating_facets.is_empty() {
                    accumulate_rating_facets(doc, &query.rating_facets, rating_acc);
                }
            }
        }
    }

    fn evaluate_rules(&self, query: &Query) -> EvaluatedRules {
        evaluate_rules_with_options(
            &self.schema.rules,
            &normalize_text(&query.q),
            &query.exclude,
            query.enable_rules,
            &query.rule_contexts,
        )
    }

    fn rank_standard_candidates(
        &self,
        query: &Query,
        active_tokens: &[String],
        mut text_candidates: Vec<TextCandidate>,
        affinities: &[(&str, i64, f64)],
        rules: &EvaluatedRules,
    ) -> Result<(u64, Vec<ScoredCandidate>)> {
        let total = u64::try_from(text_candidates.len()).unwrap_or(u64::MAX);
        let sorts = effective_reference_sorts(query);
        let limit = if query.candidate_limit == 0 {
            usize::MAX
        } else {
            query.candidate_limit
        };
        // Unless a stored value or a distance comes first, the best text matches are the candidates,
        // and boosts only reorder those.
        if sorts.first().is_none_or(|spec| spec.field == "_score") {
            text_candidates.sort_by(|a, b| {
                compare_in_sort_order(&self.docs, query, a.rank_key(), b.rank_key(), &sorts)
            });
            text_candidates.truncate(limit);
        }
        let mut organic =
            self.rerank_candidates(query, active_tokens, text_candidates, affinities, rules)?;
        organic.truncate(limit);
        Ok((total, organic))
    }

    #[expect(
        clippy::too_many_arguments,
        reason = "distinct deduplication updates facets and facets_stats accumulators over kept docs"
    )]
    fn deduplicate_candidates(
        &self,
        query: &Query,
        ranked: Vec<ScoredCandidate>,
        distinct_field: &str,
        distinct_max: usize,
        stats_wants_all: bool,
        stats_requested: &BTreeSet<&str>,
        facet_counts: &mut BTreeMap<String, BTreeMap<i64, u64>>,
        stats_acc: &mut BTreeMap<String, (f64, f64, f64, u64)>,
        rating_acc: &mut BTreeMap<String, Vec<u64>>,
    ) -> (u64, Vec<ScoredCandidate>) {
        let mut deduped = Vec::with_capacity(ranked.len());
        let mut counts: HashMap<DistinctGroupKey, usize> = HashMap::new();
        for cand in ranked {
            if let Some(doc) = self.docs.get(cand.doc_idx) {
                if let Some(key) = lookup_reference_distinct_key(
                    doc,
                    distinct_field,
                    &self.string_facet_label_to_id,
                ) {
                    let count = counts.entry(key).or_insert(0);
                    if *count >= distinct_max {
                        continue;
                    }
                    *count = count.saturating_add(1);
                }
                accumulate_facets(doc, &self.string_facet_label_to_id, facet_counts);
                if !query.facet_stats.is_empty() {
                    accumulate_facets_stats(doc, stats_wants_all, stats_requested, stats_acc);
                }
                if !query.rating_facets.is_empty() {
                    accumulate_rating_facets(doc, &query.rating_facets, rating_acc);
                }
                deduped.push(cand);
            }
        }
        let total = u64::try_from(deduped.len()).unwrap_or(u64::MAX);
        if query.candidate_limit > 0 && deduped.len() > query.candidate_limit {
            deduped.truncate(query.candidate_limit);
        }
        (total, deduped)
    }

    fn rerank_candidates(
        &self,
        query: &Query,
        active_tokens: &[String],
        text_candidates: Vec<TextCandidate>,
        affinities: &[(&str, i64, f64)],
        rules: &EvaluatedRules,
    ) -> Result<Vec<ScoredCandidate>> {
        let mut organic = Vec::with_capacity(text_candidates.len());
        for cand in text_candidates {
            let Some(doc) = self.docs.get(cand.doc_idx) else {
                continue;
            };
            let business_boost = self.compute_business_boost(doc, &query.boost);
            let affinity_boost = compute_affinity_boost(doc, affinities);
            let (optional_filter_boost, optional_filter_matches) =
                compute_optional_filter_boost_and_count(
                    doc,
                    &query.optional_filters,
                    query.sum_or_filters_scores,
                );
            let rule_boost = rules
                .rule_boosts
                .get(&doc.external_id)
                .copied()
                .unwrap_or(0.0);
            let rule_penalty = rules
                .rule_penalties
                .get(&doc.external_id)
                .copied()
                .unwrap_or(0.0);
            let total = crate::query::checked_score(
                cand.text_score
                    + business_boost
                    + affinity_boost
                    + optional_filter_boost
                    + rule_boost
                    - rule_penalty,
            )?;

            let ranking_info = query.get_ranking_info.then(|| {
                let mut ri = build_ranking_info(
                    active_tokens,
                    &cand.term_explains,
                    optional_filter_matches,
                    false,
                    rule_boost,
                    total,
                );
                attach_geo_ranking_info(&mut ri, query, doc.geo);
                ri
            });
            let explain = query.explain.then_some(ScoreExplain {
                text_score: cand.text_score,
                business_boost,
                affinity_boost,
                optional_filter_boost,
                rule_boost,
                rule_penalty,
                total,
                terms: cand.term_explains,
            });
            organic.push(ScoredCandidate {
                doc_idx: cand.doc_idx,
                doc_id: cand.doc_id,
                external_id: doc.external_id,
                score: total,
                explain,
                ranking_info,
            });
        }
        let sorts = effective_reference_sorts(query);
        organic.sort_by(|a, b| {
            compare_in_sort_order(&self.docs, query, a.rank_key(), b.rank_key(), &sorts)
        });
        Ok(organic)
    }

    fn resolve_field_masks(&self, query: &Query) -> (u16, u16) {
        let allowed = match &query.restrict_searchable_attributes {
            None => u16::MAX,
            Some(attrs) if attrs.iter().any(|a| a == "*") => u16::MAX,
            Some(attrs) => {
                let mut mask = 0_u16;
                for tf in &self.schema.text_fields {
                    if attrs.iter().any(|a| a == &tf.name) {
                        mask |= 1_u16 << tf.id.as_u16();
                    }
                }
                mask
            }
        };
        let mut disable_typo = 0_u16;
        if !query.disable_typo_tolerance_on_attributes.is_empty() {
            for tf in &self.schema.text_fields {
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

    fn collect_reference_candidates(
        &self,
        query: &Query,
        parsed: &ParsedAdvancedQuery,
        options: ReferenceSearchOptions,
        rules: &EvaluatedRules,
        combined_expr: Option<&FilterExpr>,
    ) -> ReferenceMatches {
        let (allowed_field_mask, disable_typo_field_mask) = self.resolve_field_masks(query);
        let query_tokens = &parsed.positive_tokens;
        if query_tokens.is_empty() {
            let mut candidates = Vec::new();
            for (doc_idx, doc) in self.docs.iter().enumerate() {
                if rules.excluded_external_ids.contains(&doc.external_id)
                    || !matches_filters(doc, query, combined_expr)
                    || doc_matches_query_exclusions(
                        doc,
                        &parsed.excluded_tokens,
                        &parsed.excluded_phrases,
                        allowed_field_mask,
                    )
                {
                    continue;
                }
                candidates.push(TextCandidate {
                    doc_idx,
                    doc_id: doc.doc_id,
                    text_score: 0.0,
                    term_explains: Vec::new(),
                });
            }
            let grown_radius =
                self.apply_minimum_around_radius_to_candidates(query, &mut candidates);
            return ReferenceMatches {
                candidates,
                grown_radius,
                ..ReferenceMatches::nothing(Vec::new())
            };
        }

        let all_active_strings: Vec<String> = query_tokens.iter().map(|t| t.text.clone()).collect();
        if allowed_field_mask == 0 {
            return ReferenceMatches::nothing(all_active_strings);
        }

        let mut optional_set = HashSet::new();
        for raw in &query.optional_words {
            for tok in tokenize_query(raw) {
                optional_set.insert(tok);
            }
        }

        let use_and = query.uses_and_matching();
        let slices = build_ref_fallback_slices(
            query_tokens.len(),
            use_and,
            query.remove_words_if_no_results,
        );
        let caps: &[Option<usize>] = match query.typo_tolerance {
            TypoToleranceMode::True => &[None],
            TypoToleranceMode::False => &[Some(0)],
            TypoToleranceMode::Min => &[Some(0), Some(1), Some(2)],
            TypoToleranceMode::Strict => &[Some(0), Some(2)],
        };
        let want_term_details = query.explain || query.get_ranking_info;

        for (start, end, force_all_optional) in slices {
            let active = query_tokens.get(start..end).unwrap_or(&[]);
            if active.is_empty() {
                continue;
            }
            for &cap in caps {
                let groups = self.expand_query_groups_configured(
                    query,
                    active,
                    options,
                    cap,
                    allowed_field_mask,
                    disable_typo_field_mask,
                    &optional_set,
                    force_all_optional,
                );
                let need_term_details = want_term_details
                    || (query.typo_tolerance == TypoToleranceMode::Strict && cap != Some(0));
                let (mut candidates, grown_radius) = self.scan_candidates_for_groups(
                    query,
                    &groups,
                    parsed,
                    allowed_field_mask,
                    rules,
                    combined_expr,
                    need_term_details,
                );
                if candidates.is_empty() {
                    continue;
                }
                if query.typo_tolerance == TypoToleranceMode::Strict && cap != Some(0) {
                    retain_strict_min_typos(&mut candidates, want_term_details);
                }
                if !candidates.is_empty() {
                    return ReferenceMatches {
                        active_tokens: active.iter().map(|t| t.text.clone()).collect(),
                        groups,
                        candidates,
                        grown_radius,
                    };
                }
            }
        }

        ReferenceMatches::nothing(all_active_strings)
    }

    #[expect(
        clippy::too_many_arguments,
        reason = "reference scan combines groups, advanced phrases/exclusions, field mask, rules, and filters"
    )]
    fn scan_candidates_for_groups(
        &self,
        query: &Query,
        groups: &[ReferenceTokenGroup],
        parsed: &ParsedAdvancedQuery,
        allowed_field_mask: u16,
        rules: &EvaluatedRules,
        combined_expr: Option<&FilterExpr>,
        need_term_details: bool,
    ) -> (Vec<TextCandidate>, Option<u64>) {
        let mut candidates = Vec::new();
        for (doc_idx, doc) in self.docs.iter().enumerate() {
            if rules.excluded_external_ids.contains(&doc.external_id)
                || !matches_filters(doc, query, combined_expr)
                || doc_matches_query_exclusions(
                    doc,
                    &parsed.excluded_tokens,
                    &parsed.excluded_phrases,
                    allowed_field_mask,
                )
            {
                continue;
            }
            if !parsed.phrases.is_empty()
                && !parsed
                    .phrases
                    .iter()
                    .all(|phrase| doc_matches_phrase(doc, phrase, allowed_field_mask))
            {
                continue;
            }
            if let Some((text_score, term_explains)) =
                self.score_text(doc, groups, need_term_details)
            {
                candidates.push(TextCandidate {
                    doc_idx,
                    doc_id: doc.doc_id,
                    text_score,
                    term_explains,
                });
            }
        }
        let grown_radius = self.apply_minimum_around_radius_to_candidates(query, &mut candidates);
        (candidates, grown_radius)
    }

    /// Keeps the candidates within the radius that `minimum_around_radius` grows to, and returns it. Does
    /// nothing if another geo filter comes first.
    fn apply_minimum_around_radius_to_candidates(
        &self,
        query: &Query,
        candidates: &mut Vec<TextCandidate>,
    ) -> Option<u64> {
        if !query.inside_bounding_box.is_empty() || !query.inside_polygon.is_empty() {
            return None;
        }
        let (Some(center), None, Some(min_radius)) = (
            query.around_lat_lng,
            query.around_radius,
            query.minimum_around_radius,
        ) else {
            return None;
        };
        let mut distances = Vec::with_capacity(candidates.len());
        for cand in candidates.iter() {
            if let Some(pt) = self.docs.get(cand.doc_idx).and_then(|d| d.geo) {
                distances.push(haversine_distance_u64(center, pt));
            }
        }
        let cutoff =
            compute_minimum_around_radius_cutoff(&mut distances, min_radius, query.limit.max(1));
        candidates.retain(|cand| {
            self.docs
                .get(cand.doc_idx)
                .and_then(|d| d.geo)
                .is_some_and(|pt| haversine_distance_u64(center, pt) <= cutoff)
        });
        Some(cutoff)
    }

    #[expect(
        clippy::too_many_arguments,
        reason = "reference expansion mirrors Index::expand_query_groups_configured"
    )]
    fn expand_query_groups_configured(
        &self,
        query: &Query,
        query_tokens: &[QueryTokenSpec],
        options: ReferenceSearchOptions,
        typo_cap: Option<usize>,
        allowed_field_mask: u16,
        disable_typo_field_mask: u16,
        optional_set: &HashSet<String>,
        force_all_optional: bool,
    ) -> Vec<ReferenceTokenGroup> {
        let min_1 = query
            .min_word_size_for_1_typo
            .unwrap_or(DEFAULT_MIN_WORD_SIZE_1_TYPO);
        let min_2 = query
            .min_word_size_for_2_typos
            .unwrap_or(DEFAULT_MIN_WORD_SIZE_2_TYPOS);
        let plural_langs = query.ignore_plurals.resolve(&query.query_languages);
        let ignores_spacing =
            options.enable_typo && query.typo_tolerance != TypoToleranceMode::False;
        let matches_start_at = |position: usize, token: &str| {
            let is_trailing = position.saturating_add(1) == query_tokens.len();
            let inside_kanji =
                is_single_kanji(token) || (self.schema.kanji_infix && is_kanji_infix_token(token));
            let inside_kana = self.schema.kana_infix && is_kana_infix_token(token);
            options.enable_prefix
                && match query.query_type {
                    QueryType::PrefixLast => is_trailing || inside_kana || inside_kanji,
                    QueryType::PrefixAll => true,
                    QueryType::PrefixNone => inside_kanji,
                }
        };

        query_tokens
            .iter()
            .enumerate()
            .map(|(idx, token_spec)| {
                let token = &token_spec.text;
                let allow_prefix = !token_spec.exact_only && matches_start_at(idx, token);
                let mut joined = Vec::new();
                if ignores_spacing {
                    for word in joined_words(query_tokens, idx) {
                        let allow_prefix =
                            may_be_longer(&word.text) && matches_start_at(word.last, &word.text);
                        joined.push((word.text, allow_prefix));
                    }
                }
                let base_typo = if token_spec.exact_only
                    || !options.enable_typo
                    || query.typo_tolerance == TypoToleranceMode::False
                {
                    0
                } else {
                    max_typo_distance_with_thresholds(token.chars().count(), min_1, min_2)
                };
                let max_dist = typo_cap.map_or(base_typo, |cap| base_typo.min(cap));
                let enable_syns =
                    !token_spec.exact_only && options.enable_synonyms && query.enable_synonyms;
                let synonyms = if enable_syns {
                    self.synonyms_of_runs(query_tokens, idx)
                } else {
                    Vec::new()
                };
                let extra_variants = if !token_spec.exact_only && plural_langs.any() {
                    expand_plural_and_variant_forms(token, plural_langs)
                } else {
                    Vec::new()
                };
                let required = !force_all_optional
                    && (token_spec.from_phrase || !optional_set.contains(token.as_str()));
                let candidates = self.expand_query_token(
                    token_spec,
                    allow_prefix,
                    max_dist,
                    enable_syns,
                    InfixScripts {
                        kana: self.schema.kana_infix && !token_spec.exact_only,
                        ascii: self.schema.ascii_infix && !token_spec.exact_only,
                        kanji: self.schema.kanji_infix && !token_spec.exact_only,
                    },
                    &extra_variants,
                    &joined,
                    &synonyms,
                    ignores_spacing && !token_spec.exact_only && self.schema.store_positions,
                    allowed_field_mask,
                    disable_typo_field_mask,
                );
                ReferenceTokenGroup {
                    query_term: token.clone(),
                    candidates,
                    required,
                }
            })
            .collect()
    }

    #[expect(
        clippy::too_many_arguments,
        reason = "reference token expansion mirrors automaton expansion with exact language variants and field masks"
    )]
    fn expand_query_token(
        &self,
        token_spec: &QueryTokenSpec,
        allow_prefix: bool,
        max_dist: usize,
        enable_synonyms: bool,
        infix_scripts: InfixScripts,
        extra_exact_variants: &[String],
        joined: &[(String, bool)],
        run_synonyms: &[String],
        may_be_split: bool,
        allowed_field_mask: u16,
        disable_typo_field_mask: u16,
    ) -> Vec<ExpandedTerm> {
        let token = token_spec.text.as_str();
        let mut best_by_term: BTreeMap<String, MatchKind> = BTreeMap::new();

        for variant in extra_exact_variants {
            if self.doc_freqs.contains_key(variant) {
                update_best_match(&mut best_by_term, variant, MatchKind::Exact);
            }
        }

        for vocab_term in self.doc_freqs.keys() {
            let candidate_kind = if vocab_term == token {
                Some(MatchKind::Exact)
            } else if !token_spec.exact_only && starts_with_word(vocab_term, token, allow_prefix) {
                Some(MatchKind::Prefix)
            } else if max_dist > 0 {
                match damerau_levenshtein_within(token, vocab_term, max_dist) {
                    Some(1) => Some(MatchKind::Typo1),
                    Some(2) => Some(MatchKind::Typo2),
                    _ => None,
                }
            } else {
                None
            };

            if let Some(kind) = candidate_kind {
                update_best_match(&mut best_by_term, vocab_term, kind);
            }
        }

        let mut synonyms = BTreeSet::new();
        if enable_synonyms && let Some(syns) = self.schema.synonyms.get(token) {
            for syn in syns {
                if self.doc_freqs.contains_key(syn) {
                    synonyms.insert(syn.clone());
                    update_best_match(&mut best_by_term, syn, MatchKind::Synonym);
                }
            }
        }

        if allow_prefix && is_single_kanji(token) {
            self.expand_kanji_pairs(&mut best_by_term, token);
        }
        if infix_scripts.match_token(token) {
            self.expand_infix(&mut best_by_term, token, allow_prefix, max_dist);
        }

        for (word, allow_prefix) in joined {
            self.expand_joined(&mut best_by_term, word, *allow_prefix, infix_scripts);
        }

        for synonym in run_synonyms {
            if let [word] = tokenize_query(synonym).as_slice()
                && self.doc_freqs.contains_key(word)
            {
                synonyms.insert(word.clone());
                update_best_match(&mut best_by_term, word, MatchKind::Synonym);
            }
        }

        let mut expanded = self.scorable_matches(
            best_by_term,
            &synonyms,
            allowed_field_mask,
            disable_typo_field_mask,
        );
        if !self.substring_fields.is_empty()
            && !token_spec.exact_only
            && token.is_ascii()
            && token.len() >= 3
        {
            self.expand_substrings(&mut expanded, token, allowed_field_mask);
        }

        if may_be_split {
            expanded.extend(self.expand_split(token, allow_prefix, allowed_field_mask));
        }

        if enable_synonyms && self.schema.store_positions {
            let own = self.schema.synonyms.get(token).into_iter().flatten();
            for synonym in own.chain(run_synonyms) {
                let words = tokenize_query(synonym);
                let words: Vec<&str> = words.iter().map(String::as_str).collect();
                if words.len() > 1 {
                    let kind = MatchKind::Synonym;
                    expanded.extend(self.expand_phrase(&words, kind, false, allowed_field_mask));
                }
            }
        }

        // No term counts as rarer than a closer match. Synonyms are neither closer nor further.
        let own: Vec<(MatchKind, u32)> = expanded.iter().map(|t| (t.kind, t.counted_df)).collect();
        for item in &mut expanded {
            for &(kind, df) in &own {
                let comparable = item.kind != MatchKind::Synonym && kind != MatchKind::Synonym;
                if comparable && kind.decay() > item.kind.decay() {
                    item.counted_df = item.counted_df.max(df);
                }
            }
        }
        expanded
    }

    // Scan all terms in opted-in fields independently of the trigram dictionary.
    fn expand_substrings(&self, expanded: &mut Vec<ExpandedTerm>, token: &str, allowed: u16) {
        let mut extra = Vec::new();
        for (term, &fields) in &self.substring_fields {
            let mut mask = allowed & fields;
            if mask == 0 || !term.get(1..).is_some_and(|rest| rest.contains(token)) {
                continue;
            }
            for item in expanded.iter_mut().filter(|item| item.term == *term) {
                if item.kind.decay() >= MatchKind::Infix.decay() {
                    mask &= !item.field_mask;
                } else {
                    item.field_mask &= !mask;
                }
            }
            if mask != 0 {
                extra.push(ExpandedTerm {
                    term: term.clone(),
                    kind: MatchKind::Infix,
                    counted_df: self.doc_freqs.get(term).copied().unwrap_or(0),
                    field_mask: mask,
                    split_tfs: None,
                });
            }
        }
        expanded.retain(|item| item.field_mask != 0);
        expanded.extend(extra);
    }

    fn scorable_matches(
        &self,
        matches: BTreeMap<String, MatchKind>,
        synonyms: &BTreeSet<String>,
        allowed: u16,
        disable_typos: u16,
    ) -> Vec<ExpandedTerm> {
        let mut expanded = Vec::with_capacity(matches.len());
        for (term, kind) in matches {
            let counted_df = self.doc_freqs.get(&term).copied().unwrap_or(0);
            let typo = kind.typo_distance() > 0;
            let field_mask = if typo {
                allowed & !disable_typos
            } else {
                allowed
            };
            let alternative = (typo && allowed & disable_typos != 0 && synonyms.contains(&term))
                .then(|| term.clone());
            if field_mask != 0 {
                expanded.push(ExpandedTerm {
                    term,
                    kind,
                    counted_df,
                    field_mask,
                    split_tfs: None,
                });
            }
            if let Some(term) = alternative {
                expanded.push(ExpandedTerm {
                    term,
                    kind: MatchKind::Synonym,
                    counted_df,
                    field_mask: allowed & disable_typos,
                    split_tfs: None,
                });
            }
        }
        expanded
    }

    /// Adds the terms that `word`, a token joined with its neighbors, matches.
    fn expand_joined(
        &self,
        best_by_term: &mut BTreeMap<String, MatchKind>,
        word: &str,
        allow_prefix: bool,
        infix_scripts: InfixScripts,
    ) {
        for vocab_term in self.doc_freqs.keys() {
            if vocab_term == word {
                update_best_match(best_by_term, vocab_term, MatchKind::Spacing);
            } else if starts_with_word(vocab_term, word, allow_prefix) {
                update_best_match(best_by_term, vocab_term, MatchKind::Prefix);
            }
        }
        if allow_prefix && is_single_kanji(word) {
            self.expand_kanji_pairs(best_by_term, word);
        }
        if infix_scripts.match_token(word) {
            self.expand_infix(best_by_term, word, allow_prefix, 0);
        }
    }

    /// Adds the terms of two kanji that end with `kanji`. Longer runs have such a term as a 2-gram.
    fn expand_kanji_pairs(&self, best_by_term: &mut BTreeMap<String, MatchKind>, kanji: &str) {
        for vocab_term in self.doc_freqs.keys() {
            let mut before = vocab_term.strip_suffix(kanji).unwrap_or_default().chars();
            if before.next().is_some_and(is_kanji_char) && before.next().is_none() {
                update_best_match(best_by_term, vocab_term, MatchKind::Infix);
            }
        }
    }

    /// Looks for documents that have `parts` at consecutive positions. The last one only has to be the
    /// start of a longer term if `is_open`.
    fn expand_phrase(
        &self,
        parts: &[&str],
        kind: MatchKind,
        is_open: bool,
        allowed_field_mask: u16,
    ) -> Option<ExpandedTerm> {
        let mut tfs = HashMap::new();
        let mut docs = HashSet::new();
        for doc in &self.docs {
            for (&field_id, positions) in &doc.field_term_positions {
                let count = count_split_word(positions, parts, is_open);
                if count > 0 {
                    tfs.insert((doc.doc_id, field_id), count);
                    docs.insert(doc.doc_id);
                }
            }
        }
        (!docs.is_empty() && allowed_field_mask != 0).then(|| ExpandedTerm {
            term: parts.join(" "),
            kind,
            counted_df: u32::try_from(docs.len()).unwrap_or(u32::MAX),
            field_mask: allowed_field_mask,
            split_tfs: Some(tfs),
        })
    }

    /// Returns the synonyms of all neighboring words of `tokens` that the one at `position` belongs to.
    fn synonyms_of_runs(&self, tokens: &[QueryTokenSpec], position: usize) -> Vec<String> {
        let mut found = Vec::new();
        for (term, synonyms) in &self.schema.synonyms {
            let words = tokenize_query(term);
            if words.len() < 2 {
                continue;
            }
            for (start, run) in tokens.windows(words.len()).enumerate() {
                let is_run = run.iter().all(|token| !token.exact_only)
                    && run.iter().map(|token| &token.text).eq(&words);
                let end = start.saturating_add(words.len());
                if is_run && (start..end).contains(&position) {
                    found.extend(synonyms.iter().cloned());
                }
            }
        }
        found
    }

    /// Tries every way to split `token` into two or three parts and looks for documents that have these
    /// at consecutive positions.
    fn expand_split(
        &self,
        token: &str,
        allow_prefix: bool,
        allowed_field_mask: u16,
    ) -> Vec<ExpandedTerm> {
        let cuts = cuts(token);
        let mut ways: Vec<Vec<&str>> = Vec::new();
        for (idx, first) in cuts.iter().enumerate() {
            let head = token.get(..first.end).unwrap_or_default();
            ways.push(vec![head, token.get(first.start..).unwrap_or_default()]);
            for second in cuts.iter().skip(idx.saturating_add(1)) {
                ways.push(vec![
                    head,
                    token.get(first.start..second.end).unwrap_or_default(),
                    token.get(second.start..).unwrap_or_default(),
                ]);
            }
        }

        let mut expanded = Vec::new();
        for parts in ways {
            for is_open in [false, true] {
                if is_open && !(allow_prefix && self.can_be_open(&parts)) {
                    continue;
                }
                let kind = if is_open {
                    MatchKind::Prefix
                } else {
                    MatchKind::Spacing
                };
                expanded.extend(self.expand_phrase(&parts, kind, is_open, allowed_field_mask));
            }
        }
        expanded
    }

    /// Returns whether few enough terms start with the last of `parts` to look for all of them.
    fn can_be_open(&self, parts: &[&str]) -> bool {
        let Some(last) = parts
            .last()
            .filter(|last| last.chars().count() >= MIN_OPEN_PART_CHARS)
        else {
            return false;
        };
        let longer = (self.doc_freqs.iter())
            .filter(|(term, _)| term.starts_with(last) && term.len() > last.len());
        let (terms, postings) = longer.fold((0_usize, 0_u64), |(terms, postings), (_, &df)| {
            (
                terms.saturating_add(1),
                postings.saturating_add(u64::from(df)),
            )
        });
        terms <= MAX_OPEN_PART_TERMS && postings <= MAX_OPEN_PART_POSTINGS
    }

    /// Scans every suffix of every vocabulary term for an eligible `token`, mirroring
    /// [`crate::infix::KanaInfixDictionary::extend_matches`].
    fn expand_infix(
        &self,
        best_by_term: &mut BTreeMap<String, MatchKind>,
        token: &str,
        allow_prefix: bool,
        max_dist: usize,
    ) {
        for vocab_term in self.doc_freqs.keys() {
            if infix_span(vocab_term, token, allow_prefix).is_some() {
                update_best_match(best_by_term, vocab_term, MatchKind::Infix);
            }
        }
        if !is_kana_infix_token(token) || !best_by_term.is_empty() || max_dist == 0 {
            return;
        }
        for vocab_term in self.doc_freqs.keys() {
            for suffix in InfixScripts::KANA.suffixes(vocab_term) {
                match damerau_levenshtein_within(token, suffix, max_dist) {
                    Some(1) => update_best_match(best_by_term, vocab_term, MatchKind::Typo1),
                    Some(2) => update_best_match(best_by_term, vocab_term, MatchKind::Typo2),
                    _ => {}
                }
            }
        }
    }

    fn score_text(
        &self,
        doc: &IndexedDoc,
        expanded_groups: &[ReferenceTokenGroup],
        want_explain: bool,
    ) -> Option<(f64, Vec<TermExplain>)> {
        if expanded_groups.is_empty() {
            return Some((0.0, Vec::new()));
        }

        let has_required = expanded_groups.iter().any(|g| g.required);
        let mut total_text = 0.0_f64;
        let mut matched_any = false;
        let mut explains = Vec::new();

        for group in expanded_groups {
            let mut best: Option<TermExplain> = None;

            for expanded in &group.candidates {
                let bm25 = self.bm25f_term_masked(doc, expanded);
                if bm25 <= 0.0 {
                    continue;
                }
                let decay = expanded.kind.decay();
                let contribution = bm25 * decay;
                let is_better = (best.as_ref())
                    .is_none_or(|prev| is_better_match(&expanded.term, contribution, prev));
                if is_better {
                    best = Some(TermExplain {
                        query_term: group.query_term.clone(),
                        matched_term: expanded.term.clone(),
                        match_kind: expanded.kind,
                        decay,
                        bm25f: bm25,
                        contribution,
                    });
                }
            }

            if let Some(chosen) = best {
                matched_any = true;
                total_text += chosen.contribution;
                if want_explain {
                    explains.push(chosen);
                }
            } else if group.required {
                return None;
            }
        }

        (has_required || matched_any).then_some((total_text, explains))
    }

    fn bm25f_term_masked(&self, doc: &IndexedDoc, expanded: &ExpandedTerm) -> f64 {
        let (term, allowed_field_mask) = (expanded.term.as_str(), expanded.field_mask);
        if allowed_field_mask == 0 || expanded.counted_df == 0 {
            return 0.0;
        }

        let mut weighted_tf = 0.0_f64;
        let b = self.schema.bm25_b;

        for field in &self.schema.text_fields {
            if (allowed_field_mask & (1_u16 << field.id.as_u16())) == 0 {
                continue;
            }
            let freqs = doc.field_term_freqs.get(&field.id);
            let tf = expanded.split_tfs.as_ref().map_or_else(
                || freqs.and_then(|map| map.get(term)).copied(),
                |tfs| tfs.get(&(doc.doc_id, field.id)).copied(),
            );
            let tf = tf.unwrap_or(0);
            if tf == 0 {
                continue;
            }
            let dl = f64::from(doc.field_lengths.get(&field.id).copied().unwrap_or(0));
            let avgdl = self
                .avg_field_lengths
                .get(&field.id)
                .copied()
                .unwrap_or(0.0);
            if avgdl <= 0.0 {
                continue;
            }
            let norm = b.mul_add(dl / avgdl, 1.0 - b);
            if norm > 0.0 {
                weighted_tf += field.weight * f64::from(tf) / norm;
            }
        }

        if weighted_tf <= 0.0 {
            return 0.0;
        }

        let n = u64_to_f64(u64::try_from(self.docs.len()).unwrap_or(u64::MAX));
        let df_f64 = f64::from(expanded.counted_df);
        let idf = ((n - df_f64 + 0.5) / (df_f64 + 0.5)).ln_1p();
        let k1 = self.schema.bm25_k1;
        idf * ((weighted_tf * (k1 + 1.0)) / (weighted_tf + k1))
    }

    fn compute_business_boost(&self, doc: &IndexedDoc, boosts: &BTreeMap<String, f64>) -> f64 {
        let mut sum = 0.0_f64;
        for (field, &weight) in boosts {
            let Some(&val) = doc.fast_fields.get(field) else {
                continue;
            };
            let norm = self
                .schema
                .fast_field_norms
                .get(field)
                .copied()
                .unwrap_or(BoostNorm::Log1p);
            sum = weight.mul_add(norm.apply(val.as_f64()), sum);
        }
        sum
    }

    #[expect(
        clippy::too_many_arguments,
        reason = "reference pinning combines organic hits, rules, active tokens, expanded terms, affinities, and filters"
    )]
    fn apply_pinning(
        &self,
        query: &Query,
        organic: Vec<ScoredCandidate>,
        rules: &EvaluatedRules,
        active_tokens: &[String],
        expanded_groups: &[ReferenceTokenGroup],
        affinities: &[(&str, i64, f64)],
        combined_expr: Option<&FilterExpr>,
        grown_radius: Option<u64>,
    ) -> Result<Vec<SearchHit>> {
        let mut organic_by_ext: HashMap<i64, ScoredCandidate> =
            HashMap::with_capacity(organic.len());
        for cand in &organic {
            organic_by_ext.insert(cand.external_id, cand.clone());
        }

        let mut pinned_hits = Vec::new();
        let mut pinned_set = BTreeSet::new();
        let want_term_details = query.explain || query.get_ranking_info;

        for &pin_ext_id in &query.pin {
            if rules.excluded_external_ids.contains(&pin_ext_id) || !pinned_set.insert(pin_ext_id) {
                continue;
            }
            let Some(&doc_idx) = self.external_to_idx.get(&pin_ext_id) else {
                continue;
            };
            let Some(doc) = self.docs.get(doc_idx) else {
                continue;
            };
            if !query.pin_ignore_filters
                && !matches_filters_for_pin(doc, query, combined_expr, grown_radius)
            {
                continue;
            }

            if let Some(existing) = organic_by_ext.get(&pin_ext_id) {
                let mut ranking_info = existing.ranking_info.clone();
                if let Some(ref mut ri) = ranking_info {
                    ri.promoted = true;
                }
                pinned_hits.push(SearchHit {
                    doc_id: existing.doc_id,
                    external_id: existing.external_id,
                    score: existing.score,
                    pinned: true,
                    explain: existing.explain.clone(),
                    ranking_info,
                    fields: None,
                    highlights: None,
                    highlight_result: None,
                    snippet_result: None,
                });
            } else {
                pinned_hits.push(self.score_unranked_pinned_doc(
                    query,
                    doc,
                    rules,
                    active_tokens,
                    expanded_groups,
                    affinities,
                    want_term_details,
                )?);
            }
        }

        let mut final_hits = pinned_hits;
        for cand in organic {
            if pinned_set.contains(&cand.external_id) {
                continue;
            }
            final_hits.push(SearchHit {
                doc_id: cand.doc_id,
                external_id: cand.external_id,
                score: cand.score,
                pinned: false,
                explain: cand.explain,
                ranking_info: cand.ranking_info,
                fields: None,
                highlights: None,
                highlight_result: None,
                snippet_result: None,
            });
        }
        Ok(final_hits)
    }

    #[expect(
        clippy::too_many_arguments,
        reason = "scoring a pinned document outside organic Top-K requires query, rules, active tokens, expanded groups, and affinities"
    )]
    fn score_unranked_pinned_doc(
        &self,
        query: &Query,
        doc: &IndexedDoc,
        rules: &EvaluatedRules,
        active_tokens: &[String],
        expanded_groups: &[ReferenceTokenGroup],
        affinities: &[(&str, i64, f64)],
        want_term_details: bool,
    ) -> Result<SearchHit> {
        let (text_score, term_explains) =
            self.score_text_unconstrained(doc, expanded_groups, want_term_details);
        let business_boost = self.compute_business_boost(doc, &query.boost);
        let affinity_boost = compute_affinity_boost(doc, affinities);
        let (optional_filter_boost, optional_filter_matches) =
            compute_optional_filter_boost_and_count(
                doc,
                &query.optional_filters,
                query.sum_or_filters_scores,
            );
        let rule_boost = rules
            .rule_boosts
            .get(&doc.external_id)
            .copied()
            .unwrap_or(0.0);
        let rule_penalty = rules
            .rule_penalties
            .get(&doc.external_id)
            .copied()
            .unwrap_or(0.0);
        let total = crate::query::checked_score(
            text_score + business_boost + affinity_boost + optional_filter_boost + rule_boost
                - rule_penalty,
        )?;

        let ranking_info = query.get_ranking_info.then(|| {
            let mut ri = build_ranking_info(
                active_tokens,
                &term_explains,
                optional_filter_matches,
                true,
                rule_boost,
                total,
            );
            attach_geo_ranking_info(&mut ri, query, doc.geo);
            ri
        });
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
            doc_id: doc.doc_id,
            external_id: doc.external_id,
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

    fn score_text_unconstrained(
        &self,
        doc: &IndexedDoc,
        expanded_groups: &[ReferenceTokenGroup],
        want_explain: bool,
    ) -> (f64, Vec<TermExplain>) {
        let mut total_text = 0.0_f64;
        let mut explains = Vec::new();
        for group in expanded_groups {
            let mut best: Option<TermExplain> = None;
            for expanded in &group.candidates {
                let bm25 = self.bm25f_term_masked(doc, expanded);
                if bm25 <= 0.0 {
                    continue;
                }
                let decay = expanded.kind.decay();
                let contribution = bm25 * decay;
                let is_better = (best.as_ref())
                    .is_none_or(|prev| is_better_match(&expanded.term, contribution, prev));
                if is_better {
                    best = Some(TermExplain {
                        query_term: group.query_term.clone(),
                        matched_term: expanded.term.clone(),
                        match_kind: expanded.kind,
                        decay,
                        bm25f: bm25,
                        contribution,
                    });
                }
            }
            if let Some(chosen) = best {
                total_text += chosen.contribution;
                if want_explain {
                    explains.push(chosen);
                }
            }
        }
        (total_text, explains)
    }
}

fn apply_reference_relevancy_strictness(
    query: &Query,
    has_text_tokens: bool,
    text_candidates: &mut Vec<TextCandidate>,
) -> Option<u32> {
    let strictness = query.relevancy_strictness?;
    if !query.has_virtual_replica_sort() {
        return None;
    }
    let applied = if has_text_tokens { strictness } else { 0 };
    if applied > 0 && !text_candidates.is_empty() {
        let max_score = text_candidates
            .iter()
            .map(|c| c.text_score)
            .fold(0.0_f64, f64::max);
        let threshold = relevancy_score_threshold(max_score, applied);
        text_candidates.retain(|c| c.text_score >= threshold);
    }
    Some(applied)
}

fn parse_reference_query_tokens(query: &Query) -> ParsedAdvancedQuery {
    let mut parsed = if query.advanced_syntax {
        parse_advanced_query(&query.q)
    } else {
        ParsedAdvancedQuery {
            positive_tokens: plain_query_tokens(&query.q),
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

fn doc_matches_query_exclusions(
    doc: &IndexedDoc,
    excluded_tokens: &[String],
    excluded_phrases: &[Vec<String>],
    allowed_field_mask: u16,
) -> bool {
    if allowed_field_mask == 0 {
        return false;
    }
    for tok in excluded_tokens {
        for (field_id, tf_map) in &doc.field_term_freqs {
            if (allowed_field_mask & (1_u16 << field_id.as_u16())) != 0
                && tf_map.get(tok).copied().unwrap_or(0) > 0
            {
                return true;
            }
        }
    }
    for phrase in excluded_phrases {
        if doc_matches_phrase(doc, phrase, allowed_field_mask) {
            return true;
        }
    }
    false
}

fn doc_matches_phrase(doc: &IndexedDoc, phrase: &[String], allowed_field_mask: u16) -> bool {
    if phrase.is_empty() || allowed_field_mask == 0 {
        return false;
    }
    let mut slices: Vec<&[u32]> = Vec::with_capacity(phrase.len());
    for (field_id, pos_map) in &doc.field_term_positions {
        if (allowed_field_mask & (1_u16 << field_id.as_u16())) == 0 {
            continue;
        }
        slices.clear();
        let mut all_present = true;
        for tok in phrase {
            if let Some(pos_list) = pos_map.get(tok) {
                slices.push(pos_list.as_slice());
            } else {
                all_present = false;
                break;
            }
        }
        if all_present && has_consecutive_phrase(&slices) {
            return true;
        }
    }
    false
}

/// Returns whether `term` scores higher than `best`. If both score the same, a single term comes before
/// several words, and then the first one in alphabetical order.
fn is_better_match(term: &str, contribution: f64, best: &TermExplain) -> bool {
    let order = |term: &str| (term.contains(' '), term.to_owned());
    let is_equal = (contribution - best.contribution).abs() <= f64::EPSILON;
    contribution > best.contribution || (is_equal && order(term) < order(&best.matched_term))
}

/// Counts the positions of a field at which `parts` follow each other. The last one only has to be the
/// start of a longer term if `is_open`.
fn count_split_word(positions: &HashMap<String, Vec<u32>>, parts: &[&str], is_open: bool) -> u32 {
    let Some((last, head)) = parts.split_last() else {
        return 0;
    };
    let mut ends: BTreeSet<u32> = BTreeSet::new();
    for (idx, part) in head.iter().enumerate() {
        let Some(found) = positions.get(*part) else {
            return 0;
        };
        let next = found.iter().map(|position| position.saturating_add(1));
        ends = if idx == 0 {
            next.collect()
        } else {
            next.filter(|next| ends.contains(&next.saturating_sub(1)))
                .collect()
        };
    }
    let goes_on = |term: &str| {
        if is_open {
            term.len() > last.len() && term.starts_with(last)
        } else {
            term == *last
        }
    };
    let continued: BTreeSet<u32> = (positions.iter())
        .filter(|(term, _)| goes_on(term))
        .flat_map(|(_, found)| found.iter().copied())
        .filter(|position| ends.contains(position))
        .collect();
    u32::try_from(continued.len())
        .unwrap_or(u32::MAX)
        .min(MAX_PHRASE_COUNT)
}

fn retain_strict_min_typos(candidates: &mut Vec<TextCandidate>, keep_explain: bool) {
    let min_typos = candidates
        .iter()
        .map(|c| {
            c.term_explains
                .iter()
                .map(|t| t.match_kind.typo_distance())
                .fold(0_u32, u32::saturating_add)
        })
        .min()
        .unwrap_or(0);
    candidates.retain(|c| {
        let typos = c
            .term_explains
            .iter()
            .map(|te| te.match_kind.typo_distance())
            .fold(0_u32, u32::saturating_add);
        typos == min_typos
    });
    if !keep_explain {
        for cand in candidates {
            cand.term_explains.clear();
        }
    }
}

fn build_ref_fallback_slices(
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

#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
enum DistinctGroupKey {
    Integer(i64),
    /// Bits of an `f64`.
    Float(u64),
}

/// Returns the facet value `doc` is grouped by: the smallest one when the field holds several.
fn lookup_reference_facet_value(
    doc: &IndexedDoc,
    field: &str,
    string_label_to_id: &BTreeMap<String, HashMap<String, i64>>,
) -> Option<i64> {
    if let Some(labels) = doc.string_facets.get(field)
        && let Some(label_map) = string_label_to_id.get(field)
    {
        return labels
            .iter()
            .filter_map(|label| label_map.get(label).copied())
            .min();
    }
    doc.facet_fields.get(field).copied()
}

fn lookup_reference_distinct_key(
    doc: &IndexedDoc,
    field: &str,
    string_label_to_id: &BTreeMap<String, HashMap<String, i64>>,
) -> Option<DistinctGroupKey> {
    if let Some(value) = lookup_reference_facet_value(doc, field, string_label_to_id) {
        return Some(DistinctGroupKey::Integer(value));
    }
    Some(match *doc.fast_fields.get(field)? {
        Number::Int(value) => DistinctGroupKey::Integer(value),
        // Also matches negative zero, whose bits differ.
        Number::Float(0.0) => DistinctGroupKey::Float(0.0_f64.to_bits()),
        Number::Float(value) => DistinctGroupKey::Float(value.to_bits()),
    })
}

fn build_combined_filter_expr(query: &Query) -> Result<Option<FilterExpr>> {
    let mut expr_parts = Vec::new();
    if let Some(expr) = &query.filter_expr {
        expr_parts.push(expr.clone());
    }
    if let Some(raw_filters) = &query.filters
        && let Some(parsed) = parse_algolia_filters(raw_filters)?
    {
        expr_parts.push(parsed);
    }
    Ok(FilterExpr::and_all(expr_parts))
}

fn update_best_match(map: &mut BTreeMap<String, MatchKind>, term: &str, kind: MatchKind) {
    if let Some(existing) = map.get_mut(term) {
        if kind.decay() > existing.decay() {
            *existing = kind;
        }
    } else {
        map.insert(term.to_owned(), kind);
    }
}

fn matches_filters(doc: &IndexedDoc, query: &Query, filter_expr: Option<&FilterExpr>) -> bool {
    if !matches_non_geo_filters(doc, &query.filter, filter_expr) {
        return false;
    }
    matches_static_geo_filter(doc, query)
}

fn matches_filters_for_pin(
    doc: &IndexedDoc,
    query: &Query,
    filter_expr: Option<&FilterExpr>,
    grown_radius: Option<u64>,
) -> bool {
    if !matches_filters(doc, query, filter_expr) {
        return false;
    }
    if query.inside_bounding_box.is_empty()
        && query.inside_polygon.is_empty()
        && query.around_radius.is_none()
        && let (Some(center), Some(min_r)) = (query.around_lat_lng, query.minimum_around_radius)
    {
        let radius = grown_radius.unwrap_or(min_r);
        return doc
            .geo
            .is_some_and(|pt| haversine_distance_u64(center, pt) <= radius);
    }
    true
}

fn matches_static_geo_filter(doc: &IndexedDoc, query: &Query) -> bool {
    if !query.inside_bounding_box.is_empty() || !query.inside_polygon.is_empty() {
        let Some(pt) = doc.geo else {
            return false;
        };
        if !query.inside_bounding_box.is_empty()
            && !query.inside_bounding_box.iter().any(|b| b.contains(pt))
        {
            return false;
        }
        if !query.inside_polygon.is_empty() && !query.inside_polygon.iter().any(|p| p.contains(pt))
        {
            return false;
        }
        return true;
    }
    if let (Some(center), Some(AroundRadius::Meters(max_r))) =
        (query.around_lat_lng, query.around_radius)
    {
        return doc
            .geo
            .is_some_and(|pt| haversine_distance_u64(center, pt) <= max_r);
    }
    true
}

fn matches_non_geo_filters(
    doc: &IndexedDoc,
    filters: &BTreeMap<String, FilterPredicate>,
    filter_expr: Option<&FilterExpr>,
) -> bool {
    for (field, predicate) in filters {
        match predicate {
            FilterPredicate::In(allowed) => {
                if allowed.is_empty() {
                    return false;
                }
                let Some(&val) = doc.facet_fields.get(field) else {
                    return false;
                };
                if !allowed.contains(&val) {
                    return false;
                }
            }
            FilterPredicate::InStrings(allowed) => {
                if allowed.is_empty() {
                    return false;
                }
                let Some(labels) = doc.string_facets.get(field) else {
                    return false;
                };
                if !labels.iter().any(|l| allowed.iter().any(|a| a == l)) {
                    return false;
                }
            }
            FilterPredicate::Range(range) => {
                let Some(&val) = doc.fast_fields.get(field) else {
                    return false;
                };
                if !range.matches(val) {
                    return false;
                }
            }
        }
    }
    if let Some(expr) = filter_expr
        && !doc_matches_filter_expr(doc, expr)
    {
        return false;
    }
    true
}

fn doc_matches_facet_value(doc: &IndexedDoc, field: &str, value: &FilterValue) -> bool {
    if let Some(labels) = doc.string_facets.get(field) {
        let target = value.to_label();
        return labels.iter().any(|l| l == &target);
    }
    if let Some(&val) = doc.facet_fields.get(field)
        && let Some(key) = value.as_int_key()
    {
        return val == key;
    }
    false
}

fn doc_matches_filter_expr(doc: &IndexedDoc, expr: &FilterExpr) -> bool {
    match expr {
        FilterExpr::And { filters } => filters
            .iter()
            .all(|child| doc_matches_filter_expr(doc, child)),
        FilterExpr::Or { filters } => filters
            .iter()
            .any(|child| doc_matches_filter_expr(doc, child)),
        FilterExpr::Not { filter } => !doc_matches_filter_expr(doc, filter),
        FilterExpr::Facet { field, value } => doc_matches_facet_value(doc, field, value),
        FilterExpr::Numeric { field, cmp, value } => doc
            .fast_fields
            .get(field)
            .is_some_and(|&v| cmp.matches(v, *value)),
        FilterExpr::NumericRange { field, gte, lte } => doc
            .fast_fields
            .get(field)
            .is_some_and(|&v| NumericOp::Gte.matches(v, *gte) && NumericOp::Lte.matches(v, *lte)),
    }
}

fn accumulate_facets(
    doc: &IndexedDoc,
    string_label_to_id: &BTreeMap<String, HashMap<String, i64>>,
    counts: &mut BTreeMap<String, BTreeMap<i64, u64>>,
) {
    for (field, bucket_map) in counts.iter_mut() {
        if let Some(labels) = doc.string_facets.get(field)
            && let Some(label_map) = string_label_to_id.get(field)
        {
            let mut seen = BTreeSet::new();
            for label in labels {
                if let Some(&id) = label_map.get(label)
                    && seen.insert(id)
                {
                    let entry = bucket_map.entry(id).or_insert(0);
                    *entry = entry.saturating_add(1);
                }
            }
        } else if let Some(&val) = doc.facet_fields.get(field) {
            let entry = bucket_map.entry(val).or_insert(0);
            *entry = entry.saturating_add(1);
        }
    }
}

fn accumulate_facets_stats(
    doc: &IndexedDoc,
    wants_all: bool,
    requested: &BTreeSet<&str>,
    acc: &mut BTreeMap<String, (f64, f64, f64, u64)>,
) {
    for (field, val) in &doc.fast_fields {
        let val = val.as_f64();
        if !val.is_finite() {
            continue;
        }
        if !wants_all && !requested.contains(field.as_str()) {
            continue;
        }
        let entry = acc
            .entry(field.clone())
            .or_insert((f64::INFINITY, f64::NEG_INFINITY, 0.0, 0));
        entry.0 = entry.0.min(val);
        entry.1 = entry.1.max(val);
        entry.2 += val;
        entry.3 = entry.3.saturating_add(1);
    }
}

fn finalize_facets_stats(
    acc: BTreeMap<String, (f64, f64, f64, u64)>,
) -> BTreeMap<String, FacetStats> {
    let mut out = BTreeMap::new();
    for (field, (min, max, sum, count)) in acc {
        if count > 0 && min.is_finite() && max.is_finite() {
            out.insert(
                field,
                FacetStats {
                    min,
                    max,
                    avg: sum / u64_to_f64(count),
                    sum,
                },
            );
        }
    }
    out
}

fn init_facet_counts(requested: &[String]) -> BTreeMap<String, BTreeMap<i64, u64>> {
    let mut counts = BTreeMap::new();
    for facet_name in requested {
        counts.insert(facet_name.clone(), BTreeMap::new());
    }
    counts
}

fn init_rating_acc(specs: &[RatingFacetSpec]) -> BTreeMap<String, Vec<u64>> {
    let mut acc = BTreeMap::new();
    for spec in specs {
        let len = usize::try_from(spec.max).unwrap_or(5);
        acc.insert(spec.field.clone(), vec![0_u64; len]);
    }
    acc
}

fn accumulate_rating_facets(
    doc: &IndexedDoc,
    specs: &[RatingFacetSpec],
    acc: &mut BTreeMap<String, Vec<u64>>,
) {
    for spec in specs {
        let Some(counts) = acc.get_mut(&spec.field) else {
            continue;
        };
        if let Some(val) = doc.fast_fields.get(&spec.field) {
            let val = val.as_f64();
            if val.is_finite() && val >= 1.0 {
                for (idx, slot) in counts.iter_mut().enumerate() {
                    let threshold = u32::try_from(idx.saturating_add(1)).unwrap_or(u32::MAX);
                    if val >= f64::from(threshold) {
                        *slot = slot.saturating_add(1);
                    }
                }
            }
        } else if let Some(&int_val) = doc.facet_fields.get(&spec.field)
            && int_val >= 1
        {
            for (idx, slot) in counts.iter_mut().enumerate() {
                let threshold = i64::try_from(idx.saturating_add(1)).unwrap_or(i64::MAX);
                if int_val >= threshold {
                    *slot = slot.saturating_add(1);
                }
            }
        }
    }
}

fn finalize_rating_facets(acc: BTreeMap<String, Vec<u64>>) -> BTreeMap<String, Vec<FacetBucket>> {
    let mut out = BTreeMap::new();
    for (field, counts) in acc {
        let mut buckets = Vec::with_capacity(counts.len());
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
        out.insert(field, buckets);
    }
    out
}

fn finalize_facets(
    counts: BTreeMap<String, BTreeMap<i64, u64>>,
    string_dicts: &BTreeMap<String, Vec<String>>,
    facet_limit: usize,
    facet_query: Option<&str>,
    sort_by: FacetSortOrder,
) -> BTreeMap<String, Vec<FacetBucket>> {
    let norm_fq = facet_query
        .map(|q| normalize_text(q.trim()))
        .filter(|q| !q.is_empty());
    let mut out = BTreeMap::new();
    for (field, map) in counts {
        let dict = string_dicts.get(&field);
        let mut buckets: Vec<FacetBucket> = map
            .into_iter()
            .filter_map(|(value, count)| {
                let label = dict.and_then(|labels| {
                    usize::try_from(value)
                        .ok()
                        .and_then(|idx| labels.get(idx))
                        .cloned()
                });
                if let Some(ref needle) = norm_fq {
                    let matched_label = label.as_deref().map_or_else(
                        || normalize_text(&value.to_string()).contains(needle),
                        |lbl| normalize_text(lbl).contains(needle),
                    );
                    if !matched_label {
                        return None;
                    }
                }
                Some(FacetBucket {
                    value,
                    label,
                    count,
                })
            })
            .collect();
        match sort_by {
            FacetSortOrder::Count => {
                buckets.sort_by(|a, b| b.count.cmp(&a.count).then_with(|| a.value.cmp(&b.value)));
            }
            FacetSortOrder::Alpha => {
                buckets.sort_by(|a, b| {
                    let ord = match (&a.label, &b.label) {
                        (Some(la), Some(lb)) => la.cmp(lb),
                        _ => a.value.to_string().cmp(&b.value.to_string()),
                    };
                    ord.then_with(|| a.value.cmp(&b.value))
                });
            }
        }
        buckets.truncate(facet_limit);
        out.insert(field, buckets);
    }
    out
}

fn compute_optional_filter_boost_and_count(
    doc: &IndexedDoc,
    groups: &[OptionalFilterGroup],
    sum_or_filters_scores: bool,
) -> (f64, u32) {
    let mut total = 0.0_f64;
    let mut matched_groups = 0_u32;
    for group in groups {
        if sum_or_filters_scores {
            let mut group_matched = false;
            for clause in &group.filters {
                let matched =
                    doc_matches_facet_value(doc, &clause.field, &clause.value) != clause.negate;
                if matched {
                    total += clause.score;
                    group_matched = true;
                }
            }
            if group_matched {
                matched_groups = matched_groups.saturating_add(1);
            }
        } else {
            let mut best: Option<f64> = None;
            for clause in &group.filters {
                let matched =
                    doc_matches_facet_value(doc, &clause.field, &clause.value) != clause.negate;
                if matched {
                    best = Some(best.map_or(clause.score, |cur| cur.max(clause.score)));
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

fn compute_affinity_boost(doc: &IndexedDoc, affinities: &[(&str, i64, f64)]) -> f64 {
    let mut sum = 0.0_f64;
    for &(field, target_val, boost) in affinities {
        if doc.facet_fields.get(field) == Some(&target_val) {
            sum += boost;
        }
    }
    sum
}

fn effective_reference_sorts(query: &Query) -> Vec<SortSpec> {
    if !query.sort.is_empty() {
        return query.sort.clone();
    }
    if query.around_lat_lng.is_some() {
        return vec![SortSpec {
            field: "_geo".to_owned(),
            order: SortOrder::Asc,
        }];
    }
    Vec::new()
}

/// Orders two documents by the sort clauses, then by descending score and ascending `doc_id`.
fn compare_in_sort_order(
    docs: &[IndexedDoc],
    query: &Query,
    a: RankKey,
    b: RankKey,
    sort_specs: &[SortSpec],
) -> Ordering {
    let doc_a = docs.get(a.doc_idx);
    let doc_b = docs.get(b.doc_idx);
    for spec in sort_specs {
        if spec.field == "_geo" {
            let default_prec = AroundPrecision::default();
            let prec = query.around_precision.as_ref().unwrap_or(&default_prec);
            let dist_for = |doc_opt: Option<&IndexedDoc>| -> Option<u64> {
                let center = query.around_lat_lng?;
                let pt = doc_opt?.geo?;
                let raw = haversine_distance_u64(center, pt);
                Some(prec.quantize(raw).0)
            };
            let ord = match (dist_for(doc_a), dist_for(doc_b)) {
                (Some(da), Some(db)) => match spec.order {
                    SortOrder::Asc => da.cmp(&db),
                    SortOrder::Desc => db.cmp(&da),
                },
                (Some(_), None) => Ordering::Less,
                (None, Some(_)) => Ordering::Greater,
                (None, None) => Ordering::Equal,
            };
            if ord != Ordering::Equal {
                return ord;
            }
            continue;
        }
        let value_of = |doc: Option<&IndexedDoc>, score: f64| {
            if spec.field == "_score" {
                return Number::Float(score);
            }
            let value = doc.and_then(|d| d.fast_fields.get(&spec.field));
            value.copied().unwrap_or(Number::Float(0.0))
        };
        let ascending = match (value_of(doc_a, a.score), value_of(doc_b, b.score)) {
            (Number::Int(va), Number::Int(vb)) => va.cmp(&vb),
            (va, vb) => va.as_f64().total_cmp(&vb.as_f64()),
        };
        let ord = match spec.order {
            SortOrder::Asc => ascending,
            SortOrder::Desc => ascending.reverse(),
        };
        if ord != Ordering::Equal {
            return ord;
        }
    }
    b.score
        .total_cmp(&a.score)
        .then_with(|| a.doc_id.cmp(&b.doc_id))
}
