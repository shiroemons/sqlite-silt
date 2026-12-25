#![forbid(unsafe_code)]
//! Differential verification of the kana infix dictionary (`SectionKind::KanaInfix = 9`).
//!
//! - Verifies 100% agreement between `Index` and the brute-force `ReferenceEngine` on hits, scores,
//!   facets, and `explain` for kana compounds across every matching control.
//! - Verifies that enabling the dictionary leaves results of queries without infix matches, term
//!   statistics, and indexes built without it unchanged.
//! - Verifies highlighting of the matched part and safe rejection of corrupted sections.

use std::collections::{BTreeMap, BTreeSet};

use serde_json::json;
use silt_builder::{BuildDocument, BuildSchema, Result, SchemaConfig, build_to_bytes};
use silt_engine::{
    CatalogPreset, FilterPredicate, Index, MatchKind, Query, QueryType, ReferenceDocument,
    ReferenceEngine, ReferenceSchema, RemoveWordsIfNoResults, SearchHit, SearchResponse,
    SectionKind, SiltError, SortSpec, SyntheticCatalogIter, SyntheticItem, TypoToleranceMode,
};

const HEADS: [&str; 6] = [
    "ワイヤレス",
    "マグ",
    "コーヒー",
    "ステンレス",
    "ミニ",
    "カップ",
];
const BODIES: [&str; 5] = ["カップ", "ヘッドホン", "イヤホン", "ケトル", "フライパン"];
const TAILS: [&str; 4] = ["", "ホルダー", "セット", "カバー"];

