<h1 align="center">sqlite-silt</h1>

<p align="center">
  <strong>Typo-tolerant search for Japanese and English catalogs, in one read-only file.</strong><br>
  Pure Rust. No search daemon. Runs in SQLite, containers, browsers, and mobile apps.
</p>

<p align="center">
  <strong>English</strong> ·
  <a href="https://github.com/shiroemons/sqlite-silt/blob/main/README.ja.md">日本語</a>
</p>

<p align="center">
  <a href="https://github.com/shiroemons/sqlite-silt/actions/workflows/ci.yml"><img alt="CI" src="https://github.com/shiroemons/sqlite-silt/actions/workflows/ci.yml/badge.svg?branch=main"></a>
  <a href="https://github.com/shiroemons/sqlite-silt/actions/workflows/ci-macos.yml"><img alt="macOS CI" src="https://github.com/shiroemons/sqlite-silt/actions/workflows/ci-macos.yml/badge.svg?branch=main"></a>
  <a href="https://github.com/shiroemons/sqlite-silt/releases/latest"><img alt="Latest release" src="https://img.shields.io/github/v/release/shiroemons/sqlite-silt?logo=github"></a>
  <a href="https://github.com/shiroemons/sqlite-silt#license"><img alt="License: MIT OR Apache-2.0" src="https://img.shields.io/crates/l/silt-engine"></a>
  <a href="https://github.com/shiroemons/sqlite-silt/blob/main/rust-toolchain.toml"><img alt="Minimum supported Rust version" src="https://img.shields.io/crates/msrv/silt-engine?logo=rust"></a>
  <br>
  <a href="https://crates.io/crates/silt-engine"><img alt="crates.io" src="https://img.shields.io/crates/v/silt-engine?logo=rust"></a>
  <a href="https://docs.rs/silt-engine"><img alt="docs.rs" src="https://img.shields.io/docsrs/silt-engine?logo=docsdotrs"></a>
  <a href="https://www.npmjs.com/package/@shiroemons/silt"><img alt="npm" src="https://img.shields.io/npm/v/%40shiroemons%2Fsilt?logo=npm"></a>
  <a href="https://rubygems.org/gems/silt-search"><img alt="RubyGems" src="https://img.shields.io/gem/v/silt-search?logo=rubygems"></a>
  <a href="https://github.com/shiroemons/sqlite-silt/pkgs/container/sqlite-silt"><img alt="Container image" src="https://img.shields.io/badge/ghcr.io-sqlite--silt-2496ED?logo=docker&logoColor=white"></a>
</p>

<p align="center">
  <a href="https://shiroemons.github.io/sqlite-silt/">Overview (日本語)</a> ·
  <a href="https://sqlite-silt.shiroemons.workers.dev/"><strong>Live demo</strong></a> ·
  <a href="#quick-start">Quick start</a> ·
  <a href="#use-it-from-your-app">SDKs</a> ·
  <a href="#performance">Performance</a> ·
  <a href="#documentation">Documentation</a>
</p>

Silt compiles your data into a single immutable `.silt` file and searches it from inside your app. On a catalog of 1 million products, a filtered query with three facet counts takes 1.6 ms (p99) and 8.2 MB of private memory.

```mermaid
flowchart LR
    data["SQLite, JSON, JSONL,<br/>CSV, TSV, or Excel"] --> build["silt build"]
    build --> file[("catalog.silt<br/>read-only, encrypted")]
    file --> serve["silt serve<br/>HTTP API and playground"]
    file --> ext["SQLite extension<br/>JS, Go, Ruby, Rust"]
    file --> native["Embedded engine<br/>Rust, Swift, Android"]
    file --> wasm["WebAssembly<br/>browser, edge, Node.js"]
    ext <-->|"JOIN live stock"| db[("app.sqlite")]
```

## Highlights

