#![forbid(unsafe_code)]
//! Phase 1 differential tests: verifies 100% agreement between `Index` and `ReferenceEngine`
//! on hits, scores (`1e-5` tolerance), `explain`, `facets`, and query-scoped `facets_stats`
//! across composite boolean filters, `NOT` exclusions, Algolia `filters` syntax, `numericFilters`
//! `!=` / nested `OR`, `optionalFilters` / `sum_or_filters_scores`, full-bucket `facet_query`,
//! plus structured `_highlightResult` and `-field` attribute retrieval tests.

use std::collections::BTreeMap;

use silt_builder::{
    BuildDocument, BuildError, BuildSchema, FacetInput, FastFieldValue, SchemaConfig,
    build_to_bytes,
};
use silt_engine::{
    CatalogPreset, DistinctConfig, DiversityConfig, DocId, FacetSortOrder, FacetStats, FieldId,
    FilterExpr, FilterPredicate, FilterValue, HighlightMatchLevel, HighlightNode, Index, NumericOp,
    NumericRange, OptionalFilter, OptionalFilterGroup, Query, ReferenceDocument, ReferenceEngine,
    ReferenceSchema, ReferenceTextField, SearchPolicy, SearchResponse, SearchScratch,
    SyntheticCatalogIter, SyntheticItem,
};

fn assert_stats_eq(
    label: &str,
    actual: &BTreeMap<String, FacetStats>,
    expected: &BTreeMap<String, FacetStats>,
) {
    assert_eq!(
        actual.len(),
        expected.len(),
        "{label}: facets_stats len mismatch (got={actual:?}, want={expected:?})"
    );
    for (field, want) in expected {
        let got_opt = actual.get(field);
        assert!(
            got_opt.is_some(),
            "{label}: missing facets_stats for `{field}`"
        );
        if let Some(got) = got_opt {
            assert!(
                (got.min - want.min).abs() <= 1e-5,
                "{label}: facets_stats.{field}.min mismatch (got={}, want={})",
                got.min,
                want.min
            );
            assert!(
                (got.max - want.max).abs() <= 1e-5,
                "{label}: facets_stats.{field}.max mismatch (got={}, want={})",
                got.max,
                want.max
            );
            assert!(
                (got.sum - want.sum).abs() <= 1e-4,
                "{label}: facets_stats.{field}.sum mismatch (got={}, want={})",
                got.sum,
                want.sum
            );
            assert!(
                (got.avg - want.avg).abs() <= 1e-5,
                "{label}: facets_stats.{field}.avg mismatch (got={}, want={})",
                got.avg,
                want.avg
            );
        }
    }
}

fn assert_phase1_agreement(label: &str, actual: &SearchResponse, expected: &SearchResponse) {
    assert_eq!(
        actual.total_hits, expected.total_hits,
        "{label}: total_hits mismatch (got={}, want={})",
        actual.total_hits, expected.total_hits
    );
    assert_eq!(actual.facets, expected.facets, "{label}: facets mismatch");
    assert_stats_eq(label, &actual.facets_stats, &expected.facets_stats);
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
            "{label}: pinned mismatch at rank {rank}"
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
                "{label}: explain component_sum invariant violated at rank {rank}"
            );
            assert!((g_exp.text_score - w_exp.text_score).abs() <= 1e-5);
            assert!((g_exp.business_boost - w_exp.business_boost).abs() <= 1e-5);
            assert!((g_exp.affinity_boost - w_exp.affinity_boost).abs() <= 1e-5);
            assert!((g_exp.optional_filter_boost - w_exp.optional_filter_boost).abs() <= 1e-5);
            assert!((g_exp.rule_boost - w_exp.rule_boost).abs() <= 1e-5);
            assert!((g_exp.rule_penalty - w_exp.rule_penalty).abs() <= 1e-5);
        }
    }
}

fn build_10k_pair() -> silt_builder::Result<(Index, ReferenceEngine)> {
    let items: Vec<SyntheticItem> =
        SyntheticCatalogIter::with_default_seed(CatalogPreset::Small10k).collect();
    build_catalog_pair(&items)
}

