#![forbid(unsafe_code)]
//! How much memory a search needs, so that many at the same time can share a
//! [`MemoryBudget`](crate::MemoryBudget).
//!
//! Only what grows with the number of terms, matches, or facet values is estimated. All else takes less
//! than what no search has to wait for.

use std::iter;

use fst::Map;

use super::aggregation::{CountedFacetValue, facet_buffer_limit};
use super::{
    Attempt, EarlierAttempts, ExpandedGroup, ExpandedTermItem, Index, ResolvedTextPlan, SearchPlan,
    SearchScratch, TermSource, TextRequest, typo_caps,
};
use crate::automaton::{prefix_term_ids, terms_ending_with_kanji, word_start_ids};
use crate::error::{Result, SiltError};
use crate::query::{FacetSortOrder, Query, QueryType};
use crate::text::is_single_kanji;
use crate::types::{DocId, TermId, to_index};
use crate::wand::max_scoring_bytes;

/// Returns the bytes of the scores that `plan` compares to the best one of `matches` documents.
pub(super) const fn relevancy_bytes(plan: &SearchPlan<'_>, matches: usize) -> usize {
    if plan.relevancy_strictness == 0 {
        return 0;
    }
    matches.saturating_mul(size_of::<(DocId, f64)>())
}

impl Index {
    /// Waits until the search of `scratch` may use the memory to look up the tokens of `request`.
    pub(super) fn reserve_lookup(
        &self,
        request: &TextRequest<'_>,
        has_retries: bool,
        scratch: &mut SearchScratch,
    ) -> Result<()> {
        if scratch.memory.is_none() {
            return Ok(());
        }
        scratch.reserve(self.lookup_bytes(request, has_retries)?)
    }

    /// Returns the bytes that it takes to look up the tokens of `request`, as far as that is known
    /// before.
    ///
    /// A few letters can be the start of tens of thousands of terms. Scoring documents by those takes
    /// even more memory. It is part of this, so that a search does not hold what it has got while it
    /// waits for the rest.
    fn lookup_bytes(&self, request: &TextRequest<'_>, has_retries: bool) -> Result<usize> {
        let query = request.query;
        let tokens = &request.parsed.positive_tokens;
        let first_prefix = match query.query_type {
            QueryType::PrefixNone => tokens.len(),
            // Every token can become the last one once words are left out.
            QueryType::PrefixLast if !has_retries => tokens.len().saturating_sub(1),
            QueryType::PrefixLast | QueryType::PrefixAll => 0,
        };
        // Tokens that are looked up as a prefix at the same time, and those that take turns as the last.
        let (mut always, mut largest_last) = (0_usize, 0_usize);
        for (position, token) in tokens.iter().enumerate() {
            let inside_runs = request.matches_inside_runs(token);
            if token.exact_only {
                continue;
            }
            if let Some((dictionary, mask)) = self.substring_dictionary_for_token(request, token)? {
                let matches = dictionary.max_matches(mask, &token.text)?;
                let bytes =
                    size_of::<(TermId, u16)>().saturating_add(size_of::<ExpandedTermItem>());
                always = always.saturating_add(matches.saturating_mul(bytes));
            }
            if inside_runs || query.query_type == QueryType::PrefixAll {
                always = always.saturating_add(self.prefix_bytes(&token.text)?);
                continue;
            }
            always = always.saturating_add(self.word_start_bytes(&token.text)?);
            if position >= first_prefix {
                largest_last = largest_last.max(self.prefix_bytes(&token.text)?);
            }
        }
        always = always.saturating_add(self.spacing_bytes(request, first_prefix)?);
        let terms = always.saturating_add(largest_last);
        if !has_retries {
            return Ok(terms);
        }
        let words = request.parsed.phrases.iter().map(Vec::len).sum::<usize>();
        let lookups = (tokens.len().saturating_add(words))
            .saturating_mul(typo_caps(query.typo_tolerance).len());
        let docs = lookups.saturating_mul(to_index(self.header.doc_count).div_ceil(8));
        Ok(terms.saturating_add(docs.min(EarlierAttempts::MAX_TOKEN_DOCS_BYTES)))
    }

    /// Returns the bytes that it takes to look up the tokens of `request` joined with their neighbors, and
    /// those that documents have as several words, as well as their synonyms. Tokens from `first_prefix` on
    /// can match as the start of longer words.
    fn spacing_bytes(&self, request: &TextRequest<'_>, first_prefix: usize) -> Result<usize> {
        let attempt = Attempt {
            tokens: &request.parsed.positive_tokens,
            typo_cap: None,
            any_token: true,
        };
        let mut bytes = 0_usize;
        for (position, token) in attempt.tokens.iter().enumerate() {
            let mut options = request.expand_options(attempt, position, token);
            options.allow_prefix |= position >= first_prefix;
            bytes = bytes.saturating_add(self.split_bytes(request, token, options)?);
            let neighbors = request.neighbors(attempt, position);
            bytes =
                bytes.saturating_add(self.synonym_bytes(token, options, &neighbors.synonyms)?);
            for joined in neighbors.joined {
                let longer = if joined.options.allow_prefix {
                    self.prefix_bytes(&joined.text)?
                } else {
                    self.word_start_bytes(&joined.text)?
                };
                bytes = bytes.saturating_add(longer);
            }
        }
        Ok(bytes)
    }

