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
use std::ops::Range;
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, OnceLock};

use roaring::RoaringBitmap;

use crate::error::{Result, SiltError};
use crate::filter::{subtract_docs, visit_docs};
use crate::format::{read_i64_le, read_u16_le, read_u32_le, read_u64_le};
use crate::query::MAX_RATING_FACET_STARS;
use crate::types::{DocId, FieldId, to_index};

/// Fixed byte length of the `RoaringFacets` section header.
pub const FACET_HEADER_SIZE: usize = 8;

/// Fixed byte length of a single facet directory entry.
pub const FACET_ENTRY_SIZE: usize = 24;

// A million rarely queried labels should not reserve a million bitmap slots on open.
// Keep neighboring slots together so scanning a facet still needs few allocations.
const CACHE_PAGE_SIZE: usize = 128;
type BitmapPage = OnceLock<Box<[OnceLock<RoaringBitmap>; CACHE_PAGE_SIZE]>>;

/// A validated facet value with a bitmap cached on first use.
#[derive(Debug)]
pub struct FacetEntry {
    /// Categorical value key (e.g., `category_id = 10`).
    pub value_key: i64,
    directory_index: usize,
    page: Arc<BitmapPage>,
}

impl FacetEntry {
    const fn view(&self) -> FacetValue<'_> {
        FacetValue {
            value_key: self.value_key,
            directory_index: self.directory_index,
            page: &self.page,
        }
    }

    /// Returns the deserialized [`RoaringBitmap`] for this facet value, caching it lazily.
    ///
    /// # Errors
    /// Returns [`SiltError::InvalidFormat`] if the serialized Roaring bytes are corrupted.
    pub fn bitmap(&self, section_bytes: &[u8]) -> Result<&RoaringBitmap> {
        self.view().bitmap(section_bytes)
    }
}

/// A scan borrows the cache page without cloning an `Arc` for each key.
pub(crate) struct FacetValue<'a> {
    pub(crate) value_key: i64,
    directory_index: usize,
    page: &'a Arc<BitmapPage>,
}

impl<'a> FacetValue<'a> {
    /// The portable no-run encoding of one document has one array container,
    /// cardinality minus one of zero and an offset of 16. Leave all other
    /// encodings, including malformed ones, to the checked bitmap decoder.
    pub(crate) fn singleton_doc(&self, section: &[u8]) -> Option<DocId> {
        let bytes = section.get(bitmap_range(section, self.directory_index).ok()?)?;
        let ([cookie, containers, high, offset], [lo0, lo1]) = bytes.as_chunks::<4>() else {
            return None;
        };
        let [hi0, hi1, 0, 0] = high else { return None };
        if u32::from_le_bytes(*cookie) != 12_346
            || u32::from_le_bytes(*containers) != 1
            || u32::from_le_bytes(*offset) != 16
        {
            return None;
        }
        Some(DocId(u32::from_le_bytes([*lo0, *lo1, *hi0, *hi1])))
    }

    /// Passes every document of this value to `visit` until that returns `None`. Unlike [`Self::bitmap`],
    /// this keeps nothing in memory, which adds up to a lot if a field has many values.
    fn visit_docs_once(
        &self,
        section: &[u8],
        mut visit: impl FnMut(DocId) -> Option<()>,
    ) -> Option<()> {
        if let Some(doc_id) = self.singleton_doc(section) {
            return visit(doc_id);
        }
        let slot = self.directory_index % CACHE_PAGE_SIZE;
        let cached = self.page.get().and_then(|page| page.get(slot)?.get());
        if let Some(bitmap) = cached {
            return bitmap.iter().map(DocId).try_for_each(visit);
        }
        let bitmap = read_bitmap(section, self.directory_index).ok()?;
        bitmap.into_iter().map(DocId).try_for_each(visit)
    }

    pub(crate) fn bitmap(&self, section_bytes: &[u8]) -> Result<&'a RoaringBitmap> {
        let page = self
            .page
            .get_or_init(|| Box::new(std::array::from_fn(|_| OnceLock::new())));
        let cached = page
            .get(self.directory_index % CACHE_PAGE_SIZE)
            .ok_or_else(|| SiltError::InvalidFormat("missing facet cache slot".to_owned()))?;
        if let Some(bm) = cached.get() {
            return Ok(bm);
        }
        let deserialized = read_bitmap(section_bytes, self.directory_index)?;
        Ok(cached.get_or_init(|| deserialized))
    }
}

