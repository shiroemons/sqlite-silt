#![forbid(unsafe_code)]
//! Tests that searches through the C ABI and JNI use the defaults of the index.

use silt_ffi::{FfiError, FfiIndex};

#[path = "../../silt-builder/tests/common/search_defaults.rs"]
mod common;

use common::{TempIndex, TestResult, check_every_key};

fn open(path: &std::path::Path) -> TestResult<FfiIndex> {
    let path = path.to_str().ok_or("path is not UTF-8")?;
    FfiIndex::open_path(path, false).map_err(|err| err.message.into())
}

#[test]
fn searches_use_the_defaults_of_the_index() -> TestResult {
    check_every_key(|path, query| {
        let found = open(path)?.search_json(query).map_err(|err| err.message)?;
        Ok(serde_json::from_str(&found)?)
    })
}

#[test]
fn searches_with_a_policy_use_the_defaults_of_the_index() -> TestResult {
    let policy = format!(r#"{{"max_candidate_limit":{}}}"#, usize::MAX);
    check_every_key(|path, query| {
        let found = open(path)?.search_with_policy_json(query, Some(&policy));
        Ok(serde_json::from_str(&found.map_err(|err| err.message)?)?)
    })
}

#[test]
fn defaults_that_a_policy_does_not_allow_are_lowered() -> TestResult {
    let file = TempIndex::with_defaults("limit = 5")?;
    let index = open(file.path())?;
    let policy = Some(r#"{"max_limit":2}"#);
    let hits = |query: &str| -> Result<usize, FfiError> {
        let found = index.search_with_policy_json(query, policy)?;
        Ok(found.matches("\"external_id\"").count())
    };
    assert_eq!(hits(r#"{"q":"mug"}"#), Ok(2));
    assert!(hits(r#"{"q":"mug","limit":5}"#).is_err());
    Ok(())
}
