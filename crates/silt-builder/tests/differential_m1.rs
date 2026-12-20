#![forbid(unsafe_code)]
//! M1 differential verification against `ReferenceEngine`, corrupted-file fuzzing,
//! and SQLite/JSONL end-to-end build tests.

use std::fs;
use std::path::PathBuf;
use std::time::{SystemTime, UNIX_EPOCH};

use proptest::prelude::*;
use rusqlite::Connection;
use silt_builder::{
    BuildDocument, BuildSchema, SchemaConfig, build_from_jsonl, build_from_sqlite, build_to_bytes,
    build_to_file,
};
use silt_engine::{
    CatalogPreset, Index, Query, ReferenceDocument, ReferenceEngine, ReferenceSchema,
    ReferenceSearchOptions, SearchScratch, SiltError, SyntheticCatalogIter, SyntheticItem,
};

fn temp_path(label: &str) -> PathBuf {
    let nanos = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map_or(0, |d| d.as_nanos());
    let pid = std::process::id();
    std::env::temp_dir().join(format!("silt_m1_{label}_{pid}_{nanos}"))
}

fn assert_responses_match(
    query_label: &str,
    actual: &silt_engine::SearchResponse,
    expected: &silt_engine::SearchResponse,
) {
    assert_eq!(
        actual.total_hits, expected.total_hits,
        "{query_label}: total_hits mismatch"
    );
    assert_eq!(
        actual.hits.len(),
        expected.hits.len(),
        "{query_label}: hits.len() mismatch"
    );

    for (rank, (got, want)) in actual.hits.iter().zip(expected.hits.iter()).enumerate() {
        assert_eq!(
            got.doc_id, want.doc_id,
            "{query_label}: doc_id mismatch at rank {rank}"
        );
        assert_eq!(
            got.external_id, want.external_id,
            "{query_label}: external_id mismatch at rank {rank}"
        );
        let diff = (got.score - want.score).abs();
        assert!(
            diff <= 1e-5,
            "{query_label}: score mismatch at rank {rank} (got={}, want={}, diff={diff})",
            got.score,
            want.score
        );

        if let Some(explain) = &got.explain {
            let sum_diff = (explain.component_sum() - got.score).abs();
            assert!(
                sum_diff <= 1e-4,
                "{query_label}: explain sum mismatch at rank {rank}"
            );
        }
    }
}

#[test]
fn differential_10k_bm25f_matches_reference_engine_100_percent() {
    let items: Vec<SyntheticItem> =
        SyntheticCatalogIter::with_default_seed(CatalogPreset::Small10k).collect();
    let raw_bytes: usize = items.iter().map(SyntheticItem::approx_byte_len).sum();

    let ref_docs: Vec<ReferenceDocument> = items
        .iter()
        .map(ReferenceDocument::from_synthetic)
        .collect();
    let reference = ReferenceEngine::new(ReferenceSchema::default_ec_catalog(), ref_docs);

    let build_docs: Vec<BuildDocument> = items.iter().map(BuildDocument::from_synthetic).collect();
    let out_path = temp_path("diff10k.silt");
    let stats = build_to_file(&BuildSchema::default_ec_catalog(), &build_docs, &out_path).unwrap();

    assert_eq!(stats.doc_count, 10_000);
    assert_eq!(
        usize::try_from(stats.term_count).unwrap(),
        reference.vocab_size()
    );
    assert!(
        stats.file_bytes <= u64::try_from(raw_bytes).unwrap(),
        "expected compressed .silt ({} B) <= raw ({raw_bytes} B)",
        stats.file_bytes
    );

    let index = Index::open(&out_path).unwrap();
    index.verify_payload().unwrap();
    let info = index.info();
    assert_eq!(info.doc_count, 10_000);
    assert_eq!(info.format_major, 1);

    let queries = [
        ("kanji_2char", "財布", 20, 0),
        ("kanji_1char", "鍋", 20, 0),
        ("hiragana_mug", "まぐかっぷ", 20, 0),
        ("katakana_mug", "マグカップ", 20, 0),
        ("halfwidth_mug", "ﾏｸﾞｶｯﾌﾟ", 20, 0),
        ("multi_term_ja", "まぐかっぷ 陶器", 20, 0),
        ("multi_term_3", "陶器 マグカップ 日本製", 20, 0),
        ("model_ascii", "WH-1000XM5", 20, 0),
        ("model_fullwidth", "ＷＨ－１０００ＸＭ５", 20, 0),
        ("macbook", "Apple MacBook Pro M3", 20, 0),
        ("sushi_tub", "すし桶 寿司", 20, 0),
        ("duplicate_term", "鍋 鍋", 20, 0),
        (
            "unknown_term",
            "ぜったいにそんざいしないたんごxyz999",
            20,
            0,
        ),
        ("mixed_known_unknown", "財布 unknownterm999", 20, 0),
        ("pagination_page2", "マグカップ", 15, 10),
        ("empty_query", "", 25, 5),
        ("outdoor_titan", "スノーピーク チタン マグカップ", 20, 0),
        ("leather_wallet", "イタリアンレザー 本革長財布", 20, 0),
    ];

    let mut scratch = SearchScratch::new();
    let m2_opts = ReferenceSearchOptions::m2_speed_typo_facets();

    for (label, q_text, limit, offset) in queries {
        let query = Query {
            q: q_text.to_owned(),
            limit,
            offset,
            explain: true,
            ..Query::default()
        };
        let actual = index.search_with_scratch(&query, &mut scratch).unwrap();
        let expected = reference.search_with_options(&query, m2_opts).unwrap();
        assert_responses_match(label, &actual, &expected);
    }

    let _ = fs::remove_file(&out_path);
}

