#![forbid(unsafe_code)]
//! Differential verification of words that are a part of a longer term (`usb` of `usb-c`).
//!
//! - Verifies 100% agreement between `Index` and the brute-force `ReferenceEngine` on hits, scores,
//!   facets, and `explain` for words around hyphens, underscores, numbers, and `の`.
//! - Verifies with lists of expected pairs, which do not share any code with the engine, what such a word
//!   finds before the last word of a query, and what it does not.
//! - Verifies highlighting, and what is left of it without the infix dictionary.

use std::collections::{BTreeMap, BTreeSet};

use serde_json::json;
use silt_builder::{BuildDocument, BuildSchema, Result, SchemaConfig, build_to_bytes};
use silt_engine::{
    CatalogPreset, Index, MatchKind, Query, QueryType, ReferenceDocument, ReferenceEngine,
    ReferenceSchema, RemoveWordsIfNoResults, SearchHit, SearchResponse, SyntheticCatalogIter,
    SyntheticItem, TypoToleranceMode,
};

/// Terms of several words, words of theirs, and words that only look like it.
const TERMS: [&str; 26] = [
    "USB-C",
    "USB",
    "USBC",
    "USB_HUB",
    "4K-HDR10-Monitor",
    "HDR",
    "HDRI",
    "A4-size",
    "A42",
    "iPhone15Pro",
    "iPhone15",
    "iPhones",
    "black-tea-300ml",
    "teapot",
    "tea",
    "car-navi",
    "cardboard",
    "03-1234-5678",
    "くまのぬいぐるみ",
    "くまもと",
    "くま",
    "ねこのえさ",
    "ねこのえさばこ",
    "いのしし",
    "あいすくりーむ",
    "おもちゃのくまのいす",
];
const OTHERS: [&str; 6] = ["", "陶器", "ケーブル", "mug", "5", "皿"];
const SEPARATORS: [&str; 3] = [" ", "、", "・"];

/// Small generator with a fixed seed, so that failures can be repeated.
struct Dice(u64);

impl Dice {
    fn roll(&mut self, sides: usize) -> usize {
        self.0 = (self.0)
            .wrapping_mul(6_364_136_223_846_793_005)
            .wrapping_add(1_442_695_040_888_963_407);
        let rolled = usize::try_from(self.0 >> 40).unwrap_or(0);
        rolled.checked_rem(sides).unwrap_or(0)
    }

