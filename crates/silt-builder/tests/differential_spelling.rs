#![forbid(unsafe_code)]
//! Differential verification of words that a query and a document write with other characters.
//!
//! - Verifies 100% agreement between `Index` and the brute-force `ReferenceEngine` on hits, scores,
//!   facets, and `explain` for old forms of kanji, numbers, kana that link kanji, initials with periods,
//!   and katakana next to hiragana.
//! - Verifies with a list of expected pairs, which does not share any code with the engine, that each way
//!   to write a word finds the others.
//! - Verifies that the length of a text, phrases, and highlighting follow what the document says.

use std::collections::{BTreeMap, BTreeSet};

use serde_json::json;
use silt_builder::{BuildDocument, BuildSchema, Result, SchemaConfig, build_to_bytes};
use silt_engine::{
    CatalogPreset, Index, MatchKind, Query, QueryType, ReferenceDocument, ReferenceEngine,
    ReferenceSchema, RemoveWordsIfNoResults, SearchHit, SearchResponse, SyntheticCatalogIter,
    SyntheticItem, TypoToleranceMode,
};

/// Words with all the ways to write them. Every one finds the documents with any other.
const WORDS: [&[&str]; 15] = [
    &["渡邊", "渡辺", "渡邉"],
    &["齋藤商店", "斎藤商店"],
    &["髙島屋", "高島屋"],
    &["櫻", "桜"],
    &["第2章", "第二章", "第２章"],
    &["2段", "二段"],
    &["12月", "十二月"],
    &["取り扱い", "取扱い", "取扱"],
    &["取り扱い説明書", "取扱説明書"],
    &["問い合わせ", "問合せ", "問合わせ", "問合"],
    &["引き出し", "引出し"],
    &["見積もり", "見積り", "見積"],
    &["U.S.B.", "USB", "U.S.B"],
    &["D.I.Y.", "DIY"],
    &["5kg", "5 kg", "５ｋｇ"],
];
/// Words around those above, some of which run into them.
const OTHERS: [&str; 10] = [
    "",
    "陶器",
    "作",
    "万年筆と",
    "ペン",
    "とペン",
    "限定",
    "3",
    "の",
    "mug",
];
const SEPARATORS: [&str; 4] = ["", " ", "、", "・"];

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

    fn pick<T: Copy + Default>(&mut self, options: &[T]) -> T {
        let rolled = self.roll(options.len());
        options.get(rolled).copied().unwrap_or_default()
    }

    fn text(&mut self, words: usize) -> String {
        let mut text = String::new();
        for _ in 0..words {
            let spellings = self.pick(&WORDS);
            text.push_str(self.pick(&OTHERS));
            text.push_str(self.pick(&SEPARATORS));
            text.push_str(self.pick(spellings));
            text.push_str(self.pick(&SEPARATORS));
        }
        text
    }
}

