#![forbid(unsafe_code)]
//! Brute-force Reference Engine (verification oracle) without compression or WAND pruning.
//!
//! Scans every document and vocabulary term linearly to produce ground-truth hits, BM25F +
//! merchandising scores, facet counts, and `explain` breakdowns for differential testing.

use std::cmp::Ordering;
use std::collections::{BTreeMap, BTreeSet, HashMap, HashSet};

use crate::error::Result;
use crate::query::{
    DiversityConfig, FacetBucket, FilterPredicate, MatchKind, Query, ScoreExplain, SearchHit,
    SearchResponse, TermExplain, parse_affinity_key,
};
use crate::synth::SyntheticItem;
use crate::text::{
    damerau_levenshtein_within, max_typo_distance, normalize_text, tokenize_document,
    tokenize_query,
};
use crate::types::{DocId, FieldId};

/// Default BM25F `k1` term saturation parameter (`docs/query-spec.md`).
pub const DEFAULT_BM25_K1: f64 = 1.2;

/// Default BM25F `b` field-length normalization parameter (`docs/query-spec.md`).
pub const DEFAULT_BM25_B: f64 = 0.75;

/// Normalization mode for numeric Fast Fields used in `Query::boost`.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub enum BoostNorm {
    /// Apply `ln(1 + max(0, v))` (default per `docs/query-spec.md`).
    #[default]
    Log1p,
    /// Use the raw numeric value directly.
    Linear,
}

/// Text field definition for [`ReferenceSchema`].
#[derive(Debug, Clone, PartialEq)]
pub struct ReferenceTextField {
    /// Strong field identifier.
    pub id: FieldId,
    /// Human-readable field name.
    pub name: String,
    /// Relative BM25F field weight.
    pub weight: f64,
}

/// Action applied by a [`ReferenceRule`].
#[derive(Debug, Clone, PartialEq)]
pub enum RuleAction {
    /// Add a positive score boost to matching documents.
    Boost(f64),
    /// Subtract a non-negative score penalty from matching documents.
    Demote(f64),
    /// Exclude matching documents unconditionally.
    Exclude,
}

/// Declarative merchandising rule evaluated during re-ranking.
#[derive(Debug, Clone, PartialEq)]
pub struct ReferenceRule {
    /// Optional normalized query substring/token trigger (`None` = always active).
    pub when_query_contains: Option<String>,
    /// Target external document IDs affected by this rule.
    pub external_ids: Vec<i64>,
    /// Action to apply when triggered.
    pub action: RuleAction,
}

/// Schema and ranking parameters for [`ReferenceEngine`].
#[derive(Debug, Clone, PartialEq)]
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
                },
                ReferenceTextField {
                    id: FieldId(1),
                    name: "brand_name".to_owned(),
                    weight: 2.0,
                },
                ReferenceTextField {
                    id: FieldId(2),
                    name: "description".to_owned(),
                    weight: 1.0,
                },
            ],
            fast_field_norms,
            bm25_k1: DEFAULT_BM25_K1,
            bm25_b: DEFAULT_BM25_B,
            synonyms,
            rules: Vec::new(),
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
    /// Categorical facet values (`field_name -> i64`).
    pub facet_fields: BTreeMap<String, i64>,
    /// Numeric fast field values (`field_name -> f64`).
    pub fast_fields: BTreeMap<String, f64>,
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
        fast_fields.insert("price_yen".to_owned(), i64_to_f64(item.price_yen));
        fast_fields.insert("sales_30d".to_owned(), f64::from(item.sales_30d));
        fast_fields.insert("freshness".to_owned(), f64::from(item.freshness));
        fast_fields.insert("rating_x10".to_owned(), f64::from(item.rating_x10));

        Self {
            doc_id: item.doc_id,
            external_id: item.external_id,
            text_fields,
            facet_fields,
            fast_fields,
        }
    }
}

