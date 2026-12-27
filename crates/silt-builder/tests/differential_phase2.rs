#![forbid(unsafe_code)]
//! Phase 2 differential tests: verifies 100% agreement between `Index` and `ReferenceEngine`
//! on hits, scores (`1e-5` tolerance), `explain`, `facets` (exact order), `facets_stats`,
//! `rating_facets`, `rendering_content`, `user_data`, `applied_rules`, and `ranking_info`,
//! plus stored `_snippetResult` and `SearchPolicy` coverage.

use std::collections::BTreeMap;

use serde_json::json;
use silt_builder::{
    BuildDocument, BuildSchema, FacetInput, FastFieldValue, SchemaConfig, build_to_bytes,
};
use silt_engine::{
    DistinctConfig, DocId, FacetOrdering, FacetOrderingFacets, FacetOrderingValues, FacetSortOrder,
    FacetStats, FieldId, FilterValue, HighlightMatchLevel, Index, MerchandisingRule,
    OptionalFilter, OptionalFilterGroup, Query, QueryType, RankingInfo, RatingFacetSpec,
    ReferenceDocument, ReferenceEngine, ReferenceSchema, ReferenceTextField,
    RemoveWordsIfNoResults, RenderingContent, RuleAction, SearchLogRecord, SearchPolicy,
    SearchResponse, SearchScratch, SnippetNode, SortSpec, TypoToleranceMode, text::normalize_text,
};

const PHASE2_SCHEMA_TOML: &str = r#"
attribute_for_distinct = "product_group"

[source]
id_column = "id"

[tokenizer]
preset = "ja_en_default"

[[fields.text]]
name = "title"
weight = 3.0
store = true

[[fields.text]]
name = "sku"
weight = 2.0
store = true

[[fields.text]]
name = "description"
weight = 1.0
store = true

[[fields.facet]]
name = "product_group"
type = "string"

[[fields.facet]]
name = "brand"
type = "string"

[[fields.facet]]
name = "rating_int"
type = "i64"

[[fields.fast]]
name = "price"
type = "i64"

[[fields.fast]]
name = "rating"
type = "f32"

[fields]
stored = ["product_group", "brand", "tags", "author", "secret"]

[synonyms]
"まぐかっぷ" = ["かっぷ"]
"notebook" = ["laptop"]

[rendering_content.facetOrdering.facets]
order = ["brand", "rating_int", "product_group"]

[rendering_content.facetOrdering.values.brand]
order = ["ZenCraft", "AlphaLab"]
sortRemainingBy = "alpha"

[[rules]]
id = "rule-promo-banner"
when_query_contains = "coffee"
contexts = ["homepage", "campaign"]
action = "none"
user_data = { banner = "Autumn Coffee Sale", discount = 15 }

[[rules]]
id = "rule-boost-mug"
when_query_contains = "mug"
external_ids = [202]
action = { boost = 25.0 }
user_data = { badge = "Editor Pick" }

[[rules]]
id = "rule-ctx-mobile"
contexts = ["mobile"]
external_ids = [103]
action = { boost = 10.0 }
user_data = { layout = "compact" }
"#;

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
        let got = actual.get(field);
        assert!(got.is_some(), "{label}: missing facets_stats `{field}`");
        if let Some(g) = got {
            assert!((g.min - want.min).abs() <= 1e-5, "{label}: {field}.min");
            assert!((g.max - want.max).abs() <= 1e-5, "{label}: {field}.max");
            assert!((g.sum - want.sum).abs() <= 1e-4, "{label}: {field}.sum");
            assert!((g.avg - want.avg).abs() <= 1e-5, "{label}: {field}.avg");
        }
    }
}

fn assert_ranking_info_eq(
    label: &str,
    rank: usize,
    actual: Option<&RankingInfo>,
    expected: Option<&RankingInfo>,
) {
    assert_eq!(
        actual.is_some(),
        expected.is_some(),
        "{label}: rank {rank} ranking_info presence mismatch: {actual:?} vs {expected:?}"
    );
    if let (Some(g), Some(w)) = (actual, expected) {
        assert_eq!(g.nb_typos, w.nb_typos, "{label}: rank {rank} nb_typos");
        assert_eq!(
            g.first_matched_word, w.first_matched_word,
            "{label}: rank {rank} first_matched_word"
        );
        assert_eq!(
            g.nb_exact_words, w.nb_exact_words,
            "{label}: rank {rank} nb_exact_words"
        );
        assert_eq!(g.words, w.words, "{label}: rank {rank} words");
        assert_eq!(g.filters, w.filters, "{label}: rank {rank} filters");
        assert_eq!(g.promoted, w.promoted, "{label}: rank {rank} promoted");
        assert!(
            (g.score - w.score).abs() <= 1e-5,
            "{label}: rank {rank} ranking_info.score got={} want={}",
            g.score,
            w.score
        );
    }
}

