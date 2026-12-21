#![forbid(unsafe_code)]
//! Integration tests for `.csv`, `.tsv`, and `.xlsx` import and schema inference.

use std::collections::BTreeMap;
use std::fmt::Write as _;
use std::fs;
use std::path::{Path, PathBuf};
use std::time::{SystemTime, UNIX_EPOCH};

use silt_builder::{
    AUTO_ROW_ID_COLUMN, ImportOptions, SchemaConfig, build_from_csv, build_from_path,
    build_from_tsv, build_from_xlsx, infer_schema_from_csv, infer_schema_from_path,
    infer_schema_from_tsv, infer_schema_from_xlsx,
};
use silt_engine::{FilterPredicate, Index, Query, SortOrder, SortSpec};

fn temp_path(stem: &str, ext: &str) -> PathBuf {
    let nanos = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map_or(0, |d| d.as_nanos());
    let pid = std::process::id();
    std::env::temp_dir().join(format!("silt_tabular_{stem}_{pid}_{nanos}.{ext}"))
}

/// Writes an uncompressed (STORE method = 0) ZIP archive from `(name, content)` pairs using
/// `crc32fast::hash`, allowing tests to construct valid `.xlsx` files without extra crates.
fn write_store_zip(path: &Path, entries: &[(&str, &[u8])]) -> std::io::Result<()> {
    let mut out: Vec<u8> = Vec::new();
    let mut central: Vec<u8> = Vec::new();

    for &(name, data) in entries {
        let name_bytes = name.as_bytes();
        let crc = crc32fast::hash(data);
        let size = u32::try_from(data.len()).unwrap_or(0);
        let name_len = u16::try_from(name_bytes.len()).unwrap_or(0);
        let local_offset = u32::try_from(out.len()).unwrap_or(0);

        // Local file header
        out.extend_from_slice(&0x0403_4b50_u32.to_le_bytes());
        out.extend_from_slice(&20_u16.to_le_bytes()); // version needed
        out.extend_from_slice(&0_u16.to_le_bytes()); // flags
        out.extend_from_slice(&0_u16.to_le_bytes()); // method = STORE
        out.extend_from_slice(&0_u16.to_le_bytes()); // mod time
        out.extend_from_slice(&0_u16.to_le_bytes()); // mod date
        out.extend_from_slice(&crc.to_le_bytes());
        out.extend_from_slice(&size.to_le_bytes());
        out.extend_from_slice(&size.to_le_bytes());
        out.extend_from_slice(&name_len.to_le_bytes());
        out.extend_from_slice(&0_u16.to_le_bytes()); // extra len
        out.extend_from_slice(name_bytes);
        out.extend_from_slice(data);

        // Central directory file header
        central.extend_from_slice(&0x0201_4b50_u32.to_le_bytes());
        central.extend_from_slice(&20_u16.to_le_bytes()); // version made by
        central.extend_from_slice(&20_u16.to_le_bytes()); // version needed
        central.extend_from_slice(&0_u16.to_le_bytes()); // flags
        central.extend_from_slice(&0_u16.to_le_bytes()); // method = STORE
        central.extend_from_slice(&0_u16.to_le_bytes()); // mod time
        central.extend_from_slice(&0_u16.to_le_bytes()); // mod date
        central.extend_from_slice(&crc.to_le_bytes());
        central.extend_from_slice(&size.to_le_bytes());
        central.extend_from_slice(&size.to_le_bytes());
        central.extend_from_slice(&name_len.to_le_bytes());
        central.extend_from_slice(&0_u16.to_le_bytes()); // extra len
        central.extend_from_slice(&0_u16.to_le_bytes()); // comment len
        central.extend_from_slice(&0_u16.to_le_bytes()); // disk start
        central.extend_from_slice(&0_u16.to_le_bytes()); // internal attr
        central.extend_from_slice(&0_u32.to_le_bytes()); // external attr
        central.extend_from_slice(&local_offset.to_le_bytes());
        central.extend_from_slice(name_bytes);
    }

    let cd_offset = u32::try_from(out.len()).unwrap_or(0);
    let cd_size = u32::try_from(central.len()).unwrap_or(0);
    let entry_count = u16::try_from(entries.len()).unwrap_or(0);

    out.extend_from_slice(&central);

    // End of central directory record
    out.extend_from_slice(&0x0605_4b50_u32.to_le_bytes());
    out.extend_from_slice(&0_u16.to_le_bytes());
    out.extend_from_slice(&0_u16.to_le_bytes());
    out.extend_from_slice(&entry_count.to_le_bytes());
    out.extend_from_slice(&entry_count.to_le_bytes());
    out.extend_from_slice(&cd_size.to_le_bytes());
    out.extend_from_slice(&cd_offset.to_le_bytes());
    out.extend_from_slice(&0_u16.to_le_bytes());

    fs::write(path, out)
}

