//! Isolated read-only memory mapping wrapper for immutable `.silt` files.
//!
//! This module is the ONLY place in `silt-engine` permitted to use `unsafe`.

use std::fs::File;
use std::path::Path;

use memmap2::Mmap;

use crate::error::{Result, SiltError};
use crate::{FOOTER_SIZE, HEADER_SIZE};

/// Read-only memory-mapped backing store for an immutable `.silt` snapshot.
#[derive(Debug)]
pub struct MappedFile {
    mmap: Mmap,
}

impl MappedFile {
    /// Opens an existing immutable `.silt` file and maps it read-only.
    ///
    /// # Errors
    /// Returns [`SiltError::Io`] if the file cannot be opened or mapped, or
    /// [`SiltError::InvalidFormat`] if the file is smaller than Header + Footer.
    pub fn open(path: impl AsRef<Path>) -> Result<Self> {
        let file = File::open(path)?;
        let metadata = file.metadata()?;
        let min_len = (HEADER_SIZE + FOOTER_SIZE) as u64;
        if metadata.len() < min_len {
            return Err(SiltError::InvalidFormat(format!(
                "file too small: {} bytes (minimum {min_len})",
                metadata.len()
            )));
        }

        #[expect(
            unsafe_code,
            reason = "memmap2::Mmap::map is unsafe because external file mutation can cause UB; .silt snapshots are immutable and swapped atomically by filename"
        )]
        // SAFETY: `.silt` files are built atomically to temporary paths and never mutated in place.
        // We validate minimum length before mapping and treat the resulting byte slice as read-only.
        let mmap = unsafe { Mmap::map(&file)? };

        Ok(Self { mmap })
    }

    /// Returns the mapped file contents as a read-only byte slice.
    #[must_use]
    pub fn as_bytes(&self) -> &[u8] {
        &self.mmap
    }
}
