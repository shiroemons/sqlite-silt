#![forbid(unsafe_code)]
//! Optional stored documents, read either as plain JSON or from LZ4 blocks.
//!
//! [`SectionKind::StoredDocs`](crate::format::SectionKind::StoredDocs) keeps one JSON object per
//! document behind an offset table.
//! [`SectionKind::CompressedStoredDocs`](crate::format::SectionKind::CompressedStoredDocs) groups
//! consecutive documents into small LZ4 blocks that share one dictionary, so fetching a document
//! decodes a few kilobytes at most.

use std::collections::BTreeMap;
use std::fmt;
use std::ops::Range;

use serde::Deserializer as _;
use serde::de::{DeserializeSeed, IgnoredAny, MapAccess, Visitor};
use serde_json::Value;

use crate::error::{Result, SiltError};
use crate::format::{read_u32_le, read_u64_le, read_varint};
use crate::types::DocId;

/// Byte length of the `(block_count, dictionary_len)` header of a compressed section.
pub const STORED_BLOCKS_HEADER_SIZE: usize = 8;

/// Byte length of one `(first_doc, raw_len, payload_end)` block table entry.
pub const STORED_BLOCK_ENTRY_SIZE: usize = 16;

/// Largest block that may be compressed. Longer blocks are kept as they are, which bounds the
/// memory a corrupt or hostile section can make the reader allocate.
pub const MAX_COMPRESSED_BLOCK_LEN: usize = 1 << 20;

/// Largest shared dictionary: LZ4 matches reach back at most this far.
pub const MAX_STORED_DICTIONARY_LEN: usize = 1 << 16;

fn corrupt(detail: &str) -> SiltError {
    SiltError::InvalidFormat(format!("stored_docs {detail}"))
}

fn to_usize(value: u64) -> Result<usize> {
    usize::try_from(value).map_err(|_| corrupt("offset exceeds usize"))
}

/// Plain section: `(doc_count + 1)` offsets followed by the JSON payload.
#[derive(Debug, Clone, Copy)]
struct PlainDocs<'a> {
    offsets: &'a [u8],
    payload: &'a [u8],
}

impl<'a> PlainDocs<'a> {
    fn parse(section: &'a [u8], doc_count: u32) -> Result<Self> {
        let table_len = to_usize(u64::from(doc_count))?
            .checked_add(1)
            .and_then(|entries| entries.checked_mul(8))
            .ok_or_else(|| corrupt("table size overflow"))?;
        let (offsets, payload) = section.split_at_checked(table_len).ok_or_else(|| {
            SiltError::InvalidFormat(format!(
                "stored_docs section too small: {} bytes (need at least {table_len})",
                section.len()
            ))
        })?;
        let total = to_usize(read_u64_le(offsets, table_len.saturating_sub(8))?)?;
        if total > payload.len() {
            return Err(SiltError::InvalidFormat(format!(
                "stored_docs payload length {total} exceeds {} available bytes",
                payload.len()
            )));
        }
        Ok(Self { offsets, payload })
    }

    fn json(self, doc_id: DocId) -> Result<&'a [u8]> {
        let entry = doc_id
            .as_usize()
            .checked_mul(8)
            .ok_or_else(|| corrupt("offset overflow"))?;
        let start = to_usize(read_u64_le(self.offsets, entry)?)?;
        let end = to_usize(read_u64_le(self.offsets, entry.saturating_add(8))?)?;
        self.payload
            .get(start..end)
            .ok_or_else(|| corrupt("offsets are non-monotonic or out of bounds"))
    }
}

/// One decoded block table entry.
#[derive(Debug, Clone, Copy)]
struct BlockEntry {
    first_doc: u32,
    raw_len: usize,
    payload_end: usize,
}

/// Compressed section: block table, shared dictionary, and block payloads.
#[derive(Debug, Clone, Copy)]
struct CompressedDocs<'a> {
    doc_count: u32,
    table: &'a [u8],
    dictionary: &'a [u8],
    payload: &'a [u8],
}

impl<'a> CompressedDocs<'a> {
    fn parse(section: &'a [u8], doc_count: u32) -> Result<Self> {
        let block_count = to_usize(u64::from(read_u32_le(section, 0)?))?;
        let dictionary_len = to_usize(u64::from(read_u32_le(section, 4)?))?;
        if dictionary_len > MAX_STORED_DICTIONARY_LEN {
            return Err(corrupt("dictionary is too long"));
        }
        let table_len = block_count
            .checked_mul(STORED_BLOCK_ENTRY_SIZE)
            .ok_or_else(|| corrupt("block table size overflow"))?;
        let (table, rest) = section
            .get(STORED_BLOCKS_HEADER_SIZE..)
            .and_then(|body| body.split_at_checked(table_len))
            .ok_or_else(|| corrupt("block table is truncated"))?;
        let (dictionary, payload) = rest
            .split_at_checked(dictionary_len)
            .ok_or_else(|| corrupt("dictionary is truncated"))?;
        let docs = Self {
            doc_count,
            table,
            dictionary,
            payload,
        };
        let Some(last) = block_count.checked_sub(1) else {
            return if doc_count == 0 {
                Ok(docs)
            } else {
                Err(corrupt("block table is empty"))
            };
        };
        if docs.entry(0)?.first_doc != 0 || docs.entry(last)?.payload_end != payload.len() {
            return Err(corrupt("blocks do not cover the section"));
        }
        Ok(docs)
    }

