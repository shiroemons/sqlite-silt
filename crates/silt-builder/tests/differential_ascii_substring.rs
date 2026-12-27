#![forbid(unsafe_code)]
//! Check field-specific ASCII substring matching against a scan of the original vocabulary.

use std::collections::BTreeMap;

use serde_json::json;
use silt_builder::{BuildDocument, BuildSchema, Result, SchemaConfig, build_to_bytes};
use silt_engine::{
    CatalogPreset, FilterPredicate, Index, MatchKind, Query, QueryType, ReferenceDocument,
    ReferenceEngine, ReferenceSchema, SearchPolicy, SearchResponse, SectionKind, SiltError,
    SnippetNode, SyntheticCatalogIter, TypoToleranceMode,
};

const NO_HITS: [i64; 0] = [];

const SCHEMA: &str = r#"
ascii_infix = false

[source]
id_column = "id"

[tokenizer]
preset = "ja_en_default"

[[fields.text]]
name = "title"
weight = 3.0
store = true

[[fields.text]]
name = "sku"
weight = 1.0
store = true
ascii_substring = true
"#;

fn build(config: &str, rows: &[(&str, &str)]) -> Result<Vec<u8>> {
    let schema = BuildSchema::from_config(&SchemaConfig::from_toml_str(config)?)?;
    let docs: Vec<_> = (1_i64..)
        .zip(rows)
        .map(|(external_id, &(title, sku))| BuildDocument {
            external_id,
            text_fields: vec![title.to_owned(), sku.to_owned()],
            facet_values: Vec::new(),
            fast_values: Vec::new(),
            stored_fields: BTreeMap::from([
                ("title".to_owned(), json!(title)),
                ("sku".to_owned(), json!(sku)),
            ]),
            geo: None,
        })
        .collect();
    Ok(build_to_bytes(&schema, &docs)?.0)
}

fn query(q: &str) -> Query {
    Query {
        q: q.to_owned(),
        typo_tolerance: TypoToleranceMode::False,
        explain: true,
        ..Query::default()
    }
}

fn ids(index: &Index, q: &Query) -> Result<Vec<i64>> {
    let mut ids: Vec<_> = index
        .search(q)?
        .hits
        .iter()
        .map(|hit| hit.external_id)
        .collect();
    ids.sort_unstable();
    Ok(ids)
}

#[test]
fn only_contiguous_fragments_inside_the_selected_field_match() -> Result<()> {
    let rows = [
        ("ソニー", "WH-1000XM5"),
        ("WH-1000XM5", "OTHER"),
        ("", "XABCXBCD"),
        ("", "WH_0123ABCD"),
        ("", "WH-123456789012345678901234567890987XY"),
        ("", "XZ/745.00"),
    ];
    let index = Index::from_bytes(build(SCHEMA, &rows)?)?;
    index.verify_payload()?;
    assert!(!index.has_ascii_infix());
    for q in [
        "XM5",
        "Ｘｍ５",
        "00XM",
        "１０００",
        "000",
        "H-10",
        "1000XM5",
    ] {
        assert_eq!(ids(&index, &query(q))?, [1], "{q}");
    }
    // The period starts a new token, so the two-digit query still has one exact match.
    assert_eq!(ids(&index, &query("00"))?, [6]);
    for q in ["XM", "WH1000XM5", "XMS", "Z745", "74500", "ソニ"] {
        let q = Query {
            query_type: QueryType::PrefixNone,
            ..query(q)
        };
        assert!(ids(&index, &q)?.is_empty(), "{}", q.q);
    }
    assert_eq!(ids(&index, &query("H_01"))?, [4]);
    assert_eq!(ids(&index, &query("abcd"))?, [4]);
    assert_eq!(ids(&index, &query("987xy"))?, [5]);
    assert_eq!(ids(&index, &query("WH-1000XM5"))?, [1, 2]);
    for q in ["00XM ソニー", "ソニー 00XM"] {
        let q = Query {
            match_all_terms: true,
            query_type: QueryType::PrefixNone,
            ..query(q)
        };
        assert_eq!(ids(&index, &q)?, [1]);
    }
    let advanced = |q| Query {
        advanced_syntax: true,
        ..query(q)
    };
    assert_eq!(ids(&index, &advanced("\"XM5\""))?, NO_HITS);
    assert_eq!(ids(&index, &advanced("ソニー -XM5"))?, [1]);
    assert_eq!(ids(&index, &advanced("ソニー -WH-1000XM5"))?, NO_HITS);
    let only_title = Query {
        restrict_searchable_attributes: Some(vec!["title".to_owned()]),
        ..query("XM5")
    };
    assert_eq!(ids(&index, &only_title)?, NO_HITS);
    Ok(())
}

