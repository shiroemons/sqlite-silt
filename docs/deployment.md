# Deployment, Direct SQL API & SDK Distribution Status

## SDK Distribution & Install Status

> **Current status (`v0.2.0`)**: Official binary releases (`silt` CLI + `libsilt.so`) are published via GitHub Releases and GHCR, while language package registries (**npm / RubyGems / crates.io**) are **not published yet**. Use the install methods below until registry publishing is enabled.

| Target / SDK | Directory | Package Status | How to Use Today |
| :--- | :--- | :--- | :--- |
| **CLI & `libsilt.so`** (Linux amd64/arm64) | [Dockerfile](../Dockerfile) | Published via GitHub Releases & GHCR on `v*.*.*` tags | Download release tarball or `COPY --from=ghcr.io/shiroemons/silt:v0.2` |
| **CLI & `libsilt.dylib`** (macOS / local build) | `crates/silt-cli`, `crates/silt-sqlite` | Local Cargo build | `cargo build --release -p silt-cli && just build-ext` |
| **JS / TS (Node.js & Bun)** (`@shiroemons/silt`) | [`sdks/js`](../sdks/js/README.md) | Not yet on npm (`package.json` ready) | Local path (`npm i /path/to/silt/sdks/js`) or `git` dependency |
| **WebAssembly** (`@shiroemons/silt-wasm`) | [`sdks/wasm`](../sdks/wasm/README.md) | Not yet on npm (requires `just build-wasm` to generate `pkg/`) | Run `just build-wasm`, then `npm i /path/to/silt/sdks/wasm` |
| **Algolia InstantSearch** (`@shiroemons/silt-instantsearch`) | [`sdks/instantsearch`](../sdks/instantsearch/README.md) | Not yet on npm (`package.json` ready, zero dependencies) | Local path (`npm i /path/to/silt/sdks/instantsearch`) or direct ESM import |
| **Go** (`github.com/shiroemons/silt/sdks/go`) | [`sdks/go`](../sdks/go/README.md) | Go module ready (`sdks/go/v*` submodule tag not pushed yet) | `go get github.com/shiroemons/silt/sdks/go@main` (or `replace` local path) |
| **Ruby** (`silt-search`) | [`sdks/ruby`](../sdks/ruby/README.md) | `.gemspec` ready; not yet on RubyGems.org | Bundler `gem "silt-search", github: "shiroemons/silt", glob: "sdks/ruby/*.gemspec"` or local `gem build` |
| **Rust** (`silt-engine`, `silt-rusqlite`) | [`sdks/rust`](../sdks/rust/README.md) | Not yet on crates.io | `Cargo.toml` `git = "https://github.com/shiroemons/silt"` or local `path` |

---

## Direct SQLite SQL API

Load `libsilt.so` / `libsilt.dylib` directly from the `sqlite3` CLI or any SQLite client:

```sql
-- Load the extension (use target/release-ext/libsilt.dylib on macOS)
.load /usr/local/lib/libsilt.so sqlite3_silt_init

-- Open an immutable .silt snapshot under an alias (O(1) mmap)
SELECT silt_open('catalog', '/data/catalog.silt');

-- Full JSON search response (hits, total_hits, facet counts, optional explain)
SELECT silt_search('catalog', '{"q":"まぐかっぷ","facets":["category_id"],"limit":20}');

-- Hybrid live-stock JOIN using the silt_hits table-valued function
SELECT h.rank, i.id, i.title, i.stock, h.score
FROM silt_hits('catalog', '{"q":"まぐかっぷ","limit":50}') AS h
JOIN items AS i ON i.id = h.doc_id
WHERE i.stock > 0 AND i.is_deleted = 0
ORDER BY h.rank ASC
LIMIT 20;

-- Zero-downtime hot reload after swapping in a new snapshot
SELECT silt_reload('catalog', '/data/catalog_v2.silt');

-- Inspect or close
SELECT silt_info('catalog');
SELECT silt_close('catalog');
```

---

## Docker / Distroless Deployment

Copy `silt` and `libsilt.so` from the multi-arch `FROM scratch` artifact image (`ghcr.io/shiroemons/silt:v0.2`) into a locked-down `gcr.io/distroless/cc-debian12:nonroot` container — see [docker/examples/Dockerfile.distroless](../docker/examples/Dockerfile.distroless):

```dockerfile
# syntax=docker/dockerfile:1.10
FROM ghcr.io/shiroemons/silt:v0.2 AS silt

FROM scratch AS index-builder
COPY --from=silt /usr/local/bin/silt /silt
COPY schema.toml app.sqlite /work/
RUN ["/silt", "build", "--config", "/work/schema.toml", "--source", "/work/app.sqlite", "--out", "/work/catalog.silt"]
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