- **Japanese and English matching**: kana and width folding, matches inside kana compounds, kanji compounds, and English words, the same words with or without spaces, old forms of kanji and other ways to write a word (`渡辺` finds `渡邊`), whole words of a longer term (`usb cable` finds `USB-C cable`), typo tolerance, and model numbers that stay intact.
- **Filters and facets**: boolean filters, numeric ranges, hierarchical facets, geo search, variant grouping, and sorting.
- **Ranking you can control and explain**: field weights, boosts, pinning, exclusion, diversity, query rules, and a score breakdown per hit.
- **Algolia InstantSearch compatible**: use the existing `instantsearch.js`, React, and Vue widgets against your own index, over HTTP or entirely in the browser.
- **No SQL required**: queries are JSON. SQL is there when you want to `JOIN` hits with live rows.
- **Search logs**: `silt serve --search-log` writes every search and click as a line of JSON, and `silt report` shows the queries without results or clicks. There is no log unless you ask for it.
- **Encrypted by default**: `silt build` writes XChaCha20-Poly1305 files. Opening a corrupted file returns an error instead of crashing your process.

These queries run against the 12 sample products used in the quick start:

| Query | Top match | What made it match |
| :--- | :--- | :--- |
| `まぐかっぷ` | 陶器 マグカップ 300ml | Hiragana and katakana are equal |
| `カップ` | コーヒーカップ, マグカップ | Matches inside a kana compound |
| `book` | MacBook Pro 14インチ M4 | Matches inside an English word |
| `ＭＡＣＢＯＯＫ` | MacBook Pro 14インチ M4 | Full-width and half-width are equal |
| `mac book` | MacBook Pro 14インチ M4 | Same word without the space |
| `mabcook` | MacBook Pro 14インチ M4 | One typo |
| `WH-1000XM5` | ソニー WH-1000XM5 | Model numbers stay intact |

To search within product codes, order numbers, or other ASCII terms, set `ascii_substring = true` in the column's `[[fields.text]]` entry and rebuild. For example, `XM5`, `00XM`, and `1000` all find `WH-1000XM5`. The [schema guide][schema-guide] shows how to limit this matching to selected columns.

### Is Silt a good fit?

| You need | Fit | Notes |
| :--- | :---: | :--- |
| Search over 10K–5M short documents | ✅ | Products, places, titles, FAQ entries |
| Low-memory or scale-to-zero containers | ✅ | Plaintext files open in under 1 ms with `mmap` |
| Offline search in a browser or mobile app | ✅ | Ship the `.silt` file with the app |
| Stock or prices that change all the time | ✅ | Keep them in SQLite and `JOIN` at query time |
| New documents searchable right after `INSERT` | ❌ | Rebuild the file, then hot-reload it |
| Long documents (tens of KB each) | ❌ | Snippets and ranking are tuned for short text |
| Vector search, or a distributed cluster | ❌ | Out of scope |

## Quick start

**1. Install the CLI** on macOS or Linux:

```bash
curl -fsSL https://raw.githubusercontent.com/shiroemons/sqlite-silt/main/scripts/install.sh | sh
```

On Windows, run this in PowerShell:

```powershell
irm https://raw.githubusercontent.com/shiroemons/sqlite-silt/main/scripts/install.ps1 | iex
```

**2. Build an index** from the sample catalog. Silt infers the schema from the file:

```bash
curl -fsSLO https://raw.githubusercontent.com/shiroemons/sqlite-silt/main/examples/data/catalog.jsonl
silt build --source catalog.jsonl --store --out catalog.silt
```

**3. Search it**:

```bash
silt query catalog.silt --key-file catalog.silt.key '{
  "q": "まぐかっぷ",
  "filter": { "price_yen": { "lte": 3000 } },
  "facets": ["category_id"],
  "attributes_to_retrieve": ["title", "price_yen"],
  "highlight": true
}'
```

<details>
<summary>Response (shortened)</summary>

