#![forbid(unsafe_code)]
//! Tests that facets with more than 65,535 values are counted and grouped like in a loop over all items,
//! no matter if an item has one value or several.

use std::collections::{BTreeMap, BTreeSet};
use std::error::Error;
use std::fmt::Write as _;

use serde_json::json;
use silt_builder::{SchemaConfig, build_from_jsonl};
use silt_engine::{Index, Query, SearchScratch};

const SCHEMA: &str = r#"
source.id_column = "id"
tokenizer.preset = "ja_en_default"

[[fields.text]]
name = "title"
weight = 1.0

[[fields.facet]]
name = "batch"
type = "u32"

[[fields.facet]]
name = "fifth"
type = "u32"

[[fields.facet]]
name = "serial"
type = "u32"

[[fields.facet]]
name = "tags"
type = "u32[]"
"#;

const ITEMS: u32 = 70_000;

struct Item {
    id: u32,
    batch: u32,
    fifth: u32,
    serial: u32,
    tags: BTreeSet<u32>,
}

type Selection = fn(&Item) -> bool;

fn items() -> impl Iterator<Item = Item> {
    (0..ITEMS).map(|id| Item {
        id,
        batch: id % 50,
        fifth: id % 5,
        // A few values occur twice, so that they all have to be counted.
        serial: id.wrapping_mul(7_919) % 69_000,
        tags: BTreeSet::from([id % 7, id % 68_000, id.wrapping_mul(31) % 68_000]),
    })
}

fn build_index() -> Result<Index, Box<dyn Error>> {
    let mut lines = String::new();
    for item in items() {
        writeln!(
            lines,
            r#"{{"id":{},"title":"item","batch":{},"fifth":{},"serial":{},"tags":{:?}}}"#,
            item.id,
            item.batch,
            item.fifth,
            item.serial,
            item.tags.iter().collect::<Vec<_>>()
        )?;
    }
    let dir = std::env::temp_dir().join(format!("silt_many_facet_values_{}", std::process::id()));
    std::fs::create_dir_all(&dir)?;
    let source = dir.join("items.jsonl");
    let snapshot = dir.join("items.silt");
    std::fs::write(&source, lines)?;
    build_from_jsonl(&SchemaConfig::from_toml_str(SCHEMA)?, &source, &snapshot)?;
    let index = Index::from_bytes(std::fs::read(&snapshot)?)?;
    std::fs::remove_dir_all(&dir)?;
    Ok(index)
}

/// Returns the most frequent values, and the lower ones first among those that are equally frequent.
fn most_frequent(values: impl Iterator<Item = u32>, limit: usize) -> Vec<(i64, u64)> {
    let mut counts = BTreeMap::<u32, u64>::new();
    for value in values {
        let count = counts.entry(value).or_default();
        *count = count.saturating_add(1);
    }
    let mut counts: Vec<_> = counts.into_iter().collect();
    counts.sort_by_key(|&(value, count)| (std::cmp::Reverse(count), value));
    counts.truncate(limit);
    let counts = counts.into_iter();
    counts
        .map(|(value, count)| (i64::from(value), count))
        .collect()
}

#[test]
fn more_than_65_535_values_are_counted_and_grouped_like_in_a_loop() -> Result<(), Box<dyn Error>> {
    const LIMIT: usize = 300;

    let index = build_index()?;
    let mut scratch = SearchScratch::default();
    let selections: [(&str, Selection); 4] = [
        ("batch:7", |item| item.batch == 7),
        ("fifth:3", |item| item.fifth == 3),
        ("batch:7 AND fifth:3", |_| false),
        ("", |_| true),
    ];
    // Columns with a value per document are only built once enough searches would have used them.
    for round in 0..3 {
        for (filters, is_selected) in &selections {
            let selected: Vec<Item> = items().filter(is_selected).collect();
            let label = format!("round {round}, {filters:?}");
            let query = json!({
                "q": "",
                "filters": filters,
                "facets": ["serial", "tags"],
                "facet_limit": LIMIT,
            });
            let query = Query::from_json_str(&query.to_string())?;
            let found = index.search_with_scratch(&query, &mut scratch)?;
            assert_eq!(found.total_hits, u64::try_from(selected.len())?, "{label}");
            let counted = |field: &str| -> Vec<(i64, u64)> {
                let buckets = found.facets.get(field).into_iter().flatten();
                buckets.map(|bucket| (bucket.value, bucket.count)).collect()
            };
            let serials = selected.iter().map(|item| item.serial);
            assert_eq!(counted("serial"), most_frequent(serials, LIMIT), "{label}");
            let tags = selected.iter().flat_map(|item| item.tags.iter().copied());
            assert_eq!(counted("tags"), most_frequent(tags, LIMIT), "{label}");

            // An item with several values belongs to the group of the lowest one.
            let groups: [(&str, BTreeSet<u32>); 2] = [
                ("serial", selected.iter().map(|item| item.serial).collect()),
                (
                    "tags",
                    selected
                        .iter()
                        .filter_map(|item| item.tags.first().copied())
                        .collect(),
                ),
            ];
            for (field, groups) in groups {
                let query = json!({
                    "q": "",
                    "filters": filters,
                    "distinct": 1,
                    "attribute_for_distinct": field,
                });
                let query = Query::from_json_str(&query.to_string())?;
                let found = index.search_with_scratch(&query, &mut scratch)?;
                let groups = u64::try_from(groups.len())?;
                assert_eq!(found.total_hits, groups, "{label}: groups of {field}");
            }
        }
    }
    Ok(())
}
