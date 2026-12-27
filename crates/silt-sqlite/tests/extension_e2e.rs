#![forbid(unsafe_code)]
//! Concurrent `silt_search` + `silt_reload` stress tests and real SQLite `.load` hybrid JOIN
//! end-to-end integration tests for `silt-sqlite`.

use std::collections::BTreeMap;
use std::fs;
use std::io::Write;
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};
use std::thread;
use std::time::{SystemTime, UNIX_EPOCH};

use fst::MapBuilder;
use serde_json::Value;
use silt::IndexRegistry;
use silt_engine::format::{
    EXTERNAL_ID_COLUMN, FastFieldKind, FastFieldMeta, FileFooter, FileHeader, IndexMetadata,
    SectionKind, TermTableEntry, TextFieldMeta, TocEntry, align_up_8, compute_schema_hash, crc32c,
    field_length_column_name, quantize_max_score_q16,
};
use silt_engine::postings::{PostingInput, encode_posting_list};
use silt_engine::text::tokenize_document;
use silt_engine::{ByteOffset, DocId, FieldId, HEADER_SIZE};

fn temp_path(stem: &str, ext: &str) -> PathBuf {
    let nanos = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map_or(0, |d| d.as_nanos());
    let pid = std::process::id();
    std::env::temp_dir().join(format!("silt_ext_{stem}_{pid}_{nanos}.{ext}"))
}

/// Builds a minimal, fully valid `.silt` v1 snapshot from `(external_id, title)` pairs
/// using only `silt-engine` primitives (avoiding `silt-builder`/`rusqlite` feature conflict).
fn write_minimal_silt(path: &Path, docs: &[(i64, &str)]) -> silt_engine::Result<()> {
    write_silt_with_defaults(path, docs, BTreeMap::new())
}

/// Does the same with any `search_defaults`, also those that `silt build` would refuse.
fn write_silt_with_defaults(
    path: &Path,
    docs: &[(i64, &str)],
    search_defaults: BTreeMap<String, Value>,
) -> silt_engine::Result<()> {
    let doc_count = u32::try_from(docs.len()).unwrap_or(0);
    let (lengths, avg_len, inverted) = build_minimal_inverted(docs, doc_count);
    let (vocab_bytes, term_table_bytes, postings_bytes) =
        encode_minimal_postings(&inverted, &lengths, avg_len, doc_count)?;

    let mut fast_bytes = Vec::new();
    for &(ext_id, _) in docs {
        fast_bytes.extend_from_slice(&ext_id.to_le_bytes());
    }
    let ext_len = u64::try_from(fast_bytes.len()).unwrap_or(0);
    let dl_offset = pad8(&mut fast_bytes);
    for &dl in &lengths {
        fast_bytes.extend_from_slice(&dl.to_le_bytes());
    }
    let dl_len = u64::try_from(fast_bytes.len())
        .unwrap_or(0)
        .saturating_sub(dl_offset.as_u64());

    let metadata = IndexMetadata {
        tokenizer_preset: "ja_en_default".to_owned(),
        bm25_k1: 1.2,
        bm25_b: 0.75,
        text_fields: vec![TextFieldMeta {
            id: FieldId(0),
            name: "title".to_owned(),
            weight: 3.0,
            avg_length: avg_len,
            ascii_substring: false,
        }],
        facet_fields: Vec::new(),
        facet_dictionaries: BTreeMap::new(),
        hierarchical_facets: Vec::new(),
        fast_fields: vec![
            FastFieldMeta {
                name: EXTERNAL_ID_COLUMN.to_owned(),
                kind: FastFieldKind::I64,
                offset: ByteOffset(0),
                len: ext_len,
            },
            FastFieldMeta {
                name: field_length_column_name(FieldId(0)),
                kind: FastFieldKind::U32,
                offset: dl_offset,
                len: dl_len,
            },
        ],
        external_ids_sorted: docs
            .windows(2)
            .all(|w| w.first().map(|d| d.0) < w.get(1).map(|d| d.0)),
        fast_field_norms: BTreeMap::new(),
        synonyms: BTreeMap::new(),
        rules: Vec::new(),
        stored_fields: Vec::new(),
        attribute_for_distinct: None,
        rendering_content: None,
        search_defaults,
        infix_scripts: None,
    };
    let meta_bytes = serde_json::to_vec(&metadata)
        .map_err(|err| silt_engine::SiltError::InvalidFormat(err.to_string()))?;
    let schema_hash = compute_schema_hash(&meta_bytes);

    let mut buf = vec![0_u8; HEADER_SIZE];
    let mut toc = Vec::new();
    append_sec(&mut buf, &mut toc, SectionKind::Metadata, &meta_bytes);
    append_sec(&mut buf, &mut toc, SectionKind::Vocabulary, &vocab_bytes);
    append_sec(
        &mut buf,
        &mut toc,
        SectionKind::TermTable,
        &term_table_bytes,
    );
    append_sec(&mut buf, &mut toc, SectionKind::Postings, &postings_bytes);
    append_sec(&mut buf, &mut toc, SectionKind::RoaringFacets, &[]);
    append_sec(&mut buf, &mut toc, SectionKind::FastFields, &fast_bytes);

    let toc_offset = pad8(&mut buf);
    for entry in &toc {
        buf.extend_from_slice(&entry.encode());
    }
    let toc_len = u64::try_from(buf.len())
        .unwrap_or(0)
        .saturating_sub(toc_offset.as_u64());

    let term_count = u32::try_from(inverted.len()).unwrap_or(0);
    let header = FileHeader::new_v1(doc_count, term_count, toc_offset, toc_len, schema_hash);
    if let Some(slot) = buf.get_mut(0..HEADER_SIZE) {
        slot.copy_from_slice(&header.encode());
    }
    let footer = FileFooter {
        payload_crc32c: crc32c(&buf),
        toc_offset,
    };
    buf.extend_from_slice(&footer.encode());
    fs::write(path, &buf)?;
    Ok(())
}

