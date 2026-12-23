#![forbid(unsafe_code)]
//! Strongly typed identifiers preventing raw integer mix-ups across modules.

use serde::{Deserialize, Serialize};

/// Internal zero-based document identifier (`0..doc_count`).
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash, Serialize, Deserialize)]
#[repr(transparent)]
pub struct DocId(pub u32);

impl DocId {
    /// Returns the underlying `u32` value.
    #[must_use]
    pub const fn as_u32(self) -> u32 {
        self.0
    }

    /// Converts the document ID into a `usize` index.
    #[must_use]
    pub const fn as_usize(self) -> usize {
        self.0 as usize
    }
}

/// Internal zero-based normalized term identifier (`0..term_count`).
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash, Serialize, Deserialize)]
#[repr(transparent)]
pub struct TermId(pub u32);

impl TermId {
    /// Returns the underlying `u32` value.
    #[must_use]
    pub const fn as_u32(self) -> u32 {
        self.0
    }
}

/// Schema-defined field identifier.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash, Serialize, Deserialize)]
#[repr(transparent)]
pub struct FieldId(pub u16);

impl FieldId {
    /// Returns the underlying `u16` value.
    #[must_use]
    pub const fn as_u16(self) -> u16 {
        self.0
    }
}

/// Byte offset within a `.silt` file.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash, Serialize, Deserialize)]
#[repr(transparent)]
pub struct ByteOffset(pub u64);

impl ByteOffset {
    /// Returns the underlying `u64` offset.
    #[must_use]
    pub const fn as_u64(self) -> u64 {
        self.0
    }

    /// Returns `true` if the offset satisfies 8-byte section alignment.
    #[must_use]
    pub const fn is_aligned_8(self) -> bool {
        self.0.trailing_zeros() >= 3
    }
}

/// Character range inside a single normalized vocabulary term.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub struct CharSpan {
    /// Zero-based index of the first character.
    pub start: usize,
    /// Number of characters.
    pub len: usize,
}

/// Converts `value` to the nearest `f64`, which is exact up to 2^53.
#[must_use]
#[inline]
pub const fn i64_to_f64(value: i64) -> f64 {
    #[expect(
        clippy::cast_precision_loss,
        reason = "scores, bounds, and statistics are computed as f64 and tolerate rounding above 2^53"
    )]
    let converted = value as f64;
    converted
}

/// Converts `value` to the nearest `f64`, which is exact up to 2^53.
#[must_use]
#[inline]
pub const fn u64_to_f64(value: u64) -> f64 {
    #[expect(
        clippy::cast_precision_loss,
        reason = "document counts and lengths stay far below 2^53"
    )]
    let converted = value as f64;
    converted
}

/// Copies `src` to `offset` in `dest` if it fits there.
pub(crate) fn write_slice(dest: &mut [u8], offset: usize, src: &[u8]) {
    if let Some(target) = dest.get_mut(offset..offset.saturating_add(src.len())) {
        target.copy_from_slice(src);
    }
}

/// Converts an index for a slice access, where an unrepresentable one is simply out of range.
pub(crate) fn to_index(value: u32) -> usize {
    usize::try_from(value).unwrap_or(usize::MAX)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn byte_offset_alignment_check() {
        assert!(ByteOffset(0).is_aligned_8());
        assert!(ByteOffset(64).is_aligned_8());
        assert!(!ByteOffset(65).is_aligned_8());
    }
}
