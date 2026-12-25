#![no_main]
#![forbid(unsafe_code)]

use libfuzzer_sys::fuzz_target;
use silt_engine::{Index, Query, SearchPolicy, SearchScratch};

fuzz_target!(|data: &[u8]| {
    let Ok(index) = Index::from_bytes(data.to_vec()) else {
        return;
    };

    let _info = index.info();
    let _verified = index.verify_payload();
    let _defaults = index
        .search_defaults()
        .check_with_policy(&SearchPolicy::strict_public());

    let mut scratch = SearchScratch::new();
    // Kana, ASCII, and kanji tokens read the infix dictionary in different ways.
    // The quoted phrase reads the positions.
    for q in ["まぐかっぷ", "book", "長財布", "\"まぐかっぷ\""] {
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
    let _ = index.search_with_scratch(&index.default_query(), &mut scratch);
});
