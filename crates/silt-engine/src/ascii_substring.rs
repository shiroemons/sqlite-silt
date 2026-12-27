#![forbid(unsafe_code)]
//! Field-specific substring search within ASCII terms. Map trigrams to existing term IDs
//! so fragments do not affect field lengths, document frequencies, or normal ranking.

use std::collections::BTreeMap;

use crate::error::{Result, SiltError};
use crate::format::{TextFieldMeta, read_u32_le, read_u64_le, read_varint, write_varint};
use crate::infix::{MAX_TERM_BYTES, TermReader};
use crate::types::{CharSpan, TermId, to_index};

const GRAM: usize = 3;
const ENTRY_BYTES: usize = 16;
// Even a small page of results needs one scoring cursor per expanded term.
const MAX_MATCHES: usize = 32_768;

type Key = [u8; 4];

const fn key(field: u8, [a, b, c]: [u8; GRAM]) -> Key {
    [field, a, b, c]
}

fn fields(mask: u16) -> impl Iterator<Item = u8> {
    (0_u8..16).filter(move |bit| mask & (1_u16 << bit) != 0)
}

/// Select the same fields at build and query time despite the shared vocabulary.
///
/// # Errors
/// Returns an error if a field ID exceeds the width of posting masks.
pub fn field_mask(fields: &[TextFieldMeta]) -> Result<u16> {
    fields
        .iter()
        .filter(|f| f.ascii_substring)
        .try_fold(0_u16, |mask, f| {
            let bit = 1_u16
                .checked_shl(u32::from(f.id.as_u16()))
                .ok_or_else(invalid)?;
            Ok(mask | bit)
        })
}

pub(crate) const fn eligible(token: &str) -> bool {
    token.len() >= GRAM && token.is_ascii()
}

pub(crate) fn span(term: &str, token: &str) -> Option<CharSpan> {
    // Leave position zero to the existing exact and prefix rules.
    if !term.is_ascii() || !eligible(token) {
        return None;
    }
    let start = term.get(1..)?.find(token)?.checked_add(1)?;
    Some(CharSpan {
        start,
        len: token.len(),
    })
}

#[derive(Default)]
struct TermList {
    last: Option<u32>,
    count: u32,
    bytes: Vec<u8>,
}

/// Encode all terms in ID order, each with the mask of enabled fields it occurs in.
///
/// # Errors
/// Returns an error if a term ID, term length or offset exceeds the format limits.
pub fn encode<'a>(terms: impl Iterator<Item = (&'a str, u16)>) -> Result<Vec<u8>> {
    let mut lists = BTreeMap::<Key, TermList>::new();
    for (idx, (term, mask)) in terms.enumerate() {
        if mask == 0 || !term.is_ascii() || term.len() <= GRAM {
            continue;
        }
        if term.len() > MAX_TERM_BYTES {
            return Err(SiltError::InvalidFormat(format!(
                "ASCII term exceeds the {MAX_TERM_BYTES}-byte limit for substring search"
            )));
        }
        let id = u32::try_from(idx).map_err(|_| invalid())?;
        for bit in fields(mask) {
            for gram in term.as_bytes().array_windows::<GRAM>().skip(1) {
                let list = lists.entry(key(bit, *gram)).or_default();
                // Repeated trigrams such as 000 in 00000 need only one entry per term.
                if list.last != Some(id) {
                    write_varint(id.saturating_sub(list.last.unwrap_or(0)), &mut list.bytes);
                    list.last = Some(id);
                    list.count = list.count.checked_add(1).ok_or_else(invalid)?;
                }
            }
        }
    }
    let mut out = Vec::new();
    out.extend_from_slice(
        &u64::try_from(lists.len())
            .map_err(|_| invalid())?
            .to_le_bytes(),
    );
    let mut offset = 0_u64;
    for (key, list) in &lists {
        out.extend_from_slice(key);
        out.extend_from_slice(&list.count.to_le_bytes());
        out.extend_from_slice(&offset.to_le_bytes());
        let len = u64::try_from(list.bytes.len()).map_err(|_| invalid())?;
        offset = offset.checked_add(len).ok_or_else(invalid)?;
    }
    for list in lists.into_values() {
        out.extend_from_slice(&list.bytes);
    }
    Ok(out)
}

fn invalid() -> SiltError {
    SiltError::InvalidFormat("invalid ASCII substring dictionary".to_owned())
}

