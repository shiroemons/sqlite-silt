//! WebAssembly (`wasm-bindgen`) bindings for Silt.
//!
//! Exposes [`SiltIndex`] (single in-memory `.silt` snapshot) and [`SiltRegistry`] (multi-index
//! alias registry matching `silt-sqlite`) to browsers, Node.js, Deno, Bun, and edge JS runtimes.
//! All search logic lives in `silt-engine` and [`core`], both of which enforce
//! `#![forbid(unsafe_code)]`.

#![forbid(unsafe_code)]

use wasm_bindgen::prelude::*;

pub mod core;

pub use core::{HitRow, WasmIndex, WasmRegistry, wasm_version};

/// Returns the `silt-wasm` package version string.
#[wasm_bindgen(js_name = extensionVersion)]
#[must_use]
pub fn extension_version() -> String {
    wasm_version().to_owned()
}

/// Single in-memory `.silt` v1 search index with a reusable scratch buffer.
#[wasm_bindgen]
#[derive(Debug)]
pub struct SiltIndex {
    inner: WasmIndex,
}

#[wasm_bindgen]
impl SiltIndex {
    /// Parses and validates an immutable `.silt` v1 snapshot from a `Uint8Array`.
    ///
    /// # Errors
    /// Throws a JS `Error` if the byte buffer violates any `.silt` v1 structural invariant.
    #[wasm_bindgen(js_name = fromBytes)]
    pub fn from_bytes(bytes: &[u8]) -> Result<Self, JsError> {
        let inner = WasmIndex::from_bytes(bytes.to_vec()).map_err(|msg| JsError::new(&msg))?;
        Ok(Self { inner })
    }

    /// Parses and decrypts an encrypted (`SILTENC\0`) or plaintext `.silt` snapshot using a
    /// 32-byte raw key (`Uint8Array`).
    ///
    /// # Errors
    /// Throws a JS `Error` if key length, decryption, or structural validation fails.
    #[wasm_bindgen(js_name = fromBytesWithKey)]
    pub fn from_bytes_with_key(bytes: &[u8], key: &[u8]) -> Result<Self, JsError> {
        let inner = WasmIndex::from_bytes_with_key(bytes.to_vec(), key)
            .map_err(|msg| JsError::new(&msg))?;
        Ok(Self { inner })
    }

    /// Parses and decrypts an encrypted (`SILTENC\0`) or plaintext `.silt` snapshot using an
    /// Argon2id passphrase.
    ///
    /// # Errors
    /// Throws a JS `Error` if the passphrase is invalid, decryption fails, or validation fails.
    #[wasm_bindgen(js_name = fromBytesWithPassphrase)]
    pub fn from_bytes_with_passphrase(bytes: &[u8], passphrase: &str) -> Result<Self, JsError> {
        let inner = WasmIndex::from_bytes_with_passphrase(bytes.to_vec(), passphrase)
            .map_err(|msg| JsError::new(&msg))?;
        Ok(Self { inner })
    }

