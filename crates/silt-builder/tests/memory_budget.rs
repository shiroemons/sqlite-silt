#![forbid(unsafe_code)]
//! Tests that searches which share a `MemoryBudget` find the same as all others, or fail because the
//! memory is in use.

use std::error::Error;
use std::fmt::Write as _;
use std::sync::Arc;
use std::time::Duration;

use serde_json::json;
use silt_builder::{SchemaConfig, build_from_jsonl};
use silt_engine::{Index, MemoryBudget, Query, SearchScratch, SiltError};

type TestResult = Result<(), Box<dyn Error>>;

const SCHEMA: &str = r#"
source.id_column = "id"
tokenizer.preset = "ja_en_default"

[[fields.text]]
name = "title"
weight = 1.0

[[fields.facet]]
name = "code"
type = "string"

[[fields.facet]]
name = "batch"
type = "string"

[[fields.facet]]
name = "shelf"
type = "string"

[[fields.fast]]
name = "serial"
type = "i64"
"#;

/// `common` is in all documents, and `ab` is the start of one of 9,000 other words in each. Every `code`
/// and `serial` occurs once. Each batch contains three items and there are only 20 shelves.
fn build_index() -> Result<Index, Box<dyn Error>> {
    let mut items = String::new();
    for id in 0..36_000_u32 {
        let word = id.wrapping_mul(7_919) % 9_000;
        writeln!(
            items,
            r#"{{"id":{id},"title":"common ab{word:04}","code":"c{id}","batch":"b{}","shelf":"s{}","serial":{}}}"#,
            id / 3,
            id % 20,
            u64::from(id) + 1_000_000
        )?;
    }
    let dir = std::env::temp_dir().join(format!("silt_memory_budget_{}", std::process::id()));
    std::fs::create_dir_all(&dir)?;
    let source = dir.join("items.jsonl");
    let snapshot = dir.join("items.silt");
    std::fs::write(&source, items)?;
    build_from_jsonl(&SchemaConfig::from_toml_str(SCHEMA)?, &source, &snapshot)?;
    let index = Index::from_bytes(std::fs::read(&snapshot)?)?;
    std::fs::remove_dir_all(&dir)?;
    Ok(index)
}

fn queries(list: &[serde_json::Value]) -> Result<Vec<Query>, SiltError> {
    list.iter()
        .map(|query| Query::from_json_str(&query.to_string()))
        .collect()
}

#[test]
fn only_searches_that_need_much_memory_wait_for_others() -> TestResult {
    let index = build_index()?;
    let small = queries(&[
        json!({ "q": "" }),
        json!({ "q": "ab0042" }),
        json!({ "q": "common ab00", "facets": ["shelf"] }),
        json!({ "q": "common", "facets": ["code"] }),
        json!({ "q": "common", "facets": ["code"], "facet_query": "c", "sort_facet_values_by": "alpha" }),
        json!({ "q": "common", "distinct": 1, "attribute_for_distinct": "shelf" }),
        json!({ "q": "", "distinct": 2, "attribute_for_distinct": "code" }),
        json!({ "q": "comon", "sort": ["serial:desc"] }),
    ])?;
    let large = queries(&[
        json!({ "q": "a" }),
        json!({ "q": "ab common" }),
        json!({ "q": "common a", "query_type": "prefixAll" }),
        json!({ "q": "a", "typo_tolerance": "strict" }),
        json!({ "q": "a common", "remove_words_if_no_results": "lastWords", "query_type": "prefixAll" }),
        json!({ "q": "common", "facets": ["code"], "facet_limit": 36_000 }),
        json!({ "q": "common", "distinct": 1, "attribute_for_distinct": "serial" }),
        json!({ "q": "", "distinct": 2, "attribute_for_distinct": "batch" }),
    ])?;

    // Nobody waits while there are no others, no matter how little memory they would share.
    let budget = Arc::new(MemoryBudget::new(0, Duration::ZERO));
    let mut scratch = SearchScratch::with_memory_budget(&budget);
    for query in small.iter().chain(&large) {
        let found = index.search_with_scratch(query, &mut scratch)?;
        assert!(found.total_hits > 0, "{query:?}");
        assert_eq!(found, index.search(query)?, "{query:?}");
        // It has given everything back, although the scratch is still there.
        budget.reservation().grow_to(usize::MAX)?;
    }

    let mut others = budget.reservation();
    others.grow_to(2 * MemoryBudget::UNCOUNTED_BYTES)?;
    for query in &small {
        let found = index.search_with_scratch(query, &mut scratch);
        assert_eq!(found.ok(), Some(index.search(query)?), "{query:?}");
    }
    for query in &large {
        let found = index.search_with_scratch(query, &mut scratch);
        assert!(matches!(found, Err(SiltError::Busy)), "{query:?}");
    }
    drop(others);
    for query in &large {
        assert!(index.search_with_scratch(query, &mut scratch).is_ok());
    }
    Ok(())
}