struct List<'a> {
    count: u32,
    data: &'a [u8],
}

impl List<'_> {
    fn visit(mut self, term_count: u32, mut visit: impl FnMut(TermId) -> Result<()>) -> Result<()> {
        let mut id = 0_u32;
        for n in 0..self.count {
            let delta = read_varint(&mut self.data)?;
            if n > 0 && delta == 0 {
                return Err(invalid());
            }
            id = id
                .checked_add(delta)
                .filter(|&v| v < term_count)
                .ok_or_else(invalid)?;
            visit(TermId(id))?;
        }
        if !self.data.is_empty() {
            return Err(invalid());
        }
        Ok(())
    }
}

pub(crate) struct Dictionary<'a> {
    entries: &'a [[u8; ENTRY_BYTES]],
    lists: &'a [u8],
    term_count: u32,
}

impl<'a> Dictionary<'a> {
    pub(crate) fn parse(bytes: &'a [u8], term_count: u32) -> Result<Self> {
        let count = usize::try_from(read_u64_le(bytes, 0)?).map_err(|_| invalid())?;
        let len = count.checked_mul(ENTRY_BYTES).ok_or_else(invalid)?;
        let (directory, lists) = bytes
            .get(8..)
            .and_then(|b| b.split_at_checked(len))
            .ok_or_else(invalid)?;
        let (entries, _) = directory.as_chunks::<ENTRY_BYTES>();
        if entries
            .first()
            .map(|e| read_u64_le(e, 8))
            .transpose()?
            .unwrap_or(0)
            != 0
            || entries.is_empty() != lists.is_empty()
        {
            return Err(invalid());
        }
        Ok(Self {
            entries,
            lists,
            term_count,
        })
    }

    fn list(&self, idx: usize) -> Result<List<'a>> {
        let offset = |entry: &[u8; ENTRY_BYTES]| {
            usize::try_from(read_u64_le(entry, 8)?).map_err(|_| invalid())
        };
        let entry = self.entries.get(idx).ok_or_else(invalid)?;
        let start = offset(entry)?;
        let end = self
            .entries
            .get(idx.saturating_add(1))
            .map_or(Ok(self.lists.len()), offset)?;
        let data = self.lists.get(start..end).ok_or_else(invalid)?;
        let count = read_u32_le(entry, 4)?;
        if count == 0 || count > self.term_count || to_index(count) > data.len() {
            return Err(invalid());
        }
        Ok(List { count, data })
    }

    pub(crate) fn verify(&self, mask: u16) -> Result<()> {
        let mut previous = None;
        for (idx, entry) in self.entries.iter().enumerate() {
            let k = entry.first_chunk::<4>().ok_or_else(invalid)?;
            let [field, ..] = *k;
            if field >= 16
                || mask & (1_u16 << field) == 0
                || !k.is_ascii()
                || previous.is_some_and(|p| p >= k)
            {
                return Err(invalid());
            }
            previous = Some(k);
            self.list(idx)?.visit(self.term_count, |_| Ok(()))?;
        }
        Ok(())
    }

    // Scan the shortest list and check the original term for contiguity.
    // ABCXBCD contains both ABC and BCD but cannot match ABCD.
    fn rarest(&self, field: u8, token: &str) -> Result<Option<List<'a>>> {
        let mut best: Option<List<'a>> = None;
        for gram in token.as_bytes().array_windows::<GRAM>() {
            let sought = key(field, *gram);
            let Ok(idx) = self
                .entries
                .binary_search_by(|e| e.iter().take(4).cmp(sought.iter()))
            else {
                return Ok(None);
            };
            let list = self.list(idx)?;
            if best.as_ref().is_none_or(|b| b.count > list.count) {
                best = Some(list);
            }
        }
        Ok(best)
    }

    /// Bound the space for matches before looking up terms in a shared memory budget.
    pub(crate) fn max_matches(&self, mask: u16, token: &str) -> Result<usize> {
        fields(mask).try_fold(0_usize, |total, bit| {
            let count = self
                .rarest(bit, token)?
                .map_or(0, |list| to_index(list.count));
            Ok(total.saturating_add(count).min(MAX_MATCHES))
        })
    }

    pub(crate) fn matches(
        &self,
        mask: u16,
        token: &str,
        reader: &mut TermReader<'_>,
    ) -> Result<Vec<(TermId, u16)>> {
        let mut found = Vec::new();
        for bit in fields(mask) {
            let Some(list) = self.rarest(bit, token)? else {
                continue;
            };
            list.visit(self.term_count, |id| {
                if span(reader.read_str(id)?, token).is_some() {
                    if found.len() >= MAX_MATCHES {
                        return Err(SiltError::InvalidQuery(
                            "too many ASCII substring matches, enter a longer fragment".to_owned(),
                        ));
                    }
                    found.push((id, 1_u16 << bit));
                }
                Ok(())
            })?;
        }
        // Score a term once with the combined weights of all matching fields.
        if mask.count_ones() > 1 {
            found.sort_unstable_by_key(|&(id, _)| id);
            found.dedup_by(|a, b| {
                if a.0 != b.0 {
                    return false;
                }
                b.1 |= a.1;
                true
            });
        }
        Ok(found)
    }
}

