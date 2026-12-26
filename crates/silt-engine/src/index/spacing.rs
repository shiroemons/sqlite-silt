#![forbid(unsafe_code)]
//! Finds query words that documents write as several words, see [`crate::spacing`].
//!
//! The index has no term for such a word. A search therefore puts together the posting list that the term
//! would have, from the positions of its parts. All that comes after it, such as scoring and counting, then
//! treats the word like any other term.

use std::collections::hash_map::Entry;
use std::collections::{HashMap, HashSet};
use std::ops::Range;

use fst::Map;

use super::{
    Attempt, ExpandedTermItem, Index, NO_EXPANSION, SearchScratch, TermSource, TextRequest,
    effective_term_field_mask,
};
use crate::automaton::{TokenExpandOptions, VocabMatch, prefix_term_ids, word_start_ids};
use crate::error::{Result, SiltError};
use crate::format::{TermTableEntry, quantize_max_score_q16};
use crate::positions::{open_phrase_batch, open_phrase_bytes, visit_open_phrase, visit_phrase};
use crate::postings::{BLOCK_DOCS, PostingInput, PostingListEncoder};
use crate::query::{MatchKind, Query, TypoToleranceMode};
use crate::spacing::{
    self, MAX_OPEN_PART_POSTINGS, MAX_OPEN_PART_TERMS, MIN_OPEN_PART_CHARS, cuts, joined_words,
};
use crate::text::{QueryTokenSpec, is_single_kanji};
use crate::types::{ByteOffset, DocId, FieldId, TermId, to_index};
use crate::wand::PostingScorer;

/// Neighboring query words to look up as one.
#[derive(Debug, Clone, PartialEq, Eq, Hash)]
pub(super) struct JoinedToken {
    pub(super) text: String,
    pub(super) options: TokenExpandOptions,
    /// Whether the index matches the token inside of longer terms.
    pub(super) is_inside: bool,
}

/// A query word, or a synonym, that documents write as several words.
#[derive(Debug, Clone)]
pub(super) struct SplitWord {
    /// The words of the documents.
    pub(super) parts: Vec<String>,
    /// Whether the last part is only the start of a word.
    pub(super) is_open: bool,
    /// Posting list with the documents that have the parts one after the other. Its maximum scores are
    /// those of a term with an inverse document frequency of 1.
    pub(super) postings: Vec<u8>,
}

/// A term of the index that is a part of a word, or one of the words of a synonym.
#[derive(Debug, Clone, Copy)]
pub(super) struct KnownTerm<'w> {
    text: &'w str,
    id: TermId,
    pub(super) df: u32,
}

/// What the last part of a word can be.
#[derive(Debug, Clone)]
struct LastPart<'w> {
    text: &'w str,
    whole: Option<KnownTerm<'w>>,
    /// Longer terms that start with the part.
    longer: Range<u32>,
    /// Number of documents of `longer`, once [`Index::leave_out_common`] has counted them.
    longer_postings: Option<u64>,
}

/// One way to split a word into terms of the index.
#[derive(Debug, Clone)]
struct Split<'w> {
    head: Vec<KnownTerm<'w>>,
    last: LastPart<'w>,
}

impl Split<'_> {
    /// Returns the most documents that can have the word as it is, and with a longer last part.
    fn max_docs(&self) -> (u32, u32) {
        let head = self.head.iter().map(|term| term.df).min().unwrap_or(0);
        let whole = self.last.whole.map_or(0, |term| term.df);
        let longer = u32::try_from(self.last.longer_postings.unwrap_or(0)).unwrap_or(u32::MAX);
        (whole.min(head), longer.min(head))
    }
}