#[test]
fn untrusted_and_corrupted_silt_files_never_panic() {
    let items: Vec<SyntheticItem> =
        SyntheticCatalogIter::with_default_seed(CatalogPreset::Custom(64)).collect();
    let docs: Vec<BuildDocument> = items.iter().map(BuildDocument::from_synthetic).collect();
    let (valid_bytes, _) = build_to_bytes(&BuildSchema::default_ec_catalog(), &docs).unwrap();

    // Sanity check valid image.
    let valid_idx = Index::from_bytes(valid_bytes.clone()).unwrap();
    valid_idx.verify_payload().unwrap();

    // 1. Truncated below Header + Footer.
    assert!(Index::from_bytes(valid_bytes[..40].to_vec()).is_err());

    // 2. Bad header magic.
    let mut bad_magic = valid_bytes.clone();
    bad_magic[0] = b'X';
    assert!(matches!(
        Index::from_bytes(bad_magic),
        Err(SiltError::InvalidFormat(_))
    ));

    // 3. Unsupported major version.
    let mut bad_ver = valid_bytes.clone();
    bad_ver[8..10].copy_from_slice(&99_u16.to_le_bytes());
    assert!(matches!(
        Index::from_bytes(bad_ver),
        Err(SiltError::UnsupportedVersion {
            found: 99,
            expected: 1
        })
    ));

    // 4. Corrupted header CRC.
    let mut bad_hcrc = valid_bytes.clone();
    bad_hcrc[20] ^= 0xFF;
    assert!(matches!(
        Index::from_bytes(bad_hcrc),
        Err(SiltError::ChecksumMismatch { .. })
    ));

    // 5. Bad footer magic.
    let mut bad_footer_magic = valid_bytes.clone();
    let last = bad_footer_magic.len().saturating_sub(1);
    bad_footer_magic[last] = b'Z';
    assert!(matches!(
        Index::from_bytes(bad_footer_magic),
        Err(SiltError::InvalidFormat(_))
    ));

    // 6. Corrupted payload byte detected by verify_payload.
    let mut bad_payload = valid_bytes;
    bad_payload[70] ^= 0x01;
    match Index::from_bytes(bad_payload) {
        Err(_) => {}
        Ok(idx) => {
            assert!(matches!(
                idx.verify_payload(),
                Err(SiltError::ChecksumMismatch { .. })
            ));
        }
    }
}

