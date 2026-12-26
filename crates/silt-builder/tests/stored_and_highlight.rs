#![forbid(unsafe_code)]
//! End-to-end tests for optional `StoredDocs` field retrieval (`attributes_to_retrieve`) and
//! Japanese/ASCII match highlighting (`highlight`, custom tags, kana folding, typo matches).

use silt_builder::{
    BuildDocument, BuildSchema, SchemaConfig, build_from_jsonl, build_iter_to_bytes,
};
use silt_engine::{
    CatalogPreset, HighlightField, HighlightMatchLevel, HighlightNode, Index, Query, SearchPolicy,
    SnippetField, SnippetNode, SyntheticCatalogIter,
};

const STORED_SCHEMA: &str = r#"
[source]
query = "SELECT id, title, brand_name, description, price_yen FROM items"
id_column = "id"

[tokenizer]
preset = "ja_en_default"

[[fields.text]]
name = "title"
weight = 3.0
store = true

[[fields.text]]
name = "brand_name"
weight = 2.0
store = true

[[fields.text]]
name = "description"
weight = 1.0

[[fields.fast]]
name = "price_yen"
type = "i64"

[fields]
stored = ["price_yen"]
"#;

#[test]
fn retrieves_stored_fields_and_highlights_kana_and_typo_matches() -> Result<(), String> {
    let jsonl = concat!(
        r#"{"id":101,"title":"陶器 マグカップ 300ml","brand_name":"ハリオ","description":"電子レンジ対応","price_yen":1800}"#,
        "\n",
        r#"{"id":102,"title":"MacBook Pro 14インチ","brand_name":"Apple","description":"プロ向けノートPC","price_yen":248800}"#,
        "\n",
    );
    let jsonl_path = std::env::temp_dir().join("silt_stored_highlight.jsonl");
    let silt_path = std::env::temp_dir().join("silt_stored_highlight.silt");
    std::fs::write(&jsonl_path, jsonl).map_err(|e| e.to_string())?;

    let cfg = SchemaConfig::from_toml_str(STORED_SCHEMA).map_err(|e| e.to_string())?;
    build_from_jsonl(&cfg, &jsonl_path, &silt_path).map_err(|e| e.to_string())?;

    let idx = Index::open(&silt_path).map_err(|e| e.to_string())?;
    idx.verify_payload().map_err(|e| e.to_string())?;
    assert_eq!(
        idx.info().stored_fields,
        vec!["title", "brand_name", "price_yen"]
    );

    // 1) Default query without attributes_to_retrieve or highlight keeps fields/highlights None.
    let res_plain = idx
        .search(&Query {
            q: "まぐかっぷ".to_owned(),
            ..Query::default()
        })
        .map_err(|e| e.to_string())?;
    let hit_plain = res_plain.hits.first().ok_or("expected hit")?;
    assert!(hit_plain.fields.is_none());
    assert!(hit_plain.highlights.is_none());

    // 2) Kana-folded match + wildcard attribute retrieval + default <em> highlighting.
    let q_kana = Query::from_json_str(
        r#"{
            "q": "まぐかっぷ 陶器",
            "attributes_to_retrieve": ["*"],
            "highlight": true
        }"#,
    )
    .map_err(|e| e.to_string())?;
    let res_kana = idx.search(&q_kana).map_err(|e| e.to_string())?;
    let hit_kana = res_kana.hits.first().ok_or("expected kana hit")?;
    assert_eq!(hit_kana.external_id, 101);
    let fields = hit_kana.fields.as_ref().ok_or("expected stored fields")?;
    assert_eq!(
        fields.get("price_yen").and_then(serde_json::Value::as_i64),
        Some(1800)
    );
    assert!(!fields.contains_key("description")); // store=false

    let hl = hit_kana.highlights.as_ref().ok_or("expected highlights")?;
    assert_eq!(
        hl.get("title").map(String::as_str),
        Some("<em>陶器</em> <em>マグカップ</em> 300ml")
    );

    // 3) Typo match ("mabcook" -> "macbook") + selective attributes_to_retrieve + custom tags.
    let q_typo = Query::from_json_str(
        r#"{
            "q": "mabcook",
            "attributes_to_retrieve": ["title"],
            "highlight": true,
            "highlight_pre_tag": "<mark>",
            "highlight_post_tag": "</mark>"
        }"#,
    )
    .map_err(|e| e.to_string())?;
    let res_typo = idx.search(&q_typo).map_err(|e| e.to_string())?;
    let hit_typo = res_typo.hits.first().ok_or("expected typo hit")?;
    assert_eq!(hit_typo.external_id, 102);
    let typo_fields = hit_typo.fields.as_ref().ok_or("expected title field")?;
    assert_eq!(typo_fields.len(), 1);
    assert!(typo_fields.contains_key("title"));
    let typo_hl = hit_typo
        .highlights
        .as_ref()
        .ok_or("expected typo highlights")?;
    assert_eq!(
        typo_hl.get("title").map(String::as_str),
        Some("<mark>MacBook</mark> Pro 14インチ")
    );
    assert_eq!(typo_hl.len(), 1);
    assert!(!typo_hl.contains_key("brand_name"));

    // 4) SearchPolicy::allowed_attributes restricts hit.highlights even when attributes_to_retrieve is omitted.
    let policy = SearchPolicy::strict_public().with_allowed_attributes(vec!["title".to_owned()]);
    let res_policy = idx
        .search_with_policy(
            &Query {
                q: "まぐかっぷ".to_owned(),
                highlight: true,
                ..Query::default()
            },
            &policy,
        )
        .map_err(|e| e.to_string())?;
    let hit_policy = res_policy.hits.first().ok_or("expected policy hit")?;
    assert!(hit_policy.fields.is_none());
    let policy_hl = hit_policy
        .highlights
        .as_ref()
        .ok_or("expected policy highlights")?;
    assert_eq!(
        policy_hl.get("title").map(String::as_str),
        Some("陶器 <em>マグカップ</em> 300ml")
    );
    assert!(!policy_hl.contains_key("brand_name"));

    let _ = std::fs::remove_file(&jsonl_path);
    let _ = std::fs::remove_file(&silt_path);
    Ok(())
}

