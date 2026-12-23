#![forbid(unsafe_code)]
//! Tests that a `SearchPolicy` with an attribute allowlist keeps every other attribute of an index
//! secret, whatever a query asks for.

use std::error::Error;

use serde_json::{Value, json};
use silt_builder::{SchemaConfig, build_from_jsonl};
use silt_engine::{Index, Query, SearchPolicy, SearchResponse, SearchScratch, SiltError};

type TestResult = Result<(), Box<dyn Error>>;

/// `title`, `brand`, `price`, and `sales` are public. The index mentions the other attributes in every
/// place that has names of attributes in it.
const SCHEMA: &str = r#"
attribute_for_distinct = "supplier"

[source]
id_column = "id"

[tokenizer]
preset = "ja_en_default"

[[fields.text]]
name = "title"
weight = 3.0
store = true

[[fields.text]]
name = "memo"
weight = 1.0
store = true

[[fields.facet]]
name = "brand"
type = "string"

[[fields.facet]]
name = "supplier"
type = "string"

[[fields.hierarchical]]
name = "stock_area"
columns = ["warehouse", "shelf"]

[[fields.fast]]
name = "price"
type = "i64"

[[fields.fast]]
name = "sales"
type = "i64"

[[fields.fast]]
name = "cost"
type = "i64"

[fields.geo]
source = "_geoloc"
store = true

[fields]
stored = ["brand", "supplier", "price", "sales", "cost"]

[rendering_content.facetOrdering.facets]
order = ["supplier", "brand"]

[rendering_content.facetOrdering.values.supplier]
order = ["Kakushi Shoji"]
"#;

const DOCUMENTS: &str = r#"
{"id":1,"title":"陶器 マグカップ mug","memo":"urakata tokubai","brand":"Hario","supplier":"Kakushi Shoji","warehouse":"Tokai","shelf":"B7","price":1800,"sales":30,"cost":611,"_geoloc":{"lat":35.1,"lng":136.9}}
{"id":2,"title":"木製 マグカップ mug","memo":"zaiko shobun","brand":"Kinto","supplier":"Kakushi Shoji","warehouse":"Tokai","shelf":"C1","price":2400,"sales":10,"cost":702,"_geoloc":{"lat":35.6,"lng":139.7}}
{"id":3,"title":"ガラス コップ mug","memo":"mugen kaiin","brand":"Hario","supplier":"Mitsu Boeki","warehouse":"Kansai","shelf":"A2","price":900,"sales":20,"cost":305,"_geoloc":{"lat":34.7,"lng":135.5}}
"#;

/// Parts of names and values that only occur in attributes that are not public.
const SECRETS: [&str; 11] = [
    "memo",
    "supplier",
    "stock",
    "warehouse",
    "shelf",
    "cost",
    "_geoloc",
    "urakata",
    "Kakushi",
    "Mitsu",
    "Tokai",
];

fn build_index(tag: &str) -> Result<Index, Box<dyn Error>> {
    build_index_from(tag, SCHEMA, DOCUMENTS)
}

fn build_index_from(tag: &str, schema: &str, documents: &str) -> Result<Index, Box<dyn Error>> {
    let dir = std::env::temp_dir().join(format!("silt_policy_{tag}_{}", std::process::id()));
    std::fs::create_dir_all(&dir)?;
    let source = dir.join("items.jsonl");
    let snapshot = dir.join("items.silt");
    std::fs::write(&source, documents.trim_start())?;
    build_from_jsonl(&SchemaConfig::from_toml_str(schema)?, &source, &snapshot)?;
    let index = Index::from_bytes(std::fs::read(&snapshot)?)?;
    std::fs::remove_dir_all(&dir)?;
    Ok(index)
}

fn names(list: &[&str]) -> Vec<String> {
    list.iter().map(|&name| name.to_owned()).collect()
}

fn public_policy() -> SearchPolicy {
    SearchPolicy::default()
        .with_allowed_attributes(names(&["title", "brand", "price"]))
        .with_allowed_query_attributes(names(&["sales"]))
}

