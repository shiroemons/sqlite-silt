//! Thin `rusqlite` adapter for loading and querying the Silt SQLite extension (`libsilt.so` / `libsilt.dylib`).
//!
//! For pure in-process Rust search without SQLite, depend on `silt-engine` directly and call
//! `silt_engine::Index::open`. Use `silt-rusqlite` when you want live SQLite hybrid `JOIN`s via
//! `silt_hits(alias, query_json)`.

use std::path::{Path, PathBuf};

use rusqlite::{Connection, LoadExtensionGuard, Params, params};
use serde::{Deserialize, Serialize};
use silt_engine::{IndexInfo, Query, SearchPolicy, SearchResponse};
use thiserror::Error;

/// C-ABI entry point exported by `libsilt.so` / `libsilt.dylib`.
pub const ENTRY_POINT: &str = "sqlite3_silt_init";

/// Convenience result alias for `silt-rusqlite`.
pub type Result<T> = std::result::Result<T, SiltAdapterError>;

/// Errors returned by [`SiltConn`] and [`resolve_library_path`].
#[derive(Debug, Error)]
pub enum SiltAdapterError {
    /// Failed to locate `libsilt.so` / `libsilt.dylib` / `silt.dll`.
    #[error(
        "could not locate Silt SQLite extension ({filename}): set SILT_LIB_PATH, pass an explicit path, or run `just build-ext`"
    )]
    LibraryNotFound {
        /// Platform-specific library filename searched for.
        filename: &'static str,
    },

    /// Underlying `rusqlite` SQL or extension-loading error.
    #[error("sqlite error: {0}")]
    Sqlite(#[from] rusqlite::Error),

    /// Failed to serialize a [`Query`] or deserialize a Silt JSON response.
    #[error("json codec error: {0}")]
    Json(#[from] serde_json::Error),

    /// Provided filesystem path was not valid UTF-8 for SQLite string binding.
    #[error("non-UTF-8 path: {0}")]
    NonUtf8Path(PathBuf),
}

/// Response returned by `silt_open` and `silt_reload`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct OpenResponse {
    /// Status string (`"ok"` for `silt_open`, `"reloaded"` for `silt_reload`).
    pub status: String,
    /// Registered index alias.
    pub alias: String,
    /// Number of indexed documents.
    pub doc_count: u32,
    /// Number of unique vocabulary terms.
    pub term_count: u32,
    /// `true` when opened from an encrypted `SILTENC\0` envelope.
    #[serde(default)]
    pub encrypted: bool,
    /// Loaded `silt-sqlite` extension version.
    pub extension_version: String,
}

/// Response returned by `silt_info`.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct InfoResponse {
    /// Registered index alias.
    pub alias: String,
    /// Loaded `silt-sqlite` extension version.
    pub extension_version: String,
    /// Header metadata and section inventory.
    pub info: IndexInfo,
}

/// Single row streamed from the `silt_hits(alias, query_json)` virtual table.
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct HitRow {
    /// 1-based result rank.
    pub rank: i64,
    /// External document primary key (for joining against live SQLite tables).
    pub doc_id: i64,
    /// Final search score.
    pub score: f64,
    /// Whether this row was pinned via merchandising.
    pub pinned: bool,
}

/// Returns the platform-specific Silt SQLite extension filename.
#[must_use]
pub const fn library_filename() -> &'static str {
    if cfg!(target_os = "macos") {
        "libsilt.dylib"
    } else if cfg!(target_os = "windows") {
        "silt.dll"
    } else {
        "libsilt.so"
    }
}

/// Resolves the Silt loadable extension path in priority order:
/// 1. `explicit_path` (if `Some`)
/// 2. `SILT_LIB_PATH` environment variable
/// 3. `/usr/local/lib` and `/opt/homebrew/lib`
/// 4. Local Cargo `target/{release-ext,release,debug}` directories (walking up from cwd & test exe)
///
/// # Errors
/// Returns [`SiltAdapterError::LibraryNotFound`] if no existing library file is found.
pub fn resolve_library_path(explicit_path: Option<&Path>) -> Result<PathBuf> {
    let filename = library_filename();
    let mut candidates = Vec::with_capacity(24);

    if let Some(p) = explicit_path {
        candidates.push(p.to_path_buf());
    }
    if let Some(env_val) = std::env::var_os("SILT_LIB_PATH")
        && !env_val.is_empty()
    {
        candidates.push(PathBuf::from(env_val));
    }

    candidates.push(Path::new("/usr/local/lib").join(filename));
    candidates.push(Path::new("/opt/homebrew/lib").join(filename));

    if let Ok(cwd) = std::env::current_dir() {
        push_cargo_target_candidates(&cwd, filename, &mut candidates);
    }
    if let Ok(exe) = std::env::current_exe()
        && let Some(parent) = exe.parent()
    {
        push_cargo_target_candidates(parent, filename, &mut candidates);
    }

    for candidate in candidates {
        if candidate.is_file() {
            return Ok(candidate);
        }
    }

    Err(SiltAdapterError::LibraryNotFound { filename })
}

