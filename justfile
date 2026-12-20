set shell := ["bash", "-euo", "pipefail", "-c"]

# Single quality gate: must pass with zero warnings before every commit
# Note: `silt-sqlite` enables `rusqlite/loadable_extension`, which is mutually exclusive
# with standalone `rusqlite` in Cargo feature unification, so its tests run separately.
check:
	cargo fmt --all -- --check
	cargo clippy --workspace --all-targets --all-features -- -D warnings
	cargo nextest run --workspace --exclude silt-sqlite --all-features
	cargo nextest run -p silt-sqlite --all-features
	cargo deny check
	RUSTDOCFLAGS="-D warnings" cargo doc --workspace --no-deps

# Fast test iteration
test:
	cargo nextest run --workspace --exclude silt-sqlite
	cargo nextest run -p silt-sqlite

# Format all crates
fmt:
	cargo fmt --all

# Build SQLite loadable extension (.dylib / .so / .dll)
build-ext:
	cargo build -p silt-sqlite --profile release-ext

# Lint Dockerfiles (requires hadolint)
lint-docker:
	hadolint Dockerfile docker/examples/Dockerfile.distroless

# Run locked-down container E2E test (M4+)
test-docker:
	docker run --rm 		--read-only 		--cap-drop=ALL 		--security-opt=no-new-privileges:true 		--user 65532:65532 		--memory=128m 		silt-e2e:local

# Run 1M benchmark preset (M2+)
bench-1m:
	cargo run --release -p silt-cli -- bench --preset 1m
