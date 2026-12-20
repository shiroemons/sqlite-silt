#![no_main]
#![forbid(unsafe_code)]

use libfuzzer_sys::fuzz_target;
use silt_engine::{Index, Query, SearchScratch};

fuzz_target!(|data: &[u8]| {
    let Ok(index) = Index::from_bytes(data.to_vec()) else {
        return;
    };

    let _info = index.info();
    let _verified = index.verify_payload();

    let probe = Query {
        q: "まぐかっぷ".to_owned(),
        facets: vec!["category_id".to_owned()],
        limit: 10,
        explain: true,
        ..Query::default()
    };
    let mut scratch = SearchScratch::new();
    let _ = index.search_with_scratch(&probe, &mut scratch);
});
