# Silt Fuzzing Harness (`cargo-fuzz`)

Fuzz targets protecting Silt's two untrusted input boundaries:

1. `silt_binary_open`: Feeds arbitrary byte slices into `Index::from_bytes`, `Index::info`, `Index::verify_payload`, `Index::default_query`, and `Index::search_with_scratch` to verify untrusted/corrupted `.silt` files never panic or trigger UB.
2. `query_json_decode`: Feeds arbitrary byte slices into `serde_json::from_slice::<Query>`, `Query::validate`, `Index::query_from_json`, and `Index::search_with_scratch` against a valid catalog index with search defaults to verify adversarial JSON queries never panic.

## Running Locally

Requires Rust nightly and `cargo-fuzz`:

```bash
rustup toolchain install nightly
cargo install cargo-fuzz

# Run untrusted .silt binary parser fuzzer (60s)
cargo +nightly fuzz run silt_binary_open -- -max_total_time=60

# Run adversarial query JSON decoder fuzzer (60s)
cargo +nightly fuzz run query_json_decode -- -max_total_time=60
```

Deterministic property/mutation regression tests covering both surfaces also run on stable Rust under `just check` (`crates/silt-builder/tests/fuzz_regression.rs`).
