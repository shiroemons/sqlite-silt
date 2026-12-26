#![forbid(unsafe_code)]
//! Differential verification of matching inside kanji compounds (`美術館` -> `国立美術館`).
//!
//! - Verifies 100% agreement between `Index` and the brute-force `ReferenceEngine` on hits, scores,
//!   facets, and `explain` across every matching control.
//! - Verifies that any number of kanji finds exactly the documents whose text contains them, at any
//!   place of the query.
//! - Verifies that indexes that cannot use kanji suffixes stay identical to those of older versions.
//! - Verifies highlighting of the matched part.

use std::collections::{BTreeMap, BTreeSet};

use serde_json::json;
use silt_builder::{BuildDocument, BuildSchema, Result, SchemaConfig, build_to_bytes};
use silt_engine::text::tokenize_query;
use silt_engine::{
    CatalogPreset, FilterPredicate, Index, MatchKind, Query, QueryType, ReferenceDocument,
    ReferenceEngine, ReferenceSchema, RemoveWordsIfNoResults, SearchHit, SearchResponse, SortSpec,
    SyntheticCatalogIter, SyntheticItem, TypoToleranceMode,
};

const PLACES: [&str; 13] = [
    "",
    "東京",
    "京都",
    "大阪",
    "奈良",
    "横浜",
    "神戸",
    "札幌",
    "仙台",
    "広島",
    "福岡",
    "金沢",
    "名古屋",
];
const HEADS: [&str; 6] = ["国立", "市立", "新", "私立", "佐々木", "美術館"];
const BODIES: [&str; 5] = ["美術館", "博物館", "水族館", "長財布", "美術"];
const TAILS: [&str; 5] = ["", "前駅", "別館", "展示品目録", "カフェ"];

