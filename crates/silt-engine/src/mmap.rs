//! Isolated read-only memory mapping wrapper for immutable `.silt` files.
//!
//! This module is the ONLY place in `silt-engine` permitted to use `unsafe`.

use std::fs::File;
use std::path::Path;

use memmap2::{Mmap, MmapOptions};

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
        let len = usize::try_from(file.metadata()?.len()).map_err(|_| {
            SiltError::InvalidFormat("file length exceeds addressable memory".to_owned())
        })?;
        let min_len = HEADER_SIZE + FOOTER_SIZE;
        if len < min_len {
            return Err(SiltError::InvalidFormat(format!(
                "file too small: {len} bytes (minimum {min_len})"
            )));
        }

        #[expect(
            unsafe_code,
            reason = "memmap2::MmapOptions::map requires immutable snapshots swapped atomically by filename"
        )]
        // SAFETY: `.silt` files are built atomically to temporary paths and never mutated in place.
        // The read-only mapping starts at zero. Its length comes from the same open handle,
        // so we can reuse the checked length without a second file metadata lookup.
        let mmap = unsafe { MmapOptions::new().len(len).map(&file)? };

        Ok(Self { mmap })
    }

    /// Returns the mapped file contents as a read-only byte slice.
    #[must_use]
    pub fn as_bytes(&self) -> &[u8] {
        &self.mmap
    }
}