fn push_cargo_target_candidates(start: &Path, filename: &str, out: &mut Vec<PathBuf>) {
    for ancestor in start.ancestors().take(6) {
        out.push(ancestor.join(filename));
        out.push(ancestor.join("target").join("release-ext").join(filename));
        out.push(ancestor.join("target").join("release").join(filename));
        out.push(ancestor.join("target").join("debug").join(filename));
    }
}

/// Extension trait adding [`SiltConnectionExt::load_silt`] to [`rusqlite::Connection`].
pub trait SiltConnectionExt {
    /// Loads the Silt SQLite extension into `self` and returns a typed [`SiltConn`] handle.
    ///
    /// # Errors
    /// Returns [`SiltAdapterError`] if the shared library cannot be found or SQLite rejects loading it.
    fn load_silt(&self, explicit_library_path: Option<&Path>) -> Result<SiltConn<'_>>;
}

impl SiltConnectionExt for Connection {
    fn load_silt(&self, explicit_library_path: Option<&Path>) -> Result<SiltConn<'_>> {
        SiltConn::load(self, explicit_library_path)
    }
}

/// Typed wrapper around a [`rusqlite::Connection`] that has loaded the Silt SQLite extension.
#[derive(Debug)]
pub struct SiltConn<'conn> {
    conn: &'conn Connection,
}

