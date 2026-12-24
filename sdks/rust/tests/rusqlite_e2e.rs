#![forbid(unsafe_code)]
//! Real `rusqlite` `load_extension` integration test for `silt-rusqlite`.

use std::collections::BTreeMap;
use std::fs;
use std::path::PathBuf;
use std::time::{SystemTime, UNIX_EPOCH};

use rusqlite::{Connection, params};
use serde_json::{Value, json};
use silt_builder::{BuildDocument, BuildSchema, FacetInput, FastFieldValue, build_to_file};
use silt_engine::{Query, SearchPolicy, SearchResponse};
use silt_rusqlite::{SiltConnectionExt, resolve_library_path};

#[path = "../../../crates/silt-builder/tests/common/search_defaults.rs"]
mod common;

use common::{TempIndex, TestResult, check_every_key};

fn unique_temp_path(label: &str) -> PathBuf {
    let nanos = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map_or(0, |d| d.as_nanos());
    let pid = std::process::id();
    std::env::temp_dir().join(format!("silt_rusqlite_{label}_{pid}_{nanos}.silt"))
}

/// Fails the calling test when the extension is missing: returning early would report an
/// unverified extension as a passing test.
fn built_extension_path() -> PathBuf {
    let lib_path = resolve_library_path(None);
    assert!(
        lib_path.is_ok(),
        "SQLite extension library not found; run `cargo build -p silt-sqlite` first"
    );
    lib_path.unwrap_or_default()
}

fn sample_doc(ext_id: i64, title: &str, desc: &str, price: i64) -> BuildDocument {
    BuildDocument {
        external_id: ext_id,
        text_fields: vec![title.to_owned(), "ハリオ".to_owned(), desc.to_owned()],
        facet_values: vec![
            FacetInput::Int(10),
            FacetInput::Int(1),
            FacetInput::Int(1),
            FacetInput::Int(1),
        ],
        fast_values: vec![
            FastFieldValue::I64(price),
            FastFieldValue::F32(200.0),
            FastFieldValue::F32(0.8),
            FastFieldValue::U32(45),
        ],
        stored_fields: BTreeMap::new(),
        geo: None,
    }
}

