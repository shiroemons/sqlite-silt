#![forbid(unsafe_code)]
//! Tests that searches through the Wasm bindings use the defaults of the index.

use silt_wasm::{WasmIndex, WasmRegistry};

#[path = "../../silt-builder/tests/common/search_defaults.rs"]
mod common;

use common::{TestResult, check_every_key};

#[test]
fn a_single_index_uses_its_defaults() -> TestResult {
    check_every_key(|path, query| {
        let mut index = WasmIndex::from_bytes(std::fs::read(path)?)?;
        Ok(serde_json::from_str(&index.search_json(query)?)?)
    })
}

#[test]
fn the_indexes_of_a_registry_use_their_defaults() -> TestResult {
    check_every_key(|path, query| {
        let mut registry = WasmRegistry::new();
        registry.open_bytes("products", std::fs::read(path)?)?;
        Ok(serde_json::from_str(
            &registry.search_json("products", query)?,
        )?)
    })
}
