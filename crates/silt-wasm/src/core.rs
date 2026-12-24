#![forbid(unsafe_code)]
//! Pure-Rust core behind `silt-wasm`.
//!
//! Separated from `#[wasm_bindgen]` glue so every method, JSON envelope, error path, and
//! scratch-buffer reuse path can be thoroughly tested under native `cargo nextest` as well as
//! inside WebAssembly runtimes.

use std::collections::HashMap;

use serde::Serialize;
use serde_json::json;
use silt_engine::{
    Index, IndexInfo, PolicyInfo, SearchPolicy, SearchResponse, SearchScratch, SiltKey,
};

/// Ranked hit row matching `silt-sqlite`'s `silt_hits(alias, query_json)` schema.
///
/// Serialized by [`WasmIndex::hits_json`] and [`WasmRegistry::hits_json`] so SQLite Wasm
/// queries can join hits via `json_each(silt_hits_json(?, ?))` without requiring a custom
/// SQLite build or virtual table extension.
#[derive(Debug, Clone, PartialEq, Serialize)]
pub struct HitRow {
    /// 1-based rank matching `silt_hits.rank`.
    pub rank: u64,
    /// External document identifier matching `silt_hits.doc_id` (`SearchHit::external_id`).
    pub doc_id: i64,
    /// Final re-ranked score matching `silt_hits.score`.
    pub score: f64,
    /// Whether this document was pinned to the top of results.
    pub pinned: bool,
}

/// Package version reported in `open` / `reload` / `info` JSON envelopes.
#[must_use]
pub const fn wasm_version() -> &'static str {
    env!("CARGO_PKG_VERSION")
}

/// Single in-memory `.silt` index paired with a reusable [`SearchScratch`] buffer.
#[derive(Debug)]
pub struct WasmIndex {
    index: Index,
    scratch: SearchScratch,
}

impl WasmIndex {
    /// Parses and validates an immutable `.silt` v1 snapshot from owned bytes.
    ///
    /// # Errors
    /// Returns a descriptive error string if the byte buffer fails header, TOC, or metadata
    /// validation.
    pub fn from_bytes(bytes: Vec<u8>) -> Result<Self, String> {
        let index =
            Index::from_bytes(bytes).map_err(|err| format!("silt failed to open bytes: {err}"))?;
        Ok(Self {
            index,
            scratch: SearchScratch::new(),
        })
    }

    /// Parses and decrypts an encrypted (`SILTENC\0`) or plaintext `.silt` snapshot using a
    /// 32-byte raw key (HKDF-SHA256 + `XChaCha20-Poly1305`).
    ///
    /// # Errors
    /// Returns an error string if the key length is invalid, decryption fails, or validation fails.
    pub fn from_bytes_with_key(bytes: Vec<u8>, raw_key: &[u8]) -> Result<Self, String> {
        let key = SiltKey::from_raw_slice(raw_key)
            .map_err(|err| format!("silt invalid encryption key: {err}"))?;
        let index = Index::from_bytes_with_key(bytes, &key)
            .map_err(|err| format!("silt failed to open encrypted bytes: {err}"))?;
        Ok(Self {
            index,
            scratch: SearchScratch::new(),
        })
    }

    /// Parses and decrypts an encrypted (`SILTENC\0`) or plaintext `.silt` snapshot using an
    /// Argon2id passphrase.
    ///
    /// # Errors
    /// Returns an error string if the passphrase is empty, decryption fails, or validation fails.
    pub fn from_bytes_with_passphrase(bytes: Vec<u8>, passphrase: &str) -> Result<Self, String> {
        let key = SiltKey::from_passphrase(passphrase)
            .map_err(|err| format!("silt invalid passphrase: {err}"))?;
        let index = Index::from_bytes_with_key(bytes, &key)
            .map_err(|err| format!("silt failed to open encrypted bytes: {err}"))?;
        Ok(Self {
            index,
            scratch: SearchScratch::new(),
        })
    }

