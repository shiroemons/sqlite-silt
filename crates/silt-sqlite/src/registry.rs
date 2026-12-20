#![forbid(unsafe_code)]
//! Thread-safe global registry of `mmap`-backed `.silt` indexes supporting zero-downtime reload.
//!
//! All query operations clone an `Arc<Index>` under a brief read lock and execute completely
//! lock-free. [`IndexRegistry::reload`] opens and validates the new `.silt` snapshot before
//! acquiring a brief write lock to swap the `Arc<Index>` pointer.

use std::collections::HashMap;
use std::sync::{Arc, LazyLock, RwLock};

use serde_json::json;
use silt_engine::{Index, Query, SearchResponse};

use crate::extension_version;

static GLOBAL_REGISTRY: LazyLock<IndexRegistry> = LazyLock::new(IndexRegistry::new);

/// Returns the process-wide [`IndexRegistry`] used by SQLite extension callbacks.
#[must_use]
pub fn global_registry() -> &'static IndexRegistry {
    &GLOBAL_REGISTRY
}

/// Concurrent alias-to-index registry (`RwLock<HashMap<String, Arc<Index>>>`).
#[derive(Debug, Default)]
pub struct IndexRegistry {
    indices: RwLock<HashMap<String, Arc<Index>>>,
}

impl IndexRegistry {
    /// Creates an empty [`IndexRegistry`].
    #[must_use]
    pub fn new() -> Self {
        Self {
            indices: RwLock::new(HashMap::new()),
        }
    }

    /// Opens and validates a `.silt` snapshot at `path`, storing it under `alias`.
    ///
    /// # Errors
    /// Returns an error string if `alias` is empty, the file cannot be opened/validated,
    /// or JSON serialization fails.
    pub fn open(&self, alias: &str, path: &str) -> Result<String, String> {
        validate_alias(alias)?;
        let index = Arc::new(
            Index::open(path)
                .map_err(|err| format!("silt_open failed for `{alias}` ({path}): {err}"))?,
        );
        let doc_count = index.doc_count();
        let term_count = index.term_count();

        let mut guard = self
            .indices
            .write()
            .map_err(|_| "silt registry write lock poisoned".to_owned())?;
        guard.insert(alias.to_owned(), index);
        drop(guard);

        let payload = json!({
            "status": "ok",
            "alias": alias,
            "doc_count": doc_count,
            "term_count": term_count,
            "extension_version": extension_version(),
        });
        serde_json::to_string(&payload).map_err(|err| format!("JSON encode error: {err}"))
    }

    /// Opens and validates a new `.silt` snapshot BEFORE acquiring the write lock, then swaps
    /// the `Arc<Index>` atomically so in-flight searches finish safely on the old snapshot.
    ///
    /// # Errors
    /// Returns an error string if `alias` is empty or the new file fails validation (leaving any
    /// previously loaded snapshot untouched).
    pub fn reload(&self, alias: &str, path: &str) -> Result<String, String> {
        validate_alias(alias)?;
        // Validate completely outside the lock so readers are never blocked and failures
        // never disturb the active snapshot.
        let next_index = Arc::new(
            Index::open(path)
                .map_err(|err| format!("silt_reload failed for `{alias}` ({path}): {err}"))?,
        );
        let doc_count = next_index.doc_count();
        let term_count = next_index.term_count();

        let replaced = {
            let mut guard = self
                .indices
                .write()
                .map_err(|_| "silt registry write lock poisoned".to_owned())?;
            guard.insert(alias.to_owned(), next_index).is_some()
        };

        let payload = json!({
            "status": "reloaded",
            "alias": alias,
            "replaced": replaced,
            "doc_count": doc_count,
            "term_count": term_count,
            "extension_version": extension_version(),
        });
        serde_json::to_string(&payload).map_err(|err| format!("JSON encode error: {err}"))
    }

    /// Returns JSON metadata for a loaded `alias`.
    ///
    /// # Errors
    /// Returns an error string if `alias` is not loaded or serialization fails.
    pub fn info(&self, alias: &str) -> Result<String, String> {
        let index = self.get_index(alias)?;
        let info = index.info();
        let payload = json!({
            "alias": alias,
            "extension_version": extension_version(),
            "info": info,
        });
        serde_json::to_string(&payload).map_err(|err| format!("JSON encode error: {err}"))
    }

    /// Unregisters `alias` from the registry, returning `1` if it existed or `0` if absent.
    ///
    /// # Errors
    /// Returns an error string if the registry lock is poisoned.
    pub fn close(&self, alias: &str) -> Result<i64, String> {
        let mut guard = self
            .indices
            .write()
            .map_err(|_| "silt registry write lock poisoned".to_owned())?;
        Ok(i64::from(guard.remove(alias).is_some()))
    }

    /// Executes `query_json` against the snapshot registered under `alias` completely lock-free
    /// after cloning the `Arc<Index>`.
    ///
    /// # Errors
    /// Returns an error string if `alias` is absent, `query_json` is invalid, or search fails.
    pub fn search_response(&self, alias: &str, query_json: &str) -> Result<SearchResponse, String> {
        let index = self.get_index(alias)?;
        let query = Query::from_json_str(query_json)
            .map_err(|err| format!("silt invalid query JSON: {err}"))?;
        index
            .search(&query)
            .map_err(|err| format!("silt search failed for `{alias}`: {err}"))
    }

    /// Executes `query_json` against `alias` and serializes the full [`SearchResponse`] to JSON.
    ///
    /// # Errors
    /// Returns an error string if search or JSON serialization fails.
    pub fn search_json(&self, alias: &str, query_json: &str) -> Result<String, String> {
        let response = self.search_response(alias, query_json)?;
        serde_json::to_string(&response).map_err(|err| format!("JSON encode error: {err}"))
    }

    fn get_index(&self, alias: &str) -> Result<Arc<Index>, String> {
        let guard = self
            .indices
            .read()
            .map_err(|_| "silt registry read lock poisoned".to_owned())?;
        guard
            .get(alias)
            .cloned()
            .ok_or_else(|| format!("silt index alias `{alias}` is not open"))
    }
}

fn validate_alias(alias: &str) -> Result<(), String> {
    if alias.trim().is_empty() {
        return Err("silt index alias must not be empty".to_owned());
    }
    Ok(())
}