    /// Whether this index was opened from an encrypted `SILTENC\0` envelope.
    #[wasm_bindgen(getter, js_name = isEncrypted)]
    #[must_use]
    #[expect(
        clippy::missing_const_for_fn,
        reason = "#[wasm_bindgen] does not support const fn exports"
    )]
    pub fn is_encrypted(&self) -> bool {
        self.inner.is_encrypted()
    }

    /// Number of indexed documents.
    #[wasm_bindgen(getter, js_name = docCount)]
    #[must_use]
    #[expect(
        clippy::missing_const_for_fn,
        reason = "#[wasm_bindgen] does not support const fn exports"
    )]
    pub fn doc_count(&self) -> u32 {
        self.inner.doc_count()
    }

    /// Number of unique vocabulary terms.
    #[wasm_bindgen(getter, js_name = termCount)]
    #[must_use]
    #[expect(
        clippy::missing_const_for_fn,
        reason = "#[wasm_bindgen] does not support const fn exports"
    )]
    pub fn term_count(&self) -> u32 {
        self.inner.term_count()
    }

    /// Verifies full payload and section CRC32C checksums.
    ///
    /// # Errors
    /// Throws a JS `Error` on checksum mismatch or corruption.
    #[wasm_bindgen(js_name = verifyPayload)]
    pub fn verify_payload(&self) -> Result<(), JsError> {
        self.inner
            .verify_payload()
            .map_err(|msg| JsError::new(&msg))
    }

    /// Returns diagnostic index metadata serialized as JSON.
    ///
    /// # Errors
    /// Throws a JS `Error` if JSON serialization fails.
    #[wasm_bindgen(js_name = infoJson)]
    pub fn info_json(&self) -> Result<String, JsError> {
        self.inner.info_json().map_err(|msg| JsError::new(&msg))
    }

    /// Returns `info`, what callers under `policy_json` may know about the index, and that `policy`.
    ///
    /// # Errors
    /// Throws a JS `Error` if the policy is not valid.
    #[wasm_bindgen(js_name = infoWithPolicyJson)]
    pub fn info_with_policy_json(&self, policy_json: &str) -> Result<String, JsError> {
        self.inner
            .info_with_policy_json(policy_json)
            .map_err(|msg| JsError::new(&msg))
    }

    /// Returns `{ field: { min, max } }` numeric Fast Field bounds serialized as JSON.
    ///
    /// # Errors
    /// Throws a JS `Error` if reading bounds or JSON serialization fails.
    #[wasm_bindgen(js_name = fastFieldBoundsJson)]
    pub fn fast_field_bounds_json(&self) -> Result<String, JsError> {
        self.inner
            .fast_field_bounds_json()
            .map_err(|msg| JsError::new(&msg))
    }

    /// Executes `query_json` and returns the full `SearchResponse` serialized as JSON.
    ///
    /// # Errors
    /// Throws a JS `Error` if `query_json` is invalid or search fails.
    #[wasm_bindgen(js_name = searchJson)]
    pub fn search_json(&mut self, query_json: &str) -> Result<String, JsError> {
        self.inner
            .search_json(query_json)
            .map_err(|msg| JsError::new(&msg))
    }

    /// Executes `query_json` and returns a JSON array of `{ rank, doc_id, score, pinned }` rows
    /// compatible with SQLite `json_each(...)` joins.
    ///
    /// # Errors
    /// Throws a JS `Error` if `query_json` is invalid or search fails.
    #[wasm_bindgen(js_name = hitsJson)]
    pub fn hits_json(&mut self, query_json: &str) -> Result<String, JsError> {
        self.inner
            .hits_json(query_json)
            .map_err(|msg| JsError::new(&msg))
    }

    /// Like `searchJson`, but only as far as the policy in `policy_json` allows it.
    ///
    /// # Errors
    /// Throws a JS `Error` in the same cases, and if the policy is not valid or refuses the query.
    #[wasm_bindgen(js_name = searchWithPolicyJson)]
    pub fn search_with_policy_json(
        &mut self,
        query_json: &str,
        policy_json: &str,
    ) -> Result<String, JsError> {
        self.inner
            .search_with_policy_json(query_json, policy_json)
            .map_err(|msg| JsError::new(&msg))
    }

    /// Like `hitsJson`, but only as far as the policy in `policy_json` allows it.
    ///
    /// # Errors
    /// Throws a JS `Error` in the same cases, and if the policy is not valid or refuses the query.
    #[wasm_bindgen(js_name = hitsWithPolicyJson)]
    pub fn hits_with_policy_json(
        &mut self,
        query_json: &str,
        policy_json: &str,
    ) -> Result<String, JsError> {
        self.inner
            .hits_with_policy_json(query_json, policy_json)
            .map_err(|msg| JsError::new(&msg))
    }
}

/// Alias-keyed registry of in-memory `.silt` snapshots matching `silt-sqlite`'s SQL API.
#[wasm_bindgen]
#[derive(Debug, Default)]
pub struct SiltRegistry {
    inner: WasmRegistry,
}

#[wasm_bindgen]
impl SiltRegistry {
    /// Creates an empty `SiltRegistry`.
    #[wasm_bindgen(constructor)]
    #[must_use]
    pub fn new() -> Self {
        Self {
            inner: WasmRegistry::new(),
        }
    }

