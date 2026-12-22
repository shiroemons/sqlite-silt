#![forbid(unsafe_code)]
//! Optional stored documents, one JSON object per document behind an offset table.

use std::collections::BTreeMap;
use std::fmt;

use serde::Deserializer as _;
use serde::de::{DeserializeSeed, IgnoredAny, MapAccess, Visitor};
use serde_json::Value;

use crate::error::{Result, SiltError};
use crate::format::read_u64_le;
use crate::types::DocId;

fn corrupt(detail: &str) -> SiltError {
    SiltError::InvalidFormat(format!("stored_docs {detail}"))
}

fn to_usize(value: u64) -> Result<usize> {
    usize::try_from(value).map_err(|_| corrupt("offset exceeds usize"))
}

/// Reads the `StoredDocs` section: `(doc_count + 1)` offsets followed by the JSON payload.
#[derive(Debug, Clone, Copy)]
pub(crate) struct StoredDocsReader<'a> {
    offsets: &'a [u8],
    payload: &'a [u8],
}

impl<'a> StoredDocsReader<'a> {
    /// Checks the section bounds in constant time. Everything else is checked on read.
    pub(crate) fn new(section: &'a [u8], doc_count: u32) -> Result<Self> {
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

    /// Returns the JSON object stored for `doc_id`, or an empty slice for an empty document.
    pub(crate) fn json(self, doc_id: DocId) -> Result<&'a [u8]> {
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

/// Parses the top-level fields of a stored JSON object for which `wanted` returns `true`.
pub(crate) fn parse_stored_fields(
    json: &[u8],
    wanted: impl Fn(&str) -> bool,
) -> Result<BTreeMap<String, Value>> {
    if json.is_empty() {
        return Ok(BTreeMap::new());
    }
    let mut deserializer = serde_json::Deserializer::from_slice(json);
    deserializer
        .deserialize_map(FieldsVisitor(&wanted))
        .and_then(|fields| deserializer.end().map(|()| fields))
        .map_err(|err| SiltError::InvalidFormat(format!("invalid stored doc JSON: {err}")))
}

struct FieldsVisitor<'f, F>(&'f F);

impl<'de, F: Fn(&str) -> bool> Visitor<'de> for FieldsVisitor<'_, F> {
    type Value = BTreeMap<String, Value>;

    fn expecting(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        formatter.write_str("a JSON object")
    }

    fn visit_map<A: MapAccess<'de>>(
        self,
        mut map: A,
    ) -> std::result::Result<Self::Value, A::Error> {
        let mut fields = BTreeMap::new();
        while let Some(name) = map.next_key_seed(WantedName(self.0))? {
            if let Some(name) = name {
                fields.insert(name, map.next_value()?);
            } else {
                map.next_value::<IgnoredAny>()?;
            }
        }
        Ok(fields)
    }
}

/// Decodes a field name, allocating it only when the field is wanted.
struct WantedName<'f, F>(&'f F);

impl<'de, F: Fn(&str) -> bool> DeserializeSeed<'de> for WantedName<'_, F> {
    type Value = Option<String>;

    fn deserialize<D: serde::Deserializer<'de>>(
        self,
        deserializer: D,
    ) -> std::result::Result<Self::Value, D::Error> {
        deserializer.deserialize_str(self)
    }
}

impl<F: Fn(&str) -> bool> Visitor<'_> for WantedName<'_, F> {
    type Value = Option<String>;

    fn expecting(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        formatter.write_str("a field name")
    }

    fn visit_str<E: serde::de::Error>(self, name: &str) -> std::result::Result<Self::Value, E> {
        Ok((self.0)(name).then(|| name.to_owned()))
    }
}
