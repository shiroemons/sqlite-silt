#![forbid(unsafe_code)]
//! Differential verification of words that a query and a document separate differently.
//!
//! - Verifies 100% agreement between `Index` and the brute-force `ReferenceEngine` on hits, scores,
//!   facets, and `explain` for words that documents split, join, or separate with other characters.
//! - Verifies that words are only split if the index has positions, and never without typo tolerance.
//! - Verifies the order of matches, highlighting, and safe rejection of corrupted positions.

use std::collections::BTreeMap;

use serde_json::json;
use silt_builder::{BuildDocument, BuildSchema, Result, SchemaConfig, build_to_bytes};
use silt_engine::{
    CatalogPreset, Index, LanguageOption, MatchKind, Query, QueryType, ReferenceDocument,
    ReferenceEngine, ReferenceSchema, RemoveWordsIfNoResults, SearchHit, SearchResponse,
    SectionKind, SyntheticCatalogIter, SyntheticItem, TypoToleranceMode,
};

/// Words that belong together. Documents have them with any of [`SEPARATORS`] in between.
const COMPOUNDS: [&[&str]; 20] = [
    &["mac", "book", "pro"],
    &["mac", "book", "air"],
    &["book", "stand"],
    &["wi", "fi"],
    &["tv", "stand"],
    &["head", "phone"],
    &["rock", "n", "roll"],
    &["xc90", "2020"],
    &["usb", "c", "hub"],
    &["03", "1234"],
    &["5", "kg"],
    &["ps", "5"],
    &["ワイヤレス", "ヘッドホン"],
    &["マグ", "カップ"],
    &["コーヒー", "メーカー"],
    &["ノート", "パソコン", "ケース"],
    &["山田", "太郎"],
    &["国立", "美術", "館"],
    &["東京", "都", "庁舎"],
    &["陶器", "マグ", "set"],
];
const SEPARATORS: [&str; 7] = ["", " ", "-", "_", "・", "/", " - "];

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

    fn text(&mut self, compounds: usize) -> String {
        let compounds = (0..compounds).map(|_| {
            let mut text = String::new();
            for (idx, word) in self.pick(&COMPOUNDS).iter().enumerate() {
                if idx > 0 {
                    text.push_str(self.pick(&SEPARATORS));
                }
                text.push_str(word);
            }
            text
        });
        compounds.collect::<Vec<_>>().join(" ")
    }
}

