#![forbid(unsafe_code)]
//! End-to-end tests for optional `StoredDocs` field retrieval (`attributes_to_retrieve`) and
//! Japanese/ASCII match highlighting (`highlight`, custom tags, kana folding, typo matches).

use silt_builder::{SchemaConfig, build_from_jsonl};
use silt_engine::{Index, Query};

const STORED_SCHEMA: &str = r#"
[source]
query = "SELECT id, title, brand_name, description, price_yen FROM items"
id_column = "id"

[tokenizer]
preset = "ja_en_default"

[[fields.text]]
name = "title"
weight = 3.0
store = true

[[fields.text]]
name = "brand_name"
weight = 2.0
store = true

[[fields.text]]
name = "description"
weight = 1.0

[[fields.fast]]
name = "price_yen"
type = "i64"

[fields]
stored = ["price_yen"]
"#;

#[test]
fn retrieves_stored_fields_and_highlights_kana_and_typo_matches() -> Result<(), String> {
    let jsonl = concat!(
        r#"{"id":101,"title":"陶器 マグカップ 300ml","brand_name":"ハリオ","description":"電子レンジ対応","price_yen":1800}"#,
        "\n",
        r#"{"id":102,"title":"MacBook Pro 14インチ","brand_name":"Apple","description":"プロ向けノートPC","price_yen":248800}"#,
        "\n",
    );
    let jsonl_path = std::env::temp_dir().join("silt_stored_highlight.jsonl");
    let silt_path = std::env::temp_dir().join("silt_stored_highlight.silt");
    std::fs::write(&jsonl_path, jsonl).map_err(|e| e.to_string())?;

    let cfg = SchemaConfig::from_toml_str(STORED_SCHEMA).map_err(|e| e.to_string())?;
    build_from_jsonl(&cfg, &jsonl_path, &silt_path).map_err(|e| e.to_string())?;

    let idx = Index::open(&silt_path).map_err(|e| e.to_string())?;
    idx.verify_payload().map_err(|e| e.to_string())?;
    assert_eq!(
        idx.info().stored_fields,
        vec!["title", "brand_name", "price_yen"]
    );

    // 1) Default query without attributes_to_retrieve or highlight keeps fields/highlights None.
    let res_plain = idx
        .search(&Query {
            q: "まぐかっぷ".to_owned(),
            ..Query::default()
        })
        .map_err(|e| e.to_string())?;
    let hit_plain = res_plain.hits.first().ok_or("expected hit")?;
    assert!(hit_plain.fields.is_none());
    assert!(hit_plain.highlights.is_none());

    // 2) Kana-folded match + wildcard attribute retrieval + default <em> highlighting.
    let q_kana = Query::from_json_str(
        r#"{
            "q": "まぐかっぷ 陶器",
            "attributes_to_retrieve": ["*"],
            "highlight": true
        }"#,
    )
    .map_err(|e| e.to_string())?;
    let res_kana = idx.search(&q_kana).map_err(|e| e.to_string())?;
    let hit_kana = res_kana.hits.first().ok_or("expected kana hit")?;
    assert_eq!(hit_kana.external_id, 101);
    let fields = hit_kana.fields.as_ref().ok_or("expected stored fields")?;
    assert_eq!(
        fields.get("price_yen").and_then(serde_json::Value::as_i64),
        Some(1800)
    );
    assert!(!fields.contains_key("description")); // store=false

    let hl = hit_kana.highlights.as_ref().ok_or("expected highlights")?;
    assert_eq!(
        hl.get("title").map(String::as_str),
        Some("<em>陶器</em> <em>マグカップ</em> 300ml")
    );

    // 3) Typo match ("mabcook" -> "macbook") + selective attributes_to_retrieve + custom tags.
    let q_typo = Query::from_json_str(
        r#"{
            "q": "mabcook",
            "attributes_to_retrieve": ["title"],
            "highlight": true,
            "highlight_pre_tag": "<mark>",
            "highlight_post_tag": "</mark>"
        }"#,
    )
    .map_err(|e| e.to_string())?;
    let res_typo = idx.search(&q_typo).map_err(|e| e.to_string())?;
    let hit_typo = res_typo.hits.first().ok_or("expected typo hit")?;
    assert_eq!(hit_typo.external_id, 102);
    let typo_fields = hit_typo.fields.as_ref().ok_or("expected title field")?;
    assert_eq!(typo_fields.len(), 1);
    assert!(typo_fields.contains_key("title"));
    let typo_hl = hit_typo
        .highlights
        .as_ref()
        .ok_or("expected typo highlights")?;
    assert_eq!(
        typo_hl.get("title").map(String::as_str),
        Some("<mark>MacBook</mark> Pro 14インチ")
    );

    let _ = std::fs::remove_file(&jsonl_path);
    let _ = std::fs::remove_file(&silt_path);
    Ok(())
}
