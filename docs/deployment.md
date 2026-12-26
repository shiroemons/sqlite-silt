# Deployment, Direct SQL API & SDK Distribution Status

## SDK Distribution & Install Status

> **Current status (`v0.20.0`)**: Published across **GitHub Releases / GHCR** (prebuilt `silt` CLI & SQLite extensions for Linux, macOS, and Windows), **crates.io** (`silt-engine`, `silt-builder`, `silt-cli`, `silt-rusqlite`, `silt-sqlite`, `silt-ffi`, `silt-wasm`), **npm** (`@shiroemons/silt`, `@shiroemons/silt-wasm`, `@shiroemons/silt-instantsearch` with SLSA provenance), and **RubyGems** (`silt-search`).

| Target / SDK | Directory | Package Status | How to Install |
| :--- | :--- | :--- | :--- |
| **CLI & `libsilt.so`** (Linux amd64/arm64) | [Dockerfile](../Dockerfile) | Published via GitHub Releases & GHCR on `v*.*.*` tags | `scripts/install.sh`, release tarball, `COPY --from=ghcr.io/shiroemons/sqlite-silt:0.20`, or `cargo install silt-cli` |
| **CLI & `libsilt.dylib`** (macOS arm64/amd64) | `crates/silt-cli`, `crates/silt-sqlite` | Prebuilt release tarballs (`silt-macos-*.tar.gz`) + crates.io | `scripts/install.sh`, GitHub Releases tarball, or `cargo install silt-cli` |
| **CLI & `silt.dll`** (Windows amd64/arm64) | `crates/silt-cli`, `crates/silt-sqlite` | Prebuilt static-CRT zip (`silt-windows-*.zip`) + crates.io | `scripts/install.ps1`, GitHub Releases zip, or `cargo install silt-cli` |
| **Swift (iOS / iPadOS / macOS)** | [`sdks/swift`](../sdks/swift/README.md) | SwiftPM package ready (`SiltFFI.xcframework` via `just build-xcframework`) | Local SwiftPM path / XCFramework (supports `XChaCha20-Poly1305` HKDF & Argon2id) |
| **Android (Kotlin / JNI)** | [`sdks/android`](../sdks/android/README.md) | Gradle module ready (`just build-android` builds 16 KB page-aligned `.so`) | Local Gradle module (supports `XChaCha20-Poly1305` HKDF & Argon2id) |
| **JS / TS (Node.js & Bun)** (`@shiroemons/silt`) | [`sdks/js`](../sdks/js/README.md) | Published on npm | `npm install @shiroemons/silt` |
| **WebAssembly** (`@shiroemons/silt-wasm`) | [`sdks/wasm`](../sdks/wasm/README.md) | Published on npm (prebuilt `pkg/silt_wasm_bg.wasm` included) | `npm install @shiroemons/silt-wasm` |
| **Algolia InstantSearch** (`@shiroemons/silt-instantsearch`) | [`sdks/instantsearch`](../sdks/instantsearch/README.md) | Published on npm (zero dependencies) | `npm install @shiroemons/silt-instantsearch` |
| **Go** (`github.com/shiroemons/sqlite-silt/sdks/go`) | [`sdks/go`](../sdks/go/README.md) | Go module ready (`sdks/go/v*` submodule tag not pushed yet) | `go get github.com/shiroemons/sqlite-silt/sdks/go@main` (or `replace` local path) |
| **Ruby** (`silt-search`) | [`sdks/ruby`](../sdks/ruby/README.md) | Published on RubyGems.org | `gem install silt-search` (or `gem "silt-search", "~> 0.9"`) |
| **Rust** (`silt-engine`, `silt-builder`, `silt-rusqlite`, etc.) | [`sdks/rust`](../sdks/rust/README.md) | Published on crates.io | `cargo add silt-engine` / `cargo add silt-rusqlite` |

---

## Direct SQLite SQL API

Load `libsilt.so` / `libsilt.dylib` / `silt.dll` directly from the `sqlite3` CLI or any SQLite client:

