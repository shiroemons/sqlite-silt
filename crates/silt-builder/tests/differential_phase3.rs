#![forbid(unsafe_code)]
//! Phase 3 differential & backward-compatibility tests:
//! - Verifies 100% agreement between `Index` and `ReferenceEngine` across `geoSearch`,
//!   `advancedSyntax` (`-term`, `-"phrase"`, `"exact phrase"`), `relevantSort`
//!   (`relevancyStrictness` / `appliedRelevancyStrictness`), and `removeStopWords` /
//!   `ignorePlurals` (`queryLanguages`) on `total_hits`, `hits`, `scores` (`1e-5`),
//!   `explain`, `facets`, `facets_stats`, `_rankingInfo`, and `applied_relevancy_strictness`.
//! - Verifies strict `.silt` v1 backward compatibility (files without `__geo_lat`/`__geo_lng`
//!   or `SectionKind::Positions`, both with and without `StoredDocs`), plus CRC32C / alignment
//!   integrity via `Index::verify_payload()`.

use std::collections::BTreeMap;

use serde_json::json;
use silt_builder::{
    BuildDocument, BuildSchema, FacetInput, FastFieldValue, SchemaConfig, build_to_bytes,
};
use silt_engine::{
    AroundPrecision, AroundPrecisionRange, AroundRadius, DistinctConfig, DocId, FacetStats,
    FieldId, GeoBoundingBox, GeoPoint, GeoPolygon, Index, LanguageOption, Query, QueryType,
    RankingInfo, ReferenceDocument, ReferenceEngine, ReferenceSchema, ReferenceTextField,
    RemoveWordsIfNoResults, SearchResponse, SearchScratch, SortSpec, TypoToleranceMode,
};

const PHASE3_SCHEMA_TOML: &str = r#"
attribute_for_distinct = "brand"
store_positions = true

[source]
id_column = "id"

[tokenizer]
preset = "ja_en_default"

[[fields.text]]
name = "title"
weight = 3.0
store = true

[[fields.text]]
name = "description"
weight = 1.0
store = true

[[fields.facet]]
name = "category"
type = "string"

[[fields.facet]]
name = "brand"
type = "string"

[[fields.fast]]
name = "price"
type = "i64"

[[fields.fast]]
name = "rating"
type = "f32"

[fields.geo]
source = "_geoloc"
store = true

[fields]
stored = ["category", "brand", "price", "rating"]
"#;

const LEGACY_V1_STORED_SCHEMA_TOML: &str = r#"
kana_infix = false
ascii_infix = false
kanji_infix = false

[source]
id_column = "id"

[tokenizer]
preset = "ja_en_default"

[[fields.text]]
name = "title"
weight = 3.0
store = true

[[fields.text]]
name = "description"
weight = 1.0
store = true

[[fields.facet]]
name = "category"
type = "string"

[[fields.fast]]
name = "price"
type = "i64"
"#;

const LEGACY_V1_NO_STORED_SCHEMA_TOML: &str = r#"
kana_infix = false
ascii_infix = false
kanji_infix = false

[source]
id_column = "id"

[tokenizer]
preset = "ja_en_default"

[[fields.text]]
name = "title"
weight = 3.0

[[fields.text]]
name = "description"
weight = 1.0

[[fields.facet]]
name = "category"
type = "string"

[[fields.fast]]
name = "price"
type = "i64"
"#;

struct RawItem {
    id: i64,
    title: &'static str,
    description: &'static str,
    category: &'static str,
    brand: &'static str,
    price: i32,
    rating: f32,
    geo: Option<(f64, f64)>,
}

const SAMPLE_ITEMS: &[RawItem] = &[
    RawItem {
        id: 101,
        title: "Handcrafted Coffee Mug Tokyo",
        description: "Artisan ceramic coffee mug for travel and daily pour over",
        category: "drinkware",
        brand: "KuroCraft",
        price: 2800,
        rating: 4.8,
        geo: Some((35.6812, 139.7671)), // Tokyo Station
    },
    RawItem {
        id: 102,
        title: "Coffee Beans Grinder Set",
        description: "Stainless mug coffee bundle with ceramic burr grinder and knives",
        category: "drinkware",
        brand: "KuroCraft",
        price: 6500,
        rating: 4.5,
        geo: Some((35.6580, 139.7016)), // Shibuya (~6.4km)
    },
    RawItem {
        id: 103,
        title: "Travel Tea Box Set",
        description: "Portable tea boxes and travel cup for outdoor camping",
        category: "drinkware",
        brand: "MoriGear",
        price: 1800,
        rating: 4.2,
        geo: Some((35.6896, 139.7006)), // Shinjuku (~6.1km)
    },
    RawItem {
        id: 104,
        title: "WH-1000XM5 Wireless Headphones",
        description: "Flagship noise cancelling headphones for children and adults",
        category: "audio",
        brand: "SonicJP",
        price: 42000,
        rating: 4.9,
        geo: Some((35.4658, 139.6223)), // Yokohama (~27.3km)
    },
    RawItem {
        id: 105,
        title: "陶器 コーヒー サーバー",
        description: "職人達 が 作る 陶器 の ドリップ サーバ と カップ",
        category: "drinkware",
        brand: "KansaiKiln",
        price: 3900,
        rating: 4.6,
        geo: Some((34.6937, 135.5023)), // Osaka (~403km)
    },
    RawItem {
        id: 106,
        title: "職人 手作り バイオリン ケース",
        description: "人々 に 愛される 軽量 ヴァイオリン 収納 ボックス",
        category: "music",
        brand: "KyotoStrings",
        price: 15000,
        rating: 4.7,
        geo: Some((35.0116, 135.7681)), // Kyoto (~370km)
    },
    RawItem {
        id: 107,
        title: "Minimalist Coffee Mug",
        description: "Budget plain mug without handle",
        category: "drinkware",
        brand: "KitaHome",
        price: 900,
        rating: 3.2,
        geo: Some((43.0618, 141.3545)), // Sapporo (~831km)
    },
    RawItem {
        id: 108,
        title: "Digital Coffee Brewing Guide",
        description: "Online guide covering coffee mug care and espresso ratios",
        category: "books",
        brand: "PressLab",
        price: 1200,
        rating: 4.1,
        geo: None,
    },
];

