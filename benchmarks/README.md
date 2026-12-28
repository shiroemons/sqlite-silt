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

# Compare with compact term tables and integer columns
cargo run --release -p silt-cli -- bench --preset 1m --compact

# Benchmark an existing encrypted .silt file directly
cargo run --release -p silt-cli -- bench --index catalog.silt --key-file catalog.silt.key

# SQLite LIKE vs Native libsilt (mmap & encrypted) vs WebAssembly silt-wasm (plain & encrypted)
just example-scale 100k
```

`--index` opens an existing file read-only. It cannot be combined with `--compact`, `--encrypt`, `--save-index`, or `--compare-encrypted`. To keep a generated encrypted index, supply a key or passphrase with `--save-index`. An ephemeral key is only suitable for a temporary benchmark.

See [compact index measurements and reproduction steps (Japanese)](../docs/compact-index.ja.md) for the catalog, model numbers, postal codes and geographic names.

To find out why something is slow, see the [Profiling Guide](../docs/profiling.md).

### Mixed workload with unsorted IDs

The following workload uses one million rows, two text fields, scalar and multi-value ratings, and a synonym that also matches as a typo. The ID permutation assumes the `1m` preset. Run from the repository root with a SQLite shell that supports extension loading. On macOS use `libsilt.dylib` in the load command.

```bash
cargo build --release --locked -p silt-cli -p silt-sqlite
root="$PWD"
work=$(mktemp -d)
target/release/silt sample --preset 1m --sqlite "$work/items.sqlite" --out "$work/sample.silt"
target/release/silt build --config benchmarks/mixed.toml --source "$work/items.sqlite" --no-encrypt --out "$work/mixed.silt"
(
  cd "$work" || exit 1
  sqlite3 -bail :memory: ".load '$root/target/release/libsilt.so'" ".read '$root/benchmarks/mixed.sql'"
)
```

The first rows give the hit counts and warm each query. Each timed row reports a name, the number of calls and the total response length. Divide the elapsed time by 2,400 for the mean per call, including SQLite and JSON overhead. Alternate the two builds on the same index and compare medians across several runs. Measure build memory separately with `/usr/bin/time` as described in the profiling guide.

## Measured Encryption Overhead (Apple Silicon, `--release`)

Comparing plaintext `mmap` (`--no-encrypt`) against default **XChaCha20-Poly1305** 64 KiB STREAM encryption with both **HKDF-SHA256** (32-byte key / Keychain & Android Keystore) and **Argon2id** (`m=19 MiB, t=2, p=1` passphrase). Measured with `v0.24.1`; times are medians of 7 runs with 100 measured queries per class. Other apps were using the CPU at the same time, so expect slightly shorter times on an idle machine. In runs that alternated between the two versions, queries took about the same time as with `v0.15.0` or slightly less, and `silt build` took about 15% longer.

### 100K Docs (Mobile-Typical Snapshot — 6.43 MiB `.silt` / 43.1 MiB raw)

| Metric | Plaintext (`mmap`) | Encrypted (`HKDF-SHA256`) | Encrypted (`Argon2id`) |
| :--- | :--- | :--- | :--- |
| `.silt` file size | 6,744,448 B | 6,746,160 B (**+1.7 KB / +0.025%**) | 6,746,160 B (**+1.7 KB / +0.025%**) |
| Encrypt time (`silt build` add-on) | — | **10.4 ms** (`618 MiB/s`) | **22.0 ms** (incl. Argon2id KDF) |
| Cold open (+ decrypt & verify) | **0.10 ms** | **10.5 ms** (`615 MiB/s`) | **21.4 ms** (incl. Argon2id KDF) |
| Simple + filter + 3 facets (p50 / p99) | 0.11 ms / 0.15 ms | **0.11 ms / 0.13 ms** | **0.11 ms / 0.13 ms** |
| Typo dist 1–2 (p50 / p99) | 0.10 ms / 0.12 ms | **0.10 ms / 0.12 ms** | **0.10 ms / 0.11 ms** |
| Decrypted RAM footprint (`Zeroizing`) | OS page cache (`mmap`) | ~6.4 MiB (wiped on close) | ~6.4 MiB (wiped on close) |

### 1M Docs (63.5 MiB `.silt` / 431.2 MiB raw, `silt build` = 3.77s)

| Metric | Plaintext (`mmap`) | Encrypted (`HKDF-SHA256`) | Encrypted (`Argon2id`) |
| :--- | :--- | :--- | :--- |
| `.silt` file size | 66,627,704 B (0.15x raw) | 66,644,040 B (**+16.3 KB / +0.025%**) | 66,644,040 B (**+16.3 KB / +0.025%**) |
| Encrypt time (`silt build` add-on) | — | **101.9 ms** (`623 MiB/s`) | **111.5 ms** (incl. Argon2id KDF) |
| Cold open (+ decrypt & verify) | **0.11 ms** | **102.9 ms** (`618 MiB/s`) | **113.8 ms** (incl. Argon2id KDF) |
| Simple + filter + 3 facets (p50 / p99) | 1.13 ms / 1.27 ms | **1.13 ms / 1.26 ms** | **1.13 ms / 1.27 ms** |
| Typo dist 1–2 (p50 / p99) | 0.58 ms / 0.85 ms | **0.58 ms / 0.85 ms** | **0.58 ms / 0.85 ms** |
| Decrypted RAM footprint (`Zeroizing`) | None (`mmap`) | ~63.5 MiB (wiped on close) | ~63.5 MiB (wiped on close) |
| Peak private memory (open + query) | **8.2 MB** | **74.9 MB** | Not measured |

### 5M Docs (317.4 MiB `.silt` / 2.11 GiB raw, plaintext `mmap`, median of 3 runs)

| Metric | Plaintext (`mmap`) |
| :--- | :--- |
| `silt build` | **20.46 s** |
| `.silt` file size | 332,825,840 B (0.15x raw) |
| Cold open | **0.09 ms** (median of 8 query-only runs with `--index`; 0.1–1.8 ms in the process that has just built the file) |
| Simple + filter + 3 facets (p50 / p99) | **7.03 ms / 8.39 ms** |
| Typo dist 1–2 (p50 / p99) | **3.08 ms / 4.94 ms** |
| Peak private memory (open + query) | **30.2 MB** |

**Takeaways**:
- **Zero query latency overhead**: Once opened, encrypted indexes query at identical (or slightly lower) latency than `mmap` because the verified plaintext sits in contiguous `Zeroizing<Vec<u8>>` memory.
- **Negligible file-size overhead**: 64-byte `SILTENC\0` header + 16-byte Poly1305 tag per 64 KiB chunk adds only **~0.025%**.
- **File size depends on the vocabulary**: Terms with equal posting lists share one. The synthetic catalog has only 596 terms, many of which always occur together, so it shrinks far more (30%) than the open-data indexes in `examples/open-data` (1–2%).
- **Choose the right mode**: Use default **encrypted `.silt`** for mobile/macOS bundles and untrusted storage; pass `--no-encrypt` for scale-to-zero containers (e.g., Cloud Run with disk-level KMS encryption) that need sub-millisecond O(1) `mmap` cold start and minimal private RSS.
