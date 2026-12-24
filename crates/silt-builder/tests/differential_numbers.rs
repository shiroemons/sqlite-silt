#![forbid(unsafe_code)]
//! Differential tests on numbers at the limits of their column, and on integers that an `f64` cannot
//! tell apart. IDs often have more than 53 bits, and a search for one must not find its neighbor.

use std::collections::{BTreeMap, BTreeSet};

use serde_json::{Map, Value, json};
use silt_builder::{
    BuildDocument, BuildFastField, BuildSchema, FacetInput, FastFieldValue, Result, build_to_bytes,
};
use silt_engine::{
    DistinctConfig, DocId, FastFieldKind, FieldId, Index, Number, Query, ReferenceDocument,
    ReferenceEngine, ReferenceSchema, SearchResponse, SortOrder, SortSpec,
};

/// Leaves the last group of eight documents incomplete, as columns are read in such groups.
const DOCS: u32 = 2_997;

const COLUMNS: [(&str, FastFieldKind); 4] = [
    ("product_id", FastFieldKind::I64),
    ("code", FastFieldKind::U32),
    ("ratio", FastFieldKind::F32),
    ("amount", FastFieldKind::F64),
];

const IDS: [i64; 14] = [
    i64::MIN,
    i64::MIN + 1,
    -(1 << 53) - 1,
    -(1 << 53),
    -1,
    0,
    1,
    (1 << 53) - 1,
    1 << 53,
    (1 << 53) + 1,
    (1 << 53) + 2,
    (1 << 53) + 3,
    i64::MAX - 1,
    i64::MAX,
];

const CODES: [u32; 7] = [0, 1, 2, 1 << 24, (1 << 24) + 1, u32::MAX - 1, u32::MAX];

const RATIOS: [f32; 7] = [-1.5, -0.0, 0.0, 0.1, 1.0, 16_777_216.0, 1e30];

const AMOUNTS: [f64; 7] = [
    -1e300,
    -0.0,
    0.0,
    0.1,
    9_007_199_254_740_992.0,
    9_007_199_254_740_994.0,
    1e300,
];

const BOUNDS: [&str; 18] = [
    "-1e19",
    "-9223372036854775809",
    "-9223372036854775808",
    "-9007199254740993",
    "-1",
    "-0.5",
    "0",
    "0.1",
    "1",
    "16777217",
    "4294967295",
    "4294967295.5",
    "4294967296",
    "9007199254740992",
    "9007199254740993",
    "9223372036854775807",
    "9223372036854775808",
    "1e19",
];

/// Operators of `filters`, and the bounds of a range in `filter` that mean the same.
const OPERATORS: [(&str, &[&str]); 6] = [
    ("=", &["gte", "lte"]),
    ("!=", &["ne"]),
    ("<", &["lt"]),
    ("<=", &["lte"]),
    (">", &["gt"]),
    (">=", &["gte"]),
];

/// Returns the values of every document in the order of [`COLUMNS`].
fn values() -> impl Iterator<Item = [FastFieldValue; 4]> {
    // The columns change at different paces, so that their values meet in many combinations.
    let codes = CODES.into_iter().flat_map(|code| [code; 3]).cycle();
    let ratios = RATIOS.into_iter().flat_map(|ratio| [ratio; 5]).cycle();
    let amounts = AMOUNTS.into_iter().flat_map(|amount| [amount; 2]).cycle();
    let ids = IDS.into_iter().cycle();
    (0..DOCS).zip(ids.zip(codes)).zip(ratios.zip(amounts)).map(
        |((_, (id, code)), (ratio, amount))| {
            [
                FastFieldValue::I64(id),
                FastFieldValue::U32(code),
                FastFieldValue::F32(ratio),
                FastFieldValue::F64(amount),
            ]
        },
    )
}

fn number_of(value: FastFieldValue) -> Number {
    match value {
        FastFieldValue::I64(value) => value.into(),
        FastFieldValue::U32(value) => value.into(),
        FastFieldValue::F32(value) => f64::from(value).into(),
        FastFieldValue::F64(value) => value.into(),
    }
}

fn build_pair() -> Result<(Index, ReferenceEngine)> {
    let mut schema = BuildSchema::default_ec_catalog();
    schema.text_fields.truncate(1);
    schema.facet_fields.truncate(1);
    schema.explicit_facet_count = 1;
    schema.fast_fields = COLUMNS
        .map(|(name, kind)| BuildFastField {
            name: name.to_owned(),
            kind,
        })
        .to_vec();
    let mut reference_schema = ReferenceSchema::default_ec_catalog();
    reference_schema.text_fields.truncate(1);

    let titles = [1, 2, 3, 4].map(|words| "item ".repeat(words));
    // Documents of the rare category are read one by one instead of as whole columns.
    let categories = [1, 2, 2, 2, 2, 2, 2, 2, 2, 2];
    let texts = titles.iter().cycle().zip(categories.into_iter().cycle());

    let mut build_docs = Vec::new();
    let mut reference_docs = Vec::new();
    for ((external_id, values), (title, category)) in (1_u32..).zip(values()).zip(texts) {
        build_docs.push(BuildDocument {
            external_id: external_id.into(),
            text_fields: vec![title.clone()],
            facet_values: vec![FacetInput::Int(category)],
            fast_values: values.to_vec(),
            stored_fields: BTreeMap::new(),
            geo: None,
        });
        reference_docs.push(ReferenceDocument {
            doc_id: DocId(external_id.saturating_sub(1)),
            external_id: external_id.into(),
            text_fields: BTreeMap::from([(FieldId(0), title.clone())]),
            facet_fields: BTreeMap::from([("category_id".to_owned(), category)]),
            string_facets: BTreeMap::new(),
            fast_fields: COLUMNS
                .iter()
                .zip(values)
                .map(|(&(name, _), value)| (name.to_owned(), number_of(value)))
                .collect(),
            geo: None,
        });
    }
    let (bytes, _) = build_to_bytes(&schema, &build_docs)?;
    let reference = ReferenceEngine::new(reference_schema, reference_docs);
    Ok((Index::from_bytes(bytes)?, reference))
}

