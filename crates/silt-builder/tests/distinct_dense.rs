#![forbid(unsafe_code)]
//! Tests that a `distinct` search with many matches returns what a loop over all of them would keep.
//!
//! With more than 32,768 matches, such a search only scores the documents that can be on the page. If it
//! has to count facets as well, it still scores all of them, which gives a second result to compare with.

use std::collections::BTreeMap;
use std::error::Error;
use std::fmt::Write as _;

use serde_json::{Value, json};
use silt_builder::{SchemaConfig, build_from_jsonl};
use silt_engine::{Index, Query, SearchResponse, SearchScratch};

const SCHEMA: &str = r#"
source.id_column = "id"
tokenizer.preset = "ja_en_default"

[[fields.text]]
name = "title"
weight = 2.0

[[fields.text]]
name = "note"
weight = 1.0

[[fields.facet]]
name = "shop"
type = "u32"

[[fields.facet]]
name = "variant_of"
type = "u32"

[[fields.facet]]
name = "color"
type = "u32"

[[fields.facet]]
name = "tags"
type = "u32[]"

[[fields.fast]]
name = "price"
type = "i64"

[[fields.fast]]
name = "sales"
type = "f64"
boost_norm = "log1p"
"#;

const ITEMS: u32 = 40_000;

struct Item {
    title: String,
    note: &'static str,
    shop: u32,
    /// Documents with the same text, one after another.
    variant_of: u32,
    color: u32,
    /// Only some documents have any.
    tags: Vec<u32>,
    price: u32,
}

impl Item {
    fn new(id: u32) -> Self {
        let mixed = id.wrapping_mul(2_654_435_761) >> 12;
        let variant_of = id / 40;
        let repeated = ["item"; 7].into_iter().zip(0..=variant_of % 7);
        let mut words: Vec<String> = repeated.map(|(word, _)| word.to_owned()).collect();
        words.push(format!("kind{:03}", variant_of % 300));
        let note = match mixed % 3 {
            0 => "plain",
            1 => "plain item",
            _ => "plain note for all",
        };
        let tags = [mixed % 900, mixed.wrapping_mul(17) % 900].into_iter();
        Self {
            title: words.join(" "),
            note,
            shop: mixed % 4_000,
            variant_of,
            color: mixed % 6,
            tags: tags.zip(0..id % 3).map(|(tag, _)| tag).collect(),
            price: mixed % 700,
        }
    }

    fn value(&self, field: &str) -> Option<u32> {
        match field {
            "shop" => Some(self.shop),
            "variant_of" => Some(self.variant_of),
            "color" => Some(self.color),
            // A document with several values belongs to the lowest one.
            "tags" => self.tags.iter().min().copied(),
            "price" => Some(self.price),
            _ => None,
        }
    }
}

fn build_index(items: &[Item]) -> Result<Index, Box<dyn Error>> {
    let mut lines = String::new();
    for (id, item) in items.iter().enumerate() {
        let line = json!({
            "id": id, "title": item.title, "note": item.note, "shop": item.shop,
            "variant_of": item.variant_of, "color": item.color, "tags": item.tags,
            "price": item.price, "sales": id % 91,
        });
        writeln!(lines, "{line}")?;
    }
    let dir = std::env::temp_dir().join(format!("silt_distinct_dense_{}", std::process::id()));
    std::fs::create_dir_all(&dir)?;
    let source = dir.join("items.jsonl");
    let snapshot = dir.join("items.silt");
    std::fs::write(&source, lines)?;
    build_from_jsonl(&SchemaConfig::from_toml_str(SCHEMA)?, &source, &snapshot)?;
    let index = Index::from_bytes(std::fs::read(&snapshot)?)?;
    std::fs::remove_dir_all(&dir)?;
    Ok(index)
}

/// Returns `query` with `more` on top.
fn with(query: &Value, more: &Value) -> Result<Query, Box<dyn Error>> {
    let mut query = query.clone();
    let fields = query.as_object_mut().ok_or("not an object")?;
    fields.extend(more.as_object().ok_or("not an object")?.clone());
    Ok(Query::from_json_str(&query.to_string())?)
}