```json
{
  "hits": [
    {
      "external_id": 101,
      "score": 2.3188963393726727,
      "fields": { "price_yen": 1800, "title": "陶器 マグカップ 300ml" },
      "highlights": { "title": "陶器 <em>マグカップ</em> 300ml" }
    },
    {
      "external_id": 102,
      "score": 2.2967679223243636,
      "fields": { "price_yen": 2200, "title": "耐熱 ガラス まぐかっぷ 350ml" },
      "highlights": { "title": "耐熱 ガラス <em>まぐかっぷ</em> 350ml" }
    }
  ],
  "total_hits": 2,
  "facets": { "category_id": [{ "value": 10, "count": 2 }] }
}
```

</details>

**4. Serve it** over HTTP, then open the playground at <http://127.0.0.1:7700>:

```bash
silt serve catalog.silt --key-file catalog.silt.key --alias catalog
```

> [!IMPORTANT]
> `silt build` encrypts the index and writes the key to `catalog.silt.key`. Keep that file out of version control and container images. Pass `--no-encrypt` to write a plaintext file that opens with `mmap`.

PowerShell and `cmd.exe` handle quotes in inline JSON differently. On Windows, put the query in a file and pass `--query-file query.json` instead.

For your own data, run `silt init --source app.sqlite --out schema.toml` to get a commented schema that [editors can complete and check][schema-editor], then tune weights, facets, synonyms, and search defaults with the [schema guide][schema-guide]. `silt build --check` tells you if the schema does not fit your data.

## Installation

| Platform | Architectures | CLI | SQLite extension |
| :--- | :--- | :--- | :--- |
| macOS 13+ | arm64, amd64 | `silt` | `libsilt.dylib` |
| Linux | arm64, amd64 | `silt` (static) | `libsilt.so` (glibc, Debian 12+) |
| Windows | arm64, amd64 | `silt.exe` | `silt.dll` |

