#![forbid(unsafe_code)]
//! Writes stored documents as plain JSON or as LZ4 blocks with a shared dictionary.

use std::collections::BTreeMap;

use rayon::prelude::*;
use silt_engine::format::{SectionKind, write_varint};
use silt_engine::stored::{
    MAX_COMPRESSED_BLOCK_LEN, STORED_BLOCK_ENTRY_SIZE, STORED_BLOCKS_HEADER_SIZE,
};

use crate::{BuildError, Result};

/// JSON bytes per block. Larger blocks compress better, but every fetched
/// document pays for decoding the whole block.
const BLOCK_LEN: usize = 1536;

/// Longest shared dictionary worth storing: longer ones no longer shrink real catalogs.
const MAX_DICTIONARY_LEN: usize = 16 * 1024;

/// The dictionary may take at most one part in this many of the JSON it helps compress.
const DICTIONARY_SHARE: usize = 32;

/// JSON objects of all documents, back to back.
#[derive(Debug, Default)]
pub(super) struct StoredJson {
    /// Exclusive end offset of each document in `json`.
    ends: Vec<usize>,
    json: Vec<u8>,
}

/// Consecutive documents encoded together.
struct Block {
    first_doc: u32,
    raw_len: u32,
    bytes: Vec<u8>,
}

fn too_large(what: &str) -> BuildError {
    BuildError::InvalidSchema(format!("stored documents: {what} is too large"))
}

impl StoredJson {
    pub(super) fn push(&mut self, fields: &BTreeMap<String, serde_json::Value>) -> Result<()> {
        serde_json::to_writer(&mut self.json, fields)?;
        self.ends.push(self.json.len());
        Ok(())
    }

    fn document(&self, doc: usize) -> &[u8] {
        let start = doc
            .checked_sub(1)
            .and_then(|previous| self.ends.get(previous))
            .copied()
            .unwrap_or(0);
        let end = self.ends.get(doc).copied().unwrap_or(start);
        self.json.get(start..end).unwrap_or(&[])
    }

    /// Encodes the stored documents section in the requested form.
    pub(super) fn encode(self, compress: bool) -> Result<(SectionKind, Vec<u8>)> {
        if compress {
            Ok((SectionKind::CompressedStoredDocs, self.encode_compressed()?))
        } else {
            Ok((SectionKind::StoredDocs, self.encode_plain()?))
        }
    }

    /// Encodes the `StoredDocs` section: `(doc_count + 1)` offsets, then the JSON objects.
    fn encode_plain(&self) -> Result<Vec<u8>> {
        let table_len = self.ends.len().saturating_add(1).saturating_mul(8);
        let mut out = Vec::with_capacity(table_len.saturating_add(self.json.len()));
        out.extend_from_slice(&0_u64.to_le_bytes());
        for &end in &self.ends {
            let end = u64::try_from(end).map_err(|_| too_large("payload"))?;
            out.extend_from_slice(&end.to_le_bytes());
        }
        out.extend_from_slice(&self.json);
        Ok(out)
    }

    /// Encodes the `CompressedStoredDocs` section: header, block table, dictionary, and blocks.
    fn encode_compressed(&self) -> Result<Vec<u8>> {
        let dictionary = self.sample_dictionary();
        let blocks = self
            .block_ranges()
            .into_par_iter()
            .map(|(first, end)| self.encode_block(first, end, &dictionary))
            .collect::<Result<Vec<Block>>>()?;

        let table_len = blocks.len().saturating_mul(STORED_BLOCK_ENTRY_SIZE);
        let payload_len = blocks
            .iter()
            .map(|block| block.bytes.len())
            .fold(0_usize, usize::saturating_add);
        let mut out = Vec::with_capacity(
            STORED_BLOCKS_HEADER_SIZE
                .saturating_add(table_len)
                .saturating_add(dictionary.len())
                .saturating_add(payload_len),
        );
        let block_count = u32::try_from(blocks.len()).map_err(|_| too_large("block table"))?;
        let dictionary_len =
            u32::try_from(dictionary.len()).map_err(|_| too_large("dictionary"))?;
        out.extend_from_slice(&block_count.to_le_bytes());
        out.extend_from_slice(&dictionary_len.to_le_bytes());
        let mut payload_end = 0_u64;
        for block in &blocks {
            payload_end = u64::try_from(block.bytes.len())
                .ok()
                .and_then(|len| payload_end.checked_add(len))
                .ok_or_else(|| too_large("payload"))?;
            out.extend_from_slice(&block.first_doc.to_le_bytes());
            out.extend_from_slice(&block.raw_len.to_le_bytes());
            out.extend_from_slice(&payload_end.to_le_bytes());
        }
        out.extend_from_slice(&dictionary);
        for block in &blocks {
            out.extend_from_slice(&block.bytes);
        }
        Ok(out)
    }

    /// Splits the documents into `first..end` runs of at most [`BLOCK_LEN`] JSON bytes. A longer
    /// document gets a block of its own, so it never slows down its neighbours.
    fn block_ranges(&self) -> Vec<(usize, usize)> {
        let mut ranges = Vec::new();
        let (mut first, mut start, mut previous) = (0_usize, 0_usize, 0_usize);
        for (doc, &end) in self.ends.iter().enumerate() {
            if doc > first && end.saturating_sub(start) > BLOCK_LEN {
                ranges.push((first, doc));
                (first, start) = (doc, previous);
            }
            previous = end;
        }
        if first < self.ends.len() {
            ranges.push((first, self.ends.len()));
        }
        ranges
    }

    /// Concatenates evenly spaced documents, so every block can refer to typical field names and
    /// values without repeating them.
    fn sample_dictionary(&self) -> Vec<u8> {
        let budget = MAX_DICTIONARY_LEN.min(self.json.len() / DICTIONARY_SHARE);
        let average = self
            .json
            .len()
            .checked_div(self.ends.len())
            .unwrap_or(0)
            .max(1);
        let samples = budget.checked_div(average).unwrap_or(0).max(1);
        let step = self.ends.len().checked_div(samples).unwrap_or(0).max(1);
        let mut dictionary = Vec::with_capacity(budget);
        for doc in (0..self.ends.len()).step_by(step) {
            let room = budget.saturating_sub(dictionary.len());
            if room == 0 {
                break;
            }
            let document = self.document(doc);
            dictionary.extend_from_slice(document.get(..room).unwrap_or(document));
        }
        dictionary
    }

    fn encode_block(&self, first: usize, end: usize, dictionary: &[u8]) -> Result<Block> {
        let mut raw = Vec::with_capacity(BLOCK_LEN.saturating_mul(2));
        for doc in first..end {
            let len = u32::try_from(self.document(doc).len()).map_err(|_| too_large("document"))?;
            write_varint(len, &mut raw);
        }
        for doc in first..end {
            raw.extend_from_slice(self.document(doc));
        }
        let raw_len = u32::try_from(raw.len()).map_err(|_| too_large("block"))?;
        // Equal lengths mark a block that is stored as it is.
        let bytes = if raw.len() > MAX_COMPRESSED_BLOCK_LEN {
            raw
        } else {
            let compressed = lz4_flex::block::compress_with_dict(&raw, dictionary);
            if compressed.len() < raw.len() {
                compressed
            } else {
                raw
            }
        };
        Ok(Block {
            first_doc: u32::try_from(first).map_err(|_| too_large("document count"))?,
            raw_len,
            bytes,
        })
    }
}
