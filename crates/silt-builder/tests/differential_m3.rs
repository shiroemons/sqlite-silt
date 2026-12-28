#![forbid(unsafe_code)]
//! M3 full merchandising differential tests: verifies 100% agreement between `Index` and
//! full `ReferenceEngine::search()` across `benchmarks/golden_queries.jsonl`, synonyms,
//! Fast Field boosts (`log1p`/`linear`), user affinity, persisted rules (`boost`/`demote`/
//! `exclude`), `exclude > pin` precedence, organic diversity, `pin_ignore_filters`, and `explain`.

use std::collections::BTreeMap;

use serde::Deserialize;
use silt_builder::{BuildDocument, BuildSchema, build_to_bytes};
use silt_engine::{
    CatalogPreset, DiversityConfig, FilterPredicate, Index, MatchKind, MerchandisingRule,
    NumericRange, Query, ReferenceDocument, ReferenceEngine, ReferenceSchema, RuleAction,
    SearchScratch, SectionKind, SyntheticCatalogIter, SyntheticItem,
};

#[derive(Debug, Deserialize)]
struct GoldenCase {
    name: String,
    query: Query,
}

fn assert_full_m3_agreement(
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
        assert_eq!(
            got.pinned, want.pinned,
            "{label}: pinned flag mismatch at rank {rank}"
        );
        assert!(
            (got.score - want.score).abs() <= 1e-5,
            "{label}: score mismatch at rank {rank} (got={}, want={})",
            got.score,
            want.score
        );

        if let (Some(g_exp), Some(w_exp)) = (&got.explain, &want.explain) {
            assert!(
                (g_exp.component_sum() - got.score).abs() <= 1e-4,
                "{label}: explain sum invariant violated at rank {rank}"
            );
            assert!((g_exp.text_score - w_exp.text_score).abs() <= 1e-5);
            assert!((g_exp.business_boost - w_exp.business_boost).abs() <= 1e-5);
            assert!((g_exp.affinity_boost - w_exp.affinity_boost).abs() <= 1e-5);
            assert!((g_exp.rule_boost - w_exp.rule_boost).abs() <= 1e-5);
            assert!((g_exp.rule_penalty - w_exp.rule_penalty).abs() <= 1e-5);
        }
    }
}

fn build_10k_with_rules(
    rules: Vec<MerchandisingRule>,
    compact: bool,
) -> silt_builder::Result<(Index, ReferenceEngine)> {
    let items: Vec<SyntheticItem> =
        SyntheticCatalogIter::with_default_seed(CatalogPreset::Small10k).collect();

    let mut ref_schema = ReferenceSchema::default_ec_catalog();
    ref_schema.rules.clone_from(&rules);
    let reference = ReferenceEngine::new(
        ref_schema,
        items.iter().map(ReferenceDocument::from_synthetic),
    );

    let mut build_schema = BuildSchema::default_ec_catalog();
    build_schema.compact = compact;
    build_schema.rules = rules;
    let build_docs: Vec<BuildDocument> = items.iter().map(BuildDocument::from_synthetic).collect();
    let (bytes, _) = build_to_bytes(&build_schema, &build_docs)?;
    let index = Index::from_bytes(bytes)?;
    index.verify_payload()?;
    Ok((index, reference))
}

#[test]
fn golden_query_suite_100_percent_matches_reference_engine_on_10k() -> silt_builder::Result<()> {
    check_golden_queries(false)?;
    check_golden_queries(true)
}

fn check_golden_queries(compact: bool) -> silt_builder::Result<()> {
    let (index, reference) = build_10k_with_rules(Vec::new(), compact)?;
    let raw = include_str!("../../../benchmarks/golden_queries.jsonl");
    let mut scratch = SearchScratch::new();
    let mut count = 0_usize;

    for line in raw.lines().filter(|line| !line.trim().is_empty()) {
        let case: GoldenCase = serde_json::from_str(line)?;
        let actual = index.search_with_scratch(&case.query, &mut scratch)?;
        let expected = reference.search(&case.query)?;
        assert_full_m3_agreement(&case.name, &actual, &expected);
        count = count.saturating_add(1);
    }

    assert!(count >= 10);
    Ok(())
}

