#![forbid(unsafe_code)]
//! Offline `.silt` v1 binary compiler using parallel tokenization and atomic file writes.

use std::collections::{BTreeMap, HashMap, HashSet};
use std::fs::{self, File};
use std::io::Write;
use std::path::Path;

use fst::MapBuilder;
use rayon::prelude::*;
use serde::{Deserialize, Serialize};
use silt_engine::format::{
    EXTERNAL_ID_COLUMN, FastFieldKind, FastFieldMeta, FileFooter, FileHeader, IndexMetadata,
    SectionKind, TermTableEntry, TextFieldMeta, TocEntry, align_up_8, compute_schema_hash, crc32c,
    field_length_column_name, quantize_max_score_q16,
};
use silt_engine::postings::{PostingInput, encode_posting_list};
use silt_engine::reference::{DEFAULT_BM25_B, DEFAULT_BM25_K1};
use silt_engine::text::tokenize_document;
use silt_engine::{ByteOffset, DocId, FieldId, HEADER_SIZE, SyntheticItem};

use crate::{BuildError, Result, SchemaConfig};

/// Single text field definition used during offline index compilation.
#[derive(Debug, Clone, PartialEq)]
pub struct BuildTextField {
    /// Zero-based field identifier (`0..16`).
    pub id: FieldId,
    /// Schema field name.
    pub name: String,
    /// Relative BM25F field weight.
    pub weight: f64,
}

/// Validated build-time schema for compiling `.silt` v1 snapshots.
#[derive(Debug, Clone, PartialEq)]
pub struct BuildSchema {
    /// Tokenizer preset identifier (e.g., `"ja_en_default"`).
    pub tokenizer_preset: String,
    /// BM25F `k1` parameter.
    pub bm25_k1: f64,
    /// BM25F `b` parameter.
    pub bm25_b: f64,
    /// Ordered text fields (`FieldId(0)..FieldId(n)`).
    pub text_fields: Vec<BuildTextField>,
}

impl BuildSchema {
    /// Converts a parsed [`SchemaConfig`] into a validated [`BuildSchema`].
    ///
    /// # Errors
    /// Returns [`BuildError::InvalidSchema`] if text fields exceed 16, contain duplicates,
    /// or have non-finite/negative weights.
    pub fn from_config(config: &SchemaConfig) -> Result<Self> {
        if config.fields.text.is_empty() || config.fields.text.len() > 16 {
            return Err(BuildError::InvalidSchema(format!(
                "fields.text must have between 1 and 16 entries (got {})",
                config.fields.text.len()
            )));
        }

        let mut text_fields = Vec::with_capacity(config.fields.text.len());
        let mut seen_names = HashSet::with_capacity(config.fields.text.len());

        for (idx, tf) in config.fields.text.iter().enumerate() {
            let weight = f64::from(tf.weight);
            if !weight.is_finite() || weight < 0.0 {
                return Err(BuildError::InvalidSchema(format!(
                    "invalid weight for text field `{}`",
                    tf.name
                )));
            }
            if !seen_names.insert(tf.name.as_str()) {
                return Err(BuildError::InvalidSchema(format!(
                    "duplicate text field `{}`",
                    tf.name
                )));
            }
            let id_u16 = u16::try_from(idx).map_err(|_| {
                BuildError::InvalidSchema("text field index exceeds u16".to_owned())
            })?;
            text_fields.push(BuildTextField {
                id: FieldId(id_u16),
                name: tf.name.clone(),
                weight,
            });
        }

        Ok(Self {
            tokenizer_preset: config.tokenizer.preset.clone(),
            bm25_k1: DEFAULT_BM25_K1,
            bm25_b: DEFAULT_BM25_B,
            text_fields,
        })
    }

    /// Returns the default EC catalog build schema matching [`SyntheticItem`] and
    /// [`silt_engine::ReferenceSchema::default_ec_catalog`].
    #[must_use]
    pub fn default_ec_catalog() -> Self {
        Self {
            tokenizer_preset: "ja_en_default".to_owned(),
            bm25_k1: DEFAULT_BM25_K1,
            bm25_b: DEFAULT_BM25_B,
            text_fields: vec![
                BuildTextField {
                    id: FieldId(0),
                    name: "title".to_owned(),
                    weight: 3.0,
                },
                BuildTextField {
                    id: FieldId(1),
                    name: "brand_name".to_owned(),
                    weight: 2.0,
                },
                BuildTextField {
                    id: FieldId(2),
                    name: "description".to_owned(),
                    weight: 1.0,
                },
            ],
        }
    }
}

