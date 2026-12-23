#![forbid(unsafe_code)]
//! Differential tests verifying 100% agreement between `Index` and `ReferenceEngine`
//! for explicit Fast Field sorting (`Query::sort`) on 10K synthetic Japanese + ASCII docs.

use std::collections::BTreeMap;

use silt_builder::{BuildDocument, BuildFastField, BuildSchema, FastFieldValue, build_to_bytes};
use silt_engine::{
    AroundRadius, CatalogPreset, DocId, FastFieldKind, FieldId, FilterPredicate, GeoPoint, Index,
    MerchandisingRule, NumericRange, Query, ReferenceDocument, ReferenceEngine, ReferenceSchema,
    RuleAction, SortOrder, SortSpec, SyntheticCatalogIter, SyntheticItem,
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

fn sorted_by(field: &str, order: SortOrder) -> Vec<SortSpec> {
    vec![SortSpec {
        field: field.to_owned(),
        order,
    }]
}

fn build_catalog_pair(rules: Vec<MerchandisingRule>) -> Result<(Index, ReferenceEngine), String> {
    let items: Vec<SyntheticItem> =
        SyntheticCatalogIter::with_default_seed(CatalogPreset::Small10k).collect();
    let mut ref_schema = ReferenceSchema::default_ec_catalog();
    ref_schema.rules.clone_from(&rules);
    let reference = ReferenceEngine::new(
        ref_schema,
        items.iter().map(ReferenceDocument::from_synthetic),
    );
    let mut build_schema = BuildSchema::default_ec_catalog();
    build_schema.rules = rules;
    let build_docs: Vec<BuildDocument> = items.iter().map(BuildDocument::from_synthetic).collect();
    let (bytes, _) = build_to_bytes(&build_schema, &build_docs).map_err(|e| e.to_string())?;
    let index = Index::from_bytes(bytes).map_err(|e| e.to_string())?;
    Ok((index, reference))
}

/// The candidate limit applies to the sorted matches, so ties at the limit, clauses on the score, and
/// scores changed by boosts have to be settled before anything is cut off.
#[test]
fn candidate_limit_keeps_the_first_documents_in_sort_order() -> Result<(), String> {
    let (index, reference) = build_catalog_pair(Vec::new())?;
    let sorts = [
        vec![("rating_x10", SortOrder::Desc)],
        vec![("rating_x10", SortOrder::Desc), ("_score", SortOrder::Desc)],
        vec![("rating_x10", SortOrder::Asc), ("_score", SortOrder::Asc)],
        vec![
            ("rating_x10", SortOrder::Desc),
            ("_score", SortOrder::Desc),
            ("price_yen", SortOrder::Asc),
        ],
        vec![
            ("rating_x10", SortOrder::Asc),
            ("sales_30d", SortOrder::Desc),
        ],
        vec![
            ("rating_x10", SortOrder::Desc),
            ("sales_30d", SortOrder::Asc),
            ("price_yen", SortOrder::Desc),
        ],
        vec![
            ("sales_30d", SortOrder::Asc),
            ("rating_x10", SortOrder::Desc),
            ("_score", SortOrder::Asc),
        ],
        vec![("_score", SortOrder::Desc)],
        vec![("_score", SortOrder::Asc)],
        vec![("_score", SortOrder::Desc), ("price_yen", SortOrder::Asc)],
        vec![("_score", SortOrder::Asc), ("rating_x10", SortOrder::Desc)],
    ];
    let boosts = [
        BTreeMap::new(),
        BTreeMap::from([("sales_30d".to_owned(), 0.3)]),
    ];
    for q in ["", "陶器", "まぐかっぷ 陶器"] {
        for sort in &sorts {
            for boost in &boosts {
                for (candidate_limit, relevancy_strictness) in [
                    (1, None),
                    (9, None),
                    (500, None),
                    // Most matches pass the first of these thresholds, and only some the second.
                    (9, Some(20)),
                    (9, Some(80)),
                ] {
                    let query = Query {
                        q: q.to_owned(),
                        sort: sort
                            .iter()
                            .map(|&(field, order)| SortSpec {
                                field: field.to_owned(),
                                order,
                            })
                            .collect(),
                        boost: boost.clone(),
                        limit: 500,
                        candidate_limit,
                        relevancy_strictness,
                        ..Query::default()
                    };
                    let label = format!(
                        "q={q:?} {sort:?} boost={boost:?} /{candidate_limit} {relevancy_strictness:?}"
                    );
                    let actual = index.search(&query).map_err(|e| format!("{label}: {e}"))?;
                    let expected = reference
                        .search(&query)
                        .map_err(|e| format!("{label}: {e}"))?;
                    assert_sort_agreement(&label, &actual, &expected);
                }
            }
        }
    }
    Ok(())
}

/// A rule in the index must not change sorted results until it fires, and the Top-K buffer must keep
/// exactly the documents a full sort would, for every column type, direction, and window.
#[test]
fn single_key_sorts_match_reference_for_every_window_and_rule_state() -> Result<(), String> {
    let (index, reference) = build_catalog_pair(vec![MerchandisingRule {
        id: None,
        when_query_contains: Some("マグカップ".to_owned()),
        contexts: Vec::new(),
        external_ids: vec![100_007],
        action: RuleAction::Boost(25.0),
        user_data: None,
    }])?;
    let windows = [(0, 1, 1), (0, 20, 500), (480, 40, 500), (1_500, 30, 2_000)];

    for q in ["", "陶器", "まぐかっぷ"] {
        for field in ["price_yen", "sales_30d", "freshness", "rating_x10"] {
            for order in [SortOrder::Asc, SortOrder::Desc] {
                for (offset, limit, candidate_limit) in windows {
                    let query = Query {
                        q: q.to_owned(),
                        sort: sorted_by(field, order),
                        offset,
                        limit,
                        candidate_limit,
                        ..Query::default()
                    };
                    let label =
                        format!("q={q:?} {field} {order:?} {offset}+{limit}/{candidate_limit}");
                    let actual = index.search(&query).map_err(|e| format!("{label}: {e}"))?;
                    let expected = reference
                        .search(&query)
                        .map_err(|e| format!("{label}: {e}"))?;
                    assert_sort_agreement(&label, &actual, &expected);
                }
            }
        }
    }
    Ok(())
}

/// Negative numbers, repeated values, and documents without a location keep their documented order.
#[test]
fn signed_float_and_missing_geo_keys_match_reference() -> Result<(), String> {
    let mut schema = BuildSchema::default_ec_catalog();
    schema.text_fields.truncate(1);
    schema.facet_fields.clear();
    schema.explicit_facet_count = 0;
    schema.fast_fields = vec![
        BuildFastField {
            name: "balance".to_owned(),
            kind: FastFieldKind::I64,
        },
        BuildFastField {
            name: "delta".to_owned(),
            kind: FastFieldKind::F64,
        },
    ];
    let mut ref_schema = ReferenceSchema::default_ec_catalog();
    ref_schema.text_fields.truncate(1);

    let mut build_docs = Vec::new();
    let mut ref_docs = Vec::new();
    for idx in 0_u32..4_000 {
        let balance = i64::from(idx * 7_919 % 401) - 200;
        let delta = f64::from(idx * 104_729 % 997).mul_add(0.25, -125.0);
        let geo = (idx % 5 != 0).then(|| GeoPoint {
            lat: f64::from(idx * 31 % 2_000).mul_add(0.01, 24.0),
            lng: f64::from(idx * 17 % 2_300).mul_add(0.01, 123.0),
        });
        // Repeating a word varies the text score within groups of equal sort keys.
        let title = format!("{}{}", "item ".repeat(1 + idx as usize % 4), idx % 9);
        build_docs.push(BuildDocument {
            external_id: i64::from(idx) + 1,
            text_fields: vec![title.clone()],
            facet_values: Vec::new(),
            fast_values: vec![FastFieldValue::I64(balance), FastFieldValue::F64(delta)],
            stored_fields: BTreeMap::new(),
            geo,
        });
        ref_docs.push(ReferenceDocument {
            doc_id: DocId(idx),
            external_id: i64::from(idx) + 1,
            text_fields: BTreeMap::from([(FieldId(0), title)]),
            facet_fields: BTreeMap::new(),
            string_facets: BTreeMap::new(),
            fast_fields: BTreeMap::from([
                (
                    "balance".to_owned(),
                    f64::from(i32::try_from(balance).map_err(|e| e.to_string())?),
                ),
                ("delta".to_owned(), delta),
            ]),
            geo,
        });
    }
    let (bytes, _) = build_to_bytes(&schema, &build_docs).map_err(|e| e.to_string())?;
    let index = Index::from_bytes(bytes).map_err(|e| e.to_string())?;
    let reference = ReferenceEngine::new(ref_schema, ref_docs);

    let mut cases = Vec::new();
    for order in [SortOrder::Asc, SortOrder::Desc] {
        for field in ["balance", "delta"] {
            cases.push(sorted_by(field, order));
        }
        let by_delta = sorted_by("delta", SortOrder::Asc);
        cases.push([sorted_by("balance", order), by_delta].concat());
    }
    cases.push(Vec::new());
    let windows = [
        ("", 0, 25, 4_000),
        ("", 3_180, 60, 4_000),
        ("", 3_990, 10, 4_000),
        ("", 0, 40, 33),
        ("item", 0, 40, 33),
        ("item", 480, 40, 500),
    ];
    for sort in cases {
        for (q, offset, limit, candidate_limit) in windows {
            let query = Query {
                q: q.to_owned(),
                around_lat_lng: sort.is_empty().then_some(GeoPoint {
                    lat: 35.681_2,
                    lng: 139.767_1,
                }),
                around_radius: sort.is_empty().then_some(AroundRadius::All),
                sort: sort.clone(),
                offset,
                limit,
                candidate_limit,
                ..Query::default()
            };
            let label = format!(
                "q={q:?} {:?} {offset}+{limit}/{candidate_limit}",
                query.sort
            );
            let actual = index.search(&query).map_err(|e| format!("{label}: {e}"))?;
            let expected = reference
                .search(&query)
                .map_err(|e| format!("{label}: {e}"))?;
            assert_sort_agreement(&label, &actual, &expected);
        }
    }
    Ok(())
}