    /// Returns `true` if this index was decrypted from an encrypted `SILTENC\0` envelope.
    #[must_use]
    pub const fn is_encrypted(&self) -> bool {
        self.index.is_encrypted()
    }

    /// Number of indexed documents.
    #[must_use]
    pub const fn doc_count(&self) -> u32 {
        self.index.doc_count()
    }

    /// Number of unique vocabulary terms.
    #[must_use]
    pub const fn term_count(&self) -> u32 {
        self.index.term_count()
    }

    /// Verifies the full payload CRC32C and every TOC section checksum.
    ///
    /// # Errors
    /// Returns an error string on checksum mismatch or structural corruption.
    pub fn verify_payload(&self) -> Result<(), String> {
        self.index
            .verify_payload()
            .map_err(|err| format!("silt checksum verification failed: {err}"))
    }

    /// Returns diagnostic index metadata serialized as JSON.
    ///
    /// # Errors
    /// Returns an error string if JSON serialization fails.
    pub fn info_json(&self) -> Result<String, String> {
        serde_json::to_string(&self.index.info()).map_err(|err| format!("JSON encode error: {err}"))
    }

    /// Returns a [`PolicyInfo`] for the policy in `policy_json`.
    ///
    /// # Errors
    /// Returns an error string if the policy is not valid or JSON serialization fails.
    pub fn info_with_policy_json(&self, policy_json: &str) -> Result<String, String> {
        let described = self
            .index
            .info_for_policy_json(policy_json)
            .map_err(|err| format!("silt_info failed: {err}"))?;
        encode_json(&described)
    }

    /// Returns `{ field: { min, max } }` numeric Fast Field bounds serialized as JSON.
    ///
    /// # Errors
    /// Returns an error string if reading Fast Field bounds or JSON encoding fails.
    pub fn fast_field_bounds_json(&self) -> Result<String, String> {
        encode_fast_field_bounds_json(&self.index)
    }

    /// Executes `query_json` reusing internal scratch buffers and returns [`SearchResponse`].
    ///
    /// # Errors
    /// Returns an error string if `query_json` is invalid or search execution fails.
    pub fn search(&mut self, query_json: &str) -> Result<SearchResponse, String> {
        let query = self
            .index
            .query_from_json(query_json)
            .map_err(|err| format!("silt invalid query JSON: {err}"))?;
        self.index
            .search_with_scratch(&query, &mut self.scratch)
            .map_err(|err| format!("silt search failed: {err}"))
    }

    /// Executes `query_json` and returns the full [`SearchResponse`] serialized as JSON.
    ///
    /// # Errors
    /// Returns an error string if the query is invalid, search fails, or JSON encoding fails.
    pub fn search_json(&mut self, query_json: &str) -> Result<String, String> {
        let response = self.search(query_json)?;
        serde_json::to_string(&response).map_err(|err| format!("JSON encode error: {err}"))
    }

    /// Executes `query_json` and returns a JSON array of [`HitRow`] objects suitable for
    /// SQLite `json_each(...)` hybrid joins.
    ///
    /// # Errors
    /// Returns an error string if the query is invalid, search fails, or JSON encoding fails.
    pub fn hits_json(&mut self, query_json: &str) -> Result<String, String> {
        let response = self.search(query_json)?;
        encode_hits_json(&response)
    }

    /// Like [`Self::search`], but only as far as the policy in `policy_json` allows it.
    ///
    /// # Errors
    /// Returns an error string in the same cases, and if the policy is not valid or refuses the query.
    pub fn search_with_policy(
        &mut self,
        query_json: &str,
        policy_json: &str,
    ) -> Result<SearchResponse, String> {
        self.index
            .search_json_with_policy(query_json, policy_json, &mut self.scratch)
            .map_err(|err| format!("silt search failed: {err}"))
    }

    /// Like [`Self::search_json`], but only as far as the policy in `policy_json` allows it.
    ///
    /// # Errors
    /// Returns an error string in the same cases, and if the policy is not valid or refuses the query.
    pub fn search_with_policy_json(
        &mut self,
        query_json: &str,
        policy_json: &str,
    ) -> Result<String, String> {
        encode_json(&self.search_with_policy(query_json, policy_json)?)
    }