fn build_fixture() -> silt_builder::Result<(Index, ReferenceEngine)> {
    let config = SchemaConfig::from_toml_str(PHASE3_SCHEMA_TOML)?;
    let build_schema = BuildSchema::from_config(&config)?;

    let mut build_docs = Vec::with_capacity(SAMPLE_ITEMS.len());
    let mut ref_docs = Vec::with_capacity(SAMPLE_ITEMS.len());

    for (idx, item) in SAMPLE_ITEMS.iter().enumerate() {
        let geo_pt = item.geo.map(|(lat, lng)| GeoPoint { lat, lng });

        let mut stored_fields = BTreeMap::new();
        stored_fields.insert("title".to_owned(), json!(item.title));
        stored_fields.insert("description".to_owned(), json!(item.description));
        stored_fields.insert("category".to_owned(), json!(item.category));
        stored_fields.insert("brand".to_owned(), json!(item.brand));
        stored_fields.insert("price".to_owned(), json!(item.price));
        stored_fields.insert("rating".to_owned(), json!(item.rating));
        if let Some(pt) = geo_pt {
            stored_fields.insert(
                "_geoloc".to_owned(),
                json!({ "lat": pt.lat, "lng": pt.lng }),
            );
        }

        build_docs.push(BuildDocument {
            external_id: item.id,
            text_fields: vec![item.title.to_owned(), item.description.to_owned()],
            facet_values: vec![
                FacetInput::Str(item.category.to_owned()),
                FacetInput::Str(item.brand.to_owned()),
            ],
            fast_values: vec![
                FastFieldValue::I64(i64::from(item.price)),
                FastFieldValue::F32(item.rating),
            ],
            geo: geo_pt,
            stored_fields,
        });

        let mut ref_text = BTreeMap::new();
        ref_text.insert(FieldId(0), item.title.to_owned());
        ref_text.insert(FieldId(1), item.description.to_owned());

        let mut ref_str_facets = BTreeMap::new();
        ref_str_facets.insert("category".to_owned(), vec![item.category.to_owned()]);
        ref_str_facets.insert("brand".to_owned(), vec![item.brand.to_owned()]);

        let mut ref_fast = BTreeMap::new();
        ref_fast.insert("price".to_owned(), item.price.into());
        ref_fast.insert("rating".to_owned(), f64::from(item.rating).into());

        ref_docs.push(ReferenceDocument {
            doc_id: DocId(u32::try_from(idx).unwrap_or(0)),
            external_id: item.id,
            text_fields: ref_text,
            facet_fields: BTreeMap::new(),
            string_facets: ref_str_facets,
            fast_fields: ref_fast,
            geo: geo_pt,
        });
    }

    let (bytes, _stats) = build_to_bytes(&build_schema, &build_docs)?;
    let index = Index::from_bytes(bytes)?;
    index.verify_payload()?;
    assert!(index.has_geo(), "phase3 index must expose geo columns");
    assert!(
        index.has_positions(),
        "phase3 index must expose SectionKind::Positions"
    );

    let ref_schema = ReferenceSchema {
        text_fields: vec![
            ReferenceTextField {
                id: FieldId(0),
                name: "title".to_owned(),
                weight: 3.0,
                ascii_substring: false,
            },
            ReferenceTextField {
                id: FieldId(1),
                name: "description".to_owned(),
                weight: 1.0,
                ascii_substring: false,
            },
        ],
        fast_field_norms: BTreeMap::new(),
        bm25_k1: 1.2,
        bm25_b: 0.75,
        synonyms: BTreeMap::new(),
        rules: Vec::new(),
        attribute_for_distinct: Some("brand".to_owned()),
        rendering_content: None,
        kana_infix: true,
        ascii_infix: true,
        kanji_infix: true,
        store_positions: true,
    };
    let reference = ReferenceEngine::new(ref_schema, ref_docs);

    Ok((index, reference))
}

fn assert_stats_eq(
    label: &str,
    actual: &BTreeMap<String, FacetStats>,
    expected: &BTreeMap<String, FacetStats>,
) {
    assert_eq!(actual.len(), expected.len(), "{label}: facets_stats len");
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
        "{label}: rank {rank} ranking_info presence mismatch"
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
        assert_eq!(
            g.geo_distance, w.geo_distance,
            "{label}: rank {rank} geo_distance"
        );
        assert_eq!(
            g.geo_precision, w.geo_precision,
            "{label}: rank {rank} geo_precision"
        );
        assert_eq!(
            g.matched_geo_location, w.matched_geo_location,
            "{label}: rank {rank} matched_geo_location"
        );
    }
}