#[test]
fn highlights_only_matched_prefix_and_halfwidth_kana_without_false_substrings() -> Result<(), String>
{
    let jsonl = concat!(
        r#"{"id":1,"title":"福岡市城南区 荒江","brand_name":"フクオカシジョウナンク","description":"8140100","price_yen":8140100}"#,
        "\n",
        r#"{"id":2,"title":"千代田区 内幸町 1000011","brand_name":"シブヤク","description":"1000011","price_yen":1000011}"#,
        "\n",
        r#"{"id":3,"title":"陶器 ﾏｸﾞｶｯﾌﾟ 本革長財布","brand_name":"Main Window in Stock","description":"8140100","price_yen":1800}"#,
        "\n",
    );
    let jsonl_path = std::env::temp_dir().join("silt_prefix_highlight.jsonl");
    let silt_path = std::env::temp_dir().join("silt_prefix_highlight.silt");
    std::fs::write(&jsonl_path, jsonl).map_err(|e| e.to_string())?;

    let cfg = SchemaConfig::from_toml_str(STORED_SCHEMA).map_err(|e| e.to_string())?;
    build_from_jsonl(&cfg, &jsonl_path, &silt_path).map_err(|e| e.to_string())?;

    let idx = Index::open(&silt_path).map_err(|e| e.to_string())?;

    // 1) Kanji prefix match highlights only the matched prefix ("福岡市"), not "福岡市城南区".
    let res_fukuoka = idx
        .search(&Query {
            q: "福岡市".to_owned(),
            attributes_to_retrieve: Some(vec!["*".to_owned()]),
            highlight: true,
            ..Query::default()
        })
        .map_err(|e| e.to_string())?;
    let hit_fukuoka = res_fukuoka.hits.first().ok_or("expected 福岡市 hit")?;
    assert_eq!(hit_fukuoka.external_id, 1);
    assert_eq!(
        hit_fukuoka
            .highlights
            .as_ref()
            .and_then(|h| h.get("title"))
            .map(String::as_str),
        Some("<em>福岡市</em>城南区 荒江")
    );

    // 2) Kana prefix match highlights only the matched prefix ("シブヤ"), not "シブヤク".
    let res_shibuya = idx
        .search(&Query {
            q: "しぶや".to_owned(),
            attributes_to_retrieve: Some(vec!["*".to_owned()]),
            highlight: true,
            ..Query::default()
        })
        .map_err(|e| e.to_string())?;
    let hit_shibuya = res_shibuya.hits.first().ok_or("expected しぶや hit")?;
    assert_eq!(hit_shibuya.external_id, 2);
    assert_eq!(
        hit_shibuya
            .highlights
            .as_ref()
            .and_then(|h| h.get("brand_name"))
            .map(String::as_str),
        Some("<em>シブヤ</em>ク")
    );

    // 3) Numeric prefix match highlights only "100" inside "1000011", not the entire zip code.
    let res_zip = idx
        .search(&Query {
            q: "100".to_owned(),
            attributes_to_retrieve: Some(vec!["*".to_owned()]),
            highlight: true,
            ..Query::default()
        })
        .map_err(|e| e.to_string())?;
    let hit_zip = res_zip.hits.first().ok_or("expected 100 hit")?;
    assert_eq!(hit_zip.external_id, 2);
    assert_eq!(
        hit_zip
            .highlights
            .as_ref()
            .and_then(|h| h.get("title"))
            .map(String::as_str),
        Some("千代田区 内幸町 <em>100</em>0011")
    );

    // 4) Half-width Katakana with dakuten + Kanji 2-gram + short exact ASCII token.
    let res_hw = idx
        .search(&Query {
            q: "まぐかっぷ 財布 in".to_owned(),
            attributes_to_retrieve: Some(vec!["*".to_owned()]),
            highlight: true,
            ..Query::default()
        })
        .map_err(|e| e.to_string())?;
    let hit_hw = res_hw.hits.first().ok_or("expected halfwidth kana hit")?;
    assert_eq!(hit_hw.external_id, 3);
    let hl_hw = hit_hw
        .highlights
        .as_ref()
        .ok_or("expected halfwidth highlights")?;
    assert_eq!(
        hl_hw.get("title").map(String::as_str),
        Some("陶器 <em>ﾏｸﾞｶｯﾌﾟ</em> 本革長<em>財布</em>")
    );
    assert_eq!(
        hl_hw.get("brand_name").map(String::as_str),
        Some("Main Window <em>in</em> Stock")
    );

    let _ = std::fs::remove_file(&jsonl_path);
    let _ = std::fs::remove_file(&silt_path);
    Ok(())
}