fn assert_phase2_agreement(label: &str, actual: &SearchResponse, expected: &SearchResponse) {
    assert_eq!(
        actual.total_hits, expected.total_hits,
        "{label}: total_hits mismatch (got={}, want={})",
        actual.total_hits, expected.total_hits
    );
    assert_eq!(actual.facets, expected.facets, "{label}: facets mismatch");
    assert_stats_eq(label, &actual.facets_stats, &expected.facets_stats);
    assert_eq!(
        actual.rating_facets, expected.rating_facets,
        "{label}: rating_facets mismatch"
    );
    assert_eq!(
        actual.rendering_content, expected.rendering_content,
        "{label}: rendering_content mismatch"
    );
    assert_eq!(
        actual.user_data, expected.user_data,
        "{label}: user_data mismatch"
    );
    assert_eq!(
        actual.applied_rules, expected.applied_rules,
        "{label}: applied_rules mismatch"
    );
    assert_eq!(
        actual.hits.len(),
        expected.hits.len(),
        "{label}: hits.len() mismatch"
    );

    for (rank, (got, want)) in actual.hits.iter().zip(expected.hits.iter()).enumerate() {
        assert_eq!(got.doc_id, want.doc_id, "{label}: doc_id at rank {rank}");
        assert_eq!(
            got.external_id, want.external_id,
            "{label}: external_id at rank {rank}"
        );
        assert_eq!(got.pinned, want.pinned, "{label}: pinned at rank {rank}");
        assert!(
            (got.score - want.score).abs() <= 1e-5,
            "{label}: score mismatch at rank {rank} (got={}, want={})",
            got.score,
            want.score
        );
        if let (Some(g_exp), Some(w_exp)) = (&got.explain, &want.explain) {
            assert!((g_exp.text_score - w_exp.text_score).abs() <= 1e-5);
            assert!((g_exp.business_boost - w_exp.business_boost).abs() <= 1e-5);
            assert!((g_exp.affinity_boost - w_exp.affinity_boost).abs() <= 1e-5);
            assert!((g_exp.optional_filter_boost - w_exp.optional_filter_boost).abs() <= 1e-5);
            assert!((g_exp.rule_boost - w_exp.rule_boost).abs() <= 1e-5);
            assert!((g_exp.rule_penalty - w_exp.rule_penalty).abs() <= 1e-5);
        }
        assert_ranking_info_eq(
            label,
            rank,
            got.ranking_info.as_ref(),
            want.ranking_info.as_ref(),
        );
    }
}

struct SampleItem {
    id: i64,
    title: &'static str,
    sku: &'static str,
    description: &'static str,
    group: &'static str,
    brand: &'static str,
    rating_int: i64,
    price: i64,
    rating: f32,
    tags: &'static [&'static str],
    author_bio: &'static str,
}

const SAMPLE_ITEMS: &[SampleItem] = &[
    SampleItem {
        id: 101,
        title: "Ceramic Coffee Mug Blue",
        sku: "SKU1001",
        description: "Handcrafted <ceramic> & stoneware vessel designed for morning coffee lovers across Japan with durable glaze finish",
        group: "grp-mug",
        brand: "AlphaLab",
        rating_int: 5,
        price: 2200,
        rating: 4.8,
        tags: &["coffee", "ceramic", "gift"],
        author_bio: "Master potter specializing in coffee mugs and <artisan> tableware",
    },
    SampleItem {
        id: 102,
        title: "Ceramic Coffee Mug Red",
        sku: "SKU1002",
        description: "Classic ceramic mug in crimson red for everyday espresso and drip coffee rituals",
        group: "grp-mug",
        brand: "AlphaLab",
        rating_int: 4,
        price: 1800,
        rating: 4.2,
        tags: &["coffee", "red"],
        author_bio: "Studio designer",
    },
    SampleItem {
        id: 103,
        title: "Ceramic Coffee Mug Green",
        sku: "SKU1003",
        description: "Minimalist ceramic coffee cup with matte green glaze and ergonomic handle",
        group: "grp-mug",
        brand: "BetaWorks",
        rating_int: 3,
        price: 1600,
        rating: 3.6,
        tags: &["coffee", "green"],
        author_bio: "Industrial craft",
    },
    SampleItem {
        id: 201,
        title: "Artisan Coffee Grinder Pro",
        sku: "SKU2001",
        description: "Precision burr grinder built for specialty coffee beans and uniform extraction",
        group: "grp-grinder",
        brand: "ZenCraft",
        rating_int: 5,
        price: 9800,
        rating: 5.0,
        tags: &["coffee", "grinder"],
        author_bio: "Barista engineer",
    },
    SampleItem {
        id: 202,
        title: "Travel Mug Insulated Steel",
        sku: "SKU2002",
        description: "Double wall vacuum insulated travel mug keeping beverages warm for eight hours",
        group: "grp-travel",
        brand: "DeltaGear",
        rating_int: 4,
        price: 3400,
        rating: 4.0,
        tags: &["travel", "mug"],
        author_bio: "Outdoor gear lab",
    },
    SampleItem {
        id: 203,
        title: "Travel Mug Lightweight",
        sku: "SKU2003",
        description: "Compact commuter mug for office desks and train trips",
        group: "grp-travel",
        brand: "DeltaGear",
        rating_int: 2,
        price: 2100,
        rating: 2.5,
        tags: &["travel"],
        author_bio: "Commuter studio",
    },
    SampleItem {
        id: 301,
        title: "Ultralight Laptop 14",
        sku: "SKU3001",
        description: "Portable developer laptop computer with silent cooling and bright display",
        group: "grp-laptop",
        brand: "CobaltTech",
        rating_int: 5,
        price: 145_000,
        rating: 4.9,
        tags: &["computer", "laptop"],
        author_bio: "Hardware architect",
    },
    SampleItem {
        id: 302,
        title: "手作り 陶器 カップ 美濃焼",
        sku: "SKU3002",
        description: "岐阜県 の 工房 で 職人が 丁寧に 焼き上げた 温かみのある 陶器 カップ と 珈琲 の 時間 を 楽しむ 器",
        group: "grp-jp-cup",
        brand: "ZenCraft",
        rating_int: 4,
        price: 3200,
        rating: 4.4,
        tags: &["陶器", "カップ"],
        author_bio: "美濃焼 窯元",
    },
    SampleItem {
        id: 303,
        title: "Cozy Espresso Machine",
        sku: "SKX1001",
        description: "Compact home espresso brewer with steam wand and copper boiler",
        group: "grp-espresso",
        brand: "BetaWorks",
        rating_int: 3,
        price: 42_000,
        rating: 3.1,
        tags: &["espresso"],
        author_bio: "Coffee roaster",
    },
    SampleItem {
        id: 304,
        title: "Coffee Kettle Goose Neck",
        sku: "SKU4001",
        description: "Pour over gooseneck kettle for precise coffee brewing temperature control",
        group: "grp-kettle",
        brand: "AlphaLab",
        rating_int: 1,
        price: 5400,
        rating: 1.5,
        tags: &["kettle", "coffee"],
        author_bio: "Kettle maker",
    },
];

