#![forbid(unsafe_code)]
//! Verification that no term counts as rarer than a closer match of the same query token.
//!
//! - Verifies 100% agreement between `Index` and the brute-force `ReferenceEngine` on a catalog
//!   where the searched words are common and the terms around them are rare.
//! - Verifies the resulting order: the word itself, longer words, words around it, then typos.

use std::collections::BTreeMap;

use serde_json::json;
use silt_builder::{BuildDocument, BuildSchema, Result, build_to_bytes};
use silt_engine::{
    CatalogPreset, FilterPredicate, Index, MatchKind, Query, QueryType, ReferenceDocument,
    ReferenceEngine, ReferenceSchema, SearchResponse, SyntheticCatalogIter, SyntheticItem,
    TypoToleranceMode,
};

/// Words that resemble `book`, `カップ`, or a part or misspelling of `watchband`. Only a few
/// documents contain each of them.
const LOOKALIKES: [&str; 15] = [
    "macbook",
    "books",
    "bookcase",
    "boook",
    "notebooks",
    "マグカップ",
    "カップル",
    "boot",
    "e-book",
    "マグカップル",
    "mywatchbox",
    "watch",
    "watchbox",
    "techband",
    "wicthbond",
];

fn catalog() -> Vec<SyntheticItem> {
    let items = SyntheticCatalogIter::with_default_seed(CatalogPreset::Custom(1_500));
    let mut lookalikes = LOOKALIKES.iter().cycle();
    items
        .enumerate()
        .map(|(idx, mut item)| {
            for (every, word) in [
                (3, "book"),
                (4, "カップ"),
                (5, "ノートパソコン"),
                (7, "watchband"),
            ] {
                if idx.is_multiple_of(every) {
                    item.title = format!("{} {word}", item.title);
                }
            }
            if idx.is_multiple_of(29)
                && let Some(word) = lookalikes.next()
            {
                item.title = format!("{word} {}", item.title);
            }
            item
        })
        .collect()
}

fn build_index(items: &[SyntheticItem]) -> Result<Index> {
    let docs: Vec<BuildDocument> = items.iter().map(BuildDocument::from_synthetic).collect();
    let (bytes, _) = build_to_bytes(&BuildSchema::default_ec_catalog(), &docs)?;
    Index::from_bytes(bytes).map_err(Into::into)
}

fn query(q: &str) -> Query {
    Query {
        q: q.to_owned(),
        facets: vec!["category_id".to_owned()],
        limit: 100,
        explain: true,
        ..Query::default()
    }
}

fn cases() -> Result<Vec<(&'static str, Query)>> {
    let mut filter = BTreeMap::new();
    filter.insert("category_id".to_owned(), FilterPredicate::In(vec![10, 50]));
    Ok(vec![
        ("ascii", query("book")),
        ("kana", query("カップ")),
        ("both", query("book カップ")),
        ("token_is_not_in_the_index", query("ebook")),
        ("token_is_rarer_than_its_lookalikes", query("boot")),
        ("unfinished_word", query("watchb")),
        ("end_of_a_word", query("tchband")),
        ("one_typo", query("wacthband")),
        ("two_typos", query("wacthbadn")),
        ("synonym_keeps_its_rarity", query("ノートパソコン")),
        (
            "every_token_as_prefix",
            Query {
                query_type: QueryType::PrefixAll,
                ..query("カップ book")
            },
        ),
        (
            "plural_forms",
            Query {
                ignore_plurals: serde_json::from_value(json!(true))?,
                ..query("books")
            },
        ),
        (
            "fewest_typos",
            Query {
                typo_tolerance: TypoToleranceMode::Strict,
                ..query("book カップ")
            },
        ),
        (
            "all_terms_required",
            Query {
                match_all_terms: true,
                ..query("カップ book")
            },
        ),
        (
            "filtered",
            Query {
                filter,
                ..query("book")
            },
        ),
        (
            "pinned_lookalike",
            Query {
                pin: catalog()
                    .get(29)
                    .map(|i| i.external_id)
                    .into_iter()
                    .collect(),
                ..query("book")
            },
        ),
        (
            "small_page",
            Query {
                limit: 3,
                candidate_limit: 3,
                explain: false,
                ..query("book カップ")
            },
        ),
    ])
}