#[test]
fn rusqlite_load_silt_hybrid_join_and_reload_e2e() {
    let lib_path = built_extension_path();

    let v1_path = unique_temp_path("v1");
    let v2_path = unique_temp_path("v2");
    let schema = BuildSchema::default_ec_catalog();

    let v1_docs = vec![
        sample_doc(101, "陶器 マグカップ 300ml", "定番マグカップ", 1800),
        sample_doc(102, "耐熱 ガラス まぐかっぷ 350ml", "ホット対応", 2200),
        sample_doc(103, "ソニー WH-1000XM5 ヘッドホン", "ノイキャン", 49800),
    ];
    let v2_docs = vec![
        sample_doc(101, "陶器 マグカップ 300ml", "定番マグカップ", 1800),
        sample_doc(102, "耐熱 ガラス まぐかっぷ 350ml", "ホット対応", 2200),
        sample_doc(103, "ソニー WH-1000XM5 ヘッドホン", "ノイキャン", 49800),
        sample_doc(104, "軽量 チタン マグカップ 400ml", "アウトドア向け", 3900),
    ];

    assert!(build_to_file(&schema, &v1_docs, &v1_path).is_ok());
    assert!(build_to_file(&schema, &v2_docs, &v2_path).is_ok());

    let conn = Connection::open_in_memory();
    assert!(conn.is_ok());
    if let Ok(conn) = conn {
        let setup = conn.execute_batch(
            "CREATE TABLE items (id INTEGER PRIMARY KEY, title TEXT NOT NULL, stock INTEGER NOT NULL);
             INSERT INTO items VALUES
               (101, '陶器 マグカップ 300ml', 0),
               (102, '耐熱 ガラス まぐかっぷ 350ml', 15),
               (103, 'ソニー WH-1000XM5 ヘッドホン', 7),
               (104, '軽量 チタン マグカップ 400ml', 9);",
        );
        assert!(setup.is_ok());

        let silt = conn.load_silt(Some(&lib_path));
        assert!(silt.is_ok(), "load_silt failed: {silt:?}");
        if let Ok(silt) = silt {
            let alias = "rusqlite_e2e_catalog";
            let opened = silt.open(alias, &v1_path);
            assert!(opened.is_ok(), "open failed: {opened:?}");
            if let Ok(opened) = opened {
                assert_eq!(opened.status, "ok");
                assert_eq!(opened.doc_count, 3);
            }

            let info = silt.info(alias);
            assert!(info.is_ok(), "info failed: {info:?}");
            if let Ok(info) = info {
                assert_eq!(info.info.doc_count, 3);
            }

            let query = Query {
                q: "まぐかっぷ".to_owned(),
                facets: vec!["category_id".to_owned()],
                limit: 10,
                explain: true,
                ..Query::default()
            };
            let res = silt.search(alias, &query);
            assert!(res.is_ok(), "search failed: {res:?}");
            if let Ok(res) = res {
                assert_eq!(res.total_hits, 2);
                assert_eq!(res.hits.len(), 2);
            }

            // Hybrid live-stock JOIN filtering out out-of-stock item 101 -> returns item 102.
            let q_json = serde_json::to_string(&query).unwrap_or_default();
            let joined: Result<(i64, String, i64), rusqlite::Error> = silt.connection().query_row(
                "SELECT i.id, i.title, i.stock
                     FROM silt_hits(?1, ?2) AS h
                     JOIN items AS i ON i.id = h.doc_id
                     WHERE i.stock > 0
                     ORDER BY h.rank ASC
                     LIMIT 1",
                params![alias, q_json],
                |row| Ok((row.get(0)?, row.get(1)?, row.get(2)?)),
            );
            assert!(joined.is_ok(), "hybrid join failed: {joined:?}");
            if let Ok((id, _title, stock)) = joined {
                assert_eq!(id, 102);
                assert_eq!(stock, 15);
            }

            let reloaded = silt.reload(alias, &v2_path);
            assert!(reloaded.is_ok(), "reload failed: {reloaded:?}");
            if let Ok(reloaded) = reloaded {
                assert_eq!(reloaded.status, "reloaded");
                assert_eq!(reloaded.doc_count, 4);
            }

            let hits_v2 = silt.hits(alias, &query);
            assert!(hits_v2.is_ok(), "hits failed: {hits_v2:?}");
            if let Ok(hits_v2) = hits_v2 {
                assert_eq!(hits_v2.len(), 3);
            }

            assert_eq!(silt.close(alias).ok(), Some(true));
            assert_eq!(silt.close(alias).ok(), Some(false));
        }
    }

    let _ = fs::remove_file(&v1_path);
    let _ = fs::remove_file(&v2_path);
}

