//! Tries every key of `[search]` through one way to search. The tests of all of them share this file.

#![expect(
    clippy::redundant_pub_crate,
    reason = "pub(crate) satisfies rustc unreachable_pub inside a private test module"
)]

use std::error::Error;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU32, Ordering};

use serde_json::Value;
use silt_builder::{SchemaConfig, build_from_jsonl};

pub(crate) type TestResult<T = ()> = Result<T, Box<dyn Error>>;

const SCHEMA: &str = r#"
attribute_for_distinct = "brand"

[source]
id_column = "id"

[tokenizer]
preset = "ja_en_default"

[fields]
stored = ["price"]

[[fields.text]]
name = "title"
weight = 2.0
store = true

[[fields.text]]
name = "body"
weight = 1.0
store = true

[[fields.facet]]
name = "brand"
type = "string"

[[fields.fast]]
name = "price"
type = "i64"
"#;

const ROWS: &str = r#"{"id":1,"title":"blue mug","body":"the green cup","brand":"Kinto","price":10}
{"id":2,"title":"red mug","body":"a present","brand":"Kinto","price":900}
{"id":3,"title":"green mug mug","body":"glass","brand":"Hario","price":40}
{"id":4,"title":"mug","body":"stoneware","brand":"Hario","price":3000}
{"id":5,"title":"yellow mug tree","body":"holds six mugs","brand":"Kinto","price":70}
{"id":6,"title":"blue stoneware plate","body":"goes with the mug","brand":"Arita","price":5}
"#;

/// Every key with a value, another value that opts out of it, and a query whose result depends on it.
///
/// `toml` is the value where TOML writes it in another way than JSON, and `with` what a schema needs
/// besides.
const CASES: &str = r#"[
  {"key": "limit", "value": 2, "other": 20, "query": {"q": "mug"}},
  {"key": "candidate_limit", "value": 3, "other": 0, "with": "limit = 3",
   "query": {"q": "mug", "limit": 5}},
  {"key": "facet_limit", "value": 1, "other": 20, "query": {"q": "mug", "facets": ["brand"]}},
  {"key": "sort_facet_values_by", "value": "alpha", "other": "count",
   "query": {"q": "mug", "facets": ["brand"]}},
  {"key": "attributes_to_retrieve", "value": ["title", "price"], "other": [], "query": {"q": "mug"}},
  {"key": "highlight", "value": true, "other": false, "query": {"q": "mug"}},
  {"key": "attributes_to_highlight", "value": ["title"], "other": ["*"], "with": "highlight = true",
   "query": {"q": "mug", "highlight": true}},
  {"key": "attributes_to_snippet", "value": ["title:1"], "other": [], "query": {"q": "mug"}},
  {"key": "match_all_terms", "value": true, "other": false, "query": {"q": "blue mug"}},
  {"key": "query_type", "value": "prefixNone", "other": "prefixLast", "query": {"q": "stone"}},
  {"key": "remove_words_if_no_results", "value": "lastWords", "other": "none",
   "query": {"q": "blue mug sofa"}},
  {"key": "typo_tolerance", "value": false, "other": true, "query": {"q": "grean"}},
  {"key": "min_word_size_for_1_typo", "value": 6, "other": 4, "query": {"q": "grean"}},
  {"key": "min_word_size_for_2_typos", "value": 12, "other": 8, "query": {"q": "stanewara"}},
  {"key": "disable_typo_tolerance_on_attributes", "value": ["title"], "other": [],
   "query": {"q": "grean"}},
  {"key": "remove_stop_words", "value": ["en"], "other": false,
   "query": {"q": "the mug", "match_all_terms": true}},
  {"key": "ignore_plurals", "value": true, "other": false,
   "query": {"q": "cups", "typo_tolerance": false}},
  {"key": "query_languages", "value": ["ja"], "other": [],
   "query": {"q": "the mug", "match_all_terms": true, "remove_stop_words": true}},
  {"key": "boost", "value": {"price": 1.5}, "toml": "{ price = 1.5 }", "other": {},
   "query": {"q": "mug"}},
  {"key": "relevancy_strictness", "value": 95, "other": 0,
   "query": {"q": "mug", "sort": ["price:asc"]}},
  {"key": "distinct", "value": 1, "other": false, "query": {"q": "mug"}}
]"#;

#[derive(serde::Deserialize)]
struct Case {
    key: String,
    value: Value,
    toml: Option<String>,
    other: Value,
    #[serde(default)]
    with: String,
    query: Value,
}

impl Case {
    /// Returns the lines for `[search]`.
    fn defaults(&self) -> String {
        let toml = (self.toml.clone()).unwrap_or_else(|| self.value.to_string());
        format!("{} = {toml}\n{}", self.key, self.with)
    }

    /// Returns the JSON of the query, with `value` for the key unless it is left out.
    fn query(&self, value: Option<&Value>) -> String {
        let mut query = self.query.clone();
        if let (Some(value), Some(query)) = (value, query.as_object_mut()) {
            query.insert(self.key.clone(), value.clone());
        }
        query.to_string()
    }
}

/// A `.silt` file that is deleted in the end.
pub(crate) struct TempIndex(PathBuf);

impl TempIndex {
    /// Builds an index with `search` in its `[search]`.
    pub(crate) fn with_defaults(search: &str) -> TestResult<Self> {
        static COUNT: AtomicU32 = AtomicU32::new(0);
        let name = format!(
            "silt_search_defaults_{}_{}",
            std::process::id(),
            COUNT.fetch_add(1, Ordering::Relaxed)
        );
        let index = Self(std::env::temp_dir().join(name).with_extension("silt"));
        let rows = index.0.with_extension("jsonl");
        std::fs::write(&rows, ROWS)?;
        let built = SchemaConfig::from_toml_str(&format!("{SCHEMA}\n[search]\n{search}"))
            .and_then(|config| build_from_jsonl(&config, &rows, &index.0));
        std::fs::remove_file(&rows)?;
        built?;
        Ok(index)
    }

    pub(crate) fn path(&self) -> &Path {
        &self.0
    }
}

impl Drop for TempIndex {
    fn drop(&mut self) {
        let _ = std::fs::remove_file(&self.0);
    }
}

/// Checks that `search`, which gets the path of an index and the JSON of a query, uses the defaults of
/// the index for what the query leaves out and for nothing else.
pub(crate) fn check_every_key(
    mut search: impl FnMut(&Path, &str) -> TestResult<Value>,
) -> TestResult {
    let plain = TempIndex::with_defaults("")?;
    let cases: Vec<Case> = serde_json::from_str(CASES)?;
    assert_eq!(cases.len(), 21, "number of keys");
    for case in cases {
        let key = &case.key;
        let index = TempIndex::with_defaults(&case.defaults())?;
        let mut on_plain = |value: Option<&Value>| search(plain.path(), &case.query(value));
        let without = on_plain(None)?;
        let with_value = on_plain(Some(&case.value))?;
        let with_other = on_plain(Some(&case.other))?;
        assert_ne!(without, with_value, "`{key}` changes nothing in this query");

        let mut on_index = |value: Option<&Value>| search(index.path(), &case.query(value));
        assert_eq!(on_index(None)?, with_value, "`{key}` left out");
        assert_eq!(on_index(Some(&case.value))?, with_value, "`{key}` repeated");
        assert_eq!(on_index(Some(&case.other))?, with_other, "`{key}` replaced");
    }
    Ok(())
}
