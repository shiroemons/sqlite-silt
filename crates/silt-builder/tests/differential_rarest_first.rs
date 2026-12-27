#![forbid(unsafe_code)]
//! Differential verification of queries that combine a rare token with one that expands to hundreds of
//! terms (`市ヶ谷駅` looks for `市`, `ヶ`, and `谷駅`).
//!
//! The documents of the rare token are scored first, and often no other document is. Hits, scores, facets,
//! and ties must still agree 100% with the brute-force `ReferenceEngine`.

use std::collections::BTreeMap;

use silt_builder::{BuildDocument, BuildSchema, Result, build_to_bytes};
use silt_engine::{
    CatalogPreset, FilterPredicate, Index, Query, ReferenceDocument, ReferenceEngine,
    ReferenceSchema, SearchScratch, SortSpec, SyntheticCatalogIter, SyntheticItem,
};

const DOC_COUNT: u32 = 16_000;

/// Different kanji for different numbers below 900.
fn kanji(idx: usize) -> char {
    let code = 0x4E00_usize.saturating_add(idx.saturating_mul(7));
    u32::try_from(code)
        .ok()
        .and_then(char::from_u32)
        .unwrap_or('一')
}

/// Towns named after hundreds of kanji, evenly spread over all documents, and a few that contain the words
/// of the queries.
fn town_catalog() -> Vec<SyntheticItem> {
    SyntheticCatalogIter::with_default_seed(CatalogPreset::Custom(DOC_COUNT))
        .enumerate()
        .map(|(idx, mut item)| {
            let town = kanji(idx.wrapping_mul(7_919) % 880);
            item.title = format!("{town}市 {}", kanji(idx % 877));
            item.description = String::new();
            if idx % 90 == 7 {
                item.title.push_str(" 市ヶ谷駅");
            }
            if idx % 101 == 3 {
                item.title.push_str(" 四ツ谷駅前");
            }
            if idx % 67 == 5 {
                item.description = "ヶ 岳".repeat(idx % 3);
            }
            item
        })
        .collect()
}

fn query(q: &str) -> Query {
    Query {
        q: q.to_owned(),
        facets: vec!["category_id".to_owned(), "brand_id".to_owned()],
        ..Query::default()
    }
}

/// Queries, and whether only the documents of their rarest token have to be scored.
fn cases() -> Result<Vec<(&'static str, bool, Query)>> {
    let brands = BTreeMap::from([(
        "category_id".to_owned(),
        FilterPredicate::In(vec![10, 20, 30]),
    )]);
    Ok(vec![
        ("place", true, query("市ヶ谷駅")),
        ("spaces", true, query("谷駅 市")),
        (
            "second page",
            true,
            Query {
                offset: 20,
                limit: 30,
                ..query("市ヶ谷駅")
            },
        ),
        (
            "more hits than documents with the rarest token",
            false,
            Query {
                limit: 900,
                ..query("市ヶ谷駅")
            },
        ),
        (
            "every token",
            true,
            Query {
                match_all_terms: true,
                ..query("市ヶ谷駅")
            },
        ),
        (
            "filter",
            true,
            Query {
                filter: brands,
                ..query("市ヶ谷駅")
            },
        ),
        (
            "ties decided by a price",
            true,
            Query {
                sort: vec![
                    SortSpec::parse("_score:desc")?,
                    SortSpec::parse("price_yen:asc")?,
                ],
                ..query("谷駅 市")
            },
        ),
        (
            "lowest scores first",
            false,
            Query {
                sort: vec![SortSpec::parse("_score:asc")?],
                ..query("市ヶ谷駅")
            },
        ),
        (
            "lowest price first",
            false,
            Query {
                sort: vec![SortSpec::parse("price_yen:asc")?],
                ..query("市ヶ谷駅")
            },
        ),
        ("rarest token is not enough", false, query("岳 市 ヶ")),
    ])
}

/// Checks every third case, so that the slow reference engine runs on several threads.
fn assert_cases_match_reference(first: usize) -> Result<()> {
    let items = town_catalog();
    let docs: Vec<BuildDocument> = items.iter().map(BuildDocument::from_synthetic).collect();
    let (bytes, _) = build_to_bytes(&BuildSchema::default_ec_catalog(), &docs)?;
    let index = Index::from_bytes(bytes)?;
    let reference = ReferenceEngine::new(
        ReferenceSchema::default_ec_catalog(),
        items.iter().map(ReferenceDocument::from_synthetic),
    );
    let with_rarest = items.iter().filter(|item| item.title.contains("谷駅"));
    let with_rarest = u64::try_from(with_rarest.count()).unwrap_or(0);
    let mut scratch = SearchScratch::default();
    for (label, only_rarest, q) in cases()?.into_iter().skip(first).step_by(3) {
        let (actual, stats) = index.search_with_stats(&q, &mut scratch)?;
        if only_rarest {
            assert!(
                (1..=with_rarest).contains(&stats.docs_scored),
                "{label}: scored {} documents",
                stats.docs_scored
            );
        }
        let expected = reference.search(&q)?;
        assert_eq!(actual.total_hits, expected.total_hits, "{label}: total");
        assert_eq!(actual.facets, expected.facets, "{label}: facets");
        assert_eq!(actual.hits.len(), expected.hits.len(), "{label}: hits");
        for (rank, (got, want)) in actual.hits.iter().zip(&expected.hits).enumerate() {
            assert_eq!(got.external_id, want.external_id, "{label}: id at {rank}");
            assert!(
                (got.score - want.score).abs() <= 1e-5,
                "{label}: score at {rank} (got={}, want={})",
                got.score,
                want.score
            );
        }
    }
    Ok(())
}

#[test]
fn a_rare_and_a_broad_token_match_the_reference_engine_1_of_3() -> Result<()> {
    assert_cases_match_reference(0)
}

#[test]
fn a_rare_and_a_broad_token_match_the_reference_engine_2_of_3() -> Result<()> {
    assert_cases_match_reference(1)
}

#[test]
fn a_rare_and_a_broad_token_match_the_reference_engine_3_of_3() -> Result<()> {
    assert_cases_match_reference(2)
}
