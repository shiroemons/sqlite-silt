#![forbid(unsafe_code)]
//! Differential tests verifying 100% agreement between `Index` and `ReferenceEngine`
//! for explicit Fast Field sorting (`Query::sort`) on 10K synthetic Japanese + ASCII docs.

use std::collections::BTreeMap;

use silt_builder::{BuildDocument, BuildSchema, build_to_bytes};
use silt_engine::{
    CatalogPreset, FilterPredicate, Index, NumericRange, Query, ReferenceDocument, ReferenceEngine,
    ReferenceSchema, SortOrder, SortSpec, SyntheticCatalogIter, SyntheticItem,
};

fn assert_sort_agreement(
    label: &str,
    actual: &silt_engine::SearchResponse,
    expected: &silt_engine::SearchResponse,
) {
    assert_eq!(
        actual.total_hits, expected.total_hits,
        "{label}: total_hits mismatch"
    );
    assert_eq!(actual.facets, expected.facets, "{label}: facets mismatch");
    assert_eq!(
        actual.hits.len(),
        expected.hits.len(),
        "{label}: hits len mismatch"
    );
    for (rank, (got, want)) in actual.hits.iter().zip(expected.hits.iter()).enumerate() {
        assert_eq!(
            got.doc_id, want.doc_id,
            "{label}: doc_id mismatch at rank {rank} (got={got:?}, want={want:?})"
        );
        assert_eq!(
            got.external_id, want.external_id,
            "{label}: external_id mismatch at rank {rank}"
        );
        assert_eq!(
            got.pinned, want.pinned,
            "{label}: pinned mismatch at rank {rank}"
        );
        assert!(
            (got.score - want.score).abs() <= 1e-5,
            "{label}: score mismatch at rank {rank} (got={}, want={})",
            got.score,
            want.score
        );
    }
}

fn build_sort_cases() -> Vec<(&'static str, Query)> {
    vec![
        (
            "browse price_yen asc",
            Query {
                filter: BTreeMap::from([("category_id".to_owned(), FilterPredicate::In(vec![10]))]),
                facets: vec!["brand_id".to_owned()],
                sort: vec![SortSpec {
                    field: "price_yen".to_owned(),
                    order: SortOrder::Asc,
                }],
                limit: 20,
                candidate_limit: 500,
                ..Query::default()
            },
        ),
        (
            "browse price_yen desc with offset",
            Query {
                sort: vec![
                    SortSpec {
                        field: "price_yen".to_owned(),
                        order: SortOrder::Desc,
                    },
                    SortSpec {
                        field: "sales_30d".to_owned(),
                        order: SortOrder::Desc,
                    },
                ],
                limit: 15,
                offset: 10,
                candidate_limit: 500,
                ..Query::default()
            },
        ),
        (
            "text query + filter + facets + price_yen asc",
            Query {
                q: "まぐかっぷ 陶器".to_owned(),
                filter: BTreeMap::from([
                    ("category_id".to_owned(), FilterPredicate::In(vec![10])),
                    (
                        "price_yen".to_owned(),
                        FilterPredicate::Range(NumericRange {
                            gte: Some(500.0),
                            lte: Some(10_000.0),
                            ..NumericRange::default()
                        }),
                    ),
                ]),
                facets: vec!["brand_id".to_owned(), "color_id".to_owned()],
                sort: vec![SortSpec {
                    field: "price_yen".to_owned(),
                    order: SortOrder::Asc,
                }],
                limit: 20,
                candidate_limit: 500,
                explain: true,
                ..Query::default()
            },
        ),
        (
            "text query + sales_30d desc + pin",
            Query {
                q: "まぐかっぷ".to_owned(),
                sort: vec![SortSpec {
                    field: "sales_30d".to_owned(),
                    order: SortOrder::Desc,
                }],
                pin: vec![100_001],
                limit: 15,
                candidate_limit: 500,
                ..Query::default()
            },
        ),
    ]
}

#[test]
fn explicit_fast_field_sorting_matches_reference_engine_on_10k() -> Result<(), String> {
    let items: Vec<SyntheticItem> =
        SyntheticCatalogIter::with_default_seed(CatalogPreset::Small10k).collect();

    let ref_docs: Vec<ReferenceDocument> = items
        .iter()
        .map(ReferenceDocument::from_synthetic)
        .collect();
    let reference = ReferenceEngine::new(ReferenceSchema::default_ec_catalog(), ref_docs);

    let build_docs: Vec<BuildDocument> = items.iter().map(BuildDocument::from_synthetic).collect();
    let (bytes, _) = build_to_bytes(&BuildSchema::default_ec_catalog(), &build_docs)
        .map_err(|e| e.to_string())?;
    let index = Index::from_bytes(bytes).map_err(|e| e.to_string())?;

    for (label, query) in &build_sort_cases() {
        let actual = index.search(query).map_err(|e| format!("{label}: {e}"))?;
        let expected = reference
            .search(query)
            .map_err(|e| format!("{label}: {e}"))?;
        assert_sort_agreement(label, &actual, &expected);
    }

    // Unknown sort field must return Err(InvalidQuery), never panic.
    let bad = Query {
        q: "まぐかっぷ".to_owned(),
        sort: vec![SortSpec {
            field: "nonexistent_col".to_owned(),
            order: SortOrder::Asc,
        }],
        ..Query::default()
    };
    assert!(index.search(&bad).is_err());

    Ok(())
}