    const fn block_count(self) -> usize {
        self.table.len() / STORED_BLOCK_ENTRY_SIZE
    }

    fn entry(self, block: usize) -> Result<BlockEntry> {
        let base = block
            .checked_mul(STORED_BLOCK_ENTRY_SIZE)
            .ok_or_else(|| corrupt("block table offset overflow"))?;
        Ok(BlockEntry {
            first_doc: read_u32_le(self.table, base)?,
            raw_len: to_usize(u64::from(read_u32_le(self.table, base.saturating_add(4))?))?,
            payload_end: to_usize(read_u64_le(self.table, base.saturating_add(8))?)?,
        })
    }

    /// Returns the last block whose first document is not after `doc`.
    fn find_block(self, doc: u32) -> Result<usize> {
        let (mut low, mut high) = (0_usize, self.block_count());
        while high.saturating_sub(low) > 1 {
            let mid = low.midpoint(high);
            if self.entry(mid)?.first_doc <= doc {
                low = mid;
            } else {
                high = mid;
            }
        }
        Ok(low)
    }

    fn load(self, doc: u32, block: &mut LoadedBlock<'a>) -> Result<()> {
        self.load_block(self.find_block(doc)?, doc, block)
    }

    fn load_block(self, index: usize, doc: u32, block: &mut LoadedBlock<'a>) -> Result<()> {
        // A block that fails to decode must not be served by the next call.
        block.docs = 0..0;

        let entry = self.entry(index)?;
        let next = index.saturating_add(1);
        let docs_end = if next < self.block_count() {
            self.entry(next)?.first_doc
        } else {
            self.doc_count
        };
        let docs = entry.first_doc..docs_end;
        if !docs.contains(&doc) {
            return Err(corrupt("block table is not sorted"));
        }
        let start = match index.checked_sub(1) {
            Some(previous) => self.entry(previous)?.payload_end,
            None => 0,
        };
        let stored = self
            .payload
            .get(start..entry.payload_end)
            .ok_or_else(|| corrupt("block is out of bounds"))?;

        if stored.len() == entry.raw_len {
            block.uncompressed = Some(stored);
        } else {
            if entry.raw_len > MAX_COMPRESSED_BLOCK_LEN {
                return Err(corrupt("compressed block is too long"));
            }
            block.uncompressed = None;
            block.buffer.resize(entry.raw_len, 0);
            let written = lz4_flex::block::decompress_into_with_dict(
                stored,
                &mut block.buffer,
                self.dictionary,
            )
            .map_err(|err| SiltError::InvalidFormat(format!("stored_docs block: {err}")))?;
            if written != entry.raw_len {
                return Err(corrupt("block length mismatch"));
            }
        }
        block.docs = docs;
        Ok(())
    }
}

// Decode each block once and check that its document lengths account for the entire payload.
pub(crate) fn verify_compressed(section: &[u8], doc_count: u32) -> Result<()> {
    let docs = CompressedDocs::parse(section, doc_count)?;
    let mut block = LoadedBlock::default();
    for index in 0..docs.block_count() {
        docs.load_block(index, block.docs.end, &mut block)?;
        let mut rest = block.uncompressed.unwrap_or(&block.buffer);
        let mut total = 0_usize;
        for _ in block.docs.clone() {
            let len = to_usize(u64::from(read_varint(&mut rest)?))?;
            total = total
                .checked_add(len)
                .ok_or_else(|| corrupt("document length overflow"))?;
        }
        if total != rest.len() {
            return Err(corrupt("document lengths do not cover the block"));
        }
    }
    Ok(())
}

/// Most recently decoded block: one LEB128 length per document, then the JSON objects.
#[derive(Debug, Default)]
struct LoadedBlock<'a> {
    docs: Range<u32>,
    uncompressed: Option<&'a [u8]>,
    buffer: Vec<u8>,
}

impl LoadedBlock<'_> {
    fn json(&self, doc: u32) -> Result<&[u8]> {
        let mut rest = self.uncompressed.unwrap_or(&self.buffer);
        let (mut start, mut len) = (0_usize, 0_usize);
        for current in self.docs.clone() {
            let doc_len = to_usize(u64::from(read_varint(&mut rest)?))?;
            if current < doc {
                start = start.saturating_add(doc_len);
            } else if current == doc {
                len = doc_len;
            }
        }
        rest.get(start..start.saturating_add(len))
            .ok_or_else(|| corrupt("document is out of bounds"))
    }
}

