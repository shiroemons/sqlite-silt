# Profiling Guide

How to find out where Silt spends time and memory, and how to prove that a change helps. Reading the code finds some waste, but only a profile shows which part matters.

None of these tools become dependencies of the workspace. Install them on your machine or run them in a container.

## 1. Choose a Tool

| Question | Tool | Works on |
| --- | --- | --- |
| Which functions use the CPU? | [samply](https://github.com/mstange/samply) | macOS, Linux, Windows |
| What allocates memory, and what is alive at the peak? | [dhat-rs](https://github.com/nnethercote/dhat-rs) | Everywhere |
| How often is a function called, and by whom? | [Callgrind](https://valgrind.org/docs/manual/cl-manual.html) | Linux, or a Linux container |
| Is the new version faster, and does it need less memory? | `silt bench`, `ab`, and `/usr/bin/time` | macOS, Linux |

`pprof` is mainly a tool for Go programs, and Instruments needs a full Xcode installation, so this guide does without them.

## 2. Build with Symbols

The release profile strips function names. The `profiling` profile has the same optimizations and keeps names and line numbers:

```bash
cargo build --profile profiling -p silt-cli
cargo install samply --locked
```

Create an index that is large enough to measure. `--save-index` keeps the one that `silt bench` generates:

```bash
target/profiling/silt bench --preset 1m --iterations 5 --save-index catalog.silt
```

## 3. CPU: samply

### The Benchmark Queries

```bash
samply record target/profiling/silt bench --index catalog.silt --iterations 1500
```

samply opens the Firefox Profiler when the program ends. Start with **Invert call stack** in the Call Tree, which lists the functions by the time they use themselves.

### Any Other Query

`silt query` opens the index, searches once, and ends, which is too short to profile. Serve the index and send the same query many times instead:

```bash
samply record target/profiling/silt serve catalog.silt --port 7700
```

In a second terminal, then stop the server with Ctrl-C:

```bash
echo '{"q":"まぐかっぷ","facets":["brand_id"],"limit":10}' > query.json
ab -k -c 1 -n 1500 -p query.json -T application/json http://127.0.0.1:7700/indexes/default/search
```

`ab` comes with macOS and with the `apache2-utils` package on Debian. It counts responses of a different length as failed, which happens because `processing_time_ms` varies. Only `Non-2xx responses` point to a real error.

### Building an Index

```bash
samply record target/profiling/silt build --config schema.toml --source items.jsonl --no-encrypt --out catalog.silt
```

### Reading the Result

- Optimized builds inline small functions, so time can show up in the caller. Look at the line numbers before you blame a function.
- `malloc`, `free`, `memmove`, and `bzero` near the top mean that a loop allocates or copies. Look for their callers.
- Profile several kinds of queries. A change that helps one often does nothing for the others.

## 4. Memory: dhat

The peak alone does not need a profiler:

```bash
/usr/bin/time -l target/release/silt build --config schema.toml --source items.jsonl --out catalog.silt   # macOS
/usr/bin/time -v target/release/silt build --config schema.toml --source items.jsonl --out catalog.silt   # Linux
```

dhat shows what the memory is used for. It replaces the global allocator, so it belongs in a small crate outside this repository:

```toml
[package]
name = "heap"
version = "0.0.0"
edition = "2024"

[dependencies]
dhat = "0.3"
silt-builder = { path = "../sqlite-silt/crates/silt-builder" }

[profile.release]
debug = "line-tables-only"

[workspace]
```

```rust
#[global_allocator]
static ALLOC: dhat::Alloc = dhat::Alloc;

fn main() -> Result<(), Box<dyn std::error::Error>> {
    let _profiler = dhat::Profiler::new_heap();
    let config = silt_builder::SchemaConfig::from_toml_file("schema.toml")?;
    silt_builder::build_from_path(&config, "items.jsonl", &Default::default(), "catalog.silt")?;
    Ok(())
}
```

`cargo run --release` prints the totals and writes `dhat-heap.json`. Open it in the [DHAT viewer](https://nnethercote.github.io/dh_view/dh_view.html) and sort by **At t-gmax** for the peak or by **Total (blocks)** for the number of allocations. Use about 30,000 rows, because dhat slows the program down a lot.

## 5. Call Counts: Callgrind

Use this to find work that is done twice. An optimized build inlines too much to count calls, so this needs the `dev` profile. Start a container in the root of the repository:

```bash
docker run --rm -it -v "$PWD":/src:ro -v silt-callgrind:/work -w /src rust:1.100.1-bookworm bash
```

Then run one search inside it:

```bash
apt-get update && apt-get install -y valgrind
export CARGO_TARGET_DIR=/work/target
cargo build --locked -p silt-cli
/work/target/debug/silt sample --preset 10k --out /work/catalog.silt
valgrind --tool=callgrind --callgrind-out-file=/work/callgrind.out \
  /work/target/debug/silt query /work/catalog.silt '{"q":"まぐかっぷ","filters":"price_yen < 5000","limit":5}'
callgrind_annotate --auto=no --inclusive=yes --tree=caller --threshold=100 /work/callgrind.out > /work/calls.txt
```

This prints the callers of a function, each with its number of calls such as `(2x)`:

```bash
awk -v RS= -v ORS='\n\n' '/ \* [^\n]*parse_algolia_filters \[/' /work/calls.txt
```

On ARM64, Callgrind takes many returns for recursive calls and adds `'2` to the names. The counts of the callers are still useful, but ignore the instruction totals of such entries. Remove the volume with `docker volume rm silt-callgrind` when you are done.

## 6. Measure the cost of distinct facet values

The number of unique labels matters even when a query never filters on that field. Opening a v1 index reads the JSON dictionaries and checks each bitmap directory entry. Consecutive keys can share a starting key and record number. Large, sorted dictionaries of unescaped strings can use offsets into the metadata in place of individual string allocations. The bitmap cache allocates pages of 128 slots on demand. Facet counts can read single-document values directly from the mapped bytes.

To isolate this cost, generate the SQLite sample with `silt sample --preset 1m --sqlite items.sqlite --out sample.silt`. Build two unencrypted indexes with a single text field `title`, integer facets `category_id`, `brand_id` and `color_id`, an `i64` fast field `price_yen`, and a string facet `code`. Use `id` as the primary key and this source query for the first build.

```sql
SELECT id, title, CAST(id % 10 AS TEXT) AS code,
       category_id, brand_id, color_id, price_yen
FROM items
```

For the second build, replace `id % 10` with `id`. This changes the number of labels from ten to one million. Compare `cold_open_ms` and `process_rss_mb` from `silt bench --index <file> --iterations 300` across fresh processes. RSS includes mapped pages touched by the benchmark queries. The standard queries leave `code` unused. Measure a separate query with `"facets": ["code"]` to include the cost of counting all its values.

To isolate the cost of the dictionary, build a third index with `id AS code` and an integer facet type. It has the same number of directory records as the million-label index. Compare the two on open, before requesting full metadata. In Rust, `Index::metadata()` materializes all dictionary strings on first use. Call `facet_fields()`, `string_facet_names()`, `stored_fields()` or `attribute_for_distinct()` when only field definitions are needed.

Compare a fresh process with repeated requests to the same server. Without a label filter, the first aggregation checks whether every value has exactly one document. If so, subsequent requests can stop as soon as they have enough values in the requested order. A `facet_query` searches labels before reading their bitmaps. Check peak RSS for all three cases.

```bash
silt query catalog.silt '{"limit":0,"facets":["code"],"facet_limit":3}'
silt query catalog.silt '{"limit":0,"facets":["code"],"facet_limit":3,"sort_facet_values_by":"alpha","filters":"category_id:10"}'
silt query catalog.silt '{"limit":0,"facets":["code"],"facet_limit":3,"facet_query":"9999"}'
```

## 7. Prove That a Change Helps

1. **Compare release builds of both versions.** Build the old one in its own worktree with `git worktree add --detach ../silt-before <commit>`, and use the same index file for both.
2. **Alternate between them.** Other programs and the temperature of the machine change the speed over time. Running one version first and the other one later measures that as well:

   ```bash
   for round in 1 2 3; do
     for dir in ../silt-before .; do
       "$dir/target/release/silt" bench --index catalog.silt --iterations 300 |
         jq -c --arg dir "$dir" '[$dir, .simple_filter_3facets.p50_ms, .typo_dist_1_2.p50_ms]'
     done
   done
   ```

3. **Repeat small differences.** A few percent are usually noise. Run more iterations before you accept or reject them.
4. **Compare the results, not only the time.** The responses have to be equal apart from `processing_time_ms`, and `cmp` has to find no difference between index files built with `--no-encrypt`, unless the change is meant to alter them.
5. **Look for regressions elsewhere.** Check other queries (text, browse, filters, facets, geo, sorting, `distinct`, `explain`), rare and common terms, small and large results, the build time, the peak memory, and the size of the binaries.
6. **Drop what does not help.** Do not keep a more complicated version without a measurable gain.

A faster version still has to pass the differential tests against the reference engine and `just check`, as [`AGENTS.md`](../AGENTS.md) requires. Leave `reference.rs` alone: it repeats the search logic on purpose, so that a mistake in the engine cannot hide.