fn external_ids(response: &SearchResponse) -> Vec<i64> {
    response.hits.iter().map(|hit| hit.external_id).collect()
}

/// Checks that both engines give the same response, and returns it.
fn assert_agreement(
    index: &Index,
    reference: &ReferenceEngine,
    query: &Query,
) -> Result<SearchResponse> {
    let actual = index.search(query)?;
    let expected = reference.search(query)?;
    let label = json!(query);
    assert_eq!(actual.total_hits, expected.total_hits, "{label}");
    assert_eq!(actual.facets, expected.facets, "{label}");
    assert_eq!(external_ids(&actual), external_ids(&expected), "{label}");
    Ok(actual)
}

#[test]
fn filters_on_numbers_match_reference() -> Result<()> {
    let (index, reference) = build_pair()?;
    for (field, _) in COLUMNS {
        for bound in BOUNDS {
            let number: Value = serde_json::from_str(bound).unwrap();
            for (operator, names) in OPERATORS {
                for category in [None, Some(1), Some(2)] {
                    let mut filter = Map::new();
                    if let Some(category) = category {
                        filter.insert("category_id".to_owned(), json!([category]));
                    }
                    let by_text = json!({
                        "filter": filter,
                        "filters": format!("{field} {operator} {bound}"),
                        "facets": ["category_id"],
                    });
                    let range: Map<_, _> = names
                        .iter()
                        .map(|&name| (name.to_owned(), number.clone()))
                        .collect();
                    filter.insert(field.to_owned(), range.into());
                    let by_range = json!({ "filter": filter, "facets": ["category_id"] });
                    for query in [by_text, by_range] {
                        let query = serde_json::from_value(query).unwrap();
                        assert_agreement(&index, &reference, &query)?;
                    }
                }
            }
        }
    }
    Ok(())
}

/// Compares with the values themselves, as both engines could be wrong in the same way.
#[test]
fn filters_on_integers_are_exact() -> Result<()> {
    let (index, _) = build_pair()?;
    for (column, (field, _)) in COLUMNS.into_iter().enumerate().take(2) {
        let stored: Vec<i128> = values()
            .filter_map(|values| match number_of(values[column]) {
                Number::Int(value) => Some(value.into()),
                Number::Float(_) => None,
            })
            .collect();
        assert_eq!(stored.len(), 2_997);
        for bound in BOUNDS {
            // Beyond `i64`, a bound stands for the closest `f64`, which here is the smallest `i64`.
            let Ok(limit) = bound.replace("775809", "775808").parse::<i128>() else {
                continue;
            };
            for (operator, _) in OPERATORS {
                let holds = |value: i128| match operator {
                    "=" => value == limit,
                    "!=" => value != limit,
                    "<" => value < limit,
                    "<=" => value <= limit,
                    ">" => value > limit,
                    _ => value >= limit,
                };
                let expected = stored.iter().filter(|&&value| holds(value)).count();
                let response = index.search(&Query {
                    filters: Some(format!("{field} {operator} {bound}")),
                    ..Query::default()
                })?;
                let label = format!("{field} {operator} {bound}");
                assert_eq!(response.total_hits, expected as u64, "{label}");
            }
        }
    }
    Ok(())
}

#[test]
fn distinct_on_numbers_matches_reference() -> Result<()> {
    let (index, reference) = build_pair()?;
    // Positive and negative zero are one group.
    let groups = [IDS.len(), CODES.len(), RATIOS.len() - 1, AMOUNTS.len() - 1];
    for ((field, _), groups) in COLUMNS.into_iter().zip(groups) {
        for (max_per_group, q) in [(1, ""), (2, ""), (1, "item"), (3, "item")] {
            for order in [None, Some(SortOrder::Asc), Some(SortOrder::Desc)] {
                let sort = order.map(|order| SortSpec {
                    field: field.to_owned(),
                    order,
                });
                let query = Query {
                    q: q.to_owned(),
                    distinct: Some(DistinctConfig::on_field(field, max_per_group)),
                    sort: sort.into_iter().collect(),
                    limit: 100,
                    candidate_limit: 5_000,
                    ..Query::default()
                };
                let response = assert_agreement(&index, &reference, &query)?;
                assert_eq!(response.hits.len(), groups * max_per_group);
            }
        }
    }
    Ok(())
}

#[test]
fn distinct_keeps_one_document_of_each_neighboring_id() -> Result<()> {
    let (index, _) = build_pair()?;
    let response = index.search(&Query {
        distinct: Some(DistinctConfig::on_field("product_id", 1)),
        limit: 100,
        ..Query::default()
    })?;
    let ids: Vec<Number> = values().map(|values| number_of(values[0])).collect();
    let found: BTreeSet<i64> = response
        .hits
        .iter()
        .filter_map(|hit| match ids[hit.doc_id.as_usize()] {
            Number::Int(id) => Some(id),
            Number::Float(_) => None,
        })
        .collect();
    assert_eq!(response.hits.len(), IDS.len());
    assert_eq!(found, BTreeSet::from(IDS));
    Ok(())
}
