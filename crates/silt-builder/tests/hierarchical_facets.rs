//! Integration tests for hierarchical facets (`[[fields.hierarchical]]`, Algolia nested JSONL,
//! CSV/SQLite/JSONL extraction, `silt init` inference, and metadata validation).

use std::collections::BTreeMap;
use std::error::Error;
use std::fs;
use std::path::{Path, PathBuf};

use rusqlite::Connection;
use silt_builder::{
    BuildSchema, SchemaConfig, build_from_csv, build_from_jsonl, build_from_sqlite,
    infer_schema_from_csv, infer_schema_from_jsonl,
};
use silt_engine::{FilterPredicate, HierarchicalFacetMeta, Index, Query, SiltError};

type TestResult = Result<(), Box<dyn Error>>;

fn unique_tmp_dir(tag: &str) -> Result<PathBuf, Box<dyn Error>> {
    let dir = std::env::temp_dir().join(format!("silt_hier_test_{tag}_{}", std::process::id()));
    let _ = fs::remove_dir_all(&dir);
    fs::create_dir_all(&dir)?;
    Ok(dir)
}

fn facet_counts(resp: &silt_engine::SearchResponse, field: &str) -> BTreeMap<String, u64> {
    resp.facets.get(field).map_or_default(|buckets| {
        buckets
            .iter()
            .filter_map(|b| b.label.clone().map(|l| (l, b.count)))
            .collect()
    })
}

fn assert_area_hierarchy_index(index_path: &Path) -> TestResult {
    let idx = Index::open(index_path)?;
    let info = idx.info();
    assert_eq!(
        info.hierarchical_facets,
        vec![HierarchicalFacetMeta {
            name: "area".to_owned(),
            attributes: vec![
                "area.lvl0".to_owned(),
                "area.lvl1".to_owned(),
                "area.lvl2".to_owned(),
            ],
            separator: " > ".to_owned(),
        }]
    );

    let root_resp = idx.search(&Query {
        facets: vec!["area.lvl0".to_owned()],
        limit: 10,
        attributes_to_retrieve: Some(vec!["*".to_owned()]),
        ..Query::default()
    })?;
    assert_eq!(root_resp.total_hits, 5);
    let lvl0_map = facet_counts(&root_resp, "area.lvl0");
    assert_eq!(lvl0_map.get("関東"), Some(&3));
    assert_eq!(lvl0_map.get("近畿"), Some(&1));

    let mut filter = BTreeMap::new();
    filter.insert(
        "area.lvl1".to_owned(),
        FilterPredicate::InStrings(vec!["関東 > 東京都".to_owned()]),
    );
    let drill_resp = idx.search(&Query {
        filter,
        facets: vec![
            "area.lvl0".to_owned(),
            "area.lvl1".to_owned(),
            "area.lvl2".to_owned(),
        ],
        limit: 10,
        attributes_to_retrieve: Some(vec!["*".to_owned()]),
        ..Query::default()
    })?;
    assert_eq!(drill_resp.total_hits, 2);
    let lvl2_map = facet_counts(&drill_resp, "area.lvl2");
    assert_eq!(lvl2_map.get("関東 > 東京都 > 施設"), Some(&1));
    assert_eq!(lvl2_map.get("関東 > 東京都 > 山"), Some(&1));

    let area_obj = drill_resp
        .hits
        .first()
        .and_then(|h| h.fields.as_ref())
        .and_then(|f| f.get("area"))
        .and_then(serde_json::Value::as_object)
        .ok_or("missing synthesized stored `area` object")?;
    assert_eq!(
        area_obj.get("lvl0").and_then(serde_json::Value::as_str),
        Some("関東")
    );
    assert_eq!(
        area_obj.get("lvl1").and_then(serde_json::Value::as_str),
        Some("関東 > 東京都")
    );
    Ok(())
}

#[test]
fn columns_mode_builds_hierarchical_facets_from_csv_and_sqlite() -> TestResult {
    let dir = unique_tmp_dir("columns")?;
    let csv_path = dir.join("places.csv");
    let db_path = dir.join("places.sqlite");
    let csv_silt = dir.join("places_csv.silt");
    let sql_silt = dir.join("places_sql.silt");

    fs::write(
        &csv_path,
        concat!(
            "id,name,region,prefecture,category\n",
            "1,東京駅,関東,東京都,施設\n",
            "2,高尾山,関東,東京都,山\n",
            "3,鎌倉市,関東,神奈川県,都市\n",
            "4,清水寺,近畿,京都府,施設\n",
            "5,浅草,,東京都,施設\n",
        ),
    )?;

    let conn = Connection::open(&db_path)?;
    conn.execute_batch(
        "CREATE TABLE places (
            id INTEGER PRIMARY KEY,
            name TEXT NOT NULL,
            region TEXT,
            prefecture TEXT,
            category TEXT
        );
        INSERT INTO places VALUES
            (1, '東京駅', '関東', '東京都', '施設'),
            (2, '高尾山', '関東', '東京都', '山'),
            (3, '鎌倉市', '関東', '神奈川県', '都市'),
            (4, '清水寺', '近畿', '京都府', '施設'),
            (5, '浅草', NULL, '東京都', '施設');",
    )?;
    drop(conn);

    let schema_toml = r#"