fn read_bitmap(section: &[u8], index: usize) -> Result<RoaringBitmap> {
    let bytes = section
        .get(bitmap_range(section, index)?)
        .ok_or_else(|| SiltError::InvalidFormat("facet bitmap range out of bounds".to_owned()))?;
    RoaringBitmap::deserialize_from(bytes)
        .map_err(|err| SiltError::InvalidFormat(format!("invalid serialized RoaringBitmap: {err}")))
}

fn bitmap_range(section: &[u8], index: usize) -> Result<Range<usize>> {
    let base = FACET_HEADER_SIZE.saturating_add(index.saturating_mul(FACET_ENTRY_SIZE));
    let record = section
        .get(base..base.saturating_add(FACET_ENTRY_SIZE))
        .ok_or_else(|| SiltError::InvalidFormat("truncated facet record".to_owned()))?;
    record_range(record)
}

fn record_range(record: &[u8]) -> Result<Range<usize>> {
    let len = usize::try_from(read_u32_le(record, 4)?)
        .map_err(|_| SiltError::InvalidFormat("facet bitmap len exceeds usize".to_owned()))?;
    let start = usize::try_from(read_u64_le(record, 16)?)
        .map_err(|_| SiltError::InvalidFormat("facet bitmap offset exceeds usize".to_owned()))?;
    let end = start
        .checked_add(len)
        .ok_or_else(|| SiltError::InvalidFormat("facet bitmap end overflow".to_owned()))?;
    Ok(start..end)
}

/// Facet entry index of every document of a field with at most one value per document.
#[derive(Debug, PartialEq, Eq)]
pub(crate) enum Ordinals {
    /// One byte per document, for fields with at most 255 values.
    Narrow(Vec<u8>),
    /// Two bytes per document, for up to 65,535 values.
    Wide(Vec<u16>),
    /// Four bytes per document, which is still less than the bitmaps of that many values take.
    Widest(Vec<u32>),
}

impl Ordinals {
    /// Returns `None` if a document has several values or a bitmap is corrupted. Callers then read the
    /// bitmaps, which reports the corruption.
    fn build(values: &FacetValues, section_bytes: &[u8], doc_count: u32) -> Option<Self> {
        match Self::width(values.len()) {
            1 => build_ordinals(values, section_bytes, doc_count, u8::MAX).map(Self::Narrow),
            2 => build_ordinals(values, section_bytes, doc_count, u16::MAX).map(Self::Wide),
            _ => build_ordinals(values, section_bytes, doc_count, u32::MAX).map(Self::Widest),
        }
    }

    /// Heap bytes per document of a column for `values` values.
    const fn width(values: usize) -> u64 {
        match values {
            0..=0xFF => 1,
            0x100..=0xFFFF => 2,
            _ => 4,
        }
    }

    /// Returns the entry index of `doc_id`, which is out of range for documents without a value.
    pub(crate) fn entry_of(&self, doc_id: DocId) -> usize {
        match self {
            Self::Narrow(column) => entry_at(column, doc_id.as_u32()),
            Self::Wide(column) => entry_at(column, doc_id.as_u32()),
            Self::Widest(column) => entry_at(column, doc_id.as_u32()),
        }
    }

    /// Counts the documents of `matched` per entry index below `values`.
    pub(crate) fn count(&self, matched: &RoaringBitmap, values: usize) -> Result<Vec<u32>> {
        match self {
            Self::Narrow(column) => count_entries(column, matched, values),
            Self::Wide(column) => count_entries(column, matched, values),
            Self::Widest(column) => count_entries(column, matched, values),
        }
    }
}

fn entry_at<T: Copy + Into<u32>>(column: &[T], raw_id: u32) -> usize {
    column
        .get(to_index(raw_id))
        .map_or(usize::MAX, |&entry| to_index(entry.into()))
}

fn count_entries<T: Copy + Into<u32>>(
    column: &[T],
    matched: &RoaringBitmap,
    values: usize,
) -> Result<Vec<u32>> {
    let mut counts = vec![0_u32; values];
    visit_docs(matched, |raw_id| {
        if let Some(count) = counts.get_mut(entry_at(column, raw_id)) {
            *count = count.saturating_add(1);
        }
        Ok(())
    })?;
    Ok(counts)
}

