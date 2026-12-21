#![forbid(unsafe_code)]
//! Thread-safe global registry of `mmap`-backed `.silt` indexes supporting zero-downtime reload.
//!
//! All query operations clone an `Arc<Index>` under a brief read lock and execute completely
//! lock-free. [`IndexRegistry::reload`] opens and validates the new `.silt` snapshot before
//! acquiring a brief write lock to swap the `Arc<Index>` pointer.

use std::collections::HashMap;
use std::path::{Path, PathBuf};
use std::sync::{Arc, LazyLock, RwLock};

use serde_json::json;
use silt_engine::{Index, Query, SearchResponse};

use crate::extension_version;

/// Environment variable that confines `silt_open` / `silt_reload` paths inside a single root directory.
pub const ALLOWED_DIR_ENV: &str = "SILT_ALLOWED_DIR";

static GLOBAL_REGISTRY: LazyLock<IndexRegistry> = LazyLock::new(IndexRegistry::from_env);

/// Filesystem path restriction policy enforced by [`IndexRegistry`].
#[derive(Debug, Clone, Default)]
enum PathPolicy {
    /// Any readable filesystem path may be opened (default for backward compatibility).
    #[default]
    Unrestricted,
    /// Only files whose canonicalized path resides under this directory may be opened.
    AllowedDir(PathBuf),
    /// Fail-closed state when `SILT_ALLOWED_DIR` points to an invalid or inaccessible directory.
    InvalidConfig(String),
}

/// Returns the process-wide [`IndexRegistry`] used by SQLite extension callbacks.
///
/// If the `SILT_ALLOWED_DIR` environment variable is set, all `silt_open` and `silt_reload`
/// paths are strictly confined to that canonicalized directory (failing closed if invalid).
#[must_use]
pub fn global_registry() -> &'static IndexRegistry {
    &GLOBAL_REGISTRY
}

/// Concurrent alias-to-index registry (`RwLock<HashMap<String, Arc<Index>>>`).
#[derive(Debug, Default)]
pub struct IndexRegistry {
    indices: RwLock<HashMap<String, Arc<Index>>>,
    path_policy: PathPolicy,
}

impl IndexRegistry {
    /// Creates an empty [`IndexRegistry`] with unrestricted path opening.
    #[must_use]
    pub fn new() -> Self {
        Self {
            indices: RwLock::new(HashMap::new()),
            path_policy: PathPolicy::Unrestricted,
        }
    }

    /// Creates an empty [`IndexRegistry`] configured from the `SILT_ALLOWED_DIR` environment variable.
    #[must_use]
    pub fn from_env() -> Self {
        match std::env::var_os(ALLOWED_DIR_ENV) {
            Some(raw) if !raw.is_empty() => match Self::with_allowed_dir(PathBuf::from(raw)) {
                Ok(reg) => reg,
                Err(msg) => Self {
                    indices: RwLock::new(HashMap::new()),
                    path_policy: PathPolicy::InvalidConfig(msg),
                },
            },
            _ => Self::new(),
        }
    }

    /// Creates an empty [`IndexRegistry`] that rejects any `.silt` path outside `dir`.
    ///
    /// # Errors
    /// Returns an error string if `dir` does not exist, cannot be canonicalized, or is not a directory.
    pub fn with_allowed_dir(dir: impl AsRef<Path>) -> Result<Self, String> {
        let canonical = std::fs::canonicalize(dir.as_ref())
            .map_err(|err| format!("invalid allowed directory: {err}"))?;
        if !canonical.is_dir() {
            return Err("allowed directory path is not a directory".to_owned());
        }
        Ok(Self {
            indices: RwLock::new(HashMap::new()),
            path_policy: PathPolicy::AllowedDir(canonical),
        })
    }

    /// Opens and validates a `.silt` snapshot at `path`, storing it under `alias`.
    ///
    /// # Errors
    /// Returns an error string if `alias` is empty, `path` violates the allowed directory policy,
    /// the file cannot be opened/validated, or JSON serialization fails.
    pub fn open(&self, alias: &str, path: &str) -> Result<String, String> {
        validate_alias(alias)?;
        let resolved = self.resolve_allowed_path(path)?;
        let index = Arc::new(
            Index::open(&resolved)
                .map_err(|err| format!("silt_open failed for `{alias}`: {err}"))?,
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
    /// Returns an error string if `alias` is empty, `path` violates the allowed directory policy,
    /// or the new file fails validation (leaving any previously loaded snapshot untouched).
    pub fn reload(&self, alias: &str, path: &str) -> Result<String, String> {
        validate_alias(alias)?;
        let resolved = self.resolve_allowed_path(path)?;
        // Validate completely outside the lock so readers are never blocked and failures
        // never disturb the active snapshot.
        let next_index = Arc::new(
            Index::open(&resolved)
                .map_err(|err| format!("silt_reload failed for `{alias}`: {err}"))?,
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

    fn resolve_allowed_path(&self, raw_path: &str) -> Result<PathBuf, String> {
        if raw_path.trim().is_empty() {
            return Err("silt index path must not be empty".to_owned());
        }
        match &self.path_policy {
            PathPolicy::Unrestricted => Ok(PathBuf::from(raw_path)),
            PathPolicy::InvalidConfig(msg) => Err(format!("silt path policy misconfigured: {msg}")),
            PathPolicy::AllowedDir(root) => {
                let candidate = std::fs::canonicalize(raw_path).map_err(|_| {
                    "silt index path could not be resolved inside allowed directory".to_owned()
                })?;
                if !candidate.starts_with(root) {
                    return Err("silt index path is outside allowed directory".to_owned());
                }
                Ok(candidate)
            }
        }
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

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn allowed_dir_blocks_outside_paths_and_traversal() {
        let base = std::env::temp_dir().join(format!(
            "silt_sqlite_allowed_dir_test_{}",
            std::process::id()
        ));
        let inner = base.join("allowed");
        let outside = base.join("outside.silt");
        let _ = std::fs::create_dir_all(&inner);
        let _ = std::fs::write(&outside, b"not-a-valid-silt");

        let reg = IndexRegistry::with_allowed_dir(&inner);
        assert!(reg.is_ok());
        if let Ok(reg) = reg {
            let traversal = inner.join("../outside.silt");
            let err = reg.open("cat", &traversal.display().to_string());
            assert!(err.is_err());
            let err_msg = err.err().unwrap_or_default();
            assert!(err_msg.contains("outside allowed directory"));
        }

        let _ = std::fs::remove_dir_all(&base);
    }
}