#[test]
fn merchandising_rules_boost_affinity_diversity_and_pin_match_reference() {
    let rules = vec![
        MerchandisingRule {
            id: None,
            when_query_contains: Some("マグカップ".to_owned()),
            contexts: Vec::new(),
            external_ids: vec![100_007],
            action: RuleAction::Boost(25.0),
            user_data: None,
        },
        MerchandisingRule {
            id: None,
            when_query_contains: Some("マグカップ".to_owned()),
            contexts: Vec::new(),
            external_ids: vec![100_001],
            action: RuleAction::Demote(5.0),
            user_data: None,
        },
        MerchandisingRule {
            id: None,
            when_query_contains: None,
            contexts: Vec::new(),
            external_ids: vec![100_000],
            action: RuleAction::Exclude,
            user_data: None,
        },
    ];
    let (index, reference) = build_10k_with_rules(rules, false).unwrap();
    let mut scratch = SearchScratch::new();

    let mut boost = BTreeMap::new();
    boost.insert("sales_30d".to_owned(), 0.3);
    boost.insert("freshness".to_owned(), 0.5);
    let mut affinity = BTreeMap::new();
    affinity.insert("brand_id:7".to_owned(), 1.5);
    affinity.insert("category_id:10".to_owned(), 0.4);

    let q_full = Query {
        q: "まぐかっぷ".to_owned(),
        facets: vec!["category_id".to_owned(), "brand_id".to_owned()],
        boost,
        affinity,
        diversity: Some(DiversityConfig {
            field: "brand_id".to_owned(),
            max_per_window: 2,
            window: 10,
        }),
        pin: vec![100_000, 100_002, 100_007],
        exclude: vec![100_006],
        limit: 15,
        explain: true,
        ..Query::default()
    };
    let actual_full = index.search_with_scratch(&q_full, &mut scratch).unwrap();
    let expected_full = reference.search(&q_full).unwrap();
    assert_full_m3_agreement("full_merchandising", &actual_full, &expected_full);
    assert!(actual_full.hits.iter().all(|h| h.external_id != 100_000));
    assert_eq!(actual_full.hits[0].external_id, 100_002);
    assert!(actual_full.hits[0].pinned);
    assert_eq!(actual_full.hits[1].external_id, 100_007);
    assert!(actual_full.hits[1].pinned);
}

#[test]
fn synonyms_and_pin_ignore_filters_match_reference() {
    let (index, reference) = build_10k_with_rules(Vec::new(), false).unwrap();
    let mut scratch = SearchScratch::new();

    // 1. Synonym expansion (`ノートパソコン` -> `macbook` with decay 0.60)
    let q_syn = Query {
        q: "ノートパソコン".to_owned(),
        limit: 20,
        explain: true,
        ..Query::default()
    };
    let actual_syn = index.search_with_scratch(&q_syn, &mut scratch).unwrap();
    let expected_syn = reference.search(&q_syn).unwrap();
    assert_full_m3_agreement("synonym_expansion", &actual_syn, &expected_syn);
    assert!(actual_syn.hits.iter().any(|h| {
        h.explain.as_ref().is_some_and(|e| {
            e.terms
                .iter()
                .any(|t| t.match_kind == MatchKind::Synonym || t.match_kind == MatchKind::Exact)
        })
    }));

    // 2. `pin_ignore_filters: true` vs `false` on a restricted filter
    let mut filter = BTreeMap::new();
    filter.insert("category_id".to_owned(), FilterPredicate::In(vec![10]));
    filter.insert(
        "price_yen".to_owned(),
        FilterPredicate::Range(NumericRange {
            lte: Some(3_000.into()),
            ..NumericRange::default()
        }),
    );

    let q_pin_respect = Query {
        q: "マグカップ".to_owned(),
        filter,
        pin: vec![100_002],
        pin_ignore_filters: false,
        limit: 10,
        explain: true,
        ..Query::default()
    };
    let a_respect = index
        .search_with_scratch(&q_pin_respect, &mut scratch)
        .unwrap();
    let e_respect = reference.search(&q_pin_respect).unwrap();
    assert_full_m3_agreement("pin_respects_filter", &a_respect, &e_respect);
    assert!(a_respect.hits.iter().all(|h| h.external_id != 100_002));

    let q_pin_ignore = Query {
        pin_ignore_filters: true,
        ..q_pin_respect
    };
    let a_ignore = index
        .search_with_scratch(&q_pin_ignore, &mut scratch)
        .unwrap();
    let e_ignore = reference.search(&q_pin_ignore).unwrap();
    assert_full_m3_agreement("pin_ignores_filter", &a_ignore, &e_ignore);
    assert_eq!(a_ignore.hits[0].external_id, 100_002);
    assert!(a_ignore.hits[0].pinned);
}

