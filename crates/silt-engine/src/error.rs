#![forbid(unsafe_code)]
//! Structured error types for `silt-engine`.

use thiserror::Error;

/// Convenience result alias for `silt-engine`.
pub type Result<T> = std::result::Result<T, SiltError>;

/// Errors returned by `silt-engine` operations.
#[derive(Debug, Error)]
pub enum SiltError {
    /// Underlying filesystem I/O error.
    #[error("I/O error: {0}")]
    Io(#[from] std::io::Error),

    /// Corrupted, truncated, or malformed `.silt` file.
    #[error("invalid .silt format: {0}")]
    InvalidFormat(String),

    /// Unsupported `.silt` major format version.
    #[error("unsupported .silt major version: {found} (expected {expected})")]
    UnsupportedVersion {
        /// Version read from file header.
        found: u16,
        /// Version supported by this engine.
        expected: u16,
    },

    /// Header or payload CRC32C checksum mismatch.
    #[error("checksum mismatch: expected {expected:#010x}, got {actual:#010x}")]
    ChecksumMismatch {
        /// Expected checksum stored in file.
        expected: u32,
        /// Computed checksum.
        actual: u32,
    },

    /// Malformed or invalid query JSON / parameters.
    #[error("invalid query: {0}")]
    InvalidQuery(String),

    /// Attempted to open an encrypted `.silt` file without supplying a decryption key.
    #[error("encrypted .silt file requires a decryption key or passphrase")]
    EncryptionKeyRequired,

    /// AEAD decryption, key derivation, or key parsing failed.
    #[error("decryption failed: {0}")]
    DecryptionFailed(String),

    /// Others kept the memory of a [`MemoryBudget`](crate::MemoryBudget) for too long.
    #[error("busy: too much of the shared memory is in use")]
    Busy,
}
