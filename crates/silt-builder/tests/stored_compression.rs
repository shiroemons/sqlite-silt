#![forbid(unsafe_code)]
//! Stored documents must read back identically from the compressed section
//! (`SectionKind::CompressedStoredDocs`), the plain section, and indexes written by v0.7.1.

use std::collections::BTreeMap;

use serde_json::{Value, json};
use silt_builder::{BuildDocument, BuildSchema, build_iter_to_bytes};
use silt_engine::format::{FileFooter, FileHeader, SectionKind, TOC_ENTRY_SIZE, TocEntry, crc32c};
use silt_engine::stored::MAX_COMPRESSED_BLOCK_LEN;
use silt_engine::{
    CatalogPreset, DocId, FOOTER_SIZE, Index, Query, SiltError, SyntheticCatalogIter,
};

/// Written by `silt build` v0.7.1: 24 documents, plain stored fields, no positions.
const V0_7_1_INDEX: &[u8] = include_bytes!("fixtures/stored-v0.7.1.bin");

type Fields = BTreeMap<String, Value>;

fn build(documents: &[BuildDocument], compress_stored: bool) -> Result<Vec<u8>, String> {
    let schema = BuildSchema {
        compress_stored,
        ..BuildSchema::default_ec_catalog_with_stored()
    };
    build_iter_to_bytes(&schema, documents.iter().cloned())
        .map(|(bytes, _)| bytes)
        .map_err(|err| err.to_string())
}

fn open(bytes: &[u8]) -> Result<Index, String> {
    let index = Index::from_bytes(bytes.to_vec()).map_err(|err| err.to_string())?;
    index.verify_payload().map_err(|err| err.to_string())?;
    Ok(index)
}

fn catalog(count: u32) -> Vec<BuildDocument> {
    SyntheticCatalogIter::with_default_seed(CatalogPreset::Custom(count))
        .map(|item| BuildDocument::from_synthetic_with_stored(&item))
        .collect()
}

/// Text without repetitions, so that compression cannot shrink it.
fn noise(len: usize) -> String {
    let mut state = 0x9E37_79B9_7F4A_7C15_u64;
    let mut out = String::with_capacity(len);
    while out.len() < len {
        state ^= state << 13;
        state ^= state >> 7;
        state ^= state << 17;
        out.extend(char::from_u32(
            u32::try_from(state % 20_000)
                .unwrap_or(0)
                .saturating_add(0x4E00),
        ));
    }
    out
}

/// A catalog whose stored fields also cover empty, long, and incompressible documents.
fn uneven_catalog() -> Vec<BuildDocument> {
    let mut documents = catalog(300);
    let special: [(usize, Fields); 6] = [
        (0, Fields::new()),
        (41, BTreeMap::from([("title".to_owned(), json!(""))])),
        (
            42,
            BTreeMap::from([("title".to_owned(), json!(noise(9_000)))]),
        ),
        (
            43,
            BTreeMap::from([(
                "title".to_owned(),
                json!("長い本文\n\"引用\" ".repeat(MAX_COMPRESSED_BLOCK_LEN / 16)),
            )]),
        ),
        (
            44,
            BTreeMap::from([("tags".to_owned(), json!({"a": [1, null, true, "x"]}))]),
        ),
        (299, Fields::new()),
    ];
    for (doc, fields) in special {
        if let Some(document) = documents.get_mut(doc) {
            document.stored_fields = fields;
        }
    }
    documents
}

fn section(bytes: &[u8], kind: SectionKind) -> Result<Option<TocEntry>, String> {
    let header = FileHeader::decode(bytes).map_err(|err| err.to_string())?;
    let start = usize::try_from(header.toc_offset.as_u64()).map_err(|err| err.to_string())?;
    let len = usize::try_from(header.toc_len).map_err(|err| err.to_string())?;
    let toc = bytes
        .get(start..start.saturating_add(len))
        .ok_or("TOC is truncated")?;
    for entry in toc.as_chunks::<TOC_ENTRY_SIZE>().0 {
        let entry = TocEntry::decode(entry).map_err(|err| err.to_string())?;
        if entry.kind == kind {
            return Ok(Some(entry));
        }
    }
    Ok(None)
}

/// Overwrites `value` at `offset` inside the compressed stored documents section.
fn patched(bytes: &[u8], offset: usize, value: &[u8]) -> Result<Vec<u8>, String> {
    let entry = section(bytes, SectionKind::CompressedStoredDocs)?.ok_or("section is missing")?;
    let start = usize::try_from(entry.offset.as_u64())
        .map_err(|err| err.to_string())?
        .saturating_add(offset);
    let mut out = bytes.to_vec();
    out.get_mut(start..start.saturating_add(value.len()))
        .ok_or("patch is out of bounds")?
        .copy_from_slice(value);
    Ok(out)
}

