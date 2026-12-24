#![forbid(unsafe_code)]
//! Pure-Rust, `unsafe`-free core backing the C-ABI and Android JNI bindings.
//!
//! All handles (`FfiIndex` and `FfiRegistry`) are thread-safe (`Send + Sync`) and reuse a
//! thread-local [`SearchScratch`] buffer for low-allocation hot queries on mobile and desktop.

use std::cell::RefCell;
use std::collections::HashMap;
use std::sync::{Arc, RwLock};

use serde_json::json;
use silt_engine::{Index, SearchPolicy, SearchResponse, SearchScratch, SiltKey};

thread_local! {
    static THREAD_SCRATCH: RefCell<SearchScratch> = RefCell::new(SearchScratch::new());
}

/// Numeric status codes shared across the C ABI (`silt.h`) and error mapping.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
#[repr(i32)]
pub enum StatusCode {
    /// Operation succeeded.
    Ok = 0,
    /// Required pointer argument was null.
    NullPtr = 1,
    /// String input was not valid UTF-8.
    InvalidUtf8 = 2,
    /// Opening or validating a `.silt` file or buffer failed.
    Open = 3,
    /// Query JSON, policy JSON, or policy enforcement failed.
    Query = 4,
    /// Full payload or section CRC32C checksum verification failed.
    Verify = 5,
    /// Requested index alias was not found in the registry.
    NotFound = 6,
    /// Internal serialization or lock error.
    Internal = 7,
    /// Unexpected Rust panic trapped at the FFI boundary.
    Panic = 8,
}

impl StatusCode {
    /// Returns the raw C-ABI `i32` code.
    #[must_use]
    pub const fn as_i32(self) -> i32 {
        self as i32
    }
}

/// Structured error returned by [`FfiIndex`] and [`FfiRegistry`] operations.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct FfiError {
    /// Machine-readable C-ABI status code.
    pub code: StatusCode,
    /// Human-readable UTF-8 diagnostic message.
    pub message: String,
}

impl FfiError {
    /// Constructs a new [`FfiError`].
    #[must_use]
    pub fn new(code: StatusCode, message: impl Into<String>) -> Self {
        Self {
            code,
            message: message.into(),
        }
    }
}

/// Convenience result alias for `silt-ffi` core operations.
pub type FfiResult<T> = Result<T, FfiError>;

/// Package version reported across FFI bindings (`silt_version()`).
#[must_use]
pub const fn ffi_version() -> &'static str {
    env!("CARGO_PKG_VERSION")
}

/// Thread-safe handle wrapping an immutable `.silt` [`Index`].
#[derive(Debug, Clone)]
pub struct FfiIndex {
    index: Arc<Index>,
}

impl FfiIndex {
    /// Opens an immutable `.silt` file via read-only `mmap` (O(1) cold open).
    ///
    /// When `verify` is `true`, validates full payload and section CRC32C checksums immediately.
    ///
    /// # Errors
    /// Returns [`FfiError`] with [`StatusCode::Open`] or [`StatusCode::Verify`].
    #[cfg(feature = "mmap")]
    pub fn open_path(path: &str, verify: bool) -> FfiResult<Self> {
        if path.trim().is_empty() {
            return Err(FfiError::new(
                StatusCode::Open,
                "index file path must not be empty",
            ));
        }
        let index = Index::open(path).map_err(|err| {
            FfiError::new(StatusCode::Open, format!("failed to open index: {err}"))
        })?;
        if verify {
            index.verify_payload().map_err(|err| {
                FfiError::new(
                    StatusCode::Verify,
                    format!("checksum verification failed: {err}"),
                )
            })?;
        }
        Ok(Self {
            index: Arc::new(index),
        })
    }

