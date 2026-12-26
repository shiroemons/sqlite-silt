#![forbid(unsafe_code)]
//! Tests that a schema which does not fit its source or itself is refused or gives a warning, and that
//! one which works still builds.

use std::error::Error;
use std::path::PathBuf;
use std::sync::atomic::{AtomicU32, Ordering};

use rusqlite::Connection;
use silt_builder::{BuildSchema, CompiledIndex, ImportOptions, SchemaConfig, build_from_path};
use silt_engine::{Index, Query};

type TestResult<T = ()> = Result<T, Box<dyn Error>>;

/// A schema in which every column has its own name, for [`ROW`].
const SCHEMA: &str = r#"
attribute_for_distinct = "brand"

[source]
query = "SELECT * FROM items"
id_column = "id"

[tokenizer]
preset = "ja_en_default"

[fields]
stored = ["url"]

[[fields.text]]
name = "title"
weight = 2.0

[[fields.text]]
name = "body"
weight = 1.0

[[fields.facet]]
name = "brand"
type = "string"

[[fields.hierarchical]]
name = "area"
columns = ["region", "city"]

[[fields.fast]]
name = "price"
type = "i64"

[[fields.fast]]
name = "stock"
type = "u32"

[[fields.fast]]
name = "rating"
type = "f64"

[fields.geo]
lat = "lat"
lng = "lng"

[rendering_content.facetOrdering.facets]
order = ["brand", "area.lvl0", "price"]

[rendering_content.facetOrdering.values.brand]
order = ["Hario"]

[[rules]]
id = "boost"
external_ids = [1]
action = { boost = 1.0 }

[[rules]]
id = "banner"
user_data = "mugs"
"#;

const ROW: &str = r#"{"id":1,"title":"mug","body":"blue","brand":"Hario","region":"Kanto","city":"Tokyo","price":980,"stock":3,"rating":4.5,"lat":35.6,"lng":139.7,"url":"/1"}"#;

struct TempFile(PathBuf);

