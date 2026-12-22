#![forbid(unsafe_code)]
//! Terms with equal posting lists share one, which must change nothing but the size of the index.

use silt_builder::{BuildDocument, BuildError, BuildSchema, Result, build_to_bytes};
use silt_engine::{
    CatalogPreset, Index, Query, SectionKind, SyntheticCatalogIter, TypoToleranceMode,
};

/// Builds a catalog in which every document has `words` words that occur nowhere else.
fn index_with_unique_words(words: usize) -> Result<Index> {
    let docs: Vec<BuildDocument> =
        SyntheticCatalogIter::with_default_seed(CatalogPreset::Custom(300))
            .enumerate()
            .map(|(idx, mut item)| {
                let unique: Vec<String> = (0..words).map(|word| format!("w{word}x{idx}")).collect();
                item.title = unique.join(" ");
                BuildDocument::from_synthetic(&item)
            })
            .collect();
    let (bytes, _) = build_to_bytes(&BuildSchema::default_ec_catalog(), &docs)?;
    Index::from_bytes(bytes).map_err(BuildError::from)
}

fn section_len(index: &Index, kind: SectionKind) -> u64 {
    let sections = index.info().sections;
    let section = sections.iter().find(|section| section.kind == kind);
    section.map_or(0, |section| section.len)
}

#[test]
fn unique_words_of_one_document_cost_one_posting_list() -> Result<()> {
    let one = index_with_unique_words(1)?;
    let four = index_with_unique_words(4)?;

    let terms = |index| section_len(index, SectionKind::TermTable);
    assert!(terms(&four) > terms(&one));
    assert_eq!(
        section_len(&four, SectionKind::Postings),
        section_len(&one, SectionKind::Postings)
    );
    for idx in [0_u32, 1, 128, 299] {
        for word in 0..4 {
            let query = Query {
                q: format!("w{word}x{idx}"),
                typo_tolerance: TypoToleranceMode::False,
                ..Query::default()
            };
            let hits = four.search(&query)?.hits;
            assert!(
                hits.first().is_some_and(|hit| hit.doc_id.as_u32() == idx),
                "{} must find document {idx}: {hits:?}",
                query.q
            );
        }
    }
    Ok(())
}
