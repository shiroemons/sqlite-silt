# Silt Milestones & Verification Targets

## Quantitative Benchmark Targets
Baseline document profile: 500B–1KB average catalog item (Japanese + ASCII title/brand/short description, 3–5 facets, 3–5 numeric attributes).

| Metric | 1M Docs Pass Line | 5M Docs Stretch | Notes |
| :--- | :--- | :--- | :--- |
| Simple query + filter + 3 facets (p99) | **< 10ms** | **< 20ms** | Warm OS page cache |
| Typo query (edit dist 1–2) (p99) | **< 15ms** | **< 25ms** | 4–8 char mixed JA/ASCII |
| Process private RSS | **<= 128MB** | **<= 256MB** | Excluding OS `mmap` cache |
| `.silt` file size | **<= 1.5x** raw | **<= 1.5x** raw | FST + bitpacked + Roaring |
| Cold `silt_open` (`--no-encrypt` `mmap`) | **< 10ms** | **< 20ms** | O(1) header/TOC + `mmap` |
| Cold `silt_open_encrypted` (100K / 1M) | **< 30ms / < 250ms** | — | `XChaCha20-Poly1305` STREAM decrypt (`~525 MiB/s`) + `HKDF-SHA256` / `Argon2id` |
| Encrypted size overhead | **<= 0.1%** | **<= 0.1%** | 64B header + 16B Poly1305 tag per 64 KiB chunk (`~0.025%`) |
| `silt build` | **<= 30s** | **<= 3m** | Multi-core `rayon` (+ ~150ms AEAD encrypt at 1M) |

## 3-Layer Verification Harness
1. **Differential Testing**: A brute-force Reference Engine (no compression, no WAND pruning) runs alongside `silt-engine` on 10K synthetic docs; hits, scores (`1e-5` tol), and facet counts MUST match 100%.
2. **Golden Query Suite**: Curated Japanese/ASCII queries covering 2-char kanji (`財布`, `鍋`), kana folding (`まぐかっぷ` <-> `マグカップ`), model numbers (`WH-1000XM5`), adjacent swaps (`mabcook`, `しす`), and merchandising conflict cases (`pin` vs `exclude`, diversity + pin, `explain` sum invariant).
3. **FFI Safety & Concurrency**: Corrupted/truncated `.silt` fuzzing (zero panics), concurrent `silt_search` + `silt_reload` stress tests, and locked-down Docker `--read-only --cap-drop=ALL` E2E tests.

## Implementation Milestones
- **M0 (Specs & Oracle)**: Workspace guardrails, docs, deterministic JA/ASCII synthetic catalog generator (10K/1M), brute-force Reference Engine.
- **M1 (Core Index & BM25F)**: Normalizer/tokenizer, `.silt` writer/reader, FST vocabulary, 128-doc bitpacked postings, BM25F, `silt build/inspect/query`.
- **M2 (Speed, Typo & Facets)**: Damerau-Levenshtein DFA, prefix search, Roaring Bitmap filters/facets, Block-Max WAND, 1M benchmark pass.
- **M3 (Merchandising)**: Fast Fields, synonyms, custom boosts, pin/exclude/boost rules, diversity pass, affinity map, `explain` output.
- **M4 (SQLite Ext & Containers)**: `silt-sqlite` (`open`/`reload`/`info`/`close`/`search`/`hits`), concurrent reload test, `FROM scratch` + `distroless/cc` Docker E2E, GitHub Releases & GHCR CI.