    /// Like [`Self::hits_json`], but only as far as the policy in `policy_json` allows it.
    ///
    /// # Errors
    /// Returns an error string in the same cases, and if the policy is not valid or refuses the query.
    pub fn hits_with_policy_json(
        &mut self,
        query_json: &str,
        policy_json: &str,
    ) -> Result<String, String> {
        encode_hits_json(&self.search_with_policy(query_json, policy_json)?)
    }
}

/// Alias-keyed registry of in-memory `.silt` snapshots matching `silt-sqlite`'s multi-index API.
#[derive(Debug, Default)]
pub struct WasmRegistry {
    indices: HashMap<String, Index>,
    scratch: SearchScratch,
}

impl WasmRegistry {
    /// Creates an empty [`WasmRegistry`].
    #[must_use]
    pub fn new() -> Self {
        Self::default()
    }

    /// Validates `bytes` and registers the snapshot under `alias`.
    ///
    /// Returns a JSON status envelope matching `silt_open(alias, path)` in `silt-sqlite`.
    ///
    /// # Errors
    /// Returns an error string if `alias` is empty, `bytes` fails validation, or JSON encoding
    /// fails.
    pub fn open_bytes(&mut self, alias: &str, bytes: Vec<u8>) -> Result<String, String> {
        self.open_internal(alias, bytes, None, false)
    }

    /// Decrypts and registers an encrypted (`SILTENC\0`) or plaintext `.silt` buffer under `alias`
    /// using a 32-byte raw key (HKDF-SHA256 + `XChaCha20-Poly1305`).
    ///
    /// # Errors
    /// Returns an error string if `alias` is empty, key/decryption fails, or JSON encoding fails.
    pub fn open_bytes_with_key(
        &mut self,
        alias: &str,
        bytes: Vec<u8>,
        raw_key: &[u8],
    ) -> Result<String, String> {
        let key = SiltKey::from_raw_slice(raw_key)
            .map_err(|err| format!("silt_open invalid key for `{alias}`: {err}"))?;
        self.open_internal(alias, bytes, Some(&key), false)
    }

    /// Decrypts and registers an encrypted (`SILTENC\0`) or plaintext `.silt` buffer under `alias`
    /// using an Argon2id passphrase.
    ///
    /// # Errors
    /// Returns an error string if `alias` is empty, decryption fails, or JSON encoding fails.
    pub fn open_bytes_with_passphrase(
        &mut self,
        alias: &str,
        bytes: Vec<u8>,
        passphrase: &str,
    ) -> Result<String, String> {
        let key = SiltKey::from_passphrase(passphrase)
            .map_err(|err| format!("silt_open invalid passphrase for `{alias}`: {err}"))?;
        self.open_internal(alias, bytes, Some(&key), false)
    }

    /// Validates `bytes` BEFORE replacing `alias`, preserving any existing snapshot on error.
    ///
    /// Returns a JSON status envelope matching `silt_reload(alias, path)` in `silt-sqlite`.
    ///
    /// # Errors
    /// Returns an error string if `alias` is empty, `bytes` fails validation, or JSON encoding
    /// fails.
    pub fn reload_bytes(&mut self, alias: &str, bytes: Vec<u8>) -> Result<String, String> {
        self.open_internal(alias, bytes, None, true)
    }

    /// Decrypts and validates `bytes` using a 32-byte raw key BEFORE replacing `alias`.
    ///
    /// # Errors
    /// Returns an error string if `alias` is empty, key/decryption fails, or JSON encoding fails.
    pub fn reload_bytes_with_key(
        &mut self,
        alias: &str,
        bytes: Vec<u8>,
        raw_key: &[u8],
    ) -> Result<String, String> {
        let key = SiltKey::from_raw_slice(raw_key)
            .map_err(|err| format!("silt_reload invalid key for `{alias}`: {err}"))?;
        self.open_internal(alias, bytes, Some(&key), true)
    }