/// Input document fed into the offline `.silt` builder.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct BuildDocument {
    /// External primary key from the source system.
    pub external_id: i64,
    /// Raw text values aligned positionally with [`BuildSchema::text_fields`].
    pub text_fields: Vec<String>,
}

impl BuildDocument {
    /// Converts a [`SyntheticItem`] into a [`BuildDocument`] matching
    /// [`BuildSchema::default_ec_catalog`].
    #[must_use]
    pub fn from_synthetic(item: &SyntheticItem) -> Self {
        Self {
            external_id: item.external_id,
            text_fields: vec![
                item.title.clone(),
                item.brand_name.clone(),
                item.description.clone(),
            ],
        }
    }
}

/// Summary statistics returned after compiling a `.silt` snapshot.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub struct BuildStats {
    /// Total indexed documents.
    pub doc_count: u32,
    /// Total unique normalized vocabulary terms.
    pub term_count: u32,
    /// Total written `.silt` file size in bytes.
    pub file_bytes: u64,
}

/// Intermediate per-document tokenized representation produced in parallel.
struct TokenizedDoc {
    external_id: i64,
    field_lengths: Vec<u32>,
    /// `term -> (field_mask, per_field_tfs in field order)`
    term_postings: Vec<(String, u16, Vec<u32>)>,
}

/// Compiles `documents` into an in-memory `.silt` v1 binary image.
///
/// # Errors
/// Returns [`BuildError`] if schema/document invariants fail or encoding fails.
pub fn build_to_bytes(
    schema: &BuildSchema,
    documents: &[BuildDocument],
) -> Result<(Vec<u8>, BuildStats)> {
    if schema.text_fields.is_empty() || schema.text_fields.len() > 16 {
        return Err(BuildError::InvalidSchema(
            "BuildSchema must define 1..=16 text fields".to_owned(),
        ));
    }

    let doc_count = u32::try_from(documents.len())
        .map_err(|_| BuildError::InvalidSchema("document count exceeds u32::MAX".to_owned()))?;
    let field_count = schema.text_fields.len();

    // 1. Parallel tokenization preserving deterministic DocId order.
    let tokenized: Vec<TokenizedDoc> = documents
        .par_iter()
        .map(|doc| tokenize_doc(doc, field_count))
        .collect();

    // 2. Compute average field lengths and assemble FastFields columnar payload.
    let mut field_len_totals = vec![0_u64; field_count];
    for tdoc in &tokenized {
        for (idx, &len) in tdoc.field_lengths.iter().enumerate() {
            if let Some(slot) = field_len_totals.get_mut(idx) {
                *slot = slot.saturating_add(u64::from(len));
            }
        }
    }

    let doc_count_f64 = f64::from(doc_count).max(1.0);
    let mut text_field_metas = Vec::with_capacity(field_count);
    for (idx, tf) in schema.text_fields.iter().enumerate() {
        let total = field_len_totals.get(idx).copied().unwrap_or(0);
        let avg_length = u64_to_f64(total) / doc_count_f64;
        text_field_metas.push(TextFieldMeta {
            id: tf.id,
            name: tf.name.clone(),
            weight: tf.weight,
            avg_length,
        });
    }

    let (fast_fields_bytes, fast_field_metas) = encode_fast_fields(schema, &tokenized)?;

    // 3. Build lexicographically ordered inverted lists with exact BM25F scores.
    let mut inverted: BTreeMap<String, Vec<(DocId, u16, Vec<u32>)>> = BTreeMap::new();
    for (idx, tdoc) in tokenized.iter().enumerate() {
        let doc_id = DocId(u32::try_from(idx).unwrap_or(u32::MAX));
        for (term, mask, tfs) in &tdoc.term_postings {
            inverted
                .entry(term.clone())
                .or_default()
                .push((doc_id, *mask, tfs.clone()));
        }
    }

    let term_count = u32::try_from(inverted.len())
        .map_err(|_| BuildError::InvalidSchema("vocabulary exceeds u32::MAX".to_owned()))?;

    let (vocab_bytes, term_table_bytes, postings_bytes) =
        encode_vocab_and_postings(schema, &text_field_metas, &tokenized, inverted, doc_count)?;

    // 4. Encode canonical Metadata JSON + 128-bit schema fingerprint.
    let metadata = IndexMetadata {
        tokenizer_preset: schema.tokenizer_preset.clone(),
        bm25_k1: schema.bm25_k1,
        bm25_b: schema.bm25_b,
        text_fields: text_field_metas,
        fast_fields: fast_field_metas,
    };
    let metadata_bytes = serde_json::to_vec(&metadata)?;
    let schema_hash = compute_schema_hash(&metadata_bytes);

    // 5. Assemble final 8-byte aligned binary file image.
    let buf = assemble_file_image(
        doc_count,
        term_count,
        schema_hash,
        &metadata_bytes,
        &vocab_bytes,
        &term_table_bytes,
        &postings_bytes,
        &fast_fields_bytes,
    )?;

    let file_bytes = u64::try_from(buf.len()).unwrap_or(u64::MAX);
    Ok((
        buf,
        BuildStats {
            doc_count,
            term_count,
            file_bytes,
        },
    ))
}

