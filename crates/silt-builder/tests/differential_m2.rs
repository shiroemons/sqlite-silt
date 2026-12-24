#![forbid(unsafe_code)]
//! M2 differential verification: FST Prefix + Damerau-Levenshtein DFA, Roaring Bitmap
//! filters & `and_cardinality` facets, numeric Fast Field range filters, and Block-Max WAND
//! pruning verified 100% against brute-force `ReferenceEngine` on 10K synthetic items.

use std::collections::{BTreeMap, BTreeSet};

use silt_builder::{BuildDocument, BuildSchema, build_to_bytes};
use silt_engine::{
    CatalogPreset, FilterPredicate, Index, Number, NumericRange, Query, ReferenceDocument,
    ReferenceEngine, ReferenceSchema, SearchScratch, SyntheticCatalogIter, SyntheticItem,
};

fn assert_full_agreement(
    label: &str,
    actual: &silt_engine::SearchResponse,
    expected: &silt_engine::SearchResponse,
) {
    assert_eq!(
        actual.total_hits, expected.total_hits,
        "{label}: total_hits mismatch (got={}, want={})",
        actual.total_hits, expected.total_hits
    );
    assert_eq!(
        actual.facets, expected.facets,
        "{label}: facet counts mismatch"
    );
    assert_eq!(
        actual.hits.len(),
        expected.hits.len(),
        "{label}: hits.len() mismatch"
    );

    for (rank, (got, want)) in actual.hits.iter().zip(expected.hits.iter()).enumerate() {
        assert_eq!(
            got.doc_id, want.doc_id,
            "{label}: doc_id mismatch at rank {rank} (got_score={}, want_score={})",
            got.score, want.score
        );
        assert_eq!(
            got.external_id, want.external_id,
            "{label}: external_id mismatch at rank {rank}"
        );
        let diff = (got.score - want.score).abs();
        assert!(
            diff <= 1e-5,
            "{label}: score mismatch at rank {rank} (got={}, want={}, diff={diff})",
            got.score,
            want.score
        );
        if let Some(exp) = &got.explain {
            assert!(
                (exp.component_sum() - got.score).abs() <= 1e-4,
                "{label}: explain sum invariant violated at rank {rank}"
            );
        }
    }
}

fn make_query(q: &str, facets: &[String]) -> Query {
    Query {
        q: q.to_owned(),
        facets: facets.to_vec(),
        limit: 20,
        explain: true,
        ..Query::default()
    }
}

fn build_m2_query_cases() -> Vec<(&'static str, Query)> {
    let all_facets = vec![
        "category_id".to_owned(),
        "brand_id".to_owned(),
        "color_id".to_owned(),
    ];

    let mut filter_combo = BTreeMap::new();
    filter_combo.insert("category_id".to_owned(), FilterPredicate::In(vec![10, 50]));
    filter_combo.insert(
        "price_yen".to_owned(),
        FilterPredicate::Range(NumericRange {
            gte: Some(1_000.into()),
            lte: Some(5_000.into()),
            ..NumericRange::default()
        }),
    );

    let mut browse_filter = BTreeMap::new();
    browse_filter.insert("brand_id".to_owned(), FilterPredicate::In(vec![1, 2, 7]));
    browse_filter.insert(
        "price_yen".to_owned(),
        FilterPredicate::Range(NumericRange {
            gt: Some(1_500.into()),
            lt: Some(50_000.into()),
            ..NumericRange::default()
        }),
    );

    let mut empty_filter = BTreeMap::new();
    empty_filter.insert("category_id".to_owned(), FilterPredicate::In(vec![9999]));

    vec![
        ("prefix_ja_trailing", make_query("陶器 まぐか", &all_facets)),
        ("prefix_ascii_model", make_query("wh-1000", &all_facets)),
        ("typo_dist1_swap_ascii", make_query("mabcook", &all_facets)),
        ("typo_dist1_ja", make_query("まぐかっぶ", &all_facets)),
        (
            "typo_dist2_long_model",
            make_query("wh-1000mx5", &all_facets),
        ),
        (
            "short_2char_exact_only_no_typo",
            make_query("しす", &all_facets),
        ),
        (
            "wand_multi_term_high_df",
            make_query("日本製 マグカップ 陶器", &all_facets),
        ),
        (
            "wand_single_term_high_df_no_facets",
            make_query("マグカップ", &[]),
        ),
        (
            "query_plus_facet_and_price_range",
            Query {
                filter: filter_combo,
                facet_limit: 10,
                ..make_query("まぐかっぷ 陶器", &all_facets)
            },
        ),
        (
            "browse_facet_and_exclusive_range",
            Query {
                filter: browse_filter,
                limit: 25,
                offset: 5,
                ..make_query("", &all_facets)
            },
        ),
        (
            "unsatisfiable_facet_filter",
            Query {
                filter: empty_filter,
                limit: 10,
                ..make_query("マグカップ", &all_facets)
            },
        ),
    ]
}

