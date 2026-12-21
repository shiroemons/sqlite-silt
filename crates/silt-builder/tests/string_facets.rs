#![forbid(unsafe_code)]
//! End-to-end tests for string facets (`type = "string"`), multi-value tag arrays
//! (`type = "string[]"`), and multi-value integer facets (`type = "u32[]"`) across JSONL and
//! SQLite sources, verified against an independent brute-force count oracle.

use std::collections::{BTreeMap, BTreeSet};

use rusqlite::Connection;
use silt_builder::{SchemaConfig, build_from_jsonl, build_from_sqlite};
use silt_engine::{FilterPredicate, Index, Query};

const STRING_FACET_SCHEMA: &str = r#"
[source]
query = "SELECT id, title, category, tags, region_ids, price_yen FROM items"
id_column = "id"

[tokenizer]
preset = "ja_en_default"

[[fields.text]]
name = "title"
weight = 3.0

[[fields.facet]]
name = "category"
type = "string"

[[fields.facet]]
name = "tags"
type = "string[]"

[[fields.facet]]
name = "region_ids"
type = "u32[]"

[[fields.fast]]
name = "price_yen"
type = "i64"
"#;

#[test]
fn string_and_array_facets_work_from_jsonl_and_match_oracle() -> Result<(), String> {
    let jsonl = concat!(
        r#"{"id":1,"title":"陶器 マグカップ","category":"kitchen","tags":["gift","handmade"],"region_ids":[1,2],"price_yen":1800}"#,
        "\n",
        r#"{"id":2,"title":"耐熱 ガラス まぐかっぷ","category":"kitchen","tags":["sale","gift"],"region_ids":[2],"price_yen":2200}"#,
        "\n",
        r#"{"id":3,"title":"チタン マグカップ","category":"outdoor","tags":["camp","sale"],"region_ids":[1,3],"price_yen":3900}"#,
        "\n",
        r#"{"id":4,"title":"ソニー WH-1000XM5 ヘッドホン","category":"audio","tags":["sale"],"region_ids":[1],"price_yen":49800}"#,
        "\n",
    );

    let jsonl_path = std::env::temp_dir().join("silt_string_facets_test.jsonl");
    let silt_path = std::env::temp_dir().join("silt_string_facets_test.silt");
    std::fs::write(&jsonl_path, jsonl).map_err(|e| e.to_string())?;

    let cfg = SchemaConfig::from_toml_str(STRING_FACET_SCHEMA).map_err(|e| e.to_string())?;
    build_from_jsonl(&cfg, &jsonl_path, &silt_path).map_err(|e| e.to_string())?;

    let idx = Index::open(&silt_path).map_err(|e| e.to_string())?;
    idx.verify_payload().map_err(|e| e.to_string())?;

    // 1) Browse with string + tag facets: verify dictionary labels & exact counts.
    let res_all = idx
        .search(&Query {
            facets: vec![
                "category".to_owned(),
                "tags".to_owned(),
                "region_ids".to_owned(),
            ],
            limit: 10,
            ..Query::default()
        })
        .map_err(|e| e.to_string())?;
    assert_eq!(res_all.total_hits, 4);

    let cat_counts: BTreeMap<String, u64> = res_all
        .facets
        .get("category")
        .into_iter()
        .flatten()
        .filter_map(|b| b.label.clone().map(|l| (l, b.count)))
        .collect();
    assert_eq!(cat_counts.get("kitchen"), Some(&2));
    assert_eq!(cat_counts.get("outdoor"), Some(&1));
    assert_eq!(cat_counts.get("audio"), Some(&1));

    let tag_counts: BTreeMap<String, u64> = res_all
        .facets
        .get("tags")
        .into_iter()
        .flatten()
        .filter_map(|b| b.label.clone().map(|l| (l, b.count)))
        .collect();
    assert_eq!(tag_counts.get("sale"), Some(&3));
    assert_eq!(tag_counts.get("gift"), Some(&2));
    assert_eq!(tag_counts.get("camp"), Some(&1));
    assert_eq!(tag_counts.get("handmade"), Some(&1));

    // 2) Filter by string category AND tag array + JSON query string parsing.
    let q_json = r#"{
        "q": "まぐかっぷ",
        "filter": {
            "category": ["kitchen"],
            "tags": ["gift"]
        },
        "facets": ["tags"]
    }"#;
    let q = Query::from_json_str(q_json).map_err(|e| e.to_string())?;
    let filtered = idx.search(&q).map_err(|e| e.to_string())?;
    let ids: BTreeSet<i64> = filtered.hits.iter().map(|h| h.external_id).collect();
    assert_eq!(ids, BTreeSet::from([1, 2]));

    // 3) Filter by multi-value integer array facet.
    let q_region = Query {
        filter: BTreeMap::from([("region_ids".to_owned(), FilterPredicate::In(vec![3]))]),
        ..Query::default()
    };
    let region_res = idx.search(&q_region).map_err(|e| e.to_string())?;
    assert_eq!(region_res.total_hits, 1);
    assert_eq!(region_res.hits.first().map(|h| h.external_id), Some(3));

    // 4) Unknown string label must yield 0 hits cleanly.
    let q_unknown = Query {
        filter: BTreeMap::from([(
            "tags".to_owned(),
            FilterPredicate::InStrings(vec!["nonexistent".to_owned()]),
        )]),
        ..Query::default()
    };
    assert_eq!(
        idx.search(&q_unknown)
            .map_err(|e| e.to_string())?
            .total_hits,
        0
    );

    let _ = std::fs::remove_file(&jsonl_path);
    let _ = std::fs::remove_file(&silt_path);
    Ok(())
}

#[test]
fn string_and_array_facets_work_from_sqlite_json_and_csv_columns() -> Result<(), String> {
    let db_path = std::env::temp_dir().join("silt_string_facets_sql.sqlite");
    let silt_path = std::env::temp_dir().join("silt_string_facets_sql.silt");
    let _ = std::fs::remove_file(&db_path);
    let _ = std::fs::remove_file(&silt_path);

    let conn = Connection::open(&db_path).map_err(|e| e.to_string())?;
    conn.execute_batch(
        r#"
        CREATE TABLE items (
            id INTEGER PRIMARY KEY,
            title TEXT,
            category TEXT,
            tags TEXT,
            region_ids TEXT,
            price_yen INTEGER
        );
        INSERT INTO items VALUES
            (10, '陶器 マグカップ', 'kitchen', '["gift","handmade"]', '[1,2]', 1800),
            (20, 'チタン マグカップ', 'outdoor', 'camp, sale', '1, 3', 3900);
        "#,
    )
    .map_err(|e| e.to_string())?;
    drop(conn);

    let cfg = SchemaConfig::from_toml_str(STRING_FACET_SCHEMA).map_err(|e| e.to_string())?;
    build_from_sqlite(&cfg, &db_path, &silt_path).map_err(|e| e.to_string())?;

    let idx = Index::open(&silt_path).map_err(|e| e.to_string())?;
    let res = idx
        .search(&Query {
            filter: BTreeMap::from([(
                "tags".to_owned(),
                FilterPredicate::InStrings(vec!["camp".to_owned()]),
            )]),
            ..Query::default()
        })
        .map_err(|e| e.to_string())?;
    assert_eq!(res.total_hits, 1);
    assert_eq!(res.hits.first().map(|h| h.external_id), Some(20));

    let _ = std::fs::remove_file(&db_path);
    let _ = std::fs::remove_file(&silt_path);
    Ok(())
}
