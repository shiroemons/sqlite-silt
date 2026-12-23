#![forbid(unsafe_code)]
//! Differential verification of matching inside ASCII words (`book` -> `macbook`).
//!
//! - Verifies 100% agreement between `Index` and the brute-force `ReferenceEngine` on hits, scores,
//!   facets, and `explain` across every matching control, together with kana compounds.
//! - Verifies that both settings can be turned off on their own, and that indexes that cannot use
//!   ASCII suffixes stay identical to those of older versions.
//! - Verifies highlighting of the matched part.

use std::collections::BTreeMap;

use serde_json::json;
use silt_builder::{BuildDocument, BuildSchema, Result, SchemaConfig, build_to_bytes};
use silt_engine::{
    CatalogPreset, FilterPredicate, Index, MatchKind, Query, QueryType, ReferenceDocument,
    ReferenceEngine, ReferenceSchema, SearchHit, SearchResponse, SortSpec, SyntheticCatalogIter,
    SyntheticItem, TypoToleranceMode,
};

const HEADS: [&str; 7] = ["Note", "Chrome", "e-", "Galaxy", "Over", "Book", "マグ"];
const BODIES: [&str; 5] = ["book", "phone", "watch", "shirt", "カップ"];
const TAILS: [&str; 5] = ["", "s", "4-pro", "holder", "-case"];