impl TextRequest<'_> {
    /// Returns whether words also match if documents have them with other separators.
    pub(super) fn ignores_spacing(&self) -> bool {
        self.query.typo_tolerance != TypoToleranceMode::False
    }

    /// Returns the words to look up for the token at `position` of `attempt` together with its neighbors.
    /// They are looked up like a single token, but without typos and synonyms.
    pub(super) fn joined_tokens(&self, attempt: Attempt<'_>, position: usize) -> Vec<JoinedToken> {
        if self.known_joined_words.is_empty() {
            return Vec::new();
        }
        let joined = joined_words(attempt.tokens, position).into_iter();
        joined
            .filter(|joined| self.known_joined_words.contains(&joined.text))
            .map(|joined| {
                let may_be_longer = spacing::may_be_longer(&joined.text);
                let token = QueryTokenSpec {
                    text: joined.text,
                    exact_only: false,
                    from_phrase: false,
                    chars: 0..0,
                };
                let allow_prefix = self
                    .expand_options(attempt, joined.last, &token)
                    .allow_prefix;
                JoinedToken {
                    is_inside: self.infix_scripts.match_token(&token.text),
                    text: token.text,
                    options: TokenExpandOptions {
                        allow_prefix: allow_prefix && may_be_longer,
                        max_typo_dist: 0,
                        enable_synonyms: false,
                    },
                }
            })
            .collect()
    }
}

impl Index {
    /// Returns the neighboring words of `tokens` that are one word in the index, which may be longer.
    ///
    /// Few are. Attempts then look up again only the tokens whose neighbors make a difference.
    pub(super) fn known_joined_words(
        &self,
        query: &Query,
        tokens: &[QueryTokenSpec],
    ) -> Result<HashSet<String>> {
        let mut known = HashSet::new();
        if query.typo_tolerance == TypoToleranceMode::False {
            return Ok(known);
        }
        for position in 0..tokens.len() {
            for joined in joined_words(tokens, position) {
                // The other words of the group find the same ones.
                if joined.last == position && self.is_known(&joined.text)? {
                    known.insert(joined.text);
                }
            }
        }
        Ok(known)
    }

    /// Returns whether a term is, starts with, or contains `word`.
    fn is_known(&self, word: &str) -> Result<bool> {
        // A single kanji is a part of so many words that it is hardly worth a look.
        if is_single_kanji(word) || self.lookup_term(word)?.is_some() {
            return Ok(true);
        }
        let long_enough = spacing::is_long_enough(word);
        let options = TokenExpandOptions {
            allow_prefix: long_enough,
            ..NO_EXPANSION
        };
        let vocab_bytes = self.vocab_range.slice(self.backing.as_bytes())?;
        let fst_map = Map::new(vocab_bytes)
            .map_err(|err| SiltError::InvalidFormat(format!("invalid FST vocabulary: {err}")))?;
        let term_count = self.header.term_count;
        let is_start = if long_enough {
            !prefix_term_ids(fst_map.as_fst(), word, term_count)?.is_empty()
        } else {
            !word_start_ids(fst_map.as_fst(), word, term_count)?.is_empty()
        };
        if is_start {
            return Ok(true);
        }
        let mut inside = Vec::new();
        if let Some(dictionary) = self.infix_dictionary_for_token(word)? {
            dictionary.extend_vocab_matches(&fst_map, word, options, false, &mut inside)?;
        }
        Ok(!inside.is_empty())
    }