#[test]
fn rusqlite_encrypted_hkdf_and_passphrase_e2e() {
    let lib_path = built_extension_path();

    let enc_path = unique_temp_path("enc");
    let pass_path = unique_temp_path("pass");
    let schema = BuildSchema::default_ec_catalog();
    let docs = vec![
        sample_doc(101, "陶器 マグカップ 300ml", "定番マグカップ", 1800),
        sample_doc(102, "耐熱 ガラス まぐかっぷ 350ml", "ホット対応", 2200),
        sample_doc(103, "ソニー WH-1000XM5 ヘッドホン", "ノイキャン", 49800),
        sample_doc(104, "軽量 チタン マグカップ 400ml", "アウトドア向け", 3900),
    ];

    let raw_key = silt_engine::SiltKey::generate_random();
    let pass_key = silt_engine::SiltKey::from_passphrase("rusqlite-passphrase-2026");
    if let (Ok(raw_key), Ok(pass_key), Ok(conn)) = (raw_key, pass_key, Connection::open_in_memory())
    {
        assert!(silt_builder::build_to_file_encrypted(&schema, &docs, &raw_key, &enc_path).is_ok());
        assert!(
            silt_builder::build_to_file_encrypted(&schema, &docs, &pass_key, &pass_path).is_ok()
        );
        let silt = conn.load_silt(Some(&lib_path));
        assert!(silt.is_ok(), "load_silt failed: {silt:?}");
        if let Ok(silt) = silt {
            let hex = raw_key.to_hex().map_or_else(String::new, |h| (*h).clone());
            let enc_open = silt.open_encrypted("rusqlite_enc", &enc_path, &hex);
            assert!(enc_open.is_ok(), "open_encrypted failed: {enc_open:?}");
            if let Ok(o) = enc_open {
                assert!(o.encrypted);
                assert_eq!(o.doc_count, 4);
            }
            let pass_reload =
                silt.reload_with_passphrase("rusqlite_enc", &pass_path, "rusqlite-passphrase-2026");
            assert!(
                pass_reload.is_ok(),
                "reload_with_passphrase failed: {pass_reload:?}"
            );
            assert_eq!(silt.close("rusqlite_enc").ok(), Some(true));
        }
    }

    let _ = fs::remove_file(&enc_path);
    let _ = fs::remove_file(&pass_path);
}

#[test]
fn sql_functions_use_the_defaults_of_the_index() -> TestResult {
    let conn = Connection::open_in_memory()?;
    let silt = conn.load_silt(Some(&built_extension_path()))?;
    check_every_key(|path, query| {
        silt.open("defaults", path)?;
        let search = "SELECT silt_search('defaults', ?1)";
        let found: String = conn.query_row(search, params![query], |row| row.get(0))?;
        let hits = "SELECT group_concat(doc_id) FROM (SELECT doc_id FROM silt_hits('defaults', ?1) ORDER BY rank)";
        let ids: Option<String> = conn.query_row(hits, params![query], |row| row.get(0))?;
        silt.close("defaults")?;
        Ok(json!([serde_json::from_str::<Value>(&found)?, ids]))
    })
}

#[test]
fn typed_queries_can_start_from_the_defaults_of_the_index() -> TestResult {
    let conn = Connection::open_in_memory()?;
    let silt = conn.load_silt(Some(&built_extension_path()))?;
    let index = TempIndex::with_defaults("limit = 2\nboost = { price = 1.5 }")?;
    silt.open("typed_defaults", index.path())?;

    let query = Query {
        q: "mug".to_owned(),
        ..silt.default_query("typed_defaults")?
    };
    let found = silt.search("typed_defaults", &query)?;
    let ids: Vec<i64> = found.hits.iter().map(|hit| hit.external_id).collect();
    let json = r#"{"q":"mug"}"#;
    let search = "SELECT group_concat(doc_id) FROM (SELECT doc_id FROM silt_hits('typed_defaults', ?1) ORDER BY rank)";
    let expected: String = conn.query_row(search, params![json], |row| row.get(0))?;
    let ids: Vec<String> = ids.iter().map(ToString::to_string).collect();
    assert_eq!(ids.join(","), expected);
    assert_eq!(ids.len(), 2);

    let own_defaults = Query {
        q: "mug".to_owned(),
        ..Query::default()
    };
    let without = silt.search("typed_defaults", &own_defaults)?;
    assert_eq!(without.hits.len(), 6);
    assert!(silt.default_query("unknown").is_err());
    silt.close("typed_defaults")?;
    Ok(())
}

/// SQL for each way to search or to describe an index with a policy.
const WITH_POLICY: [&str; 2] = [
    "SELECT silt_search('policies', ?1, ?2)",
    "SELECT group_concat(doc_id) FROM silt_hits('policies', ?1, ?2)",
];

#[derive(serde::Deserialize)]
struct PolicyCases {
    policy: Value,
    refused_queries: Vec<RefusedQuery>,
    refused_policies: Vec<RefusedPolicy>,
    refused_policy_texts: Vec<String>,
}