fn search(
    index: &Index,
    policy: &SearchPolicy,
    query: &Value,
) -> Result<SearchResponse, SiltError> {
    index.search_with_policy(&Query::from_json_str(&query.to_string())?, policy)
}

fn assert_has_no_secret(json: &str) {
    for secret in SECRETS {
        assert!(!json.contains(secret), "`{secret}` leaked in {json}");
    }
}

/// Queries that name `attribute` once, each with a different parameter.
fn queries_naming(attribute: &str) -> Vec<Value> {
    let mut queries = vec![
        json!({ "filter": { attribute: [1] } }),
        json!({ "filter": { attribute: ["Kakushi Shoji"] } }),
        json!({ "filter": { attribute: { "gte": 600 } } }),
        json!({ "filter_expr": { "op": "or", "filters": [
            { "op": "not", "filter": { "op": "facet", "field": attribute, "value": 1 } }
        ] } }),
        json!({ "filter_expr": { "op": "numeric", "field": attribute, "cmp": "gte", "value": 600 } }),
        json!({ "filter_expr": { "op": "numeric_range", "field": attribute, "gte": 1, "lte": 9 } }),
        json!({ "filters": format!("price > 1 AND (brand:Hario OR NOT {attribute}:x)") }),
        json!({ "filters": format!("{attribute} >= 600") }),
        json!({ "optional_filters": [{ "filters": [
            { "field": "brand", "value": "Hario" }, { "field": attribute, "value": 1 }
        ] }] }),
        json!({ "facets": ["brand", attribute] }),
        json!({ "facet_stats": ["*", attribute] }),
        json!({ "rating_facets": [{ "field": attribute, "max": 5 }] }),
        json!({ "sort": ["price:asc", format!("{attribute}:asc")] }),
        json!({ "boost": { attribute: 1.0 } }),
        json!({ "affinity": { format!("{attribute}:1"): 1.0 } }),
        json!({ "diversity": { "field": attribute, "window": 3, "max_per_window": 1 } }),
        json!({ "distinct": { "field": attribute, "max_per_group": 1 } }),
        json!({ "distinct": true, "attribute_for_distinct": attribute }),
        json!({ "attribute_for_distinct": format!(" {attribute} ") }),
        json!({ "restrict_searchable_attributes": ["title", attribute] }),
        json!({ "disable_typo_tolerance_on_attributes": [attribute] }),
        json!({ "attributes_to_retrieve": ["title", attribute] }),
        json!({ "attributes_to_retrieve": [format!("{attribute}.lvl0")] }),
        json!({ "highlight": true, "attributes_to_highlight": [attribute] }),
        json!({ "attributes_to_snippet": [format!("{attribute}:5")] }),
    ];
    for query in &mut queries {
        query["q"] = json!("mug");
    }
    queries
}

#[test]
fn hidden_attributes_are_refused_just_like_unknown_ones() -> TestResult {
    let index = build_index("refused")?;
    let policy = public_policy();
    let refusal = |query: &Value, attribute: &str| {
        let refused = search(&index, &policy, query).err();
        refused.map(|err| err.to_string().replace(attribute, "ATTRIBUTE"))
    };

    let unknown = queries_naming("nonexistent");
    for hidden in ["memo", "supplier", "cost", "stock_area", "stock_area.lvl0"] {
        for (query, unknown_query) in queries_naming(hidden).iter().zip(&unknown) {
            let message = refusal(query, hidden).ok_or_else(|| format!("{query} was accepted"))?;
            assert!(
                message.contains("is not permitted by search policy"),
                "{query}: {message}"
            );
            assert_eq!(
                Some(message),
                refusal(unknown_query, "nonexistent"),
                "{query}"
            );
        }
    }

    // The columns behind `_geoloc` and the primary key have names as well.
    for internal in ["__geo_lat", "__external_id", "_geoloc"] {
        for query in queries_naming(internal) {
            assert!(search(&index, &policy, &query).is_err(), "{query}");
        }
    }
    Ok(())
}