    /// Returns the ways to split `token` that documents have.
    pub(super) fn split_token(
        &self,
        request: &TextRequest<'_>,
        token: &QueryTokenSpec,
        options: TokenExpandOptions,
        scratch: &mut SearchScratch,
    ) -> Result<Vec<ExpandedTermItem>> {
        let mut found = Vec::new();
        // Ways to split the word often end with the same part.
        let mut docs_by_last_part = HashMap::new();
        for split in self.splits(request, token, options)? {
            if let Some(whole) = split.last.whole {
                let mut terms = split.head.clone();
                terms.push(whole);
                found.extend(self.phrase_term(request, &terms, MatchKind::Spacing)?);
            }
            if !split.last.longer.is_empty() {
                let mut postings = PostingCollector::new(self);
                let last_docs = match docs_by_last_part.entry(split.last.text) {
                    Entry::Occupied(known) => known.into_mut(),
                    Entry::Vacant(unknown) => {
                        let docs = self.docs_of_terms(split.last.longer.clone(), scratch)?;
                        unknown.insert(docs)
                    }
                };
                let head: Vec<TermId> = split.head.iter().map(|term| term.id).collect();
                visit_open_phrase(
                    self.positions()?,
                    self.header.term_count,
                    &head,
                    split.last.longer.clone(),
                    last_docs,
                    open_phrase_batch(split.max_docs().1),
                    |doc_id, field_id, count| postings.push(doc_id, field_id, count),
                )?;
                let head = split.head.iter().map(|term| term.text);
                let parts = head.chain([split.last.text]).map(str::to_owned).collect();
                found.extend(postings.finish(request, MatchKind::Prefix, parts, true)?);
            }
        }
        Ok(found)
    }

    /// Returns the documents that have `terms` one after the other as if these were a single term, or
    /// `None` if there are none.
    pub(super) fn phrase_term(
        &self,
        request: &TextRequest<'_>,
        terms: &[KnownTerm<'_>],
        kind: MatchKind,
    ) -> Result<Option<ExpandedTermItem>> {
        let ids: Vec<TermId> = terms.iter().map(|term| term.id).collect();
        let mut postings = PostingCollector::new(self);
        visit_phrase(
            self.positions()?,
            self.header.term_count,
            &ids,
            |doc_id, field_id, count| postings.push(doc_id, field_id, count),
        )?;
        let parts = terms.iter().map(|term| term.text.to_owned()).collect();
        postings.finish(request, kind, parts, false)
    }

    /// Returns about how many bytes a [`SplitWord`] takes that `docs` documents have.
    pub(super) fn phrase_bytes(&self, docs: u32) -> usize {
        /// Document, fields, and size of the block, for each document.
        const POSTING: usize = 8;
        /// Frequency in a field, which is at most 1,000.
        const FREQUENCY: usize = 2;
        let per_doc = (self.metadata.text_fields.len())
            .saturating_mul(FREQUENCY)
            .saturating_add(POSTING);
        to_index(docs).saturating_mul(per_doc)
    }

    /// Returns about how many bytes the results of [`Self::split_token`] take, and finding them.
    pub(super) fn split_bytes(
        &self,
        request: &TextRequest<'_>,
        token: &QueryTokenSpec,
        options: TokenExpandOptions,
    ) -> Result<usize> {
        let bitmap = to_index(self.header.doc_count).div_ceil(8);
        let mut bytes = 0_usize;
        let mut last_parts = HashSet::new();
        let mut largest_batch = 0_usize;
        for split in self.splits(request, token, options)? {
            let (whole, longer) = split.max_docs();
            let postings = split.last.longer_postings.unwrap_or(0);
            if longer > 0 {
                largest_batch = largest_batch.max(open_phrase_batch(longer));
                if last_parts.insert(split.last.text) {
                    // Documents of this part, which are 2 bytes each in a sparse bitmap.
                    let sparse = usize::try_from(postings.saturating_mul(2)).unwrap_or(usize::MAX);
                    bytes = bytes.saturating_add(sparse.min(bitmap));
                }
            }
            bytes = (bytes.saturating_add(self.phrase_bytes(whole)))
                .saturating_add(self.phrase_bytes(longer));
        }
        if largest_batch > 0 {
            bytes = bytes.saturating_add(open_phrase_bytes(largest_batch));
        }
        Ok(bytes)
    }

    /// Returns the ways to split `token` into terms of the index. Documents do not need to have these one
    /// after the other.
    fn splits<'w>(
        &self,
        request: &TextRequest<'_>,
        token: &'w QueryTokenSpec,
        options: TokenExpandOptions,
    ) -> Result<Vec<Split<'w>>> {
        // Without positions, all documents that have the parts anywhere would match.
        if token.exact_only || !request.ignores_spacing() || self.positions_range.is_none() {
            return Ok(Vec::new());
        }
        let word = token.text.as_str();
        let cuts = cuts(word);
        let mut lasts = Vec::with_capacity(cuts.len());
        for cut in &cuts {
            lasts.push(self.last_part(word, cut.start, options.allow_prefix)?);
        }