    /// Parses and validates an immutable `.silt` snapshot from owned bytes.
    ///
    /// Ideal for bundled mobile assets or indexes decrypted in memory (e.g. via iOS Keychain
    /// or Android Keystore) without writing plaintext `.silt` files to disk.
    ///
    /// # Errors
    /// Returns [`FfiError`] with [`StatusCode::Open`] or [`StatusCode::Verify`].
    pub fn from_bytes(bytes: Vec<u8>, verify: bool) -> FfiResult<Self> {
        let index = Index::from_bytes(bytes).map_err(|err| {
            FfiError::new(
                StatusCode::Open,
                format!("failed to open index bytes: {err}"),
            )
        })?;
        if verify {
            index.verify_payload().map_err(|err| {
                FfiError::new(
                    StatusCode::Verify,
                    format!("checksum verification failed: {err}"),
                )
            })?;
        }
        Ok(Self {
            index: Arc::new(index),
        })
    }

    /// Opens an encrypted (`SILTENC\0`) or plaintext `.silt` file using `key` (32-byte raw key
    /// via HKDF-SHA256, or passphrase via Argon2id).
    ///
    /// Encrypted files are decrypted into a `zeroize::Zeroizing` in-memory buffer so plaintext
    /// never touches disk and is wiped from RAM when closed.
    ///
    /// # Errors
    /// Returns [`FfiError`] with [`StatusCode::Open`] or [`StatusCode::Verify`].
    #[cfg(feature = "mmap")]
    pub fn open_path_with_key(path: &str, key: &SiltKey, verify: bool) -> FfiResult<Self> {
        if path.trim().is_empty() {
            return Err(FfiError::new(
                StatusCode::Open,
                "index file path must not be empty",
            ));
        }
        let index = Index::open_with_key(path, key).map_err(|err| {
            FfiError::new(
                StatusCode::Open,
                format!("failed to open encrypted index: {err}"),
            )
        })?;
        if verify {
            index.verify_payload().map_err(|err| {
                FfiError::new(
                    StatusCode::Verify,
                    format!("checksum verification failed: {err}"),
                )
            })?;
        }
        Ok(Self {
            index: Arc::new(index),
        })
    }

    /// Parses and decrypts an encrypted (`SILTENC\0`) or plaintext `.silt` buffer using `key`.
    ///
    /// # Errors
    /// Returns [`FfiError`] with [`StatusCode::Open`] or [`StatusCode::Verify`].
    pub fn from_bytes_with_key(bytes: Vec<u8>, key: &SiltKey, verify: bool) -> FfiResult<Self> {
        let index = Index::from_bytes_with_key(bytes, key).map_err(|err| {
            FfiError::new(
                StatusCode::Open,
                format!("failed to open encrypted index bytes: {err}"),
            )
        })?;
        if verify {
            index.verify_payload().map_err(|err| {
                FfiError::new(
                    StatusCode::Verify,
                    format!("checksum verification failed: {err}"),
                )
            })?;
        }
        Ok(Self {
            index: Arc::new(index),
        })
    }

    /// Returns `true` if this index was decrypted from an encrypted `SILTENC\0` envelope.
    #[must_use]
    pub fn is_encrypted(&self) -> bool {
        self.index.is_encrypted()
    }

    /// Number of indexed documents.
    #[must_use]
    pub fn doc_count(&self) -> u32 {
        self.index.doc_count()
    }

    /// Number of unique normalized vocabulary terms.
    #[must_use]
    pub fn term_count(&self) -> u32 {
        self.index.term_count()
    }

    /// Verifies the full payload and every TOC section CRC32C checksum.
    ///
    /// # Errors
    /// Returns [`FfiError`] with [`StatusCode::Verify`] on corruption.
    pub fn verify_payload(&self) -> FfiResult<()> {
        self.index.verify_payload().map_err(|err| {
            FfiError::new(
                StatusCode::Verify,
                format!("checksum verification failed: {err}"),
            )
        })
    }

    /// Returns diagnostic index metadata serialized as JSON.
    ///
    /// # Errors
    /// Returns [`FfiError`] with [`StatusCode::Internal`] if JSON encoding fails.
    pub fn info_json(&self) -> FfiResult<String> {
        serde_json::to_string(&self.index.info())
            .map_err(|err| FfiError::new(StatusCode::Internal, format!("JSON encode error: {err}")))
    }

