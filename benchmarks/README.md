# Silt Benchmarks

This directory holds the M0–M4 verification and performance benchmark assets:

- **Synthetic Catalog Generator** (deterministic seed): `10k`, `100k`, `1m`, and `5m` Japanese + ASCII e-commerce items (`3` text fields, `4` Roaring Bitmap facets, `4` numeric Fast Fields).
- **Golden Query Suite** (`golden_queries.jsonl`): Curated queries testing 2-char kanji, kana folding, model numbers, Damerau-Levenshtein swaps, facet counts, pinning/exclusion precedence, diversity limits, and `explain` score summation.
- **Reference Engine**: Brute-force differential test oracle verifying 100% agreement with Block-Max WAND + Roaring Bitmap optimizations.

## Running Benchmarks Locally

```bash
# 1M plaintext mmap vs XChaCha20-Poly1305 encrypted (HKDF-SHA256 & Argon2id)
just bench-encrypted 1m

# 100K mobile-sized catalog comparison (plaintext mmap vs HKDF-SHA256 vs Argon2id)
just bench-encrypted 100k

# Plaintext mmap 1M / 5M presets
just bench-1m
just bench-5m

# Benchmark an existing encrypted .silt file directly
cargo run --release -p silt-cli -- bench --index catalog.silt --key-file catalog.silt.key

# SQLite LIKE vs Native libsilt (mmap & encrypted) vs WebAssembly silt-wasm (plain & encrypted)
just example-scale 100k
```

To find out why something is slow, see the [Profiling Guide](../docs/profiling.md).

## Measured Encryption Overhead (Apple Silicon, `--release`)

Comparing plaintext `mmap` (`--no-encrypt`) against default **XChaCha20-Poly1305** 64 KiB STREAM encryption with both **HKDF-SHA256** (32-byte key / Keychain & Android Keystore) and **Argon2id** (`m=19 MiB, t=2, p=1` passphrase). Measured with `v0.9.0`; times are medians of 5 runs with 100 measured queries per class:

### 100K Docs (Mobile-Typical Snapshot — 6.38 MiB `.silt` / 43.1 MiB raw)

| Metric | Plaintext (`mmap`) | Encrypted (`HKDF-SHA256`) | Encrypted (`Argon2id`) |
| :--- | :--- | :--- | :--- |
| `.silt` file size | 6,693,848 B | 6,695,560 B (**+1.7 KB / +0.026%**) | 6,695,560 B (**+1.7 KB / +0.026%**) |
| Encrypt time (`silt build` add-on) | — | **10.7 ms** (`597 MiB/s`) | **22.4 ms** (incl. Argon2id KDF) |
| Cold open (+ decrypt & verify) | **0.10 ms** | **12.3 ms** (`518 MiB/s`) | **23.6 ms** (incl. Argon2id KDF) |
| Simple + filter + 3 facets (p50 / p99) | 0.15 ms / 0.16 ms | **0.15 ms / 0.17 ms** | **0.15 ms / 0.20 ms** |
| Typo dist 1–2 (p50 / p99) | 0.10 ms / 0.12 ms | **0.10 ms / 0.15 ms** | **0.10 ms / 0.12 ms** |
| Decrypted RAM footprint (`Zeroizing`) | OS page cache (`mmap`) | ~6.4 MiB (wiped on close) | ~6.4 MiB (wiped on close) |

### 1M Docs (63.1 MiB `.silt` / 431.2 MiB raw, `silt build` = 3.80s)

| Metric | Plaintext (`mmap`) | Encrypted (`HKDF-SHA256`) | Encrypted (`Argon2id`) |
| :--- | :--- | :--- | :--- |
| `.silt` file size | 66,144,368 B (0.15x raw) | 66,160,592 B (**+16.2 KB / +0.025%**) | 66,160,592 B (**+16.2 KB / +0.025%**) |
| Encrypt time (`silt build` add-on) | — | **99.3 ms** (`636 MiB/s`) | **109.7 ms** (incl. Argon2id KDF) |
| Cold open (+ decrypt & verify) | **0.12 ms** | **119.3 ms** (`529 MiB/s`) | **130.6 ms** (incl. Argon2id KDF) |
| Simple + filter + 3 facets (p50 / p99) | 1.50 ms / 2.02 ms | **1.50 ms / 1.67 ms** | **1.49 ms / 1.72 ms** |
| Typo dist 1–2 (p50 / p99) | 0.74 ms / 0.94 ms | **0.73 ms / 0.92 ms** | **0.74 ms / 0.91 ms** |
| Decrypted RAM footprint (`Zeroizing`) | None (`mmap`) | ~63.1 MiB (wiped on close) | ~63.1 MiB (wiped on close) |
| Peak private memory (open + query) | **8.6 MB** | **74.9 MB** | Not measured |

### 5M Docs (315.1 MiB `.silt` / 2.11 GiB raw, plaintext `mmap`, median of 3 runs)

| Metric | Plaintext (`mmap`) |
| :--- | :--- |
| `silt build` | **20.77 s** |
| `.silt` file size | 330,413,328 B (0.15x raw) |
| Cold open | **0.08–0.17 ms** (range over all runs) |
| Simple + filter + 3 facets (p50 / p99) | **8.61 ms / 9.95 ms** |
| Typo dist 1–2 (p50 / p99) | **3.79 ms / 4.89 ms** |
| Peak private memory (open + query) | **31.8 MB** |

**Takeaways**:
- **Zero query latency overhead**: Once opened, encrypted indexes query at identical (or slightly lower) latency than `mmap` because the verified plaintext sits in contiguous `Zeroizing<Vec<u8>>` memory.
- **Negligible file-size overhead**: 64-byte `SILTENC\0` header + 16-byte Poly1305 tag per 64 KiB chunk adds only **~0.025%**.
- **File size depends on the vocabulary**: Terms with equal posting lists share one. The synthetic catalog has only 556 terms, many of which always occur together, so it shrinks far more (30%) than the open-data indexes in `examples/open-data` (1–2%).
- **Choose the right mode**: Use default **encrypted `.silt`** for mobile/macOS bundles and untrusted storage; pass `--no-encrypt` for scale-to-zero containers (e.g., Cloud Run with disk-level KMS encryption) that need sub-millisecond O(1) `mmap` cold start and minimal private RSS.