#[derive(Debug, Clone, Copy)]
enum StoredSource<'a> {
    Plain(PlainDocs<'a>),
    Compressed(CompressedDocs<'a>),
}

/// Reads stored documents, keeping the last decoded block for neighbouring documents.
#[derive(Debug)]
pub(crate) struct StoredDocsReader<'a> {
    source: StoredSource<'a>,
    block: LoadedBlock<'a>,
}

impl<'a> StoredDocsReader<'a> {
    /// Checks the section bounds in constant time. Everything else is checked on read.
    pub(crate) fn new(section: &'a [u8], compressed: bool, doc_count: u32) -> Result<Self> {
        let source = if compressed {
            StoredSource::Compressed(CompressedDocs::parse(section, doc_count)?)
        } else {
            StoredSource::Plain(PlainDocs::parse(section, doc_count)?)
        };
        Ok(Self {
            source,
            block: LoadedBlock::default(),
        })
    }

    /// Returns the JSON object stored for `doc_id`, or an empty slice for an empty document.
    pub(crate) fn json(&mut self, doc_id: DocId) -> Result<&[u8]> {
        match self.source {
            StoredSource::Plain(docs) => docs.json(doc_id),
            StoredSource::Compressed(docs) => {
                let doc = doc_id.as_u32();
                if !self.block.docs.contains(&doc) {
                    docs.load(doc, &mut self.block)?;
                }
                self.block.json(doc)
            }
        }
    }
}

/// Parses the top-level fields of a stored JSON object for which `wanted` returns `true`.
pub(crate) fn parse_stored_fields(
    json: &[u8],
    wanted: impl Fn(&str) -> bool,
) -> Result<BTreeMap<String, Value>> {
    let mut fields = BTreeMap::new();
    visit_stored_fields(
        json,
        |name| wanted(name).then(|| name.to_owned()),
        |name, value| {
            fields.insert(name, value);
        },
    )?;
    Ok(fields)
}

/// Returns `true` if `accepts` holds for `value` or, if that is a list, for one of its texts.
fn any_text(value: &Value, accepts: &impl Fn(&str) -> bool) -> bool {
    match value {
        Value::String(text) => accepts(text),
        Value::Array(items) => items.iter().any(|item| any_text(item, accepts)),
        _ => false,
    }
}

/// Returns `true` if `accepts` holds for one of the texts in the top-level fields of a stored JSON
/// object for which `wanted` returns `true`.
pub(crate) fn any_stored_text(
    json: &[u8],
    wanted: impl Fn(&str) -> bool,
    accepts: impl Fn(&str) -> bool,
) -> Result<bool> {
    let mut found = false;
    visit_stored_fields(
        json,
        |name| wanted(name).then_some(()),
        |(), value| found = found || any_text(&value, &accepts),
    )?;
    Ok(found)
}

/// Calls `visit` with the value of every top-level field for whose name `select` returns something.
fn visit_stored_fields<T>(
    json: &[u8],
    select: impl Fn(&str) -> Option<T>,
    visit: impl FnMut(T, Value),
) -> Result<()> {
    if json.is_empty() {
        return Ok(());
    }
    let mut deserializer = serde_json::Deserializer::from_slice(json);
    deserializer
        .deserialize_map(FieldsVisitor { select, visit })
        .and_then(|()| deserializer.end())
        .map_err(|err| SiltError::InvalidFormat(format!("invalid stored doc JSON: {err}")))
}

struct FieldsVisitor<S, V> {
    select: S,
    visit: V,
}

impl<'de, T, S: Fn(&str) -> Option<T>, V: FnMut(T, Value)> Visitor<'de> for FieldsVisitor<S, V> {
    type Value = ();

    fn expecting(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        formatter.write_str("a JSON object")
    }

    fn visit_map<A: MapAccess<'de>>(mut self, mut map: A) -> std::result::Result<(), A::Error> {
        while let Some(selected) = map.next_key_seed(SelectedName(&self.select))? {
            if let Some(selected) = selected {
                (self.visit)(selected, map.next_value()?);
            } else {
                map.next_value::<IgnoredAny>()?;
            }
        }
        Ok(())
    }
}

/// Decodes a field name without allocating it.
struct SelectedName<'f, S>(&'f S);

impl<'de, T, S: Fn(&str) -> Option<T>> DeserializeSeed<'de> for SelectedName<'_, S> {
    type Value = Option<T>;

    fn deserialize<D: serde::Deserializer<'de>>(
        self,
        deserializer: D,
    ) -> std::result::Result<Self::Value, D::Error> {
        deserializer.deserialize_str(self)
    }
}

impl<T, S: Fn(&str) -> Option<T>> Visitor<'_> for SelectedName<'_, S> {
    type Value = Option<T>;

    fn expecting(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        formatter.write_str("a field name")
    }

    fn visit_str<E: serde::de::Error>(self, name: &str) -> std::result::Result<Self::Value, E> {
        Ok((self.0)(name))
    }
}