fn phase2_reference_schema() -> ReferenceSchema {
    let mut synonyms = BTreeMap::new();
    synonyms.insert(normalize_text("まぐかっぷ"), vec![normalize_text("かっぷ")]);
    synonyms.insert(normalize_text("notebook"), vec![normalize_text("laptop")]);

    let rendering_content = RenderingContent {
        facet_ordering: Some(FacetOrdering {
            facets: Some(FacetOrderingFacets {
                order: vec![
                    "brand".to_owned(),
                    "rating_int".to_owned(),
                    "product_group".to_owned(),
                ],
            }),
            values: BTreeMap::from([(
                "brand".to_owned(),
                FacetOrderingValues {
                    order: vec!["ZenCraft".to_owned(), "AlphaLab".to_owned()],
                    sort_remaining_by: Some("alpha".to_owned()),
                },
            )]),
        }),
    };

    let rules = vec![
        MerchandisingRule {
            id: Some("rule-promo-banner".to_owned()),
            when_query_contains: Some("coffee".to_owned()),
            contexts: vec!["homepage".to_owned(), "campaign".to_owned()],
            external_ids: Vec::new(),
            action: RuleAction::None,
            user_data: Some(json!({ "banner": "Autumn Coffee Sale", "discount": 15 })),
        },
        MerchandisingRule {
            id: Some("rule-boost-mug".to_owned()),
            when_query_contains: Some("mug".to_owned()),
            contexts: Vec::new(),
            external_ids: vec![202],
            action: RuleAction::Boost(25.0),
            user_data: Some(json!({ "badge": "Editor Pick" })),
        },
        MerchandisingRule {
            id: Some("rule-ctx-mobile".to_owned()),
            when_query_contains: None,
            contexts: vec!["mobile".to_owned()],
            external_ids: vec![103],
            action: RuleAction::Boost(10.0),
            user_data: Some(json!({ "layout": "compact" })),
        },
    ];

    ReferenceSchema {
        text_fields: vec![
            ReferenceTextField {
                id: FieldId(0),
                name: "title".to_owned(),
                weight: 3.0,
                ascii_substring: false,
            },
            ReferenceTextField {
                id: FieldId(1),
                name: "sku".to_owned(),
                weight: 2.0,
                ascii_substring: false,
            },
            ReferenceTextField {
                id: FieldId(2),
                name: "description".to_owned(),
                weight: 1.0,
                ascii_substring: false,
            },
        ],
        fast_field_norms: BTreeMap::new(),
        bm25_k1: 1.2,
        bm25_b: 0.75,
        synonyms,
        rules,
        attribute_for_distinct: Some("product_group".to_owned()),
        rendering_content: Some(rendering_content),
        kana_infix: true,
        ascii_infix: true,
        kanji_infix: true,
        store_positions: false,
    }
}