fn assert_phase3_agreement(label: &str, actual: &SearchResponse, expected: &SearchResponse) {
    assert_eq!(
        actual.total_hits, expected.total_hits,
        "{label}: total_hits mismatch (got={}, want={})",
        actual.total_hits, expected.total_hits
    );
    assert_eq!(
        actual.applied_relevancy_strictness, expected.applied_relevancy_strictness,
        "{label}: applied_relevancy_strictness mismatch"
    );
    assert_eq!(
        actual.hits.len(),
        expected.hits.len(),
        "{label}: hits.len() mismatch"
    );
    for (rank, (g, w)) in actual.hits.iter().zip(expected.hits.iter()).enumerate() {
        assert_eq!(g.doc_id, w.doc_id, "{label}: rank {rank} doc_id mismatch");
        assert_eq!(
            g.external_id, w.external_id,
            "{label}: rank {rank} external_id mismatch"
        );
        assert_eq!(g.pinned, w.pinned, "{label}: rank {rank} pinned mismatch");
        assert!(
            (g.score - w.score).abs() <= 1e-5,
            "{label}: rank {rank} score mismatch got={} want={}",
            g.score,
            w.score
        );
        assert_ranking_info_eq(
            label,
            rank,
            g.ranking_info.as_ref(),
            w.ranking_info.as_ref(),
        );
        assert_eq!(
            g.explain.is_some(),
            w.explain.is_some(),
            "{label}: rank {rank} explain presence"
        );
        if let (Some(ge), Some(we)) = (&g.explain, &w.explain) {
            assert!(
                (ge.text_score - we.text_score).abs() <= 1e-5,
                "{label}: rank {rank} explain.text_score"
            );
            assert!(
                (ge.total - we.total).abs() <= 1e-5,
                "{label}: rank {rank} explain.total"
            );
        }
    }
    assert_eq!(actual.facets, expected.facets, "{label}: facets mismatch");
    assert_stats_eq(label, &actual.facets_stats, &expected.facets_stats);
}

const fn pt(lat: f64, lng: f64) -> GeoPoint {
    GeoPoint { lat, lng }
}

fn hit_ids(resp: &SearchResponse) -> Vec<i64> {
    resp.hits.iter().map(|h| h.external_id).collect()
}

fn sorted_hit_ids(resp: &SearchResponse) -> Vec<i64> {
    let mut ids = hit_ids(resp);
    ids.sort_unstable();
    ids
}

fn run_diff(
    label: &str,
    index: &Index,
    reference: &ReferenceEngine,
    query: &Query,
) -> silt_builder::Result<SearchResponse> {
    let mut scratch = SearchScratch::default();
    let actual = index.search_with_scratch(query, &mut scratch)?;
    let expected = reference.search(query)?;
    assert_phase3_agreement(label, &actual, &expected);
    Ok(actual)
}

#[test]
fn differential_geo_around_radius_and_precision() -> silt_builder::Result<()> {
    let (index, reference) = build_fixture()?;
    let tokyo = pt(35.6812, 139.7671);

    // 1. aroundLatLng + numeric aroundRadius (10km -> Tokyo 101, Shinjuku 103, Shibuya 102)
    let r_radius = run_diff(
        "geo_radius_10km",
        &index,
        &reference,
        &Query {
            around_lat_lng: Some(tokyo),
            around_radius: Some(AroundRadius::Meters(10_000)),
            facets: vec!["category".to_owned(), "brand".to_owned()],
            facet_stats: vec!["price".to_owned()],
            get_ranking_info: true,
            explain: true,
            ..Query::default()
        },
    )?;
    assert_eq!(hit_ids(&r_radius), vec![101, 103, 102]);
    let ri0 = r_radius.hits.first().and_then(|h| h.ranking_info.as_ref());
    assert_eq!(ri0.and_then(|r| r.geo_distance), Some(0));
    assert_eq!(ri0.and_then(|r| r.geo_precision), Some(1));
    assert_eq!(
        ri0.and_then(|r| r.matched_geo_location.as_ref())
            .map(|m| m.distance),
        Some(0)
    );

    // 2. aroundRadius: "all" (all 8 docs; missing-geo 108 last without geoDistance)
    let r_all = run_diff(
        "geo_radius_all",
        &index,
        &reference,
        &Query {
            around_lat_lng: Some(tokyo),
            around_radius: Some(AroundRadius::All),
            get_ranking_info: true,
            ..Query::default()
        },
    )?;
    assert_eq!(r_all.total_hits, 8);
    assert_eq!(r_all.hits.last().map(|h| h.external_id), Some(108));
    let ri_last = r_all.hits.last().and_then(|h| h.ranking_info.as_ref());
    assert_eq!(ri_last.and_then(|r| r.geo_distance), None);
    assert_eq!(ri_last.and_then(|r| r.matched_geo_location.as_ref()), None);

    // 3. aroundPrecision fixed (10km bucket -> ties break by text relevance) & step ranges
    let r_prec = run_diff(
        "geo_precision_fixed",
        &index,
        &reference,
        &Query {
            q: "coffee mug".to_owned(),
            around_lat_lng: Some(tokyo),
            around_radius: Some(AroundRadius::Meters(50_000)),
            around_precision: Some(AroundPrecision::Fixed(10_000)),
            get_ranking_info: true,
            ..Query::default()
        },
    )?;
    assert_eq!(r_prec.total_hits, 2);
    assert_eq!(r_prec.hits.first().map(|h| h.external_id), Some(101));
    assert_eq!(
        r_prec
            .hits
            .get(1)
            .and_then(|h| h.ranking_info.as_ref())
            .and_then(|r| r.geo_distance),
        Some(0)
    );
    let _ = run_diff(
        "geo_precision_ranges",
        &index,
        &reference,
        &Query {
            around_lat_lng: Some(tokyo),
            around_radius: Some(AroundRadius::Meters(50_000)),
            around_precision: Some(AroundPrecision::Ranges(vec![
                AroundPrecisionRange {
                    from: 0,
                    value: 500,
                },
                AroundPrecisionRange {
                    from: 5_000,
                    value: 5_000,
                },
            ])),
            get_ranking_info: true,
            ..Query::default()
        },
    )?;
    Ok(())
}