/// Heap limit for all ordinal columns of one index, which keeps large indexes on a small memory budget.
/// Columns with four bytes per document have a limit of the same size to themselves, so that they do not
/// take the room of those that queries use more often.
const MAX_ORDINAL_BYTES: u64 = 32 * 1_024 * 1_024;

/// Cost of building an ordinal column, in document reads per document.
const ORDINAL_BUILD_READS_PER_DOC: u64 = 2;

/// Dictionary IDs usually form a consecutive run. Its keys and record numbers
/// can be recovered from two starting values without copying the directory.
#[derive(Debug)]
pub(crate) struct DenseValues {
    first_key: i64,
    first_record: usize,
    len: usize,
    pages: Vec<Arc<BitmapPage>>,
    // Only callers of the slice API need an owned entry per value.
    entries: OnceLock<Vec<FacetEntry>>,
}

impl DenseValues {
    fn get(&self, index: usize) -> Option<FacetValue<'_>> {
        if index >= self.len {
            return None;
        }
        Some(FacetValue {
            value_key: self.first_key.checked_add(i64::try_from(index).ok()?)?,
            directory_index: self.first_record.checked_add(index)?,
            page: self.pages.get(index / CACHE_PAGE_SIZE)?,
        })
    }

    fn materialize(&self) -> Vec<FacetEntry> {
        (0..self.len)
            .filter_map(|i| self.get(i))
            .map(|value| FacetEntry {
                value_key: value.value_key,
                directory_index: value.directory_index,
                page: Arc::clone(value.page),
            })
            .collect()
    }
}

#[derive(Debug)]
pub(crate) enum FacetValues {
    Explicit(Vec<FacetEntry>),
    Dense(Box<DenseValues>),
}

impl Default for FacetValues {
    fn default() -> Self {
        Self::Explicit(Vec::new())
    }
}

impl FacetValues {
    pub(crate) fn len(&self) -> usize {
        match self {
            Self::Explicit(entries) => entries.len(),
            Self::Dense(run) => run.len,
        }
    }

    fn get(&self, index: usize) -> Option<FacetValue<'_>> {
        match self {
            Self::Explicit(entries) => entries.get(index).map(FacetEntry::view),
            Self::Dense(run) => run.get(index),
        }
    }

    pub(crate) fn iter(&self) -> impl DoubleEndedIterator<Item = FacetValue<'_>> {
        (0..self.len()).filter_map(|i| self.get(i))
    }

    fn as_slice(&self) -> &[FacetEntry] {
        match self {
            Self::Explicit(entries) => entries,
            Self::Dense(run) => run.entries.get_or_init(|| run.materialize()),
        }
    }

    fn find(&self, key: i64) -> Option<FacetValue<'_>> {
        let index = match self {
            Self::Explicit(entries) => entries.binary_search_by_key(&key, |e| e.value_key).ok()?,
            Self::Dense(run) => usize::try_from(key.checked_sub(run.first_key)?).ok()?,
        };
        self.get(index)
    }
}

/// Facet values of one field.
#[derive(Debug, Default)]
struct FieldFacets {
    entries: FacetValues,
    // A unique label per document needs neither a bitmap cache nor an ordinal column.
    all_singletons: OnceLock<bool>,
    // All-document counts are independent of the maximum rating requested by a query.
    rating_counts: OnceLock<Box<[u64]>>,
    /// Entry index per document, or `None` when the field cannot have such a column.
    ordinals: OnceLock<Option<Ordinals>>,
    /// Document reads that an ordinal column would have saved so far.
    missed_savings: AtomicU64,
}

