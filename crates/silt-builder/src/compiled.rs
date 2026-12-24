#![forbid(unsafe_code)]
//! An index between compiling and writing it, when its warnings can still stop it.

use std::fmt;
use std::path::Path;

use silt_engine::{SiltKey, encrypt_silt_bytes};

use crate::checks::{BuildWarning, SourceCheck};
use crate::tabular::compile_path;
use crate::writer::{StagedFile, compile_documents, write_file_atomically};
use crate::{
    BuildDocument, BuildSchema, BuildStats, ImportOptions, Result, SchemaConfig,
    write_key_file_restricted,
};

/// An index that is compiled, but not written yet.
///
/// ```no_run
/// use silt_builder::{CompiledIndex, ImportOptions, SchemaConfig};
///
/// # fn main() -> silt_builder::Result<()> {
/// let config = SchemaConfig::from_toml_file("schema.toml")?;
/// let index = CompiledIndex::from_path(&config, "items.jsonl", &ImportOptions::default())?;
/// if index.warnings().is_empty() {
///     index.write("items.silt")?;
/// }
/// # Ok(())
/// # }
/// ```
pub struct CompiledIndex {
    pub(crate) bytes: Vec<u8>,
    stats: BuildStats,
    warnings: Vec<BuildWarning>,
}

impl CompiledIndex {
    /// Reads and compiles the source at `source_path`. Its format is told by the extension, as in
    /// [`build_from_path`](crate::build_from_path).
    ///
    /// # Errors
    /// Returns [`BuildError`](crate::BuildError) on format or option errors, if the source does not fit
    /// the schema, or if compiling fails.
    pub fn from_path(
        config: &SchemaConfig,
        source_path: impl AsRef<Path>,
        options: &ImportOptions,
    ) -> Result<Self> {
        compile_path(config, source_path.as_ref(), options)
    }

    /// Compiles the `documents` of a source. They fill `check` while they are read.
    pub(crate) fn from_documents<'a>(
        schema: &'a BuildSchema,
        mut check: SourceCheck<'a>,
        mut next_document: impl FnMut(&mut SourceCheck<'a>) -> Option<Result<BuildDocument>>,
    ) -> Result<Self> {
        let documents = std::iter::from_fn(|| next_document(&mut check));
        let (bytes, stats) = compile_documents(schema, documents)?;
        let warnings = check.finish(stats.doc_count)?;
        Ok(Self {
            bytes,
            stats,
            warnings,
        })
    }

    /// Returns the size of the index before encryption, and what it contains.
    #[must_use]
    pub const fn stats(&self) -> BuildStats {
        self.stats
    }

    /// Returns what is probably a mistake in the schema or the source.
    #[must_use]
    pub fn warnings(&self) -> &[BuildWarning] {
        &self.warnings
    }

    /// Writes the index to `out_path` in one step.
    ///
    /// # Errors
    /// Returns [`BuildError::Io`](crate::BuildError::Io) if that fails.
    pub fn write(self, out_path: impl AsRef<Path>) -> Result<BuildStats> {
        write_file_atomically(out_path.as_ref(), &self.bytes)?;
        Ok(self.stats)
    }

    /// Encrypts the index in memory, so that plaintext never touches disk, and writes it to `out_path`.
    ///
    /// `key_out` receives the raw key of the new file. It is written once the encrypted index is on disk
    /// and just before that replaces the file at `out_path`, so a failure leaves neither an index without
    /// its key nor a new key next to an old index.
    ///
    /// # Errors
    /// Returns [`BuildError`](crate::BuildError) if encryption fails or a file cannot be written.
    pub fn write_encrypted(
        self,
        key: &SiltKey,
        key_out: Option<&Path>,
        out_path: impl AsRef<Path>,
    ) -> Result<BuildStats> {
        let Self {
            bytes: plain,
            mut stats,
            ..
        } = self;
        let encrypted = encrypt_silt_bytes(&plain, key)?;
        drop(plain);
        stats.file_bytes = u64::try_from(encrypted.len()).unwrap_or(u64::MAX);

        let staged = StagedFile::write(out_path.as_ref(), &encrypted)?;
        if let Some(key_out) = key_out {
            write_key_file_restricted(key_out, key)?;
        }
        staged.commit()?;
        Ok(stats)
    }
}

impl fmt::Debug for CompiledIndex {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("CompiledIndex")
            .field("stats", &self.stats)
            .field("warnings", &self.warnings)
            .finish_non_exhaustive()
    }
}