    /// Returns `{ field: { min, max } }` numeric Fast Field bounds serialized as JSON.
    ///
    /// # Errors
    /// Returns [`FfiError`] if reading Fast Field bounds or JSON serialization fails.
    pub fn fast_field_bounds_json(&self) -> FfiResult<String> {
        encode_fast_field_bounds(&self.index)
    }

    /// Executes `query_json` reusing thread-local [`SearchScratch`] buffers.
    ///
    /// # Errors
    /// Returns [`FfiError`] with [`StatusCode::Query`] or [`StatusCode::Internal`].
    pub fn search_json(&self, query_json: &str) -> FfiResult<String> {
        let query = (self.index.query_from_json(query_json)).map_err(|err| {
            FfiError::new(StatusCode::Query, format!("invalid query JSON: {err}"))
        })?;
        let response =
            run_with_thread_scratch(|scratch| self.index.search_with_scratch(&query, scratch))
                .map_err(|err| FfiError::new(StatusCode::Query, format!("search failed: {err}")))?;
        encode_search_response(&response)
    }

    /// Executes `query_json` after enforcing `policy_json` (or [`SearchPolicy::default`] if `None`).
    ///
    /// # Errors
    /// Returns [`FfiError`] with [`StatusCode::Query`] if the query or policy is invalid or
    /// rejected by the policy.
    pub fn search_with_policy_json(
        &self,
        query_json: &str,
        policy_json: Option<&str>,
    ) -> FfiResult<String> {
        let policy = match policy_json {
            Some(raw) if !raw.trim().is_empty() => {
                SearchPolicy::from_json_str(raw).map_err(|err| {
                    FfiError::new(StatusCode::Query, format!("invalid policy JSON: {err}"))
                })?
            }
            _ => SearchPolicy::default(),
        };
        let query =
            (self.index.query_from_json_with_policy(query_json, &policy)).map_err(|err| {
                FfiError::new(StatusCode::Query, format!("invalid query JSON: {err}"))
            })?;
        let response = run_with_thread_scratch(|scratch| {
            self.index
                .search_with_policy_and_scratch(&query, &policy, scratch)
        })
        .map_err(|err| FfiError::new(StatusCode::Query, format!("search failed: {err}")))?;
        encode_search_response(&response)
    }
}

/// Thread-safe multi-index registry supporting atomic zero-downtime reloads.
#[derive(Debug, Default)]
pub struct FfiRegistry {
    indices: RwLock<HashMap<String, Arc<Index>>>,
}

impl FfiRegistry {
    /// Creates an empty [`FfiRegistry`].
    #[must_use]
    pub fn new() -> Self {
        Self::default()
    }

    /// Opens a `.silt` file via `mmap` and registers it under `alias`.
    ///
    /// # Errors
    /// Returns [`FfiError`] if `alias` is empty, opening/verification fails, or locking fails.
    #[cfg(feature = "mmap")]
    pub fn open_path(&self, alias: &str, path: &str, verify: bool) -> FfiResult<String> {
        let idx = FfiIndex::open_path(path, verify)?;
        self.insert_index(alias, idx.index, false)
    }

    /// Opens an in-memory `.silt` buffer and registers it under `alias`.
    ///
    /// # Errors
    /// Returns [`FfiError`] if `alias` is empty, parsing/verification fails, or locking fails.
    pub fn open_bytes(&self, alias: &str, bytes: Vec<u8>, verify: bool) -> FfiResult<String> {
        let idx = FfiIndex::from_bytes(bytes, verify)?;
        self.insert_index(alias, idx.index, false)
    }