fn build_catalog_pair(items: &[SyntheticItem]) -> silt_builder::Result<(Index, ReferenceEngine)> {
    let reference = ReferenceEngine::new(
        ReferenceSchema::default_ec_catalog(),
        items.iter().map(ReferenceDocument::from_synthetic),
    );
    let build_docs: Vec<BuildDocument> = items.iter().map(BuildDocument::from_synthetic).collect();
    let (bytes, _) = build_to_bytes(&BuildSchema::default_ec_catalog(), &build_docs)?;
    let index = Index::from_bytes(bytes)?;
    index.verify_payload()?;
    Ok((index, reference))
}

#[test]
fn algolia_filters_negations_and_dynamic_facets_stats_match_reference_on_10k()
-> silt_builder::Result<()> {
    let (index, reference) = build_10k_pair()?;
    let mut scratch = SearchScratch::new();

    // 1. Algolia `filters` with AND / OR / NOT / parentheses / `!=` / `TO` + dynamic `facets_stats`.
    let q_filters = Query {
        q: "マグカップ".to_owned(),
        filters: Some(
            "(category_id:10 OR category_id:20) AND NOT brand_id:3 AND (price_yen < 2500 OR price_yen:4000 TO 6000) AND price_yen != 1800".to_owned(),
        ),
        facets: vec!["category_id".to_owned(), "brand_id".to_owned()],
        facet_stats: vec!["price_yen".to_owned(), "rating_x10".to_owned()],
        limit: 20,
        explain: true,
        ..Query::default()
    };
    let a1 = index.search_with_scratch(&q_filters, &mut scratch)?;
    let e1 = reference.search(&q_filters)?;
    assert_phase1_agreement("algolia_filters_10k", &a1, &e1);
    assert!(a1.total_hits > 0);
    assert!(a1.facets_stats.contains_key("price_yen"));

    // 2. Browse query with top-level NOT + nested OR numeric ranges + wildcard `facet_stats: ["*"]`.
    let q_browse_not = Query {
        q: String::new(),
        filter_expr: Some(FilterExpr::And {
            filters: vec![
                FilterExpr::Facet {
                    field: "category_id".to_owned(),
                    value: FilterValue::Int(10),
                }
                .negate(),
                FilterExpr::Or {
                    filters: vec![
                        FilterExpr::Numeric {
                            field: "price_yen".to_owned(),
                            cmp: NumericOp::Lt,
                            value: 1500.into(),
                        },
                        FilterExpr::Numeric {
                            field: "price_yen".to_owned(),
                            cmp: NumericOp::Gt,
                            value: 9000.into(),
                        },
                    ],
                },
            ],
        }),
        facets: vec!["category_id".to_owned()],
        facet_stats: vec!["*".to_owned()],
        limit: 25,
        ..Query::default()
    };
    let a2 = index.search_with_scratch(&q_browse_not, &mut scratch)?;
    let e2 = reference.search(&q_browse_not)?;
    assert_phase1_agreement("browse_not_and_or_numeric_10k", &a2, &e2);
    assert!(a2.total_hits > 0);
    assert!(a2.facets_stats.contains_key("price_yen"));
    assert!(a2.facets_stats.contains_key("sales_30d"));

    // 3. Unsatisfiable filter yields 0 hits and empty `facets_stats`.
    let q_empty = Query {
        q: "マグカップ".to_owned(),
        filter: BTreeMap::from([(
            "price_yen".to_owned(),
            FilterPredicate::Range(NumericRange {
                gt: Some(1_000_000_000.into()),
                ..NumericRange::default()
            }),
        )]),
        facet_stats: vec!["price_yen".to_owned()],
        ..Query::default()
    };
    let a5 = index.search_with_scratch(&q_empty, &mut scratch)?;
    let e5 = reference.search(&q_empty)?;
    assert_phase1_agreement("empty_match_facets_stats", &a5, &e5);
    assert_eq!(a5.total_hits, 0);
    assert!(a5.facets_stats.is_empty());

    Ok(())
}

