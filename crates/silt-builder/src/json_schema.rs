#![forbid(unsafe_code)]
//! JSON Schema of `schema.toml`, with which editors complete and check it.
//!
//! It is derived from the types that `silt build` reads the file with. This module has what those types
//! do not tell: which values their strings can have, and the types of `silt-engine`.

use schemars::generate::SchemaSettings;
use schemars::transform::{Transform, transform_subschemas};
use schemars::{JsonSchema, Schema, SchemaGenerator, json_schema};
use serde::Serialize;
use serde_json::Value;
use silt_engine::{
    BoostNorm, FacetSortOrder, QueryType, RemoveWordsIfNoResults, TypoToleranceMode,
};

use crate::checks::TOKENIZER_PRESETS;
use crate::{SchemaConfig, TypedFieldConfig};

/// Returns the JSON Schema of `schema.toml`.
#[must_use]
pub fn schema_toml() -> Value {
    // Taplo, which many editors use for TOML, reads this version.
    let settings = SchemaSettings::draft07()
        .with(|settings| settings.inline_subschemas = true)
        .with_transform(ForToml);
    settings
        .into_generator()
        .into_root_schema_for::<SchemaConfig>()
        .to_value()
}

/// Removes what has no meaning in TOML: `null`, which optional keys could have, and the names of Rust types.
#[derive(Debug, Clone)]
struct ForToml;

impl Transform for ForToml {
    fn transform(&mut self, schema: &mut Schema) {
        transform_subschemas(self, schema);
        let Some(object) = schema.as_object_mut() else {
            return;
        };
        // These name Rust types such as `uint`, which other programs do not know.
        object.remove("format");
        if object.get("default").is_some_and(Value::is_null) {
            object.remove("default");
        }
        if let Some(Value::Array(types)) = object.get_mut("type") {
            types.retain(|name| name != "null");
            if let [name] = types.as_slice() {
                let name = name.clone();
                object.insert("type".to_owned(), name);
            }
        }
        if let Some(Value::Array(options)) = object.get_mut("anyOf") {
            options.retain(|option| option.get("type").is_none_or(|name| name != "null"));
            if let [Value::Object(option)] = options.as_slice() {
                let option = option.clone();
                object.remove("anyOf");
                for (key, value) in option {
                    object.entry(key).or_insert(value);
                }
            }
        }
    }
}

/// Returns a schema for all of `values`, with the names that they have in a file.
fn one_of<T: Serialize>(values: &[T]) -> Schema {
    json_schema!({ "enum": values })
}

pub(crate) fn tokenizer_preset(_: &mut SchemaGenerator) -> Schema {
    one_of(&TOKENIZER_PRESETS)
}

pub(crate) fn boost_norm(_: &mut SchemaGenerator) -> Schema {
    one_of(&[BoostNorm::Log1p, BoostNorm::Linear])
}

pub(crate) fn facet_sort_order(_: &mut SchemaGenerator) -> Schema {
    one_of(&[FacetSortOrder::Count, FacetSortOrder::Alpha])
}

pub(crate) fn query_type(_: &mut SchemaGenerator) -> Schema {
    one_of(&[
        QueryType::PrefixLast,
        QueryType::PrefixAll,
        QueryType::PrefixNone,
    ])
}

pub(crate) fn remove_words(_: &mut SchemaGenerator) -> Schema {
    one_of(&[
        RemoveWordsIfNoResults::None,
        RemoveWordsIfNoResults::LastWords,
        RemoveWordsIfNoResults::FirstWords,
        RemoveWordsIfNoResults::AllOptional,
    ])
}

pub(crate) fn typo_tolerance(_: &mut SchemaGenerator) -> Schema {
    one_of(&[
        TypoToleranceMode::True,
        TypoToleranceMode::False,
        TypoToleranceMode::Min,
        TypoToleranceMode::Strict,
    ])
}