fn build_phase2_pair() -> silt_builder::Result<(Index, ReferenceEngine)> {
    let cfg = SchemaConfig::from_toml_str(PHASE2_SCHEMA_TOML)?;
    let build_schema = BuildSchema::from_config(&cfg)?;
    let ref_schema = phase2_reference_schema();

    let mut build_docs = Vec::with_capacity(SAMPLE_ITEMS.len());
    let mut ref_docs = Vec::with_capacity(SAMPLE_ITEMS.len());

    for (idx, item) in SAMPLE_ITEMS.iter().enumerate() {
        let mut stored = BTreeMap::new();
        stored.insert("title".to_owned(), json!(item.title));
        stored.insert("sku".to_owned(), json!(item.sku));
        stored.insert("description".to_owned(), json!(item.description));
        stored.insert("product_group".to_owned(), json!(item.group));
        stored.insert("brand".to_owned(), json!(item.brand));
        stored.insert("tags".to_owned(), json!(item.tags));
        stored.insert("author".to_owned(), json!({
            "bio": item.author_bio,
            "profile": { "name": { "given": "Mina", "family": "Mori", "other": "hidden" } },
            "works": [{ "title": "Coffee", "type": "Essay" }, { "title": "Tea", "type": "Book" }],
        }));
        stored.insert("secret".to_owned(), json!(format!("secret-{}", item.id)));

        build_docs.push(BuildDocument {
            external_id: item.id,
            text_fields: vec![
                item.title.to_owned(),
                item.sku.to_owned(),
                item.description.to_owned(),
            ],
            facet_values: vec![
                FacetInput::Str(item.group.to_owned()),
                FacetInput::Str(item.brand.to_owned()),
                FacetInput::Int(item.rating_int),
            ],
            fast_values: vec![
                FastFieldValue::I64(item.price),
                FastFieldValue::F32(item.rating),
            ],
            stored_fields: stored,
            geo: None,
        });

        let doc_id = DocId(u32::try_from(idx).unwrap_or(0));
        ref_docs.push(ReferenceDocument {
            doc_id,
            external_id: item.id,
            text_fields: BTreeMap::from([
                (FieldId(0), item.title.to_owned()),
                (FieldId(1), item.sku.to_owned()),
                (FieldId(2), item.description.to_owned()),
            ]),
            facet_fields: BTreeMap::from([("rating_int".to_owned(), item.rating_int)]),
            string_facets: BTreeMap::from([
                ("product_group".to_owned(), vec![item.group.to_owned()]),
                ("brand".to_owned(), vec![item.brand.to_owned()]),
            ]),
            fast_fields: BTreeMap::from([
                ("price".to_owned(), item.price.into()),
                ("rating".to_owned(), f64::from(item.rating).into()),
            ]),
            geo: None,
        });
    }

    let (bytes, _) = build_to_bytes(&build_schema, &build_docs)?;
    let index = Index::from_bytes(bytes)?;
    index.verify_payload()?;
    let reference = ReferenceEngine::new(ref_schema, ref_docs);
    Ok((index, reference))
}

#[test]
fn distinct_deduplication_matches_reference_across_hits_facets_stats_and_ratings()
-> silt_builder::Result<()> {
    let (index, reference) = build_phase2_pair()?;
    let mut scratch = SearchScratch::new();

    // 1. Default schema `attribute_for_distinct` ("product_group") with `distinct: true` (1/group).
    let q_distinct_1 = Query {
        q: "coffee".to_owned(),
        distinct: Some(DistinctConfig::count(1)),
        facets: vec!["brand".to_owned(), "product_group".to_owned()],
        facet_stats: vec!["price".to_owned()],
        rating_facets: vec![RatingFacetSpec::new("rating")],
        limit: 20,
        explain: true,
        ..Query::default()
    };
    let a1 = index.search_with_scratch(&q_distinct_1, &mut scratch)?;
    let e1 = reference.search(&q_distinct_1)?;
    assert_phase2_agreement("distinct_1_schema_default", &a1, &e1);
    // 3 variants in grp-mug collapsed to 1, plus grinder + kettle = 3 distinct groups.
    assert_eq!(a1.total_hits, 3);
    assert_eq!(a1.hits.len(), 3);

    // 2. `distinct: 2` allows up to 2 variants per product_group.
    let q_distinct_2 = Query {
        q: "coffee".to_owned(),
        distinct: Some(DistinctConfig::count(2)),
        facets: vec!["brand".to_owned(), "product_group".to_owned()],
        facet_stats: vec!["price".to_owned()],
        rating_facets: vec![RatingFacetSpec::new("rating")],
        limit: 20,
        ..Query::default()
    };
    let a2 = index.search_with_scratch(&q_distinct_2, &mut scratch)?;
    let e2 = reference.search(&q_distinct_2)?;
    assert_phase2_agreement("distinct_2_schema_default", &a2, &e2);
    assert_eq!(a2.total_hits, 4);

    // 3. Query-level `attribute_for_distinct` override on `brand` + explicit Fast Field `sort`.
    let q_distinct_brand = Query {
        q: String::new(),
        distinct: Some(DistinctConfig::count(1)),
        attribute_for_distinct: Some("brand".to_owned()),
        sort: vec![SortSpec::parse("price:asc")?],
        facets: vec!["brand".to_owned()],
        facet_stats: vec!["price".to_owned()],
        limit: 20,
        ..Query::default()
    };
    let a3 = index.search_with_scratch(&q_distinct_brand, &mut scratch)?;
    let e3 = reference.search(&q_distinct_brand)?;
    assert_phase2_agreement("distinct_override_brand_sorted", &a3, &e3);
    assert_eq!(a3.total_hits, 5); // 5 unique brands

    // 4. `distinct: false` (0) disables deduplication.
    let q_distinct_off = Query {
        q: "coffee".to_owned(),
        distinct: Some(DistinctConfig::count(0)),
        facets: vec!["product_group".to_owned()],
        limit: 20,
        ..Query::default()
    };
    let a4 = index.search_with_scratch(&q_distinct_off, &mut scratch)?;
    let e4 = reference.search(&q_distinct_off)?;
    assert_phase2_agreement("distinct_off", &a4, &e4);
    assert_eq!(a4.total_hits, 5);

    Ok(())
}