#[test]
fn optional_filters_max_and_sum_modes_match_reference_on_10k() -> silt_builder::Result<()> {
    let (index, reference) = build_10k_pair()?;
    let mut scratch = SearchScratch::new();

    let optional_groups = vec![
        OptionalFilterGroup {
            filters: vec![
                OptionalFilter {
                    field: "brand_id".to_owned(),
                    value: FilterValue::Int(2),
                    score: 3.5,
                    negate: false,
                },
                OptionalFilter {
                    field: "category_id".to_owned(),
                    value: FilterValue::Int(10),
                    score: 1.5,
                    negate: false,
                },
            ],
        },
        OptionalFilterGroup {
            filters: vec![OptionalFilter {
                field: "color_id".to_owned(),
                value: FilterValue::Int(1),
                score: 2.0,
                negate: true,
            }],
        },
    ];

    let q_opt_max = Query {
        q: "まぐかっぷ".to_owned(),
        optional_filters: optional_groups.clone(),
        sum_or_filters_scores: false,
        facet_stats: vec!["price_yen".to_owned()],
        limit: 20,
        explain: true,
        ..Query::default()
    };
    let a_max = index.search_with_scratch(&q_opt_max, &mut scratch)?;
    let e_max = reference.search(&q_opt_max)?;
    assert_phase1_agreement("optional_filters_max_10k", &a_max, &e_max);

    let q_opt_sum = Query {
        q: "まぐかっぷ".to_owned(),
        optional_filters: optional_groups,
        sum_or_filters_scores: true,
        facet_stats: vec!["price_yen".to_owned()],
        limit: 20,
        explain: true,
        ..Query::default()
    };
    let a_sum = index.search_with_scratch(&q_opt_sum, &mut scratch)?;
    let e_sum = reference.search(&q_opt_sum)?;
    assert_phase1_agreement("optional_filters_sum_10k", &a_sum, &e_sum);
    Ok(())
}

const RICH_SCHEMA_TOML: &str = r#"
kana_infix = false

[source]
id_column = "id"

[tokenizer]
preset = "ja_en_default"

[[fields.text]]
name = "title"
weight = 2.0
store = true

[[fields.facet]]
name = "brand"
type = "string"

[[fields.facet]]
name = "status"
type = "string"

[[fields.facet]]
name = "_tags"
type = "string[]"

[[fields.facet]]
name = "city"
type = "string"

[[fields.fast]]
name = "price"
type = "i64"

[fields]
stored = ["brand", "_tags", "author", "secret"]
"#;

fn build_rich_string_facet_pair() -> silt_builder::Result<(Index, ReferenceEngine)> {
    build_city_pair("")
}

fn build_city_pair(suffix: &str) -> silt_builder::Result<(Index, ReferenceEngine)> {
    let cfg = SchemaConfig::from_toml_str(RICH_SCHEMA_TOML)?;
    let build_schema = BuildSchema::from_config(&cfg)?;

    let ref_schema = ReferenceSchema {
        text_fields: vec![ReferenceTextField {
            id: FieldId(0),
            name: "title".to_owned(),
            weight: 2.0,
            ascii_substring: false,
        }],
        fast_field_norms: BTreeMap::new(),
        bm25_k1: 1.2,
        bm25_b: 0.75,
        synonyms: BTreeMap::new(),
        rules: Vec::new(),
        attribute_for_distinct: None,
        rendering_content: None,
        kana_infix: false,
        ascii_infix: true,
        kanji_infix: true,
        store_positions: false,
    };

    let mut build_docs = Vec::with_capacity(160);
    let mut ref_docs = Vec::with_capacity(160);

    for i in 0_u32..160 {
        let ext_id = i64::from(i.saturating_add(1));
        let brand = match i % 3 {
            0 => "Apple",
            1 => "Sony",
            _ => "Hario",
        };
        let status = if i % 4 == 0 { "sold" } else { "active" };
        let tags: Vec<String> = match i % 5 {
            0 => vec!["gift".to_owned(), "sale".to_owned()],
            1 => vec!["gift".to_owned(), "new".to_owned()],
            2 => vec!["sale".to_owned(), "archived".to_owned()],
            3 => vec!["gift".to_owned(), "sale".to_owned(), "featured".to_owned()],
            _ => vec!["standard".to_owned()],
        };
        let city = if i == 155 {
            "ホッカイドウ札幌市".to_owned()
        } else {
            format!("City-{i:03}{suffix}")
        };
        let price = i64::from(i.saturating_add(1)).saturating_mul(100);
        let title = if i == 0 {
            "<b>Apple & MacBook</b> Pro 14".to_owned()
        } else if i == 1 {
            "Apple MacBook Air".to_owned()
        } else {
            format!("{brand} Product {i}")
        };

        let mut stored = BTreeMap::new();
        stored.insert("title".to_owned(), serde_json::json!(title));
        stored.insert("brand".to_owned(), serde_json::json!(brand));
        stored.insert("_tags".to_owned(), serde_json::json!(tags));
        stored.insert(
            "author".to_owned(),
            serde_json::json!({
                "name": if i == 0 { "Apple Team" } else { "Staff" },
                "bio": "MacBook specialist & <reviewer>"
            }),
        );
        stored.insert("secret".to_owned(), serde_json::json!("top-secret-cost"));

        build_docs.push(BuildDocument {
            external_id: ext_id,
            text_fields: vec![title.clone()],
            facet_values: vec![
                FacetInput::Str(brand.to_owned()),
                FacetInput::Str(status.to_owned()),
                FacetInput::Strs(tags.clone()),
                FacetInput::Str(city.clone()),
            ],
            fast_values: vec![FastFieldValue::I64(price)],
            stored_fields: stored,
            geo: None,
        });

        let mut string_facets = BTreeMap::new();
        string_facets.insert("brand".to_owned(), vec![brand.to_owned()]);
        string_facets.insert("status".to_owned(), vec![status.to_owned()]);
        string_facets.insert("_tags".to_owned(), tags);
        string_facets.insert("city".to_owned(), vec![city]);

        ref_docs.push(ReferenceDocument {
            doc_id: DocId(i),
            external_id: ext_id,
            text_fields: BTreeMap::from([(FieldId(0), title)]),
            facet_fields: BTreeMap::new(),
            string_facets,
            fast_fields: BTreeMap::from([("price".to_owned(), price.into())]),
            geo: None,
        });
    }

    let (bytes, _) = build_to_bytes(&build_schema, &build_docs)?;
    let index = Index::from_bytes(bytes)?;
    let reference = ReferenceEngine::new(ref_schema, ref_docs);
    Ok((index, reference))
}

