#![forbid(unsafe_code)]
//! Large, unescaped facet dictionaries can borrow their labels from the v1 JSON.

use std::collections::BTreeMap;
use std::sync::OnceLock;

use super::{ByteRange, Index, IndexMetadata};
use crate::types::to_index;

// Small dictionaries are cheaper to deserialize with the rest of the schema.
const MIN_METADATA_BYTES: usize = 64 * 1024;
const DICTIONARIES: &str = r#","facet_dictionaries":{"#;

#[derive(Debug)]
pub(super) struct MappedLabels {
    dictionaries: BTreeMap<String, Dictionary>,
    full_metadata: OnceLock<IndexMetadata>,
}

#[derive(Debug)]
pub(super) struct Dictionary {
    range: ByteRange,
    starts: Vec<u32>,
}

impl Dictionary {
    fn get<'a>(&self, bytes: &'a [u8], index: usize) -> Option<&'a str> {
        let start = to_index(*self.starts.get(index)?);
        let end = self
            .starts
            .get(index.saturating_add(1))
            .map_or(bytes.len(), |&next| to_index(next).saturating_sub(3));
        std::str::from_utf8(bytes.get(start..end)?).ok()
    }
}

/// Only the exact, strictly ordered string arrays emitted by the builder can
/// use byte offsets. Escapes, older ID orders and noncanonical JSON go through
/// the normal deserializer, which also reports any syntax or type errors.
fn read_array(input: &str, file_end: usize) -> Option<(Dictionary, &str)> {
    let body = input.strip_prefix("[\"")?;
    let start = file_end.checked_sub(body.len())?;
    let mut rest = body;
    let mut starts = Vec::new();
    let mut previous = None;
    loop {
        let end = rest
            .bytes()
            .position(|byte| byte < 0x20 || matches!(byte, b'\\' | b'"'))?;
        let (label, delimiter) = rest.split_at_checked(end)?;
        let after = delimiter.strip_prefix('"')?;
        if previous.is_some_and(|prev| prev >= label) {
            return None;
        }
        starts.push(u32::try_from(body.len().checked_sub(rest.len())?).ok()?);
        if let Some(remaining) = after.strip_prefix(']') {
            let end = file_end.checked_sub(after.len())?.checked_sub(1)?;
            return Some((
                Dictionary {
                    range: ByteRange { start, end },
                    starts,
                },
                remaining,
            ));
        }
        previous = Some(label);
        rest = after.strip_prefix(",\"")?;
    }
}

pub(super) fn compact_metadata(
    bytes: &[u8],
    file_end: usize,
) -> Option<(IndexMetadata, Box<MappedLabels>)> {
    if bytes.len() < MIN_METADATA_BYTES {
        return None;
    }
    let text = std::str::from_utf8(bytes).ok()?;
    let (prefix, mut rest) = text.split_once(DICTIONARIES)?;
    let mut dictionaries = BTreeMap::new();
    loop {
        let (name, array) = rest.strip_prefix('"')?.split_once("\":")?;
        if name.bytes().any(|b| b < 0x20 || matches!(b, b'\\' | b'"')) {
            return None;
        }
        let (dictionary, after) = read_array(array, file_end)?;
        if dictionaries.insert(name.to_owned(), dictionary).is_some() {
            return None;
        }
        if after.starts_with('}') {
            rest = after;
            break;
        }
        rest = after.strip_prefix(',')?;
    }
    // Require the entire remaining schema to round-trip, including the position
    // of the empty object. A similarly named nested property must never match.
    let schema = [prefix, DICTIONARIES, rest].concat();
    let mut metadata: IndexMetadata = serde_json::from_str(&schema).ok()?;
    if !metadata.facet_dictionaries.is_empty() || serde_json::to_string(&metadata).ok()? != schema {
        return None;
    }
    metadata.facet_dictionaries = dictionaries
        .keys()
        .map(|name| (name.clone(), Vec::new()))
        .collect();
    Some((
        metadata,
        Box::new(MappedLabels {
            dictionaries,
            full_metadata: OnceLock::new(),
        }),
    ))
}

#[derive(Clone, Copy)]
pub(super) enum Labels<'a> {
    Owned(&'a [String]),
    Mapped(&'a Dictionary, &'a [u8]),
}