#[test]
fn the_same_queries_work_with_public_attributes() -> TestResult {
    let index = build_index("accepted")?;
    // A stored attribute that is missing from the allowlist for hits can still be used by a query, but
    // not be returned.
    let returns_attribute = |query: &Value| {
        ["retrieve", "highlight", "snippet"]
            .iter()
            .any(|list| query.get(format!("attributes_to_{list}")).is_some())
    };
    for query in queries_naming("sales") {
        let result = search(&index, &public_policy(), &query);
        assert_eq!(
            result.is_err(),
            returns_attribute(&query),
            "{query}: {result:?}"
        );
    }
    for query in queries_naming("price") {
        let result = search(&index, &public_policy(), &query);
        assert!(result.is_ok(), "{query}: {result:?}");
    }
    Ok(())
}

#[test]
fn location_parameters_need_the_location_attribute() -> TestResult {
    let index = build_index("location")?;
    let policy = public_policy();
    let mut with_location = public_policy();
    with_location.allowed_query_attributes = Some(names(&["_geoloc"]));
    let square = [35.0, 136.0, 35.0, 140.0, 36.0, 140.0, 36.0, 136.0];
    for query in [
        json!({ "around_lat_lng": "35.1, 136.9" }),
        json!({ "around_lat_lng": "35.1, 136.9", "around_radius": 100 }),
        json!({ "around_lat_lng": "35.1, 136.9", "sort": ["_geo:desc"] }),
        json!({ "inside_bounding_box": [[36.0, 136.0, 35.0, 140.0]] }),
        json!({ "inside_polygon": [square] }),
    ] {
        let Err(err) = search(&index, &policy, &query) else {
            return Err(format!("{query} was accepted").into());
        };
        assert!(err.to_string().contains("not permitted"), "{query}: {err}");
        assert!(
            search(&index, &with_location, &query)?.total_hits > 0,
            "{query}"
        );
    }

    // Queries may use the location here, but hits still leave it out.
    let nearby = json!({ "around_lat_lng": "35.1, 136.9", "get_ranking_info": true });
    let locations = |policy: &SearchPolicy| -> Result<Vec<_>, SiltError> {
        let hits = search(&index, policy, &nearby)?.hits.into_iter();
        let ranking = hits.filter_map(|hit| hit.ranking_info);
        Ok(ranking
            .map(|info| (info.geo_distance, info.matched_geo_location.is_some()))
            .collect())
    };
    assert_eq!(locations(&with_location)?.first(), Some(&(Some(0), false)));
    let returned = public_policy().with_allowed_attributes(names(&["_geoloc"]));
    assert_eq!(locations(&returned)?.first(), Some(&(Some(0), true)));
    Ok(())
}

#[test]
fn an_entry_covers_what_is_nested_in_it() -> TestResult {
    let schema = r#"
        source.id_column = "id"
        tokenizer.preset = "ja_en_default"
        [[fields.text]]
        name = "title"
        weight = 1.0
        [[fields.facet]]
        name = "shop.area"
        type = "string"
        [[fields.fast]]
        name = "shop.cost.net"
        type = "i64"
        [[fields.fast]]
        name = "shop.cost.tax"
        type = "i64"
        [[fields.fast]]
        name = "shop.costs"
        type = "i64"
    "#;
    let documents =
        r#"{"id":1,"title":"mug","shop":{"area":"Tokai","costs":9,"cost":{"net":50,"tax":5}}}"#;
    let index = build_index_from("nested", schema, documents)?;
    let policy = SearchPolicy::default().with_allowed_attributes(names(&["title", "shop.cost"]));
    for (name, allowed) in [
        ("shop.cost.net", true),
        ("shop.cost.tax", true),
        ("shop.costs", false),
        ("shop.area", false),
        ("shop", false),
    ] {
        let sorted = search(&index, &policy, &json!({ "sort": [format!("{name}:asc")] }));
        assert_eq!(sorted.is_ok(), allowed, "{name}: {sorted:?}");
    }

    let statistics = |policy: &SearchPolicy, names: &[&str]| -> Result<Vec<String>, SiltError> {
        let response = search(&index, policy, &json!({ "facet_stats": names }))?;
        Ok(response.facets_stats.into_keys().collect())
    };
    let costs = ["shop.cost.net", "shop.cost.tax"];
    assert_eq!(statistics(&policy, &["*"])?, costs);
    assert_eq!(statistics(&policy, &["*", "shop.cost.tax"])?, costs);

    // The wildcard counts as all attributes that it stands for.
    for (policy, count) in [(policy, 2), (SearchPolicy::default(), 3)] {
        let up_to = |max_facets| SearchPolicy {
            max_facets,
            ..policy.clone()
        };
        assert_eq!(statistics(&up_to(count), &["*"])?.len(), count);
        assert!(statistics(&up_to(count - 1), &["*"]).is_err());
    }
    Ok(())
}

