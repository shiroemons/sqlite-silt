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

## Measured Encryption Overhead (Apple Silicon, `--release`)

Comparing plaintext `mmap` (`--no-encrypt`) against default **XChaCha20-Poly1305** 64 KiB STREAM encryption with both **HKDF-SHA256** (32-byte key / Keychain & Android Keystore) and **Argon2id** (`m=19 MiB, t=2, p=1` passphrase):

### 100K Docs (Mobile-Typical Snapshot — 9.11 MiB `.silt` / 43.1 MiB raw)

| Metric | Plaintext (`mmap`) | Encrypted (`HKDF-SHA256`) | Encrypted (`Argon2id`) |
| :--- | :--- | :--- | :--- |
| `.silt` file size | 9,554,304 B | 9,556,704 B (**+2.4 KB / +0.025%**) | 9,556,704 B (**+2.4 KB / +0.025%**) |
| Encrypt time (`silt build` add-on) | — | **15.3 ms** (`597 MiB/s`) | **28.4 ms** (incl. Argon2id KDF) |
| Cold open (+ decrypt & verify) | **0.22 ms** | **17.7 ms** (`516 MiB/s`) | **29.3 ms** (incl. Argon2id KDF) |
| Simple + filter + 3 facets (p50 / p99) | 0.18 ms / 0.26 ms | **0.17 ms / 0.27 ms** | **0.17 ms / 0.27 ms** |
| Typo dist 1–2 (p50 / p99) | 0.11 ms / 0.14 ms | **0.10 ms / 0.17 ms** | **0.10 ms / 0.11 ms** |
| Decrypted RAM footprint (`Zeroizing`) | OS page cache (`mmap`) | ~9.1 MiB (wiped on close) | ~9.1 MiB (wiped on close) |

### 1M Docs (90.4 MiB `.silt` / 431.2 MiB raw, `silt build` = 3.83s)

| Metric | Plaintext (`mmap`) | Encrypted (`HKDF-SHA256`) | Encrypted (`Argon2id`) |
| :--- | :--- | :--- | :--- |
| `.silt` file size | 94,782,672 B (0.21x raw) | 94,805,888 B (**+23.2 KB / +0.025%**) | 94,805,888 B (**+23.2 KB / +0.025%**) |
| Encrypt time (`silt build` add-on) | — | **151.4 ms** (`597 MiB/s`) | **154.9 ms** (incl. Argon2id KDF) |
| Cold open (+ decrypt & verify) | **0.13 ms** | **172.1 ms** (`525 MiB/s`) | **186.6 ms** (incl. Argon2id KDF) |
| Simple + filter + 3 facets (p50 / p99) | 1.91 ms / 2.30 ms | **1.85 ms / 2.20 ms** | **1.89 ms / 2.28 ms** |
| Typo dist 1–2 (p50 / p99) | 0.76 ms / 1.01 ms | **0.76 ms / 1.09 ms** | **0.76 ms / 0.99 ms** |
| Decrypted RAM footprint (`Zeroizing`) | ~9 MB private (`mmap`) | ~90.4 MiB (wiped on close) | ~90.4 MiB (wiped on close) |

**Takeaways**:
- **Zero query latency overhead**: Once opened, encrypted indexes query at identical (or slightly lower) latency than `mmap` because the verified plaintext sits in contiguous `Zeroizing<Vec<u8>>` memory.
- **Negligible file-size overhead**: 64-byte `SILTENC\0` header + 16-byte Poly1305 tag per 64 KiB chunk adds only **~0.025%**.
- **Choose the right mode**: Use default **encrypted `.silt`** for mobile/macOS bundles and untrusted storage; pass `--no-encrypt` for scale-to-zero containers (e.g., Cloud Run with disk-level KMS encryption) that need sub-millisecond O(1) `mmap` cold start and minimal private RSS.