#[test]
fn empty_zero_weight_and_restricted_fields_do_not_leak_matches() -> Result<()> {
    let no_grams = Index::from_bytes(build(SCHEMA, &[("WH-1000XM5", "ABC")])?)?;
    no_grams.verify_payload()?;
    assert_eq!(ids(&no_grams, &query("XM5"))?, NO_HITS);
    assert_eq!(ids(&no_grams, &query("ABC"))?, [1]);

    let rows = [("ソニー", "WH-1000XM5")];
    let zero = SCHEMA.replace("weight = 1.0", "weight = 0.0");
    let ignored = Index::from_bytes(build(&zero, &rows)?)?;
    assert_eq!(ids(&ignored, &query("XM5"))?, NO_HITS);

    let index = Index::from_bytes(build(SCHEMA, &rows)?)?;
    let public = SearchPolicy::strict_public().with_allowed_attributes(vec!["title".to_owned()]);
    assert!(
        index
            .info_with_policy(&public)
            .text_fields
            .iter()
            .all(|field| !field.ascii_substring)
    );
    let search_sku = Query {
        restrict_searchable_attributes: Some(vec!["sku".to_owned()]),
        explain: false,
        ..query("XM5")
    };
    assert_eq!(ids(&index, &search_sku)?, [1]);
    assert!(matches!(index.search_with_policy(&search_sku, &public),
        Err(SiltError::InvalidQuery(msg)) if msg.contains("sku")));
    Ok(())
}

#[test]
fn exact_prefix_and_infix_matches_keep_their_order_and_highlights() -> Result<()> {
    let rows = [("", "WH-1000XM5"), ("", "XM5XM5"), ("", "XM5")];
    let index = Index::from_bytes(build(SCHEMA, &rows)?)?;
    let response = index.search(&Query {
        highlight: true,
        ..query("xm5")
    })?;
    let matches: Vec<_> = response
        .hits
        .iter()
        .map(|hit| {
            let terms = &hit.explain.as_ref().unwrap().terms;
            assert_eq!(terms.len(), 1);
            (
                hit.external_id,
                terms[0].match_kind,
                hit.highlights.as_ref().unwrap()["sku"].as_str(),
            )
        })
        .collect();
    assert_eq!(
        matches,
        [
            (3, MatchKind::Exact, "<em>XM5</em>"),
            (2, MatchKind::Prefix, "<em>XM5</em>XM5"),
            (1, MatchKind::Infix, "WH-1000<em>XM5</em>"),
        ]
    );
    Ok(())
}