#[test]
fn differential_10k_m2_typo_prefix_facets_and_wand_match_reference_100_percent() {
    let items: Vec<SyntheticItem> =
        SyntheticCatalogIter::with_default_seed(CatalogPreset::Small10k).collect();

    let ref_docs: Vec<ReferenceDocument> = items
        .iter()
        .map(ReferenceDocument::from_synthetic)
        .collect();
    let reference = ReferenceEngine::new(ReferenceSchema::default_ec_catalog(), ref_docs);

    let build_docs: Vec<BuildDocument> = items.iter().map(BuildDocument::from_synthetic).collect();
    let (bytes, _) = build_to_bytes(&BuildSchema::default_ec_catalog(), &build_docs).unwrap();
    let index = Index::from_bytes(bytes).unwrap();
    index.verify_payload().unwrap();

    let cases = build_m2_query_cases();
    let mut scratch = SearchScratch::new();
    let mut total_blocks_skipped = 0_u64;

    for (label, query) in &cases {
        let (actual, stats) = index.search_with_stats(query, &mut scratch).unwrap();
        let expected = reference.search(query).unwrap();
        assert_full_agreement(label, &actual, &expected);
        total_blocks_skipped = total_blocks_skipped.saturating_add(stats.blocks_skipped);
    }

    assert!(
        total_blocks_skipped > 0,
        "expected Block-Max WAND to skip at least one 128-doc block across 10K queries"
    );
}

/// Numeric filters read either the whole column or only the documents left by other filters. Both
/// ways must agree with the reference for every bound and scope, also when the last group of eight
/// documents is incomplete.
fn assert_numeric_filters_agree(field: &str) -> silt_builder::Result<()> {
    let items: Vec<SyntheticItem> =
        SyntheticCatalogIter::with_default_seed(CatalogPreset::Small10k)
            .take(2_997)
            .collect();
    let reference_docs: Vec<ReferenceDocument> = items
        .iter()
        .map(ReferenceDocument::from_synthetic)
        .collect();
    let build_docs: Vec<BuildDocument> = items.iter().map(BuildDocument::from_synthetic).collect();
    let (bytes, _) = build_to_bytes(&BuildSchema::default_ec_catalog(), &build_docs)?;
    let index = Index::from_bytes(bytes)?;

    let categories: BTreeSet<i64> = reference_docs
        .iter()
        .filter_map(|doc| doc.facet_fields.get("category_id").copied())
        .collect();
    let narrow: Vec<i64> = categories.iter().copied().take(1).collect();
    let broad: Vec<i64> = categories.iter().copied().skip(1).collect();

    let mut cases = Vec::new();
    let mut values: Vec<Number> = reference_docs
        .iter()
        .filter_map(|doc| doc.fast_fields.get(field).copied())
        .collect();
    values.sort_by(|a, b| a.as_f64().total_cmp(&b.as_f64()));
    for position in [0, values.len() / 2, values.len().saturating_sub(1)] {
        // A value that occurs in the index, so inclusive and exclusive bounds differ.
        let Some(&bound) = values.get(position) else {
            continue;
        };
        let ranges = [
            (
                ">=",
                NumericRange {
                    gte: Some(bound),
                    ..NumericRange::default()
                },
            ),
            (
                ">",
                NumericRange {
                    gt: Some(bound),
                    ..NumericRange::default()
                },
            ),
            (
                "<=",
                NumericRange {
                    lte: Some(bound),
                    ..NumericRange::default()
                },
            ),
            (
                "<",
                NumericRange {
                    lt: Some(bound),
                    ..NumericRange::default()
                },
            ),
            (
                "!=",
                NumericRange {
                    ne: Some(bound),
                    ..NumericRange::default()
                },
            ),
        ];
        for (operator, range) in ranges {
            for (scope, ids) in [("all", &[][..]), ("narrow", &narrow), ("broad", &broad)] {
                let mut filter = BTreeMap::new();
                if !ids.is_empty() {
                    let category = FilterPredicate::In(ids.to_vec());
                    filter.insert("category_id".to_owned(), category);
                }
                let by_expression = Query {
                    filter: filter.clone(),
                    filters: Some(format!("{field} {operator} {}", bound.as_f64())),
                    ..make_query("", &["brand_id".to_owned()])
                };
                filter.insert(field.to_owned(), FilterPredicate::Range(range));
                let by_range = Query {
                    filter,
                    ..make_query("", &["brand_id".to_owned()])
                };
                let label = format!("{field} {operator} {bound:?} in {scope}");
                cases.push((format!("{label} (range)"), by_range));
                cases.push((format!("{label} (expression)"), by_expression));
            }
        }
    }

    let reference = ReferenceEngine::new(ReferenceSchema::default_ec_catalog(), reference_docs);
    for (label, query) in cases {
        let actual = index.search(&query)?;
        let expected = reference.search(&query)?;
        assert_full_agreement(&label, &actual, &expected);
    }
    Ok(())
}

#[test]
fn i64_filters_match_reference_for_every_bound_and_scope() {
    assert_numeric_filters_agree("price_yen").unwrap();
}

#[test]
fn f32_filters_match_reference_for_every_bound_and_scope() {
    assert_numeric_filters_agree("sales_30d").unwrap();
}

#[test]
fn normalized_f32_filters_match_reference_for_every_bound_and_scope() {
    assert_numeric_filters_agree("freshness").unwrap();
}

#[test]
fn u32_filters_match_reference_for_every_bound_and_scope() {
    assert_numeric_filters_agree("rating_x10").unwrap();
}