#[test]
fn large_string_dictionaries_preserve_filters_order_and_visibility() -> silt_builder::Result<()> {
    for suffix in ["東京".repeat(90), "市区町村\"\\".repeat(50)] {
        let (index, reference) = build_city_pair(&suffix)?;
        let policy = SearchPolicy::default().with_allowed_attributes(vec!["brand".to_owned()]);
        let restricted = index.info_with_policy(&policy);
        assert_eq!(restricted.facet_dictionaries.len(), 1);
        assert!(restricted.facet_dictionaries.contains_key("brand"));
        let query = |sort_by, needle: Option<&str>| Query {
            facets: ["city", "brand"].map(str::to_owned).to_vec(),
            facet_limit: 4,
            facet_query: needle.map(str::to_owned),
            sort_facet_values_by: sort_by,
            ..Query::default()
        };
        let mut filtered = query(FacetSortOrder::Count, None);
        filtered.filters = Some("city:ホッカイドウ札幌市".to_owned());
        for q in [
            filtered,
            query(FacetSortOrder::Alpha, Some("ほっかいどう")),
            query(FacetSortOrder::Count, Some("CITY-15")),
        ] {
            assert_phase1_agreement(
                "large dictionaries",
                &index.search(&q)?,
                &reference.search(&q)?,
            );
        }
        let info = index.info();
        assert_eq!(index.metadata().facet_dictionaries, info.facet_dictionaries);
        assert_eq!(info.facet_dictionaries.get("city").map(Vec::len), Some(160));
        assert_eq!(
            info.facet_dictionaries
                .get("city")
                .and_then(|labels| labels.first()),
            Some(&format!("City-000{suffix}"))
        );
    }
    Ok(())
}