#[test]
fn duplicate_ids_fail_builds_and_are_all_excluded_from_legacy_indexes()
-> Result<(), Box<dyn std::error::Error>> {
    let schema = BuildSchema::default_ec_catalog();
    let mut docs: Vec<_> = SyntheticCatalogIter::with_default_seed(CatalogPreset::Custom(3))
        .zip([42, 43, 41])
        .map(|(item, id)| {
            let mut doc = BuildDocument::from_synthetic(&item);
            doc.external_id = id;
            doc
        })
        .collect();
    let (mut bytes, _) = build_to_bytes(&schema, &docs)?;
    docs.last_mut().ok_or("no documents")?.external_id = 42;
    let error = build_to_bytes(&schema, &docs).unwrap_err();
    assert!(
        error
            .to_string()
            .contains("duplicate external ID 42 in documents 1 and 3")
    );

    // 旧ビルダーの形式を再現するため、先頭の高速列にある最後の外部 ID を書き換える。
    let section = Index::from_bytes(bytes.clone())?
        .info()
        .sections
        .into_iter()
        .find(|section| section.kind == SectionKind::FastFields)
        .ok_or("missing fast fields")?;
    let start = usize::try_from(section.offset.as_u64())?;
    bytes
        .get_mut(start..)
        .and_then(|fields| fields.as_chunks_mut::<8>().0.get_mut(2))
        .ok_or("missing external ID")?
        .copy_from_slice(&42_i64.to_le_bytes());
    let index = Index::from_bytes(bytes)?;
    let mut query = Query {
        pin: vec![42],
        ..Query::default()
    };
    let pinned = index.search(&query)?;
    assert_eq!(pinned.total_hits, 3);
    assert_eq!(pinned.hits.first().map(|hit| hit.doc_id.as_u32()), Some(2));
    query.exclude = vec![42];
    let filtered = index.search(&query)?;
    assert_eq!(filtered.total_hits, 1);
    assert_eq!(filtered.hits.first().map(|hit| hit.external_id), Some(43));
    Ok(())
}

#[test]
fn external_id_validation_preserves_signed_ids_and_original_row_numbers()
-> Result<(), Box<dyn std::error::Error>> {
    let schema = BuildSchema::default_ec_catalog();
    let mut docs: Vec<_> = SyntheticCatalogIter::with_default_seed(CatalogPreset::Custom(4))
        .zip([i64::MAX, -17, i64::MIN, 0])
        .map(|(item, id)| {
            let mut doc = BuildDocument::from_synthetic(&item);
            doc.external_id = id;
            doc
        })
        .collect();
    let (bytes, _) = build_to_bytes(&schema, &docs)?;
    let index = Index::from_bytes(bytes)?;
    let query = Query {
        pin: vec![-17, i64::MIN, i64::MAX],
        ..Query::default()
    };
    let response = index.search(&query)?;
    let json = serde_json::to_value(&response)?;
    let wire_hits = json
        .get("hits")
        .and_then(serde_json::Value::as_array)
        .ok_or("missing hits")?;
    for (hit, wire) in response.hits.iter().zip(wire_hits) {
        let id = hit.external_id;
        assert_eq!(
            wire.get("external_id").and_then(serde_json::Value::as_i64),
            Some(id)
        );
        let exact_id = wire
            .get("external_id_str")
            .and_then(serde_json::Value::as_str);
        if matches!(id, i64::MAX | i64::MIN) {
            assert_eq!(exact_id, Some(id.to_string().as_str()));
        } else {
            assert!(exact_id.is_none());
        }
    }
    assert_eq!(
        serde_json::from_value::<silt_engine::SearchResponse>(json)?,
        response
    );
    let hits = response.hits;
    let ids: Vec<_> = hits
        .iter()
        .map(|hit| (hit.external_id, hit.doc_id.as_u32()))
        .collect();
    assert_eq!(ids, [(-17, 1), (i64::MIN, 2), (i64::MAX, 0), (0, 3)]);
    docs.last_mut().ok_or("no documents")?.external_id = -17;
    let error = build_to_bytes(&schema, &docs).unwrap_err();
    assert!(
        error
            .to_string()
            .contains("duplicate external ID -17 in documents 2 and 4")
    );
    Ok(())
}

#[test]
fn unsorted_external_ids_fallback_supports_pin_and_exclude() {
    let mut items: Vec<SyntheticItem> =
        SyntheticCatalogIter::with_default_seed(CatalogPreset::Custom(64)).collect();
    items.reverse();
    for (idx, item) in items.iter_mut().enumerate() {
        item.doc_id = silt_engine::DocId(u32::try_from(idx).unwrap());
    }

    let reference = ReferenceEngine::new(
        ReferenceSchema::default_ec_catalog(),
        items.iter().map(ReferenceDocument::from_synthetic),
    );
    let build_docs: Vec<BuildDocument> = items.iter().map(BuildDocument::from_synthetic).collect();
    let (bytes, _) = build_to_bytes(&BuildSchema::default_ec_catalog(), &build_docs).unwrap();
    let index = Index::from_bytes(bytes).unwrap();

    let query = Query {
        q: "マグカップ".to_owned(),
        pin: vec![100_007, 100_000],
        exclude: vec![100_000],
        limit: 10,
        explain: true,
        ..Query::default()
    };
    let actual = index.search(&query).unwrap();
    let expected = reference.search(&query).unwrap();
    assert_full_m3_agreement("unsorted_external_ids", &actual, &expected);
    assert_eq!(actual.hits[0].external_id, 100_007);
    assert!(actual.hits.iter().all(|h| h.external_id != 100_000));
}