    /// Validates a new `.silt` file BEFORE swapping `alias` so in-flight queries keep reading
    /// the previous snapshot safely until completion.
    ///
    /// # Errors
    /// Returns [`FfiError`] if validation fails (preserving any active snapshot under `alias`).
    #[cfg(feature = "mmap")]
    pub fn reload_path(&self, alias: &str, path: &str, verify: bool) -> FfiResult<String> {
        let idx = FfiIndex::open_path(path, verify)?;
        self.insert_index(alias, idx.index, true)
    }

    /// Validates a new in-memory `.silt` snapshot BEFORE atomically swapping `alias`.
    ///
    /// # Errors
    /// Returns [`FfiError`] if validation fails (preserving any active snapshot under `alias`).
    pub fn reload_bytes(&self, alias: &str, bytes: Vec<u8>, verify: bool) -> FfiResult<String> {
        let idx = FfiIndex::from_bytes(bytes, verify)?;
        self.insert_index(alias, idx.index, true)
    }

    /// Opens an encrypted or plaintext `.silt` file using `key` and registers it under `alias`.
    ///
    /// # Errors
    /// Returns [`FfiError`] if `alias` is empty, decryption/validation fails, or locking fails.
    #[cfg(feature = "mmap")]
    pub fn open_path_with_key(
        &self,
        alias: &str,
        path: &str,
        key: &SiltKey,
        verify: bool,
    ) -> FfiResult<String> {
        let idx = FfiIndex::open_path_with_key(path, key, verify)?;
        self.insert_index(alias, idx.index, false)
    }

    /// Opens an encrypted or plaintext in-memory `.silt` buffer using `key` under `alias`.
    ///
    /// # Errors
    /// Returns [`FfiError`] if `alias` is empty, decryption/validation fails, or locking fails.
    pub fn open_bytes_with_key(
        &self,
        alias: &str,
        bytes: Vec<u8>,
        key: &SiltKey,
        verify: bool,
    ) -> FfiResult<String> {
        let idx = FfiIndex::from_bytes_with_key(bytes, key, verify)?;
        self.insert_index(alias, idx.index, false)
    }

    /// Validates and decrypts a new `.silt` file using `key` BEFORE atomically swapping `alias`.
    ///
    /// # Errors
    /// Returns [`FfiError`] if decryption or validation fails (preserving the active snapshot).
    #[cfg(feature = "mmap")]
    pub fn reload_path_with_key(
        &self,
        alias: &str,
        path: &str,
        key: &SiltKey,
        verify: bool,
    ) -> FfiResult<String> {
        let idx = FfiIndex::open_path_with_key(path, key, verify)?;
        self.insert_index(alias, idx.index, true)
    }

    /// Validates and decrypts new in-memory `.silt` bytes using `key` BEFORE swapping `alias`.
    ///
    /// # Errors
    /// Returns [`FfiError`] if decryption or validation fails (preserving the active snapshot).
    pub fn reload_bytes_with_key(
        &self,
        alias: &str,
        bytes: Vec<u8>,
        key: &SiltKey,
        verify: bool,
    ) -> FfiResult<String> {
        let idx = FfiIndex::from_bytes_with_key(bytes, key, verify)?;
        self.insert_index(alias, idx.index, true)
    }

    /// Executes `query_json` against `alias` lock-free after cloning `Arc<Index>`.
    ///
    /// # Errors
    /// Returns [`FfiError`] with [`StatusCode::NotFound`] or [`StatusCode::Query`].
    pub fn search_json(&self, alias: &str, query_json: &str) -> FfiResult<String> {
        let idx = FfiIndex {
            index: self.get_index(alias)?,
        };
        idx.search_json(query_json)
    }

    /// Executes `query_json` against `alias` enforcing `policy_json`.
    ///
    /// # Errors
    /// Returns [`FfiError`] with [`StatusCode::NotFound`] or [`StatusCode::Query`].
    pub fn search_with_policy_json(
        &self,
        alias: &str,
        query_json: &str,
        policy_json: Option<&str>,
    ) -> FfiResult<String> {
        let idx = FfiIndex {
            index: self.get_index(alias)?,
        };
        idx.search_with_policy_json(query_json, policy_json)
    }