impl FieldFacets {
    fn append(
        &mut self,
        records: &[[u8; FACET_ENTRY_SIZE]],
        first_record: usize,
        payload: Range<usize>,
    ) -> Result<()> {
        let mut previous = self.entries.iter().next_back().map(|entry| entry.value_key);
        let mut dense = previous.is_none() && records.len() >= CACHE_PAGE_SIZE;
        for record in records {
            let reserved = read_u16_le(record, 2)?;
            if reserved != 0 {
                return Err(SiltError::InvalidFormat(format!(
                    "non-zero facet directory reserved field: {reserved:#x}"
                )));
            }
            let Range { start, end } = record_range(record)?;
            if start < payload.start || end > payload.end {
                return Err(SiltError::InvalidFormat(format!(
                    "facet bitmap range {start}..{end} out of bounds ({payload:?})"
                )));
            }
            let key = read_i64_le(record, 8)?;
            if let Some(prev) = previous {
                if key <= prev {
                    return Err(SiltError::InvalidFormat(
                        "facet directory keys are not strictly ascending per field".to_owned(),
                    ));
                }
                dense &= prev.checked_add(1) == Some(key);
            }
            previous = Some(key);
        }
        if dense && let Some(first) = records.first() {
            self.entries = FacetValues::Dense(Box::new(DenseValues {
                first_key: read_i64_le(first, 8)?,
                first_record,
                len: records.len(),
                pages: (0..records.len().div_ceil(CACHE_PAGE_SIZE))
                    .map(|_| Arc::new(BitmapPage::new()))
                    .collect(),
                entries: OnceLock::new(),
            }));
            return Ok(());
        }
        // Older directories may split a field over several runs. Keep their
        // original record numbers even when the value keys are consecutive.
        let mut entries = match std::mem::take(&mut self.entries) {
            FacetValues::Explicit(entries) => entries,
            FacetValues::Dense(run) => run.materialize(),
        };
        entries.reserve(records.len());
        for (group, chunk) in records.chunks(CACHE_PAGE_SIZE).enumerate() {
            let page = Arc::new(BitmapPage::new());
            let start = first_record.saturating_add(group.saturating_mul(CACHE_PAGE_SIZE));
            for (i, record) in chunk.iter().enumerate() {
                entries.push(FacetEntry {
                    value_key: read_i64_le(record, 8)?,
                    directory_index: start.saturating_add(i),
                    page: Arc::clone(&page),
                });
            }
        }
        self.entries = FacetValues::Explicit(entries);
        Ok(())
    }
}

/// Validated directory of portable Roaring Bitmaps grouped by [`FieldId`].
#[derive(Debug, Default)]
pub struct FacetStore {
    by_field: BTreeMap<FieldId, FieldFacets>,
    ordinal_bytes: AtomicU64,
    widest_ordinal_bytes: AtomicU64,
}

impl FacetStore {
    /// Validates the `RoaringFacets` header and directory in `O(entry_count)`.
    /// Bitmap cache pages are allocated only when a query uses a value on that page.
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
        let directory = section_bytes
            .get(FACET_HEADER_SIZE..dir_end)
            .ok_or_else(|| {
                SiltError::InvalidFormat("truncated RoaringFacets directory".to_owned())
            })?;
        let (records, _) = directory.as_chunks::<FACET_ENTRY_SIZE>();
        let mut by_field: BTreeMap<FieldId, FieldFacets> = BTreeMap::new();
        let mut first_record = 0_usize;
        for group in records.chunk_by(|a, b| a.get(..2) == b.get(..2)) {
            let Some(first) = group.first() else { continue };
            let field_id = FieldId(read_u16_le(first, 0)?);
            let field = by_field.entry(field_id).or_default();
            field.append(group, first_record, dir_end..section_bytes.len())?;
            first_record = first_record.saturating_add(group.len());
        }