/// Pre-tokenized internal representation of a document inside [`ReferenceEngine`].
#[derive(Debug, Clone)]
struct IndexedDoc {
    doc_id: DocId,
    external_id: i64,
    /// `FieldId -> (term -> tf)`
    field_term_freqs: BTreeMap<FieldId, HashMap<String, u32>>,
    /// `FieldId -> field token length`
    field_lengths: BTreeMap<FieldId, u32>,
    facet_fields: BTreeMap<String, i64>,
    fast_fields: BTreeMap<String, f64>,
}

/// Expanded vocabulary match for a single query token.
#[derive(Debug, Clone)]
struct ExpandedTerm {
    term: String,
    kind: MatchKind,
}

/// Scored candidate before final diversity/pinning/pagination.
#[derive(Debug, Clone)]
struct ScoredCandidate {
    doc_idx: usize,
    doc_id: DocId,
    external_id: i64,
    score: f64,
    explain: Option<ScoreExplain>,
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

        for doc in documents {
            let mut field_term_freqs = BTreeMap::new();
            let mut field_lengths = BTreeMap::new();
            let mut doc_unique_terms = HashSet::new();

            for field in &schema.text_fields {
                let raw = doc.text_fields.get(&field.id).map_or("", String::as_str);
                let tokens = tokenize_document(raw);
                let len = u32::try_from(tokens.len()).unwrap_or(u32::MAX);
                field_lengths.insert(field.id, len);
                let total_entry = field_len_totals.entry(field.id).or_insert(0);
                *total_entry = total_entry.saturating_add(u64::from(len));

                let mut tf_map: HashMap<String, u32> = HashMap::new();
                for token in tokens {
                    let count = tf_map.entry(token.clone()).or_insert(0);
                    *count = count.saturating_add(1);
                    doc_unique_terms.insert(token);
                }
                field_term_freqs.insert(field.id, tf_map);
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
                field_lengths,
                facet_fields: doc.facet_fields,
                fast_fields: doc.fast_fields,
            });
        }

        let doc_count_f64 = usize_to_f64(docs.len()).max(1.0);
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

        let normalized_q = normalize_text(&query.q);
        let query_tokens = tokenize_query(&query.q);
        let expanded_groups: Vec<(String, Vec<ExpandedTerm>)> = query_tokens
            .iter()
            .enumerate()
            .map(|(idx, token)| {
                let is_trailing = idx.saturating_add(1) == query_tokens.len();
                (
                    token.clone(),
                    self.expand_query_token(token, is_trailing, options),
                )
            })
            .collect();

        let (excluded_ids, rule_boosts, rule_penalties) =
            self.evaluate_rules(&normalized_q, &query.exclude);
        let affinities = parse_affinities(&query.affinity)?;

        let mut organic = Vec::new();
        let mut facet_counts: BTreeMap<String, BTreeMap<i64, u64>> = BTreeMap::new();
        for facet_name in &query.facets {
            facet_counts.insert(facet_name.clone(), BTreeMap::new());
        }

        for (doc_idx, doc) in self.docs.iter().enumerate() {
            if excluded_ids.contains(&doc.external_id) || !matches_filters(doc, &query.filter) {
                continue;
            }

            let Some((text_score, term_explains)) =
                self.score_text(doc, &expanded_groups, query.explain)
            else {
                continue;
            };

            accumulate_facets(doc, &mut facet_counts);

            let business_boost = self.compute_business_boost(doc, &query.boost);
            let affinity_boost = compute_affinity_boost(doc, &affinities);
            let rule_boost = rule_boosts.get(&doc.external_id).copied().unwrap_or(0.0);
            let rule_penalty = rule_penalties.get(&doc.external_id).copied().unwrap_or(0.0);
            let total = text_score + business_boost + affinity_boost + rule_boost - rule_penalty;

            let explain = query.explain.then_some(ScoreExplain {
                text_score,
                business_boost,
                affinity_boost,
                rule_boost,
                rule_penalty,
                total,
                terms: term_explains,
            });

            organic.push(ScoredCandidate {
                doc_idx,
                doc_id: doc.doc_id,
                external_id: doc.external_id,
                score: total,
                explain,
            });
        }

        let total_hits = u64::try_from(organic.len()).unwrap_or(u64::MAX);
        organic.sort_by(compare_candidates);

        if query.candidate_limit > 0 && organic.len() > query.candidate_limit {
            organic.truncate(query.candidate_limit);
        }

        if let Some(div) = &query.diversity {
            organic = self.apply_diversity(organic, div);
        }

        let combined = self.apply_pinning(
            query,
            organic,
            &excluded_ids,
            &expanded_groups,
            &affinities,
            &rule_boosts,
            &rule_penalties,
        );

        let hits: Vec<SearchHit> = combined
            .into_iter()
            .skip(query.offset)
            .take(query.limit)
            .collect();

        let facets = finalize_facets(facet_counts, query.facet_limit);

        Ok(SearchResponse {
            hits,
            total_hits,
            facets,
        })
    }

    fn expand_query_token(
        &self,
        token: &str,
        is_trailing: bool,
        options: ReferenceSearchOptions,
    ) -> Vec<ExpandedTerm> {
        let max_dist = if options.enable_typo {
            max_typo_distance(token.chars().count())
        } else {
            0
        };
        let mut best_by_term: BTreeMap<String, MatchKind> = BTreeMap::new();

        for vocab_term in self.doc_freqs.keys() {
            let candidate_kind = if vocab_term == token {
                Some(MatchKind::Exact)
            } else if options.enable_prefix && is_trailing && vocab_term.starts_with(token) {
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

        if options.enable_synonyms
            && let Some(syns) = self.schema.synonyms.get(token)
        {
            for syn in syns {
                if self.doc_freqs.contains_key(syn) {
                    update_best_match(&mut best_by_term, syn, MatchKind::Synonym);
                }
            }
        }

        best_by_term
            .into_iter()
            .map(|(term, kind)| ExpandedTerm { term, kind })
            .collect()
    }

    fn evaluate_rules(
        &self,
        normalized_q: &str,
        query_excludes: &[i64],
    ) -> (HashSet<i64>, HashMap<i64, f64>, HashMap<i64, f64>) {
        let mut excluded: HashSet<i64> = query_excludes.iter().copied().collect();
        let mut boosts: HashMap<i64, f64> = HashMap::new();
        let mut penalties: HashMap<i64, f64> = HashMap::new();

        for rule in &self.schema.rules {
            let active = rule
                .when_query_contains
                .as_deref()
                .is_none_or(|needle| normalized_q.contains(&normalize_text(needle)));
            if !active {
                continue;
            }
            for &ext_id in &rule.external_ids {
                match rule.action {
                    RuleAction::Boost(v) => {
                        let entry = boosts.entry(ext_id).or_insert(0.0);
                        *entry += v;
                    }
                    RuleAction::Demote(v) => {
                        let entry = penalties.entry(ext_id).or_insert(0.0);
                        *entry += v.max(0.0);
                    }
                    RuleAction::Exclude => {
                        excluded.insert(ext_id);
                    }
                }
            }
        }

        (excluded, boosts, penalties)
    }

    /// Computes BM25F text relevance. Returns `None` if a non-empty query had zero matched terms.
    fn score_text(
        &self,
        doc: &IndexedDoc,
        expanded_groups: &[(String, Vec<ExpandedTerm>)],
        want_explain: bool,
    ) -> Option<(f64, Vec<TermExplain>)> {
        if expanded_groups.is_empty() {
            return Some((0.0, Vec::new()));
        }

        let mut total_text = 0.0_f64;
        let mut matched_any = false;
        let mut explains = Vec::new();

        for (query_term, candidates) in expanded_groups {
            let mut best: Option<TermExplain> = None;

            for expanded in candidates {
                let bm25 = self.bm25f_term(doc, &expanded.term);
                if bm25 <= 0.0 {
                    continue;
                }
                let decay = expanded.kind.decay();
                let contribution = bm25 * decay;
                let is_better = best.as_ref().is_none_or(|prev| {
                    contribution > prev.contribution
                        || ((contribution - prev.contribution).abs() <= f64::EPSILON
                            && expanded.term < prev.matched_term)
                });
                if is_better {
                    best = Some(TermExplain {
                        query_term: query_term.clone(),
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
            }
        }

        matched_any.then_some((total_text, explains))
    }

    fn bm25f_term(&self, doc: &IndexedDoc, term: &str) -> f64 {
        let Some(&df) = self.doc_freqs.get(term) else {
            return 0.0;
        };
        if df == 0 {
            return 0.0;
        }

        let mut weighted_tf = 0.0_f64;
        let b = self.schema.bm25_b;

        for field in &self.schema.text_fields {
            let tf = doc
                .field_term_freqs
                .get(&field.id)
                .and_then(|map| map.get(term))
                .copied()
                .unwrap_or(0);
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

        let n = usize_to_f64(self.docs.len());
        let df_f64 = f64::from(df);
        let idf = ((n - df_f64 + 0.5) / (df_f64 + 0.5)).ln_1p();
        let k1 = self.schema.bm25_k1;
        idf * (weighted_tf * (k1 + 1.0)) / (weighted_tf + k1)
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
            let normalized = match norm {
                BoostNorm::Log1p => val.max(0.0).ln_1p(),
                BoostNorm::Linear => val,
            };
            sum = weight.mul_add(normalized, sum);
        }
        sum
    }

    fn apply_diversity(
        &self,
        organic: Vec<ScoredCandidate>,
        div: &DiversityConfig,
    ) -> Vec<ScoredCandidate> {
        if div.window == 0 {
            return organic;
        }

        let mut selected = Vec::with_capacity(organic.len());
        let mut deferred = Vec::new();
        let mut counts: HashMap<i64, usize> = HashMap::new();

        for cand in organic {
            if selected.len() < div.window {
                let facet_val = self
                    .docs
                    .get(cand.doc_idx)
                    .and_then(|doc| doc.facet_fields.get(&div.field))
                    .copied();
                if let Some(val) = facet_val {
                    let count = counts.entry(val).or_insert(0);
                    if *count >= div.max_per_window {
                        deferred.push(cand);
                        continue;
                    }
                    *count = count.saturating_add(1);
                }
            }
            selected.push(cand);
        }

        selected.extend(deferred);
        selected
    }

    #[expect(
        clippy::too_many_arguments,
        reason = "pinning reuses already-computed query context to avoid redundant rule/affinity parsing"
    )]
    fn apply_pinning(
        &self,
        query: &Query,
        organic: Vec<ScoredCandidate>,
        excluded_ids: &HashSet<i64>,
        expanded_groups: &[(String, Vec<ExpandedTerm>)],
        affinities: &[(&str, i64, f64)],
        rule_boosts: &HashMap<i64, f64>,
        rule_penalties: &HashMap<i64, f64>,
    ) -> Vec<SearchHit> {
        let mut organic_by_ext: HashMap<i64, ScoredCandidate> =
            HashMap::with_capacity(organic.len());
        for cand in &organic {
            organic_by_ext.insert(cand.external_id, cand.clone());
        }

        let mut pinned_hits = Vec::new();
        let mut pinned_set = BTreeSet::new();

        for &pin_ext_id in &query.pin {
            if excluded_ids.contains(&pin_ext_id) || !pinned_set.insert(pin_ext_id) {
                continue;
            }
            let Some(&doc_idx) = self.external_to_idx.get(&pin_ext_id) else {
                continue;
            };
            let Some(doc) = self.docs.get(doc_idx) else {
                continue;
            };
            if !query.pin_ignore_filters && !matches_filters(doc, &query.filter) {
                continue;
            }

            if let Some(existing) = organic_by_ext.get(&pin_ext_id) {
                pinned_hits.push(SearchHit {
                    doc_id: existing.doc_id,
                    external_id: existing.external_id,
                    score: existing.score,
                    pinned: true,
                    explain: existing.explain.clone(),
                });
            } else {
                let (text_score, term_explains) = self
                    .score_text(doc, expanded_groups, query.explain)
                    .unwrap_or((0.0, Vec::new()));
                let business_boost = self.compute_business_boost(doc, &query.boost);
                let affinity_boost = compute_affinity_boost(doc, affinities);
                let rule_boost = rule_boosts.get(&doc.external_id).copied().unwrap_or(0.0);
                let rule_penalty = rule_penalties.get(&doc.external_id).copied().unwrap_or(0.0);
                let total =
                    text_score + business_boost + affinity_boost + rule_boost - rule_penalty;

                let explain = query.explain.then_some(ScoreExplain {
                    text_score,
                    business_boost,
                    affinity_boost,
                    rule_boost,
                    rule_penalty,
                    total,
                    terms: term_explains,
                });

                pinned_hits.push(SearchHit {
                    doc_id: doc.doc_id,
                    external_id: doc.external_id,
                    score: total,
                    pinned: true,
                    explain,
                });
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
            });
        }
        final_hits
    }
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

fn matches_filters(doc: &IndexedDoc, filters: &BTreeMap<String, FilterPredicate>) -> bool {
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
    true
}

fn accumulate_facets(doc: &IndexedDoc, counts: &mut BTreeMap<String, BTreeMap<i64, u64>>) {
    for (field, bucket_map) in counts.iter_mut() {
        if let Some(&val) = doc.facet_fields.get(field) {
            let entry = bucket_map.entry(val).or_insert(0);
            *entry = entry.saturating_add(1);
        }
    }
}

fn finalize_facets(
    counts: BTreeMap<String, BTreeMap<i64, u64>>,
    facet_limit: usize,
) -> BTreeMap<String, Vec<FacetBucket>> {
    let mut out = BTreeMap::new();
    for (field, map) in counts {
        let mut buckets: Vec<FacetBucket> = map
            .into_iter()
            .map(|(value, count)| FacetBucket { value, count })
            .collect();
        buckets.sort_by(|a, b| b.count.cmp(&a.count).then_with(|| a.value.cmp(&b.value)));
        buckets.truncate(facet_limit);
        out.insert(field, buckets);
    }
    out
}

fn parse_affinities(map: &BTreeMap<String, f64>) -> Result<Vec<(&str, i64, f64)>> {
    let mut parsed = Vec::with_capacity(map.len());
    for (key, &weight) in map {
        let (field, val) = parse_affinity_key(key)?;
        parsed.push((field, val, weight));
    }
    Ok(parsed)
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

fn compare_candidates(a: &ScoredCandidate, b: &ScoredCandidate) -> Ordering {
    b.score
        .total_cmp(&a.score)
        .then_with(|| a.doc_id.cmp(&b.doc_id))
}

fn usize_to_f64(value: usize) -> f64 {
    u32::try_from(value).map_or_else(
        |_| {
            #[expect(
                clippy::cast_precision_loss,
                reason = "document counts above u32::MAX do not occur in Silt (DocId is u32)"
            )]
            let v = value as f64;
            v
        },
        f64::from,
    )
}

fn u64_to_f64(value: u64) -> f64 {
    u32::try_from(value).map_or_else(
        |_| {
            #[expect(
                clippy::cast_precision_loss,
                reason = "BM25F average field length denominator tolerates f64 rounding above 2^32"
            )]
            let v = value as f64;
            v
        },
        f64::from,
    )
}

fn i64_to_f64(value: i64) -> f64 {
    i32::try_from(value).map_or_else(
        |_| {
            #[expect(
                clippy::cast_precision_loss,
                reason = "catalog integer attributes beyond i32 range are represented as f64 for range/boost evaluation"
            )]
            let v = value as f64;
            v
        },
        f64::from,
    )
}