#[test]
fn responses_never_mention_hidden_attributes() -> TestResult {
    let index = build_index("responses")?;
    let everything = json!({
        "attributes_to_retrieve": ["*"],
        "attributes_to_snippet": ["*:20"],
        "highlight": true,
        "facets": ["brand"],
        "facet_stats": ["*"],
        "rating_facets": ["price"],
        "sort": ["_score:desc", "sales:desc"],
        "boost": { "price": 0.1 },
        "explain": true,
        "get_ranking_info": true,
    });
    // Only `memo` has the last four words, some of which are cut off or misspelled here.
    for text in ["", "mug", "マグコップ", "uraka", "zaiko", "mugen", "shobum"] {
        let mut query = everything.clone();
        query["q"] = json!(text);
        let response = search(&index, &public_policy(), &query)?;
        assert!(response.total_hits > 0, "{text}");
        assert!(!response.facets_stats.is_empty(), "{text}");
        let json = serde_json::to_string(&response)?;
        assert_has_no_secret(&json);
        assert!(
            !json.contains("shobun") && !json.contains("mugen kaiin"),
            "{json}"
        );
    }

    let order = |policy: &SearchPolicy| -> Result<_, SiltError> {
        let content = search(&index, policy, &json!({}))?.rendering_content;
        Ok(content.and_then(|content| content.facet_ordering))
    };
    let public = order(&public_policy())?.ok_or("the order of `brand` is public")?;
    assert_eq!(public.facets.ok_or("facets")?.order, ["brand"]);
    assert!(public.values.is_empty());
    let only_title = SearchPolicy::default().with_allowed_attributes(names(&["title"]));
    assert_eq!(order(&only_title)?, None);
    let unrestricted = order(&SearchPolicy::default())?.ok_or("facet ordering")?;
    assert_eq!(
        unrestricted.facets.ok_or("facets")?.order,
        ["supplier", "brand"]
    );
    Ok(())
}

#[test]
fn explanations_show_a_matched_word_only_if_a_public_text_has_it() -> TestResult {
    let index = build_index("explain")?;
    let matched = |policy: &SearchPolicy, text: &str| -> Result<Vec<(i64, String)>, SiltError> {
        let query = json!({ "q": text, "explain": true, "sort": ["price:asc"] });
        let mut words = Vec::new();
        for hit in search(&index, policy, &query)?.hits {
            let terms = hit.explain.map_or_default(|explain| explain.terms);
            words.extend(
                terms
                    .into_iter()
                    .map(|term| (hit.external_id, term.matched_term)),
            );
        }
        Ok(words)
    };
    let word = |id: i64, text: &str| (id, text.to_owned());

    let all = SearchPolicy::default();
    assert_eq!(matched(&all, "uraka")?, [word(1, "urakata")]);
    assert_eq!(matched(&public_policy(), "uraka")?, [word(1, "")]);
    let in_titles = [word(3, "mug"), word(1, "mug"), word(2, "mug")];
    assert_eq!(matched(&public_policy(), "mug")?, in_titles);

    // Attributes that only queries may use are not part of a hit, and neither are their words.
    let mut memo_in_queries = public_policy();
    memo_in_queries.allowed_query_attributes = Some(names(&["memo"]));
    assert_eq!(matched(&memo_in_queries, "uraka")?, [word(1, "")]);
    Ok(())
}