fn assert_agreement(label: &str, actual: &SearchResponse, expected: &SearchResponse) {
    assert_eq!(actual.total_hits, expected.total_hits, "{label}: total");
    assert_eq!(actual.facets, expected.facets, "{label}: facets");
    assert_eq!(actual.hits.len(), expected.hits.len(), "{label}: hits.len");
    for (rank, (got, want)) in actual.hits.iter().zip(&expected.hits).enumerate() {
        assert_eq!(got.external_id, want.external_id, "{label}: id at {rank}");
        let (got_terms, want_terms) = (got.explain.iter(), want.explain.iter());
        let got_terms: Vec<_> = got_terms.flat_map(|e| &e.terms).collect();
        let want_terms: Vec<_> = want_terms.flat_map(|e| &e.terms).collect();
        assert_eq!(got_terms.len(), want_terms.len(), "{label}: terms");
        let scores = std::iter::once((got.score, want.score)).chain(
            got_terms.iter().zip(&want_terms).map(|(got, want)| {
                assert_eq!(got.matched_term, want.matched_term, "{label} at {rank}");
                assert_eq!(got.match_kind, want.match_kind, "{label} at {rank}");
                (got.bm25f, want.bm25f)
            }),
        );
        for (got, want) in scores {
            assert!(
                (got - want).abs() <= 1e-5,
                "{label}: score at {rank} (got={got}, want={want})"
            );
        }
    }
}

#[test]
fn common_words_with_rare_lookalikes_match_reference_engine() {
    let items = catalog();
    let index = build_index(&items).unwrap();
    let reference = ReferenceEngine::new(
        ReferenceSchema::default_ec_catalog(),
        items.iter().map(ReferenceDocument::from_synthetic),
    );
    for (label, q) in cases().unwrap() {
        let actual = index.search(&q).unwrap();
        assert!(!actual.hits.is_empty(), "{label}");
        assert_agreement(label, &actual, &reference.search(&q).unwrap());
    }
}

/// Builds documents that differ in one word only.
fn index_of_words<'a>(words: impl IntoIterator<Item = &'a str>) -> Result<Index> {
    let mut items = Vec::new();
    let templates = SyntheticCatalogIter::with_default_seed(CatalogPreset::Custom(1_000));
    for (template, word) in templates.zip(words) {
        items.push(SyntheticItem {
            title: format!("財布 {word}"),
            brand_name: "Sony".to_owned(),
            description: String::new(),
            ..template
        });
    }
    build_index(&items)
}

/// Returns the matched word of every hit in order, without repetitions in a row.
fn ranked_words(index: &Index, q: &str) -> Result<Vec<(String, MatchKind)>> {
    let hits = index.search(&query(q))?.hits;
    let mut words: Vec<_> = (hits.iter())
        .flat_map(|hit| hit.explain.iter().flat_map(|e| &e.terms))
        .map(|term| (term.matched_term.clone(), term.match_kind))
        .collect();
    words.dedup();
    Ok(words)
}

#[test]
fn a_common_word_ranks_above_rare_words_that_resemble_it() {
    let common = std::iter::repeat_n(["book", "カップ"], 40).flatten();
    let index = index_of_words(LOOKALIKES.into_iter().chain(common)).unwrap();
    for (q, word, expected) in [
        (
            "book",
            "book",
            vec![MatchKind::Prefix, MatchKind::Infix, MatchKind::Typo1],
        ),
        (
            "カップ",
            "かっぷ",
            vec![MatchKind::Prefix, MatchKind::Infix],
        ),
    ] {
        let words = ranked_words(&index, q).unwrap();
        let (first, others) = words.split_first().unwrap();
        assert_eq!(first, &(word.to_owned(), MatchKind::Exact));
        let mut kinds: Vec<MatchKind> = others.iter().map(|(_, kind)| *kind).collect();
        kinds.dedup();
        assert_eq!(kinds, expected, "{q}");
    }
}

/// Without the word itself there is nothing to compare with, so rare words stay ahead.
#[test]
fn words_keep_their_own_rarity_when_the_token_is_not_indexed() {
    let words = std::iter::repeat_n("macbook", 40).chain(["notebook"]);
    let index = index_of_words(words).unwrap();
    let ranked = ranked_words(&index, "book").unwrap();
    let ranked: Vec<&str> = ranked.iter().map(|(word, _)| word.as_str()).collect();
    assert_eq!(ranked, ["notebook", "macbook"]);
}

/// Without the word itself, for example while it is typed, the closest matches take its place. They
/// stay ahead of rare words that match less closely.
#[test]
fn a_common_word_ranks_above_rare_words_that_match_less_closely() {
    let common = std::iter::repeat_n("watchband", 40);
    let index = index_of_words(LOOKALIKES.into_iter().chain(common)).unwrap();
    for (q, expected) in [
        (
            "watchb",
            vec![MatchKind::Prefix, MatchKind::Infix, MatchKind::Typo1],
        ),
        ("tchband", vec![MatchKind::Infix, MatchKind::Typo1]),
        ("wacthband", vec![MatchKind::Typo1, MatchKind::Typo2]),
    ] {
        let words = ranked_words(&index, q).unwrap();
        let mut kinds: Vec<MatchKind> = words.iter().map(|(_, kind)| *kind).collect();
        kinds.dedup();
        assert_eq!(kinds, expected, "{q}: {words:?}");
    }
}
