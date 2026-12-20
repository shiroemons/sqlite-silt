//! Thin SQLite loadable extension wrapping `silt-engine`.
//!
//! All FFI entry points MUST pass through [`ffi_panic_boundary`] so Rust panics
//! can never unwind across the C ABI boundary into SQLite.

use std::panic::{AssertUnwindSafe, catch_unwind};

/// Wraps an FFI handler body so any unexpected panic is converted into an error string.
///
/// # Errors
/// Returns `Err(String)` if the inner closure returns an error or panics.
pub fn ffi_panic_boundary<T, F>(f: F) -> Result<T, String>
where
    F: FnOnce() -> Result<T, String>,
{
    catch_unwind(AssertUnwindSafe(f))
        .unwrap_or_else(|_| Err("silt internal panic trapped at FFI boundary".to_owned()))
}

/// Extension version reported by `silt_info` and diagnostics.
#[must_use]
pub const fn extension_version() -> &'static str {
    env!("CARGO_PKG_VERSION")
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn traps_panics_cleanly() {
        let res: Result<(), String> = ffi_panic_boundary(|| {
            #[expect(clippy::panic, reason = "explicitly testing FFI panic boundary")]
            {
                panic!("boom");
            }
        });
        assert!(res.is_err());
    }
}