#[test]
fn distinct_does_not_fall_back_to_a_hidden_attribute() -> TestResult {
    let index = build_index("distinct")?;
    let query = json!({ "q": "mug", "distinct": true });
    assert_eq!(
        search(&index, &SearchPolicy::default(), &query)?.total_hits,
        2
    );

    // An index without a default does not group either, so callers cannot tell that there is one.
    let ungrouped = SCHEMA.replace("attribute_for_distinct = \"supplier\"", "");
    let ungrouped = build_index_from("no_distinct", &ungrouped, DOCUMENTS)?;
    let answer = |index: &Index| -> Result<Value, Box<dyn Error>> {
        let response = search(index, &public_policy(), &query)?;
        Ok(serde_json::to_value(&response)?)
    };
    assert_eq!(answer(&index)?, answer(&ungrouped)?);
    assert_eq!(search(&index, &public_policy(), &query)?.total_hits, 3);

    let mut with_supplier = public_policy();
    with_supplier.allowed_query_attributes = Some(names(&["supplier"]));
    assert_eq!(search(&index, &with_supplier, &query)?.total_hits, 2);
    let by_brand = json!({ "q": "mug", "distinct": { "field": "brand", "max_per_group": 1 } });
    assert_eq!(search(&index, &public_policy(), &by_brand)?.total_hits, 2);
    let off = json!({ "q": "mug", "distinct": false });
    assert_eq!(search(&index, &public_policy(), &off)?.total_hits, 3);
    Ok(())
}

#[test]
fn index_information_leaves_out_hidden_attributes() -> TestResult {
    let index = build_index("info")?;
    let info = index.info_with_policy(&public_policy());
    assert_has_no_secret(&serde_json::to_string(&info)?);
    assert_eq!(info.fast_fields, ["price", "sales"]);
    assert_eq!(info.stored_fields, ["title", "brand", "price"]);
    assert_eq!(info.facet_dictionaries.len(), 1);

    // A name also covers what is nested in it.
    let tree = SearchPolicy::default().with_allowed_attributes(names(&["stock_area"]));
    let info = index.info_with_policy(&tree);
    let levels = info.hierarchical_facets.first().ok_or("missing tree")?;
    assert_eq!(levels.attributes, ["stock_area.lvl0", "stock_area.lvl1"]);
    let facets = json!({ "facets": ["stock_area.lvl0"] });
    assert_eq!(search(&index, &tree, &facets)?.facets.len(), 1);

    assert_eq!(
        index.info_with_policy(&SearchPolicy::default()),
        index.info()
    );
    Ok(())
}

#[test]
fn index_information_does_not_confirm_guesses_about_hidden_attributes() -> TestResult {
    let index = build_index("guess")?;
    let wrong_guess = DOCUMENTS
        .replace("Mitsu Boeki", "Itsutsu Boeki")
        .replace("urakata", "omote");
    let guess = build_index_from("wrong_guess", SCHEMA, &wrong_guess)?;
    assert_ne!(index.info(), guess.info());
    assert_eq!(
        index.info_with_policy(&public_policy()),
        guess.info_with_policy(&public_policy())
    );

    // The IDs of the visible fields do not count the hidden ones either.
    let memo_and_area =
        SearchPolicy::default().with_allowed_attributes(names(&["memo", "stock_area"]));
    let info = index.info_with_policy(&memo_and_area);
    let text_ids: Vec<u16> = info.text_fields.iter().map(|field| field.id.0).collect();
    let facet_ids: Vec<u16> = info.facet_fields.iter().map(|field| field.id.0).collect();
    assert_eq!((text_ids, facet_ids), (vec![0], vec![0, 1]));
    Ok(())
}