    /// Decrypts and validates `bytes` using an Argon2id passphrase BEFORE replacing `alias`.
    ///
    /// # Errors
    /// Returns an error string if `alias` is empty, decryption fails, or JSON encoding fails.
    pub fn reload_bytes_with_passphrase(
        &mut self,
        alias: &str,
        bytes: Vec<u8>,
        passphrase: &str,
    ) -> Result<String, String> {
        let key = SiltKey::from_passphrase(passphrase)
            .map_err(|err| format!("silt_reload invalid passphrase for `{alias}`: {err}"))?;
        self.open_internal(alias, bytes, Some(&key), true)
    }

    fn open_internal(
        &mut self,
        alias: &str,
        bytes: Vec<u8>,
        key: Option<&SiltKey>,
        is_reload: bool,
    ) -> Result<String, String> {
        validate_alias(alias)?;
        let op = if is_reload {
            "silt_reload"
        } else {
            "silt_open"
        };
        let index = if let Some(k) = key {
            Index::from_bytes_with_key(bytes, k)
        } else {
            Index::from_bytes(bytes)
        }
        .map_err(|err| format!("{op} failed for `{alias}`: {err}"))?;
        let doc_count = index.doc_count();
        let term_count = index.term_count();
        let encrypted = index.is_encrypted();
        let replaced = self.indices.insert(alias.to_owned(), index).is_some();

        let payload = if is_reload {
            json!({
                "status": "reloaded",
                "alias": alias,
                "replaced": replaced,
                "doc_count": doc_count,
                "term_count": term_count,
                "encrypted": encrypted,
                "extension_version": wasm_version(),
            })
        } else {
            json!({
                "status": "ok",
                "alias": alias,
                "doc_count": doc_count,
                "term_count": term_count,
                "encrypted": encrypted,
                "extension_version": wasm_version(),
            })
        };
        serde_json::to_string(&payload).map_err(|err| format!("JSON encode error: {err}"))
    }

    /// Returns metadata JSON matching `silt_info(alias)` in `silt-sqlite`.
    ///
    /// # Errors
    /// Returns an error string if `alias` is not open or JSON serialization fails.
    pub fn info_json(&self, alias: &str) -> Result<String, String> {
        let index = self.get_index(alias)?;
        let payload = json!({
            "alias": alias,
            "extension_version": wasm_version(),
            "info": index.info(),
        });
        serde_json::to_string(&payload).map_err(|err| format!("JSON encode error: {err}"))
    }

    /// Like [`Self::info_json`], but only with what callers under `policy_json` may know, and with the
    /// policy as `policy`, in which every limit has a value.
    ///
    /// # Errors
    /// Returns an error string if `alias` is not open, the policy is not valid, or JSON serialization
    /// fails.
    pub fn info_with_policy_json(&self, alias: &str, policy_json: &str) -> Result<String, String> {
        /// The keys of [`Self::info_json`] and the policy.
        #[derive(Serialize)]
        struct Described<'a> {
            alias: &'a str,
            extension_version: &'static str,
            info: IndexInfo,
            policy: SearchPolicy,
        }

