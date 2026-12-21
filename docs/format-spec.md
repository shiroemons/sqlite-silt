# `.silt` Binary Format Specification (v1)

## General Conventions
- **Endianness**: Little-Endian (`le`) for all multi-byte integers and IEEE-754 floats.
- **Portability**: Strictly architecture-independent (indexes built on macOS ARM64 run identically on Linux x86_64/ARM64).
- **Alignment**: Every section starts at an **8-byte aligned** file offset (zero-padded).
- **Integrity**: Header CRC32C + Footer CRC32C covering the entire payload.
- **Strict Bounds**: All offsets and lengths MUST be validated against `file_len` on open.

## File Layout

| Offset | Section | Description |
| :--- | :--- | :--- |
| `0x0000` | **Header (64 bytes)** | Magic, version, flags, doc_count, term_count, toc_offset, header_crc32c |
| aligned | **Metadata & Schema** | Canonical JSON schema, field definitions, avg field lengths, optional `facet_dictionaries` (string facets), optional `stored_fields`, default rules/synonyms |
| aligned | **Vocabulary (FST)** | `fst::Map` mapping normalized UTF-8 term -> `u64` `TermId` |
| aligned | **Term Table** | Fixed-size array indexed by `TermId(u32)`: `(df, posting_offset, posting_len, max_score_q16)` |
| aligned | **Postings Section** | 128-doc blocks: block header `(last_doc_id, max_tf, max_block_score, byte_len)` + delta/bitpacked `(doc_id_delta, tf, field_mask)` |
| aligned | **Roaring Facet Store** | Directory `(field_id, value_key) -> (offset, len)` + serialized portable Roaring Bitmaps (integer facets, dictionary-encoded string facets, and multi-value array facets) |
| aligned | **Fast Fields (Columnar)** | Fixed-width dense arrays indexed by internal `DocId(0..doc_count)`: `external_id: i64`, numeric/enum attributes |
| aligned | **StoredDocs (Optional, Kind `7`)** | Omitted unless `store = true` or `fields.stored` is configured. Contains `(doc_count + 1) * 8` LE `u64` byte offsets into concatenated compact UTF-8 JSON payloads (one object per `DocId`) |
| aligned | **TOC** | Section directory table listing `(section_kind, offset, len, crc32c)` |
| EOF-16 | **Footer (16 bytes)** | `payload_crc32c: u32`, `toc_offset: u64`, `magic_end: [u8; 4]` (`"TLIS"`) |

## Header Layout (64 bytes)
- `0..8`: Magic bytes = `b"SILTIDX\0"`
- `8..10`: `format_major: u16` (`1`)
- `10..12`: `format_minor: u16` (`0`)
- `12..16`: `flags: u32` (reserved, must be `0` in v1)
- `16..20`: `doc_count: u32` (internal `DocId` is `0..doc_count`)
- `20..24`: `term_count: u32`
- `24..32`: `toc_offset: u64`
- `32..40`: `toc_len: u64`
- `40..56`: `schema_hash: [u8; 16]`
- `56..60`: `reserved: u32` (`0`)
- `60..64`: `header_crc32c: u32` (CRC32C of bytes `0..60`)

## Invariants Verified on `Index::open`
1. `file_len >= 80` (Header + Footer).
2. Header magic == `b"SILTIDX\0"` and Footer magic == `b"TLIS"`.
3. `format_major == 1` (reject unsupported major versions cleanly).
4. `header_crc32c` matches bytes `0..60`.
5. Every TOC section `(offset, len)` is 8-byte aligned and `offset.checked_add(len) <= Some(file_len - 16)`.
6. Fast Field array byte lengths strictly equal `doc_count * element_size`.
7. When `StoredDocs` (section kind `7`) is present, its offset table has exactly `doc_count + 1` monotonically non-decreasing `u64` entries bounded by the payload byte length, and every document slice is validated on read.
8. Full payload checksum verification is run in `silt inspect --verify` (and optional strict mode on open).
