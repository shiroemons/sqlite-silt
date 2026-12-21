set shell := ["bash", "-euo", "pipefail", "-c"]

# Single quality gate: must pass with zero warnings before every commit
check:
	cargo fmt --all -- --check
	cargo clippy --workspace --all-targets --all-features -- -D warnings
	cargo build -p silt-sqlite
	cargo nextest run --workspace --all-features
	cargo deny check
	RUSTDOCFLAGS="-D warnings" cargo doc --workspace --no-deps

# Fast test iteration
test:
	cargo nextest run --workspace

# Format all crates
fmt:
	cargo fmt --all

# Build SQLite loadable extension (.dylib / .so / .dll)
build-ext:
	cargo build -p silt-sqlite --profile release-ext

# Lint Dockerfiles (requires hadolint)
lint-docker:
	hadolint Dockerfile docker/examples/Dockerfile.distroless docker/Dockerfile.e2e

# Build & run locked-down distroless/cc container E2E test
test-docker:
	docker build -f docker/Dockerfile.e2e -t silt-e2e:local .
	docker run --rm --read-only --cap-drop=ALL --security-opt=no-new-privileges:true --user 65532:65532 --memory=128m silt-e2e:local

# Run all language SDK test suites (Node.js, Go, Ruby, Rust)
test-sdks:
	cargo build -p silt-sqlite -p silt-cli
	node --test sdks/node/test/silt.test.mjs
	cd sdks/go && go test -v ./...
	ruby sdks/ruby/test/test_silt.rb
	cargo nextest run -p silt-rusqlite

# Run 1M benchmark preset
bench-1m:
	cargo run --release -p silt-cli -- bench --preset 1m

# Run 5M stretch benchmark preset
bench-5m:
	cargo run --release -p silt-cli -- bench --preset 5m

# Run cargo-fuzz harness (requires Rust nightly + `cargo install cargo-fuzz`)
fuzz-binary seconds="60":
	cargo +nightly fuzz run silt_binary_open -- -max_total_time={{seconds}}

fuzz-query seconds="60":
	cargo +nightly fuzz run query_json_decode -- -max_total_time={{seconds}}
