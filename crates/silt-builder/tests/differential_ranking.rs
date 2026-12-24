#![forbid(unsafe_code)]
//! Checks searches in indexes with other values for BM25 against the reference engine.
//!
//! The index contains the largest score of each block of postings, and skips blocks that cannot reach
//! the best hits. With a wrong value, hits would be missing.

use std::error::Error;

use silt_builder::{BuildDocument, BuildSchema, build_to_bytes};
use silt_engine::{
    CatalogPreset, Index, Query, ReferenceDocument, ReferenceEngine, ReferenceSchema,
    SearchScratch, SyntheticCatalogIter, SyntheticItem,
};

fn compare_with_reference(bm25_k1: f64) -> Result<(), Box<dyn Error>> {
    let items: Vec<SyntheticItem> =
        SyntheticCatalogIter::with_default_seed(CatalogPreset::Custom(3_000)).collect();
    let docs: Vec<BuildDocument> = items.iter().map(BuildDocument::from_synthetic).collect();
    let words = items
        .iter()
        .step_by(150)
        .filter_map(|item| item.title.split_whitespace().next());
    let mut texts: Vec<String> = words.map(str::to_owned).collect();
    let more = [
        "マグカップ",
        "まぐかっぷ 陶器",
        "陶器 マグカップ 日本製",
        "Apple MacBook Pro M3",
        "mabcook",
        "book",
        "カップ",
        "財布 財布",
    ];
    texts.extend(more.map(str::to_owned));

    let mut scratch = SearchScratch::new();
    for bm25_b in [0.0, 0.75, 1.0] {
        let schema = BuildSchema {
            bm25_k1,
            bm25_b,
            ..BuildSchema::default_ec_catalog()
        };
        let index = Index::from_bytes(build_to_bytes(&schema, &docs)?.0)?;
        let schema = ReferenceSchema {
            bm25_k1,
            bm25_b,
            ..ReferenceSchema::default_ec_catalog()
        };
        let reference = items.iter().map(ReferenceDocument::from_synthetic);
        let reference = ReferenceEngine::new(schema, reference);

        for text in &texts {
            // Few candidates let the index skip the most.
            for (limit, candidate_limit) in [(3, 3), (20, 500)] {
                let query = Query {
                    q: text.clone(),
                    limit,
                    candidate_limit,
                    ..Query::default()
                };
                let actual = index.search_with_scratch(&query, &mut scratch)?;
                let expected = reference.search(&query)?;
                let label = format!("k1 = {bm25_k1}, b = {bm25_b}, {limit} hits for `{text}`");
                assert_eq!(actual.total_hits, expected.total_hits, "{label}");
                assert_eq!(actual.hits.len(), expected.hits.len(), "{label}");
                for (got, want) in actual.hits.iter().zip(&expected.hits) {
                    assert_eq!(got.external_id, want.external_id, "{label}");
                    assert!((got.score - want.score).abs() <= 1e-5, "{label}");
                }
            }
        }
    }
    Ok(())
}

#[test]
fn how_often_a_word_occurs_does_not_count() -> Result<(), Box<dyn Error>> {
    compare_with_reference(0.0)
}

#[test]
fn field_lengths_count_from_not_at_all_to_fully() -> Result<(), Box<dyn Error>> {
    compare_with_reference(1.2)
}

#[test]
fn the_largest_k1_matches_the_reference() -> Result<(), Box<dyn Error>> {
    compare_with_reference(10.0)
}