#[test]
fn string_array_facets_conjunctive_and_full_facet_query_match_reference() -> silt_builder::Result<()>
{
    let (index, reference) = build_rich_string_facet_pair()?;

    // 1. Conjunctive `AND` on multi-value string facet (`_tags:gift AND _tags:sale AND NOT status:sold`)
    let q_and_tags = Query {
        filter_expr: Some(FilterExpr::And {
            filters: vec![
                FilterExpr::Facet {
                    field: "_tags".to_owned(),
                    value: FilterValue::Str("gift".to_owned()),
                },
                FilterExpr::Facet {
                    field: "_tags".to_owned(),
                    value: FilterValue::Str("sale".to_owned()),
                },
                FilterExpr::Facet {
                    field: "status".to_owned(),
                    value: FilterValue::Str("sold".to_owned()),
                }
                .negate(),
            ],
        }),
        facets: vec!["brand".to_owned(), "_tags".to_owned()],
        facet_stats: vec!["price".to_owned()],
        limit: 50,
        ..Query::default()
    };
    let a_and = index.search(&q_and_tags)?;
    let e_and = reference.search(&q_and_tags)?;
    assert_phase1_agreement("conjunctive_tags_and_not_status", &a_and, &e_and);
    assert!(a_and.total_hits > 0);

    // 2. Full-bucket `facet_query` finds bucket #155 (`ホッカイドウ札幌市`) via kana folding
    // even when `facet_limit = 5` and `policy.max_facet_limit = 10` (well below 160 buckets!).
    let q_fq = Query {
        facets: vec!["city".to_owned()],
        facet_limit: 5,
        facet_query: Some("ほっかいどう".to_owned()),
        limit: 0,
        ..Query::default()
    };
    let policy = SearchPolicy {
        max_facet_limit: 10,
        ..SearchPolicy::default()
    };
    let a_fq = index.search_with_policy(&q_fq, &policy)?;
    let e_fq = reference.search(&q_fq)?;
    assert_phase1_agreement("full_scan_facet_query_beyond_max_facet_limit", &a_fq, &e_fq);
    let city_buckets = a_fq
        .facets
        .get("city")
        .ok_or_else(|| BuildError::InvalidSchema("missing city facets".to_owned()))?;
    assert_eq!(city_buckets.len(), 1);
    assert_eq!(
        city_buckets.first().and_then(|b| b.label.as_deref()),
        Some("ホッカイドウ札幌市")
    );
    Ok(())
}

#[test]
fn highlight_result_nested_arrays_exclusions_and_html_escaping() -> silt_builder::Result<()> {
    let (index, _) = build_rich_string_facet_pair()?;

    let q_hl = Query {
        q: "apple macbook pro".to_owned(),
        attributes_to_retrieve: Some(vec!["*".to_owned(), "-secret".to_owned()]),
        attributes_to_highlight: Some(vec![
            "title".to_owned(),
            "_tags".to_owned(),
            "author.bio".to_owned(),
        ]),
        highlight: true,
        limit: 5,
        ..Query::default()
    };
    let resp_hl = index.search(&q_hl)?;
    let first = resp_hl
        .hits
        .first()
        .ok_or_else(|| BuildError::InvalidSchema("expected top hit".to_owned()))?;
    assert_eq!(first.external_id, 1);

    let fields = first
        .fields
        .as_ref()
        .ok_or_else(|| BuildError::InvalidSchema("expected fields".to_owned()))?;
    assert!(fields.contains_key("title"));
    assert!(!fields.contains_key("secret"));

    let hl_res = first
        .highlight_result
        .as_ref()
        .ok_or_else(|| BuildError::InvalidSchema("expected highlight_result".to_owned()))?;
    assert!(!hl_res.contains_key("brand"));
    assert!(!hl_res.contains_key("secret"));

    let Some(HighlightNode::Field(title_hl)) = hl_res.get("title") else {
        return Err(BuildError::InvalidSchema(
            "expected HighlightNode::Field for title".to_owned(),
        ));
    };
    assert_eq!(title_hl.match_level, HighlightMatchLevel::Full);
    assert_eq!(title_hl.matched_words, vec!["apple", "macbook", "pro"]);
    assert_eq!(title_hl.fully_highlighted, Some(false));
    assert_eq!(
        title_hl.value,
        "&lt;b&gt;<em>Apple</em> &amp; <em>MacBook</em>&lt;/b&gt; <em>Pro</em> 14"
    );

    let Some(HighlightNode::Array(tag_nodes)) = hl_res.get("_tags") else {
        return Err(BuildError::InvalidSchema(
            "expected HighlightNode::Array for _tags".to_owned(),
        ));
    };
    assert_eq!(tag_nodes.len(), 2);
    assert!(matches!(
        tag_nodes.first(),
        Some(HighlightNode::Field(f)) if f.match_level == HighlightMatchLevel::None && f.value == "gift"
    ));

    let Some(HighlightNode::Object(author_obj)) = hl_res.get("author") else {
        return Err(BuildError::InvalidSchema(
            "expected HighlightNode::Object for author".to_owned(),
        ));
    };
    assert!(!author_obj.contains_key("name"));
    let Some(HighlightNode::Field(bio_hl)) = author_obj.get("bio") else {
        return Err(BuildError::InvalidSchema(
            "expected HighlightNode::Field for author.bio".to_owned(),
        ));
    };
    assert_eq!(bio_hl.match_level, HighlightMatchLevel::Partial);
    assert_eq!(bio_hl.matched_words, vec!["macbook"]);
    assert_eq!(bio_hl.fully_highlighted, Some(false));
    assert_eq!(
        bio_hl.value,
        "<em>MacBook</em> specialist &amp; &lt;reviewer&gt;"
    );

    Ok(())
}