    /// Returns metadata JSON for `alias`.
    ///
    /// # Errors
    /// Returns [`FfiError`] with [`StatusCode::NotFound`] or [`StatusCode::Internal`].
    pub fn info_json(&self, alias: &str) -> FfiResult<String> {
        let index = self.get_index(alias)?;
        let payload = json!({
            "alias": alias,
            "ffi_version": ffi_version(),
            "info": index.info(),
        });
        serde_json::to_string(&payload)
            .map_err(|err| FfiError::new(StatusCode::Internal, format!("JSON encode error: {err}")))
    }

    /// Unregisters `alias` from the registry, returning `true` if it existed.
    ///
    /// # Errors
    /// Returns [`FfiError`] with [`StatusCode::Internal`] if the lock is poisoned.
    pub fn close(&self, alias: &str) -> FfiResult<bool> {
        let removed = self
            .indices
            .write()
            .map_err(|_| FfiError::new(StatusCode::Internal, "registry write lock poisoned"))?
            .remove(alias);
        Ok(removed.is_some())
    }

    fn insert_index(&self, alias: &str, index: Arc<Index>, is_reload: bool) -> FfiResult<String> {
        if alias.trim().is_empty() {
            return Err(FfiError::new(
                StatusCode::Open,
                "index alias must not be empty",
            ));
        }
        let doc_count = index.doc_count();
        let term_count = index.term_count();
        // Unmapping or wiping the previous index takes a while, so it has to wait until readers can
        // continue.
        let previous = {
            let mut guard = self
                .indices
                .write()
                .map_err(|_| FfiError::new(StatusCode::Internal, "registry write lock poisoned"))?;
            guard.insert(alias.to_owned(), index)
        };
        let payload = if is_reload {
            json!({
                "status": "reloaded",
                "alias": alias,
                "replaced": previous.is_some(),
                "doc_count": doc_count,
                "term_count": term_count,
                "ffi_version": ffi_version(),
            })
        } else {
            json!({
                "status": "ok",
                "alias": alias,
                "doc_count": doc_count,
                "term_count": term_count,
                "ffi_version": ffi_version(),
            })
        };
        serde_json::to_string(&payload)
            .map_err(|err| FfiError::new(StatusCode::Internal, format!("JSON encode error: {err}")))
    }

    fn get_index(&self, alias: &str) -> FfiResult<Arc<Index>> {
        let guard = self
            .indices
            .read()
            .map_err(|_| FfiError::new(StatusCode::Internal, "registry read lock poisoned"))?;
        guard.get(alias).cloned().ok_or_else(|| {
            FfiError::new(
                StatusCode::NotFound,
                format!("index alias `{alias}` is not open"),
            )
        })
    }
}

fn run_with_thread_scratch<T, E, F>(f: F) -> Result<T, E>
where
    F: FnOnce(&mut SearchScratch) -> Result<T, E>,
{
    THREAD_SCRATCH.with(|cell| {
        if let Ok(mut borrowed) = cell.try_borrow_mut() {
            f(&mut borrowed)
        } else {
            let mut local = SearchScratch::new();
            f(&mut local)
        }
    })
}

fn encode_search_response(response: &SearchResponse) -> FfiResult<String> {
    serde_json::to_string(response)
        .map_err(|err| FfiError::new(StatusCode::Internal, format!("JSON encode error: {err}")))
}

fn encode_fast_field_bounds(index: &Index) -> FfiResult<String> {
    let bounds = index.fast_field_bounds().map_err(|err| {
        FfiError::new(
            StatusCode::Internal,
            format!("failed to read fast field bounds: {err}"),
        )
    })?;
    let map: serde_json::Map<String, serde_json::Value> = bounds
        .into_iter()
        .map(|(field, (min, max))| (field, json!({ "min": min, "max": max })))
        .collect();
    serde_json::to_string(&serde_json::Value::Object(map))
        .map_err(|err| FfiError::new(StatusCode::Internal, format!("JSON encode error: {err}")))
}