#[test]
fn query_controls_restrict_typo_prefix_and_fallback_match_reference() -> silt_builder::Result<()> {
    let (index, reference) = build_phase2_pair()?;
    let mut scratch = SearchScratch::new();

    // 1. `restrict_searchable_attributes` restricts BM25F to `title` (excludes docs matching only `description`).
    let q_restrict = Query {
        q: "stoneware".to_owned(),
        restrict_searchable_attributes: Some(vec!["title".to_owned()]),
        ..Query::default()
    };
    let a_res = index.search_with_scratch(&q_restrict, &mut scratch)?;
    let e_res = reference.search(&q_restrict)?;
    assert_phase2_agreement("restrict_title_only_miss", &a_res, &e_res);
    assert_eq!(a_res.total_hits, 0);

    let q_restrict_desc = Query {
        q: "stoneware".to_owned(),
        restrict_searchable_attributes: Some(vec!["description".to_owned()]),
        explain: true,
        ..Query::default()
    };
    let a_desc = index.search_with_scratch(&q_restrict_desc, &mut scratch)?;
    let e_desc = reference.search(&q_restrict_desc)?;
    assert_phase2_agreement("restrict_description_hit", &a_desc, &e_desc);
    assert_eq!(a_desc.total_hits, 1);
    assert_eq!(a_desc.hits[0].external_id, 101);

    // 2. `typo_tolerance`: false vs true vs min vs strict, plus `disable_typo_tolerance_on_attributes`.
    let q_typo_off = Query {
        q: "coffe".to_owned(),
        typo_tolerance: TypoToleranceMode::False,
        query_type: QueryType::PrefixNone,
        ..Query::default()
    };
    let a_off = index.search_with_scratch(&q_typo_off, &mut scratch)?;
    let e_off = reference.search(&q_typo_off)?;
    assert_phase2_agreement("typo_false", &a_off, &e_off);
    assert_eq!(a_off.total_hits, 0);

    let q_typo_strict = Query {
        q: "cozy".to_owned(),
        typo_tolerance: TypoToleranceMode::Strict,
        query_type: QueryType::PrefixNone,
        ..Query::default()
    };
    let a_strict = index.search_with_scratch(&q_typo_strict, &mut scratch)?;
    let e_strict = reference.search(&q_typo_strict)?;
    assert_phase2_agreement("typo_strict_exact_only", &a_strict, &e_strict);
    assert_eq!(a_strict.total_hits, 1);
    assert_eq!(a_strict.hits[0].external_id, 303);

    let q_typo_min = Query {
        q: "skx1002".to_owned(), // 1 typo from SKU1002 and SKX1001, 2 typos from SKU1001
        typo_tolerance: TypoToleranceMode::Min,
        query_type: QueryType::PrefixNone,
        ..Query::default()
    };
    let a_min = index.search_with_scratch(&q_typo_min, &mut scratch)?;
    let e_min = reference.search(&q_typo_min)?;
    assert_phase2_agreement("typo_min_tiering", &a_min, &e_min);
    assert!(a_min.total_hits >= 1);

    let q_disable_sku_typo = Query {
        q: "sku1009".to_owned(), // 1 typo from SKU1001/1002/1003 in `sku` field
        disable_typo_tolerance_on_attributes: vec!["sku".to_owned()],
        query_type: QueryType::PrefixNone,
        ..Query::default()
    };
    let a_no_sku = index.search_with_scratch(&q_disable_sku_typo, &mut scratch)?;
    let e_no_sku = reference.search(&q_disable_sku_typo)?;
    assert_phase2_agreement("disable_typo_on_sku", &a_no_sku, &e_no_sku);
    assert_eq!(a_no_sku.total_hits, 0);

    // Custom `min_word_size_for_1_typo = 7` suppresses typo on 5-char `"coffe"`.
    let q_min_word = Query {
        q: "coffe".to_owned(),
        min_word_size_for_1_typo: Some(7),
        query_type: QueryType::PrefixNone,
        ..Query::default()
    };
    let a_mw = index.search_with_scratch(&q_min_word, &mut scratch)?;
    let e_mw = reference.search(&q_min_word)?;
    assert_phase2_agreement("min_word_size_1_typo", &a_mw, &e_mw);
    assert_eq!(a_mw.total_hits, 0);

    Ok(())
}

