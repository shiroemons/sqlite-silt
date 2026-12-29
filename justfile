set shell := ["bash", "-euo", "pipefail", "-c"]

# The SDKs look for release builds first, so an old one would be tested instead of the code at hand
debug_dir := justfile_directory() / "target/debug"
debug_ext := debug_dir / (if os() == "macos" { "libsilt.dylib" } else if os() == "windows" { "silt.dll" } else { "libsilt.so" })

# Single quality gate: must pass with zero warnings before every commit
check $SILT_LIB_PATH=debug_ext:
	cargo fmt --all -- --check
	cargo clippy --workspace --all-targets --all-features -- -D warnings
	cargo build -p silt-sqlite
	cargo nextest run --workspace --all-features
	cargo deny check
	RUSTDOCFLAGS="-D warnings" cargo doc --workspace --no-deps

# Fast test iteration
test $SILT_LIB_PATH=debug_ext:
	cargo build -p silt-sqlite
	cargo nextest run --workspace

# Format all crates
fmt:
	cargo fmt --all

# Write the JSON Schema with which editors complete and check `schema.toml`
json-schema:
	cargo build -q -p silt-builder --features json-schema --example json_schema
	cargo run -q -p silt-builder --features json-schema --example json_schema > schemas/schema.toml.json

# Build SQLite loadable extension (.dylib / .so / .dll)
build-ext:
	cargo build -p silt-sqlite --profile release-ext

# Build WebAssembly package into sdks/wasm/pkg (requires wasm32-unknown-unknown + wasm-bindgen-cli)
build-wasm:
	cargo build -p silt-wasm --target wasm32-unknown-unknown --profile release-wasm
	wasm-bindgen target/wasm32-unknown-unknown/release-wasm/silt_wasm.wasm --target web --remove-name-section --out-dir sdks/wasm/pkg

# 公開用のサンプルだけを平文で生成し、検索エンジンと同じ版で配布する
build-pages: build-wasm
	mkdir -p target/pages
	cp site/index.html site/style.css site/demo.js site/terrain.js site/silt.svg target/pages/
	cp site/settings.html site/settings.css site/settings.js site/settings-data.js target/pages/
	cp site/instantsearch.html site/instantsearch.css site/instantsearch.js site/places-client.mjs target/pages/
	cp sdks/instantsearch/src/index.mjs target/pages/silt-instantsearch.mjs
	# 閲覧時に外部のスクリプトを読み込まないよう、配布版とライセンスを照合して同梱する
	curl -fsSL --retry 3 https://cdn.jsdelivr.net/npm/instantsearch.js@4.78.0/dist/instantsearch.production.min.js -o target/pages/instantsearch.production.min.js
	curl -fsSL --retry 3 https://cdn.jsdelivr.net/npm/instantsearch.js@4.78.0/LICENSE -o target/pages/instantsearch.LICENSE.txt
	cd target/pages && shasum -a 256 -c ../../site/instantsearch.lock
	cp sdks/wasm/pkg/silt_wasm.js sdks/wasm/pkg/silt_wasm_bg.wasm target/pages/
	cargo run -p silt-cli -- build --source examples/data/catalog.jsonl --store --no-encrypt --out target/pages/catalog.silt
	cargo run -p silt-cli -- build --source examples/open-data/data/sample_jp_places.tsv --config examples/open-data/geonames_jp.schema.toml --no-encrypt --out target/pages/places.silt

# 公開する索引と Wasm で設定例を検証する
test-pages: build-pages
	node --test site/settings.test.mjs site/instantsearch.test.mjs

# Build Apple XCFramework (iOS, iPadOS, macOS) into sdks/swift/Artifacts/SiltFFI.xcframework (requires macOS + Xcode)
build-xcframework:
	bash scripts/build-xcframework.sh

# Build Android 16 KB page-aligned JNI libs into sdks/android/src/main/jniLibs (requires Android NDK + cargo-ndk)
build-android:
	bash scripts/build-android.sh

# Run Swift SDK smoke test against locally compiled libsilt_ffi.a (macOS)
test-swift $SILT_FFI_LIB_DIR=debug_dir:
	cargo build -p silt-ffi -p silt-cli
	cd sdks/swift && CLANG_MODULE_CACHE_PATH=/tmp/silt-clang-cache swift run --disable-sandbox --scratch-path /tmp/silt-swift-build -Xswiftc -module-cache-path -Xswiftc /tmp/silt-clang-cache -Xcc -fmodules-cache-path=/tmp/silt-clang-cache SiltSmokeTest

# Run WebAssembly & SQLite Wasm adapter E2E tests
test-wasm: build-wasm
	cargo build -p silt-cli
	node --test sdks/wasm/test/silt_wasm.test.mjs

# Lint Dockerfiles (requires hadolint)
lint-docker:
	hadolint Dockerfile docker/examples/Dockerfile.distroless docker/Dockerfile.e2e docker/Dockerfile.prebuilt