/// Compiles `documents` and writes the resulting `.silt` file atomically to `out_path`.
///
/// # Errors
/// Returns [`BuildError`] if compilation or filesystem I/O fails.
pub fn build_to_file(
    schema: &BuildSchema,
    documents: &[BuildDocument],
    out_path: impl AsRef<Path>,
) -> Result<BuildStats> {
    let (bytes, stats) = build_to_bytes(schema, documents)?;
    write_file_atomically(out_path.as_ref(), &bytes)?;
    Ok(stats)
}

fn tokenize_doc(doc: &BuildDocument, field_count: usize) -> TokenizedDoc {
    let mut field_lengths = vec![0_u32; field_count];
    // term -> Vec<(field_idx, tf)>
    let mut per_term: HashMap<String, (u16, Vec<(usize, u32)>)> = HashMap::new();

    for (field_idx, raw) in doc.text_fields.iter().take(field_count).enumerate() {
        let tokens = tokenize_document(raw);
        let len = u32::try_from(tokens.len()).unwrap_or(u32::MAX);
        if let Some(slot) = field_lengths.get_mut(field_idx) {
            *slot = len;
        }

        let mut tf_map: HashMap<String, u32> = HashMap::new();
        for tok in tokens {
            let entry = tf_map.entry(tok).or_insert(0);
            *entry = entry.saturating_add(1);
        }

        let bit = 1_u16
            .checked_shl(u32::try_from(field_idx).unwrap_or(0))
            .unwrap_or(0);
        for (term, tf) in tf_map {
            let entry = per_term.entry(term).or_insert_with(|| (0, Vec::new()));
            entry.0 |= bit;
            entry.1.push((field_idx, tf));
        }
    }

    let mut term_postings = Vec::with_capacity(per_term.len());
    for (term, (mask, mut pairs)) in per_term {
        pairs.sort_by_key(|&(field_idx, _)| field_idx);
        let tfs: Vec<u32> = pairs.into_iter().map(|(_, tf)| tf).collect();
        term_postings.push((term, mask, tfs));
    }

    TokenizedDoc {
        external_id: doc.external_id,
        field_lengths,
        term_postings,
    }
}

fn encode_fast_fields(
    schema: &BuildSchema,
    tokenized: &[TokenizedDoc],
) -> Result<(Vec<u8>, Vec<FastFieldMeta>)> {
    let mut bytes = Vec::new();
    let mut metas = Vec::with_capacity(schema.text_fields.len().saturating_add(1));

    // __external_id (i64)
    let ext_offset = pad_to_8(&mut bytes)?;
    for tdoc in tokenized {
        bytes.extend_from_slice(&tdoc.external_id.to_le_bytes());
    }
    let ext_len = u64::try_from(bytes.len())
        .unwrap_or(0)
        .saturating_sub(ext_offset.as_u64());
    metas.push(FastFieldMeta {
        name: EXTERNAL_ID_COLUMN.to_owned(),
        kind: FastFieldKind::I64,
        offset: ext_offset,
        len: ext_len,
    });

    // Per-text-field document token lengths (__dl_<field_id>, u32)
    for (field_idx, tf) in schema.text_fields.iter().enumerate() {
        let dl_offset = pad_to_8(&mut bytes)?;
        for tdoc in tokenized {
            let len = tdoc.field_lengths.get(field_idx).copied().unwrap_or(0);
            bytes.extend_from_slice(&len.to_le_bytes());
        }
        let dl_len = u64::try_from(bytes.len())
            .unwrap_or(0)
            .saturating_sub(dl_offset.as_u64());
        metas.push(FastFieldMeta {
            name: field_length_column_name(tf.id),
            kind: FastFieldKind::U32,
            offset: dl_offset,
            len: dl_len,
        });
    }

    Ok((bytes, metas))
}

