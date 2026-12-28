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
| aligned | **Metadata & Schema** | Canonical JSON schema, field definitions, avg field lengths, optional `facet_dictionaries` (string facets), optional `hierarchical_facets` (`name`, `attributes`, `separator`), optional `stored_fields`, default rules/synonyms, optional `search_defaults` (values for what queries leave out, by the names of the query JSON) |
| aligned | **Vocabulary (FST)** | `fst::Map` mapping normalized UTF-8 term -> `u64` `TermId`. Ids are `0..term_count` in ascending byte order of the terms, so every prefix covers one contiguous id range. Terms include a [common form](query-spec.md#words-that-are-written-differently-spacing) of words that are written with other characters; these have postings and positions, but do not count in `__dl_<field_id>` |
| aligned | **Term Table** | Either 24-byte records (kind `3`) or [compact records](#compact-tables) (kind `12`) indexed by `TermId(u32)`. Terms with identical posting lists may reference the same range |
| aligned | **Postings Section** | 128-doc blocks: block header `(last_doc_id, max_tf, max_block_score, byte_len)` + delta/bitpacked `(doc_id_delta, tf, field_mask)` |
| aligned | **Roaring Facet Store** | Directory `(field_id, value_key) -> (offset, len)` + serialized portable Roaring Bitmaps (integer facets, dictionary-encoded string facets, and multi-value array facets) |
| aligned | **Fast Fields (Columnar)** | Fixed-width arrays indexed by internal `DocId(0..doc_count)`, using the declared width (kind `6`) or [compact integer widths](#compact-tables) (kind `13`). Columns include `__external_id: i64`, field lengths `__dl_<field_id>: u32`, optional geo columns `__geo_lat: f64` / `__geo_lng: f64` (`NaN` when absent), and user numeric attributes |
| aligned | **StoredDocs (Optional, Kind `7`)** | Stored fields of indexes built with `compress_stored = false`, `silt build --no-compress-stored`, or v0.7.1 and older. Contains `(doc_count + 1) * 8` LE `u64` byte offsets into concatenated compact UTF-8 JSON payloads (one object per `DocId`) |
| aligned | **Positions (Optional, Kind `8`)** | Omitted unless `store_positions = true` or `silt build --positions` is enabled. Contains `(term_count + 1) * 8` LE `u64` byte offsets into per-`TermId` bitpacked `(doc_id_deltas, field_ids, pos_counts_minus_one, pos_deltas)` streams for exact phrase matching |
| aligned | **KanaInfix (Optional, Kind `9`)** | Written by default when the vocabulary contains kana compounds, ASCII words, or kanji compounds with an inner part to match; omitted when all three are off (`kana_infix = false` / `silt build --no-kana-infix`, `ascii_infix = false` / `silt build --no-ascii-infix`, and `kanji_infix = false` / `silt build --no-kanji-infix`). Contains `fst_len: u64`, an `fst::Map` of `fst_len` bytes mapping keys to byte offsets, then the term lists those offsets point into: LEB128 `count` (`>= 1`) followed by `count` LEB128 values (first `TermId` absolute, later ones strictly positive deltas) |
| aligned | **CompressedStoredDocs (Optional, Kind `10`)** | Default form of stored fields, written instead of `StoredDocs`; omitted unless `store = true` or `fields.stored` is configured. Contains `block_count: u32`, `dictionary_len: u32`, `block_count` entries of 16 bytes `(first_doc: u32, raw_len: u32, payload_end: u64)`, a dictionary of `dictionary_len` bytes shared by all blocks, then the blocks. `payload_end` is the exclusive end of the block, counted from the end of the dictionary. Each block is a raw LZ4 block that decodes to `raw_len` bytes: one LEB128 JSON length per document, then the compact JSON objects. A block stored in exactly `raw_len` bytes is not compressed |
| aligned | **AsciiSubstring (Optional, Kind `11`)** | Present exactly when a text field has `ascii_substring = true`. Contains a little-endian `u64` key count, 16 bytes per key, then delta-encoded lists of vocabulary term IDs. |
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
6. Fast Field array byte lengths strictly equal `doc_count * stored_width`. Only kind `13` permits a smaller integer width than the declared type.
7. The `StoredDocs` offset table has `doc_count + 1` entries. The `Positions` table has `term_count + 1`. Each table starts at zero and contains non-decreasing little-endian `u64` offsets through the exact end of its payload. Both sections are optional. Without `Positions`, phrase queries use the fallback path.
8. Opening checks table sizes and payload bounds in constant time. Reads check the requested slices. In addition to the payload and section checksums, `silt inspect --verify` and `Index::verify_payload` check every offset in both tables. For compressed documents they decode each block once and verify that the document lengths cover it exactly.
9. When `KanaInfix` (section kind `9`) is present, the section is at least 8 bytes long. To keep opening O(1), its CRC32C is verified once on first use, and FST offsets, list lengths, and `TermId` bounds are checked on every read. A kana key is a proper suffix (3+ characters) of an all-kana term. An ASCII key covers the proper suffixes of ASCII terms (up to 31 characters) that start with it, where a suffix must start with 4 letters, or with a `-` or `_` in front of 2 or more characters with a letter among them (`-hdr` of `4k-hdr`): it is the shortest head of 4+ characters that at most 128 suffixes share, or a whole suffix followed by `NUL` when more terms than that end with it, or when it is shorter than 4 characters (`-tv`). Kanji keys follow the same rule for the proper suffixes (3+ characters) of all-kanji terms (up to 64 characters) that do not start with `々`, with a shortest head of 3 characters. No ASCII or kanji key is a prefix of another. Readers compare the token with the terms of a key that is shorter than the token. The metadata field `infix_scripts` (`{"kana": bool, "ascii": bool, "kanji": bool}`) names the scripts in the section. It is omitted for kana only, and `kanji` is omitted when `false`. Readers v0.7.0 to v0.8.0 ignore the field and the ASCII keys, readers up to v0.17.0 ignore the kanji keys, and readers up to v0.22.0 ignore the keys that start with `-` or `_`. Suffixes are never stored as vocabulary terms, so `df`, postings, and field lengths are identical with and without the section. Readers up to v0.6.0 reject indexes containing it as an unknown section kind; turn off `kana_infix`, `ascii_infix`, and `kanji_infix` when such readers must open the file. Indexes whose vocabulary has nothing to match inside never contain the section.
10. Optional geographic coordinates are stored as reserved `F64` Fast Field columns `__geo_lat` and `__geo_lng` (`f64::NAN` for documents without coordinates), preserving 100% `.silt` v1 backward compatibility without changing the header or section layout.
11. Full payload checksum verification is run in `silt inspect --verify` (and optional strict mode on open).
12. When `CompressedStoredDocs` (section kind `10`) is present, `StoredDocs` (section kind `7`) is not. Opening checks in constant time that the block table and the dictionary (at most 64 KiB) fit, that the first block starts at `DocId` `0`, and that the last block ends with the section. Block order, bounds, and document lengths are checked on read, and a compressed block may decode to at most 1 MiB, so corrupt data cannot trigger large allocations; longer blocks are stored uncompressed. Readers up to v0.7.1 reject indexes containing it as an unknown section kind; build with `compress_stored = false` (or `silt build --no-compress-stored`) when such readers must open the file.

---

## Compact tables

`silt build --compact` or top-level `compact = true` lets the builder choose the representation of each table independently. The default is off. An index has exactly one of kinds `3` and `12`, and exactly one of kinds `6` and `13`. Readers through v0.25.0 reject the new kinds. The vocabulary, posting blocks, positions, score bounds, and document order are unchanged.

### CompactTermTable (kind `12`)

The first `8 * term_count` bytes contain one slot per term in vocabulary order. The rest consists of at most `term_count` records of 16 bytes each. Open checks these lengths without scanning the terms.

| Byte range in a slot | Direct entry | Extended entry |
| --- | --- | --- |
| 0–3 | Byte offset in Postings, `u32` | Zero-based record number in the trailing table, `u32` |
| 4 | Document frequency, `1..=255` | Zero |
| 5 | Posting length in bytes, `u8` | Zero |
| 6–7 | `max_score_q16`, `u16` | Same |

When any direct field overflows, the trailing record stores `df: u32`, `posting_len: u32`, `posting_offset: u64` in that order. Each posting block except the last covers exactly 128 documents, so the block count is `ceil(df / 128)`. The reserved field is zero. Reads check the record index, document frequency, space for block headers and posting range. Full verification checks all slots.

### CompactFastFields (kind `13`)

Metadata retains the declared `kind`, actual byte `len`, and 8-byte aligned `offset` relative to the section. For a nonempty index, `len` must be exactly the document count times one of the following widths.

| Declared kind | Allowed physical representations |
| --- | --- |
| `u32` | `u8`, `u16`, `u32` |
| `i64` | `u8`, `u16`, `u32`, `i64` |
| `f32`, `f64` | Declared type only |

The builder picks the smallest width that fits every value, including external IDs and field lengths. A negative value keeps an entire signed column at 8 bytes. Empty columns have zero length. The reader resolves the width once at open. An element starts at `offset + DocId * stored_width`. A geo coordinate column can reuse an identical `f64` byte range, including the sign of zero and the representation of missing coordinates.

## ASCII substring dictionary (section kind `11`)

Each directory entry has the following fields in order.

| Bytes | Meaning |
| --- | --- |
| 0 | Text field ID, 0 through 15 |
| 1–3 | Three consecutive normalized ASCII bytes, in text order |
| 4–7 | Number of distinct term IDs, little-endian `u32`, at least one |
| 8–15 | Offset from the start of the lists, little-endian `u64` |

The first four bytes form a strictly increasing key in byte order. Each field contributes only its own terms. The first possible trigram starts at byte 1 of the term, leaving the initial position to exact and prefix matching. A repeated trigram contributes the term once. The first offset is zero. Each list ends at the next offset or the section end. Its first unsigned LEB128 value is the absolute `TermId` and the rest are positive deltas, all within the original vocabulary. A dictionary with no keys is eight zero bytes.

Opening checks the metadata, directory bounds and first offset without scanning the lists. The first eligible lookup verifies the section checksum. Reads validate the selected list bounds, counts, and IDs. Full verification additionally checks every key and list. Matching checks the original vocabulary term for contiguity and reuses its postings with a field mask. Readers through v0.24.1 reject kind 11. When disabled, the builder omits both this section and the field flag.

## Encrypted `.silt` Envelope Specification (`SILTENC\0` v1 — Default in `silt build`)

By default, `silt build` wraps the `.silt` v1 payload inside a **64-byte Little-Endian authenticated STREAM envelope** using Pure-Rust audited cryptography:

- **AEAD Cipher**: `XChaCha20-Poly1305` (NCC Group audited `chacha20poly1305` crate, constant-time across `x86_64`, ARM64 mobile, and WebAssembly) in **64 KiB chunked STREAM mode**.
- **Key Derivation**:
  - `kdf_id = 1` (**HKDF-SHA256**, RFC 5869): For 32-byte (256-bit) high-entropy keys (auto-generated into `<out>.key`, or provisioned from iOS Keychain / Android Keystore / server KMS).
  - `kdf_id = 2` (**Argon2id**, RFC 9106 / OWASP baseline `m = 19_456 KiB`, `t = 2`, `p = 1`): For human-chosen passphrases (`--passphrase`).
- **Per-Chunk 192-bit Nonce**: `nonce_prefix[0..16] || chunk_index_be_7bytes[16..23] || final_flag[23]` (`0x00` non-final, `0x01` final) — prevents chunk reordering, duplication, substitution, and stream truncation.
- **AAD**: Every chunk authenticates the entire 64-byte header as AEAD Associated Data.
- **Memory Scrubbing**: Keys, derived subkeys, and decrypted index buffers are wrapped in `zeroize::Zeroizing` so plaintext is wiped from RAM when the index is closed/dropped.

### Encrypted Header Layout (64 bytes, 8-byte aligned)
- `0..8`: Magic bytes = `b"SILTENC\0"`
- `8..10`: `envelope_version: u16` (`1`)
- `10`: `cipher_id: u8` (`1` = `XChaCha20-Poly1305`)
- `11`: `kdf_id: u8` (`1` = `HKDF-SHA256`, `2` = `Argon2id`)
- `12..16`: `chunk_size: u32` (`65_536`, bounded `4_096..=1_048_576` on open)
- `16..24`: `plaintext_len: u64` (verified against exact ciphertext size before allocation)
- `24..40`: `salt: [u8; 16]` (CSPRNG per file)
- `40..56`: `nonce_prefix: [u8; 16]` (CSPRNG per file)
- `56..60`: `argon2_m_kib: u32` (`0` for HKDF, `19_456` for Argon2id; bounded `<= 262_144` KiB on open)
- `60..62`: `argon2_t_cost: u16` (`0` for HKDF, `2` for Argon2id; bounded `<= 16` on open)
- `62..64`: `argon2_p_cost: u16` (`0` for HKDF, `1` for Argon2id; bounded `<= 16` on open)

Followed by `ceil(plaintext_len / chunk_size)` sequential ciphertext chunks, each with a 16-byte Poly1305 authentication tag. Pass `--no-encrypt` to `silt build` to emit a plaintext `SILTIDX\0` v1 file when OS-level disk encryption + zero-copy `mmap` is preferred.
