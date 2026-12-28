#![forbid(unsafe_code)]
//! End-to-end CLI tests for `silt build`, `silt inspect --verify`, `silt query`, and `silt serve`.

use std::fs;
use std::io::{Read, Write};
use std::net::{TcpListener, TcpStream};
use std::path::PathBuf;
use std::process::{Child, Command, Stdio};
use std::thread;
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

use serde_json::Value;

fn temp_path(stem: &str, ext: &str) -> PathBuf {
    let nanos = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map_or(0, |d| d.as_nanos());
    let pid = std::process::id();
    std::env::temp_dir().join(format!("silt_cli_{stem}_{pid}_{nanos}.{ext}"))
}

fn run_silt_json(bin: &str, args: &[&str]) -> anyhow::Result<Value> {
    let out = Command::new(bin).args(args).output()?;
    anyhow::ensure!(
        out.status.success(),
        "silt {args:?} failed: {}",
        String::from_utf8_lossy(&out.stderr)
    );
    Ok(serde_json::from_slice(&out.stdout)?)
}

#[test]
fn cli_build_inspect_and_query_jsonl_roundtrip() -> anyhow::Result<()> {
    let bin = env!("CARGO_BIN_EXE_silt");
    let schema_path = temp_path("schema", "toml");
    let jsonl_path = temp_path("items", "jsonl");
    let index_path = temp_path("catalog", "silt");

    fs::write(
        &schema_path,
        include_str!("../../../docker/examples/schema.toml"),
    )?;
    fs::write(
        &jsonl_path,
        concat!(
            r#"{"id":1001,"title":"美濃焼 陶器 マグカップ 300ml","brand_name":"ハリオ","description":"日本製マグカップ"}"#,
            "\n",
            r#"{"id":1002,"title":"ソニー WH-1000XM5 ワイヤレス ヘッドホン","brand_name":"ソニー","description":"ノイズキャンセリング"}"#,
            "\n"
        ),
    )?;

    let idx_s = index_path.to_str().unwrap_or("");
    let build_json = run_silt_json(
        bin,
        &[
            "build",
            "--compact",
            "--config",
            schema_path.to_str().unwrap_or(""),
            "--source",
            jsonl_path.to_str().unwrap_or(""),
            "--out",
            idx_s,
        ],
    )?;
    assert_eq!(build_json["doc_count"], 2);
    assert_eq!(build_json["encrypted"], true);
    assert_eq!(build_json["cipher"], "xchacha20-poly1305");
    assert_eq!(build_json["kdf"], "hkdf-sha256");
    let key_file_str = build_json["key_file"].as_str().unwrap_or("").to_owned();
    let key_path = PathBuf::from(&key_file_str);
    assert!(key_path.exists());

    // Raw file must NOT contain plaintext terms on disk.
    let raw_disk_bytes = fs::read(&index_path)?;
    assert!(raw_disk_bytes.starts_with(b"SILTENC\0"));
    assert!(!String::from_utf8_lossy(&raw_disk_bytes).contains("マグカップ"));

    // Querying without key fails cleanly; inspect without key reports envelope metadata.
    let unauthed = Command::new(bin)
        .args(["query", idx_s, r#"{"q":"まぐかっぷ"}"#])
        .output()?;
    assert!(!unauthed.status.success());
    let env_json = run_silt_json(bin, &["inspect", idx_s])?;
    assert_eq!(env_json["encrypted"], true);
    assert_eq!(env_json["envelope"]["cipher"], "xchacha20-poly1305");

    // 2. silt inspect --verify --key-file
    let inspect_json = run_silt_json(
        bin,
        &["inspect", idx_s, "--verify", "--key-file", &key_file_str],
    )?;
    assert_eq!(inspect_json["verified"], true);
    assert_eq!(inspect_json["encrypted"], true);
    assert_eq!(inspect_json["info"]["doc_count"], 2);
    let sections = inspect_json["info"]["sections"]
        .as_array()
        .ok_or_else(|| anyhow::anyhow!("missing sections"))?;
    for kind in ["CompactTermTable", "CompactFastFields"] {
        assert!(sections.iter().any(|section| section["kind"] == kind));
    }

    // 3. silt query --key-file
    let query_json = run_silt_json(
        bin,
        &[
            "query",
            idx_s,
            r#"{"q":"まぐかっぷ","explain":true}"#,
            "--key-file",
            &key_file_str,
        ],
    )?;
    assert_eq!(query_json["total_hits"], 1);
    assert_eq!(query_json["hits"][0]["external_id"], 1001);

    let _ = fs::remove_file(&schema_path);
    let _ = fs::remove_file(&jsonl_path);
    let _ = fs::remove_file(&index_path);
    let _ = fs::remove_file(&key_path);
    Ok(())
}

/// Runs a query and returns the matched external ids in ascending order.
fn query_ids(bin: &str, index: &str, query: &str) -> anyhow::Result<Vec<i64>> {
    let response = run_silt_json(bin, &["query", index, query])?;
    let mut ids: Vec<i64> = response
        .get("hits")
        .and_then(Value::as_array)
        .into_iter()
        .flatten()
        .filter_map(|hit| hit.get("external_id")?.as_i64())
        .collect();
    ids.sort_unstable();
    Ok(ids)
}

#[test]
fn cli_kana_infix_matches_inside_compounds_unless_disabled() -> anyhow::Result<()> {
    let bin = env!("CARGO_BIN_EXE_silt");
    let jsonl_path = temp_path("infix_items", "jsonl");
    let schema_default_path = temp_path("infix_default", "toml");
    let schema_off_path = temp_path("infix_off", "toml");
    let default_path = temp_path("infix_default", "silt");
    let forced_on_path = temp_path("infix_forced_on", "silt");
    let flag_off_path = temp_path("infix_flag_off", "silt");
    let toml_off_path = temp_path("infix_toml_off", "silt");

    fs::write(
        &jsonl_path,
        concat!(
            r#"{"id":101,"title":"陶器 マグカップ 300ml"}"#,
            "\n",
            r#"{"id":102,"title":"耐熱 ガラス まぐかっぷ 350ml"}"#,
            "\n",
            r#"{"id":106,"title":"ソニー ワイヤレスヘッドホン"}"#,
            "\n",
            r#"{"id":111,"title":"有田焼 コーヒーカップ ソーサー付"}"#,
            "\n"
        ),
    )?;
    let schema = concat!(
        "[source]\nid_column = \"id\"\n",
        "[tokenizer]\npreset = \"ja_en_default\"\n",
        "[[fields.text]]\nname = \"title\"\nweight = 1.0\nstore = true\n",
    );
    fs::write(&schema_default_path, schema)?;
    fs::write(&schema_off_path, format!("kana_infix = false\n{schema}"))?;

    let jsonl_s = jsonl_path.to_str().unwrap_or("");
    let build = |schema_path: &PathBuf, out: &PathBuf, extra: &[&str]| {
        let mut args = vec!["build", "--no-encrypt", "--source", jsonl_s];
        args.extend(["--config", schema_path.to_str().unwrap_or("")]);
        args.extend(["--out", out.to_str().unwrap_or("")]);
        args.extend(extra);
        run_silt_json(bin, &args)
    };
    build(&schema_default_path, &default_path, &[])?;
    build(&schema_off_path, &forced_on_path, &["--kana-infix"])?;
    build(&schema_default_path, &flag_off_path, &["--no-kana-infix"])?;
    build(&schema_off_path, &toml_off_path, &[])?;

    for index_path in [&flag_off_path, &toml_off_path] {
        let idx_s = index_path.to_str().unwrap_or("");
        assert_eq!(
            query_ids(bin, idx_s, r#"{"q":"カップ"}"#)?,
            Vec::<i64>::new()
        );
        assert_eq!(query_ids(bin, idx_s, r#"{"q":"まぐかっぷ"}"#)?, [101, 102]);
    }

    for index_path in [&default_path, &forced_on_path] {
        let idx_s = index_path.to_str().unwrap_or("");
        let inspected = run_silt_json(bin, &["inspect", idx_s, "--verify"])?;
        assert_eq!(inspected["verified"], true);

        for (query, expected) in [
            (r#"{"q":"カップ"}"#, vec![101, 102, 111]),
            (r#"{"q":"かっぷ"}"#, vec![101, 102, 111]),
            (r#"{"q":"ｶｯﾌﾟ"}"#, vec![101, 102, 111]),
            (r#"{"q":"ヘッドホン"}"#, vec![106]),
            // One typo inside the compound.
            (r#"{"q":"へっどぽん"}"#, vec![106]),
            // Shorter than the three-character minimum.
            (r#"{"q":"ホン"}"#, vec![]),
        ] {
            assert_eq!(query_ids(bin, idx_s, query)?, expected, "{query}");
        }

        let highlighted =
            run_silt_json(bin, &["query", idx_s, r#"{"q":"カップ","highlight":true}"#])?;
        let titles: Vec<&str> = highlighted["hits"]
            .as_array()
            .into_iter()
            .flatten()
            .filter_map(|hit| hit["highlights"]["title"].as_str())
            .collect();
        assert!(
            titles.contains(&"陶器 マグ<em>カップ</em> 300ml"),
            "{titles:?}"
        );
    }

    for path in [
        &jsonl_path,
        &schema_default_path,
        &schema_off_path,
        &default_path,
        &forced_on_path,
        &flag_off_path,
        &toml_off_path,
    ] {
        let _ = fs::remove_file(path);
    }
    Ok(())
}

#[test]
fn cli_ascii_substrings_are_field_specific_in_an_encrypted_index() -> anyhow::Result<()> {
    let bin = env!("CARGO_BIN_EXE_silt");
    let schema = temp_path("substring", "toml");
    let source = temp_path("substring", "jsonl");
    let index = temp_path("substring", "silt");
    fs::write(
        &schema,
        r#"
source.id_column = "id"
tokenizer.preset = "ja_en_default"

[[fields.text]]
name = "title"
weight = 3.0

[[fields.text]]
name = "product_code"
weight = 1.0
store = true
ascii_substring = true
"#,
    )?;
    fs::write(
        &source,
        r#"{"id":106,"title":"ソニー","product_code":"WH-1000XM5"}
{"id":107,"title":"WH-1000XM5","product_code":"WH-1000XM4"}
{"id":108,"title":"other","product_code":["XABC","XBCD"]}
"#,
    )?;
    let path = index.to_str().unwrap_or("");
    let built = run_silt_json(
        bin,
        &[
            "build",
            "--no-ascii-infix",
            "--config",
            schema.to_str().unwrap_or(""),
            "--source",
            source.to_str().unwrap_or(""),
            "--out",
            path,
        ],
    )?;
    let key = built["key_file"].as_str().unwrap();
    let inspected = run_silt_json(bin, &["inspect", path, "--verify", "--key-file", key])?;
    assert_eq!(inspected["verified"], true);
    assert_eq!(inspected["info"]["has_ascii_infix"], false);
    assert_eq!(inspected["info"]["text_fields"][1]["ascii_substring"], true);
    let query = |json: &str| run_silt_json(bin, &["query", path, json, "--key-file", key]);
    let result = query(r#"{"q":"Ｘｍ５","highlight":true}"#)?;
    assert_eq!(result["total_hits"], 1);
    assert_eq!(result["hits"][0]["external_id"], 106);
    assert_eq!(
        result["hits"][0]["highlights"]["product_code"],
        "WH-1000<em>XM5</em>"
    );
    assert_eq!(query(r#"{"q":"1000"}"#)?["total_hits"], 2);
    assert_eq!(
        query(r#"{"q":"ABCD","typo_tolerance":false}"#)?["total_hits"],
        0
    );
    for file in [
        schema.as_path(),
        source.as_path(),
        index.as_path(),
        std::path::Path::new(key),
    ] {
        fs::remove_file(file)?;
    }
    Ok(())
}

#[test]
fn cli_ascii_infix_matches_inside_words_unless_disabled() -> anyhow::Result<()> {
    let bin = env!("CARGO_BIN_EXE_silt");
    let jsonl_path = temp_path("ascii_items", "jsonl");
    let schema_default_path = temp_path("ascii_default", "toml");
    let schema_off_path = temp_path("ascii_off", "toml");
    let default_path = temp_path("ascii_default", "silt");
    let forced_on_path = temp_path("ascii_forced_on", "silt");
    let flag_off_path = temp_path("ascii_flag_off", "silt");
    let toml_off_path = temp_path("ascii_toml_off", "silt");

    fs::write(
        &jsonl_path,
        concat!(
            r#"{"id":101,"title":"陶器 マグカップ 300ml"}"#,
            "\n",
            r#"{"id":106,"title":"ソニー WH-1000XM5"}"#,
            "\n",
            r#"{"id":108,"title":"MacBook Pro 14インチ M4"}"#,
            "\n",
            r#"{"id":109,"title":"MacBook Air 13インチ M4"}"#,
            "\n"
        ),
    )?;
    let schema = concat!(
        "[source]\nid_column = \"id\"\n",
        "[tokenizer]\npreset = \"ja_en_default\"\n",
        "[[fields.text]]\nname = \"title\"\nweight = 1.0\nstore = true\n",
    );
    fs::write(&schema_default_path, schema)?;
    fs::write(&schema_off_path, format!("ascii_infix = false\n{schema}"))?;

    let jsonl_s = jsonl_path.to_str().unwrap_or("");
    let build = |schema_path: &PathBuf, out: &PathBuf, extra: &[&str]| {
        let mut args = vec!["build", "--no-encrypt", "--source", jsonl_s];
        args.extend(["--config", schema_path.to_str().unwrap_or("")]);
        args.extend(["--out", out.to_str().unwrap_or("")]);
        args.extend(extra);
        run_silt_json(bin, &args)
    };
    build(&schema_default_path, &default_path, &[])?;
    build(&schema_off_path, &forced_on_path, &["--ascii-infix"])?;
    build(&schema_default_path, &flag_off_path, &["--no-ascii-infix"])?;
    build(&schema_off_path, &toml_off_path, &[])?;

    for (index_path, enabled) in [
        (&default_path, true),
        (&forced_on_path, true),
        (&flag_off_path, false),
        (&toml_off_path, false),
    ] {
        let idx_s = index_path.to_str().unwrap_or("");
        let inspected = run_silt_json(bin, &["inspect", idx_s, "--verify"])?;
        assert_eq!(inspected["verified"], true);
        assert_eq!(inspected["info"]["has_ascii_infix"], enabled);
        // The kana setting is independent.
        assert_eq!(inspected["info"]["has_kana_infix"], true);
        assert_eq!(query_ids(bin, idx_s, r#"{"q":"カップ"}"#)?, [101]);

        let inside = if enabled { vec![108, 109] } else { vec![] };
        let behind_hyphen = if enabled { vec![106] } else { vec![] };
        for (query, expected) in [
            (r#"{"q":"book"}"#, inside.clone()),
            (r#"{"q":"BOOK"}"#, inside),
            (r#"{"q":"macb"}"#, vec![108, 109]),
            // Shorter than the four-letter minimum.
            (r#"{"q":"ook"}"#, vec![]),
            // Behind a hyphen, any word with a letter counts.
            (r#"{"q":"1000xm5"}"#, behind_hyphen),
            (r#"{"q":"xm5"}"#, vec![]),
        ] {
            assert_eq!(query_ids(bin, idx_s, query)?, expected, "{query}");
        }
    }

    let default_s = default_path.to_str().unwrap_or("");
    let highlighted = run_silt_json(
        bin,
        &["query", default_s, r#"{"q":"book","highlight":true}"#],
    )?;
    assert_eq!(
        highlighted["hits"][0]["highlights"]["title"],
        "Mac<em>Book</em> Pro 14インチ M4"
    );

    for path in [
        &jsonl_path,
        &schema_default_path,
        &schema_off_path,
        &default_path,
        &forced_on_path,
        &flag_off_path,
        &toml_off_path,
    ] {
        let _ = fs::remove_file(path);
    }
    Ok(())
}

#[test]
fn cli_kanji_infix_matches_inside_compounds_unless_disabled() -> anyhow::Result<()> {
    let bin = env!("CARGO_BIN_EXE_silt");
    let jsonl_path = temp_path("kanji_items", "jsonl");
    let schema_default_path = temp_path("kanji_default", "toml");
    let schema_off_path = temp_path("kanji_off", "toml");
    let default_path = temp_path("kanji_default", "silt");
    let forced_on_path = temp_path("kanji_forced_on", "silt");
    let flag_off_path = temp_path("kanji_flag_off", "silt");
    let toml_off_path = temp_path("kanji_toml_off", "silt");

    fs::write(
        &jsonl_path,
        concat!(
            r#"{"id":101,"title":"イタリアンレザー 本革長財布 二つ折り"}"#,
            "\n",
            r#"{"id":102,"title":"長財布専用 ケース"}"#,
            "\n",
            r#"{"id":103,"title":"財布 マグカップ"}"#,
            "\n"
        ),
    )?;
    let schema = concat!(
        "[source]\nid_column = \"id\"\n",
        "[tokenizer]\npreset = \"ja_en_default\"\n",
        "[[fields.text]]\nname = \"title\"\nweight = 1.0\nstore = true\n",
    );
    fs::write(&schema_default_path, schema)?;
    fs::write(&schema_off_path, format!("kanji_infix = false\n{schema}"))?;

    let jsonl_s = jsonl_path.to_str().unwrap_or("");
    let build = |schema_path: &PathBuf, out: &PathBuf, extra: &[&str]| {
        let mut args = vec!["build", "--no-encrypt", "--source", jsonl_s];
        args.extend(["--config", schema_path.to_str().unwrap_or("")]);
        args.extend(["--out", out.to_str().unwrap_or("")]);
        args.extend(extra);
        run_silt_json(bin, &args)
    };
    build(&schema_default_path, &default_path, &[])?;
    build(&schema_off_path, &forced_on_path, &["--kanji-infix"])?;
    build(&schema_default_path, &flag_off_path, &["--no-kanji-infix"])?;
    build(&schema_off_path, &toml_off_path, &[])?;

    for (index_path, enabled) in [
        (&default_path, true),
        (&forced_on_path, true),
        (&flag_off_path, false),
        (&toml_off_path, false),
    ] {
        let idx_s = index_path.to_str().unwrap_or("");
        let inspected = run_silt_json(bin, &["inspect", idx_s, "--verify"])?;
        assert_eq!(inspected["verified"], true);
        assert_eq!(inspected["info"]["has_kanji_infix"], enabled);
        // The kana setting is independent.
        assert_eq!(inspected["info"]["has_kana_infix"], true);
        assert_eq!(query_ids(bin, idx_s, r#"{"q":"カップ"}"#)?, [103]);

        let or_none = |found: &[i64]| if enabled { found.to_vec() } else { vec![] };
        for (query, expected) in [
            (r#"{"q":"革長財"}"#, or_none(&[101])),
            // Before the last word of the query, even the start of a run counts as inside.
            (
                r#"{"q":"長財布 zzzz","optional_words":["zzzz"],"match_all_terms":true}"#,
                or_none(&[101, 102]),
            ),
            (r#"{"q":"財布"}"#, vec![101, 102, 103]),
        ] {
            assert_eq!(query_ids(bin, idx_s, query)?, expected, "{query}");
        }
    }

    let default_s = default_path.to_str().unwrap_or("");
    let highlighted = run_silt_json(
        bin,
        &["query", default_s, r#"{"q":"革長財","highlight":true}"#],
    )?;
    assert_eq!(
        highlighted["hits"][0]["highlights"]["title"],
        "イタリアンレザー 本<em>革長財</em>布 二つ折り"
    );

    for path in [
        &jsonl_path,
        &schema_default_path,
        &schema_off_path,
        &default_path,
        &forced_on_path,
        &flag_off_path,
        &toml_off_path,
    ] {
        let _ = fs::remove_file(path);
    }
    Ok(())
}

#[test]
fn cli_stored_fields_are_compressed_unless_disabled() -> anyhow::Result<()> {
    let bin = env!("CARGO_BIN_EXE_silt");
    let jsonl_path = temp_path("compress_items", "jsonl");
    let schema_default_path = temp_path("compress_default", "toml");
    let schema_off_path = temp_path("compress_off", "toml");
    let default_path = temp_path("compress_default", "silt");
    let forced_on_path = temp_path("compress_forced_on", "silt");
    let flag_off_path = temp_path("compress_flag_off", "silt");
    let toml_off_path = temp_path("compress_toml_off", "silt");

    let mut items = Vec::new();
    for id in 1..=200 {
        writeln!(
            items,
            "{{\"id\":{id},\"title\":\"陶器 マグカップ {id}ml\"}}"
        )?;
    }
    fs::write(&jsonl_path, items)?;
    let schema = concat!(
        "[source]\nid_column = \"id\"\n",
        "[tokenizer]\npreset = \"ja_en_default\"\n",
        "[[fields.text]]\nname = \"title\"\nweight = 1.0\nstore = true\n",
    );
    fs::write(&schema_default_path, schema)?;
    fs::write(
        &schema_off_path,
        format!("compress_stored = false\n{schema}"),
    )?;

    let jsonl_s = jsonl_path.to_str().unwrap_or("");
    let build = |schema_path: &PathBuf, out: &PathBuf, extra: &[&str]| {
        let mut args = vec!["build", "--no-encrypt", "--source", jsonl_s];
        args.extend(["--config", schema_path.to_str().unwrap_or("")]);
        args.extend(["--out", out.to_str().unwrap_or("")]);
        args.extend(extra);
        run_silt_json(bin, &args)
    };
    build(&schema_default_path, &default_path, &[])?;
    build(&schema_off_path, &forced_on_path, &["--compress-stored"])?;
    build(
        &schema_default_path,
        &flag_off_path,
        &["--no-compress-stored"],
    )?;
    build(&schema_off_path, &toml_off_path, &[])?;

    let compressed = fs::read(&default_path)?;
    let plain = fs::read(&flag_off_path)?;
    assert!(compressed.len() < plain.len());
    assert_eq!(fs::read(&forced_on_path)?, compressed);
    assert_eq!(fs::read(&toml_off_path)?, plain);

    let query = r#"{"q":"マグカップ","limit":200,"attributes_to_retrieve":["*"]}"#;
    let search =
        |path: &PathBuf| run_silt_json(bin, &["query", path.to_str().unwrap_or(""), query]);
    let answer = search(&default_path)?;
    assert_eq!(answer["hits"][0]["fields"]["title"], "陶器 マグカップ 1ml");
    assert_eq!(search(&flag_off_path)?, answer);

    for path in [
        &jsonl_path,
        &schema_default_path,
        &schema_off_path,
        &default_path,
        &forced_on_path,
        &flag_off_path,
        &toml_off_path,
    ] {
        let _ = fs::remove_file(path);
    }
    Ok(())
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

    // 2. Zero-config `silt build --source places.csv --store --passphrase ... --out places.silt` (Argon2id)
    let build_out = Command::new(bin)
        .args([
            "build",
            "--source",
            csv_path.to_str().unwrap(),
            "--store",
            "--passphrase",
            "offline-mobile-passphrase-2026",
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
    assert_eq!(build_json["encrypted"], true);
    assert_eq!(build_json["kdf"], "argon2id");

    // 3. Query with stored attributes and highlight using passphrase
    let query_out = Command::new(bin)
        .args([
            "query",
            index_path.to_str().unwrap(),
            r#"{"q":"富士山","attributes_to_retrieve":["name","elevation_m"],"highlight":true}"#,
            "--passphrase",
            "offline-mobile-passphrase-2026",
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

    // 4. Opt-out `--no-encrypt` writes plaintext `.silt` v1
    let plain_path = temp_path("places_plain", "silt");
    let plain_out = Command::new(bin)
        .args([
            "build",
            "--source",
            csv_path.to_str().unwrap(),
            "--no-encrypt",
            "--out",
            plain_path.to_str().unwrap(),
        ])
        .output()
        .unwrap();
    assert!(plain_out.status.success());
    let plain_json: Value = serde_json::from_slice(&plain_out.stdout).unwrap();
    assert_eq!(plain_json["encrypted"], false);
    assert!(fs::read(&plain_path).unwrap().starts_with(b"SILTIDX\0"));

    let _ = fs::remove_file(&csv_path);
    let _ = fs::remove_file(&schema_path);
    let _ = fs::remove_file(&index_path);
    let _ = fs::remove_file(&plain_path);
}

#[test]
fn sample_keeps_existing_files_when_outputs_collide() -> anyhow::Result<()> {
    let dir = temp_path("sample", "d");
    fs::create_dir(&dir)?;
    let index = dir.join("catalog.silt");
    let database = dir.join("items.sqlite");
    let key = dir.join("catalog.silt.key");
    let sample = |db: &std::path::Path| {
        let mut cmd = Command::new(env!("CARGO_BIN_EXE_silt"));
        cmd.env_remove("SILT_KEY")
            .env_remove("SILT_PASSPHRASE")
            .args(["sample", "--preset", "10", "--encrypt", "--out"])
            .arg(&index)
            .arg("--sqlite")
            .arg(db);
        cmd
    };
    for path in [dir.join("./catalog.silt"), key.clone()] {
        assert!(!sample(&path).output()?.status.success());
        assert_eq!(fs::read_dir(&dir)?.count(), 0);
    }
    let created = sample(&database).output()?;
    assert!(
        created.status.success(),
        "{}",
        String::from_utf8_lossy(&created.stderr)
    );
    let original = (fs::read(&database)?, fs::read(&index)?, fs::read(&key)?);
    assert!(original.0.starts_with(b"SQLite format 3"));
    assert!(original.1.starts_with(b"SILTENC\0"));
    assert!(!sample(&database).output()?.status.success());
    assert!(
        !sample(&key)
            .arg("--key-file")
            .arg(&key)
            .output()?
            .status
            .success()
    );
    assert_eq!(
        (fs::read(&database)?, fs::read(&index)?, fs::read(&key)?),
        original
    );
    assert!(
        sample(&database)
            .arg("--key-file")
            .arg(&key)
            .output()?
            .status
            .success()
    );
    assert_eq!(fs::read(&key)?, original.2);
    fs::remove_file(index)?;
    fs::remove_file(database)?;
    fs::remove_file(key)?;
    fs::remove_dir(dir)?;
    Ok(())
}

#[test]
fn bench_never_encrypts_an_input_or_saves_an_unrecoverable_index() -> anyhow::Result<()> {
    let index = temp_path("bench", "silt");
    let bench = || {
        let mut cmd = Command::new(env!("CARGO_BIN_EXE_silt"));
        cmd.env_remove("SILT_KEY")
            .env_remove("SILT_PASSPHRASE")
            .args(["bench", "--iterations", "1"]);
        cmd
    };
    let generate = || {
        let mut cmd = bench();
        cmd.args(["--preset", "100", "--save-index"]).arg(&index);
        cmd
    };
    assert!(!generate().arg("--encrypt").output()?.status.success());
    assert!(!index.try_exists()?);
    assert!(generate().output()?.status.success());
    let original = fs::read(&index)?;
    for flag in ["--encrypt", "--compare-encrypted"] {
        let out = bench().arg("--index").arg(&index).arg(flag).output()?;
        assert!(!out.status.success());
        assert_eq!(fs::read(&index)?, original);
    }
    let out = bench().arg("--index").arg(&index).output()?;
    assert!(out.status.success());
    let report: Value = serde_json::from_slice(&out.stdout)?;
    assert!(report["preset"].is_null());
    assert_eq!(report["doc_count"], 100);
    assert_eq!(fs::read(&index)?, original);
    fs::remove_file(index)?;
    Ok(())
}

#[test]
fn cli_bench_compare_encrypted_reports_all_three_modes() {
    let bin = env!("CARGO_BIN_EXE_silt");
    let out = Command::new(bin)
        .args([
            "bench",
            "--preset",
            "10k",
            "--iterations",
            "5",
            "--compare-encrypted",
        ])
        .output()
        .unwrap();
    assert!(
        out.status.success(),
        "silt bench --compare-encrypted failed: {}",
        String::from_utf8_lossy(&out.stderr)
    );
    let json: Value = serde_json::from_slice(&out.stdout).unwrap();
    assert_eq!(json["doc_count"], 10_000);
    assert!(json["plaintext_mmap"]["cold_open_ms"].is_number());
    assert_eq!(
        json["encrypted_hkdf_sha256"]["cipher"],
        "xchacha20-poly1305"
    );
    assert_eq!(json["encrypted_hkdf_sha256"]["kdf"], "hkdf-sha256");
    assert!(
        json["encrypted_hkdf_sha256"]["overhead_bytes"]
            .as_u64()
            .unwrap()
            > 0
    );
    assert_eq!(json["encrypted_argon2id"]["kdf"], "argon2id");
    assert!(json["encrypted_argon2id"]["cold_open_ms"].is_number());
}

#[test]
fn cli_query_supports_query_file_stdin_and_bom_crlf_inputs() -> anyhow::Result<()> {
    let bin = env!("CARGO_BIN_EXE_silt");
    let schema_path = temp_path("bom_schema", "toml");
    let jsonl_path = temp_path("bom_items", "jsonl");
    let index_path = temp_path("bom_catalog", "silt");
    let query_file_path = temp_path("bom_query", "json");
    let bom_key_path = temp_path("bom_key", "key");

    let schema_crlf = format!(
        "\u{feff}{}",
        include_str!("../../../docker/examples/schema.toml")
            .replace("\r\n", "\n")
            .replace('\n', "\r\n")
    );
    fs::write(&schema_path, schema_crlf)?;
    fs::write(
        &jsonl_path,
        concat!(
            "\u{feff}",
            r#"{"id":2001,"title":"美濃焼 陶器 マグカップ 300ml","brand_name":"ハリオ","description":"日本製マグカップ"}"#,
            "\r\n",
            r#"{"id":2002,"title":"ソニー WH-1000XM5 ワイヤレス ヘッドホン","brand_name":"ソニー","description":"ノイズキャンセリング"}"#,
            "\r\n",
        ),
    )?;
    fs::write(
        &query_file_path,
        "\u{feff}{\"q\":\"まぐかっぷ\",\"limit\":5}\r\n",
    )?;

    let idx_s = index_path.to_str().unwrap_or("");
    let schema_s = schema_path.to_str().unwrap_or("");
    let jsonl_s = jsonl_path.to_str().unwrap_or("");
    let query_file_s = query_file_path.to_str().unwrap_or("");

    let build_json = run_silt_json(
        bin,
        &[
            "build", "--config", schema_s, "--source", jsonl_s, "--out", idx_s,
        ],
    )?;
    assert_eq!(build_json["doc_count"], 2);
    let key_file_str = build_json["key_file"].as_str().unwrap_or("").to_owned();
    let key_path = PathBuf::from(&key_file_str);

    // Save a UTF-8 BOM + CRLF copy of the hex key file (common on Windows editors).
    let raw_key_hex = fs::read_to_string(&key_path)?;
    fs::write(&bom_key_path, format!("\u{feff}{}\r\n", raw_key_hex.trim()))?;
    let bom_key_s = bom_key_path.to_str().unwrap_or("");

    // 1. Query via `--query-file` (BOM + CRLF) and BOM key file.
    let from_file = run_silt_json(
        bin,
        &[
            "query",
            idx_s,
            "--query-file",
            query_file_s,
            "--key-file",
            bom_key_s,
        ],
    )?;
    assert_eq!(from_file["total_hits"], 1);
    assert_eq!(from_file["hits"][0]["external_id"], 2001);

    // 2. Query via stdin (`-`) with UTF-8 BOM + CRLF.
    let mut child = Command::new(bin)
        .args(["query", idx_s, "-", "--key-file", bom_key_s])
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()?;
    if let Some(mut stdin) = child.stdin.take() {
        stdin.write_all("\u{feff}{\"q\":\"wh-1000xm5\"}\r\n".as_bytes())?;
    }
    let stdin_out = child.wait_with_output()?;
    anyhow::ensure!(
        stdin_out.status.success(),
        "silt query via stdin failed: {}",
        String::from_utf8_lossy(&stdin_out.stderr)
    );
    let from_stdin: Value = serde_json::from_slice(&stdin_out.stdout)?;
    assert_eq!(from_stdin["total_hits"], 1);
    assert_eq!(from_stdin["hits"][0]["external_id"], 2002);

    // 3. Missing or conflicting query inputs must fail cleanly.
    let missing = Command::new(bin)
        .args(["query", idx_s, "--key-file", bom_key_s])
        .output()?;
    assert!(!missing.status.success());

    let conflict = Command::new(bin)
        .args([
            "query",
            idx_s,
            r#"{"q":"test"}"#,
            "--query-file",
            query_file_s,
            "--key-file",
            bom_key_s,
        ])
        .output()?;
    assert!(!conflict.status.success());

    let _ = fs::remove_file(&schema_path);
    let _ = fs::remove_file(&jsonl_path);
    let _ = fs::remove_file(&index_path);
    let _ = fs::remove_file(&key_path);
    let _ = fs::remove_file(&query_file_path);
    let _ = fs::remove_file(&bom_key_path);
    Ok(())
}

#[test]
fn cli_build_with_an_unusable_key_keeps_the_previous_index() -> anyhow::Result<()> {
    let bin = env!("CARGO_BIN_EXE_silt");
    let jsonl_path = temp_path("unusable_key", "jsonl");
    let index_path = temp_path("unusable_key", "silt");
    let key_path = temp_path("unusable_key_missing", "key");
    fs::write(&jsonl_path, "{\"id\":1,\"title\":\"陶器 マグカップ\"}\n")?;
    fs::write(&index_path, b"previous index")?;

    let out = Command::new(bin)
        .args(["build", "--source"])
        .arg(&jsonl_path)
        .arg("--out")
        .arg(&index_path)
        .arg("--key-file")
        .arg(&key_path)
        .output()?;

    assert!(!out.status.success());
    assert_eq!(fs::read(&index_path)?, b"previous index");
    fs::remove_file(&jsonl_path)?;
    fs::remove_file(&index_path)?;
    Ok(())
}

#[test]
fn cli_build_preserves_inputs_and_rolls_back_new_keys() -> anyhow::Result<()> {
    let dir = temp_path("build_paths", "d");
    fs::create_dir(&dir)?;
    let source = dir.join("items.jsonl");
    let index = dir.join("catalog.silt");
    let key = dir.join("catalog.silt.key");
    let data = "{\"id\":7,\"title\":\"陶器 マグカップ\"}\n";
    fs::write(&source, data)?;
    let build = |dest: &std::path::Path| {
        let mut cmd = Command::new(env!("CARGO_BIN_EXE_silt"));
        cmd.env_remove("SILT_KEY")
            .env_remove("SILT_PASSPHRASE")
            .args(["build", "--source"])
            .arg(&source)
            .arg("--out")
            .arg(dest);
        cmd
    };
    let collision = build(&index)
        .arg("--key-out")
        .arg(dir.join("./catalog.silt"))
        .output()?;
    assert!(!collision.status.success());
    assert!(!index.try_exists()?);
    assert!(
        !build(&source)
            .arg("--no-encrypt")
            .output()?
            .status
            .success()
    );
    assert_eq!(fs::read_to_string(&source)?, data);

    // ディレクトリへの置換は、鍵の作成後に失敗する。
    assert!(
        !build(&dir)
            .arg("--key-out")
            .arg(&key)
            .output()?
            .status
            .success()
    );
    assert!(!key.try_exists()?);
    assert!(build(&index).output()?.status.success());
    let previous = fs::read(&index)?;
    let original_key = fs::read(&key)?;
    let rebuild = build(&index).output()?;
    assert!(!rebuild.status.success());
    assert!(String::from_utf8_lossy(&rebuild.stderr).contains("--key-file"));
    assert_eq!(fs::read(&index)?, previous);
    assert!(
        !build(&key)
            .arg("--key-file")
            .arg(&key)
            .output()?
            .status
            .success()
    );
    assert_eq!(fs::read(&key)?, original_key);
    assert!(
        build(&index)
            .arg("--key-file")
            .arg(&key)
            .output()?
            .status
            .success()
    );
    assert_eq!(fs::read(&key)?, original_key);
    assert_eq!(fs::read_dir(&dir)?.count(), 3);
    fs::remove_file(index)?;
    fs::remove_file(key)?;
    fs::remove_file(source)?;
    fs::remove_dir(dir)?;
    Ok(())
}

#[test]
fn cli_build_writes_only_the_encrypted_index_and_its_key() -> anyhow::Result<()> {
    let bin = env!("CARGO_BIN_EXE_silt");
    let dir = temp_path("encrypted_build", "d");
    fs::create_dir_all(&dir)?;
    let jsonl_path = dir.join("items.jsonl");
    let index_path = dir.join("catalog.silt");
    fs::write(&jsonl_path, "{\"id\":7,\"title\":\"陶器 マグカップ\"}\n")?;
    let index = index_path.to_str().unwrap_or("");

    let source = jsonl_path.to_str().unwrap_or("");
    let built = run_silt_json(bin, &["build", "--source", source, "--out", index])?;
    let key_path = dir.join("catalog.silt.key");
    assert_eq!(built["encrypted"], true);
    assert_eq!(built["cipher"], "xchacha20-poly1305");
    assert_eq!(built["kdf"], "hkdf-sha256");
    assert_eq!(built["key_file"].as_str(), key_path.to_str());
    let file_bytes = fs::metadata(&index_path)?.len();
    assert_eq!(built["file_bytes"], file_bytes);
    let mut names: Vec<_> = fs::read_dir(&dir)?
        .map(|entry| entry.map(|entry| entry.file_name()))
        .collect::<Result<_, _>>()?;
    names.sort();
    assert_eq!(names, ["catalog.silt", "catalog.silt.key", "items.jsonl"]);

    let sealed = run_silt_json(bin, &["inspect", index])?;
    assert_eq!(sealed["encrypted"], true);
    assert_eq!(sealed["envelope"]["file_bytes"], file_bytes);

    let key = key_path.to_str().unwrap_or("");
    let found = run_silt_json(
        bin,
        &["query", index, r#"{"q":"マグカップ"}"#, "--key-file", key],
    )?;
    assert_eq!(found["total_hits"], 1);
    assert_eq!(found["hits"][0]["external_id"], 7);

    let truncated = fs::read(&index_path)?;
    fs::write(
        &index_path,
        truncated
            .get(..truncated.len().saturating_sub(1))
            .unwrap_or(&[]),
    )?;
    let out = Command::new(bin).args(["inspect", index]).output()?;
    assert!(!out.status.success());
    assert!(String::from_utf8_lossy(&out.stderr).contains("size mismatch"));

    fs::remove_dir_all(&dir)?;
    Ok(())
}

#[test]
fn cli_build_check_and_deny_warnings_write_no_files() -> anyhow::Result<()> {
    let bin = env!("CARGO_BIN_EXE_silt");
    let dir = temp_path("check", "dir");
    fs::create_dir(&dir)?;
    let file = |name: &str| dir.join(name).to_string_lossy().into_owned();
    let (schema, good, bad, out) = (
        file("schema.toml"),
        file("good.jsonl"),
        file("bad.jsonl"),
        file("items.silt"),
    );
    let schema_toml = concat!(
        "source.id_column = \"id\"\ntokenizer.preset = \"ja_en_default\"\n",
        "[[fields.text]]\nname = \"title\"\nweight = 1.0\n",
        "[[fields.fast]]\nname = \"price\"\ntype = \"i64\"\n",
    );
    fs::write(&schema, schema_toml)?;
    fs::write(&good, r#"{"id":1,"title":"mug","price":980}"#)?;
    fs::write(&bad, r#"{"id":1,"title":"mug","prise":980}"#)?;
    let files = || -> std::io::Result<Vec<_>> {
        let mut names = fs::read_dir(&dir)?
            .map(|entry| Ok(entry?.file_name()))
            .collect::<std::io::Result<Vec<_>>>()?;
        names.sort();
        Ok(names)
    };
    let before = files()?;
    let build = |source: &str, more: &[&str]| {
        let args = ["build", "--config", &schema, "--source", source];
        Command::new(bin).args(args).args(more).output()
    };
    let warning = "no row has the column `price` of [[fields.fast]]";

    // `--check` needs no `--out`, and does not use one either.
    for more in [&["--check"][..], &["--check", "--out", &out]] {
        let checked = build(&bad, more)?;
        assert!(checked.status.success());
        let report: Value = serde_json::from_slice(&checked.stdout)?;
        assert_eq!(report["checked_only"], true);
        assert_eq!(report["doc_count"], 1);
        assert_eq!(report["warnings"], serde_json::json!([warning]));
        let stderr = String::from_utf8(checked.stderr)?;
        assert_eq!(stderr.trim_end(), format!("warning: {warning}"));
        assert_eq!(files()?, before);
    }
    assert!(
        !build(&bad, &["--check", "--deny-warnings"])?
            .status
            .success()
    );
    assert!(
        build(&good, &["--check", "--deny-warnings"])?
            .status
            .success()
    );
    assert!(!build(&good, &[])?.status.success());
    assert_eq!(files()?, before);

    assert!(
        build(&good, &["--out", &out, "--deny-warnings"])?
            .status
            .success()
    );
    let (index, key) = (fs::read(&out)?, fs::read(file("items.silt.key"))?);
    let written = files()?;
    assert_eq!(written.len(), before.len() + 2);
    build(&bad, &["--out", &out, "--check"])?;
    let denied = build(&bad, &["--out", &out, "--deny-warnings"])?;
    assert!(!denied.status.success());
    assert!(String::from_utf8(denied.stderr)?.contains(warning));
    assert_eq!(files()?, written);
    assert_eq!(fs::read(&out)?, index);
    assert_eq!(fs::read(file("items.silt.key"))?, key);

    fs::write(
        &schema,
        format!("{schema_toml}[[fields.facet]]\nname = \"ratings\"\ntype = \"u32[]\"\n"),
    )?;
    fs::write(
        &bad,
        r#"{"id":1,"title":"mug","price":980,"ratings":[1,"bad",3.5]}"#,
    )?;
    let denied = build(&bad, &["--check", "--deny-warnings"])?;
    assert!(!denied.status.success());
    assert!(String::from_utf8(denied.stderr)?.contains("invalid u32[] values in 1 row"));
    assert_eq!(files()?, written);

    // An error in the schema names its file.
    fs::write(&schema, format!("kana_infx = false\n{schema_toml}"))?;
    let refused = build(&good, &["--check"])?;
    assert!(!refused.status.success());
    let stderr = String::from_utf8(refused.stderr)?;
    assert!(
        stderr.contains("schema.toml") && stderr.contains("line 1"),
        "{stderr}"
    );
    assert!(stderr.contains("did you mean `kana_infix`?"), "{stderr}");

    fs::remove_dir_all(&dir)?;
    Ok(())
}

/// A running `silt serve`, which ends with the test.
struct Server {
    process: Child,
    port: u16,
}

impl Server {
    fn start(bin: &str, index: &str, args: &[&str]) -> anyhow::Result<Self> {
        Self::spawn(Command::new(bin).stdout(Stdio::null()), index, args)
    }

    fn spawn(command: &mut Command, index: &str, args: &[&str]) -> anyhow::Result<Self> {
        let port = TcpListener::bind(("127.0.0.1", 0))?.local_addr()?.port();
        let process = command
            .args(["serve", index, "--port", &port.to_string()])
            .args(args)
            .spawn()?;
        let mut server = Self { process, port };
        let start = Instant::now();
        while TcpStream::connect(("127.0.0.1", port)).is_err() {
            anyhow::ensure!(server.process.try_wait()?.is_none(), "the server has ended");
            anyhow::ensure!(start.elapsed() < Duration::from_secs(20), "no connection");
            thread::sleep(Duration::from_millis(10));
        }
        Ok(server)
    }

    /// Returns the whole response to `body`.
    fn post(&self, path: &str, body: &str) -> anyhow::Result<String> {
        let mut stream = TcpStream::connect(("127.0.0.1", self.port))?;
        let length = body.len();
        write!(
            stream,
            "POST {path} HTTP/1.1\r\nHost: 127.0.0.1\r\nConnection: close\r\n\
             Content-Type: application/json\r\nContent-Length: {length}\r\n\r\n{body}"
        )?;
        let mut response = String::new();
        stream.read_to_string(&mut response)?;
        Ok(response)
    }
}

impl Drop for Server {
    fn drop(&mut self) {
        let _ = self.process.kill();
        let _ = self.process.wait();
    }
}

#[test]
fn cli_serve_can_fill_the_first_page_of_instantsearch_with_a_strict_policy() -> anyhow::Result<()> {
    let bin = env!("CARGO_BIN_EXE_silt");
    let index_path = temp_path("first_page", "silt");
    let index = index_path.to_str().unwrap_or("");
    run_silt_json(
        bin,
        &["sample", "--preset", "50", "--store", "--out", index],
    )?;

    // What InstantSearch.js sends before the visitor types anything.
    let params = "facets=%5B%22brand_id%22%2C%22category_id%22%5D\
        &highlightPostTag=__%2Fais-highlight__&highlightPreTag=__ais-highlight__\
        &hitsPerPage=20&maxValuesPerFacet=20&page=0&query=";
    let first = serde_json::json!({ "requests": [{ "indexName": "default", "params": params }] });
    let status = |args: &[&str]| -> anyhow::Result<(String, String)> {
        let server = Server::start(bin, index, args)?;
        let first = server.post("/1/indexes/*/queries", &first.to_string())?;
        let too_many = server.post("/indexes/default/search", r#"{"q":"","limit":500}"#)?;
        let code = |response: &str| response.split(' ').nth(1).unwrap_or_default().to_owned();
        if code(&first) == "200" {
            assert!(first.contains("\"nbHits\":50"), "{first}");
        }
        Ok((code(&first), code(&too_many)))
    };
    let expected = |first: &str, too_many: &str| (first.to_owned(), too_many.to_owned());
    assert_eq!(status(&["--strict-public"])?, expected("400", "400"));
    // All other limits of the policy stay.
    assert_eq!(
        status(&["--strict-public", "--allow-empty-query"])?,
        expected("200", "400")
    );

    let both = [
        "serve",
        index,
        "--allow-empty-query",
        "--disable-empty-query",
    ];
    assert!(!Command::new(bin).args(both).output()?.status.success());
    fs::remove_file(&index_path)?;
    Ok(())
}

#[test]
fn cli_serve_writes_only_the_search_log_to_standard_output() -> anyhow::Result<()> {
    let bin = env!("CARGO_BIN_EXE_silt");
    let index_path = temp_path("search_log", "silt");
    let log_path = temp_path("search_log", "jsonl");
    let index = index_path.to_str().unwrap_or("");
    run_silt_json(
        bin,
        &["sample", "--preset", "50", "--store", "--out", index],
    )?;

    // The option goes before the variable, which containers can set without another command.
    let file = log_path.to_str().unwrap_or("");
    for (variable, args) in [("", vec!["--search-log", "-"]), ("-", vec![])] {
        let stdout = Stdio::from(fs::File::create(&log_path)?);
        let mut command = Command::new(bin);
        command.env("SILT_SEARCH_LOG", variable).stdout(stdout);
        let server = Server::spawn(&mut command, index, &args)?;
        for q in ["マグ", "kinto"] {
            let query = serde_json::json!({ "q": q });
            let response = server.post("/indexes/default/search", &query.to_string())?;
            assert!(response.contains("total_hits"), "{response}");
        }
        drop(server);
        let log = fs::read_to_string(&log_path)?;
        let lines = log.lines().map(serde_json::from_str::<Value>);
        let lines = lines.collect::<Result<Vec<_>, _>>()?;
        let queries: Vec<_> = lines.iter().map(|line| &line["query"]).collect();
        assert_eq!(queries, ["マグ", "kinto"]);
    }

    // The searches were just now, and none of them has a user or a click.
    let report = run_silt_json(bin, &["report", "--json", "--since", "1h", file])?;
    assert_eq!(report["searches"], 2);
    assert_eq!(report["requests_without_user_token"], 2);
    let details = run_silt_json(bin, &["report", "--json", "--query", "ﾏｸﾞ", file])?;
    assert_eq!(
        (&details["query"], &details["searches"]),
        (&"マグ".into(), &1.into())
    );
    let old = run_silt_json(bin, &["report", "--json", "--until", "1h", file])?;
    assert_eq!(old["requests"], 0);

    fs::remove_file(&index_path)?;
    fs::remove_file(&log_path)?;
    Ok(())
}

#[test]
fn cli_serve_lists_as_many_facet_values_as_it_is_told_to() -> anyhow::Result<()> {
    let bin = env!("CARGO_BIN_EXE_silt");
    let dir = temp_path("facet_limit", "dir");
    fs::create_dir_all(&dir)?;
    let file = |name: &str| dir.join(name).to_string_lossy().into_owned();
    let (schema, source, index) = (file("schema.toml"), file("items.jsonl"), file("items.silt"));
    fs::write(
        &schema,
        r#"
source.id_column = "id"
tokenizer.preset = "ja_en_default"
[[fields.text]]
name = "title"
weight = 1.0
[[fields.facet]]
name = "brand"
type = "string"
"#,
    )?;
    let rows = (1..=155).map(|id| {
        serde_json::json!({ "id": id, "title": "mug", "brand": format!("brand {id}") }).to_string()
    });
    fs::write(&source, rows.collect::<Vec<_>>().join("\n"))?;
    run_silt_json(
        bin,
        &[
            "build",
            "--no-encrypt",
            "--config",
            &schema,
            "--source",
            &source,
            "--out",
            &index,
        ],
    )?;

    let request = |brands: u32| {
        let params = serde_json::json!({ "facets": ["brand"], "maxValuesPerFacet": brands });
        serde_json::json!({ "requests": [{ "indexName": "default", "params": params }] })
    };
    let values = |args: &[&str], brands: u32| -> anyhow::Result<Option<usize>> {
        let server = Server::start(bin, &index, args)?;
        let response = server.post("/1/indexes/*/queries", &request(brands).to_string())?;
        let (_, body) = response.split_once("\r\n\r\n").unwrap_or_default();
        let body: Value = serde_json::from_str(body)?;
        let values = body.pointer("/results/0/facets/brand");
        Ok(values.and_then(Value::as_object).map(serde_json::Map::len))
    };
    assert_eq!(values(&[], 1_000)?, Some(100));
    let more = ["--max-facet-limit", "200"];
    assert_eq!(values(&more, 1_000)?, Some(155));
    assert_eq!(values(&more, 120)?, Some(120));
    // The option goes before what a strict policy has.
    let strict = [
        "--strict-public",
        "--allow-empty-query",
        "--max-facet-limit",
        "200",
    ];
    assert_eq!(values(&strict, 1_000)?, Some(155));

    fs::remove_dir_all(&dir)?;
    Ok(())
}