        let PolicyInfo { info, policy } = self
            .get_index(alias)?
            .info_for_policy_json(policy_json)
            .map_err(|err| format!("silt_info failed for `{alias}`: {err}"))?;
        encode_json(&Described {
            alias,
            extension_version: wasm_version(),
            info,
            policy,
        })
    }

    /// Returns `{ field: { min, max } }` numeric Fast Field bounds for `alias` serialized as JSON.
    ///
    /// # Errors
    /// Returns an error string if `alias` is not open or reading Fast Field bounds fails.
    pub fn fast_field_bounds_json(&self, alias: &str) -> Result<String, String> {
        let index = self.get_index(alias)?;
        encode_fast_field_bounds_json(index)
    }

    /// Verifies full payload and section CRC32C checksums for `alias`.
    ///
    /// # Errors
    /// Returns an error string if `alias` is not open or checksum verification fails.
    pub fn verify_payload(&self, alias: &str) -> Result<(), String> {
        let index = self.get_index(alias)?;
        index
            .verify_payload()
            .map_err(|err| format!("silt checksum verification failed for `{alias}`: {err}"))
    }

    /// Unregisters `alias` and frees its backing bytes, returning `true` if it was open.
    pub fn close(&mut self, alias: &str) -> bool {
        self.indices.remove(alias).is_some()
    }

    /// Returns `true` if `alias` is currently open in this registry.
    #[must_use]
    pub fn has(&self, alias: &str) -> bool {
        self.indices.contains_key(alias)
    }

    /// Returns all currently open alias names sorted lexicographically.
    #[must_use]
    pub fn aliases(&self) -> Vec<String> {
        let mut names: Vec<String> = self.indices.keys().cloned().collect();
        names.sort();
        names
    }

    /// Executes `query_json` against `alias` and returns [`SearchResponse`].
    ///
    /// # Errors
    /// Returns an error string if `alias` is not open, `query_json` is invalid, or search fails.
    pub fn search(&mut self, alias: &str, query_json: &str) -> Result<SearchResponse, String> {
        let index = self
            .indices
            .get(alias)
            .ok_or_else(|| format!("silt index alias `{alias}` is not open"))?;
        let query = index
            .query_from_json(query_json)
            .map_err(|err| format!("silt invalid query JSON: {err}"))?;
        index
            .search_with_scratch(&query, &mut self.scratch)
            .map_err(|err| format!("silt search failed for `{alias}`: {err}"))
    }

    /// Executes `query_json` against `alias` and returns the full [`SearchResponse`] as JSON.
    ///
    /// # Errors
    /// Returns an error string if `alias` is not open, the query fails, or JSON encoding fails.
    pub fn search_json(&mut self, alias: &str, query_json: &str) -> Result<String, String> {
        let response = self.search(alias, query_json)?;
        serde_json::to_string(&response).map_err(|err| format!("JSON encode error: {err}"))
    }

    /// Executes `query_json` against `alias` and returns a JSON array of [`HitRow`] objects.
    ///
    /// # Errors
    /// Returns an error string if `alias` is not open, the query fails, or JSON encoding fails.
    pub fn hits_json(&mut self, alias: &str, query_json: &str) -> Result<String, String> {
        let response = self.search(alias, query_json)?;
        encode_hits_json(&response)
    }

    /// Like [`Self::search`], but only as far as the policy in `policy_json` allows it.
    ///
    /// # Errors
    /// Returns an error string in the same cases, and if the policy is not valid or refuses the query.
    pub fn search_with_policy(
        &mut self,
        alias: &str,
        query_json: &str,
        policy_json: &str,
    ) -> Result<SearchResponse, String> {
        let index = self
            .indices
            .get(alias)
            .ok_or_else(|| format!("silt index alias `{alias}` is not open"))?;
        index
            .search_json_with_policy(query_json, policy_json, &mut self.scratch)
            .map_err(|err| format!("silt search failed for `{alias}`: {err}"))
    }

    /// Like [`Self::search_json`], but only as far as the policy in `policy_json` allows it.
    ///
    /// # Errors
    /// Returns an error string in the same cases, and if the policy is not valid or refuses the query.
    pub fn search_with_policy_json(
        &mut self,
        alias: &str,
        query_json: &str,
        policy_json: &str,
    ) -> Result<String, String> {
        encode_json(&self.search_with_policy(alias, query_json, policy_json)?)
    }

    /// Like [`Self::hits_json`], but only as far as the policy in `policy_json` allows it.
    ///
    /// # Errors
    /// Returns an error string in the same cases, and if the policy is not valid or refuses the query.
    pub fn hits_with_policy_json(
        &mut self,
        alias: &str,
        query_json: &str,
        policy_json: &str,
    ) -> Result<String, String> {
        encode_hits_json(&self.search_with_policy(alias, query_json, policy_json)?)
    }

    fn get_index(&self, alias: &str) -> Result<&Index, String> {
        self.indices
            .get(alias)
            .ok_or_else(|| format!("silt index alias `{alias}` is not open"))
    }
}