type InvertedMap = BTreeMap<String, Vec<(DocId, u32)>>;

fn build_minimal_inverted(docs: &[(i64, &str)], doc_count: u32) -> (Vec<u32>, f64, InvertedMap) {
    let mut lengths = Vec::with_capacity(docs.len());
    let mut total_len = 0_u64;
    let mut inverted: InvertedMap = BTreeMap::new();

    for (idx, &(_, title)) in docs.iter().enumerate() {
        let doc_id = DocId(u32::try_from(idx).unwrap_or(0));
        let tokens = tokenize_document(title);
        let len = u32::try_from(tokens.len()).unwrap_or(u32::MAX);
        lengths.push(len);
        total_len = total_len.saturating_add(u64::from(len));

        let mut tf_map: BTreeMap<String, u32> = BTreeMap::new();
        for tok in tokens {
            let entry = tf_map.entry(tok).or_insert(0);
            *entry = entry.saturating_add(1);
        }
        for (term, tf) in tf_map {
            inverted.entry(term).or_default().push((doc_id, tf));
        }
    }

    let avg_len =
        f64::from(u32::try_from(total_len).unwrap_or(u32::MAX)) / f64::from(doc_count.max(1));
    (lengths, avg_len, inverted)
}

fn encode_minimal_postings(
    inverted: &InvertedMap,
    lengths: &[u32],
    avg_len: f64,
    doc_count: u32,
) -> silt_engine::Result<(Vec<u8>, Vec<u8>, Vec<u8>)> {
    let mut fst_builder = MapBuilder::memory();
    let mut term_table_bytes = Vec::new();
    let mut postings_bytes = Vec::new();
    let n = f64::from(doc_count);

    for (term_idx, (term, list)) in inverted.iter().enumerate() {
        let _ = fst_builder.insert(term.as_bytes(), u64::try_from(term_idx).unwrap_or(0));
        let df = u32::try_from(list.len()).unwrap_or(1);
        let idf = ((n - f64::from(df) + 0.5) / (f64::from(df) + 0.5)).ln_1p();

        let mut inputs = Vec::with_capacity(list.len());
        for &(doc_id, tf) in list {
            let dl = f64::from(lengths.get(doc_id.as_usize()).copied().unwrap_or(0));
            let norm = 0.75_f64.mul_add(dl / avg_len.max(1.0), 0.25);
            let wtf = 3.0 * f64::from(tf) / norm;
            let score = idf * (wtf * 2.2) / (wtf + 1.2);
            inputs.push(PostingInput {
                doc_id,
                field_mask: 1,
                field_tfs: vec![tf],
                score,
            });
        }

        let offset = ByteOffset(u64::try_from(postings_bytes.len()).unwrap_or(0));
        let (encoded, block_count, max_score) = encode_posting_list(&inputs)?;
        let len = u32::try_from(encoded.len()).unwrap_or(0);
        postings_bytes.extend_from_slice(&encoded);

        let entry = TermTableEntry {
            df,
            posting_len: len,
            posting_offset: offset,
            max_score_q16: quantize_max_score_q16(max_score),
            reserved: 0,
            block_count,
        };
        term_table_bytes.extend_from_slice(&entry.encode());
    }

    let vocab_bytes = fst_builder
        .into_inner()
        .map_err(|err| silt_engine::SiltError::InvalidFormat(err.to_string()))?;
    Ok((vocab_bytes, term_table_bytes, postings_bytes))
}