impl TempFile {
    fn new(extension: &str) -> Self {
        static COUNT: AtomicU32 = AtomicU32::new(0);
        let name = format!(
            "silt_schema_checks_{}_{}.{extension}",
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

fn compile(schema: &str, source: &TempFile) -> silt_builder::Result<CompiledIndex> {
    let config = SchemaConfig::from_toml_str(schema)?;
    CompiledIndex::from_path(&config, &source.0, &ImportOptions::default())
}

/// Returns the warnings for `schema` and a JSONL file with `rows`.
fn warnings(schema: &str, rows: &str) -> Result<Vec<String>, Box<dyn Error>> {
    let index = compile(schema, &TempFile::with("jsonl", rows)?)?;
    Ok(index.warnings().iter().map(ToString::to_string).collect())
}

/// Returns the message for a `schema` that is wrong for every source.
fn error_of(schema: &str) -> String {
    let config = SchemaConfig::from_toml_str(schema);
    match config.and_then(|config| BuildSchema::from_config(&config)) {
        Ok(_) => format!("no error for:\n{schema}"),
        Err(err) => err.to_string(),
    }
}

#[test]
fn a_schema_that_fits_has_no_warnings() -> TestResult {
    assert_eq!(warnings(SCHEMA, ROW)?, [""; 0]);
    Ok(())
}

#[test]
fn unknown_presets_are_refused() {
    let message = error_of(&SCHEMA.replace("ja_en_default", "ja_en_defalt"));
    assert!(
        message.contains("did you mean `ja_en_default`?"),
        "{message}"
    );
}

#[test]
fn documents_can_only_be_grouped_by_a_facet_or_a_fast_field() -> TestResult {
    let distinct_by = |name: &str| {
        SCHEMA.replace(
            "attribute_for_distinct = \"brand\"",
            &format!("attribute_for_distinct = \"{name}\""),
        )
    };
    for name in ["brand", "area.lvl1", "price"] {
        assert_eq!(warnings(&distinct_by(name), ROW)?, [""; 0], "{name}");
    }

    let message = error_of(&distinct_by("brnad"));
    assert!(message.contains("did you mean `brand`?"), "{message}");
    let message = error_of(&distinct_by("url"));
    assert!(
        message.contains("does not exist (available: brand, area.lvl0"),
        "{message}"
    );
    let message = error_of(&distinct_by("title"));
    assert!(message.contains("is a text field"), "{message}");
    Ok(())
}

#[test]
fn a_source_without_any_column_to_search_in_is_refused() -> TestResult {
    let row = r#"{"id":1,"titel":"mug","brand":"Hario"}"#;
    let source = TempFile::with("jsonl", row)?;
    let message = match compile(SCHEMA, &source) {
        Ok(index) => format!("{index:?}"),
        Err(err) => err.to_string(),
    };
    assert!(
        message.contains("[[fields.text]] has title, body"),
        "{message}"
    );
    assert!(
        message.contains("the first row has brand, id, titel"),
        "{message}"
    );

    // Matches in a column of weight 0 do not count, so another one is still needed.
    let schema = SCHEMA.replace("weight = 1.0", "weight = 0.0");
    let source = TempFile::with("jsonl", r#"{"id":1,"body":"blue"}"#)?;
    assert!(compile(&schema, &source).is_err());
    Ok(())
}

#[test]
fn a_column_that_no_row_has_gives_a_warning() -> TestResult {
    for (column, used_in) in [
        ("title", "[[fields.text]]"),
        ("body", "[[fields.text]]"),
        ("brand", "[[fields.facet]]"),
        ("city", "[[fields.hierarchical]]"),
        ("price", "[[fields.fast]]"),
        ("lng", "[fields.geo]"),
        ("url", "`fields.stored`"),
    ] {
        let row = ROW.replace(&format!("\"{column}\":"), &format!("\"{column}_x\":"));
        let expected = format!("no row has the column `{column}` of {used_in}");
        assert_eq!(warnings(SCHEMA, &row)?, [expected]);
        // One row that has it is enough, even without a value.
        let other = ROW.replace("\"id\":1", "\"id\":2");
        assert_eq!(warnings(SCHEMA, &format!("{row}\n{other}"))?, [""; 0]);
    }
    let without_brand = ROW.replace("\"Hario\"", "null");
    assert_eq!(warnings(SCHEMA, &without_brand)?, [""; 0]);
    Ok(())
}

#[test]
fn a_missing_column_of_weight_0_does_not_stop_the_build() -> TestResult {
    let schema = SCHEMA.replace("weight = 1.0", "weight = 0.0");
    let row = ROW.replace("\"body\"", "\"text\"");
    let expected = "no row has the column `body` of [[fields.text]]";
    assert_eq!(warnings(&schema, &row)?, [expected]);
    Ok(())
}

#[test]
fn an_overflowing_fast_field_cannot_reach_the_index() -> TestResult {
    let schema = SCHEMA.replace("type = \"f64\"", "type = \"f32\"");
    let rows = ROW.replace("4.5", "1e40");
    let source = TempFile::with("jsonl", &rows)?;
    let result = compile(&schema, &source);
    assert!(
        matches!(result, Err(silt_builder::BuildError::InvalidSchema(ref msg)) if msg.contains("rating") && msg.contains("not finite"))
    );
    compile(SCHEMA, &source)?;
    Ok(())
}

#[test]
fn values_that_are_not_numbers_of_the_type_give_a_warning() -> TestResult {
    let rows = |column: &str, value: &str| {
        let good = ROW.replace("\"id\":1", "\"id\":2");
        let start = format!("\"{column}\":");
        let (before, rest) = ROW.split_once(&start).unwrap_or_default();
        let (_, after) = rest.split_once(',').unwrap_or_default();
        let bad = format!("{before}{start}{value},{after}");
        let last = bad.replace("\"id\":1", "\"id\":3");
        format!("{good}\n{bad}\n\n{last}")
    };
    for (column, kind, value) in [
        ("price", "i64", "\"980\""),
        ("price", "i64", "9.8"),
        ("stock", "u32", "-1"),
        ("stock", "u32", "4294967296"),
        ("rating", "f64", "\"good\""),
    ] {
        let expected =
            format!("`{column}` is not a number of type {kind} in 2 rows, first in row 2");
        assert_eq!(
            warnings(SCHEMA, &rows(column, value))?,
            [expected],
            "{value}"
        );
    }
    for (column, value) in [
        ("price", "-5"),
        ("price", "null"),
        ("stock", "4294967295"),
        ("rating", "4"),
    ] {
        assert_eq!(warnings(SCHEMA, &rows(column, value))?, [""; 0], "{value}");
    }
    Ok(())
}

#[test]
fn scalar_facet_checks_distinguish_invalid_values_lists_and_missing_data() -> TestResult {
    let row = |brand| ROW.replace(r#""Hario""#, brand);
    let rows = format!(
        "{}\n{}\n{}\n{}",
        row("null"),
        row("123").replace("\"id\":1", "\"id\":2"),
        row("[1]").replace("\"id\":1", "\"id\":3"),
        ROW.replace("\"id\":1", "\"id\":4")
            .replace(r#""brand":"Hario","#, ""),
    );
    let messages = warnings(SCHEMA, &rows)?;
    assert_eq!(messages.len(), 2);
    assert!(
        messages
            .iter()
            .any(|msg| msg.contains("is a list in 1 row, first in row 3"))
    );
    assert!(
        messages
            .iter()
            .any(|msg| msg.contains("invalid string values in 1 row, first in row 2"))
    );

    let schema = SCHEMA.replace("type = \"string\"", "type = \"i64\"");
    let messages = warnings(&schema, &row("\"123\""))?;
    assert!(
        messages
            .iter()
            .any(|msg| msg.contains("invalid i64 values in 1 row, first in row 1"))
    );
    let csv = "id,title,body,brand,region,city,price,stock,rating,lat,lng,url\n\
               1,mug,blue,,Kanto,Tokyo,980,3,4.5,35.6,139.7,/1\n\
               2,cup,red,bad,Kanto,Tokyo,980,3,4.5,35.6,139.7,/2\n";
    let index = compile(&schema, &TempFile::with("csv", csv)?)?;
    assert!(index.warnings().iter().any(|warning| {
        warning
            .to_string()
            .contains("invalid i64 values in 1 row, first in row 2")
    }));
    Ok(())
}

#[test]
fn numbers_in_csv_and_sqlite_are_checked_too() -> TestResult {
    let header = "id,title,body,brand,region,city,price,stock,rating,lat,lng,url";
    let csv = format!(
        "{header}\n1,mug,blue,Hario,Kanto,Tokyo,980,3,4.5,35.6,139.7,/1\n\
         2,cup,red,Hario,Kanto,Tokyo,,-3,n/a,35.6,139.7,/2\n"
    );
    let index = compile(SCHEMA, &TempFile::with("csv", &csv)?)?;
    let messages: Vec<_> = index.warnings().iter().map(ToString::to_string).collect();
    let expected = [
        "`stock` is not a number of type u32 in 1 row, first in row 2",
        "`rating` is not a number of type f64 in 1 row, first in row 2",
    ];
    assert_eq!(messages, expected);

    let database = TempFile::new("sqlite");
    let connection = Connection::open(&database.0)?;
    connection.execute_batch(
        "CREATE TABLE items AS SELECT 1 AS id, 'mug' AS title, 'blue' AS body, 'Hario' AS brand,
           'Kanto' AS region, 'Tokyo' AS city, 980 AS price, -3 AS stock, 4.5 AS rating,
           35.6 AS lat, 139.7 AS lng, '/1' AS url;",
    )?;
    drop(connection);
    let index = compile(SCHEMA, &database)?;
    let messages: Vec<_> = index.warnings().iter().map(ToString::to_string).collect();
    let expected = "`stock` is not a number of type u32 in 1 row, first in row 1";
    assert_eq!(messages, [expected]);
    Ok(())
}

#[test]
fn facet_orders_with_unknown_names_give_a_warning() -> TestResult {
    let expected = |name: &str| {
        format!("[rendering_content] orders `{name}`, which is neither a facet nor a fast field")
    };
    let schema = SCHEMA.replace("order = [\"brand\",", "order = [\"brnad\",");
    assert_eq!(warnings(&schema, ROW)?, [expected("brnad")]);
    let schema = SCHEMA.replace("facetOrdering.values.brand", "facetOrdering.values.title");
    assert_eq!(warnings(&schema, ROW)?, [expected("title")]);
    Ok(())
}

#[test]
fn a_source_without_rows_gives_only_one_warning() -> TestResult {
    for rows in ["", "\n\n"] {
        assert_eq!(warnings(SCHEMA, rows)?, ["the source has no rows"]);
    }
    let index = compile(
        &SCHEMA.replace("[\"region\", \"city\"]", "[\"region\"]"),
        &TempFile::with(
            "csv",
            "id,title,body,brand,region,price,stock,rating,lat,lng,url\n",
        )?,
    )?;
    assert_eq!(index.stats().doc_count, 0);
    assert_eq!(index.warnings().len(), 1);
    Ok(())
}

#[test]
fn rules_that_share_an_id_or_do_nothing_give_a_warning() -> TestResult {
    let schema = SCHEMA.replace("\"banner\"", "\"boost\"");
    assert_eq!(
        warnings(&schema, ROW)?,
        ["several [[rules]] have the id `boost`"]
    );

    let nothing = |id: &str| {
        format!("the rule `{id}` has neither external_ids nor user_data, so it changes nothing")
    };
    let schema = SCHEMA.replace("external_ids = [1]", "external_ids = []");
    assert_eq!(warnings(&schema, ROW)?, [nothing("boost")]);
    let schema = format!("{SCHEMA}\n[[rules]]\naction = \"exclude\"");
    assert_eq!(warnings(&schema, ROW)?, [nothing("rule-2")]);
    Ok(())
}

#[test]
fn only_weights_of_0_give_a_warning() -> TestResult {
    let schema = SCHEMA
        .replace("weight = 2.0", "weight = 0.0")
        .replace("weight = 1.0", "weight = 0.0");
    let expected = "all [[fields.text]] have the weight 0, so no match counts more";
    assert_eq!(warnings(&schema, ROW)?, [expected]);
    Ok(())
}

#[test]
fn nested_columns_and_row_numbers_are_columns() -> TestResult {
    let schema = r#"
source.id_column = "_row"
tokenizer.preset = "ja_en_default"
fields.stored = ["author.url"]

[[fields.text]]
name = "author.name"
weight = 1.0

[[fields.facet]]
name = "tags.kind"
type = "string"
"#;
    let row = r#"{"author":{"name":"Hario","url":"/1"},"tags.kind":"mug"}"#;
    assert_eq!(warnings(schema, row)?, [""; 0]);

    let source = TempFile::with("jsonl", row)?;
    let out = TempFile::new("silt");
    let config = SchemaConfig::from_toml_str(schema)?;
    build_from_path(&config, &source.0, &ImportOptions::default(), &out.0)?;
    let index = Index::open(&out.0)?;
    let found = index.search(&Query::from_json_str(r#"{"q":"hario"}"#)?)?;
    assert_eq!(found.hits.first().map(|hit| hit.external_id), Some(1));
    Ok(())
}

/// Returns [`SCHEMA`] with stored fields and `search` in its `[search]`.
fn with_search(search: &str) -> String {
    let schema = SCHEMA
        .replace(
            "stored = [\"url\"]",
            "stored = [\"url\", \"author\", \"maker.name\"]",
        )
        .replace("weight = 2.0", "weight = 2.0\nstore = true");
    format!("{schema}\n[search]\n{search}\n")
}

#[test]
fn search_defaults_that_fit_have_no_warnings() -> TestResult {
    let search = r#"
limit = 500
candidate_limit = 500
facet_limit = 1000
highlight = true
attributes_to_retrieve = ["*", "-url", "-maker.name"]
attributes_to_highlight = ["title", "author.name"]
attributes_to_snippet = ["title:10", "author.bio:5"]
min_word_size_for_1_typo = 2
min_word_size_for_2_typos = 3
disable_typo_tolerance_on_attributes = ["body"]
boost = { stock = 1, rating = 0.5 }
distinct = 2
"#;
    let row = ROW.replace(
        r#""url":"/1""#,
        r#""url":"/1","author":{"name":"A"},"maker.name":"B""#,
    );
    assert_eq!(warnings(&with_search(search), &row)?, [""; 0]);
    // Everything in one search still finds something.
    let file = TempFile::new("silt");
    compile(&with_search(search), &TempFile::with("jsonl", &row)?)?.write(&file.0)?;
    let index = Index::open(&file.0)?;
    let response = index.search(&index.query_from_json(r#"{"q":"mug"}"#)?)?;
    assert_eq!(response.hits.len(), 1);
    Ok(())
}

#[test]
fn search_defaults_that_no_search_can_use_are_refused() {
    let stored = "(available: title, url, author, maker.name)";
    for (search, reason) in [
        // Names
        (
            r#"attributes_to_retrieve = ["titel"]"#,
            "did you mean `title`?",
        ),
        (r#"attributes_to_retrieve = ["-price"]"#, stored),
        (r#"attributes_to_retrieve = ["body"]"#, "Add `store = true`"),
        (
            r#"attributes_to_retrieve = ["author.name"]"#,
            "Use `author`",
        ),
        (r#"attributes_to_retrieve = ["maker.name"]"#, "Add `maker`"),
        (
            "highlight = true\nattributes_to_highlight = [\"brand\"]",
            stored,
        ),
        (
            r#"attributes_to_snippet = ["maker.name:10"]"#,
            "Add `maker`",
        ),
        (
            r#"attributes_to_snippet = ["-titel"]"#,
            "did you mean `title`?",
        ),
        (
            r#"disable_typo_tolerance_on_attributes = ["brand"]"#,
            "(available: title, body)",
        ),
        (
            "boost = { brand = 1.0 }",
            "(available: price, stock, rating)",
        ),
        // Values
        ("limit = 501", "its candidate_limit, which is 500"),
        ("candidate_limit = 19", "limit is 20"),
        (
            "attributes_to_highlight = [\"title\"]",
            "`highlight = true`",
        ),
        ("min_word_size_for_1_typo = 1", "below the policy minimum 2"),
        (
            "min_word_size_for_2_typos = 2",
            "below the policy minimum 3",
        ),
        ("relevancy_strictness = 101", "0..=100"),
        ("boost = { price = inf }", "must be finite"),
        ("distinct = { field = \"brand\" }", "attribute_for_distinct"),
    ] {
        let message = error_of(&with_search(search));
        assert!(message.contains(reason), "{search}\n{message}");
        assert!(message.contains("search"), "{search}\n{message}");
    }
}

#[test]
fn candidate_limits_of_0_have_no_limit() {
    let message = error_of(&with_search("limit = 5000\ncandidate_limit = 0"));
    assert!(message.starts_with("no error"), "{message}");
}

#[test]
fn a_default_for_distinct_needs_an_attribute() -> TestResult {
    let ungrouped = |search| with_search(search).replace("attribute_for_distinct = \"brand\"", "");
    let row = ROW.replace(
        r#""url":"/1""#,
        r#""url":"/1","author":"A","maker.name":"B""#,
    );
    let expected = "[search] has distinct, which has no effect without attribute_for_distinct";
    assert_eq!(warnings(&ungrouped("distinct = true"), &row)?, [expected]);
    assert_eq!(warnings(&ungrouped("distinct = false"), &row)?, [""; 0]);
    Ok(())
}

#[test]
fn ranking_values_reach_the_index_within_their_range() -> TestResult {
    let build = |ranking: &str| -> TestResult<Index> {
        let file = TempFile::new("silt");
        let schema = format!("{SCHEMA}\n[ranking]\n{ranking}\n");
        compile(&schema, &TempFile::with("jsonl", ROW)?)?.write(&file.0)?;
        Ok(Index::open(&file.0)?)
    };
    for (ranking, expected) in [
        ("", (1.2, 0.75)),
        ("bm25_k1 = 0", (0.0, 0.75)),
        ("bm25_k1 = 10\nbm25_b = 1", (10.0, 1.0)),
        ("bm25_b = 0.0", (1.2, 0.0)),
    ] {
        let info = build(ranking)?.info();
        let found = (info.bm25_k1, info.bm25_b);
        assert!(found == expected, "{ranking}: {found:?}");
    }
    for (ranking, reason) in [
        (
            "bm25_k1 = 10.1",
            "`bm25_k1` in [ranking] must be from 0 to 10",
        ),
        ("bm25_k1 = -0.1", "`bm25_k1`"),
        ("bm25_k1 = nan", "`bm25_k1`"),
        ("bm25_b = 1.1", "`bm25_b` in [ranking] must be from 0 to 1"),
        ("bm25_b = -inf", "`bm25_b`"),
    ] {
        let error = build(ranking).err().ok_or("no error")?.to_string();
        assert!(error.contains(reason), "{ranking}: {error}");
    }
    Ok(())
}

#[test]
fn synonyms_that_find_nothing_give_a_warning() -> TestResult {
    let with_synonyms = |positions: bool, synonyms: &str| {
        format!("store_positions = {positions}\n{SCHEMA}\n[synonyms]\n{synonyms}\n")
    };
    // `coffee-mug` and `ＴＶ` are one word, unlike a text that changes its script.
    let synonyms = r#"mug = ["cup", "tea cup", "coffee-mug", "マグcup"]
"tea cup" = ["mug", "ＴＶ"]"#;
    let needs_positions = |synonym: &str| {
        format!(
            "the synonym `{synonym}` of `mug` has several words, so it finds nothing without store_positions = true"
        )
    };
    assert_eq!(
        warnings(&with_synonyms(false, synonyms), ROW)?,
        [needs_positions("tea cup"), needs_positions("マグcup")]
    );
    assert_eq!(warnings(&with_synonyms(true, synonyms), ROW)?, [""; 0]);

    let without_words = |text: &str| {
        format!("[synonyms] has `{text}`, which has no letters or digits to search for")
    };
    assert_eq!(
        warnings(&with_synonyms(true, r#""&" = ["and", "!"]"#), ROW)?,
        [without_words("&"), without_words("!")]
    );
    Ok(())
}