    /// Validates `bytes` and registers the `.silt` snapshot under `alias`.
    ///
    /// Returns a JSON status envelope matching `silt_open`.
    ///
    /// # Errors
    /// Throws a JS `Error` if `alias` is empty or `bytes` fails validation.
    #[wasm_bindgen(js_name = openBytes)]
    pub fn open_bytes(&mut self, alias: &str, bytes: &[u8]) -> Result<String, JsError> {
        self.inner
            .open_bytes(alias, bytes.to_vec())
            .map_err(|msg| JsError::new(&msg))
    }

    /// Decrypts and registers an encrypted `.silt` snapshot under `alias` using a 32-byte raw key.
    ///
    /// # Errors
    /// Throws a JS `Error` if `alias` is empty, key/decryption fails, or validation fails.
    #[wasm_bindgen(js_name = openBytesWithKey)]
    pub fn open_bytes_with_key(
        &mut self,
        alias: &str,
        bytes: &[u8],
        key: &[u8],
    ) -> Result<String, JsError> {
        self.inner
            .open_bytes_with_key(alias, bytes.to_vec(), key)
            .map_err(|msg| JsError::new(&msg))
    }

    /// Decrypts and registers an encrypted `.silt` snapshot under `alias` using an Argon2id passphrase.
    ///
    /// # Errors
    /// Throws a JS `Error` if `alias` is empty, decryption fails, or validation fails.
    #[wasm_bindgen(js_name = openBytesWithPassphrase)]
    pub fn open_bytes_with_passphrase(
        &mut self,
        alias: &str,
        bytes: &[u8],
        passphrase: &str,
    ) -> Result<String, JsError> {
        self.inner
            .open_bytes_with_passphrase(alias, bytes.to_vec(), passphrase)
            .map_err(|msg| JsError::new(&msg))
    }

    /// Validates `bytes` before replacing `alias`, keeping any existing snapshot on error.
    ///
    /// Returns a JSON status envelope matching `silt_reload`.
    ///
    /// # Errors
    /// Throws a JS `Error` if `alias` is empty or `bytes` fails validation.
    #[wasm_bindgen(js_name = reloadBytes)]
    pub fn reload_bytes(&mut self, alias: &str, bytes: &[u8]) -> Result<String, JsError> {
        self.inner
            .reload_bytes(alias, bytes.to_vec())
            .map_err(|msg| JsError::new(&msg))
    }

    /// Decrypts and validates `bytes` using a 32-byte raw key before replacing `alias`.
    ///
    /// # Errors
    /// Throws a JS `Error` if `alias` is empty, key/decryption fails, or validation fails.
    #[wasm_bindgen(js_name = reloadBytesWithKey)]
    pub fn reload_bytes_with_key(
        &mut self,
        alias: &str,
        bytes: &[u8],
        key: &[u8],
    ) -> Result<String, JsError> {
        self.inner
            .reload_bytes_with_key(alias, bytes.to_vec(), key)
            .map_err(|msg| JsError::new(&msg))
    }

    /// Decrypts and validates `bytes` using an Argon2id passphrase before replacing `alias`.
    ///
    /// # Errors
    /// Throws a JS `Error` if `alias` is empty, decryption fails, or validation fails.
    #[wasm_bindgen(js_name = reloadBytesWithPassphrase)]
    pub fn reload_bytes_with_passphrase(
        &mut self,
        alias: &str,
        bytes: &[u8],
        passphrase: &str,
    ) -> Result<String, JsError> {
        self.inner
            .reload_bytes_with_passphrase(alias, bytes.to_vec(), passphrase)
            .map_err(|msg| JsError::new(&msg))
    }

    /// Returns metadata JSON matching `silt_info`.
    ///
    /// # Errors
    /// Throws a JS `Error` if `alias` is not open.
    #[wasm_bindgen(js_name = infoJson)]
    pub fn info_json(&self, alias: &str) -> Result<String, JsError> {
        self.inner
            .info_json(alias)
            .map_err(|msg| JsError::new(&msg))
    }