        Ok(Self {
            by_field,
            ordinal_bytes: AtomicU64::new(0),
            widest_ordinal_bytes: AtomicU64::new(0),
        })
    }

    /// Returns all sorted [`FacetEntry`] items for `field_id`.
    #[must_use]
    pub fn entries_for_field(&self, field_id: FieldId) -> &[FacetEntry] {
        self.by_field
            .get(&field_id)
            .map_or(&[], |field| field.entries.as_slice())
    }

    pub(crate) fn values(&self, field_id: FieldId) -> Option<&FacetValues> {
        self.by_field.get(&field_id).map(|field| &field.entries)
    }

    /// A label search can reuse a previous scan without paging in unrelated bitmaps.
    pub(crate) fn known_singletons(&self, field_id: FieldId) -> bool {
        self.by_field
            .get(&field_id)
            .and_then(|field| field.all_singletons.get())
            .copied()
            .unwrap_or(false)
    }

    /// Check the payloads on first use so opening an index never touches them.
    pub(crate) fn all_singletons(&self, section: &[u8], field_id: FieldId, doc_count: u32) -> bool {
        let Some(field) = self.by_field.get(&field_id) else {
            return false;
        };
        *field.all_singletons.get_or_init(|| {
            field.entries.iter().all(|entry| {
                entry
                    .singleton_doc(section)
                    .is_some_and(|id| id.as_u32() < doc_count)
            })
        })
    }

    pub(crate) fn count_ratings(
        &self,
        section: &[u8],
        field_id: FieldId,
        doc_count: u32,
        matched: &RoaringBitmap,
        counts: &mut [u64],
    ) -> Result<()> {
        let Some(field) = self.by_field.get(&field_id) else {
            return Ok(());
        };
        let count = |slots: &mut [u64]| -> Result<()> {
            // Removing documents in descending order counts each document only at its highest rating.
            let mut remaining = matched.clone();
            let mut entries = field.entries.iter().rev().peekable();
            for (index, slot) in slots.iter_mut().enumerate().rev() {
                let below = i64::try_from(index).unwrap_or(i64::MAX);
                while let Some(entry) = entries.next_if(|e| e.value_key > below) {
                    subtract_docs(&mut remaining, entry.bitmap(section)?);
                }
                *slot = matched.len().saturating_sub(remaining.len());
            }
            Ok(())
        };
        if matched.len() != u64::from(doc_count) || matched.max().is_some_and(|id| id >= doc_count)
        {
            return count(counts);
        }
        let all = if let Some(cached) = field.rating_counts.get() {
            cached
        } else {
            let mut all = vec![0; to_index(MAX_RATING_FACET_STARS)];
            count(&mut all)?;
            field.rating_counts.get_or_init(|| all.into_boxed_slice())
        };
        let requested = all.get(..counts.len()).ok_or_else(|| {
            SiltError::InvalidQuery("rating threshold exceeds supported maximum".to_owned())
        })?;
        counts.copy_from_slice(requested);
        Ok(())
    }

    /// Tells if [`Self::ordinals`] has already built a column for `field_id`.
    pub(crate) fn has_ordinals(&self, field_id: FieldId) -> bool {
        let field = self.by_field.get(&field_id);
        field.is_some_and(|field| matches!(field.ordinals.get(), Some(Some(_))))
    }

    /// Returns the entry index of every document for a field with at most one value per document, or
    /// `None` as long as the caller should read the bitmaps instead.
    ///
    /// `saving` is how many document reads the column spares this caller. The column is built once
    /// the callers so far would have saved what it costs, so an index that is queried only a few
    /// times never pays for it.
    pub(crate) fn ordinals(
        &self,
        section_bytes: &[u8],
        field_id: FieldId,
        doc_count: u32,
        saving: u64,
    ) -> Option<&Ordinals> {
        let field = self.by_field.get(&field_id)?;
        if field.ordinals.get().is_none() {
            let build_cost = u64::from(doc_count).saturating_mul(ORDINAL_BUILD_READS_PER_DOC);
            let missed = field.missed_savings.fetch_add(saving, Ordering::Relaxed);
            if missed.saturating_add(saving) < build_cost {
                return None;
            }
        }
        field
            .ordinals
            .get_or_init(|| {
                let width = Ordinals::width(field.entries.len());
                let bytes = u64::from(doc_count).saturating_mul(width);
                let pool = if width == 4 {
                    &self.widest_ordinal_bytes
                } else {
                    &self.ordinal_bytes
                };
                let used = pool.fetch_add(bytes, Ordering::Relaxed);
                let built = if used.saturating_add(bytes) > MAX_ORDINAL_BYTES {
                    None
                } else {
                    Ordinals::build(&field.entries, section_bytes, doc_count)
                };
                if built.is_none() {
                    pool.fetch_sub(bytes, Ordering::Relaxed);
                }
                built
            })
            .as_ref()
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
        let Some(entry) = self
            .values(field_id)
            .and_then(|values| values.find(value_key))
        else {
            return Ok(None);
        };
        entry.bitmap(section_bytes).map(Some)
    }
}