fn catalog(count: u32) -> Vec<SyntheticItem> {
    let mut dice = Dice(7);
    SyntheticCatalogIter::with_default_seed(CatalogPreset::Custom(count))
        .map(|mut item| {
            let compounds = dice.pick(&[1, 2]);
            item.title = dice.text(compounds);
            item.brand_name = dice.text(1);
            let compounds = dice.roll(4);
            item.description = dice.text(compounds);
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

/// Every compound as one word, with separators, in the other order, and while it is typed.
fn spellings() -> Vec<String> {
    let mut spellings = Vec::new();
    for words in COMPOUNDS {
        let joined = words.concat();
        spellings.push(words.join(" "));
        spellings.push(words.join("-"));
        spellings.push(words.iter().rev().copied().collect::<Vec<_>>().join(" "));
        spellings.push(format!("{joined} stand"));
        spellings.push(format!("マグ {joined}"));
        let chars = joined.chars().count();
        for typed in chars.saturating_sub(4).max(1)..=chars {
            spellings.push(joined.chars().take(typed).collect());
        }
    }
    let further = [
        "macbook pro air",
        "mac bookpro",
        "m a c",
        "mac mac book",
        "book book",
        "2020 2020",
        "xc902020",
        "032 1234",
        "ワイヤレスヘッド ホン",
        "ノートパソコンケース マグカップ",
        "国立美術館 陶器",
        "山田太郎山田",
        "",
    ];
    spellings.extend(further.map(str::to_owned));
    spellings
}

type Control = (&'static str, fn(&str) -> Query);

const CONTROLS: [Control; 16] = [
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
    ("no typos in titles", |q| Query {
        disable_typo_tolerance_on_attributes: vec!["title".to_owned()],
        ..query(q)
    }),
    ("only brands", |q| Query {
        restrict_searchable_attributes: Some(vec!["brand_name".to_owned()]),
        ..query(q)
    }),
    ("optional word", |q| Query {
        optional_words: vec!["stand".to_owned(), "book".to_owned()],
        ..query(q)
    }),
    ("last words left out", |q| Query {
        remove_words_if_no_results: Some(RemoveWordsIfNoResults::LastWords),
        ..query(&format!("{q} zzzz"))
    }),
    ("first words left out", |q| Query {
        remove_words_if_no_results: Some(RemoveWordsIfNoResults::FirstWords),
        ..query(&format!("zzzz {q}"))
    }),
    ("all words optional", |q| Query {
        remove_words_if_no_results: Some(RemoveWordsIfNoResults::AllOptional),
        ..query(&format!("zzzz {q}"))
    }),
    ("quoted", |q| Query {
        advanced_syntax: true,
        ..query(&format!("\"{q}\""))
    }),
    ("excluded word", |q| Query {
        advanced_syntax: true,
        ..query(&format!("{q} -macbook"))
    }),
    ("plurals", |q| Query {
        ignore_plurals: LanguageOption::EnabledAll,
        ..query(q)
    }),
];

/// Compares every spelling with some of the [`CONTROLS`]. They are split across tests, so that the scans
/// of the reference engine run at the same time.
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
        for spelling in spellings() {
            let label = format!("{control}, {spelling:?}, positions: {store_positions}");
            let q = make_query(&spelling);
            let actual = index.search(&q)?;
            assert_agreement(&label, &actual, &reference.search(&q)?);
            assert_same_without_explain(&label, &index, &q, &actual)?;
        }
    }
    Ok(())
}

#[test]
fn spacing_matches_reference_engine_1_of_4() {
    assert_controls_match_reference(0, true).unwrap();
}

#[test]
fn spacing_matches_reference_engine_2_of_4() {
    assert_controls_match_reference(1, true).unwrap();
}

#[test]
fn spacing_matches_reference_engine_3_of_4() {
    assert_controls_match_reference(2, true).unwrap();
}

#[test]
fn spacing_matches_reference_engine_4_of_4() {
    assert_controls_match_reference(3, true).unwrap();
}

#[test]
fn spacing_matches_reference_engine_without_positions() {
    assert_controls_match_reference(0, false).unwrap();
}

/// Lists of more than one block have maximum scores to skip by, also those put together by a search.
#[test]
fn long_lists_of_split_words_match_reference_engine() {
    let items = catalog(6_000);
    let index = build_index(&items, true).unwrap();
    let schema = ReferenceSchema {
        store_positions: true,
        ..ReferenceSchema::default_ec_catalog()
    };
    let docs = items.iter().map(ReferenceDocument::from_synthetic);
    let reference = ReferenceEngine::new(schema, docs);
    for q in [
        "macbook",
        "macbookp",
        "ワイヤレスヘッドホン",
        "tvstand headphone",
    ] {
        let q = query(q);
        let actual = index.search(&q).unwrap();
        assert!(actual.total_hits > 128, "{}: {}", q.q, actual.total_hits);
        assert_agreement(&q.q, &actual, &reference.search(&q).unwrap());
        assert_same_without_explain(&q.q, &index, &q, &actual).unwrap();
    }
}

const SCHEMA: &str = r#"
[source]
id_column = "id"

[tokenizer]
preset = "ja_en_default"

[[fields.text]]
name = "title"
weight = 1.0
store = true

[[fields.text]]
name = "maker"
weight = 1.0
store = true
"#;

/// Returns the bytes of an index with documents 1, 2, and so on.
fn bytes_of(titles: &[&str], store_positions: bool) -> Result<Vec<u8>> {
    let config = format!("store_positions = {store_positions}\n{SCHEMA}");
    let config = SchemaConfig::from_toml_str(&config)?;
    let docs = (1_i64..).zip(titles).map(|(external_id, title)| {
        let (title, maker) = title.split_once(" by ").unwrap_or((title, ""));
        BuildDocument {
            external_id,
            text_fields: vec![title.to_owned(), maker.to_owned()],
            facet_values: Vec::new(),
            fast_values: Vec::new(),
            stored_fields: BTreeMap::from([("title".to_owned(), json!(title))]),
            geo: None,
        }
    });
    let schema = BuildSchema::from_config(&config)?;
    let (bytes, _) = build_to_bytes(&schema, &docs.collect::<Vec<_>>())?;
    Ok(bytes)
}

fn index_of(titles: &[&str], store_positions: bool) -> Result<Index> {
    Ok(Index::from_bytes(bytes_of(titles, store_positions)?)?)
}

/// Query for documents of [`bytes_of`], which have no facets.
fn plain_query(q: &str) -> Query {
    Query {
        facets: Vec::new(),
        ..query(q)
    }
}

fn ids(response: &SearchResponse) -> Vec<i64> {
    response.hits.iter().map(|hit| hit.external_id).collect()
}

/// Returns the documents that all words of `q` are found in, by their ID.
fn found(index: &Index, q: &str) -> Result<Vec<i64>> {
    let mut found = ids(&index.search(&plain_query(q))?);
    found.sort_unstable();
    Ok(found)
}

#[test]
fn separators_make_no_difference() {
    let titles = [
        "MacBook Pro",
        "Mac Book Pro",
        "ワイヤレスヘッドホン",
        "ワイヤレス・ヘッドホン",
        "山田太郎",
        "山田 太郎",
        "TVStand",
        "TV stand",
        "wifi",
        "Wi-Fi",
        "Wi Fi",
        "Rock'n'Roll",
        "RocknRoll",
    ];
    let with_positions = index_of(&titles, true).unwrap();
    let without_positions = index_of(&titles, false).unwrap();
    // Each query with the documents that an index with positions finds, and one without.
    let cases: [(&str, &[i64], &[i64]); 18] = [
        ("macbookpro", &[1, 2], &[]),
        ("macbook pro", &[1, 2], &[1]),
        ("mac book pro", &[1, 2], &[1, 2]),
        // `MacBook Pro` is not only separated differently, but in another place.
        ("mac bookpro", &[2], &[]),
        ("ワイヤレスヘッドホン", &[3, 4], &[3]),
        ("ワイヤレス ヘッドホン", &[3, 4], &[3, 4]),
        ("ワイヤレスヘッド", &[3, 4], &[3]),
        ("山田太郎", &[5, 6], &[5]),
        ("山田 太郎", &[5, 6], &[5, 6]),
        ("tvstand", &[7, 8], &[7]),
        ("tv stand", &[7, 8], &[7, 8]),
        ("tvsta", &[7, 8], &[7]),
        ("wifi", &[9, 10, 11], &[9, 10]),
        ("wi-fi", &[9, 10, 11], &[9, 10]),
        ("wi fi", &[9, 10, 11], &[9, 10, 11]),
        ("rocknroll", &[12, 13], &[13]),
        ("rock n roll", &[12, 13], &[12, 13]),
        ("rock'n'roll", &[12, 13], &[12, 13]),
    ];
    for (q, split, whole) in cases {
        assert_eq!(found(&with_positions, q).unwrap(), split, "{q}");
        assert_eq!(
            found(&without_positions, q).unwrap(),
            whole,
            "{q}, no positions"
        );
    }
}

#[test]
fn parts_of_a_word_have_to_follow_each_other() {
    let titles = [
        "mac book",
        "book mac",
        "mac and book",
        "mac by book",
        "mac mini, book",
        "a mac / book",
    ];
    let index = index_of(&titles, true).unwrap();
    assert_eq!(found(&index, "macbook").unwrap(), [1, 6]);
    assert_eq!(found(&index, "macboo").unwrap(), [1, 6]);
}

#[test]
fn numbers_keep_their_borders() {
    let titles = ["xc90 2020", "xc902020", "xc90-2020", "03 1234", "031234"];
    let index = index_of(&titles, true).unwrap();
    // Other separators within a number still are a typo.
    assert_eq!(found(&index, "xc902020").unwrap(), [2, 3]);
    assert_eq!(found(&index, "xc90 2020").unwrap(), [1, 3]);
    assert_eq!(found(&index, "031234").unwrap(), [5]);
    assert_eq!(found(&index, "03-1234").unwrap(), [4, 5]);
}

#[test]
fn closer_spellings_come_first() {
    let titles = ["macbooks case", "mac book", "macbook case", "macboom case"];
    let index = index_of(&titles, true).unwrap();
    let response = index.search(&plain_query("macbook")).unwrap();
    assert_eq!(ids(&response), [3, 2, 1, 4]);
    let kinds: Vec<_> = response.hits.iter().flat_map(matched_terms).collect();
    let expected = [
        ("macbook", MatchKind::Exact),
        ("mac book", MatchKind::Spacing),
        ("macbooks", MatchKind::Prefix),
        ("macboom", MatchKind::Typo1),
    ];
    assert_eq!(kinds, expected);
}

#[test]
fn exact_searches_keep_the_spelling() {
    let index = index_of(&["mac book", "macbook"], true).unwrap();
    let search = |q: Query| -> Vec<i64> { ids(&index.search(&q).unwrap()) };
    let without_typos = |q: &str| Query {
        typo_tolerance: TypoToleranceMode::False,
        ..plain_query(q)
    };
    assert_eq!(search(without_typos("macbook")), [2]);
    assert_eq!(search(without_typos("mac book")), [1]);
    let quoted = |q: &str| Query {
        advanced_syntax: true,
        ..plain_query(q)
    };
    assert_eq!(search(quoted("\"macbook\"")), [2]);
    assert_eq!(search(quoted("\"mac book\"")), [1]);
}

#[test]
fn starts_that_many_words_have_are_not_looked_for() {
    let titles: Vec<String> = (0..5_000).map(|idx| format!("mug pa{idx:04}")).collect();
    let titles: Vec<&str> = titles.iter().map(String::as_str).collect();
    let index = index_of(&titles, true).unwrap();
    let total = |q: &str| index.search(&plain_query(q)).unwrap().total_hits;
    assert_eq!(total("mugpa"), 0);
    assert_eq!(total("mugpa1"), 1_000);
    assert_eq!(total("mugpa12"), 100);
    assert_eq!(total("mugpa1234"), 1);
}

#[test]
fn highlights_every_part() {
    let titles = [
        "New Mac Book Pro",
        "MacBook case",
        "Mac case, Book",
        "ワイヤレス・ヘッドホン 黒",
        "山田 太郎",
        "Wi-Fi 6",
    ];
    let index = index_of(&titles, true).unwrap();
    let highlighted = |q: &str| -> BTreeMap<i64, String> {
        let [plain, explained] = [false, true].map(|explain| {
            let q = Query {
                highlight: true,
                explain,
                ..plain_query(q)
            };
            let hits = index.search(&q).unwrap().hits.into_iter();
            hits.map(|hit| (hit.external_id, hit.highlights.unwrap()["title"].clone()))
                .collect()
        });
        assert_eq!(plain, explained, "{q}");
        plain
    };
    let cases = [
        (
            "macbook",
            vec![
                (1, "New <em>Mac</em> <em>Book</em> Pro"),
                (2, "<em>MacBook</em> case"),
            ],
        ),
        (
            "mac boo",
            vec![
                (1, "New <em>Mac</em> <em>Boo</em>k Pro"),
                (2, "<em>MacBoo</em>k case"),
                (3, "<em>Mac</em> case, <em>Boo</em>k"),
            ],
        ),
        (
            "macbookpr",
            vec![
                (1, "New <em>Mac</em> <em>Book</em> <em>Pr</em>o"),
                (2, "<em>MacBook</em> case"),
            ],
        ),
        (
            "ワイヤレスヘッド",
            vec![(4, "<em>ワイヤレス</em>・<em>ヘッド</em>ホン 黒")],
        ),
        ("山田太郎", vec![(5, "<em>山田</em> <em>太郎</em>")]),
        ("wi fi", vec![(6, "<em>Wi-Fi</em> 6")]),
    ];
    for (q, expected) in cases {
        let expected: BTreeMap<i64, String> = (expected.into_iter())
            .map(|(id, title)| (id, title.to_owned()))
            .collect();
        assert_eq!(highlighted(q), expected, "{q}");
    }
}

#[test]
fn corrupted_positions_never_panic() {
    let titles = ["mac book pro", "book mac book", "mac books", "wi fi"];
    let bytes = bytes_of(&titles, true).unwrap();
    let sections = Index::from_bytes(bytes.clone()).unwrap().info().sections;
    let section = (sections.into_iter())
        .find(|section| section.kind == SectionKind::Positions)
        .unwrap();
    let start = usize::try_from(section.offset.as_u64()).unwrap();
    let len = usize::try_from(section.len).unwrap();
    for offset in 0..len {
        for flipped in [0x01, 0x80, 0xFF] {
            let mut bad = bytes.clone();
            bad[start + offset] ^= flipped;
            let Ok(index) = Index::from_bytes(bad) else {
                continue;
            };
            for q in ["macbook", "macboo", "macbookpro", "wifi"] {
                // Any answer will do, as long as there is one.
                let _answer = index.search(&plain_query(q));
            }
        }
    }
}
