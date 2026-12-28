#![forbid(unsafe_code)]
//! 保存幅の選択で検索の意味、スコア、順序が変わらないことを確認する。

use std::collections::BTreeMap;
use std::error::Error;

use silt_builder::{BuildDocument, BuildSchema, FastFieldValue, SchemaConfig, build_to_bytes};
use silt_engine::format::{EXTERNAL_ID_COLUMN, TOC_ENTRY_SIZE};
use silt_engine::{FileHeader, GeoPoint, Index, Query, SectionKind, SiltError, TocEntry};

const SCHEMA: &str = r#"
compact = true
store_positions = true
[source]
id_column = "id"
[tokenizer]
preset = "ja_en_default"
[[fields.text]]
name = "title"
weight = 1.0
ascii_substring = true
[[fields.fast]]
name = "rating"
type = "u32"
[[fields.fast]]
name = "price"
type = "i64"
[[fields.fast]]
name = "large"
type = "i64"
[[fields.fast]]
name = "latitude"
type = "f64"
"#;

fn schema() -> silt_builder::Result<BuildSchema> {
    BuildSchema::from_config(&SchemaConfig::from_toml_str(SCHEMA)?)
}

fn documents() -> Vec<BuildDocument> {
    (0_u32..301)
        .rev()
        .map(|i| {
            let lat = f64::from(i) / 10.0;
            BuildDocument {
                external_id: i64::from(i).saturating_add(65_536),
                text_fields: vec![format!(
                    "common 東京 wh-{i:04} {}",
                    "cup ".repeat(if i == 0 { 256 } else { 1 })
                )],
                facet_values: Vec::new(),
                fast_values: vec![
                    FastFieldValue::U32(i % 6),
                    FastFieldValue::I64(i64::from(i).saturating_add(65_235)),
                    FastFieldValue::I64(if i == 0 {
                        -1
                    } else {
                        i64::MAX.saturating_sub(i64::from(i))
                    }),
                    FastFieldValue::F64(lat),
                ],
                stored_fields: BTreeMap::new(),
                geo: Some(GeoPoint::new(lat, 139.0)),
            }
        })
        .collect()
}

#[test]
fn exact_results_with_mixed_widths_and_unsorted_ids() -> Result<(), Box<dyn Error>> {
    let mut schema = schema()?;
    let docs = documents();
    let (compact, small) = build_to_bytes(&schema, &docs)?;
    schema.compact = false;
    let (plain, full) = build_to_bytes(&schema, &docs)?;
    assert!(small.file_bytes < full.file_bytes);
    let compact = Index::from_bytes(compact)?;
    let plain = Index::from_bytes(plain)?;
    compact.verify_payload()?;
    let column = |name| {
        compact
            .metadata()
            .fast_fields
            .iter()
            .find(|col| col.name == name)
            .ok_or("missing column")
    };
    for (name, width) in [
        (EXTERNAL_ID_COLUMN, 4),
        ("__dl_0", 2),
        ("rating", 1),
        ("price", 2),
        ("large", 8),
        ("latitude", 8),
    ] {
        assert_eq!(column(name)?.len, 301 * width, "{name}");
    }
    assert_eq!(column("latitude")?.offset, column("__geo_lat")?.offset);
    assert_eq!(compact.fast_field_bounds()?, plain.fast_field_bounds()?);
    for term in ["common", "cup", "wh-0289", "東京"] {
        let actual = compact.lookup_term(term)?;
        assert!(actual.is_some(), "{term}");
        assert_eq!(actual, plain.lookup_term(term)?);
    }
    for raw in [
        r#"{"q":"common","limit":301,"explain":true}"#,
        r#"{"q":"028","filter":{"price":{"gte":65240}},"sort":["price:desc"]}"#,
        r#"{"q":"\"common 東京\"","advanced_syntax":true,"sort":["rating:asc","price:desc"]}"#,
        r#"{"q":"cup","sort":["rating:desc"],"rating_facets":["rating"],"facet_stats":["*"]}"#,
        r#"{"filters":"price >= 65237 AND rating < 4","distinct":{"field":"rating","max_per_group":2}}"#,
        r#"{"filters":"large > 9223372036854775804 OR large < 0","sort":["large:asc"]}"#,
        r#"{"around_lat_lng":"10,139","around_radius":50000,"get_ranking_info":true}"#,
        r#"{"q":"common","pin":[65536,65766],"exclude":[65555],"boost":{"price":0.7}}"#,
    ] {
        let query = Query::from_json_str(raw)?;
        let expected = plain.search(&query)?;
        assert!(expected.total_hits > 0, "{raw}");
        assert_eq!(compact.search(&query)?, expected, "{raw}");
    }
    Ok(())
}

#[test]
fn negative_and_large_ids_survive_and_empty_columns_stay_empty() -> Result<(), Box<dyn Error>> {
    let schema = schema()?;
    let mut docs = documents();
    docs.truncate(3);
    for (doc, id) in docs.iter_mut().zip([i64::MIN, 0, i64::MAX]) {
        doc.external_id = id;
    }
    let index = Index::from_bytes(build_to_bytes(&schema, &docs)?.0)?;
    let hits = index.search(&Query::default())?.hits;
    assert_eq!(
        hits.iter().map(|h| h.external_id).collect::<Vec<_>>(),
        [i64::MIN, 0, i64::MAX]
    );
    let empty = Index::from_bytes(build_to_bytes(&schema, &[])?.0)?;
    empty.verify_payload()?;
    assert_eq!(empty.search(&Query::default())?.total_hits, 0);
    Ok(())
}

#[test]
fn corrupt_compact_tables_fail_at_open_or_lookup() -> Result<(), Box<dyn Error>> {
    let (bytes, _) = build_to_bytes(&schema()?, &documents())?;
    let header = FileHeader::decode(&bytes)?;
    let toc = usize::try_from(header.toc_offset.as_u64())?;
    let mut bad_terms = bytes.clone();
    let mut bad_columns = bytes.clone();
    let mut conflicting = bytes.clone();
    for (idx, raw) in bytes
        .get(toc..)
        .ok_or("missing toc")?
        .as_chunks::<TOC_ENTRY_SIZE>()
        .0
        .iter()
        .enumerate()
    {
        let entry = TocEntry::decode(raw)?;
        let at = toc.saturating_add(idx.saturating_mul(TOC_ENTRY_SIZE));
        let tag = |buf: &mut [u8], kind: SectionKind| -> Result<(), Box<dyn Error>> {
            buf.get_mut(at..at.saturating_add(4))
                .ok_or("missing tag")?
                .copy_from_slice(&kind.as_u32().to_le_bytes());
            Ok(())
        };
        match entry.kind {
            SectionKind::CompactTermTable => {
                let start = usize::try_from(entry.offset.as_u64())?;
                bad_terms
                    .get_mut(start..start.saturating_add(8))
                    .ok_or("missing slot")?
                    .copy_from_slice(&[255, 255, 255, 255, 0, 0, 0, 0]);
            }
            SectionKind::CompactFastFields => tag(&mut bad_columns, SectionKind::FastFields)?,
            SectionKind::Positions => tag(&mut conflicting, SectionKind::TermTable)?,
            _ => {}
        }
    }
    assert!(Index::from_bytes(bad_columns).is_err());
    assert!(Index::from_bytes(conflicting).is_err());
    let broken = Index::from_bytes(bad_terms)?;
    assert!(matches!(
        broken.lookup_term("common"),
        Err(SiltError::InvalidFormat(_))
    ));
    Ok(())
}