#[cfg(test)]
pub(crate) mod tests {
    use std::collections::BTreeMap;

    use super::*;
    use silt_builder::{
        BuildDocument, BuildSchema, FacetInput, FastFieldValue, SchemaConfig, build_to_bytes,
    };

    #[expect(
        clippy::redundant_pub_crate,
        reason = "pub(crate) satisfies rustc unreachable_pub for shared test fixture helper"
    )]
    pub(crate) fn sample_silt_bytes() -> FfiResult<Vec<u8>> {
        let toml_cfg = r#"
[source]
query = "SELECT id, title, category_id, price_yen FROM items"
id_column = "id"

[tokenizer]
preset = "ja_en_default"

[[fields.text]]
name = "title"
weight = 2.0
store = true

[[fields.facet]]
name = "category_id"
type = "u32"

[[fields.fast]]
name = "price_yen"
type = "i64"
"#;
        let config = SchemaConfig::from_toml_str(toml_cfg)
            .map_err(|e| FfiError::new(StatusCode::Internal, e.to_string()))?;
        let schema = BuildSchema::from_config(&config)
            .map_err(|e| FfiError::new(StatusCode::Internal, e.to_string()))?;

        let docs = vec![
            BuildDocument {
                external_id: 101,
                text_fields: vec!["有田焼 マグカップ 陶器".to_owned()],
                facet_values: vec![FacetInput::Int(10)],
                fast_values: vec![FastFieldValue::I64(1800)],
                stored_fields: BTreeMap::from([(
                    "title".to_owned(),
                    serde_json::Value::String("有田焼 マグカップ 陶器".to_owned()),
                )]),
                geo: None,
            },
            BuildDocument {
                external_id: 102,
                text_fields: vec!["Apple MacBook Pro 14".to_owned()],
                facet_values: vec![FacetInput::Int(20)],
                fast_values: vec![FastFieldValue::I64(248_000)],
                stored_fields: BTreeMap::from([(
                    "title".to_owned(),
                    serde_json::Value::String("Apple MacBook Pro 14".to_owned()),
                )]),
                geo: None,
            },
        ];

        let (bytes, _stats) = build_to_bytes(&schema, &docs)
            .map_err(|e| FfiError::new(StatusCode::Internal, e.to_string()))?;
        Ok(bytes)
    }

    #[test]
    fn ffi_index_from_bytes_and_policy_work() -> FfiResult<()> {
        let bytes = sample_silt_bytes()?;
        let idx = FfiIndex::from_bytes(bytes, true)?;
        assert_eq!(idx.doc_count(), 2);
        assert!(idx.term_count() > 0);
        idx.verify_payload()?;

        let out = idx.search_json(
            r#"{"q":"まぐかっぷ","attributes_to_retrieve":["title"],"highlight":true}"#,
        )?;
        assert!(out.contains("101"));
        assert!(out.contains("<em>マグカップ</em>"));

        // Policy blocks bulk dump and explain when disabled.
        let blocked = idx.search_with_policy_json(
            r#"{"q":"まぐかっぷ","limit":500}"#,
            Some(r#"{"max_limit":20}"#),
        );
        assert!(blocked.is_err());

        // Only parsing `filters` tells that these parentheses are nested too deeply.
        let refusal = |length: usize| {
            let query = json!({ "filters": "(".repeat(length) }).to_string();
            idx.search_with_policy_json(&query, Some(r#"{"max_query_bytes":256}"#))
                .unwrap_or_else(|err| err.message)
        };
        assert!(refusal(1_024).contains("nesting depth"));
        assert!(refusal(1_025).contains("length 1025"));
        Ok(())
    }

    #[test]
    fn policies_mean_the_same_as_in_the_other_languages() -> FfiResult<()> {
        let cases = include_str!("../../../sdks/testdata/policy.json");
        let cases: serde_json::Value = serde_json::from_str(cases)
            .map_err(|err| FfiError::new(StatusCode::Internal, err.to_string()))?;
        let idx = FfiIndex::from_bytes(sample_silt_bytes()?, true)?;
        let policy = cases["policy"].to_string();
        let message = |query: &str, policy: &str| {
            let found = idx.search_with_policy_json(query, Some(policy));
            found.unwrap_or_else(|err| err.message)
        };
        assert!(message(r#"{"q":"mug"}"#, &policy).starts_with("{\"hits\""));
        for case in cases["refused_queries"].as_array().into_iter().flatten() {
            let error = message(&case["query"].to_string(), &policy);
            let reason = case["reason"].as_str().unwrap_or("no reason");
            assert!(error.contains(reason), "{case}: {error}");
        }
        for text in cases["refused_policy_texts"]
            .as_array()
            .into_iter()
            .flatten()
        {
            let text = text.as_str().unwrap_or_default();
            let answer = message(r#"{"q":"mug"}"#, text);
            // These functions have always taken an empty text for the default policy, as NULL.
            let expected = if text.is_empty() {
                "{\"hits\""
            } else {
                "expected a JSON object"
            };
            assert!(answer.contains(expected), "{text}: {answer}");
        }
        Ok(())
    }

    #[test]
    fn ffi_registry_supports_atomic_reload_and_concurrent_reads() -> FfiResult<()> {
        let bytes = sample_silt_bytes()?;
        let reg = Arc::new(FfiRegistry::new());
        let open_res = reg.open_bytes("catalog", bytes.clone(), true)?;
        assert!(open_res.contains("\"status\":\"ok\""));

        // Failed reload preserves active index.
        assert!(reg.reload_bytes("catalog", vec![1, 2, 3], true).is_err());

        let handles: Vec<_> = (0..4)
            .map(|_| {
                let r = Arc::clone(&reg);
                std::thread::spawn(move || r.search_json("catalog", r#"{"q":"mabcook"}"#))
            })
            .collect();
        for h in handles {
            let res = h
                .join()
                .map_err(|_| FfiError::new(StatusCode::Internal, "thread panicked"))??;
            assert!(res.contains("102"));
        }

        let reload_res = reg.reload_bytes("catalog", bytes, true)?;
        assert!(reload_res.contains("\"replaced\":true"));
        assert!(reg.close("catalog")?);
        assert!(!reg.close("catalog")?);
        Ok(())
    }

    #[test]
    fn ffi_index_opens_encrypted_raw_key_and_passphrase_snapshots() -> FfiResult<()> {
        let plain = sample_silt_bytes()?;

        // Mode A: 32-byte raw key (HKDF-SHA256)
        let raw_key = SiltKey::generate_random()
            .map_err(|e| FfiError::new(StatusCode::Internal, e.to_string()))?;
        let enc_raw = silt_engine::encrypt_silt_bytes(&plain, &raw_key)
            .map_err(|e| FfiError::new(StatusCode::Internal, e.to_string()))?;
        assert!(FfiIndex::from_bytes(enc_raw.clone(), true).is_err());
        let idx_raw = FfiIndex::from_bytes_with_key(enc_raw, &raw_key, true)?;
        assert!(idx_raw.is_encrypted());
        assert!(
            idx_raw
                .search_json(r#"{"q":"まぐかっぷ"}"#)?
                .contains("101")
        );

        // Mode B: Argon2id passphrase
        let pass = SiltKey::from_passphrase("mobile-offline-secret-2026")
            .map_err(|e| FfiError::new(StatusCode::Internal, e.to_string()))?;
        let enc_pass = silt_engine::encrypt_silt_bytes(&plain, &pass)
            .map_err(|e| FfiError::new(StatusCode::Internal, e.to_string()))?;
        let idx_pass = FfiIndex::from_bytes_with_key(enc_pass, &pass, true)?;
        assert!(idx_pass.is_encrypted());
        assert!(idx_pass.search_json(r#"{"q":"mabcook"}"#)?.contains("102"));
        Ok(())
    }
}