pub(crate) fn languages(_: &mut SchemaGenerator) -> Schema {
    // One schema for all three types, because Taplo suggests a key once for each schema in `anyOf`.
    json_schema!({ "type": ["boolean", "array", "string"], "items": { "enum": ["en", "ja"] } })
}

pub(crate) fn distinct(_: &mut SchemaGenerator) -> Schema {
    json_schema!({ "type": ["boolean", "integer"], "minimum": 0 })
}

pub(crate) fn rule_action(_: &mut SchemaGenerator) -> Schema {
    json_schema!({
        "anyOf": [
            { "enum": ["none", "exclude"] },
            {
                "type": "object",
                "properties": {
                    "boost": {
                        "description": "Added to the score of the documents.",
                        "type": "number",
                    },
                    "demote": {
                        "description": "Subtracted from the score of the documents.",
                        "type": "number",
                    },
                },
                "additionalProperties": false,
                "minProperties": 1,
                "maxProperties": 1,
            },
        ],
    })
}

pub(crate) fn facet_fields(generator: &mut SchemaGenerator) -> Schema {
    typed_fields(
        generator,
        &["u32", "i64", "u32[]", "i64[]", "string", "string[]"],
    )
}

pub(crate) fn fast_fields(generator: &mut SchemaGenerator) -> Schema {
    typed_fields(generator, &["u32", "i64", "f32", "f64"])
}

fn typed_fields(generator: &mut SchemaGenerator, types: &[&str]) -> Schema {
    let mut field = TypedFieldConfig::json_schema(generator);
    if let Some(kind) = field
        .pointer_mut("/properties/type")
        .and_then(Value::as_object_mut)
    {
        kind.remove("type");
        kind.insert("enum".to_owned(), types.into());
    }
    json_schema!({ "type": "array", "items": field })
}

/// Tells that a schema needs `[[fields.text]]`, which `silt build` only checks after it read the file.
pub(crate) fn require_text(fields: &mut Schema) {
    fields.insert("required".to_owned(), ["text"].as_slice().into());
    if let Some(text) = fields
        .pointer_mut("/properties/text")
        .and_then(Value::as_object_mut)
    {
        text.remove("default");
    }
}

/// Adds the other names of `lat` and `lng`.
pub(crate) fn add_geo_aliases(geo: &mut Schema) {
    let Some(Value::Object(keys)) = geo.get_mut("properties") else {
        return;
    };
    for name in ["lat", "lng"] {
        if let Some(key) = keys.get(name).cloned() {
            keys.insert(format!("{name}_column"), key);
        }
    }
}

#[cfg(test)]
mod tests {
    use std::collections::BTreeSet;
    use std::error::Error;
    use std::fs;
    use std::path::Path;

    use super::*;
    use crate::writer::{parse_facet_field_kind, parse_fast_field_kind};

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

    /// Where the schema describes the table that `silt build` finds below the header.
    const TABLES: [(&str, &str); 16] = [
        ("", ""),
        ("[source]", "/properties/source"),
        ("[tokenizer]", "/properties/tokenizer"),
        ("[ranking]", "/properties/ranking"),
        ("[search]", "/properties/search"),
        ("[[rules]]", "/properties/rules/items"),
        ("[fields]", "/properties/fields"),
        (
            "[[fields.text]]",
            "/properties/fields/properties/text/items",
        ),
        (
            "[[fields.facet]]",
            "/properties/fields/properties/facet/items",
        ),
        (
            "[[fields.fast]]",
            "/properties/fields/properties/fast/items",
        ),
        (
            "[[fields.hierarchical]]",
            "/properties/fields/properties/hierarchical/items",
        ),
        ("[fields.geo]", "/properties/fields/properties/geo"),
        ("[rendering_content]", "/properties/rendering_content"),
        (
            "[rendering_content.facetOrdering]",
            "/properties/rendering_content/properties/facetOrdering",
        ),
        (
            "[rendering_content.facetOrdering.facets]",
            "/properties/rendering_content/properties/facetOrdering/properties/facets",
        ),
        (
            "[rendering_content.facetOrdering.values.brand]",
            "/properties/rendering_content/properties/facetOrdering/properties/values/additionalProperties",
        ),
    ];

