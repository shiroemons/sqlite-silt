#![forbid(unsafe_code)]
//! Differential verification of queries that match thousands of documents.
//!
//! From about 4,000 candidates on, retrieval works on flat arrays over ranges of documents. Smaller
//! test catalogs never get there, so this one has words of every frequency and more documents than
//! two such ranges hold. Explained queries are still scored one document at a time, which gives a
//! second implementation to compare with, down to the last bit of each score.

use std::collections::BTreeMap;

use silt_builder::{BuildDocument, BuildSchema, Result, build_to_bytes};
use silt_engine::{
    CatalogPreset, DistinctConfig, FilterPredicate, Index, NumericRange, Query, QueryType,
    ReferenceDocument, ReferenceEngine, ReferenceSchema, SearchResponse, SearchScratch, SortSpec,
    SyntheticCatalogIter, SyntheticItem,
};

const DOC_COUNT: u32 = 9_000;

/// `common` is everywhere and `half`, `fifth`, and `rare` get scarcer. `edge` marks the documents that
/// start a posting block of `common`, `late` starts in the last window, and `mini…` spells 400
/// different words. Repetitions and filler words vary the scores.
fn catalog() -> Vec<SyntheticItem> {
    SyntheticCatalogIter::with_default_seed(CatalogPreset::Custom(DOC_COUNT))
        .zip(0_u32..)
        .map(|(mut item, id)| {
            let mixed = id.wrapping_mul(2_654_435_761) >> 16;
            let mut title = vec!["common"; if mixed.is_multiple_of(11) { 3 } else { 1 }];
            if mixed.is_multiple_of(2) {
                title.push("half");
            }
            if mixed.is_multiple_of(5) {
                title.extend(["fifth", "fifth"]);
            }
            if mixed.is_multiple_of(301) {
                title.push("rare");
            }
            if id.is_multiple_of(128) {
                title.push("edge");
            }
            if id >= 8_400 {
                title.push("late");
            }
            if mixed.is_multiple_of(7) {
                title.extend(["filler"; 4]);
            }
            item.title = format!("{} mini{:03}", title.join(" "), mixed % 400);
            if mixed.is_multiple_of(3) {
                item.description = format!("common half {}", item.description);
            }
            item
        })
        .collect()
}

fn query(q: &str) -> Query {
    Query {
        q: q.to_owned(),
        limit: 40,
        ..Query::default()
    }
}

fn all_terms(q: &str) -> Query {
    Query {
        match_all_terms: true,
        ..query(q)
    }
}

fn ranking_cases() -> Vec<(&'static str, Query)> {
    vec![
        ("one term in every document", query("common")),
        ("strong and weak terms", query("common rare")),
        ("weak term first", query("half fifth rare common")),
        ("term confined to one window", query("late common")),
        ("hits at block starts", query("edge common")),
        ("intersection", all_terms("common fifth")),
        ("sparse intersection", all_terms("rare common")),
        (
            "only the best hit",
            Query {
                limit: 1,
                ..query("fifth common")
            },
        ),
        (
            "page across equal scores",
            Query {
                offset: 6_000,
                candidate_limit: 0,
                ..query("common half")
            },
        ),
        (
            "last page",
            Query {
                offset: 8_980,
                candidate_limit: 0,
                ..query("common")
            },
        ),
        ("wide prefix", query("mini")),
        (
            "wide prefix and common term",
            Query {
                query_type: QueryType::PrefixAll,
                ..query("mini common")
            },
        ),
    ]
}

fn combination_cases() -> Result<Vec<(&'static str, Query)>> {
    let in_categories = |ids: &[i64]| {
        BTreeMap::from([("category_id".to_owned(), FilterPredicate::In(ids.to_vec()))])
    };
    let price_filter = BTreeMap::from([(
        "price_yen".to_owned(),
        FilterPredicate::Range(NumericRange {
            gte: Some(3_000.0),
            ..NumericRange::default()
        }),
    )]);
    Ok(vec![
        (
            "facets",
            Query {
                facets: vec!["category_id".to_owned(), "brand_id".to_owned()],
                ..query("common half")
            },
        ),
        (
            "narrow filter",
            Query {
                filter: in_categories(&[10]),
                ..query("common half")
            },
        ),
        (
            "broad filter",
            Query {
                filter: price_filter,
                ..query("mini")
            },
        ),
        (
            "restricted field",
            Query {
                restrict_searchable_attributes: Some(vec!["description".to_owned()]),
                ..query("common half")
            },
        ),
        (
            "excluded documents",
            Query {
                exclude: (100_000..100_200).collect(),
                ..query("common fifth")
            },
        ),
        (
            "boost over all candidates",
            Query {
                boost: BTreeMap::from([("sales_30d".to_owned(), 0.4)]),
                ..query("fifth common")
            },
        ),
        (
            "distinct",
            Query {
                distinct: Some(DistinctConfig::count(1)),
                attribute_for_distinct: Some("brand_id".to_owned()),
                ..query("common half")
            },
        ),
        (
            "sort by price",
            Query {
                sort: vec![SortSpec::parse("price_yen:asc")?],
                ..query("half")
            },
        ),
    ])
}

