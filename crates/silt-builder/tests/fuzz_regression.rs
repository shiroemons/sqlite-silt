#![forbid(unsafe_code)]
//! Deterministic & property-based fuzz regression suite mirroring `fuzz/fuzz_targets/`.
//!
//! Ensures untrusted `.silt` binaries and adversarial `Query` JSON inputs never panic on stable Rust
//! under `just check`, complementing the libFuzzer targets in `fuzz/`.

use std::sync::OnceLock;

use proptest::prelude::*;
use silt_builder::{BuildDocument, BuildSchema, build_iter_to_bytes};
use silt_engine::synth::DEFAULT_SEED;
use silt_engine::{CatalogPreset, Index, Query, SearchScratch, SyntheticCatalogIter};

fn build_fixture_bytes() -> &'static [u8] {
    static BYTES: OnceLock<Vec<u8>> = OnceLock::new();
    BYTES
        .get_or_init(|| {
            let docs = SyntheticCatalogIter::new(CatalogPreset::Custom(64), DEFAULT_SEED)
                .map(|item| BuildDocument::from_synthetic(&item));
            let schema = BuildSchema {
                kana_infix: true,
                store_positions: true,
                ..BuildSchema::default_ec_catalog()
            };
            build_iter_to_bytes(&schema, docs).map_or_else(|_| Vec::new(), |(bytes, _)| bytes)
        })
        .as_slice()
}

fn fixture_index() -> Option<&'static Index> {
    static INDEX: OnceLock<Option<Index>> = OnceLock::new();
    INDEX
        .get_or_init(|| Index::from_bytes(build_fixture_bytes().to_vec()).ok())
        .as_ref()
}

fn exercise_binary_fuzz_target(bytes: Vec<u8>) {
    let Ok(index) = Index::from_bytes(bytes) else {
        return;
    };
    let _info = index.info();
    let _verified = index.verify_payload();
    let mut scratch = SearchScratch::new();
    // `かっぷ`, `book`, and `長財布` read the infix dictionary, `へっどぽん` also runs its typo fallback.
    // The quoted phrase reads the positions.
    for q in [
        "まぐかっぷ",
        "かっぷ",
        "book",
        "長財布",
        "へっどぽん",
        "\"まぐかっぷ\"",
    ] {
        let probe = Query {
            q: q.to_owned(),
            facets: vec!["category_id".to_owned()],
            limit: 10,
            explain: true,
            advanced_syntax: true,
            ..Query::default()
        };
        let _ = index.search_with_scratch(&probe, &mut scratch);
    }
}

fn exercise_query_json_fuzz_target(bytes: &[u8]) {
    let Ok(query) = serde_json::from_slice::<Query>(bytes) else {
        return;
    };
    let _ = query.validate();
    if let Some(index) = fixture_index() {
        let mut scratch = SearchScratch::new();
        let _ = index.search_with_scratch(&query, &mut scratch);
    }
}

#[test]
fn mutated_and_truncated_silt_binaries_never_panic() {
    let valid = build_fixture_bytes();
    assert!(
        !valid.is_empty(),
        "fixture .silt bytes should build cleanly"
    );

    // 1) Boundary truncations.
    let trunc_points = [
        0,
        1,
        8,
        15,
        16,
        63,
        64,
        65,
        88,
        valid.len() / 4,
        valid.len() / 2,
        valid.len().saturating_sub(17),
        valid.len().saturating_sub(16),
        valid.len().saturating_sub(1),
    ];
    for cut in trunc_points {
        if let Some(prefix) = valid.get(..cut) {
            exercise_binary_fuzz_target(prefix.to_vec());
        }
    }

    // 2) Deterministic byte-flip mutations distributed across header, TOC, all sections, and footer.
    let step = (valid.len() / 256).max(1);
    for idx in (0..valid.len()).step_by(step) {
        let mut mutated = valid.to_vec();
        if let Some(slot) = mutated.get_mut(idx) {
            *slot ^= 0xFF;
        }
        exercise_binary_fuzz_target(mutated);
    }

    // 3) Trailing garbage bytes appended to a valid snapshot.
    let mut extended = valid.to_vec();
    extended.extend_from_slice(&[0xDE, 0xAD, 0xBE, 0xEF, 0, 0, 0, 0]);
    exercise_binary_fuzz_target(extended);
}

#[test]
fn adversarial_query_json_payloads_never_panic() {
    assert!(
        fixture_index().is_some(),
        "fixture index should open cleanly"
    );

    let cases: &[&str] = &[
        "",
        "null",
        "[]",
        "{}",
        r#"{"q":""}"#,
        r#"{"q":"まぐかっぷ","limit":0}"#,
        r#"{"q":"まぐかっぷ","limit":999999999999}"#,
        r#"{"q":"まぐかっぷ","offset":999999999999,"limit":10}"#,
        r#"{"q":"まぐかっぷ","candidate_limit":0,"limit":10}"#,
        r#"{"q":"まぐかっぷ","facet_limit":0,"facets":["category_id"]}"#,
        r#"{"q":"まぐかっぷ","facets":["nonexistent_field","","\u0000"]}"#,
        r#"{"q":"まぐかっぷ","filter":{"unknown":[1,2,3],"price_yen":{"gte":1e308,"lte":-1e308}}}"#,
        r#"{"q":"まぐかっぷ","boost":{"unknown":1e300,"sales_30d":-1e300}}"#,
        r#"{"q":"まぐかっぷ","affinity":{"":1.0,"bad_no_colon":2.0,"category_id:notanint":3.0,"category_id:10":1e200}}"#,
        r#"{"q":"まぐかっぷ","diversity":{"field":"","max_per_window":0,"window":0}}"#,
        r#"{"q":"まぐかっぷ","diversity":{"field":"brand_id","max_per_window":0,"window":100000}}"#,
        r#"{"q":"まぐかっぷ","pin":[100000,100000,-1,9223372036854775807],"exclude":[100000,-9223372036854775808],"pin_ignore_filters":true,"explain":true}"#,
        r#"{"q":"😀🔥\u0000\u001f ａｂｃ１２３ ﾊﾝｶｸｶﾅ テストテストテストテストテストテスト"}"#,
    ];

    for payload in cases {
        exercise_query_json_fuzz_target(payload.as_bytes());
    }
}

proptest! {
    #![proptest_config(ProptestConfig::with_cases(128))]

    #[test]
    fn arbitrary_bytes_never_panic_silt_binary_parser(data in proptest::collection::vec(any::<u8>(), 0..2048)) {
        exercise_binary_fuzz_target(data);
    }

    #[test]
    fn arbitrary_utf8_never_panics_query_json_decoder(text in ".*") {
        exercise_query_json_fuzz_target(text.as_bytes());
    }

    #[test]
    fn fuzzed_query_fields_never_panic_search(
        q in ".*",
        limit in 0_usize..256,
        offset in 0_usize..256,
        facet_limit in 0_usize..64,
        candidate_limit in 0_usize..512,
        explain in any::<bool>(),
        pin_ignore_filters in any::<bool>(),
    ) {
        let query = Query {
            q,
            limit,
            offset,
            facet_limit,
            candidate_limit,
            explain,
            pin_ignore_filters,
            ..Query::default()
        };
        if let Ok(json_bytes) = serde_json::to_vec(&query) {
            exercise_query_json_fuzz_target(&json_bytes);
        }
    }
}