proptest! {
    #[test]
    fn fuzz_random_mutations_and_truncations_never_panic(
        flip_idx in 0_usize..4096,
        flip_mask in 1_u8..=255,
        trunc_len in 0_usize..4096,
    ) {
        let items: Vec<SyntheticItem> =
            SyntheticCatalogIter::with_default_seed(CatalogPreset::Custom(16)).collect();
        let docs: Vec<BuildDocument> = items.iter().map(BuildDocument::from_synthetic).collect();
        let (base, _) = build_to_bytes(&BuildSchema::default_ec_catalog(), &docs).unwrap();

        let mut mutated = base.clone();
        if let Some(pos) = flip_idx.checked_rem(mutated.len()) {
            mutated[pos] ^= flip_mask;
        }
        if let Ok(idx) = Index::from_bytes(mutated) {
            let _ = idx.verify_payload();
            let _ = idx.search(&Query {
                q: "マグカップ".to_owned(),
                explain: true,
                ..Query::default()
            });
        }

        let cut = trunc_len.min(base.len());
        if let Ok(idx) = Index::from_bytes(base[..cut].to_vec()) {
            let _ = idx.verify_payload();
            let _ = idx.search(&Query {
                q: "陶器".to_owned(),
                ..Query::default()
            });
        }
    }
}

#[test]
fn sqlite_and_jsonl_end_to_end_build_and_query() {
    let schema_raw = include_str!("../../../docker/examples/schema.toml");
    let config = SchemaConfig::from_toml_str(schema_raw).unwrap();

    // 1. SQLite E2E
    let db_path = temp_path("source.sqlite");
    let silt_path = temp_path("from_sqlite.silt");
    {
        let conn = Connection::open(&db_path).unwrap();
        conn.execute_batch(
            "CREATE TABLE items (
                id INTEGER PRIMARY KEY,
                title TEXT NOT NULL,
                brand_name TEXT,
                description TEXT,
                category_id INTEGER,
                brand_id INTEGER,
                price_yen INTEGER,
                sales_30d REAL,
                is_deleted INTEGER NOT NULL DEFAULT 0
            );
            INSERT INTO items VALUES
                (101, '陶器 マグカップ 300ml', 'ハリオ', '電子レンジ対応の定番マグカップ', 10, 1, 1800, 120.0, 0),
                (102, 'ソニー WH-1000XM5 ヘッドホン', 'ソニー', 'ノイズキャンセリング対応', 20, 2, 49800, 500.0, 0),
                (103, '削除済み マグカップ', 'テスト', '削除フラグ付き', 10, 1, 900, 1.0, 1);",
        )
        .unwrap();
    }

    let stats = build_from_sqlite(&config, &db_path, &silt_path).unwrap();
    assert_eq!(stats.doc_count, 2);

    let index = Index::open(&silt_path).unwrap();
    index.verify_payload().unwrap();
    let resp = index
        .search(&Query {
            q: "まぐかっぷ".to_owned(),
            explain: true,
            ..Query::default()
        })
        .unwrap();
    assert_eq!(resp.total_hits, 1);
    assert_eq!(resp.hits[0].external_id, 101);

    let _ = fs::remove_file(&db_path);
    let _ = fs::remove_file(&silt_path);

    // 2. JSONL E2E
    let jsonl_path = temp_path("source.jsonl");
    let jsonl_silt_path = temp_path("from_jsonl.silt");
    fs::write(
        &jsonl_path,
        concat!(
            r#"{"id":201,"title":"本革長財布","brand_name":"土屋鞄","description":"イタリアンレザー財布"}"#,
            "\n",
            r#"{"id":202,"title":"ホーロー鍋 24cm","brand_name":"バーミキュラ","description":"IH対応両手鍋"}"#,
            "\n"
        ),
    )
    .unwrap();

    let jstats = build_from_jsonl(&config, &jsonl_path, &jsonl_silt_path).unwrap();
    assert_eq!(jstats.doc_count, 2);

    let jindex = Index::open(&jsonl_silt_path).unwrap();
    jindex.verify_payload().unwrap();
    let jresp = jindex
        .search(&Query {
            q: "財布".to_owned(),
            ..Query::default()
        })
        .unwrap();
    assert_eq!(jresp.total_hits, 1);
    assert_eq!(jresp.hits[0].external_id, 201);

    let _ = fs::remove_file(&jsonl_path);
    let _ = fs::remove_file(&jsonl_silt_path);
}