        let mut splits = Vec::new();
        for (idx, cut) in cuts.iter().enumerate() {
            let Some(first) = self.known_part(word, 0..cut.end)? else {
                continue;
            };
            for (last_idx, last_cut) in cuts.iter().enumerate().skip(idx) {
                let Some(last) = lasts.get_mut(last_idx).filter(|last| last.can_match()) else {
                    continue;
                };
                let mut head = vec![first];
                if last_idx > idx {
                    let Some(second) = self.known_part(word, cut.start..last_cut.end)? else {
                        continue;
                    };
                    head.push(second);
                }
                self.leave_out_common(last)?;
                if last.can_match() {
                    let last = last.clone();
                    splits.push(Split { head, last });
                }
            }
        }
        Ok(splits)
    }

    fn known_part<'w>(&self, word: &'w str, part: Range<usize>) -> Result<Option<KnownTerm<'w>>> {
        word.get(part)
            .map_or(Ok(None), |text| self.known_term(text))
    }

    /// Returns the term `text` if a document has it.
    pub(super) fn known_term<'w>(&self, text: &'w str) -> Result<Option<KnownTerm<'w>>> {
        let found = self.lookup_term(text)?;
        Ok(found
            .filter(|(_, entry)| entry.df > 0 && entry.block_count > 0)
            .map(|(id, entry)| KnownTerm {
                text,
                id,
                df: entry.df,
            }))
    }

    /// Returns what the part of `word` from `start` on can be. It only is the start of longer terms if
    /// `may_be_open`.
    fn last_part<'w>(
        &self,
        word: &'w str,
        start: usize,
        may_be_open: bool,
    ) -> Result<LastPart<'w>> {
        let text = word.get(start..).unwrap_or_default();
        let whole = self.known_part(word, start..word.len())?;
        let mut longer = 0..0;
        if may_be_open && text.chars().count() >= MIN_OPEN_PART_CHARS {
            let vocab_bytes = self.vocab_range.slice(self.backing.as_bytes())?;
            let fst_map = Map::new(vocab_bytes).map_err(|err| {
                SiltError::InvalidFormat(format!("invalid FST vocabulary: {err}"))
            })?;
            longer = prefix_term_ids(fst_map.as_fst(), text, self.header.term_count)?;
            // IDs follow the order of the terms, so the part itself comes before all longer ones.
            if whole.is_some_and(|whole| whole.id.as_u32() == longer.start) {
                longer.start = longer.start.saturating_add(1);
            }
        }
        Ok(LastPart {
            text,
            whole,
            longer,
            longer_postings: None,
        })
    }

    /// Takes the longer terms out of `last` if they are too many or occur too often.
    fn leave_out_common(&self, last: &mut LastPart<'_>) -> Result<()> {
        if last.longer_postings.is_some() {
            return Ok(());
        }
        let mut postings = 0_u64;
        if last.longer.len() <= MAX_OPEN_PART_TERMS {
            for id in last.longer.clone().map(TermId) {
                postings = postings.saturating_add(u64::from(self.read_term_entry(id)?.df));
            }
        }
        if last.longer.len() > MAX_OPEN_PART_TERMS || postings > MAX_OPEN_PART_POSTINGS {
            last.longer = 0..0;
            postings = 0;
        }
        last.longer_postings = Some(postings);
        Ok(())
    }

    fn docs_of_terms(
        &self,
        ids: Range<u32>,
        scratch: &mut SearchScratch,
    ) -> Result<roaring::RoaringBitmap> {
        let mut items = Vec::with_capacity(ids.len());
        for id in ids.map(TermId) {
            items.push(ExpandedTermItem {
                matched: VocabMatch {
                    term: None,
                    term_id: id,
                    kind: MatchKind::Prefix,
                    also_synonym: false,
                    matched_chars: None,
                },
                entry: self.read_term_entry(id)?,
                field_mask: u16::MAX,
                source: TermSource::Token,
            });
        }
        self.collect_group_doc_ids(&items, scratch)
    }

    fn positions(&self) -> Result<&[u8]> {
        self.positions_range
            .map_or(Ok(&[]), |range| range.slice(self.backing.as_bytes()))
    }
}

