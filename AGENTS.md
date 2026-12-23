# AGENTS.md — Silt Development Rules

## Project Goal
Silt is a read-only, `mmap`-backed, high-speed search engine and SQLite loadable extension written in Pure Rust.
Target: 1M–10M short-to-medium documents (Japanese + ASCII first), p99 < 15ms, RSS < 128MB on low-cost VPS/containers, with typo tolerance, faceted filtering, merchandising, and score explainability.

## Container-First Deployment (Docker / Cloud Run / Fly.io)
Silt is designed to run embedded inside lightweight application containers without external search daemons:
- **Primary Runtime Targets**: Linux containers (`linux/amd64`, `linux/arm64`) based on glibc (`gcr.io/distroless/cc-debian12:nonroot`, `debian:bookworm-slim`).
- **Dual Link Strategy**:
  - `silt` CLI: static `musl` binary so it runs in `FROM scratch` and any container stage.
  - `libsilt.so`: glibc 2.28 compatible `cdylib` (`panic = "unwind"` for FFI `catch_unwind`), requiring only `libc`, `libgcc_s`, `libm`, `libdl`, `libpthread`.
- **Format Portability**: `.silt` files MUST be strictly architecture-independent (Little-Endian, fixed widths, 8-byte aligned sections) so indexes built on macOS ARM64 run identically on Linux x86_64 containers.
- **Cold-Start Friendly**: `silt_open` MUST perform O(1) header/TOC validation + `mmap` only (target < 10ms) to work seamlessly with scale-to-zero platforms like Cloud Run.
- **Distribution**: Publish a multi-arch `FROM scratch` GHCR artifact image (`ghcr.io/<your-org>/sqlite-silt`) containing `/usr/local/bin/silt` and `/usr/local/lib/libsilt.so`.

## Non-Goals (DO NOT IMPLEMENT in v1)
- Real-time SQLite `INSERT`/`UPDATE`/`DELETE` transactional sync or WAL integration.
- Full-text long-document highlighting/snippet optimization (tens of KB per doc).
- Built-in LLM inference or dense vector search.
- Distributed clustering, replication, or Web GUI.

## Architecture Boundaries
- `silt-engine`: Pure Rust, zero SQLite dependency, zero C dependency. Read-only search, scoring, merchandising, explain, and `SearchPolicy` guardrails.
- `silt-builder`: Offline `.silt` file generator (may use `rayon` and `rusqlite` for source extraction).
- `silt-cli`: Standalone CLI (`build`, `query`, `inspect`, `bench`, `serve`). Only crate where `anyhow` is allowed.
- `silt-sqlite`: Thin C-ABI SQLite loadable extension wrapping `silt-engine`. Keep search/ranking logic out of this crate.
- `silt-ffi`: Thin C-ABI (`silt.h`) + zero-dependency Android JNI crate wrapping `silt-engine` for embedding in iOS, iPadOS, macOS, and Android apps without SQLite.
- `silt-wasm`: Pure-Rust WebAssembly (`wasm-bindgen`) bindings wrapping `silt-engine` (`#![forbid(unsafe_code)]`).

## Mandatory Rust Guardrails
1. **No panics in library or FFI code**: Never use `unwrap()`, `expect()`, `panic!()`, `todo!()`, `unimplemented!()`, or unchecked `slice[i]`. Use `.get()`, checked/saturating arithmetic, and structured errors (`thiserror`).
2. **Isolate `unsafe`**:
   - `silt-builder`, `silt-cli`, `silt-wasm`, and `silt-ffi/src/core.rs` MUST keep `#![forbid(unsafe_code)]`.
   - `silt-engine` MUST keep `#![forbid(unsafe_code)]` on every module EXCEPT `src/mmap.rs`.
   - Only `silt-engine/src/mmap.rs`, `silt-sqlite`, and the thin FFI boundary modules `silt-ffi/src/{cabi,jni}.rs` may contain `unsafe`, each with `#[expect(unsafe_code, reason = "...")]` and a `// SAFETY:` block documenting every invariant.
3. **FFI panic boundary**: Every `extern "C"` or SQLite/JNI callback in `silt-sqlite` and `silt-ffi` MUST wrap execution in `std::panic::catch_unwind` and convert panics into structured error codes or Java exceptions.
4. **No silent lint bypasses**: Never add `#[allow(...)]`. If genuinely unavoidable, use `#[expect(lint_name, reason = "concrete justification")]`.
5. **Strong Newtypes**: Use `DocId(u32)`, `TermId(u32)`, `FieldId(u16)`, `ByteOffset(u64)` instead of raw integers across module boundaries.
6. **Zero-copy & low allocation**: Hot query paths (FST traversal, Block-Max WAND, Roaring intersection) must reuse `Scratch` buffers and avoid per-doc heap allocations.
7. **Untrusted file safety**: Opening a corrupted, truncated, or malicious `.silt` file MUST return `Err(SiltError::...)` and never panic or trigger UB.

## Verification Protocol
- Read `docs/architecture.md`, `docs/format-spec.md`, `docs/query-spec.md`, and `docs/milestones.md` before modifying core structures.
- Any optimization (block compression, WAND pruning, DFA, Roaring) MUST pass differential tests against the brute-force reference engine with 100% agreement on hits, scores (within `1e-5`), and facet counts.
- Before optimizing, profile with the tools in `docs/profiling.md` and keep only changes with a measured gain and no regression in other queries, memory, or file size.
- Run `just check` after every change. A task is NOT complete until `just check` passes with zero warnings.

## Release Protocol
- **Keep both READMEs in sync**: `README.ja.md` is the Japanese version of `README.md`. Apply every change to both files in the same commit, including the `ghcr.io/shiroemons/sqlite-silt:<major>.<minor>` tags in the release bump, the performance figures, and the link definitions.
- **English GitHub Release Notes**: Every `v*.*.*` release published on GitHub Releases MUST include clear, structured release notes in **English** (covering a brief summary, breaking/notable changes if any, categorized highlights/fixes based on the commits since the previous tag, and keeping the `**Full Changelog**` comparison link).
- Because `.github/workflows/release.yml` creates the initial release with auto-generated notes (which may only contain the `Full Changelog` link when commits are pushed directly to `main`), update the release body via `gh release edit <tag> --notes-file <file>` immediately after the release workflow finishes.
