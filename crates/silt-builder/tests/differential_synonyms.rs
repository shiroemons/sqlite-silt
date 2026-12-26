#![forbid(unsafe_code)]
//! Differential verification of synonyms that have several words, and synonyms of several words.
//!
//! - Verifies 100% agreement between `Index` and the brute-force `ReferenceEngine` on hits, scores,
//!   facets, and `explain`.
//! - Verifies that synonyms with several words only match with positions, and which searches use none.
//! - Verifies highlighting, and the form in which synonyms are compared.

use std::collections::BTreeMap;

use serde_json::json;
use silt_builder::{BuildDocument, BuildSchema, Result, SchemaConfig, build_to_bytes};
use silt_engine::{
    CatalogPreset, Index, LanguageOption, MatchKind, Query, QueryType, ReferenceDocument,
    ReferenceEngine, ReferenceSchema, RemoveWordsIfNoResults, SearchHit, SearchResponse,
    SyntheticCatalogIter, SyntheticItem, TypoToleranceMode,
};

/// What documents are made of. Every synonym of [`SYNONYMS`] is in some, also with other words between.
const PHRASES: [&str; 18] = [
    "tv",
    "tele vision",
    "television",
    "vision tele",
    "tele, vision",
    "notebook",
    "macbook",
    "mac book",
    "mac mini book",
    "コーヒーメーカー",
    "coffee maker",
    "coffee",
    "ワイヤレス・ヘッドホン",
    "earphone",
    "国立 美術館",
    "museum",
    "陶器のマグ",
    "stand",
];

/// Terms with their synonyms, in the form in which an index has them.
const SYNONYMS: [(&str, &[&str]); 11] = [
    // One word for several, and the other way round.
    ("tv", &["tele vision", "television"]),
    ("tele vision", &["tv"]),
    // Several for several.
    ("coffee maker", &["コーヒーメーカー", "tele vision"]),
    ("earphone", &["ワイヤレス ヘッドホン"]),
    ("museum", &["国立 美術館", "美術館"]),
    // Words of a longer term have synonyms of their own.
    ("mac", &["notebook"]),
    ("mac book", &["notebook", "tv stand"]),
    ("mac book stand", &["museum"]),
    ("陶器 の マグ", &["mug", "coffee maker"]),
    // No document has these, or has all of their words.
    ("stand", &["unknown words", "tv unknown", "stand"]),
    // The words are the same ones as those that a split finds.
    ("macbook", &["mac book"]),
];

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

    fn text(&mut self, phrases: usize) -> String {
        let phrases = (0..phrases).map(|_| {
            let rolled = self.roll(PHRASES.len());
            PHRASES.get(rolled).copied().unwrap_or_default()
        });
        phrases.collect::<Vec<_>>().join(" ")
    }
}

fn catalog(count: u32) -> Vec<SyntheticItem> {
    let mut dice = Dice(11);
    SyntheticCatalogIter::with_default_seed(CatalogPreset::Custom(count))
        .map(|mut item| {
            let phrases = dice.roll(3).saturating_add(1);
            item.title = dice.text(phrases);
            item.brand_name = dice.text(1);
            let phrases = dice.roll(4);
            item.description = dice.text(phrases);
            item
        })
        .collect()
}

fn synonyms() -> BTreeMap<String, Vec<String>> {
    let synonyms = SYNONYMS.iter().map(|(term, synonyms)| {
        let synonyms = synonyms.iter().map(|&synonym| synonym.to_owned());
        ((*term).to_owned(), synonyms.collect())
    });
    synonyms.collect()
}