#[derive(serde::Deserialize)]
struct RefusedQuery {
    query: Value,
    reason: String,
}

#[derive(serde::Deserialize)]
struct RefusedPolicy {
    policy: Value,
    reason: String,
}

fn error_of(conn: &Connection, sql: &str, params: impl rusqlite::Params) -> String {
    let found = conn.query_row(sql, params, |row| row.get::<_, Option<String>>(0));
    found.map_or_else(
        |err| err.to_string(),
        |found| format!("no error, but {found:?}"),
    )
}

#[test]
fn sql_functions_enforce_a_policy() -> TestResult {
    let conn = Connection::open_in_memory()?;
    let silt = conn.load_silt(Some(&built_extension_path()))?;
    let index = TempIndex::with_defaults("limit = 60")?;
    silt.open("policies", index.path())?;
    let cases: PolicyCases = serde_json::from_str(include_str!("../../testdata/policy.json"))?;
    let policy = cases.policy.to_string();

    for RefusedQuery { query, reason } in &cases.refused_queries {
        for sql in WITH_POLICY {
            let error = error_of(&conn, sql, params![query.to_string(), policy]);
            assert!(error.contains(reason), "{sql} {query}: {error}");
        }
    }

    let query = r#"{"q":"mug"}"#;
    let mut refused: Vec<(Option<String>, &str)> = vec![(None, "must not be NULL")];
    for text in &cases.refused_policy_texts {
        refused.push((Some(text.clone()), "expected a JSON object"));
    }
    for RefusedPolicy { policy, reason } in &cases.refused_policies {
        refused.push((Some(policy.to_string()), reason));
    }
    for (policy, reason) in refused {
        for sql in WITH_POLICY {
            let error = error_of(&conn, sql, params![query, policy]);
            assert!(error.contains(reason), "{sql} {policy:?}: {error}");
        }
        let info = "SELECT silt_info('policies', ?1)";
        let error = error_of(&conn, info, params![policy]);
        assert!(error.contains(reason), "{info} {policy:?}: {error}");
    }

    // What the policy allows gives the same as without it, apart from the attributes that it hides.
    let wanted = r#"{"q":"mug","attributes_to_retrieve":["*"]}"#;
    let search = "SELECT silt_search('policies', ?1, ?2)";
    let found: String = conn.query_row(search, params![wanted, policy], |row| row.get(0))?;
    let found: SearchResponse = serde_json::from_str(&found)?;
    let all = silt.search(
        "policies",
        &silt_engine::Index::open(index.path())?.query_from_json(wanted)?,
    )?;
    let ids = |found: &SearchResponse| -> Vec<i64> {
        found.hits.iter().map(|hit| hit.external_id).collect()
    };
    assert_eq!(ids(&found), ids(&all));
    assert_eq!(found.total_hits, 6);
    for hit in &found.hits {
        let fields = hit.fields.as_ref().ok_or("a hit without fields")?;
        assert_eq!(fields.keys().collect::<Vec<_>>(), ["title"]);
    }

    let info = "SELECT silt_info('policies', ?1)";
    let info: String = conn.query_row(info, params![policy], |row| row.get(0))?;
    let info: Value = serde_json::from_str(&info)?;
    assert_eq!(info["info"]["stored_fields"], json!(["title"]));
    assert_eq!(info["info"]["search_defaults"]["limit"], 50);
    assert_eq!(info["policy"]["max_total_window"], 500);
    silt.close("policies")?;
    Ok(())
}