```sql
-- Load the extension (use libsilt.dylib on macOS or silt.dll on Windows)
.load /usr/local/lib/libsilt.so sqlite3_silt_init

-- Open an encrypted .silt snapshot (default output of `silt build`) with a 64-char hex key or Argon2id passphrase
SELECT silt_open_encrypted('catalog', '/data/catalog.silt', '<64-char-hex-key>');
-- Or passphrase mode:
-- SELECT silt_open_passphrase('catalog', '/data/catalog.silt', '<passphrase>');
-- Or set SILT_KEY / SILT_PASSPHRASE in the container environment and call plain `silt_open`:
SELECT silt_open('catalog', '/data/catalog.silt');

-- Full JSON search response (hits, total_hits, facet counts, optional explain)
SELECT silt_search('catalog', '{"q":"まぐかっぷ","facets":["category_id"],"limit":20}');

-- Limit what a query from a client may ask for (see configuration.md)
SELECT silt_search('catalog', :query, '{"preset":"strict-public","allowed_attributes":["title","category_id"]}');

-- Hybrid live-stock JOIN using the silt_hits table-valued function
SELECT h.rank, i.id, i.title, i.stock, h.score
FROM silt_hits('catalog', '{"q":"まぐかっぷ","limit":50}') AS h
JOIN items AS i ON i.id = h.doc_id
WHERE i.stock > 0 AND i.is_deleted = 0
ORDER BY h.rank ASC
LIMIT 20;

-- Zero-downtime hot reload after swapping in a new snapshot
SELECT silt_reload_encrypted('catalog', '/data/catalog_v2.silt', '<64-char-hex-key>');
-- Or: SELECT silt_reload('catalog', '/data/catalog_v2.silt');

-- Inspect or close
SELECT silt_info('catalog');
SELECT silt_close('catalog');
```

Call `silt_open*`, `silt_reload*`, and `silt_close` directly, as above. Since `v0.10.0`, SQLite 3.30+ rejects them in views and triggers (`unsafe use of silt_open()`). `silt_hits` still works there (see [`docs/query-spec.md`](query-spec.md)).

> **Production container tip**: Set `SILT_ALLOWED_DIR=/data` to confine `silt_open*` / `silt_reload*` paths strictly to `/data`, and inject `SILT_KEY` (or `SILT_PASSPHRASE`) via your container secret manager rather than embedding keys in SQL strings or images. If your container runtime already enforces disk-level KMS encryption and you need sub-millisecond O(1) `mmap` cold starts (e.g. Cloud Run scale-to-zero), pass `--no-encrypt` to `silt build`. For internet-facing `silt serve`, combine `--strict-public`, `--allowed-attributes` (without it every attribute is public), `--api-key` (`SILT_API_KEY`), `--disable-playground`, and `--disable-introspection` (see [`docs/security.md`](security.md)).

---

## Docker / Distroless Deployment

Copy `silt` and `libsilt.so` from the multi-arch `FROM scratch` artifact image (`ghcr.io/shiroemons/sqlite-silt:0.20`) into a locked-down `gcr.io/distroless/cc-debian12:nonroot` container — see [docker/examples/Dockerfile.distroless](../docker/examples/Dockerfile.distroless):

```dockerfile
# syntax=docker/dockerfile:1.10
FROM ghcr.io/shiroemons/sqlite-silt:0.20 AS silt

FROM scratch AS index-builder
COPY --from=silt /usr/local/bin/silt /silt
COPY schema.toml app.sqlite /work/
RUN ["/silt", "build", "--config", "/work/schema.toml", "--source", "/work/app.sqlite", "--no-encrypt", "--out", "/work/catalog.silt"]
RUN ["/silt", "inspect", "--verify", "/work/catalog.silt"]

FROM gcr.io/distroless/cc-debian12:nonroot
USER 0:0
WORKDIR /data
WORKDIR /
COPY --from=silt          --chown=0:0 --chmod=0555 /usr/local/lib/libsilt.so /usr/local/lib/libsilt.so
COPY --from=index-builder --chown=0:0 --chmod=0444 /work/app.sqlite          /data/app.sqlite
COPY --from=index-builder --chown=0:0 --chmod=0444 /work/catalog.silt        /data/catalog.silt
COPY                      --chown=0:0 --chmod=0555 ./my-app                  /usr/local/bin/my-app
USER 65532:65532
ENTRYPOINT ["/usr/local/bin/my-app"]
```

## Search Logs

The [search log guide](search-log.md) shows how to log what users search for and click with `silt serve --search-log`, for Cloud Run, a VPS, and containers in general, and for Cloudflare Workers and apps. For Workers Logs, there is [a guide of its own](search-log-cloudflare.md).