fn queries() -> Result<Vec<Query>, String> {
    [
        r#"{"q":"","limit":300,"attributes_to_retrieve":["*"]}"#,
        r#"{"q":"マグカップ","limit":50,"attributes_to_retrieve":["*"],"highlight":true}"#,
        r#"{"q":"マグカップ","limit":50,"highlight":true}"#,
        r#"{"q":"マグ","limit":50,"attributes_to_retrieve":["title","price_yen"]}"#,
        r#"{"q":"マグ","limit":50,"attributes_to_retrieve":["*","-title"],"attributes_to_highlight":["title"],"highlight":true}"#,
        r#"{"q":"マグ","limit":50,"attributes_to_retrieve":[],"attributes_to_snippet":["description:3"]}"#,
        r#"{"q":"","limit":300,"attributes_to_retrieve":["price_yen"],"attributes_to_highlight":["tags.a"],"highlight":true}"#,
        r#"{"q":"\"陶器 マグカップ\"","limit":50,"advanced_syntax":true,"attributes_to_retrieve":["*"]}"#,
    ]
    .iter()
    .map(|raw| Query::from_json_str(raw).map_err(|err| err.to_string()))
    .collect()
}

#[test]
fn every_document_reads_back_from_both_sections() {
    let documents = uneven_catalog();
    for compress in [true, false] {
        let index = open(&build(&documents, compress).unwrap()).unwrap();
        // Stepping by a coprime visits every document, always leaving the block just decoded.
        for step in 0..documents.len() {
            let doc = step * 101 % documents.len();
            let doc_id = DocId(u32::try_from(doc).unwrap());
            assert_eq!(
                index.read_stored_doc(doc_id).unwrap().as_ref(),
                documents.get(doc).map(|document| &document.stored_fields),
                "compress={compress} doc={doc}"
            );
        }
        let past_end = DocId(u32::try_from(documents.len()).unwrap());
        assert!(index.read_stored_doc(past_end).is_err());
    }
}

#[test]
fn compressed_and_plain_indexes_answer_identically() {
    let documents = uneven_catalog();
    let compressed = open(&build(&documents, true).unwrap()).unwrap();
    let plain = open(&build(&documents, false).unwrap()).unwrap();
    for query in queries().unwrap() {
        let expected = plain.search(&query).unwrap();
        assert!(expected.total_hits > 0, "{query:?}");
        assert_eq!(compressed.search(&query).unwrap(), expected, "{query:?}");
    }
}

#[test]
fn compression_replaces_the_plain_section_and_shrinks_it() {
    let documents = catalog(2_000);
    let compressed = build(&documents, true).unwrap();
    let plain = build(&documents, false).unwrap();
    assert_eq!(section(&compressed, SectionKind::StoredDocs), Ok(None));
    assert_eq!(section(&plain, SectionKind::CompressedStoredDocs), Ok(None));
    let small = section(&compressed, SectionKind::CompressedStoredDocs)
        .unwrap()
        .unwrap();
    let large = section(&plain, SectionKind::StoredDocs).unwrap().unwrap();
    assert!(
        small.len * 2 < large.len,
        "{} bytes compressed, {} bytes plain",
        small.len,
        large.len
    );
}

#[test]
fn small_and_empty_catalogs_round_trip() {
    for count in [0, 1, 2] {
        let documents = catalog(count);
        let index = open(&build(&documents, true).unwrap()).unwrap();
        for (doc, document) in documents.iter().enumerate() {
            let doc_id = DocId(u32::try_from(doc).unwrap());
            assert_eq!(
                index.read_stored_doc(doc_id).unwrap().as_ref(),
                Some(&document.stored_fields)
            );
        }
    }
}

#[test]
fn indexes_written_by_v0_7_1_still_open_and_answer() {
    let index = open(V0_7_1_INDEX).unwrap();
    assert_eq!(index.info().doc_count, 24);
    assert_eq!(
        index.read_stored_doc(DocId(0)).unwrap().unwrap(),
        BTreeMap::from([
            ("brand".to_owned(), json!("有田焼")),
            ("price_yen".to_owned(), json!(537)),
            ("tags".to_owned(), json!(["t1", "セール"])),
            ("title".to_owned(), json!("耐熱 ガラス コーヒーカップ 1")),
        ])
    );

    // Without positions, the phrase is verified against the stored text.
    let query = Query::from_json_str(
        r#"{"q":"\"耐熱 ガラス\"","advanced_syntax":true,"attributes_to_retrieve":["title"],"highlight":true}"#,
    )
    .unwrap();
    let response = index.search(&query).unwrap();
    assert_eq!(response.total_hits, 5);
    let hit = response.hits.first().unwrap();
    assert_eq!(
        hit.fields.as_ref().unwrap().keys().collect::<Vec<_>>(),
        ["title"]
    );
    assert!(
        hit.highlights
            .as_ref()
            .unwrap()
            .get("title")
            .unwrap()
            .starts_with("<em>耐熱</em> <em>ガラス</em>")
    );
}