/// Facet counting switches from bitmaps to a per-document column once queries have repeated often
/// enough, so the same query must keep returning the same buckets.
fn assert_repeated_searches_agree(
    index: &Index,
    reference: &ReferenceEngine,
    cases: &[(&str, Query)],
) -> silt_builder::Result<()> {
    let mut scratch = SearchScratch::new();
    let mut expected = Vec::new();
    for (_, query) in cases {
        expected.push(reference.search(query)?);
    }
    for round in 0..40 {
        for ((label, query), want) in cases.iter().zip(&expected) {
            let got = index.search_with_scratch(query, &mut scratch)?;
            assert_phase1_agreement(&format!("{label} (round {round})"), &got, want);
        }
    }
    Ok(())
}

#[test]
fn repeated_facet_queries_match_reference_on_10k() -> silt_builder::Result<()> {
    let (index, reference) = build_10k_pair()?;
    let query = |q: &str, filters: Option<&str>| Query {
        q: q.to_owned(),
        filters: filters.map(str::to_owned),
        facets: ["category_id", "brand_id", "color_id", "condition_id"]
            .map(str::to_owned)
            .to_vec(),
        ..Query::default()
    };
    assert_repeated_searches_agree(
        &index,
        &reference,
        &[
            ("all documents", query("", None)),
            (
                "full-width digits in numeric facets",
                Query {
                    facet_query: Some("１".to_owned()),
                    ..query("", None)
                },
            ),
            ("most documents", query("", Some("NOT category_id:10"))),
            ("text", query("まぐかっぷ", None)),
            ("few", query("", Some("price_yen < 1000"))),
            ("none", query("", Some("price_yen < 0"))),
        ],
    )
}

#[test]
fn repeated_string_facet_queries_match_reference() -> silt_builder::Result<()> {
    let (index, reference) = build_rich_string_facet_pair()?;
    let query = |filters: Option<&str>, facet_query: Option<&str>, sort_by| Query {
        filters: filters.map(str::to_owned),
        facets: ["brand", "status", "_tags", "city"]
            .map(str::to_owned)
            .to_vec(),
        facet_limit: 200,
        facet_query: facet_query.map(str::to_owned),
        sort_facet_values_by: sort_by,
        limit: 5,
        ..Query::default()
    };
    let (by_count, by_label) = (FacetSortOrder::Count, FacetSortOrder::Alpha);
    assert_repeated_searches_agree(
        &index,
        &reference,
        &[
            ("all", query(None, None, by_count)),
            ("tag", query(Some("_tags:gift"), None, by_label)),
            ("not sold", query(Some("NOT status:sold"), None, by_count)),
            ("label", query(Some("brand:Sony"), Some("city-0"), by_label)),
            (
                "full-width digits in labels",
                query(None, Some("－０１"), by_label),
            ),
            ("mixed case", query(None, Some("CiTY-０１"), by_count)),
            ("kana label", query(None, Some("ほっかいどう"), by_count)),
        ],
    )
}

#[test]
fn limited_numeric_facets_match_reference_with_late_winners() -> silt_builder::Result<()> {
    let mut items: Vec<_> = SyntheticCatalogIter::with_default_seed(CatalogPreset::Small10k)
        .take(1500)
        .collect();
    for item in &mut items {
        let id = item.doc_id.as_u32();
        item.brand_id = if id < 1100 { id } else { 1050 + id % 32 };
    }
    let (index, reference) = build_catalog_pair(&items)?;
    for sort_by in [FacetSortOrder::Count, FacetSortOrder::Alpha] {
        for limit in [1, 5, 70, 500, 1100] {
            let query = Query {
                facets: vec!["brand_id".to_owned()],
                facet_limit: limit,
                sort_facet_values_by: sort_by,
                ..Query::default()
            };
            assert_phase1_agreement(
                &format!("numeric facet {sort_by:?} limit {limit}"),
                &index.search(&query)?,
                &reference.search(&query)?,
            );
        }
    }
    Ok(())
}

