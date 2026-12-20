# Silt Benchmarks

This directory holds the M0–M2 verification assets:

- **Synthetic Catalog Generator** (deterministic seed): 10K (CI fast path) and 1M/5M (local/nightly scale benchmarks) Japanese + ASCII e-commerce items.
- **Golden Query Suite** (`golden_queries.jsonl`): Curated queries testing 2-char kanji, kana folding, model numbers, Damerau-Levenshtein swaps, facet counts, pinning/exclusion precedence, diversity limits, and `explain` score summation.
- **Reference Engine**: Brute-force differential test oracle verifying 100% agreement with Block-Max WAND + Roaring Bitmap optimizations.
