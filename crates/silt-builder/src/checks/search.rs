#![forbid(unsafe_code)]
//! Checks `[search]`, whose values a query could have, too. A query may name what an index does not have,
//! because it can be meant for several indexes. In a schema, that is a mistake.

use silt_engine::query::{DEFAULT_CANDIDATE_LIMIT, DEFAULT_LIMIT};
use silt_engine::{SearchDefaults, SearchPolicy, SiltError, parse_snippet_attribute_spec};

use super::unknown_name;
use crate::writer::BuildSchema;
use crate::{BuildError, Result};

/// Refuses values that no search can use in an index with the fields of `schema`.
pub(super) fn check(search: &SearchDefaults, schema: &BuildSchema) -> Result<()> {
    check_values(search)?;

    let fast: Vec<&str> = (schema.fast_fields.iter())
        .map(|field| field.name.as_str())
        .collect();
    for name in search.boost.iter().flat_map(|boost| boost.keys()) {
        if !fast.contains(&name.as_str()) {
            return Err(unknown_name("search.boost", name, &fast));
        }
    }
    let text: Vec<&str> = (schema.text_fields.iter())
        .map(|field| field.name.as_str())
        .collect();
    let key = "search.disable_typo_tolerance_on_attributes";
    for name in (search.disable_typo_tolerance_on_attributes.iter()).flatten() {
        if !text.contains(&name.as_str()) {
            return Err(unknown_name(key, name, &text));
        }
    }

    for entry in search.attributes_to_retrieve.iter().flatten() {
        check_stored("search.attributes_to_retrieve", entry, false, schema)?;
    }
    for entry in search.attributes_to_highlight.iter().flatten() {
        check_stored("search.attributes_to_highlight", entry, true, schema)?;
    }
    for entry in search.attributes_to_snippet.iter().flatten() {
        let (name, _) = parse_snippet_attribute_spec(entry);
        check_stored("search.attributes_to_snippet", name, true, schema)?;
    }
    Ok(())
}

fn check_values(search: &SearchDefaults) -> Result<()> {
    // An index can be searched without a policy, so only the limits that every policy has count here.
    let any_policy = SearchPolicy {
        max_limit: usize::MAX,
        max_total_window: usize::MAX,
        max_candidate_limit: usize::MAX,
        max_facet_limit: usize::MAX,
        max_boosts: usize::MAX,
        ..SearchPolicy::default()
    };
    search
        .check_with_policy(&any_policy)
        .map_err(|err| match err {
            SiltError::InvalidQuery(message) => invalid(&message),
            err => err.into(),
        })?;

    let limit = search.limit.unwrap_or(DEFAULT_LIMIT);
    let candidates = search.candidate_limit.unwrap_or(DEFAULT_CANDIDATE_LIMIT);
    if candidates > 0 && limit > candidates {
        return Err(invalid(&format!(
            "limit is {limit}, but no search has more hits than its candidate_limit, which is {candidates}"
        )));
    }
    if search.attributes_to_highlight.is_some() && search.highlight != Some(true) {
        return Err(invalid(
            "attributes_to_highlight has no effect without `highlight = true`",
        ));
    }
    Ok(())
}

/// Checks an `entry` of a list of stored fields: `*`, a name, or `-` and a name.
///
/// Only some lists can have a `nested` name, which stands for a part of a stored object.
fn check_stored(key: &str, entry: &str, nested: bool, schema: &BuildSchema) -> Result<()> {
    if entry == "*" {
        return Ok(());
    }
    let stored = |name: &str| schema.stored_fields.iter().any(|field| field == name);
    let (name, is_excluded) = entry
        .strip_prefix('-')
        .map_or((entry, false), |name| (name, true));
    let root = name.split_once('.').map(|(root, _)| root);
    if is_excluded && stored(name) {
        return Ok(());
    }
    match root {
        None if stored(name) => return Ok(()),
        Some(root) if stored(root) && !is_excluded => {
            if nested {
                return Ok(());
            }
            return Err(BuildError::InvalidSchema(format!(
                "{key} `{name}` is a part of the stored field `{root}`, but hits only have whole fields. \
                 Use `{root}`"
            )));
        }
        Some(root) if stored(name) => {
            return Err(BuildError::InvalidSchema(format!(
                "{key} `{name}` is taken for a part of `{root}`, which is not stored. Add `{root}` to \
                 `fields.stored`"
            )));
        }
        _ => {}
    }
    if schema.text_fields.iter().any(|field| field.name == name) {
        return Err(BuildError::InvalidSchema(format!(
            "{key} `{name}` is not stored. Add `store = true` to its [[fields.text]]"
        )));
    }
    let known: Vec<&str> = schema.stored_fields.iter().map(String::as_str).collect();
    Err(unknown_name(key, name, &known))
}

fn invalid(message: &str) -> BuildError {
    BuildError::InvalidSchema(format!("[search]: {message}"))
}