#[test]
fn both_sections_at_once_are_rejected() {
    let mut bytes = build(&catalog(50), true).unwrap();
    let header = FileHeader::decode(&bytes).unwrap();
    let toc = usize::try_from(header.toc_offset.as_u64()).unwrap();
    // Relabel the kana infix dictionary: opening an index does not read its contents.
    let kana_infix = SectionKind::KanaInfix.as_u32().to_le_bytes();
    let entry = (toc..bytes.len())
        .step_by(TOC_ENTRY_SIZE)
        .find(|&at| bytes.get(at..at + 4) == Some(&kana_infix))
        .unwrap();
    bytes
        .get_mut(entry..entry + 4)
        .unwrap()
        .copy_from_slice(&SectionKind::StoredDocs.as_u32().to_le_bytes());
    let error = Index::from_bytes(bytes).unwrap_err().to_string();
    assert!(error.contains("both plain and compressed"), "{error}");
}

#[test]
fn invalid_block_tables_are_rejected() {
    let valid = build(&catalog(200), true).unwrap();
    // Layout: block_count u32, dictionary_len u32, then (first_doc u32, raw_len u32, end u64).
    for (what, offset, value) in [
        ("no blocks", 0, 0_u32),
        ("table past the end", 0, u32::MAX),
        ("dictionary past the end", 4, 60_000),
        ("dictionary over the limit", 4, u32::MAX),
        ("first block starts late", 8, 1),
    ] {
        let bytes = patched(&valid, offset, &value.to_le_bytes()).unwrap();
        assert!(Index::from_bytes(bytes).is_err(), "{what}");
    }

    for (what, offset, value) in [
        ("raw length is not the decoded length", 12, 1_u32),
        ("raw length over the limit", 12, u32::MAX),
        ("second block starts at the first document", 24, 0),
        ("first block ends past the section", 16, u32::MAX),
    ] {
        let bytes = patched(&valid, offset, &value.to_le_bytes()).unwrap();
        let index = Index::from_bytes(bytes).unwrap();
        assert!(index.read_stored_doc(DocId(0)).is_err(), "{what}");
        // Blocks that were not touched stay readable.
        assert!(index.read_stored_doc(DocId(199)).is_ok(), "{what}");
    }
}

#[test]
fn verification_rejects_invalid_internal_boundaries_even_with_valid_checksums()
-> Result<(), Box<dyn std::error::Error>> {
    for (kind, offset, value) in [
        (SectionKind::StoredDocs, 16_usize, 0_u64),
        (SectionKind::Positions, 16, 0),
        (SectionKind::StoredDocs, 8, u64::MAX),
        (SectionKind::Positions, 8, u64::MAX),
        (SectionKind::CompressedStoredDocs, 24, 0),
    ] {
        let schema = BuildSchema {
            store_positions: true,
            compress_stored: kind == SectionKind::CompressedStoredDocs,
            ..BuildSchema::default_ec_catalog_with_stored()
        };
        let (mut bytes, _) = build_iter_to_bytes(&schema, catalog(200))?;
        let header = FileHeader::decode(&bytes)?;
        let toc_start = usize::try_from(header.toc_offset.as_u64())?;
        let end = bytes
            .len()
            .checked_sub(FOOTER_SIZE)
            .ok_or("missing footer")?;
        let (payload, footer) = bytes.split_at_mut_checked(end).ok_or("missing payload")?;
        let (data, toc) = payload
            .split_at_mut_checked(toc_start)
            .ok_or("missing TOC")?;
        let mut found = false;
        for slot in toc.as_chunks_mut::<TOC_ENTRY_SIZE>().0 {
            let mut entry = TocEntry::decode(slot)?;
            if entry.kind == kind {
                let start = usize::try_from(entry.offset.as_u64())?;
                let end = start
                    .checked_add(usize::try_from(entry.len)?)
                    .ok_or("overflow")?;
                let section = data.get_mut(start..end).ok_or("missing section")?;
                section
                    .get_mut(offset..offset.saturating_add(8))
                    .ok_or("missing offset")?
                    .copy_from_slice(&value.to_le_bytes());
                entry.crc32c = crc32c(section);
                *slot = entry.encode();
                found = true;
            }
        }
        assert!(found);
        footer.copy_from_slice(
            &FileFooter {
                payload_crc32c: crc32c(payload),
                toc_offset: header.toc_offset,
            }
            .encode(),
        );
        let index = Index::from_bytes(bytes)?;
        assert!(
            matches!(index.verify_payload(), Err(SiltError::InvalidFormat(_))),
            "{kind:?} at {offset}"
        );
    }
    Ok(())
}

#[test]
fn damaged_sections_never_panic() {
    let documents = catalog(24);
    let valid = build(&documents, true).unwrap();
    let entry = section(&valid, SectionKind::CompressedStoredDocs)
        .unwrap()
        .unwrap();
    let mut rejected = 0;
    for offset in 0..usize::try_from(entry.len).unwrap() {
        let byte = [0x00, 0x7F, 0xFF][offset % 3];
        let Ok(index) = Index::from_bytes(patched(&valid, offset, &[byte]).unwrap()) else {
            rejected += 1;
            continue;
        };
        for doc in 0..24 {
            rejected += usize::from(index.read_stored_doc(DocId(doc)).is_err());
        }
    }
    assert!(rejected > 0, "damage must be noticed");
}
