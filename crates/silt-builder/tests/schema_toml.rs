#![forbid(unsafe_code)]
//! Tests that typing mistakes in a `schema.toml` are found, and that all examples of one are right.

use std::error::Error;
use std::path::{Path, PathBuf};

use serde_json::json;
use silt_builder::{InferredSchema, RankingConfig, SchemaConfig, SchemaTemplate};
use silt_engine::RuleAction;

type TestResult = Result<(), Box<dyn Error>>;

const MINIMAL: &str = r#"
[source]
id_column = "id"

[tokenizer]
preset = "ja_en_default"

[[fields.text]]
name = "title"
weight = 1.0
"#;

fn repository_file(path: &str) -> PathBuf {
    Path::new(env!("CARGO_MANIFEST_DIR"))
        .join("../..")
        .join(path)
}

/// Returns the message for a schema that must not parse.
fn error_of(schema: &str) -> String {
    match SchemaConfig::from_toml_str(schema) {
        Ok(_) => format!("no error for:\n{schema}"),
        Err(err) => err.to_string(),
    }
}

/// Turns every commented-out table and `key = value` into a real one.
fn uncommented(schema: &str) -> String {
    let is_table = |line: &str| line.starts_with('[') && line.ends_with(']');
    let is_value = |line: &str| {
        line.split_once(" = ")
            .is_some_and(|(key, _)| !key.contains([' ', '`']))
    };
    let lines = schema.lines().map(|line| match line.strip_prefix("# ") {
        Some(code) if is_table(code) || is_value(code) => code,
        _ => line,
    });
    lines.collect::<Vec<_>>().join("\n")
}

#[test]
fn unknown_keys_are_refused_in_every_table() {
    let tables = [
        "[source]\nqeury = \"\"",
        "[tokenizer]\nprest = \"\"",
        "[fields]\nstord = []",
        "[[fields.text]]\nwieght = 1.0",
        "[[fields.facet]]\ntpye = \"u32\"",
        "[[fields.fast]]\nboost_nrom = \"linear\"",
        "[[fields.hierarchical]]\nseperator = \"/\"",
        "[fields.geo]\nlatt = \"y\"",
        "[[rules]]\nexternal_id = [1]",
        "[search]\nlimt = 24",
        "[ranking]\nbm25_k = 1.5",
        "[rendering_content]\nfacetOrderin = {}",
        "[rendering_content.facetOrdering]\nfacet = {}",
        "[rendering_content.facetOrdering.facets]\nordr = []",
        "[rendering_content.facetOrdering.values.brand]\nsortRemainingBuy = \"alpha\"",
    ];
    for table in tables {
        let message = error_of(table);
        assert!(message.contains("line 2, column 1"), "{message}");
        assert!(message.contains("unknown field `"), "{message}");
        assert!(message.contains("\ndid you mean `"), "{message}");
    }
}

#[test]
fn errors_name_the_key_that_was_probably_meant() {
    let message = error_of(&format!("kana_infx = false\n{MINIMAL}"));
    assert!(message.contains("line 1, column 1"), "{message}");
    assert!(message.ends_with("did you mean `kana_infix`?"), "{message}");

    let message = error_of(&format!("{MINIMAL}\n[[rules]]\naction = {{ boots = 1.0 }}"));
    assert!(message.ends_with("did you mean `boost`?"), "{message}");

    // Nothing is close to this one, but all keys that exist are listed.
    let message = error_of(&format!("{MINIMAL}\n[[rules]]\ntarget_field = \"brand\""));
    assert!(!message.contains("did you mean"), "{message}");
    assert!(message.contains("`when_query_contains`"), "{message}");
}

#[test]
fn a_top_level_key_below_a_table_is_explained() {
    let message = error_of(&format!("{MINIMAL}\nkana_infix = false\n"));
    assert!(message.contains("line 12, column 1"), "{message}");
    let hint = "`kana_infix` has to be above the first `[...]` line";
    assert!(message.ends_with(hint), "{message}");
}

#[test]
fn dates_in_user_data_become_strings() -> TestResult {
    let schema = format!(
        r#"{MINIMAL}
[[rules]]
user_data = {{ until = 2026-12-31T00:00:00Z, days = [2026-12-24, {{ at = 09:30:00 }}], note = "x" }}
"#
    );
    let config = SchemaConfig::from_toml_str(&schema)?;
    let expected = json!({
        "until": "2026-12-31T00:00:00Z",
        "days": ["2026-12-24", { "at": "09:30:00" }],
        "note": "x",
    });
    let rule = config.rules.first().ok_or("no rule")?;
    assert_eq!(rule.user_data, Some(expected));
    Ok(())
}

