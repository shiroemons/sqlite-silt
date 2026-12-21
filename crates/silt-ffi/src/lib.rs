//! Panic-safe C ABI and zero-dependency Android JNI bindings for embedding Silt
//! directly into iOS, iPadOS, macOS, and Android applications without SQLite.
//!
//! All core logic in [`core`] enforces `#![forbid(unsafe_code)]`. `unsafe` is strictly
//! isolated to the thin C-ABI ([`cabi`]) and Android JNI ([`jni`]) boundary modules,
//! where every `extern "C"` entry point traps panics via [`std::panic::catch_unwind`].

pub mod cabi;
pub mod core;
#[cfg(feature = "jni")]
pub mod jni;

pub use core::{FfiError, FfiIndex, FfiRegistry, FfiResult, StatusCode, ffi_version};