#[cfg(test)]
mod tests {
    use fst::Map;

    use super::*;

    #[test]
    fn empty_dictionary_and_term_length_boundary() -> Result<()> {
        let empty = encode([("abc", 1), ("abc123", 0), ("東京", 1)].into_iter())?;
        let dictionary = Dictionary::parse(&empty, 3)?;
        dictionary.verify(1)?;
        assert_eq!(dictionary.max_matches(1, "123")?, 0);

        let longest = "a".repeat(MAX_TERM_BYTES);
        let bytes = encode([(longest.as_str(), 1)].into_iter())?;
        let dictionary = Dictionary::parse(&bytes, 1)?;
        dictionary.verify(1)?;
        assert_eq!(dictionary.max_matches(1, "aaa")?, 1);
        let too_long = format!("{longest}0");
        assert!(encode([(too_long.as_str(), 1)].into_iter()).is_err());
        Ok(())
    }

    #[test]
    fn invalid_directories_and_lists_are_rejected() -> Result<()> {
        let valid = encode([("a000", 1), ("b000", 1), ("c001", 1)].into_iter())?;
        let verify = |data: &[u8]| Dictionary::parse(data, 3)?.verify(1);
        verify(&valid)?;
        for end in 0..valid.len() {
            assert!(verify(&valid[..end]).is_err(), "truncated at {end}");
        }
        assert!(Dictionary::parse(&u64::MAX.to_le_bytes(), 3).is_err());
        assert!(Dictionary::parse(&valid, 3)?.verify(2).is_err());
        // The two directory entries start at 8 and 24. The lists start at 40 and 42.
        for (offset, value) in [
            (8, 16),       // field ID out of range
            (9, 0xff),     // non-ASCII key
            (12, 0),       // empty list
            (16, 1),       // first offset is nonzero
            (27, b'0'),    // duplicate key
            (32, 1),       // truncated first list
            (32, u8::MAX), // second list outside the section
            (40, 3),       // ID outside the vocabulary
            (41, 0),       // duplicate ID
            (42, 0x80),    // incomplete varint
        ] {
            let mut changed = valid.clone();
            changed[offset] = value;
            assert!(
                verify(&changed).is_err(),
                "changed byte {offset} to {value}"
            );
        }
        let mut trailing = valid;
        trailing.push(0);
        assert!(verify(&trailing).is_err());
        Ok(())
    }

    #[test]
    fn broad_queries_fail_explicitly_instead_of_truncating_hits() -> Result<()> {
        let words: Vec<_> = (0..=MAX_MATCHES).map(|i| format!("a{i:05}xm5")).collect();
        let data = encode(words.iter().map(|s| (s.as_str(), 1)))?;
        let count = u32::try_from(words.len()).unwrap();
        let dict = Dictionary::parse(&data, count)?;
        let bytes = Map::from_iter(words.iter().zip(0_u64..))
            .unwrap()
            .into_fst()
            .into_inner();
        let map = Map::new(bytes.as_slice()).unwrap();
        let mut reader = TermReader::new(map.as_fst(), count)?;
        assert_eq!(dict.max_matches(1, "xm5")?, MAX_MATCHES);
        assert!(matches!(dict.matches(1, "xm5", &mut reader),
            Err(SiltError::InvalidQuery(msg)) if msg.contains("longer fragment")));
        assert_eq!(dict.matches(1, "00000xm5", &mut reader)?, [(TermId(0), 1)]);
        Ok(())
    }
}