impl LastPart<'_> {
    fn can_match(&self) -> bool {
        self.whole.is_some() || !self.longer.is_empty()
    }
}

/// Makes a posting list out of the places where documents have the parts of a word.
struct PostingCollector<'i> {
    index: &'i Index,
    encoder: PostingListEncoder,
    /// Postings that are not encoded yet. The last one can get further fields.
    block: Vec<PostingInput>,
    df: u32,
}

impl<'i> PostingCollector<'i> {
    fn new(index: &'i Index) -> Self {
        Self {
            index,
            encoder: PostingListEncoder::default(),
            block: Vec::new(),
            df: 0,
        }
    }

    /// Adds `count` occurrences in a field. The fields have to come in ascending order.
    fn push(&mut self, doc_id: DocId, field_id: FieldId, count: u32) -> Result<()> {
        let bit = 1_u16.checked_shl(u32::from(field_id.as_u16())).unwrap_or(0);
        if let Some(posting) = self.block.last_mut()
            && posting.doc_id == doc_id
        {
            posting.field_mask |= bit;
            posting.field_tfs.push(count);
            return Ok(());
        }
        if self.block.len() == BLOCK_DOCS {
            self.encode_block()?;
        }
        self.df = self.df.saturating_add(1);
        self.block.push(PostingInput {
            doc_id,
            field_mask: bit,
            field_tfs: vec![count],
            score: 0.0,
        });
        Ok(())
    }

    fn encode_block(&mut self) -> Result<()> {
        for posting in &mut self.block {
            let (mask, tfs) = (posting.field_mask, &posting.field_tfs);
            // How rare the word is turns out only at the end.
            posting.score = self.index.score_posting(posting.doc_id, mask, tfs, 1.0)?;
        }
        self.encoder.push_block(&self.block)?;
        self.block.clear();
        Ok(())
    }

    fn finish(
        mut self,
        request: &TextRequest<'_>,
        kind: MatchKind,
        parts: Vec<String>,
        is_open: bool,
    ) -> Result<Option<ExpandedTermItem>> {
        if self.df == 0 {
            return Ok(None);
        }
        self.encode_block()?;
        let field_mask = effective_term_field_mask(
            kind,
            request.scoring_field_mask,
            request.disable_typo_field_mask,
        );
        let posting_len = u32::try_from(self.encoder.out.len())
            .map_err(|_| SiltError::InvalidFormat("posting list exceeds u32::MAX".to_owned()))?;
        Ok((field_mask != 0).then(|| ExpandedTermItem {
            matched: VocabMatch {
                term: Some(parts.join(" ")),
                // The index has no such term.
                term_id: TermId(u32::MAX),
                kind,
                also_synonym: false,
                matched_chars: None,
            },
            entry: TermTableEntry {
                df: self.df,
                posting_len,
                posting_offset: ByteOffset(0),
                max_score_q16: quantize_max_score_q16(self.encoder.max_term_score),
                reserved: 0,
                block_count: self.encoder.block_count,
            },
            field_mask,
            source: TermSource::Split(Box::new(SplitWord {
                parts,
                is_open,
                postings: self.encoder.out,
            })),
        }))
    }
}