fn pick(words: &[&'static str], idx: usize) -> &'static str {
    words.iter().copied().cycle().nth(idx).unwrap_or_default()
}

/// Synthetic 10K catalog whose every third title carries an unseparated kana compound.
fn compound_catalog() -> Vec<SyntheticItem> {
    SyntheticCatalogIter::with_default_seed(CatalogPreset::Custom(10_000))
        .enumerate()
        .map(|(idx, mut item)| {
            if idx.is_multiple_of(3) {
                let compound = [
                    pick(&HEADS, idx / 3),
                    pick(&BODIES, idx / 7),
                    pick(&TAILS, idx / 31),
                ]
                .concat();
                item.title = format!("{} {compound}", item.title);
            }
            item
        })
        .collect()
}

fn build_index(items: &[SyntheticItem], kana_infix: bool) -> Result<Index> {
    let schema = BuildSchema {
        kana_infix,
        ..BuildSchema::default_ec_catalog()
    };
    let docs: Vec<BuildDocument> = items.iter().map(BuildDocument::from_synthetic).collect();
    let (bytes, _) = build_to_bytes(&schema, &docs)?;
    let index = Index::from_bytes(bytes)?;
    index.verify_payload()?;
    Ok(index)
}

fn query(q: &str) -> Query {
    Query {
        q: q.to_owned(),
        facets: vec!["category_id".to_owned(), "brand_id".to_owned()],
        limit: 50,
        explain: true,
        ..Query::default()
    }
}

fn matched_terms(hit: &SearchHit) -> Vec<(&str, MatchKind)> {
    hit.explain
        .iter()
        .flat_map(|e| &e.terms)
        .map(|t| (t.matched_term.as_str(), t.match_kind))
        .collect()
}

fn assert_agreement(label: &str, actual: &SearchResponse, expected: &SearchResponse) {
    assert_eq!(actual.total_hits, expected.total_hits, "{label}: total");
    assert_eq!(actual.facets, expected.facets, "{label}: facets");
    assert_eq!(actual.hits.len(), expected.hits.len(), "{label}: hits.len");
    for (rank, (got, want)) in actual.hits.iter().zip(&expected.hits).enumerate() {
        assert_eq!(got.external_id, want.external_id, "{label}: id at {rank}");
        assert!(
            (got.score - want.score).abs() <= 1e-5,
            "{label}: score at {rank} (got={}, want={})",
            got.score,
            want.score
        );
        assert!(
            got.explain.is_some() && want.explain.is_some(),
            "{label}: explain"
        );
        assert_eq!(
            matched_terms(got),
            matched_terms(want),
            "{label}: matched terms at {rank}"
        );
    }
}

/// Without `explain`, matched terms are not recovered and skipped blocks are never decoded. Neither
/// may change what is found or how it is ranked.
fn assert_same_without_explain(
    label: &str,
    index: &Index,
    q: &Query,
    explained: &SearchResponse,
) -> Result<()> {
    let plain = index.search(&Query {
        explain: false,
        ..q.clone()
    })?;
    let ranking = |response: &SearchResponse| -> Vec<(i64, u64)> {
        let hits = response.hits.iter();
        hits.map(|hit| (hit.external_id, hit.score.to_bits()))
            .collect()
    };
    assert_eq!(plain.total_hits, explained.total_hits, "{label}: total");
    assert_eq!(plain.facets, explained.facets, "{label}: facets");
    assert_eq!(ranking(&plain), ranking(explained), "{label}: ranking");
    Ok(())
}

fn matching_control_cases() -> Result<Vec<(&'static str, Query)>> {
    let mut filter = BTreeMap::new();
    filter.insert("category_id".to_owned(), FilterPredicate::In(vec![10, 50]));
    Ok(vec![
        ("trailing", query("カップ")),
        ("hiragana_input", query("かっぷ")),
        ("non_trailing_word_ending", query("カップ 陶器")),
        ("two_infix_tokens", query("カップ ホルダー")),
        ("inner_part", query("ヘッドホンカ")),
        ("across_components", query("レスヘッド")),
        ("typo_inside_compound", query("フライバン")),
        ("two_typos_inside_compound", query("フラアパンカバア")),
        ("infix_and_prefix_same_token", query("カップカップ")),
        ("two_chars_never_infix", query("ホン")),
        ("kanji_unaffected", query("陶器")),
        (
            "filtered",
            Query {
                filter,
                ..query("ケトル")
            },
        ),
        (
            "all_terms_required",
            Query {
                match_all_terms: true,
                ..query("カップ 陶器")
            },
        ),
        (
            "prefix_all",
            Query {
                query_type: QueryType::PrefixAll,
                ..query("ヘッドホン カップ")
            },
        ),
        (
            "prefix_none",
            Query {
                query_type: QueryType::PrefixNone,
                ..query("ヘッドホン")
            },
        ),
        (
            "typo_disabled",
            Query {
                typo_tolerance: TypoToleranceMode::False,
                ..query("フライバン")
            },
        ),
        (
            "typo_min",
            Query {
                typo_tolerance: TypoToleranceMode::Min,
                ..query("フライバン")
            },
        ),
        (
            "typo_strict",
            Query {
                typo_tolerance: TypoToleranceMode::Strict,
                ..query("フライバン カップ")
            },
        ),
        (
            "typo_disabled_on_title",
            Query {
                disable_typo_tolerance_on_attributes: vec!["title".to_owned()],
                ..query("フライバン")
            },
        ),
        (
            "short_word_typo_override",
            Query {
                min_word_size_for_1_typo: Some(3),
                ..query("カッブ")
            },
        ),
        (
            "restricted_to_description",
            Query {
                restrict_searchable_attributes: Some(vec!["description".to_owned()]),
                ..query("カップ")
            },
        ),
        (
            "quoted_token_stays_exact",
            Query {
                advanced_syntax: true,
                ..query("\"カップ\"")
            },
        ),
        (
            "relevancy_strictness",
            Query {
                sort: vec![SortSpec::parse("price_yen:asc")?],
                relevancy_strictness: Some(60),
                ..query("カップ")
            },
        ),
    ])
}

/// Kana words that are not the last one of the query.
fn earlier_word_cases() -> Vec<(&'static str, Query)> {
    vec![
        (
            "start_and_middle_before_the_last_word",
            Query {
                match_all_terms: true,
                ..query("ステンレス ケトル 陶器")
            },
        ),
        (
            "last_words_left_out",
            Query {
                remove_words_if_no_results: Some(RemoveWordsIfNoResults::LastWords),
                ..query("ケトル 陶器 zzzz")
            },
        ),
        (
            "typo_before_the_last_word",
            Query {
                match_all_terms: true,
                ..query("フライバン 陶器")
            },
        ),
        (
            "prefix_none_before_the_last_word",
            Query {
                query_type: QueryType::PrefixNone,
                ..query("カップ 陶器")
            },
        ),
    ]
}

/// Runs the selected cases; they are split across tests so the brute-force scans run in parallel.
fn assert_cases_match_reference(selected: impl Fn(usize) -> bool) -> Result<()> {
    let items = compound_catalog();
    let index = build_index(&items, true)?;
    let schema = ReferenceSchema {
        kana_infix: true,
        ..ReferenceSchema::default_ec_catalog()
    };
    let reference =
        ReferenceEngine::new(schema, items.iter().map(ReferenceDocument::from_synthetic));
    let cases = matching_control_cases()?
        .into_iter()
        .chain(earlier_word_cases());
    for (idx, (label, q)) in cases.enumerate() {
        if selected(idx) {
            let actual = index.search(&q)?;
            assert_agreement(label, &actual, &reference.search(&q)?);
            assert_same_without_explain(label, &index, &q, &actual)?;
        }
    }
    Ok(())
}

#[test]
fn kana_infix_matches_reference_engine_on_10k_even_cases() {
    assert_cases_match_reference(|idx| idx.is_multiple_of(2)).unwrap();
}

#[test]
fn kana_infix_matches_reference_engine_on_10k_odd_cases() {
    assert_cases_match_reference(|idx| !idx.is_multiple_of(2)).unwrap();
}

#[test]
fn compounds_are_found_only_with_the_dictionary() {
    let items = compound_catalog();
    let with_infix = build_index(&items, true).unwrap();
    let without_infix = build_index(&items, false).unwrap();
    for (q, kind) in [
        ("フライパン", MatchKind::Infix),
        ("フライバン", MatchKind::Typo1),
    ] {
        assert_eq!(without_infix.search(&query(q)).unwrap().total_hits, 0);
        let found = with_infix.search(&query(q)).unwrap();
        assert!(found.total_hits > 0, "{q}");
        let top = found.hits[0].explain.as_ref().unwrap();
        assert_eq!(top.terms[0].match_kind, kind, "{q}");
    }
}

/// Indexing suffixes as ordinary terms would lengthen documents and shift BM25F scores; the
/// separate dictionary must leave every query without infix matches byte-for-byte identical.
#[test]
fn ranking_of_unrelated_queries_is_unchanged() {
    let items = compound_catalog();
    let with_infix = build_index(&items, true).unwrap();
    let without_infix = build_index(&items, false).unwrap();
    assert!(with_infix.has_kana_infix());
    assert!(!without_infix.has_kana_infix());
    assert_eq!(with_infix.term_count(), without_infix.term_count());
    for q in ["wh-1000xm5", "陶器", "財布", "mabcook", "日本製 陶器", ""] {
        assert_eq!(
            with_infix.search(&query(q)).unwrap(),
            without_infix.search(&query(q)).unwrap(),
            "{q}"
        );
    }
}

/// The dictionary is on by default, so data that cannot use it must not pay for it: the file stays
/// identical to one built without the option and, with ASCII and kanji matching off as well, opens in
/// readers that reject the section.
#[test]
fn vocabulary_without_kana_compounds_omits_the_section() {
    let build = |kana_infix: bool, title: &str| {
        let mut item = compound_catalog().into_iter().next().unwrap();
        title.clone_into(&mut item.title);
        item.brand_name = "HARIO".to_owned();
        item.description = "V60 coffee dripper".to_owned();
        let schema = BuildSchema {
            kana_infix,
            ascii_infix: false,
            kanji_infix: false,
            ..BuildSchema::default_ec_catalog()
        };
        build_to_bytes(&schema, &[BuildDocument::from_synthetic(&item)])
            .unwrap()
            .0
    };
    // `カップ` itself is a kana term but has no proper suffix of three or more characters.
    for title in ["Wireless headphones", "陶器 カップ"] {
        let enabled = build(true, title);
        assert_eq!(enabled, build(false, title), "{title}");
        assert!(!Index::from_bytes(enabled).unwrap().has_kana_infix());
    }
    let compound = Index::from_bytes(build(true, "陶器 マグカップ")).unwrap();
    assert!(compound.has_kana_infix());
}

/// A user cannot tell that `カップ` is only a part of `マグカップホルダー`, so it has to be found
/// wherever the word stands in the query.
#[test]
fn word_order_does_not_change_what_is_found() {
    let items = compound_catalog();
    let with_infix = build_index(&items, true).unwrap();
    let without_infix = build_index(&items, false).unwrap();
    let find = |index: &Index, q: &str, query_type: QueryType| -> BTreeSet<i64> {
        let response = index
            .search(&Query {
                match_all_terms: true,
                query_type,
                limit: items.len(),
                candidate_limit: items.len(),
                explain: false,
                ..query(q)
            })
            .unwrap();
        response.hits.iter().map(|hit| hit.external_id).collect()
    };
    let has_part = |item: &SyntheticItem, part: &str| {
        [&item.title, &item.brand_name, &item.description]
            .iter()
            .any(|text| text.contains(part))
    };

    // Parts at the start, in the middle, and at the end of the compounds.
    for (part, material) in [
        ("ワイヤレス", "陶器"),
        ("ケトル", "陶器"),
        ("ホルダー", "財布"),
    ] {
        let expected: BTreeSet<i64> = (items.iter())
            .filter(|item| has_part(item, part) && has_part(item, material))
            .map(|item| item.external_id)
            .collect();
        assert!(!expected.is_empty(), "{part} {material}");

        let part_first = format!("{part} {material}");
        let part_last = format!("{material} {part}");
        for q in [&part_first, &part_last] {
            let found = find(&with_infix, q, QueryType::PrefixLast);
            assert!(found.is_superset(&expected), "{q}");
        }
        assert_eq!(
            find(&with_infix, &part_first, QueryType::PrefixLast),
            find(&with_infix, &part_last, QueryType::PrefixLast),
            "{part_first}"
        );
    }

    // Both ways to turn this off keep the start and the middle of compounds out.
    let all = find(&with_infix, "ケトル 陶器", QueryType::PrefixLast);
    for (index, query_type) in [
        (&with_infix, QueryType::PrefixNone),
        (&without_infix, QueryType::PrefixLast),
    ] {
        let found = find(index, "ケトル 陶器", query_type);
        assert!(found.len() < all.len() && found.is_subset(&all));
    }
}

const STORED_SCHEMA_TOML: &str = r#"
[source]
id_column = "id"

[tokenizer]
preset = "ja_en_default"

[[fields.text]]
name = "title"
weight = 3.0
store = true
"#;

#[test]
fn highlights_only_the_matched_part_of_the_compound() {
    let config = SchemaConfig::from_toml_str(STORED_SCHEMA_TOML).unwrap();
    let schema = BuildSchema::from_config(&config).unwrap();
    let titles = [
        "陶器 マグカップ 300ml",
        "耐熱 まぐかっぷ",
        "ﾏｸﾞｶｯﾌﾟ ホルダー",
        "カップ",
        "ワイヤレスヘッドホン",
        "マグカップホルダー 陶器",
        "カップカップ",
    ];
    let docs: Vec<BuildDocument> = (1_i64..)
        .zip(titles)
        .map(|(external_id, title)| BuildDocument {
            external_id,
            text_fields: vec![title.to_owned()],
            facet_values: Vec::new(),
            fast_values: Vec::new(),
            stored_fields: BTreeMap::from([("title".to_owned(), json!(title))]),
            geo: None,
        })
        .collect();
    let (bytes, _) = build_to_bytes(&schema, &docs).unwrap();
    let index = Index::from_bytes(bytes).unwrap();

    let search = |q: &str, explain: bool| -> BTreeMap<i64, String> {
        let response = index
            .search(&Query {
                q: q.to_owned(),
                highlight: true,
                explain,
                limit: 10,
                ..Query::default()
            })
            .unwrap();
        response
            .hits
            .into_iter()
            .map(|hit| (hit.external_id, hit.highlights.unwrap()["title"].clone()))
            .collect()
    };

    // Matched terms are recovered only for `explain`; highlighting must not depend on them.
    let highlighted = |q: &str| {
        let plain = search(q, false);
        assert_eq!(plain, search(q, true), "{q}");
        plain
    };

    let cups = highlighted("カップ");
    assert_eq!(cups[&1], "陶器 マグ<em>カップ</em> 300ml");
    assert_eq!(cups[&2], "耐熱 まぐ<em>かっぷ</em>");
    assert_eq!(cups[&3], "ﾏｸﾞ<em>ｶｯﾌﾟ</em> ホルダー");
    assert_eq!(cups[&4], "<em>カップ</em>");
    assert_eq!(cups[&6], "マグ<em>カップ</em>ホルダー 陶器");
    // A prefix match is not an infix match as well.
    assert_eq!(cups[&7], "<em>カップ</em>カップ");
    assert_eq!(cups.len(), 6);

    // Tokens before the last one match the same parts.
    let with_material = highlighted("カップ 陶器");
    assert_eq!(
        with_material[&6],
        "マグ<em>カップ</em>ホルダー <em>陶器</em>"
    );
    assert_eq!(with_material[&7], "<em>カップ</em>カップ");

    assert_eq!(
        highlighted("ヘッドポン")[&5],
        "ワイヤレス<em>ヘッドホン</em>"
    );
}

#[test]
fn corrupted_dictionary_is_rejected_on_use_without_affecting_other_queries() {
    let schema = BuildSchema {
        kana_infix: true,
        ..BuildSchema::default_ec_catalog()
    };
    let docs: Vec<BuildDocument> = compound_catalog()
        .iter()
        .take(200)
        .map(BuildDocument::from_synthetic)
        .collect();
    let (bytes, _) = build_to_bytes(&schema, &docs).unwrap();
    let section = Index::from_bytes(bytes.clone())
        .unwrap()
        .info()
        .sections
        .into_iter()
        .find(|s| s.kind == SectionKind::KanaInfix)
        .unwrap();
    let start = usize::try_from(section.offset.as_u64()).unwrap();
    let len = usize::try_from(section.len).unwrap();

    let mut opened = 0;
    for offset in (0..len).step_by(97) {
        let mut bad = bytes.clone();
        bad[start + offset] ^= 0xFF;
        let Ok(index) = Index::from_bytes(bad) else {
            continue;
        };
        opened += 1;
        assert!(index.verify_payload().is_err());
        assert!(matches!(
            index.search(&query("ヘッドホン")),
            Err(SiltError::ChecksumMismatch { .. })
        ));
        assert!(index.search(&query("陶器")).is_ok());
    }
    assert!(opened > 0, "term list corruption must not block opening");
}