[source]
query = "SELECT id, name, region, prefecture, category FROM places"
id_column = "id"

[tokenizer]
preset = "ja_en_default"

[[fields.text]]
name = "name"
weight = 3.0
store = true

[[fields.hierarchical]]
name = "area"
columns = ["region", "prefecture", "category"]
separator = " > "
store = true
"#;

    let config = SchemaConfig::from_toml_str(schema_toml)?;
    build_from_csv(&config, &csv_path, &csv_silt)?;
    build_from_sqlite(&config, &db_path, &sql_silt)?;

    assert_area_hierarchy_index(&csv_silt)?;
    assert_area_hierarchy_index(&sql_silt)?;

    let _ = fs::remove_dir_all(&dir);
    Ok(())
}

#[test]
fn source_path_mode_supports_custom_separator_and_multi_paths() -> TestResult {
    let dir = unique_tmp_dir("path_mode")?;
    let jsonl_path = dir.join("catalog.jsonl");
    let silt_path = dir.join("catalog.silt");

    fs::write(
        &jsonl_path,
        concat!(
            r#"{"id":1,"title":"陶器マグカップ","category_paths":["キッチン / 食器 / マグカップ","ギフト / テーブルウェア"]}"#,
            "\n",
            r#"{"id":2,"title":"ドリッパー","category_paths":"キッチン / コーヒー / ドリッパー"}"#,
            "\n",
            r#"{"id":3,"title":"ヘッドホン","category_paths":"家電 / オーディオ"}"#,
            "\n",
        ),
    )?;

    let schema_toml = r#"
[source]
id_column = "id"

[tokenizer]
preset = "ja_en_default"

[[fields.text]]
name = "title"
weight = 3.0
store = true

[[fields.hierarchical]]
name = "categories"
source = "category_paths"
source_separator = "/"
separator = " > "
max_depth = 3
store = true
"#;

    let config = SchemaConfig::from_toml_str(schema_toml)?;
    build_from_jsonl(&config, &jsonl_path, &silt_path)?;

    let idx = Index::open(&silt_path)?;
    let resp = idx.search(&Query {
        facets: vec![
            "categories.lvl0".to_owned(),
            "categories.lvl1".to_owned(),
            "categories.lvl2".to_owned(),
        ],
        limit: 10,
        attributes_to_retrieve: Some(vec!["*".to_owned()]),
        ..Query::default()
    })?;

    let lvl0 = facet_counts(&resp, "categories.lvl0");
    assert_eq!(lvl0.get("キッチン"), Some(&2));
    assert_eq!(lvl0.get("ギフト"), Some(&1));
    assert_eq!(lvl0.get("家電"), Some(&1));

    let lvl2 = facet_counts(&resp, "categories.lvl2");
    assert_eq!(lvl2.get("キッチン > 食器 > マグカップ"), Some(&1));
    assert_eq!(lvl2.get("キッチン > コーヒー > ドリッパー"), Some(&1));

    let cat_lvl0 = resp
        .hits
        .iter()
        .find(|h| h.external_id == 1)
        .and_then(|h| h.fields.as_ref())
        .and_then(|f| f.get("categories"))
        .and_then(|c| c.get("lvl0"))
        .and_then(serde_json::Value::as_array)
        .ok_or("missing multi-path stored categories.lvl0 array")?;
    assert_eq!(cat_lvl0.len(), 2);

    let _ = fs::remove_dir_all(&dir);
    Ok(())
}