fn catalog(count: u32) -> Vec<SyntheticItem> {
    let mut dice = Dice(11);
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

fn build_index(items: &[SyntheticItem], store_positions: bool) -> Result<Index> {
    let schema = BuildSchema {
        store_positions,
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

/// Without `explain`, blocks of postings are skipped. That may not change what is found or its order.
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

/// All words above as they are, next to others, and while they are typed.
fn queries() -> Vec<String> {
    let mut queries = Vec::new();
    for word in WORDS.into_iter().flatten() {
        queries.push((*word).to_owned());
        queries.push(format!("陶器 {word}"));
        queries.push(format!("{word} ペン"));
        queries.push(format!("{word}作"));
        let chars = word.chars().count();
        queries.extend((1..chars).map(|typed| word.chars().take(typed).collect()));
    }
    let further = [
        "ペン",
        "万年筆とペン",
        "u s b",
        "d i y mug",
        "a b c d",
        "渡邊 櫻 第2章",
        "3 章",
        "陶器 もり",
        "受付 け",
        "第 2 章",
        "kg 5",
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
        optional_words: vec!["渡辺".to_owned(), "陶器".to_owned()],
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
        ..query(&format!("{q} -渡辺"))
    }),
];

/// Compares every query with some of the [`CONTROLS`]. They are split across tests, so that the scans of
/// the reference engine run at the same time.
fn assert_controls_match_reference(first: usize, store_positions: bool) -> Result<()> {
    let items = catalog(300);
    let index = build_index(&items, store_positions)?;
    let schema = ReferenceSchema {
        store_positions,
        ..ReferenceSchema::default_ec_catalog()
    };
    let reference =
        ReferenceEngine::new(schema, items.iter().map(ReferenceDocument::from_synthetic));
    for (control, make_query) in CONTROLS.iter().skip(first).step_by(4) {
        for text in queries() {
            let label = format!("{control}, {text:?}, positions: {store_positions}");
            let q = make_query(&text);
            let actual = index.search(&q)?;
            assert_agreement(&label, &actual, &reference.search(&q)?);
            assert_same_without_explain(&label, &index, &q, &actual)?;
        }
    }
    Ok(())
}

#[test]
fn spellings_match_reference_engine_1_of_4() {
    assert_controls_match_reference(0, true).unwrap();
}

#[test]
fn spellings_match_reference_engine_2_of_4() {
    assert_controls_match_reference(1, true).unwrap();
}

#[test]
fn spellings_match_reference_engine_3_of_4() {
    assert_controls_match_reference(2, true).unwrap();
}

#[test]
fn spellings_match_reference_engine_4_of_4() {
    assert_controls_match_reference(3, true).unwrap();
}

#[test]
fn spellings_match_reference_engine_without_positions() {
    assert_controls_match_reference(0, false).unwrap();
}

const STORED_SCHEMA_TOML: &str = r#"
store_positions = true

[source]
id_column = "id"

[tokenizer]
preset = "ja_en_default"

[[fields.text]]
name = "title"
weight = 1.0
store = true
"#;

fn index_of_titles(titles: &[&str]) -> Result<Index> {
    let config = SchemaConfig::from_toml_str(STORED_SCHEMA_TOML)?;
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

/// Returns the highlighted titles in the order of the ranking.
fn highlighted(index: &Index, q: Query) -> Result<Vec<String>> {
    let q = Query {
        highlight: true,
        limit: 100,
        ..q
    };
    let hits = index.search(&q)?.hits.into_iter();
    let titles = hits.filter_map(|hit| hit.highlights?.get("title").cloned());
    Ok(titles.collect())
}

fn found(index: &Index, titles: &[&'static str], q: &str) -> Result<BTreeSet<&'static str>> {
    let q = Query {
        limit: 100,
        ..query(q)
    };
    let hits = index.search(&q)?.hits.into_iter();
    let found = hits.filter_map(|hit| titles.get(usize::try_from(hit.external_id).ok()?).copied());
    Ok(found.collect())
}

#[test]
fn every_spelling_of_a_word_finds_all_others() {
    let titles: Vec<&str> = WORDS.into_iter().flatten().copied().collect();
    let index = index_of_titles(&titles).unwrap();
    for spellings in WORDS {
        for q in spellings {
            let found = found(&index, &titles, q).unwrap();
            for title in spellings {
                assert!(
                    found.contains(title),
                    "{q} does not find {title}: {found:?}"
                );
            }
        }
    }
}

#[test]
fn words_that_only_look_alike_are_not_found() {
    let titles = [
        "山の上",
        "300円",
        "1.5倍",
        "A 4",
        "一ケ月",
        "斉藤",
        "東京 タワー",
        "ボールペン",
        "a. b.",
    ];
    let index = index_of_titles(&titles).unwrap();
    for q in [
        "山上",
        "三百円",
        "五倍",
        "a4",
        "一月",
        "斎藤",
        "ペン",
        "ab",
        "東京 もり",
        "東京 わり",
        "東京 い",
    ] {
        assert_eq!(found(&index, &titles, q).unwrap(), BTreeSet::new(), "{q}");
    }
}

#[test]
fn highlights_what_the_document_says() {
    let titles = [
        "渡邊 作 茶碗",
        "U.S.B. ケーブル",
        "取り扱い説明書",
        "お問い合わせ窓口",
        "小説 第2章",
        "万年筆とペン",
        "米 5 kg",
        "大土鍋と鍋敷き",
    ];
    let index = index_of_titles(&titles).unwrap();
    for (q, expected) in [
        ("渡辺", "<em>渡邊</em> 作 茶碗"),
        ("usb", "<em>U.S.B.</em> ケーブル"),
        ("取扱説明書", "<em>取り扱い説明書</em>"),
        ("問合せ", "お<em>問い合わせ</em>窓口"),
        ("第二章", "小説 <em>第2章</em>"),
        ("ペン", "万年筆と<em>ペン</em>"),
        ("5kg", "米 <em>5</em> <em>kg</em>"),
        ("鍋", "大土<em>鍋</em>と<em>鍋</em>敷き"),
    ] {
        assert_eq!(highlighted(&index, query(q)).unwrap(), [expected], "{q}");
        let plain = Query {
            explain: false,
            ..query(q)
        };
        assert_eq!(highlighted(&index, plain).unwrap(), [expected], "{q}");
    }
}

/// A phrase is what the user insists on, so only the document may have another spelling of it.
#[test]
fn phrases_find_the_usual_spelling_of_what_a_document_says() {
    let titles = ["渡邊 商店", "渡辺 商店", "U.S.B. ケーブル", "商店 渡邊"];
    let index = index_of_titles(&titles).unwrap();
    let phrase = |q: &str| {
        let q = Query {
            advanced_syntax: true,
            ..query(&format!("\"{q}\""))
        };
        let hits = index.search(&q).unwrap().hits.into_iter();
        hits.map(|hit| hit.external_id).collect::<BTreeSet<i64>>()
    };
    assert_eq!(phrase("渡辺 商店"), BTreeSet::from([0, 1]));
    assert_eq!(phrase("渡邊 商店"), BTreeSet::from([0]));
    assert_eq!(phrase("usb ケーブル"), BTreeSet::from([2]));
}

/// What a document says itself is a closer match than another spelling of it.
#[test]
fn exact_spellings_rank_first() {
    let titles = ["渡辺 商店", "渡邊 商店"];
    let index = index_of_titles(&titles).unwrap();
    let ids = |q: &str| -> Vec<i64> {
        let hits = index.search(&query(q)).unwrap().hits.into_iter();
        hits.map(|hit| hit.external_id).collect()
    };
    assert_eq!(ids("渡邊"), [1, 0]);
    assert_eq!(ids("渡辺"), [0, 1]);
}

/// A text with other spellings is as long as before, so it does not rank lower for its other words.
#[test]
fn other_spellings_do_not_change_the_score_of_other_words() {
    let score = |title: &str| {
        let index = index_of_titles(&[title, "陶器 皿"]).unwrap();
        let hits = index.search(&query("茶碗")).unwrap().hits;
        hits.first().map(|hit| hit.score.to_bits())
    };
    assert!(score("渡邊 作 茶碗").is_some());
    assert_eq!(score("渡邊 作 茶碗"), score("渡辺 作 茶碗"));
}