fn assert_same_hits(label: &str, got: &SearchResponse, want: &SearchResponse, max_difference: f64) {
    assert_eq!(got.total_hits, want.total_hits, "{label}: total");
    assert_eq!(got.facets, want.facets, "{label}: facets");
    assert_eq!(got.hits.len(), want.hits.len(), "{label}: hits.len");
    for (rank, (got, want)) in got.hits.iter().zip(&want.hits).enumerate() {
        assert_eq!(got.external_id, want.external_id, "{label}: id at {rank}");
        assert!(
            (got.score - want.score).abs() <= max_difference,
            "{label}: score at {rank} (got={}, want={})",
            got.score,
            want.score
        );
    }
}

fn assert_cases_agree(
    cases: &[(&'static str, Query)],
    selected: impl Fn(usize) -> bool,
) -> Result<()> {
    let items = catalog();
    let docs: Vec<BuildDocument> = items.iter().map(BuildDocument::from_synthetic).collect();
    let (bytes, _) = build_to_bytes(&BuildSchema::default_ec_catalog(), &docs)?;
    let index = Index::from_bytes(bytes)?;
    let reference = ReferenceEngine::new(
        ReferenceSchema::default_ec_catalog(),
        items.iter().map(ReferenceDocument::from_synthetic),
    );
    let mut scratch = SearchScratch::new();
    for (_, (label, query)) in (0..).zip(cases).filter(|(idx, _)| selected(*idx)) {
        let actual = index.search_with_scratch(query, &mut scratch)?;
        assert!(!actual.hits.is_empty(), "{label}: must exercise retrieval");
        assert_same_hits(label, &actual, &reference.search(query)?, 1e-5);
        let explained = index.search_with_scratch(
            &Query {
                explain: true,
                ..query.clone()
            },
            &mut scratch,
        )?;
        assert_same_hits(label, &actual, &explained, 0.0);
    }
    Ok(())
}

#[test]
fn dense_rankings_match_the_reference_engine_even_cases() {
    assert_cases_agree(&ranking_cases(), |idx| idx.is_multiple_of(2)).unwrap();
}

#[test]
fn dense_rankings_match_the_reference_engine_odd_cases() {
    assert_cases_agree(&ranking_cases(), |idx| !idx.is_multiple_of(2)).unwrap();
}

#[test]
fn dense_retrieval_with_other_features_matches_the_reference_engine_even_cases() {
    assert_cases_agree(&combination_cases().unwrap(), |idx| idx.is_multiple_of(2)).unwrap();
}

#[test]
fn dense_retrieval_with_other_features_matches_the_reference_engine_odd_cases() {
    assert_cases_agree(&combination_cases().unwrap(), |idx| !idx.is_multiple_of(2)).unwrap();
}

/// Many documents have the same score, so the limit falls between equal ones and later clauses have
/// to choose among all of them.
fn leading_score_cases() -> Result<Vec<(&'static str, Query)>> {
    let mut cases = Vec::new();
    for q in ["common", "common half", "fifth common", "mini"] {
        for (order, candidate_limit) in [
            ("price_yen:asc", 1),
            ("rating_x10:desc", 40),
            ("price_yen:desc", 500),
        ] {
            cases.push((
                q,
                Query {
                    sort: vec![SortSpec::parse("_score:desc")?, SortSpec::parse(order)?],
                    candidate_limit,
                    limit: 500,
                    ..query(q)
                },
            ));
        }
    }
    Ok(cases)
}

#[test]
fn dense_sorts_led_by_the_score_match_the_reference_engine_even_cases() {
    let cases = leading_score_cases().unwrap();
    assert_cases_agree(&cases, |idx| idx.is_multiple_of(2)).unwrap();
}

#[test]
fn dense_sorts_led_by_the_score_match_the_reference_engine_odd_cases() {
    let cases = leading_score_cases().unwrap();
    assert_cases_agree(&cases, |idx| !idx.is_multiple_of(2)).unwrap();
}

/// Matches in a field without weight score nothing, so retrieval by score never sees them. A limited
/// result still has to be the start of the complete one.
#[test]
fn sorts_led_by_the_score_include_matches_without_one() {
    let mut schema = BuildSchema::default_ec_catalog();
    for field in &mut schema.text_fields {
        if field.name == "title" {
            field.weight = 0.0;
        }
    }
    let docs: Vec<BuildDocument> = catalog()
        .iter()
        .map(BuildDocument::from_synthetic)
        .collect();
    let (bytes, _) = build_to_bytes(&schema, &docs).unwrap();
    let index = Index::from_bytes(bytes).unwrap();
    // `late` is in titles only, and `common` in every title and a third of the descriptions.
    for (q, candidate_limit) in [("late", 40), ("common", 2_000), ("common", 4_000)] {
        let search = |candidate_limit: usize| {
            let sort = ["_score:desc", "price_yen:asc"];
            index
                .search(&Query {
                    sort: sort.map(|clause| SortSpec::parse(clause).unwrap()).into(),
                    candidate_limit,
                    limit: usize::try_from(DOC_COUNT).unwrap(),
                    ..query(q)
                })
                .unwrap()
        };
        let ids = |response: &SearchResponse| -> Vec<i64> {
            response.hits.iter().map(|hit| hit.external_id).collect()
        };
        let complete = search(0);
        assert_eq!(complete.hits.len() as u64, complete.total_hits, "{q}");
        assert_eq!(
            ids(&search(candidate_limit)),
            ids(&complete)[..candidate_limit],
            "{q} up to {candidate_limit}"
        );
    }
}