#[test]
fn a_parsed_schema_can_be_written_and_read_again() -> TestResult {
    let config = SchemaConfig::from_toml_str(MINIMAL)?;
    let as_json = serde_json::to_string(&config)?;
    let again: SchemaConfig = serde_json::from_str(&as_json)?;
    assert_eq!(serde_json::to_string(&again)?, as_json);
    Ok(())
}

#[test]
fn schemas_of_the_repository_have_no_unknown_keys() -> TestResult {
    for path in [
        "docker/examples/schema.toml",
        "examples/open-data/geonames_jp.schema.toml",
        "examples/open-data/japan_post.schema.toml",
        "examples/sqlite-silt-demo/catalog.schema.toml",
    ] {
        SchemaConfig::from_toml_file(repository_file(path))
            .map_err(|err| format!("{path}: {err}"))?;
    }
    Ok(())
}

#[test]
fn the_reference_in_the_guide_is_right() -> TestResult {
    let guide = std::fs::read_to_string(repository_file("docs/schema-guide.md"))?;
    let blocks: Vec<&str> = guide
        .split("```toml\n")
        .skip(1)
        .filter_map(|rest| rest.split("```").next())
        .collect();
    let [editor_line, substring_example, schema] = blocks.as_slice() else {
        return Err(format!("{} TOML blocks", blocks.len()).into());
    };
    let file = editor_line
        .strip_prefix("#:schema https://raw.githubusercontent.com/shiroemons/sqlite-silt/main/")
        .ok_or("no link to the JSON Schema")?;
    assert!(repository_file(file.trim_end()).is_file(), "{file}");

    let config = SchemaConfig::from_toml_str(&format!("{MINIMAL}{substring_example}"))?;
    let [title, code] = config.fields.text.as_slice() else {
        return Err("expected the example to add one product code column".into());
    };
    assert!(!title.ascii_substring);
    assert_eq!(code.name, "product_code");
    assert!(code.ascii_substring && code.store);
    assert_eq!(
        config.search.disable_typo_tolerance_on_attributes,
        Some(vec![code.name.clone()])
    );

    let config = SchemaConfig::from_toml_str(schema)?;
    let rule = config.rules.first().ok_or("no rule")?;
    assert_eq!(rule.action, RuleAction::Boost(0.5));

    let config = SchemaConfig::from_toml_str(&uncommented(schema))?;
    assert!(!config.kana_infix && config.store_positions);
    assert!(config.fields.geo.is_some() && config.rendering_content.is_some());
    let rule = config.rules.first().ok_or("no rule")?;
    assert!(rule.user_data.is_some() && !rule.contexts.is_empty());
    assert!(config.search.boost.is_some() && config.search.highlight == Some(true));
    assert_eq!(config.ranking, RankingConfig::default());
    Ok(())
}

/// Checks that the first line tells editors where the JSON Schema of this version is.
fn assert_editors_find_the_keys(schema: &str) {
    let file = "schemas/schema.toml.json";
    let line = format!(
        "#:schema https://raw.githubusercontent.com/shiroemons/sqlite-silt/v{}/{file}",
        env!("CARGO_PKG_VERSION")
    );
    assert_eq!(schema.lines().next(), Some(line.as_str()));
    assert!(repository_file(file).is_file());
}

#[test]
fn what_silt_init_writes_is_right() -> TestResult {
    for template in [
        SchemaTemplate::Ec,
        SchemaTemplate::Blog,
        SchemaTemplate::Docs,
    ] {
        assert_editors_find_the_keys(template.render_toml());
        SchemaConfig::from_toml_str(template.render_toml())?;
        SchemaConfig::from_toml_str(&uncommented(template.render_toml()))?;
    }

    let inferred = InferredSchema {
        table_name: "items".to_owned(),
        id_column: "id".to_owned(),
        query: "SELECT id, title, price FROM items".to_owned(),
        delimiter: Some(";".to_owned()),
        sheet: Some("Items".to_owned()),
        text_fields: vec![("title".to_owned(), 1.0)],
        facet_fields: vec![("brand".to_owned(), "string".to_owned())],
        fast_fields: vec![("price".to_owned(), "i64".to_owned())],
        include_stored: true,
        stored_fields: vec!["price".to_owned()],
        live_sqlite_columns: vec!["stock".to_owned()],
        skipped_columns: vec![("image".to_owned(), "a BLOB".to_owned())],
    };
    let schema = inferred.render_toml();
    assert_editors_find_the_keys(&schema);
    assert_eq!(SchemaConfig::from_toml_str(&schema)?.rules.len(), 0);
    let config = SchemaConfig::from_toml_str(&uncommented(&schema))?;
    let rule = config.rules.first().ok_or("no rule")?;
    assert_eq!(rule.action, RuleAction::Boost(0.5));
    assert!(rule.when_query_contains.is_some() && !config.synonyms.is_empty());
    assert_eq!(config.search.limit, Some(24));
    Ok(())
}
