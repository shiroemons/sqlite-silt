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