#[test]
fn differential_geo_minimum_radius_bbox_polygon_and_sort() -> silt_builder::Result<()> {
    let (index, reference) = build_fixture()?;
    let tokyo = pt(35.6812, 139.7671);

    // 1. minimumAroundRadius expanding to reach limit=4 & floor already sufficient
    let r_min_expand = run_diff(
        "geo_min_radius_expand",
        &index,
        &reference,
        &Query {
            around_lat_lng: Some(tokyo),
            minimum_around_radius: Some(5_000),
            limit: 4,
            get_ranking_info: true,
            ..Query::default()
        },
    )?;
    assert_eq!(hit_ids(&r_min_expand), vec![101, 103, 102, 104]);

    let r_min_floor = run_diff(
        "geo_min_radius_floor",
        &index,
        &reference,
        &Query {
            around_lat_lng: Some(tokyo),
            minimum_around_radius: Some(50_000),
            limit: 2,
            ..Query::default()
        },
    )?;
    assert_eq!(r_min_floor.total_hits, 4);
    assert_eq!(r_min_floor.hits.len(), 2);

    // 2. insideBoundingBox (NE-SW and SW-NE multi-box OR covering Tokyo + Kansai)
    let r_bbox = run_diff(
        "geo_bbox_multi",
        &index,
        &reference,
        &Query {
            inside_bounding_box: vec![
                GeoBoundingBox {
                    p1_lat: 35.75,
                    p1_lng: 139.85,
                    p2_lat: 35.60,
                    p2_lng: 139.65,
                },
                GeoBoundingBox {
                    p1_lat: 34.50,
                    p1_lng: 135.40,
                    p2_lat: 35.10,
                    p2_lng: 135.90,
                },
            ],
            facets: vec!["category".to_owned()],
            get_ranking_info: true,
            ..Query::default()
        },
    )?;
    assert_eq!(sorted_hit_ids(&r_bbox), vec![101, 102, 103, 105, 106]);

    // 3. insidePolygon (Kansai polygon + Sapporo polygon OR)
    let r_poly = run_diff(
        "geo_polygon_multi",
        &index,
        &reference,
        &Query {
            inside_polygon: vec![
                GeoPolygon {
                    points: vec![
                        pt(34.5, 135.3),
                        pt(34.5, 136.0),
                        pt(35.2, 136.0),
                        pt(35.2, 135.3),
                    ],
                },
                GeoPolygon {
                    points: vec![
                        pt(42.8, 141.0),
                        pt(42.8, 141.7),
                        pt(43.3, 141.7),
                        pt(43.3, 141.0),
                    ],
                },
            ],
            get_ranking_info: true,
            ..Query::default()
        },
    )?;
    assert_eq!(sorted_hit_ids(&r_poly), vec![105, 106, 107]);

    // 4. Explicit _geo:desc sort + distinct
    let r_geo_desc = run_diff(
        "geo_sort_desc_distinct",
        &index,
        &reference,
        &Query {
            around_lat_lng: Some(tokyo),
            around_radius: Some(AroundRadius::All),
            sort: vec![SortSpec::parse("_geo:desc")?],
            distinct: Some(DistinctConfig::count(1)),
            facets: vec!["brand".to_owned()],
            get_ranking_info: true,
            ..Query::default()
        },
    )?;
    assert_eq!(r_geo_desc.hits.first().map(|h| h.external_id), Some(107));
    assert_eq!(r_geo_desc.hits.last().map(|h| h.external_id), Some(108));
    assert_eq!(r_geo_desc.total_hits, 7);
    Ok(())
}