impl<'a> Labels<'a> {
    pub(super) const fn len(self) -> usize {
        match self {
            Self::Owned(labels) => labels.len(),
            Self::Mapped(dict, _) => dict.starts.len(),
        }
    }

    pub(super) fn get(self, index: usize) -> Option<&'a str> {
        match self {
            Self::Owned(labels) => labels.get(index).map(String::as_str),
            Self::Mapped(dict, bytes) => dict.get(bytes, index),
        }
    }

    pub(super) fn find(self, label: &str) -> Option<i64> {
        let index = match self {
            Self::Owned(labels) => labels.binary_search_by(|s| s.as_str().cmp(label)).ok()?,
            Self::Mapped(dict, bytes) => dict
                .starts
                .binary_search_by(|&start| {
                    let rest = bytes.get(to_index(start)..).unwrap_or_default();
                    let end = rest.iter().position(|&b| b == b'"').unwrap_or(rest.len());
                    rest.get(..end).unwrap_or_default().cmp(label.as_bytes())
                })
                .ok()?,
        };
        i64::try_from(index).ok()
    }

    fn to_vec(self) -> Vec<String> {
        match self {
            Self::Owned(labels) => labels.to_vec(),
            Self::Mapped(_, _) => (0..self.len())
                .filter_map(|i| self.get(i).map(str::to_owned))
                .collect(),
        }
    }
}

impl Index {
    pub(super) fn labels(&self, name: &str) -> Option<Labels<'_>> {
        if let Some(mapped) = &self.mapped_labels {
            let dict = mapped.dictionaries.get(name)?;
            let bytes = self
                .backing
                .as_bytes()
                .get(dict.range.start..dict.range.end)?;
            return Some(Labels::Mapped(dict, bytes));
        }
        self.metadata
            .facet_dictionaries
            .get(name)
            .map(|labels| Labels::Owned(labels))
    }

    pub(super) fn dictionaries_for(
        &self,
        include: impl Fn(&str) -> bool,
    ) -> BTreeMap<String, Vec<String>> {
        self.metadata
            .facet_dictionaries
            .keys()
            .filter(|name| include(name))
            .filter_map(|name| Some((name.clone(), self.labels(name)?.to_vec())))
            .collect()
    }

    /// Returns the complete metadata, materializing large string dictionaries
    /// once if requested. Searches read their labels directly from the index.
    #[must_use]
    pub fn metadata(&self) -> &IndexMetadata {
        let Some(mapped) = &self.mapped_labels else {
            return &self.metadata;
        };
        mapped.full_metadata.get_or_init(|| IndexMetadata {
            facet_dictionaries: self.dictionaries_for(|_| true),
            ..self.metadata.clone()
        })
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn plain_labels_use_byte_offsets_within_the_original_file() -> Result<(), &'static str> {
        let input = r#"["","0","09","a,b]","寿司","🍵"]},"other":true}"#;
        let (dict, rest) = read_array(input, input.len()).ok_or("missing plain labels")?;
        assert_eq!(rest, r#"},"other":true}"#);
        let body = input
            .as_bytes()
            .get(dict.range.start..dict.range.end)
            .ok_or("missing label bytes")?;
        let labels = Labels::Mapped(&dict, body);
        let expected = ["", "0", "09", "a,b]", "寿司", "🍵"];
        assert_eq!(labels.to_vec(), expected);
        for (i, label) in (0_i64..).zip(expected) {
            assert_eq!(labels.find(label), Some(i));
        }
        assert_eq!(labels.find("00"), None);
        assert_eq!(labels.get(6), None);
        Ok(())
    }

    #[test]
    fn unfamiliar_or_invalid_arrays_require_the_json_decoder() {
        for text in [
            r#"["z","a"]"#,
            r#"["a","a"]"#,
            r#"["x\n"]"#,
            r#"["x\"y"]"#,
            r#"["a" "b"]"#,
            r#"["a",2]"#,
            r#"["a",]"#,
            r#"["a""#,
            "[\"a\n\"]",
        ] {
            assert!(read_array(text, text.len()).is_none(), "{text:?}");
        }
    }
}