#[test]
fn highlights_and_snippets_preserve_original_width_and_field_boundaries() -> Result<()> {
    let rows = [("WH-1000XM5", "ＷＨ-１０００ＸＭ５"), ("", "ABC00000")];
    let index = Index::from_bytes(build(SCHEMA, &rows)?)?;
    for explain in [true, false] {
        let q = Query {
            highlight: true,
            attributes_to_snippet: Some(vec!["*".to_owned()]),
            explain,
            ..query("xm5")
        };
        let hit = index.search(&q)?.hits.into_iter().next().unwrap();
        let highlights = hit.highlights.unwrap();
        let expected = "ＷＨ-１０００<em>ＸＭ５</em>";
        assert_eq!(highlights["sku"], expected);
        assert_eq!(highlights["title"], "WH-1000XM5");
        let snippets = hit.snippet_result.unwrap();
        assert!(matches!(&snippets["sku"], SnippetNode::Field(f) if f.value == expected));
        assert!(matches!(&snippets["title"], SnippetNode::Field(f) if f.value == "WH-1000XM5"));
        if explain {
            let terms = hit.explain.unwrap().terms;
            assert_eq!(terms.len(), 1);
            assert_eq!(terms[0].matched_term, "wh-1000xm5");
            assert_eq!(terms[0].match_kind, MatchKind::Infix);
        }
    }
    let response = index.search(&query("000"))?;
    assert_eq!(response.total_hits, 2);
    for hit in response.hits {
        assert_eq!(hit.explain.unwrap().terms.len(), 1);
    }
    Ok(())
}

#[test]
fn arbitrary_text_fields_support_alphabetic_and_numeric_substrings() -> Result<()> {
    let config = SCHEMA
        .replace("sku", "reference")
        .replace("store = true", "store = false");
    let rows = [("carton", "R-007529"), ("R-007529", "carton")];
    let index = Index::from_bytes(build(&config, &rows)?)?;
    assert_eq!(ids(&index, &query("007"))?, [1]);
    assert_eq!(ids(&index, &query("ART"))?, [2]);
    Ok(())
}

#[test]
fn disabled_is_byte_identical_and_enabling_does_not_change_existing_matches() -> Result<()> {
    let rows = [("WH-1000XM5", "WH-1000XM5"), ("", "WH-1000XM4")];
    let disabled = build(
        &SCHEMA.replace("ascii_substring = true", "ascii_substring = false"),
        &rows,
    )?;
    assert_eq!(
        disabled,
        build(&SCHEMA.replace("ascii_substring = true", ""), &rows)?
    );
    let old = Index::from_bytes(disabled)?;
    let new = Index::from_bytes(build(SCHEMA, &rows)?)?;
    assert_eq!(new.term_count(), old.term_count());
    assert!(
        old.info()
            .sections
            .iter()
            .all(|s| s.kind != SectionKind::AsciiSubstring)
    );
    assert!(
        new.info()
            .text_fields
            .iter()
            .all(|f| f.ascii_substring == (f.name == "sku"))
    );
    assert_eq!(ids(&old, &query("XM5"))?, NO_HITS);
    for q in ["WH-1000XM5", "WH-1000", "XM", ""] {
        assert_eq!(old.search(&query(q))?, new.search(&query(q))?, "{q}");
    }
    Ok(())
}

#[test]
fn verifies_the_substring_checksum_only_when_needed() -> Result<()> {
    let mut bytes = build(SCHEMA, &[("ソニー", "WH-1000XM5")])?;
    let section = Index::from_bytes(bytes.clone())?
        .info()
        .sections
        .into_iter()
        .find(|s| s.kind == SectionKind::AsciiSubstring)
        .unwrap();
    let last = usize::try_from(section.offset.0 + section.len - 1).unwrap();
    *bytes.get_mut(last).unwrap() ^= 1;
    let index = Index::from_bytes(bytes)?;
    assert_eq!(ids(&index, &query("ソニー"))?, [1]);
    let only_title = Query {
        restrict_searchable_attributes: Some(vec!["title".to_owned()]),
        ..query("xm5")
    };
    assert_eq!(ids(&index, &only_title)?, NO_HITS);
    assert!(matches!(
        index.search(&query("xm5")),
        Err(SiltError::ChecksumMismatch { .. })
    ));
    assert!(matches!(
        index.verify_payload(),
        Err(SiltError::ChecksumMismatch { .. })
    ));
    Ok(())
}