#[test]
fn limited_singleton_facets_match_reference_after_filtering() -> silt_builder::Result<()> {
    let (index, reference) = build_rich_string_facet_pair()?;
    let query = |sort_by, limit, needle: Option<&str>| Query {
        filters: Some("brand:Sony".to_owned()),
        facets: vec!["city".to_owned()],
        facet_limit: limit,
        facet_query: needle.map(str::to_owned),
        sort_facet_values_by: sort_by,
        ..Query::default()
    };
    let (count, alpha) = (FacetSortOrder::Count, FacetSortOrder::Alpha);
    assert_repeated_searches_agree(
        &index,
        &reference,
        &[
            (
                "cold and warm labels",
                Query {
                    filters: None,
                    ..query(count, 3, Some("City"))
                },
            ),
            ("count ties", query(count, 3, None)),
            ("ordered labels", query(alpha, 2, None)),
            ("late labels", query(alpha, 2, Some("CITY-1"))),
            ("one match", query(count, 1, Some("City-157"))),
            ("no labels", query(alpha, 2, Some("missing"))),
            ("zero limit", query(count, 0, None)),
        ],
    )
}

#[test]
fn repeated_distinct_and_diversity_queries_match_reference() -> silt_builder::Result<()> {
    let distinct = |q: &str, field: &str, max: usize| Query {
        q: q.to_owned(),
        distinct: Some(DistinctConfig::count(max)),
        attribute_for_distinct: Some(field.to_owned()),
        facets: vec![field.to_owned()],
        explain: true,
        limit: 30,
        ..Query::default()
    };
    let diverse = |q: &str, field: &str| Query {
        q: q.to_owned(),
        diversity: Some(DiversityConfig {
            field: field.to_owned(),
            max_per_window: 2,
            window: 10,
        }),
        limit: 30,
        ..Query::default()
    };

    let (index, reference) = build_10k_pair()?;
    assert_repeated_searches_agree(
        &index,
        &reference,
        &[
            ("browse", distinct("", "brand_id", 1)),
            ("text", distinct("まぐかっぷ", "brand_id", 3)),
            ("fast field", distinct("陶器", "rating_x10", 2)),
            ("diverse", diverse("まぐかっぷ", "brand_id")),
        ],
    )?;

    // `_tags` holds several values per document, so it always stays on the bitmap path.
    let (index, reference) = build_rich_string_facet_pair()?;
    assert_repeated_searches_agree(
        &index,
        &reference,
        &[
            ("unique values", distinct("", "city", 1)),
            (
                "filtered unique values",
                Query {
                    filters: Some("NOT status:sold".to_owned()),
                    facets: vec!["brand".to_owned(), "_tags".to_owned()],
                    facet_stats: vec!["price".to_owned()],
                    offset: 7,
                    ..distinct("product", "city", 2)
                },
            ),
            ("few values", distinct("product", "brand", 2)),
            ("several values", distinct("", "_tags", 1)),
            ("diverse unique values", diverse("", "city")),
            (
                "diversity with distinct and a bounded page",
                Query {
                    distinct: Some(DistinctConfig::count(4)),
                    attribute_for_distinct: Some("brand".to_owned()),
                    facets: vec!["status".to_owned()],
                    offset: 2,
                    limit: 3,
                    candidate_limit: 10,
                    ..diverse("product", "city")
                },
            ),
            (
                "diversity cap covers the whole window",
                Query {
                    diversity: Some(DiversityConfig {
                        field: "brand".to_owned(),
                        max_per_window: 3,
                        window: 3,
                    }),
                    ..Query::default()
                },
            ),
            ("diverse labels", diverse("product", "status")),
            ("diverse browse", diverse("", "brand")),
            ("diverse several values", diverse("product", "_tags")),
        ],
    )?;
    Ok(())
}