#[test]
fn differential_advanced_syntax_phrases_and_exclusions() -> silt_builder::Result<()> {
    let (index, reference) = build_fixture()?;
    let adv_query = |q: &str| Query {
        q: q.to_owned(),
        advanced_syntax: true,
        match_all_terms: true,
        ..Query::default()
    };

    // 1. Exact EN phrase `"coffee mug"` matches 101, 107, 108 and REJECTS 102 ("mug coffee")
    let r_phrase = run_diff(
        "adv_exact_phrase_en",
        &index,
        &reference,
        &Query {
            facets: vec!["category".to_owned()],
            facet_stats: vec!["price".to_owned()],
            get_ranking_info: true,
            explain: true,
            ..adv_query("\"coffee mug\"")
        },
    )?;
    assert_eq!(sorted_hit_ids(&r_phrase), vec![101, 107, 108]);

    // 2. Exact phrase + `-term` exclusion
    let r_phrase_excl = run_diff(
        "adv_phrase_minus_term",
        &index,
        &reference,
        &adv_query("\"coffee mug\" -budget"),
    )?;
    assert_eq!(sorted_hit_ids(&r_phrase_excl), vec![101, 108]);

    // 3. Excluded phrase: `coffee -"coffee mug"` keeps 102 only
    let r_excl_phrase = run_diff(
        "adv_excluded_phrase",
        &index,
        &reference,
        &adv_query("coffee -\"coffee mug\""),
    )?;
    assert_eq!(hit_ids(&r_excl_phrase), vec![102]);

    // 4. Japanese exact phrase: `"陶器 コーヒー"` matches 105 only
    let r_ja_phrase = run_diff(
        "adv_exact_phrase_ja",
        &index,
        &reference,
        &adv_query("\"陶器 コーヒー\""),
    )?;
    assert_eq!(hit_ids(&r_ja_phrase), vec![105]);

    // 5. Exclusion-only query (`-coffee`)
    let r_excl_only = run_diff(
        "adv_exclusion_only",
        &index,
        &reference,
        &Query {
            q: "-coffee".to_owned(),
            advanced_syntax: true,
            facets: vec!["category".to_owned()],
            ..Query::default()
        },
    )?;
    assert_eq!(sorted_hit_ids(&r_excl_only), vec![103, 104, 105, 106]);

    // 6. Hyphenated model number preserved under advanced_syntax
    let r_model = run_diff(
        "adv_model_number",
        &index,
        &reference,
        &adv_query("WH-1000XM5 -budget"),
    )?;
    assert_eq!(hit_ids(&r_model), vec![104]);
    Ok(())
}

/// A query without results is retried with fewer words and more typos. These attempts skip the documents
/// that earlier ones have ruled out, which must not change what they find.
#[test]
fn differential_retries_with_filters_phrases_and_geo() -> silt_builder::Result<()> {
    let (index, reference) = build_fixture()?;
    let tokyo = pt(35.6812, 139.7671);
    let kansai = [(34.5, 135.3), (34.5, 136.0), (35.2, 136.0), (35.2, 135.3)];
    let filtered = |filters: &str| Query {
        filters: Some(filters.to_owned()),
        ..Query::default()
    };
    let nearest = Query {
        around_lat_lng: Some(tokyo),
        minimum_around_radius: Some(1_000),
        limit: 2,
        ..Query::default()
    };
    let restrictions = [
        Query::default(),
        filtered("price < 3000"),
        filtered("category:music OR (category:audio AND NOT price < 50000)"),
        Query {
            inside_polygon: vec![GeoPolygon {
                points: kansai.map(|(lat, lng)| pt(lat, lng)).to_vec(),
            }],
            ..Query::default()
        },
        Query {
            around_lat_lng: Some(tokyo),
            around_radius: Some(AroundRadius::Meters(7_000)),
            ..Query::default()
        },
        nearest.clone(),
        Query {
            filters: Some("price > 1000".to_owned()),
            ..nearest.clone()
        },
    ];
    for q in [
        "coffee mug tokyo sapporo",
        "cofee mag hedphones",
        "\"coffee mug\" handle ceramic",
        "travel \"coffee mug\" brewing cancelling",
        "\"mug coffee\" \"coffee mug\"",
        "coffee -\"coffee mug\" guide travel",
        "陶器 サーバー バイオリン",
    ] {
        for typo_tolerance in [
            TypoToleranceMode::True,
            TypoToleranceMode::Min,
            TypoToleranceMode::Strict,
            TypoToleranceMode::False,
        ] {
            for retry in [
                RemoveWordsIfNoResults::None,
                RemoveWordsIfNoResults::LastWords,
                RemoveWordsIfNoResults::FirstWords,
                RemoveWordsIfNoResults::AllOptional,
            ] {
                for (number, restriction) in restrictions.iter().enumerate() {
                    let label = format!("{q} / {typo_tolerance:?} / {retry:?} / {number}");
                    let query = Query {
                        q: q.to_owned(),
                        advanced_syntax: true,
                        match_all_terms: true,
                        typo_tolerance,
                        remove_words_if_no_results: Some(retry),
                        facets: vec!["brand".to_owned()],
                        ..restriction.clone()
                    };
                    run_diff(&label, &index, &reference, &query)?;
                }
            }
        }
    }

    // 102 is closer than 107 but does not contain the phrase, so the radius has to grow past it.
    let nearest_mugs = Query {
        q: "\"coffee mug\"".to_owned(),
        advanced_syntax: true,
        match_all_terms: true,
        ..nearest
    };
    let found = run_diff("nearest_phrase", &index, &reference, &nearest_mugs)?;
    assert_eq!(sorted_hit_ids(&found), vec![101, 107]);
    Ok(())
}