fn assert_agreement(query: &Query, actual: &SearchResponse, expected: &SearchResponse) {
    assert_eq!(actual.total_hits, expected.total_hits, "{}", query.q);
    assert_eq!(actual.facets, expected.facets, "{}", query.q);
    assert_eq!(actual.hits.len(), expected.hits.len(), "{}", query.q);
    for (got, want) in actual.hits.iter().zip(&expected.hits) {
        assert_eq!(got.external_id, want.external_id, "{}", query.q);
        assert!(
            (got.score - want.score).abs() <= 1e-5,
            "{} doc {} got {}, want {}",
            query.q,
            got.external_id,
            got.score,
            want.score
        );
        let explain = |hit: &silt_engine::SearchHit| {
            hit.explain
                .iter()
                .flat_map(|e| &e.terms)
                .map(|t| (t.matched_term.clone(), t.match_kind))
                .collect::<Vec<_>>()
        };
        assert_eq!(explain(got), explain(want), "{}", query.q);
    }
}

#[test]
fn scores_and_facets_match_a_full_scan_with_overlapping_fields_and_match_kinds() -> Result<()> {
    let items: Vec<_> = SyntheticCatalogIter::with_default_seed(CatalogPreset::Custom(360))
        .enumerate()
        .map(|(n, mut item)| {
            let model = match n % 9 {
                0 => "XM5".to_owned(),
                1 => "XM5XM5".to_owned(),
                2 => "X1000".to_owned(),
                3 => "1000".to_owned(),
                4 => "MacBook".to_owned(),
                5 => "WH-1000XM5".to_owned(),
                6 => "ZZWH-1000XM5".to_owned(),
                _ => format!("WF-{n:04}XM5"),
            };
            item.title = if n % 2 == 0 {
                model.clone()
            } else {
                "ソニー".to_owned()
            };
            item.brand_name = model.clone();
            item.description = if n % 3 == 0 {
                model
            } else {
                "ABCXBCD".to_owned()
            };
            item
        })
        .collect();
    let mut schema = BuildSchema::default_ec_catalog();
    let mut scan = ReferenceSchema::default_ec_catalog();
    for field in &mut schema.text_fields {
        field.ascii_substring = field.name != "title";
    }
    for field in &mut scan.text_fields {
        field.ascii_substring = field.name != "title";
    }
    let docs: Vec<_> = items.iter().map(BuildDocument::from_synthetic).collect();
    let index = Index::from_bytes(build_to_bytes(&schema, &docs)?.0)?;
    index.verify_payload()?;
    let reference = ReferenceEngine::new(scan, items.iter().map(ReferenceDocument::from_synthetic));
    let cases = [
        query("xm5"),
        query("00XM"),
        query("1000XM5"),
        query("book"),
        query("ABCD"),
        Query {
            query_type: QueryType::PrefixAll,
            ..query("XM5 ソニー")
        },
        Query {
            query_type: QueryType::PrefixNone,
            ..query("XM5")
        },
        Query {
            match_all_terms: true,
            ..query("ソニー XM5")
        },
        Query {
            typo_tolerance: TypoToleranceMode::True,
            min_word_size_for_1_typo: Some(3),
            ..query("1000")
        },
        Query {
            typo_tolerance: TypoToleranceMode::Strict,
            ..query("1000XM5")
        },
        Query {
            disable_typo_tolerance_on_attributes: vec!["brand_name".to_owned()],
            typo_tolerance: TypoToleranceMode::True,
            ..query("1000")
        },
        Query {
            restrict_searchable_attributes: Some(vec!["description".to_owned()]),
            ..query("XM5")
        },
        Query {
            filter: BTreeMap::from([("category_id".to_owned(), FilterPredicate::In(vec![10, 50]))]),
            ..query("xm5")
        },
    ];
    for case in cases {
        let mut q = Query {
            limit: items.len(),
            candidate_limit: items.len(),
            facets: vec!["category_id".to_owned(), "brand_id".to_owned()],
            ..case
        };
        assert_agreement(&q, &index.search(&q)?, &reference.search(&q)?);
        q.explain = false;
        assert_agreement(&q, &index.search(&q)?, &reference.search(&q)?);
    }
    Ok(())
}
