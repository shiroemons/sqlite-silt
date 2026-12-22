#![forbid(unsafe_code)]
//! Differential verification of query tokens that expand to dozens of vocabulary terms.
//!
//! Such groups are scored window by window instead of document at a time, so every retrieval path
//! that walks group cursors must still agree 100% with the brute-force `ReferenceEngine`.

use std::collections::BTreeMap;

use silt_builder::{BuildDocument, BuildSchema, Result, build_to_bytes};
use silt_engine::{
    CatalogPreset, FilterPredicate, Index, MatchKind, Query, QueryType, ReferenceDocument,
    ReferenceEngine, ReferenceSchema, SearchHit, SearchResponse, SortSpec, SyntheticCatalogIter,
    SyntheticItem,
};

const SYLLABLES: &str = "かきくけこさしすせそたちつてとなにのはひふへほまみむめもやゆよらりる";

/// Spells `seed` in base 34 so that nearby seeds start with different syllables.
fn word(seed: usize) -> String {
    std::iter::successors(Some(seed), |rest| Some(rest / 34))
        .take(4)
        .filter_map(|rest| SYLLABLES.chars().nth(rest % 34))
        .collect()
}

/// More documents than the first scoring window holds, over a vocabulary of about 2,000 words.
fn wide_vocabulary_catalog() -> Vec<SyntheticItem> {
    SyntheticCatalogIter::with_default_seed(CatalogPreset::Custom(5_000))
        .enumerate()
        .map(|(idx, mut item)| {
            let seed = idx.wrapping_mul(7_919) % 2_003;
            item.title = format!("{} {}", word(seed), word(seed / 5));
            if idx.is_multiple_of(3) {
                item.title.push_str("かっぷ");
            }
            if idx.is_multiple_of(4) {
                item.description = format!("{} {}", word(seed / 3), item.description);
            }
            item
        })
        .collect()
}

fn query(q: &str) -> Query {
    Query {
        q: q.to_owned(),
        facets: vec!["category_id".to_owned(), "brand_id".to_owned()],
        limit: 60,
        explain: true,
        ..Query::default()
    }
}

fn cases() -> Result<Vec<(&'static str, Query)>> {
    let mut filter = BTreeMap::new();
    filter.insert("category_id".to_owned(), FilterPredicate::In(vec![10, 50]));
    let both_wide = Query {
        query_type: QueryType::PrefixAll,
        ..query("か さ")
    };
    Ok(vec![
        ("single_wide_group", query("か")),
        (
            "deep_page",
            Query {
                offset: 400,
                ..query("か")
            },
        ),
        ("wide_and_narrow_groups", query("陶器 か")),
        ("two_wide_groups", both_wide.clone()),
        (
            "two_wide_groups_required",
            Query {
                match_all_terms: true,
                ..both_wide
            },
        ),
        (
            "filtered",
            Query {
                filter,
                ..query("さ")
            },
        ),
        (
            "restricted_field",
            Query {
                restrict_searchable_attributes: Some(vec!["description".to_owned()]),
                ..query("か")
            },
        ),
        (
            "fast_field_sort",
            Query {
                sort: vec![SortSpec::parse("price_yen:asc")?],
                ..query("か")
            },
        ),
        ("wide_infix_group", query("カップ")),
        ("wide_infix_and_wide_prefix", query("カップ か")),
        (
            "wide_infix_fast_field_sort",
            Query {
                sort: vec![SortSpec::parse("price_yen:asc")?],
                ..query("カップ")
            },
        ),
        (
            "wide_infix_with_pinned_documents",
            Query {
                pin: vec![100_000, 100_003, 100_006, 104_998],
                limit: 5,
                ..query("カップ")
            },
        ),
    ])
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

fn assert_cases_match_reference(selected: impl Fn(usize) -> bool) -> Result<()> {
    let items = wide_vocabulary_catalog();
    let docs: Vec<BuildDocument> = items.iter().map(BuildDocument::from_synthetic).collect();
    let (bytes, _) = build_to_bytes(&BuildSchema::default_ec_catalog(), &docs)?;
    let index = Index::from_bytes(bytes)?;
    let reference = ReferenceEngine::new(
        ReferenceSchema::default_ec_catalog(),
        items.iter().map(ReferenceDocument::from_synthetic),
    );
    for (idx, (label, q)) in cases()?.into_iter().enumerate() {
        if selected(idx) {
            let actual = index.search(&q)?;
            assert!(!actual.hits.is_empty(), "{label}: must exercise retrieval");
            assert_agreement(label, &actual, &reference.search(&q)?);
            assert_same_without_explain(label, &index, &q, &actual)?;
        }
    }
    Ok(())
}

#[test]
fn wide_expansions_match_reference_engine_even_cases() {
    assert_cases_match_reference(|idx| idx.is_multiple_of(2)).unwrap();
}

#[test]
fn wide_expansions_match_reference_engine_odd_cases() {
    assert_cases_match_reference(|idx| !idx.is_multiple_of(2)).unwrap();
}