#[test]
fn query_type_and_remove_words_optional_words_and_synonyms_match_reference()
-> silt_builder::Result<()> {
    let (index, reference) = build_phase2_pair()?;
    let mut scratch = SearchScratch::new();

    // 3. `query_type`: `PrefixLast` vs `PrefixAll` vs `PrefixNone`.
    let q_prefix_none = Query {
        q: "espres".to_owned(),
        typo_tolerance: TypoToleranceMode::False,
        query_type: QueryType::PrefixNone,
        ..Query::default()
    };
    assert_phase2_agreement(
        "prefix_none",
        &index.search_with_scratch(&q_prefix_none, &mut scratch)?,
        &reference.search(&q_prefix_none)?,
    );
    assert_eq!(
        index
            .search_with_scratch(&q_prefix_none, &mut scratch)?
            .total_hits,
        0
    );

    let q_prefix_all = Query {
        q: "cera coffee".to_owned(),
        match_all_terms: true,
        typo_tolerance: TypoToleranceMode::False,
        query_type: QueryType::PrefixAll,
        ..Query::default()
    };
    let a_pa = index.search_with_scratch(&q_prefix_all, &mut scratch)?;
    let e_pa = reference.search(&q_prefix_all)?;
    assert_phase2_agreement("prefix_all", &a_pa, &e_pa);
    assert_eq!(a_pa.total_hits, 3);

    // 4. Multi-token `AND` + `remove_words_if_no_results` (`none` / `lastWords` / `firstWords` / `allOptional`) + `optional_words`.
    for (label, mode, expected_hits) in [
        ("rw_none", RemoveWordsIfNoResults::None, 0_u64),
        ("rw_last", RemoveWordsIfNoResults::LastWords, 5_u64),
        ("rw_all_opt", RemoveWordsIfNoResults::AllOptional, 5_u64),
    ] {
        let q = Query {
            q: "coffee nonexistentword".to_owned(),
            match_all_terms: true,
            remove_words_if_no_results: Some(mode),
            typo_tolerance: TypoToleranceMode::False,
            query_type: QueryType::PrefixNone,
            ..Query::default()
        };
        let a = index.search_with_scratch(&q, &mut scratch)?;
        let e = reference.search(&q)?;
        assert_phase2_agreement(label, &a, &e);
        assert_eq!(a.total_hits, expected_hits, "{label}");
    }

    let q_rw_first = Query {
        q: "nonexistentword espresso".to_owned(),
        match_all_terms: true,
        remove_words_if_no_results: Some(RemoveWordsIfNoResults::FirstWords),
        typo_tolerance: TypoToleranceMode::False,
        query_type: QueryType::PrefixNone,
        ..Query::default()
    };
    let a_first = index.search_with_scratch(&q_rw_first, &mut scratch)?;
    let e_first = reference.search(&q_rw_first)?;
    assert_phase2_agreement("rw_first", &a_first, &e_first);
    assert_eq!(a_first.total_hits, 2);

    let q_opt_words = Query {
        q: "coffee nonexistentword".to_owned(),
        match_all_terms: true,
        optional_words: vec!["nonexistentword".to_owned()],
        typo_tolerance: TypoToleranceMode::False,
        query_type: QueryType::PrefixNone,
        ..Query::default()
    };
    let actual_opt = index.search_with_scratch(&q_opt_words, &mut scratch)?;
    let expected_opt = reference.search(&q_opt_words)?;
    assert_phase2_agreement("optional_words", &actual_opt, &expected_opt);
    assert_eq!(actual_opt.total_hits, 5);

    // 5. `enable_synonyms`: true vs false (both ASCII and Japanese synonyms).
    let q_syn_on = Query {
        q: "notebook".to_owned(),
        enable_synonyms: true,
        typo_tolerance: TypoToleranceMode::False,
        query_type: QueryType::PrefixNone,
        ..Query::default()
    };
    let a_syn_on = index.search_with_scratch(&q_syn_on, &mut scratch)?;
    let e_syn_on = reference.search(&q_syn_on)?;
    assert_phase2_agreement("synonyms_enabled", &a_syn_on, &e_syn_on);
    assert_eq!(a_syn_on.total_hits, 1);
    assert_eq!(a_syn_on.hits[0].external_id, 301);

    let q_syn_off = Query {
        enable_synonyms: false,
        ..q_syn_on
    };
    let a_syn_off = index.search_with_scratch(&q_syn_off, &mut scratch)?;
    let e_syn_off = reference.search(&q_syn_off)?;
    assert_phase2_agreement("synonyms_disabled", &a_syn_off, &e_syn_off);
    assert_eq!(a_syn_off.total_hits, 0);

    Ok(())
}

#[test]
fn rating_thresholds_agree_across_repeated_browse_and_filtered_searches() -> silt_builder::Result<()>
{
    let (index, reference) = build_phase2_pair()?;
    for (text, max) in [("", 2), ("coffee", 5), ("", 20), ("", 1), ("mug", 3)] {
        let query = Query {
            q: text.to_owned(),
            rating_facets: vec![RatingFacetSpec::with_max("rating_int", max)],
            ..Query::default()
        };
        assert_phase2_agreement(text, &index.search(&query)?, &reference.search(&query)?);
    }
    Ok(())
}

#[test]
fn facet_sorting_rating_facets_rendering_content_rules_and_diagnostics_match_reference()
-> silt_builder::Result<()> {
    let (index, reference) = build_phase2_pair()?;
    let mut scratch = SearchScratch::new();

    // 1. `sort_facet_values_by`: `"count"` vs `"alpha"` with `facet_limit = 3` + `rating_facets`
    //    (both Fast Field float `rating` and integer facet `rating_int`) + `rendering_content`.
    let q_count = Query {
        q: String::new(),
        facets: vec!["brand".to_owned()],
        facet_limit: 3,
        sort_facet_values_by: FacetSortOrder::Count,
        rating_facets: vec![
            RatingFacetSpec::new("rating"),
            RatingFacetSpec::new("rating_int"),
        ],
        ..Query::default()
    };
    let a_cnt = index.search_with_scratch(&q_count, &mut scratch)?;
    let e_cnt = reference.search(&q_count)?;
    assert_phase2_agreement("facets_sort_count_and_ratings", &a_cnt, &e_cnt);
    assert!(a_cnt.rendering_content.is_some());
    // Verify cumulative >= N monotonicity for Fast Field `rating`.
    let rating_buckets = &a_cnt.rating_facets["rating"];
    assert_eq!(rating_buckets.len(), 5);
    assert_eq!(rating_buckets[0].count, 10); // >= 1
    assert_eq!(rating_buckets[1].count, 9); // >= 2
    assert_eq!(rating_buckets[2].count, 8); // >= 3
    assert_eq!(rating_buckets[3].count, 6); // >= 4
    assert_eq!(rating_buckets[4].count, 1); // >= 5 (only id 201 has 5.0)

    let q_alpha = Query {
        sort_facet_values_by: FacetSortOrder::Alpha,
        ..q_count
    };
    let a_alp = index.search_with_scratch(&q_alpha, &mut scratch)?;
    let e_alp = reference.search(&q_alpha)?;
    assert_phase2_agreement("facets_sort_alpha", &a_alp, &e_alp);
    let alpha_labels: Vec<&str> = a_alp.facets["brand"]
        .iter()
        .filter_map(|b| b.label.as_deref())
        .collect();
    assert_eq!(alpha_labels, vec!["AlphaLab", "BetaWorks", "CobaltTech"]);
    Ok(())
}

