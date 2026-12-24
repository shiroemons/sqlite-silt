#![no_main]
#![forbid(unsafe_code)]

use std::sync::OnceLock;

use libfuzzer_sys::fuzz_target;
use silt_builder::{BuildDocument, BuildSchema, build_iter_to_bytes};
use silt_engine::synth::DEFAULT_SEED;
use silt_engine::{
    CatalogPreset, Index, Query, SearchDefaults, SearchPolicy, SearchScratch, SyntheticCatalogIter,
};

fn fixture_index() -> Option<&'static Index> {
    static INDEX: OnceLock<Option<Index>> = OnceLock::new();
    INDEX
        .get_or_init(|| {
            let docs = SyntheticCatalogIter::new(CatalogPreset::Custom(64), DEFAULT_SEED)
                .map(|item| BuildDocument::from_synthetic(&item));
            let schema = BuildSchema {
                search_defaults: SearchDefaults {
                    limit: Some(200),
                    match_all_terms: Some(true),
                    boost: Some([("freshness".to_owned(), 0.3)].into()),
                    ..SearchDefaults::default()
                },
                ..BuildSchema::default_ec_catalog()
            };
            let (bytes, _stats) = build_iter_to_bytes(&schema, docs).ok()?;
            Index::from_bytes(bytes).ok()
        })
        .as_ref()
}

fuzz_target!(|data: &[u8]| {
    let Ok(query) = serde_json::from_slice::<Query>(data) else {
        return;
    };

    let _ = query.validate();
    if let Some(index) = fixture_index() {
        let mut scratch = SearchScratch::new();
        let _ = index.search_with_scratch(&query, &mut scratch);

        // The same JSON, with the defaults of the index for what it leaves out.
        let Ok(json) = std::str::from_utf8(data) else {
            return;
        };
        if let Ok(query) = index.query_from_json(json) {
            let _ = index.search_with_scratch(&query, &mut scratch);
        }
        let policy = SearchPolicy::strict_public();
        if let Ok(query) = index.query_from_json_with_policy(json, &policy) {
            let _ = index.search_with_policy(&query, &policy);
        }
    }
});
