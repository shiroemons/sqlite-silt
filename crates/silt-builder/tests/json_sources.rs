#![forbid(unsafe_code)]
//! Tests sources that are a JSON array of objects, and columns in lists of objects.

use std::collections::BTreeMap;
use std::error::Error;
use std::path::PathBuf;
use std::sync::atomic::{AtomicU32, Ordering};

use serde_json::{Value, json};
use silt_builder::{CompiledIndex, ImportOptions, SchemaConfig, infer_schema_from_path};
use silt_engine::{Index, Query, SearchPolicy, SearchResponse};

type TestResult<T = ()> = Result<T, Box<dyn Error>>;

const SCHEMA: &str = r#"
source.id_column = "id"
tokenizer.preset = "ja_en_default"
fields.stored = ["parts"]

[[fields.text]]
name = "title"
weight = 2.0
store = true

[[fields.text]]
name = "parts.name"
weight = 1.0
store = true

[[fields.facet]]
name = "parts.maker.name"
type = "string[]"

[[fields.facet]]
name = "parts.shelves"
type = "u32[]"

[[fields.hierarchical]]
name = "area"
source = "parts.maker.area"
separator = " > "
"#;

fn rows() -> Value {
    json!([
        {
            "id": 1,
            "title": "Tea set",
            "parts": [
                { "name": "Mac", "maker": { "name": "Kinto", "area": "Japan > Shiga" }, "shelves": [1, 2] },
                { "name": "Book mug", "maker": { "name": "Kinto", "area": "Japan > Shiga" }, "shelves": [2] },
                { "name": "蓋", "maker": { "name": "Hario", "area": "Japan > Tokyo" } }
            ]
        },
        { "id": 2, "title": "Mac Book stand", "parts": [] },
        { "id": 3, "title": "Plate", "parts": [{ "name": null, "maker": { "name": "Hario" } }] },
        { "id": 4, "title": "Mug, \"large\" [1]", "parts": [{ "name": "Lid\n{small}" }] },
        { "id": 5, "title": ["Blue bowl", "Red bowl"], "parts": { "name": "Rim" } }
    ])
}

struct TempFile(PathBuf);

impl TempFile {
    fn new(extension: &str) -> Self {
        static COUNT: AtomicU32 = AtomicU32::new(0);
        let name = format!(
            "silt_json_sources_{}_{}.{extension}",
            std::process::id(),
            COUNT.fetch_add(1, Ordering::Relaxed)
        );
        Self(std::env::temp_dir().join(name))
    }

    fn with(extension: &str, content: &str) -> std::io::Result<Self> {
        let file = Self::new(extension);
        std::fs::write(&file.0, content)?;
        Ok(file)
    }
}

impl Drop for TempFile {
    fn drop(&mut self) {
        let _ = std::fs::remove_file(&self.0);
    }
}

fn compile(schema: &str, extension: &str, content: &str) -> TestResult<CompiledIndex> {
    let source = TempFile::with(extension, content)?;
    let config = SchemaConfig::from_toml_str(schema)?;
    let index = CompiledIndex::from_path(&config, &source.0, &ImportOptions::default())?;
    Ok(index)
}

fn index_of(schema: &str) -> TestResult<Index> {
    let compiled = compile(schema, "json", &rows().to_string())?;
    let file = TempFile::new("silt");
    compiled.write(&file.0)?;
    Ok(Index::from_bytes(std::fs::read(&file.0)?)?)
}

fn search(index: &Index, query: &Value) -> TestResult<SearchResponse> {
    Ok(index.search(&Query::from_json_str(&query.to_string())?)?)
}

fn found(index: &Index, query: &Value) -> TestResult<Vec<i64>> {
    let hits = search(index, query)?.hits;
    let mut ids: Vec<i64> = hits.iter().map(|hit| hit.external_id).collect();
    ids.sort_unstable();
    Ok(ids)
}