#[test]
fn hits_do_not_tell_that_every_stored_attribute_is_hidden() -> TestResult {
    let schema = |stored: &str| {
        format!(
            "[source]\nid_column = \"id\"\n[tokenizer]\npreset = \"ja_en_default\"\n\
             [[fields.text]]\nname = \"title\"\nweight = 1.0\n{stored}"
        )
    };
    let documents = r#"{"id":1,"title":"mug","cost":611}"#;
    let hidden =
        schema("[[fields.fast]]\nname = \"cost\"\ntype = \"i64\"\n[fields]\nstored = [\"cost\"]\n");
    let hidden = build_index_from("hidden_fields", &hidden, documents)?;
    let nothing = build_index_from("no_fields", &schema(""), documents)?;
    let title_only = SearchPolicy::default().with_allowed_attributes(names(&["title"]));
    let query = json!({
        "q": "mug", "highlight": true, "attributes_to_retrieve": ["*"], "attributes_to_snippet": ["*:5"],
    });
    let hit = |index: &Index| -> Result<Value, Box<dyn Error>> {
        let response = search(index, &title_only, &query)?;
        Ok(serde_json::to_value(
            response.hits.first().ok_or("no hit")?,
        )?)
    };
    assert_eq!(hit(&hidden)?, hit(&nothing)?);
    Ok(())
}

/// Titles that contain both words, half of them in the order of the phrase.
fn mugs(count: usize) -> String {
    let titles = ["coffee mug", "mug coffee"].into_iter().cycle();
    let lines: Vec<String> = (1..=count)
        .zip(titles)
        .map(|(id, title)| json!({ "id": id, "title": title }).to_string())
        .collect();
    lines.join("\n")
}

const MUG_SCHEMA: &str = r#"
[source]
id_column = "id"

[tokenizer]
preset = "ja_en_default"

[[fields.text]]
name = "title"
weight = 1.0
store = true
"#;

#[test]
fn a_policy_limits_how_many_texts_are_read_to_find_phrases() -> TestResult {
    let index = build_index_from("phrases", MUG_SCHEMA, &mugs(150))?;
    let phrase =
        |q: &str| json!({ "q": q, "advanced_syntax": true, "candidate_limit": 1, "limit": 1 });
    let policy = |max_candidate_limit| SearchPolicy {
        max_candidate_limit,
        ..SearchPolicy::default()
    };
    let one = phrase("\"coffee mug\"");
    assert_eq!(search(&index, &policy(2), &one)?.total_hits, 75);

    // Every phrase of a query counts, whether it is searched for or excluded.
    let two = phrase("\"coffee mug\" -\"mug coffee\"");
    for (limit, query) in [(1, &one), (2, &two)] {
        let Err(err) = search(&index, &policy(limit), query) else {
            return Err(format!("read more texts than allowed for {query}").into());
        };
        assert!(err.to_string().contains("store_positions = true"), "{err}");
    }
    assert_eq!(search(&index, &policy(3), &two)?.total_hits, 75);
    let unlimited = index.search(&Query::from_json_str(&two.to_string())?)?;
    assert_eq!(unlimited.total_hits, 75);

    let with_positions = format!("store_positions = true\n{MUG_SCHEMA}");
    let index = build_index_from("positions", &with_positions, &mugs(150))?;
    assert_eq!(search(&index, &policy(1), &two)?.total_hits, 75);
    Ok(())
}

#[test]
fn retries_read_each_text_only_once_to_find_a_phrase() -> TestResult {
    let index = build_index_from("retries", MUG_SCHEMA, &mugs(150))?;
    // All documents have these words, but none has the phrase, whatever words the query gives up.
    let query = json!({
        "q": "\"mug mug\" coffee mug coffee", "advanced_syntax": true, "typo_tolerance": "min",
        "remove_words_if_no_results": "lastWords",
    });
    let query = Query::from_json_str(&query.to_string())?;
    let (response, stats) = index.search_with_stats(&query, &mut SearchScratch::default())?;
    assert_eq!((response.total_hits, stats.phrase_docs_read), (0, 150));
    Ok(())
}