# Build & run locked-down distroless/cc container E2E test
test-docker:
	docker build -f docker/Dockerfile.e2e -t silt-e2e:local .
	docker run --rm --read-only --cap-drop=ALL --security-opt=no-new-privileges:true --user 65532:65532 --memory=128m silt-e2e:local

# Run all language SDK test suites (JS/TS, InstantSearch, Go, Ruby, Rust)
test-sdks $SILT_LIB_PATH=debug_ext:
	cargo build -p silt-sqlite -p silt-cli
	node --test sdks/js/test/silt.test.mjs
	node --test sdks/instantsearch/test/instantsearch.test.mjs
	cd sdks/go && go test -v ./...
	ruby sdks/ruby/test/test_silt.rb
	cargo nextest run -p silt-rusqlite

# Runnable examples (see examples/README.md)
example-cli:
	cargo build -p silt-cli
	bash examples/cli/run.sh

example-rust-engine:
	cargo run -p silt-rusqlite --example pure_engine

example-rust-sqlite $SILT_LIB_PATH=debug_ext:
	cargo build -p silt-sqlite
	cargo run -p silt-rusqlite --example sqlite_join

example-node $SILT_LIB_PATH=debug_ext:
	cargo build -p silt-sqlite -p silt-cli
	node examples/js/node-demo.mjs

example-bun $SILT_LIB_PATH=debug_ext:
	cargo build -p silt-sqlite -p silt-cli
	bun examples/js/bun-demo.mjs

example-go $SILT_LIB_PATH=debug_ext:
	cargo build -p silt-sqlite -p silt-cli
	cd examples/go && go run .

example-ruby $SILT_LIB_PATH=debug_ext:
	cargo build -p silt-sqlite -p silt-cli
	ruby examples/ruby/demo.rb

example-wasm-node preset="50k": build-wasm
	cargo build --release -p silt-cli
	node examples/wasm/node-sqlite-demo.mjs {{preset}}

example-wasm-browser preset="10k": build-wasm
	cargo build --release -p silt-cli
	node examples/wasm/browser/server.mjs {{preset}}

example-scale preset="100k": build-wasm
	cargo build --release -p silt-cli
	cargo build -p silt-sqlite --profile release-ext
	node examples/scale-benchmark.mjs {{preset}}

example-serve preset="10k" port="7700":
	cargo build --release -p silt-cli
	mkdir -p target/demo
	target/release/silt sample --preset {{preset}} --out target/demo/serve_{{preset}}.silt --store
	target/release/silt serve target/demo/serve_{{preset}}.silt --alias catalog --port {{port}}

# Static 100%-browser Wasm playground (InstantSearch HierarchicalMenu + SQLite Wasm live JOIN)
example-playground-demo: build-wasm
	cargo build --release -p silt-cli
	node examples/sqlite-silt-demo/server.mjs

# Public open-data + Algolia InstantSearch UI (bundled sample by default; pass `geonames-jp` or `japan-post` to download full live data)
example-open-data dataset="sample":
	cargo build --release -p silt-cli
	node examples/open-data/instantsearch/server.mjs --dataset {{dataset}}

# Download full GeoNames Japan (~104k places, TSV, CC BY 4.0) and launch Algolia InstantSearch UI
example-open-data-full:
	cargo build --release -p silt-cli
	node examples/open-data/instantsearch/server.mjs --dataset geonames-jp

# Download full Japan Post UTF-8 Postal Codes (~124k rows, CSV) and launch Algolia InstantSearch UI
example-japan-post:
	cargo build --release -p silt-cli
	node examples/open-data/instantsearch/server.mjs --dataset japan-post

# Run 1M benchmark preset
bench-1m:
	cargo run --release -p silt-cli -- bench --preset 1m

# Run 5M stretch benchmark preset
bench-5m:
	cargo run --release -p silt-cli -- bench --preset 5m

# Compare plaintext mmap vs XChaCha20-Poly1305 encrypted (HKDF-SHA256 & Argon2id)
bench-encrypted preset="1m":
	cargo run --release -p silt-cli -- bench --preset {{preset}} --compare-encrypted

# Run cargo-fuzz harness (requires Rust nightly + `cargo install cargo-fuzz`)
fuzz-binary seconds="60":
	cargo +nightly fuzz run silt_binary_open -- -max_total_time={{seconds}}

fuzz-query seconds="60":
	cargo +nightly fuzz run query_json_decode -- -max_total_time={{seconds}}

# Check 1Password items & GitHub Actions Secrets for crates.io / npm / RubyGems
publish-status:
	bash scripts/setup-publish-secrets.sh status

# Save crates.io / npm / RubyGems tokens into 1Password (hidden prompt) and sync to GitHub Secrets
publish-setup:
	bash scripts/setup-publish-secrets.sh init

# Sync existing 1Password publish tokens directly into GitHub Actions Secrets
publish-sync:
	bash scripts/setup-publish-secrets.sh sync

# Trigger GitHub Actions release workflow to publish crates.io, npm, and RubyGems packages
publish-trigger:
	bash scripts/setup-publish-secrets.sh trigger