fn pad8(buf: &mut Vec<u8>) -> ByteOffset {
    let cur = u64::try_from(buf.len()).unwrap_or(0);
    let aligned = align_up_8(cur).unwrap_or(cur);
    let pad = usize::try_from(aligned.saturating_sub(cur)).unwrap_or(0);
    buf.resize(buf.len().saturating_add(pad), 0);
    ByteOffset(aligned)
}

fn append_sec(buf: &mut Vec<u8>, toc: &mut Vec<TocEntry>, kind: SectionKind, data: &[u8]) {
    let offset = pad8(buf);
    buf.extend_from_slice(data);
    toc.push(TocEntry {
        kind,
        crc32c: crc32c(data),
        offset,
        len: u64::try_from(data.len()).unwrap_or(0),
    });
}

#[test]
fn concurrent_search_and_reload_stress_test() {
    let v1_path = temp_path("stress_v1", "silt");
    let v2_path = temp_path("stress_v2", "silt");
    let bad_path = temp_path("stress_bad", "silt");

    write_minimal_silt(
        &v1_path,
        &[
            (101, "陶器 マグカップ 300ml 日本製"),
            (102, "ソニー WH-1000XM5 ワイヤレス ヘッドホン"),
        ],
    )
    .unwrap();
    write_minimal_silt(
        &v2_path,
        &[
            (201, "耐熱 ガラス まぐかっぷ 350ml"),
            (202, "ホーロー鍋 24cm IH対応"),
            (203, "本革長財布 メンズ"),
        ],
    )
    .unwrap();
    fs::write(&bad_path, b"CORRUPTED_SILT_FILE").unwrap();

    let registry = Arc::new(IndexRegistry::new());
    let open_json = registry.open("catalog", v1_path.to_str().unwrap()).unwrap();
    let open_val: Value = serde_json::from_str(&open_json).unwrap();
    assert_eq!(open_val["doc_count"], 2);

    // Reloading a corrupt file MUST fail and leave v1 untouched.
    assert!(
        registry
            .reload("catalog", bad_path.to_str().unwrap())
            .is_err()
    );
    let info_val: Value = serde_json::from_str(&registry.info("catalog").unwrap()).unwrap();
    assert_eq!(info_val["info"]["doc_count"], 2);

    let stop = Arc::new(AtomicBool::new(false));
    let mut readers = Vec::new();
    for _ in 0..8 {
        let reg = Arc::clone(&registry);
        let flag = Arc::clone(&stop);
        readers.push(thread::spawn(move || {
            let mut ops = 0_usize;
            while !flag.load(Ordering::Relaxed) || ops < 100 {
                let resp = reg
                    .search_response("catalog", r#"{"q":"まぐかっぷ","limit":10}"#)
                    .unwrap();
                assert_eq!(resp.total_hits, 1);
                let hit_id = resp.hits[0].external_id;
                assert!(
                    hit_id == 101 || hit_id == 201,
                    "unexpected external_id {hit_id}"
                );
                ops = ops.saturating_add(1);
            }
        }));
    }

    for round in 0..60_usize {
        let path = if round % 2 == 0 { &v2_path } else { &v1_path };
        let res = registry.reload("catalog", path.to_str().unwrap()).unwrap();
        let val: Value = serde_json::from_str(&res).unwrap();
        assert_eq!(val["replaced"], true);
    }
    stop.store(true, Ordering::Relaxed);

    for handle in readers {
        handle.join().unwrap();
    }

    assert_eq!(registry.close("catalog").unwrap(), 1);
    assert_eq!(registry.close("catalog").unwrap(), 0);
    assert!(registry.info("catalog").is_err());

    let _ = fs::remove_file(&v1_path);
    let _ = fs::remove_file(&v2_path);
    let _ = fs::remove_file(&bad_path);
}

fn find_loadable_sqlite3() -> Option<PathBuf> {
    let candidates = [
        PathBuf::from("/opt/homebrew/opt/sqlite/bin/sqlite3"),
        PathBuf::from("/usr/local/opt/sqlite/bin/sqlite3"),
        PathBuf::from("sqlite3"),
    ];
    for candidate in candidates {
        let ok = Command::new(&candidate)
            .args([":memory:", ".help load"])
            .output()
            .is_ok_and(|out| {
                out.status.success() && String::from_utf8_lossy(&out.stdout).contains(".load FILE")
            });
        if ok {
            return Some(candidate);
        }
    }
    None
}

fn find_cdylib_path() -> Option<PathBuf> {
    let exe = std::env::current_exe().ok()?;
    let ext = if cfg!(target_os = "macos") {
        "libsilt.dylib"
    } else if cfg!(target_os = "windows") {
        "silt.dll"
    } else {
        "libsilt.so"
    };
    for ancestor in exe.ancestors() {
        let direct = ancestor.join(ext);
        if direct.exists() {
            return Some(direct);
        }
        let debug_path = ancestor.join("debug").join(ext);
        if debug_path.exists() {
            return Some(debug_path);
        }
    }
    None
}

fn build_e2e_sql_script(load_target: &str, v1: &Path, v2: &Path) -> String {
    format!(
        ".load '{load_target}' sqlite3_silt_init
CREATE TABLE items (
    id INTEGER PRIMARY KEY,
    name TEXT NOT NULL,
    stock INTEGER NOT NULL,
    is_published INTEGER NOT NULL
);
INSERT INTO items VALUES
    (101, '陶器マグカップ', 0, 1),
    (102, '耐熱まぐかっぷ', 12, 1),
    (103, 'WH-1000XM5', 5, 1),
    (104, 'チタンマグカップ', 8, 1);
SELECT silt_open('catalog', '{}');
SELECT silt_info('catalog');
SELECT silt_search('catalog', '{{\"q\":\"wh-1000xm5\",\"limit\":5,\"explain\":true}}');
SELECT i.id, i.name, i.stock, h.rank
FROM silt_hits('catalog', '{{\"q\":\"まぐかっぷ\",\"limit\":20}}') AS h
JOIN items AS i ON i.id = h.doc_id
WHERE i.stock > 0 AND i.is_published = 1
ORDER BY h.rank ASC;
SELECT silt_reload('catalog', '{}');
SELECT COUNT(*)
FROM silt_hits('catalog', '{{\"q\":\"マグカップ\",\"limit\":20}}') AS h
JOIN items AS i ON i.id = h.doc_id
WHERE i.stock > 0;
SELECT silt_close('catalog');
",
        v1.display(),
        v2.display()
    )
}

#[test]
fn real_sqlite_load_extension_hybrid_join_and_reload() {
    // Returning early here would report an unverified extension as a passing test.
    let sqlite3_bin = find_loadable_sqlite3().expect(
        "no `sqlite3` CLI with `.load` support found; install SQLite \
         (macOS: `brew install sqlite`, Debian/Ubuntu: `apt-get install sqlite3`)",
    );
    let cdylib_path = find_cdylib_path()
        .expect("SQLite extension library not found; run `cargo build -p silt-sqlite` first");

    let v1_path = temp_path("sql_v1", "silt");
    let v2_path = temp_path("sql_v2", "silt");
    write_minimal_silt(
        &v1_path,
        &[
            (101, "陶器 マグカップ 300ml 日本製"),
            (102, "耐熱 まぐかっぷ 350ml"),
            (103, "ソニー WH-1000XM5 ヘッドホン"),
        ],
    )
    .unwrap();
    write_minimal_silt(
        &v2_path,
        &[
            (101, "陶器 マグカップ 300ml 日本製"),
            (102, "耐熱 まぐかっぷ 350ml"),
            (104, "チタン マグカップ 450ml"),
        ],
    )
    .unwrap();

    let sql_script = build_e2e_sql_script(cdylib_path.to_str().unwrap(), &v1_path, &v2_path);

    let mut child = Command::new(&sqlite3_bin)
        .args(["-bail", ":memory:"])
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .unwrap();
    child
        .stdin
        .take()
        .unwrap()
        .write_all(sql_script.as_bytes())
        .unwrap();
    let output = child.wait_with_output().unwrap();
    assert!(
        output.status.success(),
        "sqlite3 extension E2E failed:\nstdout: {}\nstderr: {}",
        String::from_utf8_lossy(&output.stdout),
        String::from_utf8_lossy(&output.stderr)
    );

    let stdout = String::from_utf8_lossy(&output.stdout);
    let lines: Vec<&str> = stdout.lines().collect();
    assert_eq!(lines.len(), 7, "unexpected sqlite3 output:\n{stdout}");

    let open_json: Value = serde_json::from_str(lines[0]).unwrap();
    assert_eq!(open_json["status"], "ok");
    assert_eq!(open_json["doc_count"], 3);

    let info_json: Value = serde_json::from_str(lines[1]).unwrap();
    assert_eq!(info_json["alias"], "catalog");
    assert_eq!(info_json["info"]["doc_count"], 3);

    let search_json: Value = serde_json::from_str(lines[2]).unwrap();
    assert_eq!(search_json["total_hits"], 1);
    assert_eq!(search_json["hits"][0]["external_id"], 103);

    assert!(
        lines[3].starts_with("102|耐熱まぐかっぷ|12|"),
        "unexpected JOIN row: {}",
        lines[3]
    );

    let reload_json: Value = serde_json::from_str(lines[4]).unwrap();
    assert_eq!(reload_json["status"], "reloaded");
    assert_eq!(reload_json["replaced"], true);

    assert_eq!(lines[5], "2");
    assert_eq!(lines[6], "1");

    let _ = fs::remove_file(&v1_path);
    let _ = fs::remove_file(&v2_path);
}

/// Reading a view of an untrusted database must not open files or drop an index.
#[test]
fn views_can_search_but_not_manage_indexes() {
    let sqlite3_bin = find_loadable_sqlite3().expect("no `sqlite3` CLI with `.load` support found");
    let cdylib_path = find_cdylib_path()
        .expect("SQLite extension library not found; run `cargo build -p silt-sqlite` first");
    let silt_path = temp_path("view", "silt");
    write_minimal_silt(&silt_path, &[(101, "陶器 マグカップ")]).unwrap();
    let script = format!(
        ".load '{}' sqlite3_silt_init
PRAGMA trusted_schema = OFF;
SELECT silt_open('catalog', '{path}') IS NOT NULL;
CREATE VIEW searches AS
    SELECT doc_id FROM silt_hits('catalog', '{{\"q\":\"マグカップ\"}}');
SELECT doc_id FROM searches;
PRAGMA trusted_schema = ON;
CREATE VIEW opens AS SELECT silt_open('other', '{path}');
CREATE VIEW closes AS SELECT silt_close('catalog');
SELECT * FROM opens;
SELECT * FROM closes;
SELECT silt_info('other');
",
        cdylib_path.display(),
        path = silt_path.display(),
    );

    let mut child = Command::new(sqlite3_bin)
        .arg(":memory:")
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .unwrap();
    let mut stdin = child.stdin.take().unwrap();
    stdin.write_all(script.as_bytes()).unwrap();
    drop(stdin);
    let output = child.wait_with_output().unwrap();
    let stdout = String::from_utf8_lossy(&output.stdout);
    let stderr = String::from_utf8_lossy(&output.stderr);
    assert_eq!(stdout, "1\n101\n", "stderr: {stderr}");
    assert!(stderr.contains("unsafe use of silt_open()"), "{stderr}");
    assert!(stderr.contains("unsafe use of silt_close()"), "{stderr}");
    assert!(stderr.contains("`other` is not open"), "{stderr}");
    let _ = fs::remove_file(&silt_path);
}

#[test]
fn search_defaults_of_a_later_version_do_not_stop_an_index_from_opening() {
    let path = temp_path("later_defaults", "silt");
    let defaults = [
        ("limit", Value::from(1)),
        ("query_type", Value::from("prefixFirst")),
        ("semantic_ratio", Value::from(0.5)),
    ];
    let defaults = defaults.map(|(key, value)| (key.to_owned(), value));
    write_silt_with_defaults(&path, &[(1, "mug"), (2, "mug")], defaults.into()).unwrap();

    let registry = IndexRegistry::new();
    registry.open("catalog", path.to_str().unwrap()).unwrap();
    let status: Value = serde_json::from_str(&registry.info("catalog").unwrap()).unwrap();
    let info = &status["info"];
    assert_eq!(info["search_defaults"], serde_json::json!({ "limit": 1 }));
    let ignored = serde_json::json!(["query_type", "semantic_ratio"]);
    assert_eq!(info["ignored_search_defaults"], ignored);
    let response = registry.search_json("catalog", r#"{"q":"mug"}"#).unwrap();
    let response: Value = serde_json::from_str(&response).unwrap();
    assert_eq!(response["hits"].as_array().map(Vec::len), Some(1));
    fs::remove_file(&path).unwrap();
}