fn encode_json(value: &impl Serialize) -> Result<String, String> {
    serde_json::to_string(value).map_err(|err| format!("JSON encode error: {err}"))
}

fn encode_fast_field_bounds_json(index: &Index) -> Result<String, String> {
    let bounds = index
        .fast_field_bounds()
        .map_err(|err| format!("silt fast_field_bounds failed: {err}"))?;
    let map: serde_json::Map<String, serde_json::Value> = bounds
        .into_iter()
        .map(|(field, (min, max))| (field, json!({ "min": min, "max": max })))
        .collect();
    serde_json::to_string(&serde_json::Value::Object(map))
        .map_err(|err| format!("JSON encode error: {err}"))
}

fn encode_hits_json(response: &SearchResponse) -> Result<String, String> {
    let mut rows = Vec::with_capacity(response.hits.len());
    for (idx, hit) in response.hits.iter().enumerate() {
        let rank = u64::try_from(idx.saturating_add(1)).unwrap_or(u64::MAX);
        rows.push(HitRow {
            rank,
            doc_id: hit.external_id,
            score: hit.score,
            pinned: hit.pinned,
        });
    }
    serde_json::to_string(&rows).map_err(|err| format!("JSON encode error: {err}"))
}

fn validate_alias(alias: &str) -> Result<(), String> {
    if alias.trim().is_empty() {
        return Err("silt index alias must not be empty".to_owned());
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use std::collections::BTreeMap;

    use super::*;
    use silt_builder::{
        BuildDocument, BuildSchema, FacetInput, FastFieldValue, SchemaConfig, build_to_bytes,
    };

    fn sample_silt_bytes() -> Result<Vec<u8>, String> {
        let toml_cfg = r#"
[source]
query = "SELECT id, title, category_id, price_yen FROM items"
id_column = "id"

[tokenizer]
preset = "ja_en_default"

[[fields.text]]
name = "title"
weight = 2.0

[[fields.facet]]
name = "category_id"
type = "u32"

[[fields.fast]]
name = "price_yen"
type = "i64"
"#;
        let config =
            SchemaConfig::from_toml_str(toml_cfg).map_err(|e| format!("schema parse: {e}"))?;
        let schema = BuildSchema::from_config(&config).map_err(|e| format!("schema build: {e}"))?;

        let docs = vec![
            BuildDocument {
                external_id: 101,
                text_fields: vec!["有田焼 マグカップ 陶器".to_owned()],
                facet_values: vec![FacetInput::Int(10)],
                fast_values: vec![FastFieldValue::I64(1800)],
                stored_fields: BTreeMap::new(),
                geo: None,
            },
            BuildDocument {
                external_id: 102,
                text_fields: vec!["ステンレス タンブラー 保温".to_owned()],
                facet_values: vec![FacetInput::Int(20)],
                fast_values: vec![FastFieldValue::I64(2500)],
                stored_fields: BTreeMap::new(),
                geo: None,
            },
        ];

        let (bytes, _stats) = build_to_bytes(&schema, &docs)
            .map_err(|err| format!("build_to_bytes failed: {err}"))?;
        Ok(bytes)
    }

    #[test]
    fn wasm_index_opens_verifies_and_searches() -> Result<(), String> {
        let bytes = sample_silt_bytes()?;
        let mut idx = WasmIndex::from_bytes(bytes)?;
        assert_eq!(idx.doc_count(), 2);
        assert!(idx.term_count() > 0);
        idx.verify_payload()?;

        let info_str = idx.info_json()?;
        let info: serde_json::Value =
            serde_json::from_str(&info_str).map_err(|e| format!("parse info: {e}"))?;
        assert_eq!(
            info.get("doc_count").and_then(serde_json::Value::as_u64),
            Some(2)
        );

        let search_str = idx.search_json(r#"{"q":"まぐかっぷ","facets":["category_id"]}"#)?;
        let search: serde_json::Value =
            serde_json::from_str(&search_str).map_err(|e| format!("parse search: {e}"))?;
        let hits = search
            .get("hits")
            .and_then(serde_json::Value::as_array)
            .ok_or_else(|| "missing hits array".to_owned())?;
        assert_eq!(hits.len(), 1);
        assert_eq!(
            hits.first()
                .and_then(|h| h.get("external_id"))
                .and_then(serde_json::Value::as_i64),
            Some(101)
        );

        let hits_str = idx.hits_json(r#"{"q":"まぐかっぷ"}"#)?;
        let hit_rows: serde_json::Value =
            serde_json::from_str(&hits_str).map_err(|e| format!("parse hits: {e}"))?;
        let arr = hit_rows
            .as_array()
            .ok_or_else(|| "hits_json must be an array".to_owned())?;
        assert_eq!(arr.len(), 1);
        let first = arr.first().ok_or_else(|| "missing first hit".to_owned())?;
        assert_eq!(
            first.get("rank").and_then(serde_json::Value::as_u64),
            Some(1)
        );
        assert_eq!(
            first.get("doc_id").and_then(serde_json::Value::as_i64),
            Some(101)
        );
        assert_eq!(
            first.get("pinned").and_then(serde_json::Value::as_bool),
            Some(false)
        );
        Ok(())
    }

    #[test]
    fn wasm_registry_supports_open_reload_info_hits_and_close() -> Result<(), String> {
        let bytes = sample_silt_bytes()?;
        let mut reg = WasmRegistry::new();

        let open_str = reg.open_bytes("catalog", bytes.clone())?;
        let open_val: serde_json::Value =
            serde_json::from_str(&open_str).map_err(|e| format!("parse open: {e}"))?;
        assert_eq!(
            open_val.get("status").and_then(serde_json::Value::as_str),
            Some("ok")
        );
        assert!(reg.has("catalog"));
        assert_eq!(reg.aliases(), vec!["catalog".to_owned()]);
        reg.verify_payload("catalog")?;

        // Invalid reload must preserve the active snapshot.
        assert!(reg.reload_bytes("catalog", vec![0, 1, 2, 3]).is_err());
        assert!(reg.has("catalog"));

        // Valid reload replaces cleanly.
        let reload_str = reg.reload_bytes("catalog", bytes)?;
        let reload_val: serde_json::Value =
            serde_json::from_str(&reload_str).map_err(|e| format!("parse reload: {e}"))?;
        assert_eq!(
            reload_val
                .get("replaced")
                .and_then(serde_json::Value::as_bool),
            Some(true)
        );

        let info_str = reg.info_json("catalog")?;
        let info_val: serde_json::Value =
            serde_json::from_str(&info_str).map_err(|e| format!("parse info: {e}"))?;
        assert_eq!(
            info_val.get("alias").and_then(serde_json::Value::as_str),
            Some("catalog")
        );

        let hits_str = reg.hits_json("catalog", r#"{"q":"たんぶらー"}"#)?;
        let rows: serde_json::Value =
            serde_json::from_str(&hits_str).map_err(|e| format!("parse hits: {e}"))?;
        assert_eq!(
            rows.as_array()
                .and_then(|a| a.first())
                .and_then(|r| r.get("doc_id"))
                .and_then(serde_json::Value::as_i64),
            Some(102)
        );

        assert!(reg.close("catalog"));
        assert!(!reg.close("catalog"));
        assert!(reg.search_json("catalog", r#"{"q":"まぐかっぷ"}"#).is_err());
        Ok(())
    }

    #[test]
    fn rejects_empty_alias_and_corrupt_bytes() {
        let mut reg = WasmRegistry::new();
        assert!(reg.open_bytes("", vec![0; 100]).is_err());
        assert!(reg.open_bytes("   ", vec![0; 100]).is_err());
        assert!(WasmIndex::from_bytes(vec![0; 16]).is_err());
    }
}