#[test]
fn rules_contexts_ranking_info_click_analytics_and_policy_match_reference()
-> silt_builder::Result<()> {
    let (index, reference) = build_phase2_pair()?;
    let mut scratch = SearchScratch::new();

    // 2. Rules (`rule_contexts`, `enable_rules`, `user_data`, `applied_rules`), `get_ranking_info`,
    //    `click_analytics` (`query_id`), pinning promotion, and optional filter match count.
    let q_rules_on = Query {
        q: "coffee mug".to_owned(),
        rule_contexts: vec!["homepage".to_owned(), "mobile".to_owned()],
        enable_rules: true,
        optional_filters: vec![OptionalFilterGroup {
            filters: vec![OptionalFilter {
                field: "brand".to_owned(),
                value: FilterValue::Str("AlphaLab".to_owned()),
                score: 2.0,
                negate: false,
            }],
        }],
        pin: vec![301], // unranked pinned doc
        get_ranking_info: true,
        click_analytics: true,
        log_record: true,
        explain: true,
        limit: 10,
        ..Query::default()
    };
    let a_rules = index.search_with_scratch(&q_rules_on, &mut scratch)?;
    let e_rules = reference.search(&q_rules_on)?;
    assert_phase2_agreement("rules_contexts_ranking_info", &a_rules, &e_rules);
    assert_eq!(
        a_rules.applied_rules,
        vec![
            "rule-promo-banner".to_owned(),
            "rule-boost-mug".to_owned(),
            "rule-ctx-mobile".to_owned(),
        ]
    );
    assert_eq!(a_rules.user_data.len(), 3);
    assert_eq!(a_rules.hits[0].external_id, 301);
    assert!(
        a_rules.hits[0]
            .ranking_info
            .as_ref()
            .is_some_and(|r| r.promoted)
    );
    // Doc 202 was boosted by `rule-boost-mug` -> promoted = true
    let hit_202 = a_rules.hits.iter().find(|h| h.external_id == 202);
    assert!(
        hit_202
            .and_then(|h| h.ranking_info.as_ref())
            .is_some_and(|r| r.promoted)
    );
    // `query_id` is 32 lowercase hex chars and unique across searches
    let qid1 = a_rules.query_id.as_deref().unwrap_or("");
    assert_eq!(qid1.len(), 32);
    assert!(qid1.bytes().all(|b| matches!(b, b'0'..=b'9' | b'a'..=b'f')));
    let a_rules_2 = index.search_with_scratch(&q_rules_on, &mut scratch)?;
    assert_ne!(a_rules_2.query_id.as_deref(), Some(qid1));

    // `log_record` describes the search the same way in both, apart from the random `query_id`.
    let log_of = |response: &SearchResponse| {
        let record = response.log_record.clone();
        assert_eq!(
            record.as_ref().map(|record| record.query_id.clone()),
            Some(response.query_id.clone())
        );
        record.map(|record| SearchLogRecord {
            query_id: None,
            ..record
        })
    };
    let hit_ids: Vec<String> = (a_rules.hits.iter())
        .map(|hit| hit.external_id.to_string())
        .collect();
    let expected_log = SearchLogRecord {
        query: "coffee mug".to_owned(),
        query_normalized: "coffee mug".to_owned(),
        query_id: None,
        total_hits: Some(a_rules.total_hits),
        hit_ids,
        offset: 0,
        limit: 10,
        filters: String::new(),
        sort: String::new(),
        applied_rules: a_rules.applied_rules.clone(),
        silt_version: Some(env!("CARGO_PKG_VERSION").to_owned()),
    };
    assert_eq!(log_of(&a_rules).as_ref(), Some(&expected_log));
    assert_eq!(log_of(&e_rules).as_ref(), Some(&expected_log));

    // 3. `enable_rules: false` suppresses rules, `user_data`, and `applied_rules`.
    let q_rules_off = Query {
        enable_rules: false,
        pin: Vec::new(),
        ..q_rules_on
    };
    let a_roff = index.search_with_scratch(&q_rules_off, &mut scratch)?;
    let e_roff = reference.search(&q_rules_off)?;
    assert_phase2_agreement("rules_disabled", &a_roff, &e_roff);
    assert_eq!(a_roff.applied_rules, Vec::<String>::new());
    assert_eq!(a_roff.user_data, Vec::<serde_json::Value>::new());

    // 4. `SearchPolicy::strict_public()` rejects `get_ranking_info = true`.
    let strict = SearchPolicy::strict_public();
    let q_blocked_ri = Query {
        q: "coffee".to_owned(),
        get_ranking_info: true,
        ..Query::default()
    };
    assert!(index.search_with_policy(&q_blocked_ri, &strict).is_err());

    Ok(())
}