fn encode_vocab_and_postings(
    schema: &BuildSchema,
    text_field_metas: &[TextFieldMeta],
    tokenized: &[TokenizedDoc],
    inverted: BTreeMap<String, Vec<(DocId, u16, Vec<u32>)>>,
    doc_count: u32,
) -> Result<(Vec<u8>, Vec<u8>, Vec<u8>)> {
    let mut fst_builder = MapBuilder::memory();
    let mut term_table_bytes = Vec::with_capacity(inverted.len().saturating_mul(24));
    let mut postings_bytes = Vec::new();

    let n = f64::from(doc_count);
    let k1 = schema.bm25_k1;
    let b = schema.bm25_b;

    for (term_idx, (term, raw_postings)) in inverted.into_iter().enumerate() {
        let term_id_u64 = u64::try_from(term_idx)
            .map_err(|_| BuildError::InvalidSchema("TermId exceeds u64".to_owned()))?;
        fst_builder.insert(term.as_bytes(), term_id_u64)?;

        let df = u32::try_from(raw_postings.len())
            .map_err(|_| BuildError::InvalidSchema("posting df exceeds u32".to_owned()))?;
        let df_f64 = f64::from(df);
        let idf = ((n - df_f64 + 0.5) / (df_f64 + 0.5)).ln_1p();

        let mut inputs = Vec::with_capacity(raw_postings.len());
        for (doc_id, field_mask, field_tfs) in raw_postings {
            let score = compute_posting_bm25f(
                tokenized,
                text_field_metas,
                doc_id,
                field_mask,
                &field_tfs,
                idf,
                k1,
                b,
            );
            inputs.push(PostingInput {
                doc_id,
                field_mask,
                field_tfs,
                score,
            });
        }

        let posting_offset =
            ByteOffset(u64::try_from(postings_bytes.len()).map_err(|_| {
                BuildError::InvalidSchema("postings section exceeds u64".to_owned())
            })?);
        let (encoded, block_count, max_score) = encode_posting_list(&inputs)?;
        let posting_len = u32::try_from(encoded.len()).map_err(|_| {
            BuildError::InvalidSchema("single term posting list exceeds u32".to_owned())
        })?;
        postings_bytes.extend_from_slice(&encoded);

        let entry = TermTableEntry {
            df,
            posting_len,
            posting_offset,
            max_score_q16: quantize_max_score_q16(max_score),
            reserved: 0,
            block_count,
        };
        term_table_bytes.extend_from_slice(&entry.encode());
    }

    let vocab_bytes = fst_builder.into_inner()?;
    Ok((vocab_bytes, term_table_bytes, postings_bytes))
}

#[expect(
    clippy::too_many_arguments,
    reason = "exact BM25F scoring requires corpus stats and field descriptors for max_block_score calculation"
)]
fn compute_posting_bm25f(
    tokenized: &[TokenizedDoc],
    text_field_metas: &[TextFieldMeta],
    doc_id: DocId,
    field_mask: u16,
    field_tfs: &[u32],
    idf: f64,
    k1: f64,
    b: f64,
) -> f64 {
    let Some(tdoc) = tokenized.get(doc_id.as_usize()) else {
        return 0.0;
    };

    let mut weighted_tf = 0.0_f64;
    let mut remaining = field_mask;
    let mut tf_idx = 0_usize;

    while remaining != 0 {
        let bit = usize::try_from(remaining.trailing_zeros()).unwrap_or(0);
        remaining &= remaining.saturating_sub(1);
        let tf = field_tfs.get(tf_idx).copied().unwrap_or(0);
        tf_idx = tf_idx.saturating_add(1);

        if let Some(meta) = text_field_metas.get(bit)
            && meta.avg_length > 0.0
        {
            let dl = f64::from(tdoc.field_lengths.get(bit).copied().unwrap_or(0));
            let norm = b.mul_add(dl / meta.avg_length, 1.0 - b);
            if norm > 0.0 {
                weighted_tf += meta.weight * f64::from(tf) / norm;
            }
        }
    }

    if weighted_tf <= 0.0 {
        return 0.0;
    }
    idf * (weighted_tf * (k1 + 1.0)) / (weighted_tf + k1)
}

