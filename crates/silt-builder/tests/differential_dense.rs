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
    CatalogPreset, DistinctConfig, DiversityConfig, FilterPredicate, Index, NumericRange, Query,
    QueryType, ReferenceDocument, ReferenceEngine, ReferenceSchema, SearchResponse, SearchScratch,
    SortSpec, SyntheticCatalogIter, SyntheticItem,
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
            gte: Some(3_000.into()),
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
            "overlapping frequent and rare terms with filters and facets",
            Query {
                filter: in_categories(&[10, 20]),
                facets: vec!["category_id".to_owned(), "brand_id".to_owned()],
                ..query("half fifth rare edge")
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

/// Groups come from a facet or from the numbers of a column, and keep one document or several. Each of
/// them remembers in its own way what a group has so far.
fn distinct_cases() -> Result<Vec<(&'static str, Query)>> {
    let distinct = |q: &str, field: &str, max: usize| Query {
        distinct: Some(DistinctConfig::count(max)),
        attribute_for_distinct: Some(field.to_owned()),
        facets: vec!["category_id".to_owned()],
        facet_stats: vec!["price_yen".to_owned()],
        ..query(q)
    };
    let by_rating = vec![
        SortSpec::parse("rating_x10:desc")?,
        SortSpec::parse("price_yen:asc")?,
    ];
    let boost = BTreeMap::from([("sales_30d".to_owned(), 0.4)]);
    Ok(vec![
        ("few numbers", distinct("common half", "rating_x10", 1)),
        ("many numbers", distinct("common half", "price_yen", 1)),
        ("one document each", distinct("", "__external_id", 1)),
        ("two per number", distinct("", "price_yen", 2)),
        ("three per facet", distinct("common fifth", "brand_id", 3)),
        ("more than there are", distinct("common", "brand_id", 9_000)),
        (
            "sorted",
            Query {
                sort: by_rating.clone(),
                ..distinct("common", "brand_id", 1)
            },
        ),
        (
            "browsing sorted",
            Query {
                sort: by_rating.clone(),
                ..distinct("", "price_yen", 1)
            },
        ),
        (
            "lowest score first",
            Query {
                sort: vec![SortSpec::parse("_score:asc")?],
                ..distinct("common half", "brand_id", 2)
            },
        ),
        (
            "boosted",
            Query {
                boost: boost.clone(),
                ..distinct("fifth common", "price_yen", 1)
            },
        ),
        (
            "browsing boosted and sorted",
            Query {
                sort: vec![SortSpec::parse("rating_x10:desc")?],
                boost,
                ..distinct("", "brand_id", 2)
            },
        ),
        (
            "relevant ones",
            Query {
                relevancy_strictness: Some(70),
                sort: by_rating,
                ..distinct("common rare", "price_yen", 1)
            },
        ),
    ])
}

#[test]
fn dense_distinct_searches_match_the_reference_engine_even_cases() {
    assert_cases_agree(&distinct_cases().unwrap(), |idx| idx.is_multiple_of(2)).unwrap();
}

#[test]
fn dense_distinct_searches_match_the_reference_engine_odd_cases() {
    assert_cases_agree(&distinct_cases().unwrap(), |idx| !idx.is_multiple_of(2)).unwrap();
}

/// Without a limit on candidates, every match is ranked by its final score.
#[test]
fn ranking_every_match_again_matches_the_reference_engine() {
    let boosted = |q: &str| Query {
        candidate_limit: 0,
        boost: BTreeMap::from([("sales_30d".to_owned(), 0.4), ("freshness".to_owned(), 0.2)]),
        ..query(q)
    };
    let cases = [
        ("one term", boosted("common")),
        ("several terms", boosted("common half")),
        (
            "sorted",
            Query {
                sort: vec![SortSpec::parse("rating_x10:asc").unwrap()],
                ..boosted("common half")
            },
        ),
        ("browsing", boosted("")),
        (
            "browsing sorted",
            Query {
                sort: vec![SortSpec::parse("rating_x10:desc").unwrap()],
                ..boosted("")
            },
        ),
        (
            "diverse",
            Query {
                candidate_limit: 0,
                diversity: Some(DiversityConfig {
                    field: "brand_id".to_owned(),
                    max_per_window: 2,
                    window: 10,
                }),
                ..query("common")
            },
        ),
    ];
    assert_cases_agree(&cases, |_| true).unwrap();
}

/// Many documents have the same score, so the limit falls between equal ones and later clauses have
/// to choose among all of them.
fn leading_score_cases(score: &str) -> Result<Vec<(&'static str, Query)>> {
    let mut cases = Vec::new();
    for (label, base) in [
        ("common", query("common")),
        ("common half", query("common half")),
        ("fifth common", query("fifth common")),
        ("both common and half", all_terms("common half")),
        ("mini", query("mini")),
    ] {
        for (order, candidate_limit) in [
            ("price_yen:asc", 1),
            ("rating_x10:desc", 40),
            ("price_yen:desc", 500),
            ("rating_x10:asc", 0),
        ] {
            cases.push((
                label,
                Query {
                    sort: vec![SortSpec::parse(score)?, SortSpec::parse(order)?],
                    candidate_limit,
                    limit: 500,
                    ..base.clone()
                },
            ));
        }
    }
    Ok(cases)
}

#[test]
fn dense_sorts_led_by_the_score_match_the_reference_engine_even_cases() {
    let cases = leading_score_cases("_score:desc").unwrap();
    assert_cases_agree(&cases, |idx| idx.is_multiple_of(2)).unwrap();
}

#[test]
fn dense_sorts_led_by_the_score_match_the_reference_engine_odd_cases() {
    let cases = leading_score_cases("_score:desc").unwrap();
    assert_cases_agree(&cases, |idx| !idx.is_multiple_of(2)).unwrap();
}

#[test]
fn dense_sorts_led_by_the_lowest_score_match_the_reference_engine_even_cases() {
    let cases = leading_score_cases("_score:asc").unwrap();
    assert_cases_agree(&cases, |idx| idx.is_multiple_of(2)).unwrap();
}

#[test]
fn dense_sorts_led_by_the_lowest_score_match_the_reference_engine_odd_cases() {
    let cases = leading_score_cases("_score:asc").unwrap();
    assert_cases_agree(&cases, |idx| !idx.is_multiple_of(2)).unwrap();
}

/// A field without weight adds no score, so a document that matches only there is not a hit, whatever
/// the order of the results. Phrases and exclusions still look at the field.
#[test]
fn fields_without_weight_do_not_make_a_document_a_hit() {
    let mut schema = BuildSchema::default_ec_catalog();
    let mut reference_schema = ReferenceSchema::default_ec_catalog();
    for field in &mut schema.text_fields {
        if field.name == "title" {
            field.weight = 0.0;
        }
    }
    for field in &mut reference_schema.text_fields {
        if field.name == "title" {
            field.weight = 0.0;
        }
    }
    let items = catalog();
    let docs: Vec<BuildDocument> = items.iter().map(BuildDocument::from_synthetic).collect();
    let (bytes, _) = build_to_bytes(&schema, &docs).unwrap();
    let index = Index::from_bytes(bytes).unwrap();
    let reference = ReferenceEngine::new(
        reference_schema,
        items.iter().map(ReferenceDocument::from_synthetic),
    );

    let sorted = |q: &str, clauses: &[&str]| Query {
        sort: clauses
            .iter()
            .map(|clause| SortSpec::parse(clause).unwrap())
            .collect(),
        facets: vec!["category_id".to_owned()],
        ..query(q)
    };
    let advanced = |q: &str| Query {
        advanced_syntax: true,
        ..query(q)
    };
    // `late` is in titles only, and `common` in every title and a third of the descriptions.
    let cases = [
        ("no match counts", query("late"), false),
        ("no match counts in facets", sorted("late", &[]), false),
        (
            "no sorted match counts",
            sorted("late", &["price_yen:asc"]),
            false,
        ),
        ("some matches count", sorted("common", &[]), true),
        ("one term counts", sorted("late common", &[]), true),
        ("by price", sorted("late common", &["price_yen:asc"]), true),
        (
            "by score",
            sorted("common", &["_score:asc", "price_yen:asc"]),
            true,
        ),
        ("intersection", all_terms("late common"), false),
        ("phrase", advanced("\"common half\""), true),
        ("exclusion", advanced("common -late"), true),
        (
            "restricted to the field",
            Query {
                restrict_searchable_attributes: Some(vec!["title".to_owned()]),
                ..query("common")
            },
            false,
        ),
    ];
    for (label, query, has_hits) in cases {
        let actual = index.search(&query).unwrap();
        assert_eq!(!actual.hits.is_empty(), has_hits, "{label}");
        assert_same_hits(label, &actual, &reference.search(&query).unwrap(), 1e-5);
    }
}
