#![forbid(unsafe_code)]
//! Portable Roaring Bitmap facet store (`SectionKind::RoaringFacets`).
//!
//! Wire layout (Little-Endian, architecture-independent):
//! - Empty section (`0` bytes) represents an index with zero facet entries.
//! - Otherwise:
//!   - 8-byte header: `field_count: u32`, `entry_count: u32`.
//!   - `entry_count` 24-byte directory records sorted by `(field_id, value_key)`:
//!     `field_id: u16`, `reserved: u16`, `len: u32`, `value_key: i64`, `offset: u64`.
//!   - Serialized portable [`RoaringBitmap`] payloads at each `(offset, len)`.

use std::collections::BTreeMap;
use std::sync::OnceLock;

use roaring::RoaringBitmap;

use crate::error::{Result, SiltError};
use crate::format::{read_i64_le, read_u16_le, read_u32_le, read_u64_le};
use crate::types::FieldId;

/// Fixed byte length of the `RoaringFacets` section header.
pub const FACET_HEADER_SIZE: usize = 8;

/// Fixed byte length of a single facet directory entry.
pub const FACET_ENTRY_SIZE: usize = 24;

/// Single validated facet value entry with lazy, lock-free cached bitmap deserialization.
#[derive(Debug)]
pub struct FacetEntry {
    /// Categorical value key (e.g., `category_id = 10`).
    pub value_key: i64,
    rel_start: usize,
    rel_end: usize,
    cached: OnceLock<RoaringBitmap>,
}

impl FacetEntry {
    /// Returns the deserialized [`RoaringBitmap`] for this facet value, caching it lazily.
    ///
    /// # Errors
    /// Returns [`SiltError::InvalidFormat`] if the serialized Roaring bytes are corrupted.
    pub fn bitmap(&self, section_bytes: &[u8]) -> Result<&RoaringBitmap> {
        if let Some(bm) = self.cached.get() {
            return Ok(bm);
        }
        let slice = section_bytes
            .get(self.rel_start..self.rel_end)
            .ok_or_else(|| {
                SiltError::InvalidFormat("facet bitmap range out of bounds".to_owned())
            })?;
        let deserialized = RoaringBitmap::deserialize_from(slice).map_err(|err| {
            SiltError::InvalidFormat(format!("invalid serialized RoaringBitmap: {err}"))
        })?;
        let _ = self.cached.set(deserialized);
        self.cached
            .get()
            .ok_or_else(|| SiltError::InvalidFormat("facet bitmap cache unavailable".to_owned()))
    }
}

/// Validated directory of portable Roaring Bitmaps grouped by [`FieldId`].
#[derive(Debug, Default)]
pub struct FacetStore {
    by_field: BTreeMap<FieldId, Vec<FacetEntry>>,
}

impl FacetStore {
    /// Validates the `RoaringFacets` section header and directory in `O(entry_count)` without
    /// eagerly deserializing bitmaps (preserving sub-10ms cold open).
    ///
    /// # Errors
    /// Returns [`SiltError::InvalidFormat`] on truncation, out-of-bounds offsets, duplicate keys,
    /// or non-zero reserved bits.
    pub fn parse(section_bytes: &[u8]) -> Result<Self> {
        if section_bytes.is_empty() {
            return Ok(Self::default());
        }
        if section_bytes.len() < FACET_HEADER_SIZE {
            return Err(SiltError::InvalidFormat(
                "truncated RoaringFacets header".to_owned(),
            ));
        }

        let _field_count = read_u32_le(section_bytes, 0)?;
        let entry_count = usize::try_from(read_u32_le(section_bytes, 4)?)
            .map_err(|_| SiltError::InvalidFormat("facet entry_count exceeds usize".to_owned()))?;

        let dir_bytes = entry_count
            .checked_mul(FACET_ENTRY_SIZE)
            .ok_or_else(|| SiltError::InvalidFormat("facet directory size overflow".to_owned()))?;
        let dir_end = FACET_HEADER_SIZE
            .checked_add(dir_bytes)
            .ok_or_else(|| SiltError::InvalidFormat("facet directory end overflow".to_owned()))?;
        if dir_end > section_bytes.len() {
            return Err(SiltError::InvalidFormat(
                "truncated RoaringFacets directory".to_owned(),
            ));
        }

        let mut by_field: BTreeMap<FieldId, Vec<FacetEntry>> = BTreeMap::new();
        for idx in 0..entry_count {
            let base = FACET_HEADER_SIZE.saturating_add(idx.saturating_mul(FACET_ENTRY_SIZE));
            let field_id = FieldId(read_u16_le(section_bytes, base)?);
            let reserved = read_u16_le(section_bytes, base.saturating_add(2))?;
            if reserved != 0 {
                return Err(SiltError::InvalidFormat(format!(
                    "non-zero facet directory reserved field: {reserved:#x}"
                )));
            }
            let len = usize::try_from(read_u32_le(section_bytes, base.saturating_add(4))?)
                .map_err(|_| {
                    SiltError::InvalidFormat("facet bitmap len exceeds usize".to_owned())
                })?;
            let value_key = read_i64_le(section_bytes, base.saturating_add(8))?;
            let start = usize::try_from(read_u64_le(section_bytes, base.saturating_add(16))?)
                .map_err(|_| {
                    SiltError::InvalidFormat("facet bitmap offset exceeds usize".to_owned())
                })?;
            let end = start
                .checked_add(len)
                .ok_or_else(|| SiltError::InvalidFormat("facet bitmap end overflow".to_owned()))?;
            if start < dir_end || end > section_bytes.len() {
                return Err(SiltError::InvalidFormat(format!(
                    "facet bitmap range {start}..{end} out of bounds ({dir_end}..{})",
                    section_bytes.len()
                )));
            }

            let list = by_field.entry(field_id).or_default();
            if let Some(prev) = list.last()
                && value_key <= prev.value_key
            {
                return Err(SiltError::InvalidFormat(
                    "facet directory keys are not strictly ascending per field".to_owned(),
                ));
            }
            list.push(FacetEntry {
                value_key,
                rel_start: start,
                rel_end: end,
                cached: OnceLock::new(),
            });
        }

        Ok(Self { by_field })
    }