    fn strings_at(schema: &Value, pointer: &str) -> Vec<String> {
        let values = schema.pointer(pointer).and_then(Value::as_array);
        let strings = values.into_iter().flatten().filter_map(Value::as_str);
        strings.map(str::to_owned).collect()
    }

    #[test]
    fn the_file_in_the_repository_is_up_to_date() -> TestResult {
        let path = Path::new(env!("CARGO_MANIFEST_DIR")).join("../../schemas/schema.toml.json");
        let file: Value = serde_json::from_str(&fs::read_to_string(path)?)?;
        assert!(file == schema_toml(), "run `just json-schema`");
        Ok(())
    }

    #[test]
    fn every_table_has_the_keys_that_silt_build_reads() -> TestResult {
        let schema = schema_toml();
        for (header, pointer) in TABLES {
            let Err(error) = SchemaConfig::from_toml_str(&format!("{header}\nzz = 1")) else {
                return Err(format!("no error for an unknown key in `{header}`").into());
            };
            let message = error.to_string();
            let (_, names) = message
                .split_once("unknown field `zz`, expected ")
                .ok_or_else(|| format!("{header}: {message}"))?;
            let names = names.lines().next().unwrap_or_default();
            let expected: BTreeSet<&str> = names.split('`').skip(1).step_by(2).collect();

            let table = schema.pointer(pointer).ok_or(pointer)?;
            let keys = table.get("properties").and_then(Value::as_object);
            let keys: BTreeSet<&str> = keys.ok_or(pointer)?.keys().map(String::as_str).collect();
            assert_eq!(keys, expected, "{header}");
            assert_eq!(
                table.get("additionalProperties"),
                Some(&Value::Bool(false)),
                "{header}"
            );
        }
        Ok(())
    }

    #[test]
    fn silt_build_reads_every_value_that_is_suggested() -> TestResult {
        let schema = schema_toml();
        let keys = [
            ("[search]", "/properties/search", "sort_facet_values_by"),
            ("[search]", "/properties/search", "query_type"),
            (
                "[search]",
                "/properties/search",
                "remove_words_if_no_results",
            ),
            ("[search]", "/properties/search", "typo_tolerance"),
            ("[[rules]]", "/properties/rules/items", "action"),
        ];
        for (header, table, key) in keys {
            let direct = format!("{table}/properties/{key}/enum");
            let nested = format!("{table}/properties/{key}/anyOf/0/enum");
            let mut values = strings_at(&schema, &direct);
            values.extend(strings_at(&schema, &nested));
            assert!(values.len() > 1, "{key}");
            for value in values {
                SchemaConfig::from_toml_str(&format!("{MINIMAL}{header}\n{key} = \"{value}\""))?;
            }
        }

        let types = |field: &str| {
            let table = format!("/properties/fields/properties/{field}/items/properties");
            (
                strings_at(&schema, &format!("{table}/type/enum")),
                strings_at(&schema, &format!("{table}/boost_norm/enum")),
            )
        };
        let (facet_types, _) = types("facet");
        assert_eq!(facet_types.len(), 6);
        for kind in facet_types {
            parse_facet_field_kind(&kind, "a")?;
        }
        let (fast_types, norms) = types("fast");
        assert_eq!((fast_types.len(), norms.len()), (4, 2));
        for kind in fast_types {
            parse_fast_field_kind(&kind, "a")?;
        }
        for norm in norms {
            let field =
                format!("[[fields.fast]]\nname = \"a\"\ntype = \"f32\"\nboost_norm = \"{norm}\"");
            SchemaConfig::from_toml_str(&format!("{MINIMAL}{field}"))?;
        }
        Ok(())
    }

    #[test]
    fn nothing_in_it_is_unknown_to_toml() {
        let text = schema_toml().to_string();
        assert!(!text.contains("null"), "{text}");
        assert!(!text.contains("\"format\""), "{text}");
    }
}