- **Install script**: set `SILT_INSTALL_EXT=1` for `install.sh` to install the SQLite extension as well. `install.ps1` always installs it.
- **Archives**: download them with SHA-256 checksums from [GitHub Releases][releases].
- **Cargo**: `cargo install silt-cli` (Rust 1.100.1 or later).
- **Container image**: copy the binaries from `ghcr.io/shiroemons/sqlite-silt:0.26` into your own image. See [Deploy in a container](#deploy-in-a-container).

## Use it from your app

| Platform | Package | Install |
| :--- | :--- | :--- |
| [Rust][sdk-rust] | [![silt-engine](https://img.shields.io/crates/v/silt-engine)](https://crates.io/crates/silt-engine) | `cargo add silt-engine` |
| [Rust with SQLite][sdk-rust] ¹ | [![silt-rusqlite](https://img.shields.io/crates/v/silt-rusqlite)](https://crates.io/crates/silt-rusqlite) | `cargo add silt-rusqlite` |
| [Node.js 22.13+ and Bun][sdk-js] ¹ | [![@shiroemons/silt](https://img.shields.io/npm/v/%40shiroemons%2Fsilt)](https://www.npmjs.com/package/@shiroemons/silt) | `npm install @shiroemons/silt` |
| [Browser, edge, and Deno][sdk-wasm] | [![@shiroemons/silt-wasm](https://img.shields.io/npm/v/%40shiroemons%2Fsilt-wasm)](https://www.npmjs.com/package/@shiroemons/silt-wasm) | `npm install @shiroemons/silt-wasm` |
| [Algolia InstantSearch][sdk-instantsearch] | [![@shiroemons/silt-instantsearch](https://img.shields.io/npm/v/%40shiroemons%2Fsilt-instantsearch)](https://www.npmjs.com/package/@shiroemons/silt-instantsearch) | `npm install @shiroemons/silt-instantsearch` |
| [Ruby 3.1+][sdk-ruby] ¹ | [![silt-search](https://img.shields.io/gem/v/silt-search)](https://rubygems.org/gems/silt-search) | `gem install silt-search` |
| [Go 1.22+][sdk-go] ¹ | Go module | `go get github.com/shiroemons/sqlite-silt/sdks/go@main` |
| [iOS 15+, iPadOS 15+, macOS 13+][sdk-swift] | Swift package | Build with `just build-xcframework` |
| [Android API 24+][sdk-android] | Gradle module | Build with `just build-android` |
| Any other language | [HTTP API][http-api] | `silt serve` |

¹ Loads the native SQLite extension. Install it first, and set `SILT_LIB_PATH` if it is not in `/usr/local/lib`.

What each runtime supports:

| | `silt serve` | SQLite extension | Rust engine | WebAssembly | Swift, Android |
| :--- | :---: | :---: | :---: | :---: | :---: |
| Plaintext files with `mmap` | ✅ | ✅ | ✅ | In memory | ✅ |
| Encrypted files | ✅ | ✅ | ✅ | ✅ | ✅ |
| `JOIN` with live SQLite rows | – | ✅ | – | ✅ ² | – |
| Hot reload under an alias | ✅ ³ | ✅ | – | ✅ | ✅ |
| InstantSearch adapter | ✅ | ✅ ⁴ | – | ✅ | – |

² With `sql.js`, `wa-sqlite`, or `@sqlite.org/sqlite-wasm`. ³ Needs `--allow-reload`. ⁴ In Node.js and Bun, for server-side rendering.

### Search from TypeScript

Set `SILT_KEY` to the contents of `catalog.silt.key`:

```ts
import { DatabaseSync } from "node:sqlite";
import { loadSilt } from "@shiroemons/silt";

const db = new DatabaseSync(":memory:", { allowExtension: true });
const silt = loadSilt(db);
silt.openEncrypted("catalog", "catalog.silt", process.env.SILT_KEY!);

const res = silt.search("catalog", {
  q: "まぐかっぷ",
  filter: { price_yen: { gte: 500, lte: 5000 } },
  sort: ["price_yen:asc"],
  facets: ["category_id"],
  attributes_to_retrieve: ["title", "price_yen"],
});
```

### Join hits with live rows

Keep values that change often in SQLite. The `silt_hits` table function returns ranked IDs that you can join like any other table:

```sql
SELECT h.rank, i.id, i.title, i.stock
FROM silt_hits('catalog', '{"q":"まぐかっぷ","limit":50}') AS h
JOIN items AS i ON i.id = h.doc_id
WHERE i.stock > 0
ORDER BY h.rank
LIMIT 20;
```

The [SQL API][sql-api] also covers opening, reloading, and inspecting indexes.

### Connect Algolia InstantSearch

`silt serve` answers the Algolia multi-query protocol, so the standard widgets work with a different search client:

```js
import instantsearch from "instantsearch.js";
import { createSiltHttpSearchClient } from "@shiroemons/silt-instantsearch";

const search = instantsearch({
  indexName: "catalog",
  searchClient: createSiltHttpSearchClient({ url: "http://127.0.0.1:7700" }),
});
```

| Area | Supported widgets |
| :--- | :--- |
| Search and results | `searchBox`, `hits`, `infiniteHits`, `pagination`, `highlight`, `snippet`, `stats` |
| Facets | `refinementList`, `menu`, `hierarchicalMenu`, `breadcrumb`, `ratingMenu`, `toggleRefinement`, `dynamicWidgets` |
| Ranges and location | `rangeInput`, `rangeSlider`, `numericMenu`, `geoSearch` |
| Sorting and rules | `sortBy`, `relevantSort`, `queryRuleCustomData`, `queryRuleContext` |

If the page comes from another origin, start `silt serve` with `--cors-origin`. The [roadmap][roadmap] lists every supported parameter. To run the search entirely in the browser, use `createSiltWasmSearchClient` from the [InstantSearch adapter][sdk-instantsearch].

## Performance

Measured with v0.26.1 on Apple silicon, using a synthetic Japanese and English product catalog of about 450 bytes per document and a warm page cache. Query and build times are medians of repeated runs. Other apps were using the CPU at the same time, so expect slightly shorter times on an idle machine. In runs that alternated between the two versions, queries and builds took about the same time as with v0.24.1 or slightly less.

| | Target (1M) | 1M plaintext | 1M encrypted | 5M plaintext |
| :--- | ---: | ---: | ---: | ---: |
| Query with filter and 3 facets, p99 | < 10 ms | **1.43 ms** | **1.49 ms** | **7.87 ms** |
| Query with 1–2 typos, p99 | < 15 ms | **0.94 ms** | **0.93 ms** | **4.38 ms** |
| Opening the file | < 10 ms ⁵ | **0.11 ms** | **105 ms** | **0.10 ms** |
| Memory while querying ⁶ | ≤ 128 MB | **8.2 MB** | **74.9 MB** | **30.3 MB** |
| Building the index | ≤ 30 s | **4.15 s** | **4.25 s** | **20.90 s** |
| File size ⁷ | ≤ 1.5x source | **66.6 MB** (0.15x) | **66.6 MB** (0.15x) | **332.8 MB** (0.15x) |

- ⁵ For plaintext files. Encrypted files are decrypted into memory when they are opened, so the time grows with file size: 10.6 ms at 100K documents. The 5M time is from a process that only opens and queries the file. In the process that has just built the index, it is 0.1–2.0 ms.
- ⁶ Peak private memory of a process that only opens and queries the file. Plaintext files also use the operating system's page cache.
- ⁷ Without stored fields. The synthetic catalog has a small vocabulary, so expect a larger file for real data.

Run `just bench-encrypted 1m` or `just bench-5m` to reproduce these numbers. [Benchmarks][benchmarks] has the full results.

## How it works

Every query goes through the same six stages:

```mermaid
flowchart LR
    normalize["Normalize<br/>and tokenize"] --> expand["Expand terms<br/>prefix, typo, synonym"]
    expand --> filter["Filter and count<br/>Roaring bitmaps"]
    filter --> retrieve["Retrieve top K<br/>BM25F, Block-Max WAND"]
    retrieve --> rerank["Re-rank<br/>boosts and rules"]
    rerank --> finish["Diversify, pin,<br/>and explain"]
```

A `.silt` file is the same on every platform: an index built on an Arm Mac opens unchanged on x86-64 Linux, in a browser, or on a phone. To check the optimized engine, tests compare its hits, scores, and facet counts with a brute-force reference engine. [Architecture][architecture] explains each stage.

### File compatibility

To shrink the index, update all readers and rebuild with `silt build --compact` or set `compact = true` at the top of the schema. This reduced the [1 million item benchmark](docs/compact-index.ja.md) from 66.6 MB to 46.6 MB with the same search results. Savings depend on the vocabulary and the range of integer values.

New versions open indexes built by older ones. An older version rejects a file that uses a feature it does not know, so upgrade readers before you rebuild, or turn the feature off:

| Feature | On by default | Oldest version that can read it | Turn it off with |
| :--- | :---: | :--- | :--- |
| Compressed stored fields | ✅ | v0.8.0 | `--no-compress-stored` |
| [Compact term tables and integer columns](docs/format-spec.md#compact-tables) | – | v0.26.0 | Omit `--compact` and leave `compact = false` |
| Matching inside kana compounds | ✅ | v0.7.0 | `--no-kana-infix` |
| Matching inside English words | ✅ | v0.7.0 ⁸ | `--no-ascii-infix` |
| Matching inside kanji compounds | ✅ | v0.7.0 ⁹ | `--no-kanji-infix` |
| ASCII substring matching by field | – | v0.25.0 | Omit `ascii_substring` on all fields |
| Positions for exact phrases and split words | – | v0.5.0 ¹⁰ | Leave out `--positions` |
| Encryption | ✅ | v0.3.0 | `--no-encrypt` |

⁸ Versions up to v0.8.0 open the file but match only from the start of a word.

⁹ Versions up to v0.17.0 open the file but match three or more kanji only from the start of a compound.

¹⁰ Versions up to v0.18.0 open the file but use the positions only for phrases.

## Deploy in a container

The image `ghcr.io/shiroemons/sqlite-silt` holds only the static CLI and the SQLite extension, for `linux/amd64` and `linux/arm64`. Copy what you need into your own image:

```dockerfile
FROM gcr.io/distroless/cc-debian12:nonroot
COPY --from=ghcr.io/shiroemons/sqlite-silt:0.26 /usr/local/bin/silt /usr/local/bin/silt
COPY --from=ghcr.io/shiroemons/sqlite-silt:0.26 /usr/local/lib/libsilt.so /usr/local/lib/libsilt.so
```

The [deployment guide][deployment] shows how to build the index in the same Dockerfile and run with a read-only file system.

> [!WARNING]
> Before you expose `silt serve` to the internet, turn on `--strict-public`, `--api-key`, `--disable-playground`, and `--disable-introspection`. If the index has fields that visitors must not see, list only the public ones in `--allowed-attributes`; without it, all of them are public. The [security guide][security] explains what these options protect and how to handle keys in mobile apps.

## Examples

Clone the repository and run any of these with [`just`](https://github.com/casey/just):

| Command | What it shows | Documents |
| :--- | :--- | ---: |
| `just example-serve` | HTTP API and playground | 10K |
| `just example-open-data` | InstantSearch UI over GeoNames Japan | 40 |
| `just example-open-data-full` | The same UI with the full download | ~104K |
| `just example-japan-post` | InstantSearch UI over Japanese postal codes | ~124K |
| `just example-wasm-browser` | Search and SQLite `JOIN` inside the browser | 10K |
| `just example-scale` | SQLite `LIKE`, native Silt, and WebAssembly compared | 100K |
| `just example-node` | Node.js with the SQLite extension | 12 |

[More examples][examples] cover the CLI, Rust, Bun, Go, Ruby, and WebAssembly in Node.js.

## Documentation

| Guide | Read it to |
| :--- | :--- |
| [Schema guide][schema-guide] | Turn your columns into searchable fields, facets, and sort keys |
| [Query specification][query-spec] | Look up query options, scoring, rules, and HTTP endpoints |
| [Configuration][configuration] | Choose where each setting belongs, and limit the queries of clients |
| [Search log][search-log] | See what users search for, on servers, Cloudflare Workers, and in apps |
| [Search log on Cloudflare][search-log-cloudflare] | Put searches and clicks into Workers Logs, also from a static site |
| [Deployment][deployment] | Use the SQL API and ship Silt in containers |
| [Security][security] | Understand the threat model, encryption, and server hardening |
| [Architecture][architecture] | Learn how indexing, querying, and hot reload work |
| [File format][format-spec] | Read or write `.silt` files byte by byte |
| [Roadmap][roadmap] | See InstantSearch coverage and what is out of scope |
| [llms.txt][llms] | Give an AI assistant an index of these documents |

## Development

You need Rust 1.100.1, [`just`](https://github.com/casey/just), [`cargo-nextest`](https://nexte.st), [`cargo-deny`](https://github.com/EmbarkStudios/cargo-deny), and a `sqlite3` that can load extensions. The `sqlite3` bundled with macOS cannot, so run `brew install sqlite` there.

```bash
just check        # Format, Clippy, tests, dependency audit, and docs. Run before every commit.
just test-sdks    # JavaScript, InstantSearch, Go, Ruby, and Rust SDKs
just test-wasm    # WebAssembly build and SQLite Wasm adapter
just test-docker  # Locked-down distroless container
```

```mermaid
flowchart TD
    cli["silt-cli"] --> builder["silt-builder"]
    cli --> engine["silt-engine"]
    builder --> engine
    sqlite["silt-sqlite"] --> engine
    ffi["silt-ffi"] --> engine
    wasm["silt-wasm"] --> engine
    rusqlite["silt-rusqlite"] --> engine
    rusqlite -.->|"loads at run time"| sqlite
```

Read [AGENTS.md][agents] before you open a pull request. It covers the crate boundaries, the rules on `unsafe` and panics, and the tests that a ranking change must pass.

## License

Licensed under either [MIT][license-mit] or [Apache-2.0][license-apache], at your option.

<!-- crates.io resolves relative links against each crate's directory, so links to repository files must be absolute. -->

[agents]: https://github.com/shiroemons/sqlite-silt/blob/main/AGENTS.md
[architecture]: https://github.com/shiroemons/sqlite-silt/blob/main/docs/architecture.md
[benchmarks]: https://github.com/shiroemons/sqlite-silt/blob/main/benchmarks/README.md
[configuration]: https://github.com/shiroemons/sqlite-silt/blob/main/docs/configuration.md
[deployment]: https://github.com/shiroemons/sqlite-silt/blob/main/docs/deployment.md
[examples]: https://github.com/shiroemons/sqlite-silt/blob/main/examples/README.md
[format-spec]: https://github.com/shiroemons/sqlite-silt/blob/main/docs/format-spec.md
[http-api]: https://github.com/shiroemons/sqlite-silt/blob/main/docs/query-spec.md#embedded-http-api-silt-serve
[license-apache]: https://github.com/shiroemons/sqlite-silt/blob/main/LICENSE-APACHE
[license-mit]: https://github.com/shiroemons/sqlite-silt/blob/main/LICENSE-MIT
[llms]: https://github.com/shiroemons/sqlite-silt/blob/main/llms.txt
[query-spec]: https://github.com/shiroemons/sqlite-silt/blob/main/docs/query-spec.md
[releases]: https://github.com/shiroemons/sqlite-silt/releases
[roadmap]: https://github.com/shiroemons/sqlite-silt/blob/main/docs/roadmap.md
[schema-guide]: https://github.com/shiroemons/sqlite-silt/blob/main/docs/schema-guide.md
[schema-editor]: https://github.com/shiroemons/sqlite-silt/blob/main/docs/schema-guide.md#let-your-editor-help
[sdk-android]: https://github.com/shiroemons/sqlite-silt/blob/main/sdks/android/README.md
[sdk-go]: https://github.com/shiroemons/sqlite-silt/blob/main/sdks/go/README.md
[sdk-instantsearch]: https://github.com/shiroemons/sqlite-silt/blob/main/sdks/instantsearch/README.md
[sdk-js]: https://github.com/shiroemons/sqlite-silt/blob/main/sdks/js/README.md
[sdk-ruby]: https://github.com/shiroemons/sqlite-silt/blob/main/sdks/ruby/README.md
[sdk-rust]: https://github.com/shiroemons/sqlite-silt/blob/main/sdks/rust/README.md
[sdk-swift]: https://github.com/shiroemons/sqlite-silt/blob/main/sdks/swift/README.md
[sdk-wasm]: https://github.com/shiroemons/sqlite-silt/blob/main/sdks/wasm/README.md
[search-log]: https://github.com/shiroemons/sqlite-silt/blob/main/docs/search-log.md
[search-log-cloudflare]: https://github.com/shiroemons/sqlite-silt/blob/main/docs/search-log-cloudflare.md
[security]: https://github.com/shiroemons/sqlite-silt/blob/main/docs/security.md
[sql-api]: https://github.com/shiroemons/sqlite-silt/blob/main/docs/deployment.md#direct-sqlite-sql-api