    /// Returns all sorted [`FacetEntry`] items for `field_id`.
    #[must_use]
    pub fn entries_for_field(&self, field_id: FieldId) -> &[FacetEntry] {
        self.by_field.get(&field_id).map_or(&[], Vec::as_slice)
    }

    /// Looks up the cached [`RoaringBitmap`] for `(field_id, value_key)`.
    ///
    /// # Errors
    /// Returns [`SiltError::InvalidFormat`] if deserialization fails.
    pub fn get_bitmap(
        &self,
        section_bytes: &[u8],
        field_id: FieldId,
        value_key: i64,
    ) -> Result<Option<&RoaringBitmap>> {
        let entries = self.entries_for_field(field_id);
        let Ok(idx) = entries.binary_search_by_key(&value_key, |entry| entry.value_key) else {
            return Ok(None);
        };
        let Some(entry) = entries.get(idx) else {
            return Ok(None);
        };
        entry.bitmap(section_bytes).map(Some)
    }
}

/// Encodes facet bitmaps into the portable `SectionKind::RoaringFacets` binary format.
///
/// # Errors
/// Returns [`SiltError::InvalidFormat`] if bitmap counts/lengths overflow format bounds.
pub fn encode_facet_store(
    facets: &BTreeMap<FieldId, BTreeMap<i64, RoaringBitmap>>,
) -> Result<Vec<u8>> {
    let total_entries: usize = facets.values().map(BTreeMap::len).sum();
    if total_entries == 0 {
        return Ok(Vec::new());
    }

    let field_count = u32::try_from(facets.len())
        .map_err(|_| SiltError::InvalidFormat("facet field_count exceeds u32".to_owned()))?;
    let entry_count = u32::try_from(total_entries)
        .map_err(|_| SiltError::InvalidFormat("facet entry_count exceeds u32".to_owned()))?;

    let dir_size = total_entries
        .checked_mul(FACET_ENTRY_SIZE)
        .and_then(|n| n.checked_add(FACET_HEADER_SIZE))
        .ok_or_else(|| SiltError::InvalidFormat("facet directory size overflow".to_owned()))?;

    let mut dir_buf = Vec::with_capacity(dir_size);
    dir_buf.extend_from_slice(&field_count.to_le_bytes());
    dir_buf.extend_from_slice(&entry_count.to_le_bytes());

    let mut payload_buf = Vec::new();
    let mut single_bm = Vec::new();

    for (&field_id, value_map) in facets {
        for (&value_key, bitmap) in value_map {
            single_bm.clear();
            bitmap.serialize_into(&mut single_bm).map_err(|err| {
                SiltError::InvalidFormat(format!("failed to serialize RoaringBitmap: {err}"))
            })?;

            let rel_offset =
                u64::try_from(dir_size.saturating_add(payload_buf.len())).map_err(|_| {
                    SiltError::InvalidFormat("facet payload offset exceeds u64".to_owned())
                })?;
            let bm_len = u32::try_from(single_bm.len()).map_err(|_| {
                SiltError::InvalidFormat("single RoaringBitmap exceeds u32".to_owned())
            })?;

            dir_buf.extend_from_slice(&field_id.as_u16().to_le_bytes());
            dir_buf.extend_from_slice(&0_u16.to_le_bytes());
            dir_buf.extend_from_slice(&bm_len.to_le_bytes());
            dir_buf.extend_from_slice(&value_key.to_le_bytes());
            dir_buf.extend_from_slice(&rel_offset.to_le_bytes());

            payload_buf.extend_from_slice(&single_bm);
        }
    }

    dir_buf.extend_from_slice(&payload_buf);
    Ok(dir_buf)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn facet_store_roundtrip_and_and_cardinality() {
        let mut map: BTreeMap<FieldId, BTreeMap<i64, RoaringBitmap>> = BTreeMap::new();
        let mut cat = BTreeMap::new();
        cat.insert(10, RoaringBitmap::from_iter([0, 2, 4, 6, 8]));
        cat.insert(20, RoaringBitmap::from_iter([1, 3, 5, 7]));
        map.insert(FieldId(0), cat);

        let encoded = encode_facet_store(&map).unwrap();
        let store = FacetStore::parse(&encoded).unwrap();

        let bm10 = store.get_bitmap(&encoded, FieldId(0), 10).unwrap().unwrap();
        let bm20 = store.get_bitmap(&encoded, FieldId(0), 20).unwrap().unwrap();
        assert_eq!(bm10.len(), 5);
        assert_eq!(bm20.len(), 4);
        assert!(
            store
                .get_bitmap(&encoded, FieldId(0), 99)
                .unwrap()
                .is_none()
        );

        let matched = RoaringBitmap::from_iter([2, 3, 4, 7]);
        assert_eq!(matched.intersection_len(bm10), 2);
        assert_eq!(matched.intersection_len(bm20), 2);
    }

    #[test]
    fn rejects_corrupt_facet_directory() {
        assert!(FacetStore::parse(&[1, 2, 3]).is_err());
        let mut bad = vec![0_u8; FACET_HEADER_SIZE + FACET_ENTRY_SIZE];
        bad[4..8].copy_from_slice(&1_u32.to_le_bytes());
        // offset = 0 (< dir_end) -> invalid
        assert!(FacetStore::parse(&bad).is_err());
    }
}