fn highlight_title(
    title: &str,
    q: &str,
) -> Result<(HighlightField, SnippetField), Box<dyn std::error::Error>> {
    let documents =
        SyntheticCatalogIter::with_default_seed(CatalogPreset::Custom(1)).map(|mut item| {
            title.clone_into(&mut item.title);
            BuildDocument::from_synthetic_with_stored(&item)
        });
    let (bytes, _) =
        build_iter_to_bytes(&BuildSchema::default_ec_catalog_with_stored(), documents)?;
    let index = Index::from_bytes(bytes)?;
    let query = Query {
        q: q.to_owned(),
        advanced_syntax: true,
        highlight: true,
        attributes_to_highlight: Some(vec!["title".to_owned()]),
        attributes_to_snippet: Some(vec!["title:10".to_owned()]),
        ..Query::default()
    };
    let hit = index
        .search(&query)?
        .hits
        .into_iter()
        .next()
        .ok_or("no hit")?;
    let Some(HighlightNode::Field(field)) =
        hit.highlight_result.and_then(|mut map| map.remove("title"))
    else {
        return Err("missing title highlight".into());
    };
    let Some(SnippetNode::Field(snippet)) =
        hit.snippet_result.and_then(|mut map| map.remove("title"))
    else {
        return Err("missing title snippet".into());
    };
    Ok((field, snippet))
}

#[test]
fn quoted_single_kanji_highlights_only_standalone_matches() -> Result<(), Box<dyn std::error::Error>>
{
    for (q, expected) in [
        ("\"鍋\"", "<em>鍋</em> 土鍋 鍋物"),
        ("鍋", "<em>鍋</em> 土<em>鍋</em> <em>鍋</em>物"),
    ] {
        let (field, snippet) = highlight_title("鍋 土鍋 鍋物", q)?;
        assert_eq!(field.value, expected);
        assert_eq!(snippet.value, expected);
        assert_eq!(field.matched_words, ["鍋"]);
    }
    Ok(())
}

#[test]
fn repeated_terms_count_once_in_highlights_and_snippets() -> Result<(), Box<dyn std::error::Error>>
{
    for (q, expected) in [
        ("test test", HighlightMatchLevel::Full),
        ("Test ＴＥＳＴ", HighlightMatchLevel::Full),
        ("test test missing", HighlightMatchLevel::Partial),
    ] {
        let (field, snippet) = highlight_title("test test", q)?;
        assert_eq!(field.matched_words, ["test"]);
        assert_eq!(field.fully_highlighted, Some(true));
        assert_eq!(field.match_level, expected, "{q}");
        assert_eq!(snippet.match_level, expected, "{q}");
    }
    Ok(())
}

#[test]
fn fields_read_for_highlighting_are_not_returned() {
    let documents = SyntheticCatalogIter::with_default_seed(CatalogPreset::Custom(200))
        .map(|item| BuildDocument::from_synthetic_with_stored(&item));
    let (bytes, _) =
        build_iter_to_bytes(&BuildSchema::default_ec_catalog_with_stored(), documents).unwrap();
    let index = Index::from_bytes(bytes).unwrap();
    let query = Query::from_json_str(
        r#"{"q":"マグカップ","attributes_to_retrieve":["price_yen"],"highlight":true,
            "attributes_to_highlight":["title"],"attributes_to_snippet":["description:3"]}"#,
    )
    .unwrap();
    let response = index.search(&query).unwrap();
    assert!(response.total_hits > 0);
    for hit in response.hits {
        assert_eq!(
            hit.fields.unwrap().into_keys().collect::<Vec<_>>(),
            ["price_yen"]
        );
        assert_eq!(
            hit.highlights.unwrap().into_keys().collect::<Vec<_>>(),
            ["title"]
        );
        assert_eq!(
            hit.snippet_result.unwrap().into_keys().collect::<Vec<_>>(),
            ["description"]
        );
    }
}