    /// Returns what callers under `policy_json` may know about `alias`, and the policy as `policy`.
    ///
    /// # Errors
    /// Throws a JS `Error` if `alias` is not open or the policy is not valid.
    #[wasm_bindgen(js_name = infoWithPolicyJson)]
    pub fn info_with_policy_json(&self, alias: &str, policy_json: &str) -> Result<String, JsError> {
        self.inner
            .info_with_policy_json(alias, policy_json)
            .map_err(|msg| JsError::new(&msg))
    }

    /// Returns `{ field: { min, max } }` numeric Fast Field bounds for `alias` as JSON.
    ///
    /// # Errors
    /// Throws a JS `Error` if `alias` is not open or reading bounds fails.
    #[wasm_bindgen(js_name = fastFieldBoundsJson)]
    pub fn fast_field_bounds_json(&self, alias: &str) -> Result<String, JsError> {
        self.inner
            .fast_field_bounds_json(alias)
            .map_err(|msg| JsError::new(&msg))
    }

    /// Verifies full payload and section CRC32C checksums for `alias`.
    ///
    /// # Errors
    /// Throws a JS `Error` if `alias` is not open or checksum verification fails.
    #[wasm_bindgen(js_name = verifyPayload)]
    pub fn verify_payload(&self, alias: &str) -> Result<(), JsError> {
        self.inner
            .verify_payload(alias)
            .map_err(|msg| JsError::new(&msg))
    }

    /// Unregisters `alias`, returning `true` if it was open.
    pub fn close(&mut self, alias: &str) -> bool {
        self.inner.close(alias)
    }

    /// Returns `true` if `alias` is currently registered.
    #[must_use]
    pub fn has(&self, alias: &str) -> bool {
        self.inner.has(alias)
    }

    /// Returns a JSON array of currently open alias names.
    ///
    /// # Errors
    /// Throws a JS `Error` if JSON serialization fails.
    #[wasm_bindgen(js_name = aliasesJson)]
    pub fn aliases_json(&self) -> Result<String, JsError> {
        serde_json::to_string(&self.inner.aliases())
            .map_err(|err| JsError::new(&format!("JSON encode error: {err}")))
    }

    /// Executes `query_json` against `alias` and returns the full `SearchResponse` as JSON.
    ///
    /// # Errors
    /// Throws a JS `Error` if `alias` is not open or the query fails.
    #[wasm_bindgen(js_name = searchJson)]
    pub fn search_json(&mut self, alias: &str, query_json: &str) -> Result<String, JsError> {
        self.inner
            .search_json(alias, query_json)
            .map_err(|msg| JsError::new(&msg))
    }

    /// Executes `query_json` against `alias` and returns a JSON array of
    /// `{ rank, doc_id, score, pinned }` rows compatible with SQLite `json_each(...)`.
    ///
    /// # Errors
    /// Throws a JS `Error` if `alias` is not open or the query fails.
    #[wasm_bindgen(js_name = hitsJson)]
    pub fn hits_json(&mut self, alias: &str, query_json: &str) -> Result<String, JsError> {
        self.inner
            .hits_json(alias, query_json)
            .map_err(|msg| JsError::new(&msg))
    }

    /// Like `searchJson`, but only as far as the policy in `policy_json` allows it.
    ///
    /// # Errors
    /// Throws a JS `Error` in the same cases, and if the policy is not valid or refuses the query.
    #[wasm_bindgen(js_name = searchWithPolicyJson)]
    pub fn search_with_policy_json(
        &mut self,
        alias: &str,
        query_json: &str,
        policy_json: &str,
    ) -> Result<String, JsError> {
        self.inner
            .search_with_policy_json(alias, query_json, policy_json)
            .map_err(|msg| JsError::new(&msg))
    }

    /// Like `hitsJson`, but only as far as the policy in `policy_json` allows it.
    ///
    /// # Errors
    /// Throws a JS `Error` in the same cases, and if the policy is not valid or refuses the query.
    #[wasm_bindgen(js_name = hitsWithPolicyJson)]
    pub fn hits_with_policy_json(
        &mut self,
        alias: &str,
        query_json: &str,
        policy_json: &str,
    ) -> Result<String, JsError> {
        self.inner
            .hits_with_policy_json(alias, query_json, policy_json)
            .map_err(|msg| JsError::new(&msg))
    }
}