/// The radius that a search ends up with decides about pinned documents, too. If only the minimum did,
/// a pinned document between the two would be neither pinned nor left in its place.
#[test]
fn differential_pins_within_the_grown_minimum_radius() -> silt_builder::Result<()> {
    let (index, reference) = build_fixture()?;
    let nearest = |q: &str, limit: usize, pin: &[i64]| Query {
        q: q.to_owned(),
        advanced_syntax: true,
        match_all_terms: true,
        around_lat_lng: Some(pt(35.6812, 139.7671)),
        minimum_around_radius: Some(5_000),
        limit,
        pin: pin.to_vec(),
        ..Query::default()
    };
    // The radius has to reach 104 for a page of four documents. 105 is farther away than that, and 108
    // has no location.
    for (pin, expected) in [
        (&[][..], vec![101, 103, 102, 104]),
        (&[104], vec![104, 101, 103, 102]),
        (&[102, 104, 101], vec![102, 104, 101, 103]),
        (&[105, 108], vec![101, 103, 102, 104]),
        (&[108, 103, 105], vec![103, 101, 102, 104]),
    ] {
        let label = format!("pin {pin:?}");
        let found = run_diff(&label, &index, &reference, &nearest("", 4, pin))?;
        assert_eq!(hit_ids(&found), expected, "{label}");
        assert_eq!(found.total_hits, 4, "{label}");
    }

    // Only 101 and 107 contain the phrase, so the radius grows past documents that do not.
    for (pin, expected) in [
        (&[107][..], vec![107, 101]),
        (&[105], vec![105, 101]),
        (&[108], vec![101, 107]),
    ] {
        let label = format!("phrase, pin {pin:?}");
        let found = run_diff(
            &label,
            &index,
            &reference,
            &nearest("\"coffee mug\"", 2, pin),
        )?;
        assert_eq!(hit_ids(&found), expected, "{label}");
    }

    // The search gives up words until something matches. Only that last attempt sets the radius.
    let retried = Query {
        remove_words_if_no_results: Some(RemoveWordsIfNoResults::LastWords),
        ..nearest("coffee mug violin sapporo", 3, &[107, 104])
    };
    let found = run_diff("retried", &index, &reference, &retried)?;
    assert_eq!(hit_ids(&found).first(), Some(&107));

    // Without a match the radius stays as it is.
    let nothing = run_diff(
        "nothing",
        &index,
        &reference,
        &nearest("xyzzy", 3, &[101, 104]),
    )?;
    assert_eq!(hit_ids(&nothing), vec![101]);
    Ok(())
}

#[test]
fn differential_relevant_sort_relevancy_strictness() -> silt_builder::Result<()> {
    let (index, reference) = build_fixture()?;
    let price_asc = vec![SortSpec::parse("price:asc")?];

    // 1. strictness = 0: keeps all 4 coffee docs sorted by price ascending
    let resp_zero = run_diff(
        "relevant_sort_0",
        &index,
        &reference,
        &Query {
            q: "coffee mug".to_owned(),
            sort: price_asc.clone(),
            relevancy_strictness: Some(0),
            facets: vec!["brand".to_owned()],
            facet_stats: vec!["price".to_owned()],
            ..Query::default()
        },
    )?;
    assert_eq!(resp_zero.applied_relevancy_strictness, Some(0));
    assert_eq!(resp_zero.total_hits, 4);
    assert_eq!(
        resp_zero
            .hits
            .iter()
            .map(|h| h.external_id)
            .collect::<Vec<_>>(),
        vec![107, 108, 101, 102]
    );

    // 2. strictness = 80: filters out weak description-only hits
    let resp_high = run_diff(
        "relevant_sort_80",
        &index,
        &reference,
        &Query {
            q: "coffee mug".to_owned(),
            sort: price_asc.clone(),
            relevancy_strictness: Some(80),
            facets: vec!["brand".to_owned()],
            facet_stats: vec!["price".to_owned()],
            get_ranking_info: true,
            ..Query::default()
        },
    )?;
    assert_eq!(resp_high.applied_relevancy_strictness, Some(80));
    assert!(resp_high.total_hits < resp_zero.total_hits && resp_high.total_hits >= 1);

    // 3. strictness = 100 & strictness + distinct
    let resp_max = run_diff(
        "relevant_sort_100",
        &index,
        &reference,
        &Query {
            q: "coffee mug".to_owned(),
            sort: price_asc.clone(),
            relevancy_strictness: Some(100),
            facets: vec!["brand".to_owned()],
            facet_stats: vec!["price".to_owned()],
            ..Query::default()
        },
    )?;
    assert_eq!(resp_max.applied_relevancy_strictness, Some(100));
    assert!(resp_max.total_hits >= 1 && resp_max.total_hits <= resp_high.total_hits);

    let r_distinct = run_diff(
        "relevant_sort_distinct",
        &index,
        &reference,
        &Query {
            q: "coffee mug".to_owned(),
            sort: price_asc.clone(),
            relevancy_strictness: Some(50),
            distinct: Some(DistinctConfig::count(1)),
            facets: vec!["brand".to_owned()],
            facet_stats: vec!["price".to_owned()],
            ..Query::default()
        },
    )?;
    assert_eq!(r_distinct.applied_relevancy_strictness, Some(50));

    // 4. Browse-all with virtual replica sort -> appliedRelevancyStrictness = Some(0)
    let r_browse = run_diff(
        "relevant_sort_browse",
        &index,
        &reference,
        &Query {
            q: String::new(),
            sort: price_asc,
            relevancy_strictness: Some(80),
            ..Query::default()
        },
    )?;
    assert_eq!(r_browse.applied_relevancy_strictness, Some(0));
    assert_eq!(r_browse.total_hits, 8);

    // 5. Standard relevance sort (no virtual replica) -> appliedRelevancyStrictness = None
    let r_no_sort = run_diff(
        "relevant_sort_no_replica",
        &index,
        &reference,
        &Query {
            q: "coffee mug".to_owned(),
            relevancy_strictness: Some(80),
            ..Query::default()
        },
    )?;
    assert_eq!(r_no_sort.applied_relevancy_strictness, None);
    assert_eq!(r_no_sort.total_hits, 4);
    Ok(())
}