/// Builds the entry index of every document, with `none` for documents without a value. Returns
/// `None` when a document has several values, `T` is too small, or a bitmap is corrupted.
fn build_ordinals<T: Copy + PartialEq + TryFrom<usize>>(
    values: &FacetValues,
    section_bytes: &[u8],
    doc_count: u32,
    none: T,
) -> Option<Vec<T>> {
    let mut column = vec![none; usize::try_from(doc_count).ok()?];
    for (idx, value) in values.iter().enumerate() {
        let ordinal = T::try_from(idx).ok().filter(|&ordinal| ordinal != none)?;
        value.visit_docs_once(section_bytes, |doc_id| {
            let slot = column.get_mut(doc_id.as_usize())?;
            if *slot != none {
                return None;
            }
            *slot = ordinal;
            Some(())
        })?;
    }
    Some(column)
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
    fn facet_cache_pages_keep_distinct_values_across_boundaries() -> Result<()> {
        let values = (0..300_u32)
            .map(|id| (i64::from(id), RoaringBitmap::from_iter([id])))
            .collect();
        let bytes = encode_facet_store(&BTreeMap::from([(FieldId(3), values)]))?;
        let store = FacetStore::parse(&bytes)?;
        for id in [128_u32, 0, 256, 299, 127, 128, 255] {
            let bitmap = store.get_bitmap(&bytes, FieldId(3), i64::from(id))?;
            assert_eq!(bitmap, Some(&RoaringBitmap::from_iter([id])));
        }
        Ok(())
    }

    #[test]
    fn dense_keys_keep_bitmap_identity_across_pages_and_the_slice_api() -> Result<()> {
        let values = (0..300_u32)
            .map(|id| (i64::from(id) - 150, RoaringBitmap::from_iter([id])))
            .collect();
        let first = BTreeMap::from([(1, RoaringBitmap::from_iter([900]))]);
        let bytes =
            encode_facet_store(&BTreeMap::from([(FieldId(0), first), (FieldId(1), values)]))?;
        let store = FacetStore::parse(&bytes)?;
        let field = FieldId(1);
        for key in [i64::MIN, -151, 150, i64::MAX] {
            assert!(store.get_bitmap(&bytes, field, key)?.is_none());
        }
        for (id, entry) in (0..300_u32).zip(store.entries_for_field(field)) {
            assert_eq!(entry.value_key, i64::from(id) - 150);
            let bitmap = store.get_bitmap(&bytes, field, entry.value_key)?;
            assert_eq!(bitmap, Some(&RoaringBitmap::from_iter([id])));
            assert!(bitmap.is_some_and(|b| {
                entry
                    .bitmap(&bytes)
                    .is_ok_and(|other| std::ptr::eq(b, other))
            }));
        }
        assert_eq!(store.entries_for_field(field).len(), 300);
        Ok(())
    }

    #[test]
    fn late_gaps_and_interleaved_fields_preserve_the_directory_order() -> Result<()> {
        let values = (0..300_u32)
            .map(|id| {
                (
                    i64::from(id) + i64::from(id > 260),
                    RoaringBitmap::from_iter([id]),
                )
            })
            .collect();
        let mut bytes = encode_facet_store(&BTreeMap::from([(FieldId(0), values)]))?;
        let store = FacetStore::parse(&bytes)?;
        assert!(store.get_bitmap(&bytes, FieldId(0), 261)?.is_none());
        assert_eq!(
            store.get_bitmap(&bytes, FieldId(0), 262)?,
            Some(&RoaringBitmap::from_iter([261]))
        );
        let split = FACET_HEADER_SIZE + 150 * FACET_ENTRY_SIZE;
        if let Some(id) = bytes.get_mut(split) {
            *id = 1;
        }
        let store = FacetStore::parse(&bytes)?;
        assert_eq!(store.entries_for_field(FieldId(0)).len(), 299);
        assert_eq!(
            store.get_bitmap(&bytes, FieldId(1), 150)?,
            Some(&RoaringBitmap::from_iter([150]))
        );
        assert_eq!(
            store.get_bitmap(&bytes, FieldId(0), 151)?,
            Some(&RoaringBitmap::from_iter([151]))
        );
        if let Some(reserved) = bytes.get_mut(FACET_HEADER_SIZE + 299 * FACET_ENTRY_SIZE + 2) {
            *reserved = 1;
        }
        assert!(FacetStore::parse(&bytes).is_err());
        Ok(())
    }

    #[test]
    fn rejects_corrupt_facet_directory() {
        assert!(FacetStore::parse(&[1, 2, 3]).is_err());
        let mut bad = vec![0_u8; FACET_HEADER_SIZE + FACET_ENTRY_SIZE];
        bad[4..8].copy_from_slice(&1_u32.to_le_bytes());
        // offset = 0 (< dir_end) -> invalid
        assert!(FacetStore::parse(&bad).is_err());
    }

    fn store_of(values: &[(i64, &[u32])]) -> (FacetStore, Vec<u8>) {
        let bitmaps = values
            .iter()
            .map(|&(value, docs)| (value, docs.iter().copied().collect::<RoaringBitmap>()))
            .collect();
        let encoded = encode_facet_store(&BTreeMap::from([(FieldId(0), bitmaps)])).unwrap();
        (FacetStore::parse(&encoded).unwrap(), encoded)
    }

    #[test]
    fn singleton_docs_round_trip_across_container_boundaries() {
        let ids = [0, 65_535, 65_536, 0x1234_abcd, u32::MAX - 1];
        let (store, bytes) = store_of(&[
            (-7, &[0]),
            (1, &[65_535]),
            (2, &[65_536]),
            (4, &[0x1234_abcd]),
            (9, &[u32::MAX - 1]),
        ]);
        assert!(store.all_singletons(&bytes, FieldId(0), u32::MAX));
        for (entry, id) in store.entries_for_field(FieldId(0)).iter().zip(ids) {
            assert_eq!(entry.view().singleton_doc(&bytes), Some(DocId(id)));
        }
    }

    #[test]
    fn singleton_scan_requires_every_bitmap_to_be_valid() -> Result<()> {
        for docs in [&[][..], &[1, 2], &[1, 65_536], &[70_000]] {
            let (store, bytes) = store_of(&[(1, &[2]), (2, docs)]);
            assert!(!store.all_singletons(&bytes, FieldId(0), 70_000));
        }
        let (store, mut bytes) = store_of(&[(1, &[2]), (2, &[3])]);
        let last = bitmap_range(&bytes, 1)?;
        if let Some(cookie) = bytes.get_mut(last.start) {
            *cookie = 0;
        }
        assert!(!store.all_singletons(&bytes, FieldId(0), 4));
        assert!(store.get_bitmap(&bytes, FieldId(0), 2).is_err());
        Ok(())
    }

    #[test]
    fn ordinals_are_built_once_they_pay_off() {
        let (store, bytes) = store_of(&[(-5, &[1, 4]), (3, &[0]), (900, &[2, 5])]);
        let build_cost = 7 * ORDINAL_BUILD_READS_PER_DOC;

        assert_eq!(store.ordinals(&bytes, FieldId(0), 7, build_cost - 1), None);
        let expected = Ordinals::Narrow(vec![1, 0, 2, u8::MAX, 0, 2, u8::MAX]);
        assert_eq!(store.ordinals(&bytes, FieldId(0), 7, 1), Some(&expected));
        assert_eq!(
            store.ordinals(&bytes, FieldId(0), 7, 0),
            Some(&expected),
            "a built column is always available"
        );
        assert_eq!(store.ordinals(&bytes, FieldId(1), 7, u64::MAX), None);
    }

    #[test]
    fn ordinals_take_as_few_bytes_per_document_as_the_values_need() {
        for (values, width) in [(255_u32, 1), (256, 2), (65_535, 2), (65_536, 4)] {
            let bitmaps = (0..values)
                .map(|value| (i64::from(value), RoaringBitmap::from_iter([value + 1])))
                .collect();
            let bytes = encode_facet_store(&BTreeMap::from([(FieldId(0), bitmaps)])).unwrap();
            let store = FacetStore::parse(&bytes).unwrap();
            let doc_count = values + 1;
            assert!(!store.has_ordinals(FieldId(0)));
            let ordinals = store
                .ordinals(&bytes, FieldId(0), doc_count, u64::MAX)
                .unwrap();
            assert!(store.has_ordinals(FieldId(0)));
            let value_count = usize::try_from(values).unwrap();

            let actual_width = match ordinals {
                Ordinals::Narrow(_) => 1,
                Ordinals::Wide(_) => 2,
                Ordinals::Widest(_) => 4,
            };
            assert_eq!(actual_width, width);
            assert!(ordinals.entry_of(DocId(0)) >= value_count, "no value");
            assert_eq!(ordinals.entry_of(DocId(values)), value_count - 1);
            let matched = RoaringBitmap::from_iter([0, 2, values]);
            let mut expected = vec![0; value_count];
            expected[1] = 1;
            expected[value_count - 1] = 1;
            assert_eq!(ordinals.count(&matched, value_count).unwrap(), expected);
        }
    }

    #[test]
    fn building_ordinals_keeps_no_bitmaps_in_memory() {
        let (store, bytes) = store_of(&[(1, &[0, 3]), (2, &[1]), (3, &[2, 4])]);
        store.get_bitmap(&bytes, FieldId(0), 3).unwrap();
        let expected = Ordinals::Narrow(vec![0, 1, 2, 0, 2]);
        assert_eq!(
            store.ordinals(&bytes, FieldId(0), 5, u64::MAX),
            Some(&expected)
        );
        let cached = store.values(FieldId(0)).unwrap().iter().map(|value| {
            let slot = value.directory_index % CACHE_PAGE_SIZE;
            value
                .page
                .get()
                .is_some_and(|page| page[slot].get().is_some())
        });
        assert_eq!(cached.collect::<Vec<_>>(), [false, false, true]);
    }

    #[test]
    fn ordinals_are_refused_when_they_cannot_represent_the_field() {
        let (multi_valued, bytes) = store_of(&[(1, &[0, 1]), (2, &[1, 2])]);
        assert_eq!(multi_valued.ordinals(&bytes, FieldId(0), 3, u64::MAX), None);

        let (out_of_range, bytes) = store_of(&[(1, &[0, 9])]);
        assert_eq!(out_of_range.ordinals(&bytes, FieldId(0), 3, u64::MAX), None);

        let (corrupted, mut bytes) = store_of(&[(1, &[0, 1])]);
        let bitmap_start = FACET_HEADER_SIZE + FACET_ENTRY_SIZE;
        bytes[bitmap_start..].fill(0xFF);
        assert_eq!(corrupted.ordinals(&bytes, FieldId(0), 3, u64::MAX), None);
    }

    #[test]
    fn ordinals_stay_within_the_memory_budget() {
        let docs: &[u32] = &[0];
        let bitmaps = BTreeMap::from([(1_i64, docs.iter().copied().collect::<RoaringBitmap>())]);
        let encoded = encode_facet_store(&BTreeMap::from([
            (FieldId(0), bitmaps.clone()),
            (FieldId(1), bitmaps),
        ]))
        .unwrap();
        let store = FacetStore::parse(&encoded).unwrap();
        let more_than_half = u32::try_from(MAX_ORDINAL_BYTES / 2 + 1).unwrap();

        let built = |field| {
            store
                .ordinals(&encoded, field, more_than_half, u64::MAX)
                .is_some()
        };
        assert!(built(FieldId(0)));
        assert!(!built(FieldId(1)), "both columns would exceed the budget");
        assert!(built(FieldId(0)));
    }

    #[test]
    fn columns_for_many_values_leave_room_for_others() {
        let one = RoaringBitmap::from_iter([0]);
        let many = (0..65_536).map(|value| {
            (
                value,
                RoaringBitmap::from_iter([u32::try_from(value).unwrap() + 1]),
            )
        });
        let encoded = encode_facet_store(&BTreeMap::from([
            (FieldId(0), many.clone().collect()),
            (FieldId(1), many.collect()),
            (FieldId(2), BTreeMap::from([(1, one)])),
        ]))
        .unwrap();
        let store = FacetStore::parse(&encoded).unwrap();
        let more_than_half = u32::try_from(MAX_ORDINAL_BYTES / 8 + 1).unwrap();

        let built = |field| {
            store
                .ordinals(&encoded, field, more_than_half, u64::MAX)
                .is_some()
        };
        assert!(built(FieldId(0)));
        assert!(!built(FieldId(1)), "both columns would exceed the budget");
        assert!(built(FieldId(2)));
    }
}