fn pick(words: &[&'static str], idx: usize) -> &'static str {
    words.iter().copied().cycle().nth(idx).unwrap_or_default()
}

/// Synthetic catalog whose every third title carries a closed or hyphenated compound. A letter pair
/// in front of most of them spreads `book` over more terms than one dictionary key may cover. The
/// reference scores every matched term per document, so the catalog is kept small.
fn compound_catalog() -> Vec<SyntheticItem> {
    SyntheticCatalogIter::with_default_seed(CatalogPreset::Custom(3_000))
        .enumerate()
        .map(|(idx, mut item)| {
            if idx.is_multiple_of(3) {
                let letters = [
                    "", "ab", "cd", "ef", "gh", "ij", "kl", "mn", "op", "qr", "st",
                ];
                let compound = [
                    pick(&letters, idx / 5),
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

fn build_index(items: &[SyntheticItem], kana_infix: bool, ascii_infix: bool) -> Result<Index> {
    let schema = BuildSchema {
        kana_infix,
        ascii_infix,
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
    Ok(vec![
        ("trailing", query("book")),
        ("full_width_input", query("ＢＯＯＫ")),
        ("non_trailing_word_ending", query("book 陶器")),
        ("two_infix_tokens", query("book phone")),
        ("ascii_and_kana_tokens", query("カップ book")),
        ("letters_then_digits", query("book4-p")),
        ("ends_inside_a_bucket", query("ephoneh")),
        ("across_components", query("ybook")),
        ("three_letters_never_infix", query("ook")),
        ("digits_never_infix", query("4-pro")),
        ("typo_is_not_looked_up_inside", query("bokk")),
        ("no_match_at_all", query("bookzzz")),
        (
            "filtered",
            Query {
                filter,
                ..query("phone")
            },
        ),
        (
            "all_terms_required",
            Query {
                match_all_terms: true,
                ..query("book 陶器")
            },
        ),
        (
            "prefix_all",
            Query {
                query_type: QueryType::PrefixAll,
                ..query("phone book")
            },
        ),
        (
            "prefix_none",
            Query {
                query_type: QueryType::PrefixNone,
                ..query("watch")
            },
        ),
        (
            "typo_disabled",
            Query {
                typo_tolerance: TypoToleranceMode::False,
                ..query("shirt")
            },
        ),
        (
            "typo_strict",
            Query {
                typo_tolerance: TypoToleranceMode::Strict,
                ..query("phone book")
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
            "restricted_to_description",
            Query {
                restrict_searchable_attributes: Some(vec!["description".to_owned()]),
                ..query("book")
            },
        ),
        (
            "quoted_token_stays_exact",
            Query {
                advanced_syntax: true,
                ..query("\"book\"")
            },
        ),
        (
            "exclusion_stays_exact",
            Query {
                advanced_syntax: true,
                ..query("phone -book")
            },
        ),
        (
            "relevancy_strictness",
            Query {
                sort: vec![SortSpec::parse("price_yen:asc")?],
                relevancy_strictness: Some(60),
                ..query("book")
            },
        ),
    ])
}

/// Runs the selected cases; they are split across tests so the brute-force scans run in parallel.
fn assert_cases_match_reference(selected: impl Fn(usize) -> bool) -> Result<()> {
    let items = compound_catalog();
    let index = build_index(&items, true, true)?;
    let reference = ReferenceEngine::new(
        ReferenceSchema::default_ec_catalog(),
        items.iter().map(ReferenceDocument::from_synthetic),
    );
    for (idx, (label, q)) in matching_control_cases()?.into_iter().enumerate() {
        if selected(idx) {
            let actual = index.search(&q)?;
            assert_agreement(label, &actual, &reference.search(&q)?);
            assert_same_without_explain(label, &index, &q, &actual)?;
        }
    }
    Ok(())
}

#[test]
fn ascii_infix_matches_reference_engine_first_quarter() {
    assert_cases_match_reference(|idx| idx % 4 == 0).unwrap();
}

#[test]
fn ascii_infix_matches_reference_engine_second_quarter() {
    assert_cases_match_reference(|idx| idx % 4 == 1).unwrap();
}

#[test]
fn ascii_infix_matches_reference_engine_third_quarter() {
    assert_cases_match_reference(|idx| idx % 4 == 2).unwrap();
}

#[test]
fn ascii_infix_matches_reference_engine_fourth_quarter() {
    assert_cases_match_reference(|idx| idx % 4 == 3).unwrap();
}

/// Each script has its own switch, and turning one off leaves the results of the other unchanged.
#[test]
fn scripts_are_enabled_independently() {
    let items = compound_catalog();
    let both = build_index(&items, true, true).unwrap();
    let is_infix = |response: &SearchResponse| {
        let terms = response.hits.iter().flat_map(matched_terms);
        terms.into_iter().any(|(_, kind)| kind == MatchKind::Infix)
    };
    // Documents with the word itself come first and can fill a page.
    let all_hits = |q: &str| Query {
        limit: items.len(),
        candidate_limit: items.len(),
        ..query(q)
    };
    for (kana, ascii) in [(true, false), (false, true), (false, false)] {
        let index = build_index(&items, kana, ascii).unwrap();
        assert_eq!(index.has_kana_infix(), kana);
        assert_eq!(index.has_ascii_infix(), ascii);
        assert_eq!(index.info().has_ascii_infix, ascii);
        assert_eq!(index.term_count(), both.term_count());

        for (q, enabled) in [("カップ", kana), ("phone", ascii)] {
            let expected = both.search(&all_hits(q)).unwrap();
            let actual = index.search(&all_hits(q)).unwrap();
            assert!(is_infix(&expected), "{q}");
            assert_eq!(is_infix(&actual), enabled, "{q}");
            assert_eq!(actual == expected, enabled, "{q}");
        }
        for q in ["wh-1000xm5", "陶器", "財布", "mabcook", ""] {
            assert_eq!(
                index.search(&query(q)).unwrap(),
                both.search(&query(q)).unwrap(),
                "{q}"
            );
        }
    }
}

/// The setting is on by default, so data that cannot use it must not change: the file stays
/// identical to one built without it and opens in every version that opened it before.
#[test]
fn vocabulary_without_long_ascii_words_is_unaffected() {
    let build = |ascii_infix: bool, title: &str| {
        let mut item = compound_catalog().into_iter().next().unwrap();
        title.clone_into(&mut item.title);
        item.brand_name = "Sony".to_owned();
        item.description = "WH-1000XM5 8140100".to_owned();
        let schema = BuildSchema {
            ascii_infix,
            ..BuildSchema::default_ec_catalog()
        };
        build_to_bytes(&schema, &[BuildDocument::from_synthetic(&item)])
            .unwrap()
            .0
    };
    for title in ["陶器 Book", "陶器 マグカップ"] {
        let enabled = build(true, title);
        assert_eq!(enabled, build(false, title), "{title}");
        assert!(!Index::from_bytes(enabled).unwrap().has_ascii_infix());
    }
    let words = Index::from_bytes(build(true, "MacBook")).unwrap();
    assert!(words.has_ascii_infix());
    assert!(!words.has_kana_infix());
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
fn highlights_only_the_matched_part_of_the_word() {
    let config = SchemaConfig::from_toml_str(STORED_SCHEMA_TOML).unwrap();
    let schema = BuildSchema::from_config(&config).unwrap();
    let titles = [
        "MacBook Pro 14インチ",
        "ＣｈｒｏｍｅＢｏｏｋ",
        "Notebooks",
        "Book",
        "Bookbook",
        "T-Shirt & eBook",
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

    let books = highlighted("book");
    assert_eq!(books[&1], "Mac<em>Book</em> Pro 14インチ");
    assert_eq!(books[&2], "Ｃｈｒｏｍｅ<em>Ｂｏｏｋ</em>");
    assert_eq!(books[&3], "Note<em>book</em>s");
    assert_eq!(books[&4], "<em>Book</em>");
    // A prefix match is not an infix match as well.
    assert_eq!(books[&5], "<em>Book</em>book");
    assert_eq!(books[&6], "T-Shirt & e<em>Book</em>");
    assert_eq!(books.len(), 6);

    // Tokens before the last one match only the end of a word.
    let with_shirt = highlighted("book shirt");
    assert_eq!(with_shirt[&6], "T-<em>Shirt</em> & e<em>Book</em>");
    assert_eq!(with_shirt[&5], "Book<em>book</em>");
    assert!(!with_shirt.contains_key(&3));
}