#[test]
fn differential_language_remove_stop_words() -> silt_builder::Result<()> {
    let (index, reference) = build_fixture()?;
    let exact_and = |q: &str| Query {
        q: q.to_owned(),
        match_all_terms: true,
        typo_tolerance: TypoToleranceMode::False,
        query_type: QueryType::PrefixNone,
        ..Query::default()
    };

    // 1. EN removeStopWords: `"the coffee mug for"` (no doc has "the")
    let q_en = exact_and("the coffee mug for");
    assert_eq!(
        run_diff("lang_stop_en_off", &index, &reference, &q_en)?.total_hits,
        0
    );
    assert_eq!(
        run_diff(
            "lang_stop_en_on",
            &index,
            &reference,
            &Query {
                remove_stop_words: LanguageOption::EnabledAll,
                ..q_en
            },
        )?
        .total_hits,
        4
    );

    // 2. JA removeStopWords + locale scoping (`["en"]` vs `queryLanguages: ["ja"]`)
    let q_ja = exact_and("陶器 の カップ を");
    assert_eq!(
        run_diff("lang_stop_ja_off", &index, &reference, &q_ja)?.total_hits,
        0
    );
    assert_eq!(
        run_diff(
            "lang_stop_ja_scoped_en",
            &index,
            &reference,
            &Query {
                remove_stop_words: LanguageOption::Languages(vec!["en".to_owned()]),
                ..q_ja.clone()
            },
        )?
        .total_hits,
        0
    );
    let r_ja_on = run_diff(
        "lang_stop_ja_on",
        &index,
        &reference,
        &Query {
            remove_stop_words: LanguageOption::EnabledAll,
            query_languages: vec!["ja".to_owned()],
            ..q_ja
        },
    )?;
    assert_eq!(hit_ids(&r_ja_on), vec![105]);

    // 3. Pure stop-word safety & quoted stop-word preservation
    assert_eq!(
        run_diff(
            "lang_pure_stop_safety",
            &index,
            &reference,
            &Query {
                remove_stop_words: LanguageOption::EnabledAll,
                ..exact_and("the")
            },
        )?
        .total_hits,
        0
    );
    let r_quoted = run_diff(
        "lang_quoted_stop_preserved",
        &index,
        &reference,
        &Query {
            advanced_syntax: true,
            remove_stop_words: LanguageOption::EnabledAll,
            ..exact_and("\"for travel\" coffee")
        },
    )?;
    assert_eq!(hit_ids(&r_quoted), vec![101]);
    Ok(())
}

#[test]
fn differential_language_ignore_plurals_en_and_ja() -> silt_builder::Result<()> {
    let (index, reference) = build_fixture()?;

    for (label, q_str, expected_ids) in [
        ("plurals_mugs", "mugs", vec![101, 102, 107, 108]),
        ("plurals_box", "box", vec![103]),
        ("plurals_knife", "knife", vec![102]),
        ("plurals_child", "child", vec![104]),
    ] {
        let r = run_diff(
            label,
            &index,
            &reference,
            &Query {
                q: q_str.to_owned(),
                ignore_plurals: LanguageOption::Languages(vec!["en".to_owned()]),
                typo_tolerance: TypoToleranceMode::False,
                query_type: QueryType::PrefixNone,
                get_ranking_info: true,
                ..Query::default()
            },
        )?;
        let mut got_ids: Vec<i64> = r.hits.iter().map(|h| h.external_id).collect();
        got_ids.sort_unstable();
        assert_eq!(got_ids, expected_ids, "{label}: ids mismatch");
    }

    for (label, q_str, expected_ids) in [
        ("ja_ortho_server", "サーバ", vec![105]),
        ("ja_ortho_violin", "ヴァイオリン", vec![106]),
        ("ja_ortho_hitobito", "人人", vec![106]),
        ("ja_plural_shokunin", "職人", vec![105, 106]),
    ] {
        let r = run_diff(
            label,
            &index,
            &reference,
            &Query {
                q: q_str.to_owned(),
                ignore_plurals: LanguageOption::EnabledAll,
                query_languages: vec!["ja".to_owned()],
                typo_tolerance: TypoToleranceMode::False,
                query_type: QueryType::PrefixNone,
                ..Query::default()
            },
        )?;
        let mut got_ids: Vec<i64> = r.hits.iter().map(|h| h.external_id).collect();
        got_ids.sort_unstable();
        assert_eq!(got_ids, expected_ids, "{label}: ids mismatch");
    }
    Ok(())
}