fn pick(words: &[&'static str], idx: usize) -> &'static str {
    words.iter().copied().cycle().nth(idx).unwrap_or_default()
}

/// Synthetic catalog whose every third title carries a kanji compound. The place names in front spread
/// `美術館` over more terms than one dictionary key may cover. The reference scores every matched term
/// per document, so the catalog is kept small.
fn compound_catalog() -> Vec<SyntheticItem> {
    SyntheticCatalogIter::with_default_seed(CatalogPreset::Custom(3_000))
        .enumerate()
        .map(|(idx, mut item)| {
            if idx.is_multiple_of(3) {
                let compound = [
                    pick(&PLACES, idx / 5),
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

fn build_index(items: &[SyntheticItem], kanji_infix: bool) -> Result<Index> {
    let schema = BuildSchema {
        kanji_infix,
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
        assert_eq!(
            matched_terms(got),
            matched_terms(want),
            "{label}: matched terms at {rank}"
        );
    }
}

/// Without `explain`, matched terms are not recovered, which may not change the ranking.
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
    let quoted = |q: &str| Query {
        advanced_syntax: true,
        ..query(q)
    };
    Ok(vec![
        ("trailing", query("美術館")),
        ("inside_before_the_last_token", query("美術館 陶器")),
        ("start_before_the_last_token", query("国立美 陶器")),
        ("two_infix_tokens", query("水族館 博物館")),
        ("kanji_and_kana_tokens", query("カップ 美術館")),
        ("ends_inside_a_bucket", query("術館展示品")),
        ("across_components", query("立水族")),
        ("repeated_in_one_compound", query("美術館美術館")),
        ("starts_with_the_iteration_mark", query("々木美術")),
        ("two_kanji_use_2_grams", query("術館")),
        ("typo_is_not_looked_up_inside", query("美術舘別館")),
        ("whole_compounds_keep_their_typos", query("東京国立美術舘")),
        ("no_match_at_all", query("植物園入口")),
        (
            "filtered",
            Query {
                filter,
                ..query("博物館")
            },
        ),
        (
            "all_terms_required",
            Query {
                match_all_terms: true,
                ..query("美術館 陶器")
            },
        ),
        (
            "last_words_removed",
            Query {
                match_all_terms: true,
                remove_words_if_no_results: Some(RemoveWordsIfNoResults::LastWords),
                ..query("美術館 展示品 zzzzzz")
            },
        ),
        (
            "prefix_all",
            Query {
                query_type: QueryType::PrefixAll,
                ..query("博物館 美術館")
            },
        ),
        (
            "prefix_none",
            Query {
                query_type: QueryType::PrefixNone,
                ..query("国立美")
            },
        ),
        (
            "typo_disabled",
            Query {
                typo_tolerance: TypoToleranceMode::False,
                ..query("長財布")
            },
        ),
        (
            "typo_min",
            Query {
                typo_tolerance: TypoToleranceMode::Min,
                ..query("市立博物館")
            },
        ),
        (
            "typo_strict",
            Query {
                typo_tolerance: TypoToleranceMode::Strict,
                ..query("市立博物館 美術館")
            },
        ),
        (
            "restricted_to_description",
            Query {
                restrict_searchable_attributes: Some(vec!["description".to_owned()]),
                ..query("長財布")
            },
        ),
        ("quoted_token_stays_exact", quoted("\"美術館\"")),
        ("exclusion_stays_exact", quoted("博物館 -美術館")),
        (
            "relevancy_strictness",
            Query {
                sort: vec![SortSpec::parse("price_yen:asc")?],
                relevancy_strictness: Some(60),
                ..query("美術館")
            },
        ),
    ])
}

/// A single kanji is looked up at the start of terms and at the end of those of two kanji.
fn one_kanji_cases() -> Vec<(&'static str, Query)> {
    vec![
        ("one_kanji", query("館")),
        ("one_kanji_before_the_last_token", query("財 陶器")),
        ("iteration_mark", query("々 館")),
        (
            "one_kanji_without_prefixes",
            Query {
                query_type: QueryType::PrefixNone,
                ..query("布")
            },
        ),
        (
            "one_kanji_with_all_terms",
            Query {
                match_all_terms: true,
                ..query("館 前")
            },
        ),
        (
            "quoted_kanji_stays_exact",
            Query {
                advanced_syntax: true,
                ..query("\"館\"")
            },
        ),
    ]
}

/// Runs the selected cases; they are split across tests so the brute-force scans run in parallel.
fn assert_cases_match_reference(selected: impl Fn(usize) -> bool) -> Result<()> {
    let items = compound_catalog();
    let index = build_index(&items, true)?;
    let reference = ReferenceEngine::new(
        ReferenceSchema::default_ec_catalog(),
        items.iter().map(ReferenceDocument::from_synthetic),
    );
    let cases = matching_control_cases()?
        .into_iter()
        .chain(one_kanji_cases());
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
fn kanji_infix_matches_reference_engine_first_quarter() {
    assert_cases_match_reference(|idx| idx % 4 == 0).unwrap();
}

#[test]
fn kanji_infix_matches_reference_engine_second_quarter() {
    assert_cases_match_reference(|idx| idx % 4 == 1).unwrap();
}

#[test]
fn kanji_infix_matches_reference_engine_third_quarter() {
    assert_cases_match_reference(|idx| idx % 4 == 2).unwrap();
}

#[test]
fn kanji_infix_matches_reference_engine_fourth_quarter() {
    assert_cases_match_reference(|idx| idx % 4 == 3).unwrap();
}

/// Compares with a plain substring search, which does not share any code with the dictionary.
#[test]
fn kanji_queries_find_every_document_that_contains_them() {
    let items = compound_catalog();
    let index = build_index(&items, true).unwrap();
    let runs_of = |item: &SyntheticItem| -> Vec<String> {
        let texts = [&item.title, &item.brand_name, &item.description];
        texts.into_iter().flat_map(|t| tokenize_query(t)).collect()
    };
    let documents: Vec<(i64, Vec<String>)> = items
        .iter()
        .map(|item| (item.external_id, runs_of(item)))
        .collect();

    let mut fragments = BTreeSet::new();
    for run in documents.iter().flat_map(|(_, runs)| runs) {
        let chars: Vec<char> = run.chars().collect();
        if !chars.iter().all(|&ch| ch == '々' || ch >= '\u{3400}') {
            continue;
        }
        for len in 1..=chars.len() {
            let windows = chars
                .windows(len)
                .filter(|part| len == 1 || part[0] != '々');
            fragments.extend(windows.map(|part| part.iter().collect::<String>()));
        }
    }
    assert!(fragments.len() > 2_000, "{}", fragments.len());

    for (idx, fragment) in fragments.iter().enumerate() {
        // The whole set takes long in debug builds. Neighbours are alike, so every 5th is enough.
        if !idx.is_multiple_of(5) {
            continue;
        }
        let expected: BTreeSet<i64> = documents
            .iter()
            .filter(|(_, runs)| runs.iter().any(|run| run.contains(fragment.as_str())))
            .map(|(id, _)| *id)
            .collect();
        // The other word is optional and does not occur, so it only keeps the fragment from being last.
        for q in [fragment.clone(), format!("{fragment} zzzzzz")] {
            let response = index
                .search(&Query {
                    q: q.clone(),
                    match_all_terms: true,
                    optional_words: vec!["zzzzzz".to_owned()],
                    typo_tolerance: TypoToleranceMode::False,
                    limit: items.len(),
                    candidate_limit: items.len(),
                    ..Query::default()
                })
                .unwrap();
            let found: BTreeSet<i64> = response.hits.iter().map(|hit| hit.external_id).collect();
            // Numbers are indexed as kanji, too, so `十` also finds `12枚`.
            let mut missing = expected.difference(&found);
            assert_eq!(missing.next(), None, "{q}");
            let is_numeral = fragment.contains(|ch| "一二三四五六七八九十".contains(ch));
            assert!(
                is_numeral || found == expected,
                "{q}: {found:?} is not {expected:?}"
            );
        }
    }
}

/// Suffixes are kept outside the vocabulary, so all other queries have the same results without them.
#[test]
fn other_queries_do_not_depend_on_the_setting() {
    let items = compound_catalog();
    let enabled = build_index(&items, true).unwrap();
    let disabled = build_index(&items, false).unwrap();
    assert!(enabled.has_kanji_infix() && enabled.info().has_kanji_infix);
    assert!(!disabled.has_kanji_infix() && !disabled.info().has_kanji_infix);
    assert_eq!(enabled.term_count(), disabled.term_count());
    for index in [&enabled, &disabled] {
        assert!(index.has_kana_infix() && index.has_ascii_infix());
    }
    for q in ["陶器", "財布", "館", "カップ", "book", "wh-1000xm5", ""] {
        assert_eq!(
            enabled.search(&query(q)).unwrap(),
            disabled.search(&query(q)).unwrap(),
            "{q}"
        );
    }

    let hits = |index: &Index, q: &str| index.search(&query(q)).unwrap().total_hits;
    assert!(hits(&enabled, "族館別") > 0);
    assert_eq!(hits(&disabled, "族館別"), 0);
}

/// The setting is on by default, so data that cannot use it must not change: the file stays
/// identical to one built without it and opens in every version that opened it before.
#[test]
fn vocabulary_without_long_kanji_runs_is_unaffected() {
    let build = |kanji_infix: bool, title: &str| {
        let mut item = compound_catalog().into_iter().next().unwrap();
        title.clone_into(&mut item.title);
        item.brand_name = "HARIO".to_owned();
        item.description = "V60 coffee dripper".to_owned();
        let schema = BuildSchema {
            kanji_infix,
            ..BuildSchema::default_ec_catalog()
        };
        build_to_bytes(&schema, &[BuildDocument::from_synthetic(&item)])
            .unwrap()
            .0
    };
    // A run of three kanji has no proper suffix of three or more characters.
    for title in ["MacBook 美術館", "陶器 マグカップ", "佐々木"] {
        let enabled = build(true, title);
        assert_eq!(enabled, build(false, title), "{title}");
        assert!(!Index::from_bytes(enabled).unwrap().has_kanji_infix());
    }
    let compound = Index::from_bytes(build(true, "国立美術館")).unwrap();
    assert!(compound.has_kanji_infix());
    assert!(!compound.has_kana_infix());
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
fn ranks_closer_matches_first_and_highlights_only_the_matched_part() {
    let config = SchemaConfig::from_toml_str(STORED_SCHEMA_TOML).unwrap();
    let schema = BuildSchema::from_config(&config).unwrap();
    let titles = [
        "国立美術館 〜 the National Museum of Art",
        "美術館",
        "美術館案内図",
        "国立美術館案内図",
        "旧佐々木邸",
        "美術品と図書館",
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

    let search = |q: &str, explain: bool| -> Vec<(i64, String)> {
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

    let found = highlighted("美術館");
    let by_id: BTreeMap<i64, &str> = found
        .iter()
        .map(|(id, text)| (*id, text.as_str()))
        .collect();
    let expected = BTreeMap::from([
        (1, "国立<em>美術館</em> 〜 the National Museum of Art"),
        (2, "<em>美術館</em>"),
        (3, "<em>美術館</em>案内図"),
        (4, "国立<em>美術館</em>案内図"),
    ]);
    assert_eq!(by_id, expected);
    // The word itself comes first, and then compounds that start with it.
    let ids: Vec<i64> = found.iter().map(|(id, _)| *id).collect();
    assert_eq!(ids.get(..2), Some([2, 3].as_slice()));

    // The same part is found before the last token.
    let with_museum = highlighted("美術館 museum");
    assert_eq!(
        with_museum.first(),
        Some(&(
            1,
            "国立<em>美術館</em> 〜 the National <em>Museum</em> of Art".to_owned()
        ))
    );
    assert_eq!(with_museum.len(), 4);

    assert_eq!(
        highlighted("佐々木邸"),
        [(5, "旧<em>佐々木邸</em>".to_owned())]
    );
}