#[test]
fn unrepresentable_scores_fail_for_ranked_and_pinned_documents() -> silt_builder::Result<()> {
    let (index, reference) = build_phase2_pair()?;
    for (text, pin) in [("coffee", vec![]), ("unmatchedterm", vec![101])] {
        let query = Query {
            q: text.to_owned(),
            pin,
            boost: BTreeMap::from([("price".to_owned(), 1e308)]),
            ..Query::default()
        };
        for response in [index.search(&query), reference.search(&query)] {
            assert!(
                matches!(response, Err(silt_engine::SiltError::InvalidQuery(ref message)) if message.contains("not finite"))
            );
        }
    }
    Ok(())
}

#[test]
fn nested_highlights_and_snippets_preserve_siblings_and_array_items()
-> Result<(), Box<dyn std::error::Error>> {
    let (index, _) = build_phase2_pair()?;
    let paths: Vec<String> = [
        "author.profile.name.given",
        "author.works.title",
        "author.profile.name.family",
        "author.works.type",
    ]
    .into_iter()
    .map(str::to_owned)
    .collect();
    let response = index.search(&Query {
        highlight: true,
        attributes_to_highlight: Some(paths.clone()),
        attributes_to_snippet: Some(paths),
        limit: 1,
        ..Query::default()
    })?;
    let hit = response.hits.first().ok_or("missing hit")?;
    for tree in [
        serde_json::to_value(&hit.highlight_result)?,
        serde_json::to_value(&hit.snippet_result)?,
    ] {
        for (path, value) in [
            ("/author/profile/name/given/value", "Mina"),
            ("/author/profile/name/family/value", "Mori"),
            ("/author/works/0/title/value", "Coffee"),
            ("/author/works/1/type/value", "Book"),
        ] {
            assert_eq!(
                tree.pointer(path).and_then(serde_json::Value::as_str),
                Some(value)
            );
        }
        assert!(tree.pointer("/author/profile/name/other").is_none());
        assert!(tree.pointer("/author/bio").is_none());
    }
    Ok(())
}

#[test]
fn snippets_html_escaping_japanese_and_policy_allowlist() -> silt_builder::Result<()> {
    let (index, _reference) = build_phase2_pair()?;

    let q_snip = Query {
        q: "coffee ceramic".to_owned(),
        attributes_to_retrieve: Some(vec!["title".to_owned(), "description".to_owned()]),
        attributes_to_snippet: Some(vec![
            "description:8".to_owned(),
            "tags:5".to_owned(),
            "author.bio:5".to_owned(),
        ]),
        snippet_ellipsis_text: Some("... <more>".to_owned()),
        limit: 5,
        ..Query::default()
    };
    let resp = index.search(&q_snip)?;
    let hit = resp.hits.iter().find(|h| h.external_id == 101);
    assert!(hit.is_some());
    if let Some(h) = hit {
        let snips = h.snippet_result.as_ref();
        assert!(snips.is_some());
        if let Some(map) = snips {
            let desc_opt = match map.get("description") {
                Some(SnippetNode::Field(desc)) => Some(desc),
                _ => None,
            };
            assert!(desc_opt.is_some(), "expected description snippet field");
            if let Some(desc) = desc_opt {
                assert_eq!(desc.match_level, HighlightMatchLevel::Full);
                assert!(desc.value.contains("&lt;<em>ceramic</em>&gt;"));
                assert!(desc.value.contains("&amp;"));
                assert!(desc.value.contains("&lt;more&gt;"));
                assert!(!desc.value.contains("<ceramic>"));
                assert!(!desc.value.contains("<more>"));
            }
            assert!(matches!(map.get("tags"), Some(SnippetNode::Array(_))));
            let bio_opt = match map.get("author") {
                Some(SnippetNode::Object(author)) => match author.get("bio") {
                    Some(SnippetNode::Field(bio)) => Some(bio),
                    _ => None,
                },
                _ => None,
            };
            assert!(bio_opt.is_some(), "expected nested author.bio snippet");
            if let Some(bio) = bio_opt {
                assert_eq!(bio.match_level, HighlightMatchLevel::Partial);
                assert!(bio.value.contains("<em>coffee</em>"));
                assert!(!bio.value.contains("<artisan>"));
            }
        }
    }

    // Japanese snippet test
    let q_jp = Query {
        q: "陶器 カップ".to_owned(),
        attributes_to_snippet: Some(vec!["description:6".to_owned()]),
        limit: 5,
        ..Query::default()
    };
    let resp_jp = index.search(&q_jp)?;
    assert_eq!(resp_jp.hits.len(), 1);
    assert_eq!(resp_jp.hits[0].external_id, 302);
    let jp_desc =
        resp_jp.hits[0]
            .snippet_result
            .as_ref()
            .and_then(|map| match map.get("description") {
                Some(SnippetNode::Field(desc)) => Some(desc),
                _ => None,
            });
    assert!(jp_desc.is_some(), "expected Japanese description snippet");
    if let Some(desc) = jp_desc {
        assert_eq!(desc.match_level, HighlightMatchLevel::Full);
        assert!(desc.value.contains("<em>陶器</em>"));
        assert!(desc.value.contains("<em>カップ</em>"));
        assert!(desc.value.contains('…'));
    }

    // SearchPolicy `allowed_attributes` blocks disallowed snippet field (`secret:5`).
    let policy = SearchPolicy::default()
        .with_allowed_attributes(vec!["title".to_owned(), "description".to_owned()]);
    let q_forbidden = Query {
        q: "coffee".to_owned(),
        attributes_to_snippet: Some(vec!["secret:5".to_owned()]),
        ..Query::default()
    };
    assert!(index.search_with_policy(&q_forbidden, &policy).is_err());

    Ok(())
}