    /// Returns the bytes of the terms of `groups`, and of scoring documents by them.
    pub(super) fn group_bytes(&self, groups: &[ExpandedGroup]) -> usize {
        let terms = groups.iter().map(|group| group.terms.len()).sum::<usize>();
        let split = (groups.iter().flat_map(|group| &group.terms))
            .map(|term| match &term.source {
                TermSource::Split(word) => word.postings.len(),
                TermSource::Token | TermSource::AsciiSubstring | TermSource::Joined => 0,
            })
            .sum::<usize>();
        let frequencies = groups
            .iter()
            .map(|group| group.terms.iter().map(|term| term.entry.df));
        terms
            .saturating_mul(size_of::<ExpandedTermItem>())
            .saturating_add(split)
            .saturating_add(max_scoring_bytes(self.header.doc_count, frequencies))
    }

    /// Same as [`Self::group_bytes`] for the terms that start with `prefix`, and if that is a single kanji,
    /// also for those of two kanji that end with it.
    fn prefix_bytes(&self, prefix: &str) -> Result<usize> {
        let vocab_bytes = self.vocab_range.slice(self.backing.as_bytes())?;
        let fst_map = Map::new(vocab_bytes)
            .map_err(|err| SiltError::InvalidFormat(format!("invalid FST vocabulary: {err}")))?;
        let term_count = self.header.term_count;
        let ids = prefix_term_ids(fst_map.as_fst(), prefix, term_count)?;
        let pairs = if is_single_kanji(prefix) {
            terms_ending_with_kanji(fst_map.as_fst(), prefix, term_count)?
        } else {
            Vec::new()
        };
        let ids = ids.map(TermId).chain(pairs.into_iter().map(|(_, id)| id));
        Ok(self.term_bytes(&ids.collect::<Vec<_>>()))
    }

    /// Same as [`Self::prefix_bytes`] for the terms in which `word` is the first of several words.
    fn word_start_bytes(&self, word: &str) -> Result<usize> {
        let vocab_bytes = self.vocab_range.slice(self.backing.as_bytes())?;
        let fst_map = Map::new(vocab_bytes)
            .map_err(|err| SiltError::InvalidFormat(format!("invalid FST vocabulary: {err}")))?;
        let ids = word_start_ids(fst_map.as_fst(), word, self.header.term_count)?;
        let ids: Vec<TermId> = ids.into_iter().flatten().map(TermId).collect();
        Ok(self.term_bytes(&ids))
    }

    fn term_bytes(&self, ids: &[TermId]) -> usize {
        let terms = ids.len().saturating_mul(size_of::<ExpandedTermItem>());
        let frequencies = ids.iter();
        let frequencies =
            frequencies.map(|&id| self.read_term_entry(id).map_or(0, |entry| entry.df));
        let scoring = max_scoring_bytes(self.header.doc_count, iter::once(frequencies));
        terms.saturating_add(scoring)
    }

    /// Waits until the search of `scratch` may use the memory to find the documents of `query`. Returns
    /// how much that is, without what depends on the number of matches.
    pub(super) fn reserve_ranking(
        &self,
        query: &Query,
        text: &ResolvedTextPlan,
        scratch: &mut SearchScratch,
    ) -> Result<usize> {
        if scratch.memory.is_none() {
            return Ok(0);
        }
        let bytes =
            (self.group_bytes(&text.expanded_groups)).saturating_add(self.facet_bytes(query));
        scratch.reserve(bytes)?;
        Ok(bytes)
    }

    /// Returns the bytes it takes to count the facet of `query` with the most values. Facets are counted
    /// one after another.
    fn facet_bytes(&self, query: &Query) -> usize {
        // The vector can grow to twice its length before selection trims it.
        const COUNT: usize = 2 * size_of::<CountedFacetValue<'_>>();
        const COUNT_AND_NAME: usize = COUNT + size_of::<(String, i64, usize)>();

        if query.facet_limit == 0 {
            return 0;
        }
        let bytes_per_value = match query.sort_facet_values_by {
            FacetSortOrder::Count => COUNT,
            FacetSortOrder::Alpha => COUNT_AND_NAME,
        };
        let ids = (query.facets.iter()).filter_map(|name| self.facet_name_to_id.get(name));
        let limit = facet_buffer_limit(query.facet_limit);
        ids.filter_map(|&id| Some((id, self.facet_store.values(id)?)))
            .map(|(id, entries)| {
                let values = entries.len();
                // Values that occur once each are not counted. Otherwise there is a count per value, or a
                // bit per document as long as no column tells their values.
                let counts = if self.facet_store.known_singletons(id) {
                    0
                } else if self.facet_store.has_ordinals(id) {
                    values.saturating_mul(size_of::<u32>())
                } else {
                    let bits = to_index(self.header.doc_count) / 8;
                    bits.max(values.saturating_mul(size_of::<u32>()))
                };
                counts.saturating_add(values.min(limit).saturating_mul(bytes_per_value))
            })
            .max()
            .unwrap_or(0)
    }
}