/// The policy can come from another table, and then SQLite must not search before it knows the policy.
#[test]
fn silt_hits_never_searches_without_its_policy() -> TestResult {
    let conn = Connection::open_in_memory()?;
    let silt = conn.load_silt(Some(&built_extension_path()))?;
    let index = TempIndex::with_defaults("")?;
    silt.open("joins", index.path())?;
    conn.execute_batch(
        r#"CREATE TABLE shops (shop TEXT PRIMARY KEY, policy TEXT);
        INSERT INTO shops VALUES
            ('one', '{"max_limit":1}'),
            ('two', '{"max_limit":2}'),
            ('none', NULL);
        CREATE TABLE items (id INTEGER PRIMARY KEY, shop TEXT);
        INSERT INTO items VALUES (1, 'one'), (2, 'two'), (3, 'one'), (4, 'two'), (5, 'one'), (6, 'two');"#,
    )?;

    let query = r#"{"q":"mug"}"#;
    for sql in [
        "SELECT count(*) FROM shops AS s JOIN silt_hits('joins', ?1, s.policy) AS h WHERE s.shop = ?2",
        "SELECT count(*) FROM shops AS s, silt_hits AS h
         WHERE s.shop = ?2 AND h.policy_json = s.policy AND h.query_json = ?1 AND h.alias = 'joins'",
        "SELECT count(*) FROM silt_hits AS h, shops AS s
         WHERE s.shop = ?2 AND h.policy_json = s.policy AND h.query_json = ?1 AND h.alias = 'joins'",
        "SELECT count(*) FROM items AS i, silt_hits AS h, shops AS s
         WHERE s.shop = ?2 AND h.policy_json = s.policy AND h.query_json = ?1 AND h.alias = 'joins'
           AND i.id = h.doc_id",
        "SELECT (SELECT count(*) FROM silt_hits('joins', ?1, s.policy)) FROM shops AS s WHERE s.shop = ?2",
    ] {
        let count = |shop: &str| conn.query_row(sql, params![query, shop], |row| row.get::<_, i64>(0));
        assert_eq!((count("one")?, count("two")?), (1, 2), "{sql}");
        let error = count("none").err().map(|err| err.to_string());
        assert!(
            error.as_ref().is_some_and(|it| it.contains("must not be NULL")),
            "{sql}: {error:?}"
        );
    }

    // `CROSS JOIN` fixes the order. SQLite then hides the condition from the extension, but checks it
    // itself, so that no hit of a search without a policy gets through.
    let fixed = "SELECT count(*) FROM silt_hits AS h CROSS JOIN shops AS s
         WHERE h.policy_json = s.policy AND h.query_json = ?1 AND h.alias = 'joins'";
    let count: i64 = conn.query_row(fixed, params![query], |row| row.get(0))?;
    assert_eq!(count, 0);
    silt.close("joins")?;
    Ok(())
}

#[test]
fn typed_searches_enforce_a_policy() -> TestResult {
    let conn = Connection::open_in_memory()?;
    let silt = conn.load_silt(Some(&built_extension_path()))?;
    let index = TempIndex::with_defaults("limit = 60")?;
    silt.open("typed_policy", index.path())?;
    let policy = SearchPolicy {
        max_limit: 2,
        ..SearchPolicy::strict_public().with_allowed_attributes(vec!["title".to_owned()])
    };

    let query = Query {
        q: "mug".to_owned(),
        ..silt.default_query_with_policy("typed_policy", &policy)?
    };
    let found = silt.search_with_policy("typed_policy", &query, &policy)?;
    let hits = silt.hits_with_policy("typed_policy", &query, &policy)?;
    let ids: Vec<i64> = found.hits.iter().map(|hit| hit.external_id).collect();
    assert_eq!(ids, hits.iter().map(|hit| hit.doc_id).collect::<Vec<_>>());
    assert_eq!(ids.len(), 2);

    let hidden = Query {
        facets: vec!["brand".to_owned()],
        ..query
    };
    assert!(silt.search("typed_policy", &hidden).is_ok());
    for error in [
        silt.search_with_policy("typed_policy", &hidden, &policy)
            .err(),
        silt.hits_with_policy("typed_policy", &hidden, &policy)
            .err(),
    ] {
        let error = error.map_or_default(|err| err.to_string());
        assert!(error.contains("`brand` is not permitted"), "{error}");
    }
    let info = silt.info_with_policy("typed_policy", &policy)?.info;
    assert_eq!(info.stored_fields, ["title"]);
    silt.close("typed_policy")?;
    Ok(())
}
