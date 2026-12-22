#![forbid(unsafe_code)]
//! Integration tests for the deterministic synthetic catalog generator and brute-force
//! Reference Engine oracle, including the Golden Query Suite.

use std::collections::HashMap;
use std::sync::LazyLock;

use serde::Deserialize;
use silt_engine::{
    CatalogPreset, DiversityConfig, FilterPredicate, MatchKind, NumericRange, Query,
    ReferenceDocument, ReferenceEngine, ReferenceRule, ReferenceSchema, RuleAction,
    SyntheticCatalogIter, SyntheticItem,
};

#[derive(Debug, Deserialize)]
struct GoldenCase {
    name: String,
    query: Query,
}

static CATALOG_10K: LazyLock<Vec<SyntheticItem>> =
    LazyLock::new(|| SyntheticCatalogIter::with_default_seed(CatalogPreset::Small10k).collect());

static ENGINE_10K: LazyLock<ReferenceEngine> = LazyLock::new(|| {
    let docs = CATALOG_10K.iter().map(ReferenceDocument::from_synthetic);
    ReferenceEngine::new(ReferenceSchema::default_ec_catalog(), docs)
});

fn assert_explain_invariant(resp: &silt_engine::SearchResponse, case_name: &str) {
    for hit in &resp.hits {
        assert!(
            hit.explain.is_some(),
            "{case_name}: missing explain on hit {}",
            hit.external_id
        );
        if let Some(explain) = &hit.explain {
            let diff = (explain.component_sum() - hit.score).abs();
            assert!(
                diff <= 1e-4,
                "{case_name}: explain sum mismatch on {}: sum={} score={} diff={diff}",
                hit.external_id,
                explain.component_sum(),
                hit.score
            );
            let term_sum: f64 = explain.terms.iter().map(|t| t.contribution).sum();
            assert!(
                (term_sum - explain.text_score).abs() <= 1e-9,
                "{case_name}: term contribution sum {term_sum} != text_score {}",
                explain.text_score
            );
        }
    }
}

#[test]
fn golden_query_suite_passes_all_invariants_on_10k() {
    let raw = include_str!("../../../benchmarks/golden_queries.jsonl");
    let mut executed = 0_usize;

    for line in raw.lines().filter(|line| !line.trim().is_empty()) {
        let case: GoldenCase = serde_json::from_str(line).unwrap();
        let resp = ENGINE_10K.search(&case.query).unwrap();
        assert!(
            !resp.hits.is_empty(),
            "golden query `{}` returned 0 hits",
            case.name
        );
        assert_explain_invariant(&resp, &case.name);
        executed = executed.saturating_add(1);
    }

    assert!(executed >= 10, "expected at least 10 golden queries");
}

#[test]
fn kana_folding_produces_identical_results() {
    let q_hira = Query::from_json_str(
        r#"{"q":"まぐかっぷ 陶器","filter":{"category_id":[10],"price_yen":{"gte":500,"lte":3000}},"facets":["category_id","brand_id"],"limit":20,"explain":true}"#,
    )
    .unwrap();
    let q_kata = Query::from_json_str(
        r#"{"q":"マグカップ 陶器","filter":{"category_id":[10],"price_yen":{"gte":500,"lte":3000}},"facets":["category_id","brand_id"],"limit":20,"explain":true}"#,
    )
    .unwrap();
    let q_half = Query::from_json_str(
        r#"{"q":"ﾏｸﾞｶｯﾌﾟ 陶器","filter":{"category_id":[10],"price_yen":{"gte":500,"lte":3000}},"facets":["category_id","brand_id"],"limit":20,"explain":true}"#,
    )
    .unwrap();

    let r_hira = ENGINE_10K.search(&q_hira).unwrap();
    let r_kata = ENGINE_10K.search(&q_kata).unwrap();
    let r_half = ENGINE_10K.search(&q_half).unwrap();

    assert_eq!(r_hira, r_kata);
    assert_eq!(r_hira, r_half);
    assert!(r_hira.hits.iter().any(|h| h.external_id == 100_000));
    assert!(r_hira.hits.iter().any(|h| h.external_id == 100_001));
}

#[test]
fn model_number_and_kanji_queries_match_showcase_items() {
    let q_model = Query {
        q: "ＷＨ－１０００ＸＭ５".to_owned(),
        explain: true,
        ..Query::default()
    };
    let r_model = ENGINE_10K.search(&q_model).unwrap();
    assert!(r_model.hits.iter().any(|h| h.external_id == 100_002));
    assert_explain_invariant(&r_model, "model_number");

    let q_wallet = Query {
        q: "財布".to_owned(),
        explain: true,
        ..Query::default()
    };
    let r_wallet = ENGINE_10K.search(&q_wallet).unwrap();
    assert!(r_wallet.hits.iter().any(|h| h.external_id == 100_004));

    let q_pot = Query {
        q: "鍋".to_owned(),
        explain: true,
        ..Query::default()
    };
    let r_pot = ENGINE_10K.search(&q_pot).unwrap();
    assert!(r_pot.hits.iter().any(|h| h.external_id == 100_005));
}

