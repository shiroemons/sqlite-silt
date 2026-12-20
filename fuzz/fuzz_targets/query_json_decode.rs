#![no_main]
#![forbid(unsafe_code)]

use std::sync::OnceLock;

use libfuzzer_sys::fuzz_target;
use silt_builder::{BuildDocument, BuildSchema, build_iter_to_bytes};
use silt_engine::synth::DEFAULT_SEED;
use silt_engine::{CatalogPreset, Index, Query, SearchScratch, SyntheticCatalogIter};

fn fixture_index() -> Option<&'static Index> {
    static INDEX: OnceLock<Option<Index>> = OnceLock::new();
    INDEX
        .get_or_init(|| {
            let docs = SyntheticCatalogIter::new(CatalogPreset::Custom(64), DEFAULT_SEED)
                .map(|item| BuildDocument::from_synthetic(&item));
            let (bytes, _stats) =
                build_iter_to_bytes(&BuildSchema::default_ec_catalog(), docs).ok()?;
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
    }
});