fn build_legacy_v1_index(schema_toml: &str, has_stored: bool) -> silt_builder::Result<Index> {
    let config = SchemaConfig::from_toml_str(schema_toml)?;
    let build_schema = BuildSchema::from_config(&config)?;
    let docs: Vec<BuildDocument> = SAMPLE_ITEMS
        .iter()
        .map(|item| {
            let mut stored_fields = BTreeMap::new();
            if has_stored {
                stored_fields.insert("title".to_owned(), json!(item.title));
                stored_fields.insert("description".to_owned(), json!(item.description));
            }
            BuildDocument {
                external_id: item.id,
                text_fields: vec![item.title.to_owned(), item.description.to_owned()],
                facet_values: vec![FacetInput::Str(item.category.to_owned())],
                fast_values: vec![FastFieldValue::I64(i64::from(item.price))],
                geo: None,
                stored_fields,
            }
        })
        .collect();
    let (bytes, _stats) = build_to_bytes(&build_schema, &docs)?;
    let index = Index::from_bytes(bytes)?;
    index.verify_payload()?;
    Ok(index)
}

#[test]
fn backward_compat_legacy_v1_index_without_geo_or_positions() -> silt_builder::Result<()> {
    for (variant, schema_toml, has_stored) in [
        ("v1_with_stored", LEGACY_V1_STORED_SCHEMA_TOML, true),
        ("v1_without_stored", LEGACY_V1_NO_STORED_SCHEMA_TOML, false),
    ] {
        let index = build_legacy_v1_index(schema_toml, has_stored)?;
        assert!(!index.has_geo(), "{variant}: must not report geo columns");
        assert!(
            !index.has_positions(),
            "{variant}: must not report Positions section"
        );
        assert!(
            !index.has_kana_infix(),
            "{variant}: must not report KanaInfix section"
        );
        assert!(
            !index.has_ascii_infix(),
            "{variant}: must not report ASCII suffixes"
        );
        assert!(
            !index.has_kanji_infix(),
            "{variant}: must not report kanji suffixes"
        );
        let mut scratch = SearchScratch::default();

        // Exclusions work identically
        let r_excl = index.search_with_scratch(
            &Query {
                q: "coffee -grinder".to_owned(),
                advanced_syntax: true,
                match_all_terms: true,
                ..Query::default()
            },
            &mut scratch,
        )?;
        let mut excl_ids: Vec<i64> = r_excl.hits.iter().map(|h| h.external_id).collect();
        excl_ids.sort_unstable();
        assert_eq!(excl_ids, vec![101, 107, 108], "{variant}: -grinder");

        // Exact phrase fallback: StoredDocs verifies adjacency; no-StoredDocs uses co-occurrence
        let r_phrase = index.search_with_scratch(
            &Query {
                q: "\"coffee mug\"".to_owned(),
                advanced_syntax: true,
                match_all_terms: true,
                ..Query::default()
            },
            &mut scratch,
        )?;
        let mut phrase_ids: Vec<i64> = r_phrase.hits.iter().map(|h| h.external_id).collect();
        phrase_ids.sort_unstable();
        let expected_phrase = if has_stored {
            vec![101, 107, 108]
        } else {
            vec![101, 102, 107, 108]
        };
        assert_eq!(phrase_ids, expected_phrase, "{variant}: phrase fallback");

        // Geo queries against v1 index without geo columns degrade cleanly without errors
        let tokyo = GeoPoint {
            lat: 35.6812,
            lng: 139.7671,
        };
        let r_geo_all = index.search_with_scratch(
            &Query {
                around_lat_lng: Some(tokyo),
                around_radius: Some(AroundRadius::All),
                get_ranking_info: true,
                ..Query::default()
            },
            &mut scratch,
        )?;
        assert_eq!(r_geo_all.total_hits, 8, "{variant}: aroundRadius=all");
        assert!(r_geo_all.hits.iter().all(|h| {
            h.ranking_info
                .as_ref()
                .and_then(|r| r.geo_distance)
                .is_none()
        }));

        let r_geo_strict = index.search_with_scratch(
            &Query {
                around_lat_lng: Some(tokyo),
                around_radius: Some(AroundRadius::Meters(10_000)),
                ..Query::default()
            },
            &mut scratch,
        )?;
        assert_eq!(r_geo_strict.total_hits, 0, "{variant}: strict radius");

        // relevantSort + removeStopWords + ignorePlurals work seamlessly on legacy v1 indexes
        let r_rel = index.search_with_scratch(
            &Query {
                q: "the coffee mugs".to_owned(),
                match_all_terms: true,
                remove_stop_words: LanguageOption::EnabledAll,
                ignore_plurals: LanguageOption::EnabledAll,
                typo_tolerance: TypoToleranceMode::False,
                query_type: QueryType::PrefixNone,
                sort: vec![SortSpec::parse("price:asc")?],
                relevancy_strictness: Some(75),
                ..Query::default()
            },
            &mut scratch,
        )?;
        assert_eq!(r_rel.applied_relevancy_strictness, Some(75));
        assert!(r_rel.total_hits >= 1);
    }
    Ok(())
}