impl<'conn> SiltConn<'conn> {
    /// Loads `libsilt.so` / `libsilt.dylib` into `conn` (temporarily enabling extension loading)
    /// and returns a typed [`SiltConn`] wrapper.
    ///
    /// # Errors
    /// Returns [`SiltAdapterError`] if the library is missing or extension initialization fails.
    pub fn load(conn: &'conn Connection, explicit_library_path: Option<&Path>) -> Result<Self> {
        let lib_path = resolve_library_path(explicit_library_path)?;
        #[expect(
            unsafe_code,
            reason = "rusqlite requires unsafe to enable and invoke sqlite3_load_extension on a trusted local library"
        )]
        // SAFETY: `lib_path` points to a trusted local Silt extension binary resolved via explicit
        // configuration or standard install paths, and `LoadExtensionGuard` immediately disables
        // extension loading on scope exit before any untrusted queries execute.
        unsafe {
            let _guard = LoadExtensionGuard::new(conn)?;
            conn.load_extension(&lib_path, Some(ENTRY_POINT))?;
        }
        Ok(Self { conn })
    }

    /// Wraps a [`Connection`] that already has the Silt extension loaded.
    #[must_use]
    pub const fn from_loaded(conn: &'conn Connection) -> Self {
        Self { conn }
    }

    /// Returns a reference to the underlying [`rusqlite::Connection`] for custom `silt_hits` `JOIN` queries.
    #[must_use]
    pub const fn connection(&self) -> &'conn Connection {
        self.conn
    }

    /// Opens an immutable `.silt` snapshot under `alias` via O(1) `mmap`.
    ///
    /// # Errors
    /// Returns [`SiltAdapterError`] if `index_path` is non-UTF-8 or `silt_open` fails.
    pub fn open(&self, alias: &str, index_path: impl AsRef<Path>) -> Result<OpenResponse> {
        let path_str = path_to_utf8(index_path.as_ref())?;
        let raw: String =
            self.conn
                .query_row("SELECT silt_open(?1, ?2)", params![alias, path_str], |r| {
                    r.get(0)
                })?;
        Ok(serde_json::from_str(&raw)?)
    }

    /// Opens an encrypted (`SILTENC\0`) `.silt` snapshot using a 64-char hex 256-bit key (HKDF-SHA256).
    ///
    /// # Errors
    /// Returns [`SiltAdapterError`] if `index_path` is non-UTF-8 or decryption/open fails.
    pub fn open_encrypted(
        &self,
        alias: &str,
        index_path: impl AsRef<Path>,
        key_hex: &str,
    ) -> Result<OpenResponse> {
        let path_str = path_to_utf8(index_path.as_ref())?;
        let raw: String = self.conn.query_row(
            "SELECT silt_open_encrypted(?1, ?2, ?3)",
            params![alias, path_str, key_hex],
            |r| r.get(0),
        )?;
        Ok(serde_json::from_str(&raw)?)
    }

    /// Opens an encrypted (`SILTENC\0`) `.silt` snapshot using an Argon2id passphrase.
    ///
    /// # Errors
    /// Returns [`SiltAdapterError`] if `index_path` is non-UTF-8 or decryption/open fails.
    pub fn open_with_passphrase(
        &self,
        alias: &str,
        index_path: impl AsRef<Path>,
        passphrase: &str,
    ) -> Result<OpenResponse> {
        let path_str = path_to_utf8(index_path.as_ref())?;
        let raw: String = self.conn.query_row(
            "SELECT silt_open_passphrase(?1, ?2, ?3)",
            params![alias, path_str, passphrase],
            |r| r.get(0),
        )?;
        Ok(serde_json::from_str(&raw)?)
    }

    /// Validates a new `.silt` snapshot and atomically swaps it under `alias` with zero downtime.
    ///
    /// # Errors
    /// Returns [`SiltAdapterError`] if `index_path` is non-UTF-8 or `silt_reload` fails.
    pub fn reload(&self, alias: &str, index_path: impl AsRef<Path>) -> Result<OpenResponse> {
        let path_str = path_to_utf8(index_path.as_ref())?;
        let raw: String = self.conn.query_row(
            "SELECT silt_reload(?1, ?2)",
            params![alias, path_str],
            |r| r.get(0),
        )?;
        Ok(serde_json::from_str(&raw)?)
    }

    /// Atomically reloads an encrypted `.silt` snapshot using a 64-char hex 256-bit key.
    ///
    /// # Errors
    /// Returns [`SiltAdapterError`] if `index_path` is non-UTF-8 or decryption/reload fails.
    pub fn reload_encrypted(
        &self,
        alias: &str,
        index_path: impl AsRef<Path>,
        key_hex: &str,
    ) -> Result<OpenResponse> {
        let path_str = path_to_utf8(index_path.as_ref())?;
        let raw: String = self.conn.query_row(
            "SELECT silt_reload_encrypted(?1, ?2, ?3)",
            params![alias, path_str, key_hex],
            |r| r.get(0),
        )?;
        Ok(serde_json::from_str(&raw)?)
    }

    /// Atomically reloads an encrypted `.silt` snapshot using an Argon2id passphrase.
    ///
    /// # Errors
    /// Returns [`SiltAdapterError`] if `index_path` is non-UTF-8 or decryption/reload fails.
    pub fn reload_with_passphrase(
        &self,
        alias: &str,
        index_path: impl AsRef<Path>,
        passphrase: &str,
    ) -> Result<OpenResponse> {
        let path_str = path_to_utf8(index_path.as_ref())?;
        let raw: String = self.conn.query_row(
            "SELECT silt_reload_passphrase(?1, ?2, ?3)",
            params![alias, path_str, passphrase],
            |r| r.get(0),
        )?;
        Ok(serde_json::from_str(&raw)?)
    }

    /// Returns header metadata and section diagnostics for an open `alias`.
    ///
    /// # Errors
    /// Returns [`SiltAdapterError`] if `alias` is unknown or JSON decoding fails.
    pub fn info(&self, alias: &str) -> Result<InfoResponse> {
        let raw: String = self
            .conn
            .query_row("SELECT silt_info(?1)", params![alias], |r| r.get(0))?;
        Ok(serde_json::from_str(&raw)?)
    }

    /// Like [`Self::info`], but without the attributes that `policy` hides from its callers.
    ///
    /// # Errors
    /// Returns [`SiltAdapterError`] if `alias` is unknown, `policy` is not valid, or JSON decoding fails.
    pub fn info_with_policy(&self, alias: &str, policy: &SearchPolicy) -> Result<InfoResponse> {
        let raw: String = self.conn.query_row(
            "SELECT silt_info(?1, ?2)",
            params![alias, serde_json::to_string(policy)?],
            |r| r.get(0),
        )?;
        Ok(serde_json::from_str(&raw)?)
    }

    /// Returns an empty query that has the defaults of the index `alias` (`[search]` in its schema).
    ///
    /// [`Self::search`] and [`Self::hits`] send every field of a [`Query`], so [`Query::default`] would
    /// replace these defaults. This reads all of the index information. Call it once after the index
    /// was opened or reloaded, and clone the result for each search.
    ///
    /// # Errors
    /// Returns [`SiltAdapterError`] if `alias` is unknown or JSON decoding fails.
    pub fn default_query(&self, alias: &str) -> Result<Query> {
        Ok(self.info(alias)?.info.search_defaults.query())
    }

    /// Like [`Self::default_query`], but no default is larger than `policy` allows.
    ///
    /// Start from this for [`Self::search_with_policy`] and [`Self::hits_with_policy`]: `policy` can
    /// refuse the values of [`Query::default`], because it cannot tell them from those of a caller.
    ///
    /// # Errors
    /// Returns [`SiltAdapterError`] if `alias` is unknown, `policy` is not valid, or JSON decoding fails.
    pub fn default_query_with_policy(&self, alias: &str, policy: &SearchPolicy) -> Result<Query> {
        let info = self.info_with_policy(alias, policy)?.info;
        Ok(info.search_defaults.query())
    }

    /// Closes an open `alias`, returning `true` if an index was loaded.
    ///
    /// # Errors
    /// Returns [`SiltAdapterError::Sqlite`] if the SQL call fails.
    pub fn close(&self, alias: &str) -> Result<bool> {
        let closed: i64 = self
            .conn
            .query_row("SELECT silt_close(?1)", params![alias], |r| r.get(0))?;
        Ok(closed == 1)
    }

    /// Executes a typed [`Query`] via `silt_search(alias, query_json)`.
    ///
    /// # Errors
    /// Returns [`SiltAdapterError`] on JSON serialization/deserialization or SQLite search errors.
    pub fn search(&self, alias: &str, query: &Query) -> Result<SearchResponse> {
        let query_json = serde_json::to_string(query)?;
        let raw: String = self.conn.query_row(
            "SELECT silt_search(?1, ?2)",
            params![alias, query_json],
            |r| r.get(0),
        )?;
        Ok(serde_json::from_str(&raw)?)
    }

    /// Executes a typed [`Query`] as far as `policy` allows it.
    ///
    /// # Errors
    /// Returns [`SiltAdapterError`] in the same cases as [`Self::search`], and if `policy` is not valid
    /// or refuses `query`.
    pub fn search_with_policy(
        &self,
        alias: &str,
        query: &Query,
        policy: &SearchPolicy,
    ) -> Result<SearchResponse> {
        let raw: String = self.conn.query_row(
            "SELECT silt_search(?1, ?2, ?3)",
            params![
                alias,
                serde_json::to_string(query)?,
                serde_json::to_string(policy)?
            ],
            |r| r.get(0),
        )?;
        Ok(serde_json::from_str(&raw)?)
    }

    /// Streams ranked rows from the `silt_hits(alias, query_json)` virtual table.
    ///
    /// # Errors
    /// Returns [`SiltAdapterError`] on JSON serialization or SQLite cursor errors.
    pub fn hits(&self, alias: &str, query: &Query) -> Result<Vec<HitRow>> {
        self.read_hits(
            "SELECT rank, doc_id, score, pinned FROM silt_hits(?1, ?2) ORDER BY rank ASC",
            params![alias, serde_json::to_string(query)?],
        )
    }

    /// Like [`Self::hits`], but only as far as `policy` allows it.
    ///
    /// # Errors
    /// Returns [`SiltAdapterError`] in the same cases, and if `policy` is not valid or refuses `query`.
    pub fn hits_with_policy(
        &self,
        alias: &str,
        query: &Query,
        policy: &SearchPolicy,
    ) -> Result<Vec<HitRow>> {
        self.read_hits(
            "SELECT rank, doc_id, score, pinned FROM silt_hits(?1, ?2, ?3) ORDER BY rank ASC",
            params![
                alias,
                serde_json::to_string(query)?,
                serde_json::to_string(policy)?
            ],
        )
    }

    fn read_hits(&self, sql: &str, params: impl Params) -> Result<Vec<HitRow>> {
        let mut stmt = self.conn.prepare(sql)?;
        let rows = stmt.query_map(params, |row| {
            let pinned_int: i64 = row.get(3)?;
            Ok(HitRow {
                rank: row.get(0)?,
                doc_id: row.get(1)?,
                score: row.get(2)?,
                pinned: pinned_int != 0,
            })
        })?;
        Ok(rows.collect::<rusqlite::Result<_>>()?)
    }
}

fn path_to_utf8(path: &Path) -> Result<&str> {
    path.to_str()
        .ok_or_else(|| SiltAdapterError::NonUtf8Path(path.to_path_buf()))
}
