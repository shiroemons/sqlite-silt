#![forbid(unsafe_code)]
//! Tests that a schema which does not fit its source or itself is refused or gives a warning, and that
//! one which works still builds.

use std::error::Error;
use std::path::PathBuf;
use std::sync::atomic::{AtomicU32, Ordering};

use rusqlite::Connection;
use silt_builder::{BuildSchema, CompiledIndex, ImportOptions, SchemaConfig, build_from_path};
use silt_engine::{Index, Query};

type TestResult = Result<(), Box<dyn Error>>;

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