#[test]
fn a_json_array_makes_the_same_index_as_lines() -> TestResult {
    let rows = rows();
    let objects = rows.as_array().ok_or("no array")?;
    let lines: Vec<String> = objects.iter().map(Value::to_string).collect();
    let written = |extension: &str, content: &str| -> TestResult<Vec<u8>> {
        let compiled = compile(SCHEMA, extension, content)?;
        let warnings = compiled.warnings();
        assert!(warnings.is_empty(), "{warnings:?}");
        let file = TempFile::new("silt");
        compiled.write(&file.0)?;
        Ok(std::fs::read(&file.0)?)
    };
    let expected = written("jsonl", &lines.join("\n"))?;
    let pretty = serde_json::to_string_pretty(&rows)?;
    for content in [
        rows.to_string(),
        format!("\u{feff}{}\r\n", pretty.replace('\n', "\r\n")),
    ] {
        assert!(written("json", &content)? == expected, "{content}");
    }
    Ok(())
}

#[test]
fn a_broken_json_array_tells_where() -> TestResult {
    let error = |content: &str| -> TestResult<String> {
        let error = compile(SCHEMA, "json", content).err().ok_or("no error")?;
        Ok(error.to_string())
    };
    let lines = "{\"id\": 1, \"title\": \"mug\"}\n{\"id\": 2, \"title\": \"cup\"}";
    assert!(error(lines)?.contains(".jsonl"));
    let missing = error(r#"[{"id": 1, "title": "mug"}, {"title": "cup"}]"#)?;
    let expected = "item 2 of the JSON array missing integer id_column `id`";
    assert!(missing.contains(expected), "{missing}");
    Ok(())
}

#[test]
fn values_in_lists_can_be_searched_filtered_and_counted() -> TestResult {
    let index = index_of(SCHEMA)?;
    assert_eq!(found(&index, &json!({ "q": "book mug" }))?, [1, 2, 4]);
    assert_eq!(
        found(&index, &json!({ "q": "book mug", "match_all_terms": true }))?,
        [1]
    );
    assert_eq!(found(&index, &json!({ "q": "蓋" }))?, [1]);
    assert_eq!(found(&index, &json!({ "q": "small" }))?, [4]);
    assert_eq!(found(&index, &json!({ "q": "rim" }))?, [5]);
    // A list of plain texts is no different.
    assert_eq!(found(&index, &json!({ "q": "red bowl" }))?, [5]);

    let hario = json!({ "q": "", "filter": { "parts.maker.name": ["Hario"] } });
    assert_eq!(found(&index, &hario)?, [1, 3]);
    let shelf = json!({ "q": "", "filter": { "parts.shelves": [2] } });
    assert_eq!(found(&index, &shelf)?, [1]);
    let tokyo = json!({ "q": "", "filter": { "area.lvl1": ["Japan > Tokyo"] } });
    assert_eq!(found(&index, &tokyo)?, [1]);

    // A document counts once for each value, no matter how often its list has it.
    let facets = ["parts.maker.name", "parts.shelves"];
    let response = search(&index, &json!({ "q": "", "facets": facets }))?;
    let counts: BTreeMap<String, u64> = (response.facets.into_values().flatten())
        .map(|bucket| {
            let label = bucket.label.unwrap_or_else(|| bucket.value.to_string());
            (label, bucket.count)
        })
        .collect();
    let expected = [("1", 1), ("2", 1), ("Hario", 2), ("Kinto", 1)];
    let expected = expected.map(|(label, count)| (label.to_owned(), count));
    assert_eq!(counts, BTreeMap::from(expected));
    Ok(())
}

#[test]
fn rating_thresholds_count_documents_once_across_integer_arrays() -> TestResult {
    let source = json!([
        {"id": 1, "title": "set", "parts": [{"shelves": [4, 5]}, {"shelves": [4]}]},
        {"id": 2, "title": "set", "parts": [{"shelves": [0, 2]}]},
        {"id": 3, "title": "set", "parts": []},
        {"id": 4, "title": "other", "parts": [{"shelves": [7]}]}
    ]);
    let file = TempFile::new("silt");
    compile(SCHEMA, "json", &source.to_string())?.write(&file.0)?;
    let index = Index::from_bytes(std::fs::read(&file.0)?)?;
    for (q, expected) in [
        ("", vec![3, 3]),
        ("set", vec![2, 2, 1, 1, 1]),
        ("", vec![3, 3, 2, 2, 2, 1, 1]),
        ("", vec![3, 3, 2, 2, 2]),
    ] {
        let spec = json!({"field":"parts.shelves", "max":expected.len()});
        let response = search(&index, &json!({"q": q, "rating_facets": [spec]}))?;
        let buckets = response
            .rating_facets
            .get("parts.shelves")
            .ok_or("missing rating facets")?;
        let counts: Vec<_> = buckets.iter().map(|b| b.count).collect();
        assert_eq!(counts, expected);
    }
    Ok(())
}

/// `Mac` and `Book mug` are two names of document 1, and `Mac Book stand` is one title of document 2.
#[test]
fn no_phrase_goes_on_from_one_value_of_a_list_to_the_next() -> TestResult {
    for store_positions in [true, false] {
        // Without positions, phrases are looked up in the stored texts.
        let index = index_of(&format!("store_positions = {store_positions}\n{SCHEMA}"))?;
        let phrase = |q: &str| json!({ "q": format!("\"{q}\""), "advanced_syntax": true });
        assert_eq!(found(&index, &phrase("mac book"))?, [2]);
        assert_eq!(found(&index, &phrase("book mug"))?, [1]);
        assert_eq!(found(&index, &phrase("red bowl"))?, [5]);
        assert_eq!(found(&index, &phrase("bowl red"))?, [0; 0]);
        // Without positions, no word is split.
        let split = found(
            &index,
            &json!({ "q": "macbook", "typo_tolerance": "strict" }),
        )?;
        assert_eq!(split, if store_positions { vec![2] } else { Vec::new() });
    }
    Ok(())
}

#[test]
fn lists_are_returned_and_highlighted_as_they_are() -> TestResult {
    let index = index_of(SCHEMA)?;
    let query = json!({ "q": "book mug", "highlight": true, "attributes_to_retrieve": ["*"] });
    let response = search(&index, &query)?;
    let hit = (response.hits.iter())
        .find(|hit| hit.external_id == 1)
        .ok_or("document 1 is missing")?;
    let fields = hit.fields.as_ref().ok_or("no fields")?;
    assert_eq!(fields["parts.name"], json!(["Mac", "Book mug", "蓋"]));
    assert_eq!(fields["parts"], rows()[0]["parts"]);
    let marked = serde_json::to_value(&hit.highlight_result)?;
    let name = "<em>Book</em> <em>mug</em>";
    assert_eq!(marked["parts.name"][1]["value"], name, "{marked}");
    assert_eq!(marked["parts"][1]["name"]["value"], name, "{marked}");
    Ok(())
}

#[test]
fn a_column_in_a_list_can_be_returned_by_its_name() -> TestResult {
    let index = index_of(SCHEMA)?;
    let names = json!(["Mac", "Book mug", "蓋"]);
    let query = json!({
        "q": "mug",
        "highlight": true,
        "attributes_to_retrieve": ["parts.name"],
        "attributes_to_snippet": ["parts.name:1"],
        "filter": { "parts.maker.name": ["Kinto"] }
    });
    let query = Query::from_json_str(&query.to_string())?;
    let name = |entry: &str| vec![entry.to_owned()];
    let only_names = SearchPolicy::default().with_allowed_attributes(name("parts.name"));
    let only_names = SearchPolicy {
        allowed_query_attributes: Some(name("parts.maker.name")),
        ..only_names
    };
    for policy in [SearchPolicy::default(), only_names] {
        let response = index.search_with_policy(&query, &policy)?;
        let hit = response.hits.first().ok_or("no hit")?;
        let fields = hit.fields.as_ref().ok_or("no fields")?;
        assert_eq!(fields.keys().collect::<Vec<_>>(), ["parts.name"]);
        assert_eq!(fields["parts.name"], names);
        let marked = serde_json::to_value(&hit.highlight_result)?;
        assert_eq!(marked["parts.name"][1]["value"], "Book <em>mug</em>");
        let snippets = serde_json::to_value(&hit.snippet_result)?;
        assert_eq!(snippets["parts.name"][1]["value"], "…<em>mug</em>");
    }
    Ok(())
}

#[test]
fn invalid_facet_elements_warn_once_per_row_and_keep_valid_values() -> TestResult {
    let schema = r#"
source.id_column = "id"
tokenizer.preset = "ja_en_default"
[[fields.text]]
name = "title"
weight = 1.0
[[fields.facet]]
name = "numbers"
type = "u32[]"
[[fields.facet]]
name = "tags"
type = "string[]"
"#;
    let rows = json!([
        {"id":1, "title":"a", "numbers":[], "tags":null},
        {"id":2, "title":"b", "numbers":[1,"bad",3.5], "tags":["tea",501]},
        {"id":3, "title":"c", "numbers":"[4,invalid,5]", "tags":"[\"tea\",501]"},
        {"id":4, "title":"d"}
    ]);
    let tsv = "id\ttitle\tnumbers\ttags\n1\ta\t[]\t\n2\tb\t1|bad|3.5\t[\"tea\",501]\n3\tc\t4;invalid;5\t[\"tea\",501]\n4\td\t\t\n";
    for compiled in [
        compile(schema, "json", &rows.to_string())?,
        compile(schema, "tsv", tsv)?,
    ] {
        let warnings: Vec<_> = compiled
            .warnings()
            .iter()
            .map(ToString::to_string)
            .collect();
        assert_eq!(
            warnings,
            [
                "the facet `numbers` has invalid u32[] values in 2 rows, first in row 2",
                "the facet `tags` has invalid string[] values in 2 rows, first in row 2",
            ]
        );
        let file = TempFile::new("silt");
        compiled.write(&file.0)?;
        let index = Index::from_bytes(std::fs::read(&file.0)?)?;
        for (number, id) in [(1, 2), (4, 3), (5, 3)] {
            let query = json!({"q":"", "filter":{"numbers":[number], "tags":["tea"]}});
            assert_eq!(found(&index, &query)?, [id]);
        }
    }
    Ok(())
}

#[test]
fn a_list_in_a_facet_with_one_value_gives_a_warning() -> TestResult {
    let warnings = |schema: &str| -> TestResult<Vec<String>> {
        let compiled = compile(schema, "json", &rows().to_string())?;
        Ok(compiled
            .warnings()
            .iter()
            .map(ToString::to_string)
            .collect())
    };
    let one_text = SCHEMA.replace("\"string[]\"", "\"string\"");
    assert_eq!(
        warnings(&one_text)?,
        [
            "the facet `parts.maker.name` is a list in 2 rows, first in row 1, which needs type = \"string[]\""
        ]
    );
    let one_number = SCHEMA.replace("\"u32[]\"", "\"u32\"");
    assert_eq!(
        warnings(&one_number)?,
        [
            "the facet `parts.shelves` is a list in 1 row, first in row 1, which needs type = \"u32[]\""
        ]
    );
    Ok(())
}

#[test]
fn a_schema_can_be_inferred_from_a_json_array() -> TestResult {
    let rows = json!([
        { "id": 1, "title": "Mug", "tags": ["blue"], "price": 980 },
        { "id": 2, "title": "Cup", "tags": [], "price": 1200 }
    ]);
    let source = TempFile::with("json", &rows.to_string())?;
    let toml = infer_schema_from_path(&source.0, &ImportOptions::default())?.render_toml();
    for expected in ["\"title\"", "\"tags\"", "string[]", "\"price\""] {
        assert!(toml.contains(expected), "{expected} is missing in {toml}");
    }
    let compiled = compile(&toml, "json", &rows.to_string())?;
    assert_eq!(compiled.stats().doc_count, 2);
    Ok(())
}