fn engines(
    items: &[SyntheticItem],
    store_positions: bool,
    synonyms: BTreeMap<String, Vec<String>>,
) -> Result<(Index, ReferenceEngine)> {
    let schema = BuildSchema {
        store_positions,
        synonyms: synonyms.clone(),
        ..BuildSchema::default_ec_catalog()
    };
    let docs: Vec<BuildDocument> = items.iter().map(BuildDocument::from_synthetic).collect();
    let (bytes, _) = build_to_bytes(&schema, &docs)?;
    let index = Index::from_bytes(bytes)?;
    index.verify_payload()?;

    let schema = ReferenceSchema {
        store_positions,
        synonyms,
        ..ReferenceSchema::default_ec_catalog()
    };
    let docs = items.iter().map(ReferenceDocument::from_synthetic);
    Ok((index, ReferenceEngine::new(schema, docs)))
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

/// Every term with synonyms, on its own, in the other order, while it is typed, and among other words.
fn searches() -> Vec<String> {
    let mut searches = Vec::new();
    for (term, _) in SYNONYMS {
        let words: Vec<&str> = term.split(' ').collect();
        searches.push(term.to_owned());
        searches.push(words.concat());
        searches.push(words.iter().rev().copied().collect::<Vec<_>>().join(" "));
        searches.push(format!("{term} stand"));
        searches.push(format!("museum {term}"));
        searches.push(format!("{term} {term}"));
        let mut typed = term.to_owned();
        typed.pop();
        searches.push(typed);
    }
    let further = [
        "mac book stand",
        "mac book book stand",
        "tele tele vision",
        "tele stand vision",
        "vision",
        "tv tele vision tv",
        "陶器のマグ",
        "",
    ];
    searches.extend(further.map(str::to_owned));
    searches
}

type Control = (&'static str, fn(&str) -> Query);

const CONTROLS: [Control; 16] = [
    ("all terms", query),
    ("any term", |q| Query {
        match_all_terms: false,
        ..query(q)
    }),
    ("no synonyms", |q| Query {
        enable_synonyms: false,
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
    ("no typos in titles", |q| Query {
        disable_typo_tolerance_on_attributes: vec!["title".to_owned()],
        ..query(q)
    }),
    ("only brands", |q| Query {
        restrict_searchable_attributes: Some(vec!["brand_name".to_owned()]),
        ..query(q)
    }),
    ("optional word", |q| Query {
        optional_words: vec!["vision".to_owned(), "book".to_owned()],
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
        ..query(&format!("{q} -tv"))
    }),
    ("plurals", |q| Query {
        ignore_plurals: LanguageOption::EnabledAll,
        ..query(q)
    }),
];

/// Compares every search with some of the [`CONTROLS`]. They are split across tests, so that the scans
/// of the reference engine run at the same time.
fn assert_controls_match_reference(first: usize, store_positions: bool) -> Result<()> {
    let (index, reference) = engines(&catalog(300), store_positions, synonyms())?;
    for (control, make_query) in CONTROLS.iter().skip(first).step_by(4) {
        for search in searches() {
            let label = format!("{control}, {search:?}, positions: {store_positions}");
            let q = make_query(&search);
            let actual = index.search(&q)?;
            assert_agreement(&label, &actual, &reference.search(&q)?);
            assert_same_without_explain(&label, &index, &q, &actual)?;
        }
    }
    Ok(())
}

#[test]
fn synonyms_survive_typo_restrictions_per_field() -> Result<()> {
    let mut items = catalog(2);
    for (item, (title, brand)) in items.iter_mut().zip([("colour", ""), ("", "colour")]) {
        item.title = title.to_owned();
        item.brand_name = brand.to_owned();
        item.description.clear();
    }
    let aliases = BTreeMap::from([
        ("color".to_owned(), vec!["colour".to_owned()]),
        ("colours chart".to_owned(), vec!["colour".to_owned()]),
    ]);
    let (index, reference) = engines(&items, true, aliases)?;
    for text in ["color", "colours chart"] {
        let mut q = Query {
            query_type: QueryType::PrefixNone,
            disable_typo_tolerance_on_attributes: vec!["title".to_owned()],
            ..query(text)
        };
        let actual = index.search(&q)?;
        assert_eq!(actual.total_hits, 2);
        assert_agreement(text, &actual, &reference.search(&q)?);
        assert_same_without_explain(text, &index, &q, &actual)?;
        for hit in &actual.hits {
            let on_title = items
                .first()
                .is_some_and(|item| item.external_id == hit.external_id);
            let kind = if on_title {
                MatchKind::Synonym
            } else {
                MatchKind::Typo1
            };
            assert_eq!(matched_terms(hit).first(), Some(&("colour", kind)));
        }
        q.restrict_searchable_attributes = Some(vec!["title".to_owned()]);
        let restricted = index.search(&q)?;
        assert_eq!(restricted.total_hits, 1);
        assert_agreement(text, &restricted, &reference.search(&q)?);
        q.enable_synonyms = false;
        assert_eq!(index.search(&q)?.total_hits, 0);
    }
    Ok(())
}

#[test]
fn overlapping_synonym_and_typo_matches_score_each_field_correctly() -> Result<()> {
    let mut items = catalog(12);
    for (idx, item) in items.iter_mut().enumerate() {
        item.title = if idx % 3 == 0 { "color" } else { "colour" }.to_owned();
        item.brand_name = "colour".to_owned();
        item.description = "colours".to_owned();
    }
    let aliases = BTreeMap::from([(
        "color".to_owned(),
        vec!["colour".to_owned(), "colours".to_owned()],
    )]);
    let (index, reference) = engines(&items, true, aliases)?;
    for attr in ["title", "brand_name", "description"] {
        for mode in [TypoToleranceMode::True, TypoToleranceMode::Strict] {
            let q = Query {
                query_type: QueryType::PrefixNone,
                disable_typo_tolerance_on_attributes: vec![attr.to_owned()],
                typo_tolerance: mode,
                ..query("color")
            };
            let actual = index.search(&q)?;
            assert_agreement(attr, &actual, &reference.search(&q)?);
            assert_same_without_explain(attr, &index, &q, &actual)?;
        }
    }
    Ok(())
}

#[test]
fn synonyms_match_reference_engine_1_of_4() {
    assert_controls_match_reference(0, true).unwrap();
}

#[test]
fn synonyms_match_reference_engine_2_of_4() {
    assert_controls_match_reference(1, true).unwrap();
}

#[test]
fn synonyms_match_reference_engine_3_of_4() {
    assert_controls_match_reference(2, true).unwrap();
}

#[test]
fn synonyms_match_reference_engine_4_of_4() {
    assert_controls_match_reference(3, true).unwrap();
}

#[test]
fn synonyms_match_reference_engine_without_positions() {
    assert_controls_match_reference(0, false).unwrap();
}

/// Lists of more than one block have maximum scores to skip by, also those put together by a search.
#[test]
fn long_lists_of_synonyms_match_reference_engine() {
    let (index, reference) = engines(&catalog(4_000), true, synonyms()).unwrap();
    for q in ["tv", "tele vision", "earphone", "coffee maker stand"] {
        let q = query(q);
        let actual = index.search(&q).unwrap();
        assert!(actual.total_hits > 128, "{}: {}", q.q, actual.total_hits);
        assert_agreement(&q.q, &actual, &reference.search(&q).unwrap());
        assert_same_without_explain(&q.q, &index, &q, &actual).unwrap();
    }
}

/// Returns an index with documents 1, 2, and so on.
fn index_of(synonyms: &str, titles: &[&str], store_positions: bool) -> Result<Index> {
    let config = format!(
        r#"
store_positions = {store_positions}
source.id_column = "id"
tokenizer.preset = "ja_en_default"
[[fields.text]]
name = "title"
weight = 1.0
store = true
[synonyms]
{synonyms}
"#
    );
    let schema = BuildSchema::from_config(&SchemaConfig::from_toml_str(&config)?)?;
    let docs = (1_i64..).zip(titles).map(|(external_id, title)| {
        let title = (*title).to_owned();
        BuildDocument {
            external_id,
            text_fields: vec![title.clone()],
            facet_values: Vec::new(),
            fast_values: Vec::new(),
            stored_fields: BTreeMap::from([("title".to_owned(), json!(title))]),
            geo: None,
        }
    });
    let (bytes, _) = build_to_bytes(&schema, &docs.collect::<Vec<_>>())?;
    Ok(Index::from_bytes(bytes)?)
}

/// Returns the documents that all words of `q` are found in, by their ID.
fn found(index: &Index, q: Query) -> Result<Vec<i64>> {
    let q = Query {
        facets: Vec::new(),
        ..q
    };
    let hits = index.search(&q)?.hits;
    let mut ids: Vec<i64> = hits.iter().map(|hit| hit.external_id).collect();
    ids.sort_unstable();
    Ok(ids)
}

const TITLES: [&str; 6] = [
    "Tele-Vision",
    "Tele Vision stand",
    "Vision of a tele lens",
    "TV",
    "ワイヤレス・ヘッドホン",
    "Sony カメラ",
];

#[test]
fn a_synonym_can_have_several_words() {
    // Written like the words of documents, not only in their normalized form.
    let synonyms = r#"
"ＴＶ" = ["Tele  Vision"]
"イヤホン" = ["ワイヤレスヘッドホン", "ワイヤレス・ヘッドホン"]
"camera" = ["Sonyカメラ"]
"#;
    let index = index_of(synonyms, &TITLES, true).unwrap();
    assert_eq!(found(&index, query("tv")).unwrap(), [2, 4]);
    assert_eq!(found(&index, query("tv stand")).unwrap(), [2]);
    assert_eq!(found(&index, query("イヤホン")).unwrap(), [5]);
    assert_eq!(found(&index, query("camera")).unwrap(), [6]);

    // Without positions, document 3 would match as well.
    let index = index_of(synonyms, &TITLES, false).unwrap();
    assert_eq!(found(&index, query("tv")).unwrap(), [4]);
}

#[test]
fn several_words_can_have_synonyms() {
    let synonyms = r#""Tele Vision" = ["TV"]
"tele  vision" = ["カメラ"]"#;
    for store_positions in [true, false] {
        let index = index_of(synonyms, &TITLES, store_positions).unwrap();
        let search = |q: Query| found(&index, q).unwrap();
        // Both spellings of the term are the same one. Joining the words finds document 1.
        assert_eq!(search(query("tele vision")), [1, 2, 3, 4, 6]);
        assert_eq!(search(query("sony tele vision")), [6]);
        // Only the whole term has synonyms.
        assert_eq!(search(query("tele")), [1, 2, 3]);
        assert_eq!(search(query("vision tele")), [1, 2, 3]);
        let without_synonyms = Query {
            enable_synonyms: false,
            ..query("tele vision")
        };
        assert_eq!(search(without_synonyms), [1, 2, 3]);
        let quoted = Query {
            advanced_syntax: true,
            ..query("\"tele vision\"")
        };
        assert_eq!(search(quoted), [2]);
    }
}

#[test]
fn synonyms_rank_below_the_words_of_the_query() {
    let synonyms = r#"tv = ["tele vision"]"#;
    let index = index_of(synonyms, &["tele vision", "tv set"], true).unwrap();
    let response = index
        .search(&Query {
            facets: Vec::new(),
            ..query("tv")
        })
        .unwrap();
    let kinds: Vec<_> = response.hits.iter().flat_map(matched_terms).collect();
    let expected = [
        ("tv", MatchKind::Exact),
        ("tele vision", MatchKind::Synonym),
    ];
    assert_eq!(kinds, expected);
}

#[test]
fn highlights_every_word_of_a_synonym() {
    let synonyms = r#"
tv = ["tele vision"]
"tele vision" = ["tv", "sony カメラ"]
"#;
    let index = index_of(synonyms, &TITLES, true).unwrap();
    let highlighted = |q: &str| -> BTreeMap<i64, String> {
        let [plain, explained] = [false, true].map(|explain| {
            let q = Query {
                highlight: true,
                facets: Vec::new(),
                explain,
                ..query(q)
            };
            let hits = index.search(&q).unwrap().hits.into_iter();
            hits.map(|hit| (hit.external_id, hit.highlights.unwrap()["title"].clone()))
                .collect()
        });
        assert_eq!(plain, explained, "{q}");
        plain
    };
    let expected = |titles: &[(i64, &str)]| -> BTreeMap<i64, String> {
        let titles = titles.iter();
        titles.map(|&(id, title)| (id, title.to_owned())).collect()
    };
    assert_eq!(
        highlighted("tv"),
        expected(&[
            (2, "<em>Tele</em> <em>Vision</em> stand"),
            (4, "<em>TV</em>"),
        ])
    );
    assert_eq!(
        highlighted("tele vision"),
        expected(&[
            (1, "<em>Tele-Vision</em>"),
            (2, "<em>Tele</em> <em>Vision</em> stand"),
            (3, "<em>Vision</em> of a <em>tele</em> lens"),
            (4, "<em>TV</em>"),
            (6, "<em>Sony</em> <em>カメラ</em>"),
        ])
    );
}
