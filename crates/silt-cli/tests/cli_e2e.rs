#![forbid(unsafe_code)]
//! End-to-end CLI tests for `silt build`, `silt inspect --verify`, and `silt query`.

use std::fs;
use std::path::PathBuf;
use std::process::Command;
use std::time::{SystemTime, UNIX_EPOCH};

use serde_json::Value;

fn temp_path(stem: &str, ext: &str) -> PathBuf {
    let nanos = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map_or(0, |d| d.as_nanos());
    let pid = std::process::id();
    std::env::temp_dir().join(format!("silt_cli_{stem}_{pid}_{nanos}.{ext}"))
}

#[test]
fn cli_build_inspect_and_query_jsonl_roundtrip() {
    let bin = env!("CARGO_BIN_EXE_silt");
    let schema_path = temp_path("schema", "toml");
    let jsonl_path = temp_path("items", "jsonl");
    let index_path = temp_path("catalog", "silt");

    fs::write(
        &schema_path,
        include_str!("../../../docker/examples/schema.toml"),
    )
    .unwrap();
    fs::write(
        &jsonl_path,
        concat!(
            r#"{"id":1001,"title":"美濃焼 陶器 マグカップ 300ml","brand_name":"ハリオ","description":"日本製マグカップ"}"#,
            "\n",
            r#"{"id":1002,"title":"ソニー WH-1000XM5 ワイヤレス ヘッドホン","brand_name":"ソニー","description":"ノイズキャンセリング"}"#,
            "\n"
        ),
    )
    .unwrap();

    // 1. silt build
    let build_out = Command::new(bin)
        .args([
            "build",
            "--config",
            schema_path.to_str().unwrap(),
            "--source",
            jsonl_path.to_str().unwrap(),
            "--out",
            index_path.to_str().unwrap(),
        ])
        .output()
        .unwrap();
    assert!(
        build_out.status.success(),
        "silt build failed: {}",
        String::from_utf8_lossy(&build_out.stderr)
    );
    let build_json: Value = serde_json::from_slice(&build_out.stdout).unwrap();
    assert_eq!(build_json["doc_count"], 2);

    // 2. silt inspect --verify
    let inspect_out = Command::new(bin)
        .args(["inspect", index_path.to_str().unwrap(), "--verify"])
        .output()
        .unwrap();
    assert!(
        inspect_out.status.success(),
        "silt inspect failed: {}",
        String::from_utf8_lossy(&inspect_out.stderr)
    );
    let inspect_json: Value = serde_json::from_slice(&inspect_out.stdout).unwrap();
    assert_eq!(inspect_json["verified"], true);
    assert_eq!(inspect_json["info"]["doc_count"], 2);

    // 3. silt query
    let query_out = Command::new(bin)
        .args([
            "query",
            index_path.to_str().unwrap(),
            r#"{"q":"まぐかっぷ","explain":true}"#,
        ])
        .output()
        .unwrap();
    assert!(
        query_out.status.success(),
        "silt query failed: {}",
        String::from_utf8_lossy(&query_out.stderr)
    );
    let query_json: Value = serde_json::from_slice(&query_out.stdout).unwrap();
    assert_eq!(query_json["total_hits"], 1);
    assert_eq!(query_json["hits"][0]["external_id"], 1001);

    let _ = fs::remove_file(&schema_path);
    let _ = fs::remove_file(&jsonl_path);
    let _ = fs::remove_file(&index_path);
}

#[test]
fn cli_zero_config_build_and_init_for_csv_and_tsv() {
    let bin = env!("CARGO_BIN_EXE_silt");
    let csv_path = temp_path("places", "csv");
    let schema_path = temp_path("places_schema", "toml");
    let index_path = temp_path("places", "silt");

    fs::write(
        &csv_path,
        concat!(
            "name,prefecture,elevation_m\n",
            "富士山 Mount Fuji,静岡県,3776\n",
            "高尾山 Mount Takao,東京都,599\n",
            "筑波山 Mount Tsukuba,茨城県,877\n",
        ),
    )
    .unwrap();

    // 1. silt init --source places.csv --store --out schema.toml
    let init_out = Command::new(bin)
        .args([
            "init",
            "--source",
            csv_path.to_str().unwrap(),
            "--store",
            "--out",
            schema_path.to_str().unwrap(),
            "--force",
        ])
        .output()
        .unwrap();
    assert!(
        init_out.status.success(),
        "silt init failed: {}",
        String::from_utf8_lossy(&init_out.stderr)
    );
    let schema_text = fs::read_to_string(&schema_path).unwrap();
    assert!(schema_text.contains("id_column = \"_row\""));
    assert!(schema_text.contains("store = true"));

    // 2. Zero-config `silt build --source places.csv --store --out places.silt`
    let build_out = Command::new(bin)
        .args([
            "build",
            "--source",
            csv_path.to_str().unwrap(),
            "--store",
            "--out",
            index_path.to_str().unwrap(),
        ])
        .output()
        .unwrap();
    assert!(
        build_out.status.success(),
        "silt build failed: {}",
        String::from_utf8_lossy(&build_out.stderr)
    );
    let build_json: Value = serde_json::from_slice(&build_out.stdout).unwrap();
    assert_eq!(build_json["doc_count"], 3);
    assert_eq!(build_json["format"], "csv");
    assert_eq!(build_json["auto_inferred_schema"], true);

    // 3. Query with stored attributes and highlight
    let query_out = Command::new(bin)
        .args([
            "query",
            index_path.to_str().unwrap(),
            r#"{"q":"富士山","attributes_to_retrieve":["name","elevation_m"],"highlight":true}"#,
        ])
        .output()
        .unwrap();
    assert!(
        query_out.status.success(),
        "silt query failed: {}",
        String::from_utf8_lossy(&query_out.stderr)
    );
    let query_json: Value = serde_json::from_slice(&query_out.stdout).unwrap();
    assert_eq!(query_json["total_hits"], 1);
    assert_eq!(query_json["hits"][0]["fields"]["elevation_m"], 3776);

    let _ = fs::remove_file(&csv_path);
    let _ = fs::remove_file(&schema_path);
    let _ = fs::remove_file(&index_path);
}