#[expect(
    clippy::too_many_arguments,
    reason = "assembling the v1 file image takes each already-encoded section slice directly"
)]
fn assemble_file_image(
    doc_count: u32,
    term_count: u32,
    schema_hash: [u8; 16],
    metadata_bytes: &[u8],
    vocab_bytes: &[u8],
    term_table_bytes: &[u8],
    postings_bytes: &[u8],
    fast_fields_bytes: &[u8],
) -> Result<Vec<u8>> {
    let mut buf = vec![0_u8; HEADER_SIZE];
    let mut toc = Vec::with_capacity(6);

    append_section(&mut buf, &mut toc, SectionKind::Metadata, metadata_bytes)?;
    append_section(&mut buf, &mut toc, SectionKind::Vocabulary, vocab_bytes)?;
    append_section(&mut buf, &mut toc, SectionKind::TermTable, term_table_bytes)?;
    append_section(&mut buf, &mut toc, SectionKind::Postings, postings_bytes)?;
    append_section(&mut buf, &mut toc, SectionKind::RoaringFacets, &[])?;
    append_section(
        &mut buf,
        &mut toc,
        SectionKind::FastFields,
        fast_fields_bytes,
    )?;

    let toc_offset = pad_to_8(&mut buf)?;
    for entry in &toc {
        buf.extend_from_slice(&entry.encode());
    }
    let toc_len = u64::try_from(buf.len())
        .unwrap_or(0)
        .saturating_sub(toc_offset.as_u64());

    let header = FileHeader::new_v1(doc_count, term_count, toc_offset, toc_len, schema_hash);
    if let Some(dest) = buf.get_mut(0..HEADER_SIZE) {
        dest.copy_from_slice(&header.encode());
    }

    let payload_crc32c = crc32c(&buf);
    let footer = FileFooter {
        payload_crc32c,
        toc_offset,
    };
    buf.extend_from_slice(&footer.encode());

    Ok(buf)
}

fn append_section(
    buf: &mut Vec<u8>,
    toc: &mut Vec<TocEntry>,
    kind: SectionKind,
    payload: &[u8],
) -> Result<()> {
    let offset = pad_to_8(buf)?;
    buf.extend_from_slice(payload);
    let len = u64::try_from(payload.len())
        .map_err(|_| BuildError::InvalidSchema("section length exceeds u64".to_owned()))?;
    toc.push(TocEntry {
        kind,
        crc32c: crc32c(payload),
        offset,
        len,
    });
    Ok(())
}

fn pad_to_8(buf: &mut Vec<u8>) -> Result<ByteOffset> {
    let cur = u64::try_from(buf.len())
        .map_err(|_| BuildError::InvalidSchema("buffer length exceeds u64".to_owned()))?;
    let aligned = align_up_8(cur)
        .ok_or_else(|| BuildError::InvalidSchema("8-byte alignment overflow".to_owned()))?;
    let pad = usize::try_from(aligned.saturating_sub(cur)).unwrap_or(0);
    if pad > 0 {
        buf.resize(buf.len().saturating_add(pad), 0);
    }
    Ok(ByteOffset(aligned))
}

fn write_file_atomically(dest: &Path, bytes: &[u8]) -> Result<()> {
    if let Some(parent) = dest.parent()
        && !parent.as_os_str().is_empty()
    {
        fs::create_dir_all(parent)?;
    }

    let pid = std::process::id();
    let file_name = dest
        .file_name()
        .and_then(|n| n.to_str())
        .unwrap_or("index.silt");
    let tmp_path = dest.with_file_name(format!(".{file_name}.tmp.{pid}"));

    {
        let mut file = File::create(&tmp_path)?;
        file.write_all(bytes)?;
        file.sync_all()?;
    }

    fs::rename(&tmp_path, dest)?;
    Ok(())
}

fn u64_to_f64(value: u64) -> f64 {
    u32::try_from(value).map_or_else(
        |_| {
            #[expect(
                clippy::cast_precision_loss,
                reason = "average field length denominator tolerates f64 rounding above 2^32"
            )]
            let v = value as f64;
            v
        },
        f64::from,
    )
}