    fn pick(&mut self, options: &[&'static str]) -> &'static str {
        let rolled = self.roll(options.len());
        options.get(rolled).copied().unwrap_or_default()
    }

    fn text(&mut self, words: usize) -> String {
        let mut text = String::new();
        for _ in 0..words {
            text.push_str(self.pick(&OTHERS));
            text.push_str(self.pick(&SEPARATORS));
            text.push_str(self.pick(&TERMS));
            text.push_str(self.pick(&SEPARATORS));
        }
        text
    }
}

fn catalog(count: u32) -> Vec<SyntheticItem> {
    let mut dice = Dice(23);
    SyntheticCatalogIter::with_default_seed(CatalogPreset::Custom(count))
        .map(|mut item| {
            item.title = dice.text(1);
            item.brand_name = dice.text(1);
            let words = dice.roll(4);
            item.description = dice.text(words);
            item
        })
        .collect()
}

fn build_index(items: &[SyntheticItem], ascii_infix: bool, kana_infix: bool) -> Result<Index> {
    let schema = BuildSchema {
        store_positions: true,
        ascii_infix,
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
        match_all_terms: true,
        ..Query::default()
    }
}

fn matched_terms(hit: &SearchHit) -> Vec<(&str, MatchKind)> {
    let terms = hit.explain.iter().flat_map(|explain| &explain.terms);
    terms
        .map(|term| (term.matched_term.as_str(), term.match_kind))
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

/// Without `explain`, terms are not read and blocks of postings are skipped. That may not change what is
/// found or its order.
fn assert_same_without_explain(
    label: &str,
    index: &Index,
    q: &Query,
    explained: &SearchResponse,
) -> Result<()> {
    let ranking = |response: &SearchResponse| -> Vec<(i64, u64)> {
        let hits = response.hits.iter();
        hits.map(|hit| (hit.external_id, hit.score.to_bits()))
            .collect()
    };
    for limit in [3, 50] {
        let plain = index.search(&Query {
            explain: false,
            limit,
            ..q.clone()
        })?;
        let mut expected = ranking(explained);
        expected.truncate(limit);
        assert_eq!(plain.total_hits, explained.total_hits, "{label}: total");
        assert_eq!(plain.facets, explained.facets, "{label}: facets");
        assert_eq!(ranking(&plain), expected, "{label}: first {limit}");
    }
    Ok(())
}

/// Every word of the terms above in front of and behind another one, and while it is typed.
fn queries() -> Vec<String> {
    let words = [
        "usb",
        "usb-c",
        "usb_hub",
        "hub",
        "4k",
        "4k-hdr10",
        "hdr",
        "hdr10",
        "monitor",
        "a4",
        "size",
        "iphone",
        "iphone15",
        "pro",
        "black",
        "black-tea",
        "tea",
        "300ml",
        "300",
        "car",
        "navi",
        "03",
        "1234",
        "くま",
        "ねこ",
        "えさ",
        "しし",
        "いす",
        "くまの",
        "おもちゃ",
    ];
    let mut queries = Vec::new();
    for word in words {
        queries.push(word.to_owned());
        queries.push(format!("{word} ケーブル"));
        queries.push(format!("陶器 {word}"));
        let chars = word.chars().count();
        queries.extend((2..chars).map(|typed| word.chars().take(typed).collect()));
    }
    let further = [
        "usb c ケーブル",
        "a 4 ケーブル",
        "4k hdr10 皿",
        "4k hdr 10",
        "hdr monitor 皿",
        "tea black mug",
        "くま いす 皿",
        "ねこ の えさ",
        "usbb ケーブル",
        "iphne15 皿",
        "",
    ];
    queries.extend(further.map(str::to_owned));
    queries
}

type Control = (&'static str, fn(&str) -> Query);

const CONTROLS: [Control; 12] = [
    ("all terms", query),
    ("any term", |q| Query {
        match_all_terms: false,
        ..query(q)
    }),
    ("prefix all", |q| Query {
        query_type: QueryType::PrefixAll,
        ..query(q)
    }),
    ("prefix none", |q| Query {
        query_type: QueryType::PrefixNone,
        ..query(q)
    }),
    ("no typos", |q| Query {
        typo_tolerance: TypoToleranceMode::False,
        ..query(q)
    }),
    ("fewest typos", |q| Query {
        typo_tolerance: TypoToleranceMode::Min,
        ..query(q)
    }),
    ("strict", |q| Query {
        typo_tolerance: TypoToleranceMode::Strict,
        ..query(q)
    }),
    ("only brands", |q| Query {
        restrict_searchable_attributes: Some(vec!["brand_name".to_owned()]),
        ..query(q)
    }),
    ("optional word", |q| Query {
        optional_words: vec!["usb".to_owned(), "陶器".to_owned()],
        ..query(q)
    }),
    ("last words left out", |q| Query {
        remove_words_if_no_results: Some(RemoveWordsIfNoResults::LastWords),
        ..query(&format!("{q} zzzz"))
    }),
    ("quoted", |q| Query {
        advanced_syntax: true,
        ..query(&format!("\"{q}\""))
    }),
    ("excluded word", |q| Query {
        advanced_syntax: true,
        ..query(&format!("{q} -tea"))
    }),
];

/// Compares every query with some of the [`CONTROLS`]. They are split across tests, so that the scans of
/// the reference engine run at the same time.
fn assert_controls_match_reference(
    first: usize,
    ascii_infix: bool,
    kana_infix: bool,
) -> Result<()> {
    let items = catalog(300);
    let index = build_index(&items, ascii_infix, kana_infix)?;
    let schema = ReferenceSchema {
        store_positions: true,
        ascii_infix,
        kana_infix,
        ..ReferenceSchema::default_ec_catalog()
    };
    let reference =
        ReferenceEngine::new(schema, items.iter().map(ReferenceDocument::from_synthetic));
    for (control, make_query) in CONTROLS.iter().skip(first).step_by(4) {
        for text in queries() {
            let label = format!("{control}, {text:?}, ascii: {ascii_infix}, kana: {kana_infix}");
            let q = make_query(&text);
            let actual = index.search(&q)?;
            assert_agreement(&label, &actual, &reference.search(&q)?);
            assert_same_without_explain(&label, &index, &q, &actual)?;
        }
    }
    Ok(())
}

#[test]
fn parts_match_reference_engine_1_of_4() {
    assert_controls_match_reference(0, true, true).unwrap();
}

#[test]
fn parts_match_reference_engine_2_of_4() {
    assert_controls_match_reference(1, true, true).unwrap();
}

#[test]
fn parts_match_reference_engine_3_of_4() {
    assert_controls_match_reference(2, true, true).unwrap();
}

#[test]
fn parts_match_reference_engine_4_of_4() {
    assert_controls_match_reference(3, true, true).unwrap();
}

#[test]
fn parts_match_reference_engine_without_the_infix_dictionary() {
    assert_controls_match_reference(0, false, false).unwrap();
}

#[test]
fn parts_match_reference_engine_with_a_dictionary_of_one_script() {
    assert_controls_match_reference(0, true, false).unwrap();
    assert_controls_match_reference(0, false, true).unwrap();
}

/// Terms and queries of a few characters in any order, so that every kind of boundary meets every other.
#[test]
fn random_terms_match_reference_engine() {
    const ASCII: [&str; 8] = ["a", "b", "ab", "1", "12", "-", "_", "abab"];
    const KANA: [&str; 5] = ["く", "ま", "の", "くま", "ー"];
    let mut dice = Dice(5);
    let mut word = |longest: usize| {
        let characters: &[&'static str] = if dice.roll(3) == 0 { &KANA } else { &ASCII };
        let length = dice.roll(longest).saturating_add(1);
        (0..length)
            .map(|_| dice.pick(characters))
            .collect::<String>()
    };
    let mut items = catalog(200);
    for item in &mut items {
        item.title = format!("{} {}", word(6), word(6));
        item.brand_name = word(4);
        item.description = String::new();
    }
    let index = build_index(&items, true, true).unwrap();
    let schema = ReferenceSchema {
        store_positions: true,
        ..ReferenceSchema::default_ec_catalog()
    };
    let reference =
        ReferenceEngine::new(schema, items.iter().map(ReferenceDocument::from_synthetic));
    let mut found = 0;
    for turn in 0..240_usize {
        let q = Query {
            match_all_terms: !turn.is_multiple_of(4),
            query_type: match turn % 5 {
                0 => QueryType::PrefixNone,
                1 => QueryType::PrefixAll,
                _ => QueryType::PrefixLast,
            },
            ..query(&format!("{} {}", word(3), word(3)))
        };
        let label = format!("{:?}, {:?}", q.q, q.query_type);
        let actual = index.search(&q).unwrap();
        assert_agreement(&label, &actual, &reference.search(&q).unwrap());
        assert_same_without_explain(&label, &index, &q, &actual).unwrap();
        found += usize::from(actual.total_hits > 0);
    }
    assert!(found > 60, "only {found} queries find something");
}

const STORED_SCHEMA_TOML: &str = r#"
[source]
id_column = "id"

[tokenizer]
preset = "ja_en_default"

[[fields.text]]
name = "title"
weight = 1.0
store = true
"#;

fn index_of_titles(titles: &[&str], settings: &str) -> Result<Index> {
    let config = SchemaConfig::from_toml_str(&format!("{settings}\n{STORED_SCHEMA_TOML}"))?;
    let schema = BuildSchema::from_config(&config)?;
    let docs: Vec<BuildDocument> = (0_i64..)
        .zip(titles)
        .map(|(external_id, title)| BuildDocument {
            external_id,
            text_fields: vec![(*title).to_owned()],
            facet_values: Vec::new(),
            fast_values: Vec::new(),
            stored_fields: BTreeMap::from([("title".to_owned(), json!(title))]),
            geo: None,
        })
        .collect();
    let (bytes, _) = build_to_bytes(&schema, &docs)?;
    Ok(Index::from_bytes(bytes)?)
}

fn found(index: &Index, titles: &[&'static str], q: &str) -> Result<BTreeSet<&'static str>> {
    let q = Query {
        limit: 100,
        typo_tolerance: TypoToleranceMode::False,
        ..query(q)
    };
    let hits = index.search(&q)?.hits.into_iter();
    let found = hits.filter_map(|hit| titles.get(usize::try_from(hit.external_id).ok()?).copied());
    Ok(found.collect())
}

/// Titles that all have `白` as another word, so that the word in front of it is not the last one.
const TITLES: [&str; 13] = [
    "USB-C ケーブル 白",
    "USB_HUB 白",
    "USBメモリ 白",
    "4K-HDR10 モニター 白",
    "HDRI 白",
    "iPhone15Pro 白",
    "iPhones 白",
    "black-tea 白",
    "teapot 白",
    "くまのぬいぐるみ 白",
    "くまもと 白",
    "ねこのえさ 白",
    "いのしし 白",
];

#[test]
fn a_whole_word_of_a_longer_term_is_found_wherever_it_stands_in_the_query() {
    let index = index_of_titles(&TITLES, "").unwrap();
    for (word, expected) in [
        (
            "usb",
            vec!["USB-C ケーブル 白", "USB_HUB 白", "USBメモリ 白"],
        ),
        ("hub", vec!["USB_HUB 白"]),
        ("4k", vec!["4K-HDR10 モニター 白"]),
        ("hdr", vec!["4K-HDR10 モニター 白"]),
        ("hdr10", vec!["4K-HDR10 モニター 白"]),
        ("iphone", vec!["iPhone15Pro 白"]),
        ("iphone15", vec!["iPhone15Pro 白"]),
        ("black", vec!["black-tea 白"]),
        ("tea", vec!["black-tea 白"]),
        ("くま", vec!["くまのぬいぐるみ 白"]),
        ("ねこ", vec!["ねこのえさ 白"]),
        ("えさ", vec!["ねこのえさ 白"]),
        // Neither of these is a word of its own.
        ("us", vec![]),
        ("hd", vec![]),
        ("10", vec![]),
        ("pro", vec![]),
        ("しし", vec![]),
        ("もと", vec![]),
    ] {
        let expected: BTreeSet<&str> = expected.into_iter().collect();
        for q in [format!("{word} 白"), format!("{word} 白 白")] {
            assert_eq!(found(&index, &TITLES, &q).unwrap(), expected, "{q}");
        }
    }
}

/// The last word may still be typed, so it also is the start of a word behind a connector or `の`.
#[test]
fn the_last_word_matches_where_a_part_starts() {
    let index = index_of_titles(&TITLES, "").unwrap();
    for (q, expected) in [
        ("白 hd", vec!["4K-HDR10 モニター 白", "HDRI 白"]),
        ("白 te", vec!["black-tea 白", "teapot 白"]),
        ("白 hu", vec!["USB_HUB 白"]),
        ("白 えさ", vec!["ねこのえさ 白"]),
        ("白 ro", vec![]),
        ("白 しし", vec![]),
    ] {
        let expected: BTreeSet<&str> = expected.into_iter().collect();
        assert_eq!(found(&index, &TITLES, q).unwrap(), expected, "{q}");
    }
}

/// The start of a term comes from the vocabulary, and only what is behind it from the dictionary.
#[test]
fn without_the_dictionary_only_the_first_word_of_a_term_is_found() {
    let settings = "ascii_infix = false\nkana_infix = false\nkanji_infix = false";
    let index = index_of_titles(&TITLES, settings).unwrap();
    for (q, expected) in [
        ("4k 白", vec!["4K-HDR10 モニター 白"]),
        ("くま 白", vec!["くまのぬいぐるみ 白"]),
        ("hdr 白", vec![]),
        ("えさ 白", vec![]),
    ] {
        let expected: BTreeSet<&str> = expected.into_iter().collect();
        assert_eq!(found(&index, &TITLES, q).unwrap(), expected, "{q}");
    }
}

#[test]
fn closer_matches_rank_first() {
    let titles = ["HUB-USB 白", "USB-C 白", "USB 白"];
    let index = index_of_titles(&titles, "").unwrap();
    let hits = index.search(&query("usb 白")).unwrap().hits;
    let ids: Vec<i64> = hits.iter().map(|hit| hit.external_id).collect();
    assert_eq!(ids, [2, 1, 0]);
    let kinds: Vec<_> = hits.iter().map(|hit| matched_terms(hit)[0]).collect();
    assert_eq!(
        kinds,
        [
            ("usb", MatchKind::Exact),
            ("usb-c", MatchKind::Prefix),
            ("hub-usb", MatchKind::Infix)
        ]
    );
}

#[test]
fn highlights_the_part_that_matches() {
    let titles = [
        "USB-C と USBC 白",
        "4K-HDR10 白",
        "くまのぬいぐるみ 白",
        "ねこのえさ 白",
        "iPhone15Pro 白",
    ];
    let index = index_of_titles(&titles, "").unwrap();
    for (q, expected) in [
        ("usb 白", "<em>USB</em>-C と USBC <em>白</em>"),
        ("白 usb", "<em>USB</em>-C と <em>USB</em>C <em>白</em>"),
        ("hdr 白", "4K-<em>HDR</em>10 <em>白</em>"),
        ("くま 白", "<em>くま</em>のぬいぐるみ <em>白</em>"),
        ("えさ 白", "ねこの<em>えさ</em> <em>白</em>"),
        ("iphone 白", "<em>iPhone</em>15Pro <em>白</em>"),
    ] {
        for explain in [false, true] {
            let q = Query {
                highlight: true,
                explain,
                typo_tolerance: TypoToleranceMode::False,
                ..query(q)
            };
            let hits = index.search(&q).unwrap().hits.into_iter();
            let titles: Vec<String> = hits
                .filter_map(|hit| hit.highlights?.get("title").cloned())
                .collect();
            assert_eq!(titles, [expected], "{}", q.q);
        }
    }
}