#[test]
fn typo_prefix_and_infix_decay_work_as_specified() {
    let q_typo = Query {
        q: "mabcook".to_owned(),
        explain: true,
        ..Query::default()
    };
    let r_typo = ENGINE_10K.search(&q_typo).unwrap();
    assert!(r_typo.hits.iter().any(|h| h.external_id == 100_003));
    let first_explain = r_typo.hits[0].explain.as_ref().unwrap();
    assert_eq!(first_explain.terms[0].match_kind, MatchKind::Typo1);
    assert!((first_explain.terms[0].decay - 0.70).abs() <= f64::EPSILON);

    let q_prefix = Query {
        q: "まぐか".to_owned(),
        explain: true,
        ..Query::default()
    };
    // `耐熱ガラス製のまぐかっぷ` joins the particle to the noun, so only `のまぐかっぷ` is a term.
    let r_prefix = ENGINE_10K.search(&q_prefix).unwrap();
    for (kind, decay) in [(MatchKind::Prefix, 0.85), (MatchKind::Infix, 0.75)] {
        let term = r_prefix
            .hits
            .iter()
            .filter_map(|hit| hit.explain.as_ref()?.terms.first())
            .find(|term| term.match_kind == kind)
            .unwrap();
        assert!((term.decay - decay).abs() <= f64::EPSILON, "{kind:?}");
    }
}

#[test]
fn exclude_overrides_pin_and_organic_hits() {
    let query = Query {
        q: "マグカップ".to_owned(),
        pin: vec![100_007, 100_000],
        exclude: vec![100_000],
        limit: 20,
        explain: true,
        ..Query::default()
    };
    let resp = ENGINE_10K.search(&query).unwrap();

    assert_eq!(resp.hits[0].external_id, 100_007);
    assert!(resp.hits[0].pinned);
    assert!(resp.hits.iter().all(|h| h.external_id != 100_000));
    assert_explain_invariant(&resp, "exclude_overrides_pin");
}

#[test]
fn diversity_limits_brand_concentration_in_organic_window_before_pin() {
    let query = Query {
        q: "マグカップ".to_owned(),
        diversity: Some(DiversityConfig {
            field: "brand_id".to_owned(),
            max_per_window: 2,
            window: 10,
        }),
        pin: vec![100_007],
        limit: 15,
        explain: true,
        ..Query::default()
    };
    let resp = ENGINE_10K.search(&query).unwrap();
    assert_eq!(resp.hits[0].external_id, 100_007);
    assert!(resp.hits[0].pinned);

    let item_by_ext: HashMap<i64, &SyntheticItem> = CATALOG_10K
        .iter()
        .map(|item| (item.external_id, item))
        .collect();

    // Check top organic hits (skipping the 1 pinned hit) against max_per_window = 2.
    let mut brand_counts: HashMap<u32, usize> = HashMap::new();
    for hit in resp.hits.iter().skip(1).take(9) {
        assert!(!hit.pinned);
        let brand = item_by_ext[&hit.external_id].brand_id;
        let count = brand_counts.entry(brand).or_insert(0);
        *count = count.saturating_add(1);
        assert!(
            *count <= 2,
            "brand {brand} exceeded max_per_window=2 inside diversity window"
        );
    }
    assert_explain_invariant(&resp, "diversity_and_pin");
}

#[test]
fn facet_counts_match_independent_linear_scan() {
    let mut query = Query {
        q: String::new(),
        facets: vec!["category_id".to_owned(), "brand_id".to_owned()],
        facet_limit: 50,
        limit: 5,
        ..Query::default()
    };
    query.filter.insert(
        "price_yen".to_owned(),
        FilterPredicate::Range(NumericRange {
            gte: Some(1_000.0),
            lte: Some(10_000.0),
            ..NumericRange::default()
        }),
    );

    let resp = ENGINE_10K.search(&query).unwrap();

    let mut expected_total = 0_u64;
    let mut expected_cats: HashMap<i64, u64> = HashMap::new();
    for item in CATALOG_10K.iter() {
        if (1_000..=10_000).contains(&item.price_yen) {
            expected_total = expected_total.saturating_add(1);
            let entry = expected_cats
                .entry(i64::from(item.category_id))
                .or_insert(0);
            *entry = entry.saturating_add(1);
        }
    }

    assert_eq!(resp.total_hits, expected_total);
    let cat_buckets = &resp.facets["category_id"];
    assert_eq!(cat_buckets.len(), expected_cats.len());
    for bucket in cat_buckets {
        assert_eq!(bucket.count, expected_cats[&bucket.value]);
    }
}

#[test]
fn merchandising_rules_boost_demote_and_exclude() {
    let mut schema = ReferenceSchema::default_ec_catalog();
    schema.rules.push(ReferenceRule {
        id: None,
        when_query_contains: Some("マグカップ".to_owned()),
        contexts: Vec::new(),
        external_ids: vec![100_007],
        action: RuleAction::Boost(50.0),
        user_data: None,
    });
    schema.rules.push(ReferenceRule {
        id: None,
        when_query_contains: Some("マグカップ".to_owned()),
        contexts: Vec::new(),
        external_ids: vec![100_001],
        action: RuleAction::Demote(10.0),
        user_data: None,
    });
    schema.rules.push(ReferenceRule {
        id: None,
        when_query_contains: Some("マグカップ".to_owned()),
        contexts: Vec::new(),
        external_ids: vec![100_000],
        action: RuleAction::Exclude,
        user_data: None,
    });

    let docs = SyntheticCatalogIter::with_default_seed(CatalogPreset::Custom(200))
        .map(|item| ReferenceDocument::from_synthetic(&item));
    let engine = ReferenceEngine::new(schema, docs);

    let query = Query {
        q: "まぐかっぷ".to_owned(),
        explain: true,
        limit: 10,
        ..Query::default()
    };
    let resp = engine.search(&query).unwrap();

    assert_eq!(resp.hits[0].external_id, 100_007);
    let top_explain = resp.hits[0].explain.as_ref().unwrap();
    assert!((top_explain.rule_boost - 50.0).abs() <= f64::EPSILON);
    assert!(resp.hits.iter().all(|h| h.external_id != 100_000));
    assert_explain_invariant(&resp, "merchandising_rules");
}