fn xml_escape(s: &str) -> String {
    s.replace('&', "&amp;")
        .replace('<', "&lt;")
        .replace('>', "&gt;")
}

enum TestCell<'a> {
    Str(&'a str),
    Num(&'a str),
}

fn build_sheet_xml(rows: &[Vec<TestCell<'_>>]) -> String {
    let mut xml = String::from(
        "<?xml version=\"1.0\" encoding=\"UTF-8\"?><worksheet xmlns=\"http://schemas.openxmlformats.org/spreadsheetml/2006/main\"><sheetData>",
    );
    for (r_idx, row) in rows.iter().enumerate() {
        let r_num = r_idx.saturating_add(1);
        let _ = write!(xml, "<row r=\"{r_num}\">");
        for (c_idx, cell) in row.iter().enumerate() {
            let col_letter = char::from(b'A'.saturating_add(u8::try_from(c_idx).unwrap_or(0)));
            match cell {
                TestCell::Str(text) => {
                    let _ = write!(
                        xml,
                        "<c r=\"{col_letter}{r_num}\" t=\"inlineStr\"><is><t>{}</t></is></c>",
                        xml_escape(text)
                    );
                }
                TestCell::Num(num) => {
                    let _ = write!(xml, "<c r=\"{col_letter}{r_num}\"><v>{num}</v></c>");
                }
            }
        }
        xml.push_str("</row>");
    }
    xml.push_str("</sheetData></worksheet>");
    xml
}

fn write_sample_xlsx(path: &Path) -> std::io::Result<()> {
    let content_types = concat!(
        "<?xml version=\"1.0\" encoding=\"UTF-8\"?>",
        "<Types xmlns=\"http://schemas.openxmlformats.org/package/2006/content-types\">",
        "<Default Extension=\"rels\" ContentType=\"application/vnd.openxmlformats-package.relationships+xml\"/>",
        "<Default Extension=\"xml\" ContentType=\"application/xml\"/>",
        "<Override PartName=\"/xl/workbook.xml\" ContentType=\"application/vnd.openxmlformats-officedocument.spreadsheetml.sheet.main+xml\"/>",
        "<Override PartName=\"/xl/worksheets/sheet1.xml\" ContentType=\"application/vnd.openxmlformats-officedocument.spreadsheetml.worksheet+xml\"/>",
        "<Override PartName=\"/xl/worksheets/sheet2.xml\" ContentType=\"application/vnd.openxmlformats-officedocument.spreadsheetml.worksheet+xml\"/>",
        "</Types>"
    );
    let root_rels = concat!(
        "<?xml version=\"1.0\" encoding=\"UTF-8\"?>",
        "<Relationships xmlns=\"http://schemas.openxmlformats.org/package/2006/relationships\">",
        "<Relationship Id=\"rId1\" Type=\"http://schemas.openxmlformats.org/officeDocument/2006/relationships/officeDocument\" Target=\"xl/workbook.xml\"/>",
        "</Relationships>"
    );
    let workbook = concat!(
        "<?xml version=\"1.0\" encoding=\"UTF-8\"?>",
        "<workbook xmlns=\"http://schemas.openxmlformats.org/spreadsheetml/2006/main\" xmlns:r=\"http://schemas.openxmlformats.org/officeDocument/2006/relationships\">",
        "<sheets>",
        "<sheet name=\"Products\" sheetId=\"1\" r:id=\"rId1\"/>",
        "<sheet name=\"Places\" sheetId=\"2\" r:id=\"rId2\"/>",
        "</sheets>",
        "</workbook>"
    );
    let wb_rels = concat!(
        "<?xml version=\"1.0\" encoding=\"UTF-8\"?>",
        "<Relationships xmlns=\"http://schemas.openxmlformats.org/package/2006/relationships\">",
        "<Relationship Id=\"rId1\" Type=\"http://schemas.openxmlformats.org/officeDocument/2006/relationships/worksheet\" Target=\"worksheets/sheet1.xml\"/>",
        "<Relationship Id=\"rId2\" Type=\"http://schemas.openxmlformats.org/officeDocument/2006/relationships/worksheet\" Target=\"worksheets/sheet2.xml\"/>",
        "</Relationships>"
    );

    let sheet1 = build_sheet_xml(&[
        vec![
            TestCell::Str("id"),
            TestCell::Str("title"),
            TestCell::Str("category"),
            TestCell::Str("price_yen"),
        ],
        vec![
            TestCell::Num("501"),
            TestCell::Str("美濃焼 マグカップ 320ml"),
            TestCell::Str("キッチン"),
            TestCell::Num("1980"),
        ],
        vec![
            TestCell::Num("502"),
            TestCell::Str("有田焼 コーヒーカップ"),
            TestCell::Str("キッチン"),
            TestCell::Num("2400"),
        ],
        vec![
            TestCell::Num("503"),
            TestCell::Str("ソニー WH-1000XM5 ヘッドホン"),
            TestCell::Str("オーディオ"),
            TestCell::Num("49800"),
        ],
    ]);

    let sheet2 = build_sheet_xml(&[
        vec![
            TestCell::Str("name"),
            TestCell::Str("prefecture"),
            TestCell::Str("elevation_m"),
        ],
        vec![
            TestCell::Str("富士山 Mount Fuji"),
            TestCell::Str("静岡県"),
            TestCell::Num("3776"),
        ],
        vec![
            TestCell::Str("北岳 Mount Kita"),
            TestCell::Str("山梨県"),
            TestCell::Num("3193"),
        ],
        vec![
            TestCell::Str("高尾山 Mount Takao"),
            TestCell::Str("東京都"),
            TestCell::Num("599"),
        ],
    ]);

    write_store_zip(
        path,
        &[
            ("[Content_Types].xml", content_types.as_bytes()),
            ("_rels/.rels", root_rels.as_bytes()),
            ("xl/workbook.xml", workbook.as_bytes()),
            ("xl/_rels/workbook.xml.rels", wb_rels.as_bytes()),
            ("xl/worksheets/sheet1.xml", sheet1.as_bytes()),
            ("xl/worksheets/sheet2.xml", sheet2.as_bytes()),
        ],
    )
}

#[test]
fn csv_bom_infer_and_build_roundtrip() -> Result<(), Box<dyn std::error::Error>> {
    let csv_path = temp_path("catalog", "csv");
    let out_path = temp_path("catalog_csv", "silt");

    // Includes UTF-8 BOM, Japanese + ASCII text, string facet, and numeric column without an `id` column.
    let csv_content = concat!(
        "\u{feff}title,category,tags,price_yen,rating\n",
        "\"美濃焼 陶器 マグカップ, 300ml\",キッチン,\"gift|ceramic\",1800,4.8\n",
        "\"耐熱ガラス ティーポット\",キッチン,\"gift|glass\",2600,4.5\n",
        "\"ソニー WH-1000XM5 ヘッドホン\",家電,\"audio|wireless\",49800,4.9\n",
        "\"MacBook Air M3 ノートPC\",家電,\"laptop|apple\",164800,4.7\n",
    );
    fs::write(&csv_path, csv_content)?;

    let inferred = infer_schema_from_csv(&csv_path)?.with_stored(true);
    assert_eq!(inferred.id_column, AUTO_ROW_ID_COLUMN);
    assert!(
        inferred
            .facet_fields
            .iter()
            .any(|(name, kind)| name == "category" && kind == "string")
    );
    assert!(
        inferred
            .fast_fields
            .iter()
            .any(|(name, kind)| name == "price_yen" && kind == "i64")
    );

    let cfg = SchemaConfig::from_toml_str(&inferred.render_toml())?;
    let stats = build_from_csv(&cfg, &csv_path, &out_path)?;
    assert_eq!(stats.doc_count, 4);

    let idx = Index::open(&out_path)?;
    idx.verify_payload()?;

    let mut filter = BTreeMap::new();
    filter.insert(
        "category".to_owned(),
        FilterPredicate::InStrings(vec!["キッチン".to_owned()]),
    );
    let resp = idx.search(&Query {
        q: "まぐかっぷ".to_owned(),
        filter,
        facets: vec!["category".to_owned()],
        attributes_to_retrieve: Some(vec!["*".to_owned()]),
        highlight: true,
        limit: 10,
        ..Query::default()
    })?;
    assert_eq!(resp.total_hits, 1);
    let first = resp.hits.first().ok_or("expected hit")?;
    assert_eq!(first.external_id, 1);
    assert_eq!(
        first
            .fields
            .as_ref()
            .and_then(|f| f.get("price_yen"))
            .and_then(serde_json::Value::as_i64),
        Some(1800)
    );
    assert!(
        first
            .highlights
            .as_ref()
            .and_then(|h| h.get("title"))
            .is_some_and(|s| s.contains("<em>"))
    );

    let _ = fs::remove_file(&csv_path);
    let _ = fs::remove_file(&out_path);
    Ok(())
}

#[test]
fn tsv_infer_and_build_roundtrip() -> Result<(), Box<dyn std::error::Error>> {
    let tsv_path = temp_path("places", "tsv");
    let out_path = temp_path("places_tsv", "silt");

    let tsv_content = concat!(
        "geonameid\tname\tname_ja\tprefecture\tpopulation\n",
        "1850147\tTokyo\t東京都\t東京都\t9733276\n",
        "1857910\tKyoto\t京都市\t京都府\t1463723\n",
        "1853909\tOsaka\t大阪市\t大阪府\t2752412\n",
        "1863967\tShibuya\t渋谷区\t東京都\t243883\n",
    );
    fs::write(&tsv_path, tsv_content)?;

    let inferred = infer_schema_from_tsv(&tsv_path)?.with_stored(true);
    assert_eq!(inferred.id_column, "geonameid");

    let cfg = SchemaConfig::from_toml_str(&inferred.render_toml())?;
    let stats = build_from_tsv(&cfg, &tsv_path, &out_path)?;
    assert_eq!(stats.doc_count, 4);

    let idx = Index::open(&out_path)?;
    let resp = idx.search(&Query {
        q: "shibyua".to_owned(),
        facets: vec!["prefecture".to_owned()],
        attributes_to_retrieve: Some(vec!["name".to_owned(), "name_ja".to_owned()]),
        limit: 10,
        ..Query::default()
    })?;
    assert_eq!(resp.total_hits, 1);
    assert_eq!(resp.hits.first().map(|h| h.external_id), Some(1_863_967));

    // Explicit descending population sort
    let sorted = idx.search(&Query {
        q: String::new(),
        sort: vec![SortSpec {
            field: "population".to_owned(),
            order: SortOrder::Desc,
        }],
        limit: 4,
        ..Query::default()
    })?;
    let ids: Vec<i64> = sorted.hits.iter().map(|h| h.external_id).collect();
    assert_eq!(ids, vec![1_850_147, 1_853_909, 1_857_910, 1_863_967]);

    let _ = fs::remove_file(&tsv_path);
    let _ = fs::remove_file(&out_path);
    Ok(())
}

#[test]
fn xlsx_multi_sheet_infer_and_build_roundtrip() -> Result<(), Box<dyn std::error::Error>> {
    let xlsx_path = temp_path("workbook", "xlsx");
    let out_products = temp_path("xlsx_products", "silt");
    let out_places = temp_path("xlsx_places", "silt");
    write_sample_xlsx(&xlsx_path)?;

    // 1) Default first sheet ("Products") with integer `id` column
    let inferred_default = infer_schema_from_xlsx(&xlsx_path, None)?.with_stored(true);
    assert_eq!(inferred_default.id_column, "id");
    let cfg_default = SchemaConfig::from_toml_str(&inferred_default.render_toml())?;
    let stats_default = build_from_xlsx(&cfg_default, &xlsx_path, None, &out_products)?;
    assert_eq!(stats_default.doc_count, 3);

    let idx1 = Index::open(&out_products)?;
    let res1 = idx1.search(&Query {
        q: "まぐかっぷ".to_owned(),
        facets: vec!["category".to_owned()],
        attributes_to_retrieve: Some(vec!["title".to_owned(), "price_yen".to_owned()]),
        limit: 5,
        ..Query::default()
    })?;
    assert_eq!(res1.total_hits, 1);
    assert_eq!(res1.hits.first().map(|h| h.external_id), Some(501));

    // 2) Second sheet ("Places") without an `id` column -> auto `_row` IDs via unified `build_from_path`
    let opts = ImportOptions {
        sheet: Some("Places".to_owned()),
        store: true,
        ..ImportOptions::default()
    };
    let inferred_places = infer_schema_from_path(&xlsx_path, &opts)?;
    assert_eq!(inferred_places.id_column, AUTO_ROW_ID_COLUMN);
    assert_eq!(inferred_places.sheet.as_deref(), Some("Places"));

    let cfg_places = SchemaConfig::from_toml_str(&inferred_places.render_toml())?;
    let stats_places = build_from_path(&cfg_places, &xlsx_path, &opts, &out_places)?;
    assert_eq!(stats_places.doc_count, 3);

    let idx2 = Index::open(&out_places)?;
    let res2 = idx2.search(&Query {
        q: "富士山".to_owned(),
        attributes_to_retrieve: Some(vec!["name".to_owned(), "elevation_m".to_owned()]),
        limit: 5,
        ..Query::default()
    })?;
    assert_eq!(res2.total_hits, 1);
    assert_eq!(res2.hits.first().map(|h| h.external_id), Some(1));

    let _ = fs::remove_file(&xlsx_path);
    let _ = fs::remove_file(&out_products);
    let _ = fs::remove_file(&out_places);
    Ok(())
}
