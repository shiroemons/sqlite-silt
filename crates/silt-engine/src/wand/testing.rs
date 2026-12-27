#![forbid(unsafe_code)]
//! Posting lists with known scores for the tests of the different ways to retrieve documents.

use std::collections::BTreeMap;

use roaring::RoaringBitmap;

use super::{GroupCursor, PostingScorer, Rarity, TermCursor};
use crate::error::Result;
use crate::format::{TermTableEntry, quantize_max_score_q16};
use crate::postings::{PostingInput, encode_posting_list};
use crate::query::MatchKind;
use crate::types::{ByteOffset, DocId};

/// Scores every posting by its term frequency in an index of the given size, as if the terms
/// had an idf of one before their rarity was limited.
pub(super) struct TfScorer(pub(super) u32);

impl PostingScorer for TfScorer {
    fn score_posting(&self, _: DocId, _: u16, tfs: &[u32], idf: f64) -> Result<f64> {
        Ok(tfs.iter().copied().map(f64::from).sum::<f64>() * idf)
    }

    fn doc_count(&self) -> u32 {
        self.0
    }
}

pub(super) const fn limited_to(share: f64) -> Rarity {
    Rarity { idf: share, share }
}

/// A posting list with the kind its term matched by.
pub(super) struct TestTerm {
    kind: MatchKind,
    /// Part of its rarity that counts.
    share: f64,
    pub(super) bytes: Vec<u8>,
    entry: TermTableEntry,
    /// Score before decay per document.
    scores: BTreeMap<u32, f64>,
}

impl TestTerm {
    pub(super) fn new(kind: MatchKind, share: f64, frequencies: BTreeMap<u32, u32>) -> Self {
        let postings: Vec<PostingInput> = frequencies
            .iter()
            .map(|(&doc_id, &tf)| PostingInput {
                doc_id: DocId(doc_id),
                field_mask: 1,
                field_tfs: vec![tf],
                score: f64::from(tf),
            })
            .collect();
        let (bytes, block_count, max_score) = encode_posting_list(&postings).unwrap();
        let entry = TermTableEntry {
            posting_offset: ByteOffset(0),
            posting_len: 0,
            df: u32::try_from(postings.len()).unwrap(),
            block_count,
            max_score_q16: quantize_max_score_q16(max_score),
            reserved: 0,
        };
        let frequencies = frequencies.into_iter();
        let scores = frequencies.map(|(doc, tf)| (doc, f64::from(tf) * share));
        Self {
            kind,
            share,
            bytes,
            entry,
            scores: scores.collect(),
        }
    }
}

pub(super) fn cursors<'a>(groups: &'a [Vec<TestTerm>]) -> Vec<GroupCursor<'a>> {
    let open = |term: &'a TestTerm| {
        let rarity = limited_to(term.share);
        TermCursor::open("".into(), term.kind, term.entry, &term.bytes, rarity).unwrap()
    };
    (0..)
        .zip(groups)
        .map(|(pos, terms)| GroupCursor::new(pos, String::new(), terms.iter().map(open).collect()))
        .collect()
}

/// Adds up the best term of every group for each allowed document.
pub(super) fn scan(groups: &[Vec<TestTerm>], allowed: &RoaringBitmap) -> BTreeMap<u32, f64> {
    let mut totals = BTreeMap::new();
    for terms in groups {
        let mut best: BTreeMap<u32, f64> = BTreeMap::new();
        for term in terms {
            for (&doc_id, score) in &term.scores {
                let slot = best.entry(doc_id).or_default();
                *slot = slot.max(score * term.kind.decay());
            }
        }
        for (doc_id, score) in best {
            if allowed.contains(doc_id) {
                *totals.entry(doc_id).or_default() += score;
            }
        }
    }
    totals
}