#[test]
fn algolia_nested_jsonl_and_csv_lvl_columns_infer_and_build() -> TestResult {
    let dir = unique_tmp_dir("algolia_infer")?;
    let jsonl_path = dir.join("algolia.jsonl");
    let jsonl_silt = dir.join("algolia.silt");
    let csv_path = dir.join("flat_hier.csv");
    let csv_silt = dir.join("flat_hier.silt");

    fs::write(
        &jsonl_path,
        concat!(
            r#"{"id":1,"title":"iPhone 16","categories":{"lvl0":"Electronics","lvl1":"Electronics > Phones","lvl2":"Electronics > Phones > Smartphones"}}"#,
            "\n",
            r#"{"id":2,"title":"MacBook Pro","categories":{"lvl0":"Electronics","lvl1":"Electronics > Computers","lvl2":"Electronics > Computers > Laptops"}}"#,
            "\n",
        ),
    )?;

    let inferred = infer_schema_from_jsonl(&jsonl_path)?.with_stored(true);
    let cfg = SchemaConfig::from_toml_str(&inferred.render_toml())?;
    build_from_jsonl(&cfg, &jsonl_path, &jsonl_silt)?;

    let idx = Index::open(&jsonl_silt)?;
    assert_eq!(
        idx.info().hierarchical_facets,
        vec![HierarchicalFacetMeta {
            name: "categories".to_owned(),
            attributes: vec![
                "categories.lvl0".to_owned(),
                "categories.lvl1".to_owned(),
                "categories.lvl2".to_owned(),
            ],
            separator: " > ".to_owned(),
        }]
    );

    let mut filter = BTreeMap::new();
    filter.insert(
        "categories.lvl1".to_owned(),
        FilterPredicate::InStrings(vec!["Electronics > Phones".to_owned()]),
    );
    let resp = idx.search(&Query {
        filter,
        facets: vec!["categories.lvl2".to_owned()],
        limit: 10,
        ..Query::default()
    })?;
    assert_eq!(resp.total_hits, 1);
    assert_eq!(resp.hits.first().map(|h| h.external_id), Some(1));

    fs::write(
        &csv_path,
        concat!(
            "id,title,categories.lvl0,categories.lvl1\n",
            "1,Mug,Home,Home > Kitchen\n",
            "2,Lamp,Home,Home > Lighting\n",
        ),
    )?;
    let csv_inferred = infer_schema_from_csv(&csv_path)?.with_stored(true);
    let csv_cfg = SchemaConfig::from_toml_str(&csv_inferred.render_toml())?;
    build_from_csv(&csv_cfg, &csv_path, &csv_silt)?;
    let csv_idx = Index::open(&csv_silt)?;
    assert_eq!(csv_idx.info().hierarchical_facets.len(), 1);
    assert_eq!(
        csv_idx
            .info()
            .hierarchical_facets
            .first()
            .map(|h| h.name.as_str()),
        Some("categories")
    );

    let _ = fs::remove_dir_all(&dir);
    Ok(())
}

#[test]
fn rejects_invalid_hierarchical_schema_configurations() -> TestResult {
    let both = r#"
[source]
id_column = "id"
[tokenizer]
preset = "ja_en_default"
[[fields.text]]
name = "title"
weight = 1.0
[[fields.hierarchical]]
name = "cat"
columns = ["a", "b"]
source = "path"
"#;
    assert!(BuildSchema::from_config(&SchemaConfig::from_toml_str(both)?).is_err());

    let neither = r#"
[source]
id_column = "id"
[tokenizer]
preset = "ja_en_default"
[[fields.text]]
name = "title"
weight = 1.0
[[fields.hierarchical]]
name = "cat"
"#;
    assert!(BuildSchema::from_config(&SchemaConfig::from_toml_str(neither)?).is_err());

    let collision = r#"
[source]
id_column = "id"
[tokenizer]
preset = "ja_en_default"
[[fields.text]]
name = "title"
weight = 1.0
[[fields.facet]]
name = "cat.lvl0"
type = "string"
[[fields.hierarchical]]
name = "cat"
columns = ["a", "b"]
"#;
    assert!(BuildSchema::from_config(&SchemaConfig::from_toml_str(collision)?).is_err());

    let valid_toml = r#"
[source]
id_column = "id"
[tokenizer]
preset = "ja_en_default"
[[fields.text]]
name = "title"
weight = 1.0
[[fields.hierarchical]]
name = "cat"
columns = ["a", "b"]
"#;
    let mut bad_schema = BuildSchema::from_config(&SchemaConfig::from_toml_str(valid_toml)?)?;
    bad_schema.hierarchical_facets.push(HierarchicalFacetMeta {
        name: "broken".to_owned(),
        attributes: vec!["nonexistent.lvl0".to_owned()],
        separator: " > ".to_owned(),
    });
    let (bytes, _) = silt_builder::build_to_bytes(&bad_schema, &[])?;
    assert!(matches!(
        Index::from_bytes(bytes),
        Err(SiltError::InvalidFormat(_))
    ));
    Ok(())
}