#[test]
fn retries_look_up_each_word_only_once() -> TestResult {
    let document = r#"{"id":1,"title":"new red big mug"}"#;
    // The document has all of these words, but never the phrase. That makes 15 attempts: with five words
    // or fewer, and with no typos or more.
    let query = json!({
        "q": "\"mug mug\" new red big", "advanced_syntax": true, "typo_tolerance": "min",
        "query_type": "prefixNone", "remove_words_if_no_results": "lastWords",
    });
    let query = Query::from_json_str(&query.to_string())?;
    for schema in [MUG_SCHEMA, &format!("store_positions = true\n{MUG_SCHEMA}")] {
        let index = build_index_from("words", schema, document)?;
        let (response, stats) = index.search_with_stats(&query, &mut SearchScratch::default())?;
        assert_eq!((response.total_hits, stats.tokens_looked_up), (0, 4));
    }
    Ok(())
}

#[test]
fn excluded_phrases_are_only_looked_for_in_documents_that_match() -> TestResult {
    let steel = json!({ "id": 151, "title": "steel coffee mug" });
    let index = build_index_from("excluded", MUG_SCHEMA, &format!("{}\n{steel}", mugs(150)))?;
    // Enough for 100 texts, while 151 documents have both words of the phrases.
    let policy = SearchPolicy {
        max_candidate_limit: 1,
        ..SearchPolicy::default()
    };
    for match_all_terms in [true, false] {
        let query = |q: &str| {
            json!({
                "q": q, "advanced_syntax": true, "match_all_terms": match_all_terms,
                "candidate_limit": 1, "limit": 1, "pin": [151], "pin_ignore_filters": true,
            })
        };
        let plain = search(&index, &policy, &query("steel"))?;
        let kept = search(&index, &policy, &query("steel -\"mug coffee\""))?;
        assert_eq!((plain.total_hits, kept.total_hits), (1, 1));
        assert_eq!(plain.hits, kept.hits);

        let excluded = search(&index, &policy, &query("steel -\"coffee mug\""))?;
        assert_eq!(excluded.total_hits, 0);
        if !match_all_terms {
            // A pinned document ignores what the query excludes, and still gets the score of its words.
            assert_eq!(excluded.hits, plain.hits);
        }
    }
    Ok(())
}

#[test]
fn a_text_with_an_excluded_phrase_is_not_read_again() -> TestResult {
    let document = r#"{"id":1,"title":"steel coffee mug"}"#;
    let index = build_index_from("again", MUG_SCHEMA, document)?;
    let query = json!({ "q": "\"coffee mug\" -\"steel coffee\"", "advanced_syntax": true });
    let query = Query::from_json_str(&query.to_string())?;
    let (response, stats) = index.search_with_stats(&query, &mut SearchScratch::default())?;
    assert_eq!((response.total_hits, stats.phrase_docs_read), (0, 1));
    Ok(())
}

#[test]
fn an_order_of_hidden_facets_leaves_no_trace() -> TestResult {
    let only_hidden = "[rendering_content.facetOrdering.facets]\norder = [\"supplier\"]\n";
    let ordered = SCHEMA
        .replace(
            "order = [\"supplier\", \"brand\"]",
            "order = [\"supplier\"]",
        )
        .replace("values.supplier", "values.brand");
    let unordered = ordered.replace(only_hidden, "");
    assert_ne!(ordered, unordered);
    let content = |tag: &str, schema: &str| -> Result<_, Box<dyn Error>> {
        let index = build_index_from(tag, schema, DOCUMENTS)?;
        let response = search(&index, &public_policy(), &json!({}))?;
        let info = index.info_with_policy(&public_policy());
        Ok((response.rendering_content, info.rendering_content))
    };
    let trace = content("hidden_order", &ordered)?;
    assert!(trace.0.is_some(), "the order of the brands is public");
    assert_eq!(trace, content("no_order", &unordered)?);
    Ok(())
}