/// Keeps the first `max` of `ranked` per value of `field`, and all without one.
fn first_per_value(items: &[Item], ranked: &[i64], field: &str, max: usize) -> Vec<i64> {
    let mut sizes = BTreeMap::<u32, usize>::new();
    let has_room = |&id: &i64| {
        let item = usize::try_from(id).ok().and_then(|id| items.get(id));
        let Some(value) = item.and_then(|item| item.value(field)) else {
            return true;
        };
        let size = sizes.entry(value).or_default();
        *size = size.saturating_add(1);
        *size <= max
    };
    ranked.iter().copied().filter(has_room).collect()
}

/// Returns the documents of `found` with every bit of their scores.
fn hits(found: &SearchResponse) -> Vec<(i64, u64)> {
    let hits = found.hits.iter();
    hits.map(|hit| (hit.external_id, hit.score.to_bits()))
        .collect()
}

#[test]
fn many_matches_are_grouped_like_in_a_loop() -> Result<(), Box<dyn Error>> {
    let items: Vec<Item> = (0..ITEMS).map(Item::new).collect();
    let index = build_index(&items)?;
    let mut scratch = SearchScratch::default();
    let queries = [
        json!({ "q": "item" }),
        json!({ "q": "item plain" }),
        json!({ "q": "kind item", "query_type": "prefixAll" }),
        json!({ "q": "item", "filters": "price < 650" }),
        json!({ "q": "item plain", "sort": ["price:desc"] }),
        json!({ "q": "item plain", "sort": ["_score:desc", "price:asc"] }),
        json!({ "q": "item plain", "sort": ["_score:asc"] }),
        json!({ "q": "item", "restrict_searchable_attributes": ["title"] }),
        json!({ "q": "item", "boost": { "sales": 0.5 }, "candidate_limit": 0 }),
    ];
    let pages = [(0, 20), (0, 1), (37, 13), (0, 0)];
    let mut shorter = 0_usize;
    for query in &queries {
        // Every match in order, which leaves the groups to this test.
        let all = json!({ "limit": ITEMS, "candidate_limit": 0 });
        let ranked = index.search_with_scratch(&with(query, &all)?, &mut scratch)?;
        let ranked: Vec<i64> = ranked.hits.iter().map(|hit| hit.external_id).collect();
        for field in ["shop", "variant_of", "color", "tags", "price", "unknown"] {
            for max in [1, 3] {
                let want = first_per_value(&items, &ranked, field, max);
                for (offset, limit) in pages {
                    let label = format!("{query}, {max} per {field}, {limit} from {offset}");
                    let page = json!({
                        "distinct": max, "attribute_for_distinct": field, "offset": offset,
                        "limit": limit,
                    });
                    let query = with(query, &page)?;
                    let (found, stats) = index.search_with_stats(&query, &mut scratch)?;
                    assert_eq!(found.total_hits, u64::try_from(want.len())?, "{label}");
                    let ids: Vec<i64> = found.hits.iter().map(|hit| hit.external_id).collect();
                    let on_page = want.iter().skip(offset).take(limit).copied();
                    assert_eq!(ids, on_page.collect::<Vec<_>>(), "{label}");

                    if limit != 20 {
                        continue;
                    }
                    let query = Query {
                        facets: vec!["color".to_owned()],
                        ..query
                    };
                    let (counted, all) = index.search_with_stats(&query, &mut scratch)?;
                    assert_eq!(counted.total_hits, found.total_hits, "{label}, counted");
                    assert_eq!(hits(&counted), hits(&found), "{label}, counted");
                    let is_shorter = stats.docs_scored < all.docs_scored / 2;
                    shorter = shorter.saturating_add(is_shorter.into());
                }
            }
        }
    }
    // Otherwise both results would come from the same code.
    assert!(shorter >= 30, "only {shorter} searches were shorter");
    Ok(())
}
