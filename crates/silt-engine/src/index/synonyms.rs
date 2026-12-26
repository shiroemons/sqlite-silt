#![forbid(unsafe_code)]
//! Finds synonyms that have several words, and synonyms of several words of a query.
//!
//! Synonyms of a single word that are single words themselves are terms of the index, which
//! [`crate::automaton`] looks up along with everything else that a word matches.

use super::spacing::KnownTerm;
use super::{Attempt, ExpandedTermItem, Index, TextRequest, effective_term_field_mask};
use crate::automaton::TokenExpandOptions;
use crate::error::Result;
use crate::query::{MatchKind, Query};
use crate::text::{QueryTokenSpec, tokenize_query};

/// Neighboring words of a query that have synonyms as a whole.
#[derive(Debug, Clone)]
pub(super) struct SynonymRun {
    /// The words with a space between them.
    words: String,
    word_count: usize,
    synonyms: Vec<String>,
}

/// Returns whether `tokens` start with `words`, which have a space between them, and none is quoted.
fn starts_with(tokens: &[QueryTokenSpec], words: &str) -> bool {
    let mut tokens = tokens.iter();
    words
        .split(' ')
        .all(|word| (tokens.next()).is_some_and(|token| !token.exact_only && token.text == word))
}

impl TextRequest<'_> {
    /// Returns the synonyms of all words that the token at `position` of `attempt` belongs to.
    pub(super) fn run_synonyms(&self, attempt: Attempt<'_>, position: usize) -> Vec<String> {
        let mut found: Vec<String> = Vec::new();
        for run in &self.synonym_runs {
            let first = position.saturating_add(1).saturating_sub(run.word_count);
            let is_here = (first..=position)
                .filter_map(|start| attempt.tokens.get(start..))
                .any(|tokens| starts_with(tokens, &run.words));
            if is_here {
                found.extend(run.synonyms.iter().cloned());
            }
        }
        found
    }
}

impl Index {
    /// Returns the neighboring words of `tokens` that have synonyms as a whole, each only once.
    pub(super) fn synonym_runs(&self, query: &Query, tokens: &[QueryTokenSpec]) -> Vec<SynonymRun> {
        let synonyms = &self.metadata.synonyms;
        if !query.enable_synonyms || synonyms.is_empty() {
            return Vec::new();
        }
        let mut runs: Vec<SynonymRun> = Vec::new();
        for start in 0..tokens.len().saturating_sub(1) {
            let rest = tokens.get(start..).unwrap_or_default();
            let Some(first) = rest.first() else {
                continue;
            };
            let prefix = format!("{} ", first.text);
            let candidates = (synonyms.range(prefix.clone()..))
                .take_while(|(words, _)| words.starts_with(prefix.as_str()));
            for (words, synonyms) in candidates {
                if starts_with(rest, words) && runs.iter().all(|run| run.words != *words) {
                    runs.push(SynonymRun {
                        words: words.clone(),
                        word_count: words.split(' ').count(),
                        synonyms: synonyms.clone(),
                    });
                }
            }
        }
        runs
    }

    /// Returns the terms that are a synonym of several words, which `run_synonyms` lists.
    pub(super) fn single_word_synonyms(
        &self,
        request: &TextRequest<'_>,
        run_synonyms: &[String],
    ) -> Result<Vec<ExpandedTermItem>> {
        let field_mask = synonym_field_mask(request);
        let mut found = Vec::new();
        if field_mask == 0 {
            return Ok(found);
        }
        for synonym in run_synonyms {
            if let [word] = tokenize_query(synonym).as_slice()
                && let Some(mut item) = self.exact_term(word, field_mask)?
            {
                item.matched.kind = MatchKind::Synonym;
                found.push(item);
            }
        }
        Ok(found)
    }

    /// Returns the synonyms of `token`, and those in `run_synonyms`, that documents have as several
    /// words one after the other.
    pub(super) fn phrase_synonyms(
        &self,
        request: &TextRequest<'_>,
        token: &QueryTokenSpec,
        options: TokenExpandOptions,
        run_synonyms: &[String],
    ) -> Result<Vec<ExpandedTermItem>> {
        let mut found = Vec::new();
        if synonym_field_mask(request) == 0 {
            return Ok(found);
        }
        for words in self.synonym_phrases(token, options, run_synonyms) {
            if let Some(terms) = self.known_terms(&words)? {
                found.extend(self.phrase_term(request, &terms, MatchKind::Synonym)?);
            }
        }
        Ok(found)
    }

    /// Returns about how many bytes the results of [`Self::phrase_synonyms`] take.
    pub(super) fn synonym_bytes(
        &self,
        token: &QueryTokenSpec,
        options: TokenExpandOptions,
        run_synonyms: &[String],
    ) -> Result<usize> {
        let mut bytes = 0_usize;
        for words in self.synonym_phrases(token, options, run_synonyms) {
            if let Some(terms) = self.known_terms(&words)? {
                let docs = terms.iter().map(|term| term.df).min().unwrap_or(0);
                bytes = bytes.saturating_add(self.phrase_bytes(docs));
            }
        }
        Ok(bytes)
    }

    /// Returns the words of all synonyms that have several, each only once.
    fn synonym_phrases(
        &self,
        token: &QueryTokenSpec,
        options: TokenExpandOptions,
        run_synonyms: &[String],
    ) -> Vec<Vec<String>> {
        // Without positions, all documents that have the words anywhere would match.
        if self.positions_range.is_none() {
            return Vec::new();
        }
        let own = (self.metadata.synonyms.get(&token.text)).filter(|_| options.enable_synonyms);
        let mut phrases: Vec<Vec<String>> = (own.into_iter().flatten().chain(run_synonyms))
            .map(|synonym| tokenize_query(synonym))
            .filter(|words| words.len() > 1)
            .collect();
        phrases.sort_unstable();
        phrases.dedup();
        phrases
    }

    /// Returns the terms of `words`, or `None` if no document has one of them.
    fn known_terms<'w>(&self, words: &'w [String]) -> Result<Option<Vec<KnownTerm<'w>>>> {
        words.iter().map(|word| self.known_term(word)).collect()
    }
}

/// Returns the text fields in which synonyms count.
const fn synonym_field_mask(request: &TextRequest<'_>) -> u16 {
    effective_term_field_mask(
        MatchKind::Synonym,
        request.scoring_field_mask,
        request.disable_typo_field_mask,
    )
}
