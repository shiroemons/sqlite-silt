//! Panic-safe C ABI matching `include/silt.h` for iOS, iPadOS, macOS, and native C/C++ callers.
//!
//! Every `extern "C"` function wraps execution inside `ffi_panic_boundary` (`catch_unwind`) so
//! Rust panics can never unwind across the C ABI boundary.

#![expect(
    unsafe_code,
    reason = "C-ABI FFI entry points require #[unsafe(no_mangle)] and raw pointer conversion"
)]

use std::ffi::{CStr, CString, c_char};
use std::panic::{AssertUnwindSafe, catch_unwind};
use std::ptr;

use silt_engine::SiltKey;

use crate::core::{FfiError, FfiIndex, FfiRegistry, FfiResult, StatusCode};

/// Opaque C-ABI handle to a thread-safe [`FfiIndex`].
#[derive(Debug)]
pub struct SiltIndexHandle {
    inner: FfiIndex,
}

/// Opaque C-ABI handle to a thread-safe [`FfiRegistry`].
#[derive(Debug)]
pub struct SiltRegistryHandle {
    inner: FfiRegistry,
}

const VERSION_CSTR: &CStr =
    match CStr::from_bytes_with_nul(concat!(env!("CARGO_PKG_VERSION"), "\0").as_bytes()) {
        Ok(s) => s,
        Err(_) => c"0.0.0",
    };

/// Traps any unexpected Rust panic at the FFI boundary and converts it into [`StatusCode::Panic`].
fn ffi_panic_boundary<T, F>(f: F) -> FfiResult<T>
where
    F: FnOnce() -> FfiResult<T>,
{
    catch_unwind(AssertUnwindSafe(f)).unwrap_or_else(|_| {
        Err(FfiError::new(
            StatusCode::Panic,
            "silt internal panic trapped at C FFI boundary",
        ))
    })
}

fn alloc_c_string(mut text: String) -> *mut c_char {
    // Strip interior NUL bytes so CString::new never fails on arbitrary error messages.
    if text.as_bytes().contains(&0) {
        text.retain(|ch| ch != '\0');
    }
    CString::new(text).map_or(ptr::null_mut(), CString::into_raw)
}

unsafe fn init_out_ptr<T>(out: *mut *mut T) {
    if !out.is_null() {
        // SAFETY: Caller guarantees `out` is valid and writable when non-null.
        unsafe {
            *out = ptr::null_mut();
        }
    }
}

unsafe fn write_err(out_err: *mut *mut c_char, err: FfiError) -> i32 {
    if !out_err.is_null() {
        // SAFETY: Caller guarantees `out_err` is valid and writable when non-null.
        unsafe {
            *out_err = alloc_c_string(err.message);
        }
    }
    err.code.as_i32()
}

unsafe fn read_required_cstr<'a>(ptr: *const c_char, label: &str) -> FfiResult<&'a str> {
    if ptr.is_null() {
        return Err(FfiError::new(
            StatusCode::NullPtr,
            format!("{label} pointer must not be null"),
        ));
    }
    // SAFETY: Caller guarantees `ptr` points to a valid NUL-terminated C string for this call.
    let cstr = unsafe { CStr::from_ptr(ptr) };
    cstr.to_str().map_err(|err| {
        FfiError::new(
            StatusCode::InvalidUtf8,
            format!("{label} is not valid UTF-8: {err}"),
        )
    })
}

unsafe fn read_optional_cstr<'a>(ptr: *const c_char, label: &str) -> FfiResult<Option<&'a str>> {
    if ptr.is_null() {
        return Ok(None);
    }
    // SAFETY: Caller guarantees non-null `ptr` points to a valid NUL-terminated C string.
    unsafe { read_required_cstr(ptr, label).map(Some) }
}

unsafe fn read_byte_buffer(data: *const u8, len: usize) -> FfiResult<Vec<u8>> {
    // SAFETY: Caller guarantees `data` is valid for reads of `len` contiguous bytes.
    unsafe { borrow_byte_buffer(data, len).map(<[u8]>::to_vec) }
}

unsafe fn borrow_byte_buffer<'a>(data: *const u8, len: usize) -> FfiResult<&'a [u8]> {
    if len == 0 {
        return Ok(&[]);
    }
    if data.is_null() {
        return Err(FfiError::new(
            StatusCode::NullPtr,
            "data pointer must not be null when len > 0",
        ));
    }
    // SAFETY: Caller guarantees `data` is valid for reads of `len` contiguous bytes for this call.
    Ok(unsafe { std::slice::from_raw_parts(data, len) })
}

unsafe fn borrow_index<'a>(handle: *const SiltIndexHandle) -> FfiResult<&'a FfiIndex> {
    // SAFETY: Caller guarantees `handle` is either null or a live `SiltIndexHandle`.
    let opt = unsafe { handle.as_ref() };
    opt.map(|h| &h.inner).ok_or_else(|| {
        FfiError::new(
            StatusCode::NullPtr,
            "SiltIndexHandle pointer must not be null",
        )
    })
}

unsafe fn borrow_registry<'a>(handle: *const SiltRegistryHandle) -> FfiResult<&'a FfiRegistry> {
    // SAFETY: Caller guarantees `handle` is either null or a live `SiltRegistryHandle`.
    let opt = unsafe { handle.as_ref() };
    opt.map(|h| &h.inner).ok_or_else(|| {
        FfiError::new(
            StatusCode::NullPtr,
            "SiltRegistryHandle pointer must not be null",
        )
    })
}

unsafe fn finish_json_call<F>(out_json: *mut *mut c_char, out_err: *mut *mut c_char, f: F) -> i32
where
    F: FnOnce() -> FfiResult<String>,
{
    // SAFETY: Output pointers are checked for null inside `init_out_ptr`.
    unsafe {
        init_out_ptr(out_json);
        init_out_ptr(out_err);
    }
    let result = ffi_panic_boundary(|| {
        if out_json.is_null() {
            return Err(FfiError::new(
                StatusCode::NullPtr,
                "out_json pointer must not be null",
            ));
        }
        f()
    });
    match result {
        Ok(json_str) => {
            // SAFETY: `out_json` was verified non-null above.
            unsafe {
                *out_json = alloc_c_string(json_str);
            }
            StatusCode::Ok.as_i32()
        }
        Err(err) => {
            // SAFETY: `out_err` is checked for null inside `write_err`.
            unsafe { write_err(out_err, err) }
        }
    }
}

/// Returns a static NUL-terminated UTF-8 version string. Do not free the returned pointer.
#[unsafe(no_mangle)]
pub const extern "C" fn silt_version() -> *const c_char {
    VERSION_CSTR.as_ptr()
}

/// Frees a NUL-terminated UTF-8 string returned via `out_json` or `out_err`.
///
/// # Safety
/// `ptr` must be either null or a pointer previously returned by a `silt_*` function and not
/// already freed.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn silt_string_free(ptr: *mut c_char) {
    let _ = ffi_panic_boundary(|| {
        if !ptr.is_null() {
            // SAFETY: `ptr` was allocated by `CString::into_raw` in `alloc_c_string`.
            let _owned = unsafe { CString::from_raw(ptr) };
        }
        Ok(())
    });
}

/// Opens an immutable `.silt` file via read-only `mmap`.
///
/// # Safety
/// `path`, `out_handle`, and optional `out_err` must obey the C-ABI contract in `include/silt.h`.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn silt_index_open(
    path: *const c_char,
    verify: bool,
    out_handle: *mut *mut SiltIndexHandle,
    out_err: *mut *mut c_char,
) -> i32 {
    // SAFETY: Output pointers are checked for null inside `init_out_ptr`.
    unsafe {
        init_out_ptr(out_handle);
        init_out_ptr(out_err);
    }
    let result = ffi_panic_boundary(|| {
        if out_handle.is_null() {
            return Err(FfiError::new(
                StatusCode::NullPtr,
                "out_handle pointer must not be null",
            ));
        }
        // SAFETY: Caller provides a valid NUL-terminated `path` or null.
        let path_str = unsafe { read_required_cstr(path, "path")? };
        #[cfg(feature = "mmap")]
        {
            FfiIndex::open_path(path_str, verify)
        }
        #[cfg(not(feature = "mmap"))]
        {
            let _ = (path_str, verify);
            Err(FfiError::new(
                StatusCode::Open,
                "mmap feature is disabled in this build; use silt_index_from_bytes",
            ))
        }
    });
    match result {
        Ok(inner) => {
            let boxed = Box::new(SiltIndexHandle { inner });
            // SAFETY: `out_handle` was verified non-null above.
            unsafe {
                *out_handle = Box::into_raw(boxed);
            }
            StatusCode::Ok.as_i32()
        }
        Err(err) => {
            // SAFETY: `out_err` is checked for null inside `write_err`.
            unsafe { write_err(out_err, err) }
        }
    }
}

/// Opens an immutable `.silt` snapshot from an in-memory byte buffer.
///
/// # Safety
/// `data` must be readable for `len` bytes when `len > 0`; `out_handle` must be non-null.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn silt_index_from_bytes(
    data: *const u8,
    len: usize,
    verify: bool,
    out_handle: *mut *mut SiltIndexHandle,
    out_err: *mut *mut c_char,
) -> i32 {
    // SAFETY: Output pointers are checked for null inside `init_out_ptr`.
    unsafe {
        init_out_ptr(out_handle);
        init_out_ptr(out_err);
    }
    let result = ffi_panic_boundary(|| {
        if out_handle.is_null() {
            return Err(FfiError::new(
                StatusCode::NullPtr,
                "out_handle pointer must not be null",
            ));
        }
        // SAFETY: Caller guarantees `data[..len]` is valid for reads.
        let bytes = unsafe { read_byte_buffer(data, len)? };
        FfiIndex::from_bytes(bytes, verify)
    });
    match result {
        Ok(inner) => {
            let boxed = Box::new(SiltIndexHandle { inner });
            // SAFETY: `out_handle` was verified non-null above.
            unsafe {
                *out_handle = Box::into_raw(boxed);
            }
            StatusCode::Ok.as_i32()
        }
        Err(err) => {
            // SAFETY: `out_err` is checked for null inside `write_err`.
            unsafe { write_err(out_err, err) }
        }
    }
}

unsafe fn read_raw_key(key: *const u8, key_len: usize) -> FfiResult<SiltKey> {
    // SAFETY: Caller guarantees `key[..key_len]` is valid for reads.
    let bytes = unsafe { borrow_byte_buffer(key, key_len)? };
    SiltKey::from_raw_slice(bytes).map_err(|err| FfiError::new(StatusCode::Open, err.to_string()))
}

unsafe fn read_passphrase(passphrase: *const c_char) -> FfiResult<SiltKey> {
    // SAFETY: Caller guarantees `passphrase` is null or a valid NUL-terminated UTF-8 string.
    let pass_str = unsafe { read_required_cstr(passphrase, "passphrase")? };
    SiltKey::from_passphrase(pass_str)
        .map_err(|err| FfiError::new(StatusCode::Open, err.to_string()))
}

unsafe fn finish_open_handle<F>(
    out_handle: *mut *mut SiltIndexHandle,
    out_err: *mut *mut c_char,
    f: F,
) -> i32
where
    F: FnOnce() -> FfiResult<FfiIndex>,
{
    // SAFETY: Output pointers are checked for null inside `init_out_ptr`.
    unsafe {
        init_out_ptr(out_handle);
        init_out_ptr(out_err);
    }
    let result = ffi_panic_boundary(|| {
        if out_handle.is_null() {
            return Err(FfiError::new(
                StatusCode::NullPtr,
                "out_handle pointer must not be null",
            ));
        }
        f()
    });
    match result {
        Ok(inner) => {
            let boxed = Box::new(SiltIndexHandle { inner });
            // SAFETY: `out_handle` was verified non-null above.
            unsafe {
                *out_handle = Box::into_raw(boxed);
            }
            StatusCode::Ok.as_i32()
        }
        Err(err) => {
            // SAFETY: `out_err` is checked for null inside `write_err`.
            unsafe { write_err(out_err, err) }
        }
    }
}

/// Opens an encrypted (`SILTENC\0`) or plaintext `.silt` file using a 32-byte raw key.
///
/// # Safety
/// `path`, `key[..key_len]`, `out_handle`, and optional `out_err` must obey `include/silt.h`.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn silt_index_open_with_key(
    path: *const c_char,
    key: *const u8,
    key_len: usize,
    verify: bool,
    out_handle: *mut *mut SiltIndexHandle,
    out_err: *mut *mut c_char,
) -> i32 {
    // SAFETY: Pointer invariants checked inside helpers.
    unsafe {
        finish_open_handle(out_handle, out_err, || {
            let path_str = read_required_cstr(path, "path")?;
            let silt_key = read_raw_key(key, key_len)?;
            #[cfg(feature = "mmap")]
            {
                FfiIndex::open_path_with_key(path_str, &silt_key, verify)
            }
            #[cfg(not(feature = "mmap"))]
            {
                let _ = (path_str, silt_key, verify);
                Err(FfiError::new(
                    StatusCode::Open,
                    "mmap feature is disabled; use silt_index_from_bytes_with_key",
                ))
            }
        })
    }
}

/// Opens an encrypted (`SILTENC\0`) or plaintext `.silt` file using an Argon2id passphrase.
///
/// # Safety
/// `path`, `passphrase`, `out_handle`, and optional `out_err` must obey `include/silt.h`.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn silt_index_open_with_passphrase(
    path: *const c_char,
    passphrase: *const c_char,
    verify: bool,
    out_handle: *mut *mut SiltIndexHandle,
    out_err: *mut *mut c_char,
) -> i32 {
    // SAFETY: Pointer invariants checked inside helpers.
    unsafe {
        finish_open_handle(out_handle, out_err, || {
            let path_str = read_required_cstr(path, "path")?;
            let silt_key = read_passphrase(passphrase)?;
            #[cfg(feature = "mmap")]
            {
                FfiIndex::open_path_with_key(path_str, &silt_key, verify)
            }
            #[cfg(not(feature = "mmap"))]
            {
                let _ = (path_str, silt_key, verify);
                Err(FfiError::new(
                    StatusCode::Open,
                    "mmap feature is disabled; use silt_index_from_bytes_with_passphrase",
                ))
            }
        })
    }
}

/// Opens an encrypted or plaintext `.silt` buffer from memory using a 32-byte raw key.
///
/// # Safety
/// `data[..len]`, `key[..key_len]`, `out_handle`, and optional `out_err` must obey `include/silt.h`.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn silt_index_from_bytes_with_key(
    data: *const u8,
    len: usize,
    key: *const u8,
    key_len: usize,
    verify: bool,
    out_handle: *mut *mut SiltIndexHandle,
    out_err: *mut *mut c_char,
) -> i32 {
    // SAFETY: Pointer invariants checked inside helpers.
    unsafe {
        finish_open_handle(out_handle, out_err, || {
            let bytes = read_byte_buffer(data, len)?;
            let silt_key = read_raw_key(key, key_len)?;
            FfiIndex::from_bytes_with_key(bytes, &silt_key, verify)
        })
    }
}

/// Opens an encrypted or plaintext `.silt` buffer from memory using an Argon2id passphrase.
///
/// # Safety
/// `data[..len]`, `passphrase`, `out_handle`, and optional `out_err` must obey `include/silt.h`.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn silt_index_from_bytes_with_passphrase(
    data: *const u8,
    len: usize,
    passphrase: *const c_char,
    verify: bool,
    out_handle: *mut *mut SiltIndexHandle,
    out_err: *mut *mut c_char,
) -> i32 {
    // SAFETY: Pointer invariants checked inside helpers.
    unsafe {
        finish_open_handle(out_handle, out_err, || {
            let bytes = read_byte_buffer(data, len)?;
            let silt_key = read_passphrase(passphrase)?;
            FfiIndex::from_bytes_with_key(bytes, &silt_key, verify)
        })
    }
}

/// Returns `true` if `handle` was opened by decrypting a `SILTENC\0` encrypted envelope.
///
/// # Safety
/// `handle` must be null or a valid [`SiltIndexHandle`].
#[unsafe(no_mangle)]
pub unsafe extern "C" fn silt_index_is_encrypted(handle: *const SiltIndexHandle) -> bool {
    ffi_panic_boundary(|| {
        // SAFETY: Caller guarantees `handle` is null or valid.
        Ok(unsafe { handle.as_ref() }.is_some_and(|h| h.inner.is_encrypted()))
    })
    .unwrap_or(false)
}

/// Closes and frees a [`SiltIndexHandle`]. Passing null is a safe no-op.
///
/// # Safety
/// `handle` must be either null or a live handle returned by `silt_index_open` /
/// `silt_index_from_bytes` with no concurrent callers still using it.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn silt_index_close(handle: *mut SiltIndexHandle) {
    let _ = ffi_panic_boundary(|| {
        if !handle.is_null() {
            // SAFETY: `handle` was allocated via `Box::into_raw` and is exclusively owned here.
            let _owned = unsafe { Box::from_raw(handle) };
        }
        Ok(())
    });
}

/// Returns the number of indexed documents, or `0` if `handle` is null.
///
/// # Safety
/// `handle` must be null or a valid [`SiltIndexHandle`].
#[unsafe(no_mangle)]
pub unsafe extern "C" fn silt_index_doc_count(handle: *const SiltIndexHandle) -> u32 {
    ffi_panic_boundary(|| {
        // SAFETY: Caller guarantees `handle` is null or valid.
        Ok(unsafe { handle.as_ref() }.map_or(0, |h| h.inner.doc_count()))
    })
    .unwrap_or(0)
}

/// Returns the number of unique normalized vocabulary terms, or `0` if `handle` is null.
///
/// # Safety
/// `handle` must be null or a valid [`SiltIndexHandle`].
#[unsafe(no_mangle)]
pub unsafe extern "C" fn silt_index_term_count(handle: *const SiltIndexHandle) -> u32 {
    ffi_panic_boundary(|| {
        // SAFETY: Caller guarantees `handle` is null or valid.
        Ok(unsafe { handle.as_ref() }.map_or(0, |h| h.inner.term_count()))
    })
    .unwrap_or(0)
}

/// Verifies the full payload and every TOC section CRC32C checksum.
///
/// # Safety
/// `handle` must be a valid [`SiltIndexHandle`]; `out_err` may be null or writable.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn silt_index_verify(
    handle: *const SiltIndexHandle,
    out_err: *mut *mut c_char,
) -> i32 {
    // SAFETY: `out_err` is checked for null inside `init_out_ptr`.
    unsafe { init_out_ptr(out_err) };
    let result = ffi_panic_boundary(|| {
        // SAFETY: Caller guarantees `handle` is null or valid.
        let idx = unsafe { borrow_index(handle)? };
        idx.verify_payload()
    });
    match result {
        Ok(()) => StatusCode::Ok.as_i32(),
        Err(err) => {
            // SAFETY: `out_err` is checked for null inside `write_err`.
            unsafe { write_err(out_err, err) }
        }
    }
}

/// Returns index metadata JSON in `*out_json`.
///
/// # Safety
/// `handle` must be a valid [`SiltIndexHandle`]; `out_json` must be non-null.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn silt_index_info(
    handle: *const SiltIndexHandle,
    out_json: *mut *mut c_char,
    out_err: *mut *mut c_char,
) -> i32 {
    // SAFETY: Pointer invariants are checked by `finish_json_call` and `borrow_index`.
    unsafe {
        finish_json_call(out_json, out_err, || {
            let idx = borrow_index(handle)?;
            idx.info_json()
        })
    }
}

/// Returns numeric Fast Field `(min, max)` bounds JSON in `*out_json`.
///
/// # Safety
/// `handle` must be a valid [`SiltIndexHandle`]; `out_json` must be non-null.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn silt_index_fast_field_bounds(
    handle: *const SiltIndexHandle,
    out_json: *mut *mut c_char,
    out_err: *mut *mut c_char,
) -> i32 {
    // SAFETY: Pointer invariants are checked by `finish_json_call` and `borrow_index`.
    unsafe {
        finish_json_call(out_json, out_err, || {
            let idx = borrow_index(handle)?;
            idx.fast_field_bounds_json()
        })
    }
}

/// Executes `query_json` against `handle` and writes the `SearchResponse` JSON to `*out_json`.
///
/// # Safety
/// `handle` must be valid, `query_json` NUL-terminated UTF-8, and `out_json` non-null.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn silt_index_search(
    handle: *const SiltIndexHandle,
    query_json: *const c_char,
    out_json: *mut *mut c_char,
    out_err: *mut *mut c_char,
) -> i32 {
    // SAFETY: Pointer invariants are checked by helpers.
    unsafe {
        finish_json_call(out_json, out_err, || {
            let idx = borrow_index(handle)?;
            let q = read_required_cstr(query_json, "query_json")?;
            idx.search_json(q)
        })
    }
}

/// Executes `query_json` against `handle` after enforcing `policy_json` (null => default policy).
///
/// # Safety
/// `handle` must be valid, `query_json` NUL-terminated UTF-8, `policy_json` null or NUL-terminated
/// UTF-8, and `out_json` non-null.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn silt_index_search_with_policy(
    handle: *const SiltIndexHandle,
    query_json: *const c_char,
    policy_json: *const c_char,
    out_json: *mut *mut c_char,
    out_err: *mut *mut c_char,
) -> i32 {
    // SAFETY: Pointer invariants are checked by helpers.
    unsafe {
        finish_json_call(out_json, out_err, || {
            let idx = borrow_index(handle)?;
            let q = read_required_cstr(query_json, "query_json")?;
            let policy = read_optional_cstr(policy_json, "policy_json")?;
            idx.search_with_policy_json(q, policy)
        })
    }
}

/// Creates a new empty thread-safe [`SiltRegistryHandle`].
#[unsafe(no_mangle)]
pub extern "C" fn silt_registry_new() -> *mut SiltRegistryHandle {
    ffi_panic_boundary(|| {
        let boxed = Box::new(SiltRegistryHandle {
            inner: FfiRegistry::new(),
        });
        Ok(Box::into_raw(boxed))
    })
    .unwrap_or(ptr::null_mut())
}

/// Frees a [`SiltRegistryHandle`]. Passing null is a safe no-op.
///
/// # Safety
/// `handle` must be null or a live handle returned by `silt_registry_new` with no concurrent users.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn silt_registry_free(handle: *mut SiltRegistryHandle) {
    let _ = ffi_panic_boundary(|| {
        if !handle.is_null() {
            // SAFETY: `handle` was allocated via `Box::into_raw`.
            let _owned = unsafe { Box::from_raw(handle) };
        }
        Ok(())
    });
}

/// Opens a `.silt` file via `mmap` and registers it under `alias`.
///
/// # Safety
/// `handle`, `alias`, `path`, and `out_json` must obey `include/silt.h`.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn silt_registry_open(
    handle: *const SiltRegistryHandle,
    alias: *const c_char,
    path: *const c_char,
    verify: bool,
    out_json: *mut *mut c_char,
    out_err: *mut *mut c_char,
) -> i32 {
    // SAFETY: Pointer invariants are checked by helpers.
    unsafe {
        finish_json_call(out_json, out_err, || {
            let reg = borrow_registry(handle)?;
            let alias_str = read_required_cstr(alias, "alias")?;
            let path_str = read_required_cstr(path, "path")?;
            #[cfg(feature = "mmap")]
            {
                reg.open_path(alias_str, path_str, verify)
            }
            #[cfg(not(feature = "mmap"))]
            {
                let _ = (reg, alias_str, path_str, verify);
                Err(FfiError::new(
                    StatusCode::Open,
                    "mmap feature is disabled in this build; use silt_registry_open_bytes",
                ))
            }
        })
    }
}

/// Opens a `.silt` snapshot from in-memory bytes and registers it under `alias`.
///
/// # Safety
/// `handle`, `alias`, `data[..len]`, and `out_json` must obey `include/silt.h`.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn silt_registry_open_bytes(
    handle: *const SiltRegistryHandle,
    alias: *const c_char,
    data: *const u8,
    len: usize,
    verify: bool,
    out_json: *mut *mut c_char,
    out_err: *mut *mut c_char,
) -> i32 {
    // SAFETY: Pointer invariants are checked by helpers.
    unsafe {
        finish_json_call(out_json, out_err, || {
            let reg = borrow_registry(handle)?;
            let alias_str = read_required_cstr(alias, "alias")?;
            let bytes = read_byte_buffer(data, len)?;
            reg.open_bytes(alias_str, bytes, verify)
        })
    }
}

/// Atomically reloads `alias` from a `.silt` file at `path`.
///
/// # Safety
/// `handle`, `alias`, `path`, and `out_json` must obey `include/silt.h`.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn silt_registry_reload(
    handle: *const SiltRegistryHandle,
    alias: *const c_char,
    path: *const c_char,
    verify: bool,
    out_json: *mut *mut c_char,
    out_err: *mut *mut c_char,
) -> i32 {
    // SAFETY: Pointer invariants are checked by helpers.
    unsafe {
        finish_json_call(out_json, out_err, || {
            let reg = borrow_registry(handle)?;
            let alias_str = read_required_cstr(alias, "alias")?;
            let path_str = read_required_cstr(path, "path")?;
            #[cfg(feature = "mmap")]
            {
                reg.reload_path(alias_str, path_str, verify)
            }
            #[cfg(not(feature = "mmap"))]
            {
                let _ = (reg, alias_str, path_str, verify);
                Err(FfiError::new(
                    StatusCode::Open,
                    "mmap feature is disabled in this build; use silt_registry_reload_bytes",
                ))
            }
        })
    }
}

/// Atomically reloads `alias` from an in-memory `.silt` byte buffer.
///
/// # Safety
/// `handle`, `alias`, `data[..len]`, and `out_json` must obey `include/silt.h`.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn silt_registry_reload_bytes(
    handle: *const SiltRegistryHandle,
    alias: *const c_char,
    data: *const u8,
    len: usize,
    verify: bool,
    out_json: *mut *mut c_char,
    out_err: *mut *mut c_char,
) -> i32 {
    // SAFETY: Pointer invariants are checked by helpers.
    unsafe {
        finish_json_call(out_json, out_err, || {
            let reg = borrow_registry(handle)?;
            let alias_str = read_required_cstr(alias, "alias")?;
            let bytes = read_byte_buffer(data, len)?;
            reg.reload_bytes(alias_str, bytes, verify)
        })
    }
}

/// Opens an encrypted `.silt` file under `alias` using a 32-byte raw key.
///
/// # Safety
/// Pointer parameters must obey `include/silt.h`.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn silt_registry_open_with_key(
    handle: *const SiltRegistryHandle,
    alias: *const c_char,
    path: *const c_char,
    key: *const u8,
    key_len: usize,
    verify: bool,
    out_json: *mut *mut c_char,
    out_err: *mut *mut c_char,
) -> i32 {
    // SAFETY: Pointer invariants checked by helpers.
    unsafe {
        finish_json_call(out_json, out_err, || {
            let reg = borrow_registry(handle)?;
            let alias_str = read_required_cstr(alias, "alias")?;
            let path_str = read_required_cstr(path, "path")?;
            let silt_key = read_raw_key(key, key_len)?;
            #[cfg(feature = "mmap")]
            {
                reg.open_path_with_key(alias_str, path_str, &silt_key, verify)
            }
            #[cfg(not(feature = "mmap"))]
            {
                let _ = (reg, alias_str, path_str, silt_key, verify);
                Err(FfiError::new(StatusCode::Open, "mmap feature is disabled"))
            }
        })
    }
}

/// Opens an encrypted `.silt` file under `alias` using an Argon2id passphrase.
///
/// # Safety
/// Pointer parameters must obey `include/silt.h`.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn silt_registry_open_with_passphrase(
    handle: *const SiltRegistryHandle,
    alias: *const c_char,
    path: *const c_char,
    passphrase: *const c_char,
    verify: bool,
    out_json: *mut *mut c_char,
    out_err: *mut *mut c_char,
) -> i32 {
    // SAFETY: Pointer invariants checked by helpers.
    unsafe {
        finish_json_call(out_json, out_err, || {
            let reg = borrow_registry(handle)?;
            let alias_str = read_required_cstr(alias, "alias")?;
            let path_str = read_required_cstr(path, "path")?;
            let silt_key = read_passphrase(passphrase)?;
            #[cfg(feature = "mmap")]
            {
                reg.open_path_with_key(alias_str, path_str, &silt_key, verify)
            }
            #[cfg(not(feature = "mmap"))]
            {
                let _ = (reg, alias_str, path_str, silt_key, verify);
                Err(FfiError::new(StatusCode::Open, "mmap feature is disabled"))
            }
        })
    }
}

/// Atomically reloads an encrypted `.silt` file under `alias` using a 32-byte raw key.
///
/// # Safety
/// Pointer parameters must obey `include/silt.h`.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn silt_registry_reload_with_key(
    handle: *const SiltRegistryHandle,
    alias: *const c_char,
    path: *const c_char,
    key: *const u8,
    key_len: usize,
    verify: bool,
    out_json: *mut *mut c_char,
    out_err: *mut *mut c_char,
) -> i32 {
    // SAFETY: Pointer invariants checked by helpers.
    unsafe {
        finish_json_call(out_json, out_err, || {
            let reg = borrow_registry(handle)?;
            let alias_str = read_required_cstr(alias, "alias")?;
            let path_str = read_required_cstr(path, "path")?;
            let silt_key = read_raw_key(key, key_len)?;
            #[cfg(feature = "mmap")]
            {
                reg.reload_path_with_key(alias_str, path_str, &silt_key, verify)
            }
            #[cfg(not(feature = "mmap"))]
            {
                let _ = (reg, alias_str, path_str, silt_key, verify);
                Err(FfiError::new(StatusCode::Open, "mmap feature is disabled"))
            }
        })
    }
}

/// Atomically reloads an encrypted `.silt` file under `alias` using an Argon2id passphrase.
///
/// # Safety
/// Pointer parameters must obey `include/silt.h`.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn silt_registry_reload_with_passphrase(
    handle: *const SiltRegistryHandle,
    alias: *const c_char,
    path: *const c_char,
    passphrase: *const c_char,
    verify: bool,
    out_json: *mut *mut c_char,
    out_err: *mut *mut c_char,
) -> i32 {
    // SAFETY: Pointer invariants checked by helpers.
    unsafe {
        finish_json_call(out_json, out_err, || {
            let reg = borrow_registry(handle)?;
            let alias_str = read_required_cstr(alias, "alias")?;
            let path_str = read_required_cstr(path, "path")?;
            let silt_key = read_passphrase(passphrase)?;
            #[cfg(feature = "mmap")]
            {
                reg.reload_path_with_key(alias_str, path_str, &silt_key, verify)
            }
            #[cfg(not(feature = "mmap"))]
            {
                let _ = (reg, alias_str, path_str, silt_key, verify);
                Err(FfiError::new(StatusCode::Open, "mmap feature is disabled"))
            }
        })
    }
}

/// Executes `query_json` against `alias` inside `handle`.
///
/// # Safety
/// `handle`, `alias`, `query_json`, and `out_json` must obey `include/silt.h`.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn silt_registry_search(
    handle: *const SiltRegistryHandle,
    alias: *const c_char,
    query_json: *const c_char,
    out_json: *mut *mut c_char,
    out_err: *mut *mut c_char,
) -> i32 {
    // SAFETY: Pointer invariants are checked by helpers.
    unsafe {
        finish_json_call(out_json, out_err, || {
            let reg = borrow_registry(handle)?;
            let alias_str = read_required_cstr(alias, "alias")?;
            let q = read_required_cstr(query_json, "query_json")?;
            reg.search_json(alias_str, q)
        })
    }
}

/// Executes `query_json` against `alias` inside `handle` enforcing `policy_json`.
///
/// # Safety
/// `handle`, `alias`, `query_json`, optional `policy_json`, and `out_json` must obey `include/silt.h`.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn silt_registry_search_with_policy(
    handle: *const SiltRegistryHandle,
    alias: *const c_char,
    query_json: *const c_char,
    policy_json: *const c_char,
    out_json: *mut *mut c_char,
    out_err: *mut *mut c_char,
) -> i32 {
    // SAFETY: Pointer invariants are checked by helpers.
    unsafe {
        finish_json_call(out_json, out_err, || {
            let reg = borrow_registry(handle)?;
            let alias_str = read_required_cstr(alias, "alias")?;
            let q = read_required_cstr(query_json, "query_json")?;
            let policy = read_optional_cstr(policy_json, "policy_json")?;
            reg.search_with_policy_json(alias_str, q, policy)
        })
    }
}

/// Returns metadata JSON for `alias` inside `handle`.
///
/// # Safety
/// `handle`, `alias`, and `out_json` must obey `include/silt.h`.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn silt_registry_info(
    handle: *const SiltRegistryHandle,
    alias: *const c_char,
    out_json: *mut *mut c_char,
    out_err: *mut *mut c_char,
) -> i32 {
    // SAFETY: Pointer invariants are checked by helpers.
    unsafe {
        finish_json_call(out_json, out_err, || {
            let reg = borrow_registry(handle)?;
            let alias_str = read_required_cstr(alias, "alias")?;
            reg.info_json(alias_str)
        })
    }
}

/// Removes `alias` from `handle`, writing whether it existed into `*out_closed`.
///
/// # Safety
/// `handle` and `alias` must be valid; `out_closed` and `out_err` may be null or writable.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn silt_registry_close(
    handle: *const SiltRegistryHandle,
    alias: *const c_char,
    out_closed: *mut bool,
    out_err: *mut *mut c_char,
) -> i32 {
    // SAFETY: `out_err` is checked for null inside `init_out_ptr`.
    unsafe { init_out_ptr(out_err) };
    let result = ffi_panic_boundary(|| {
        // SAFETY: Caller guarantees `handle` and `alias` follow `include/silt.h`.
        let reg = unsafe { borrow_registry(handle)? };
        // SAFETY: Caller guarantees `alias` is a valid C string or null.
        let alias_str = unsafe { read_required_cstr(alias, "alias")? };
        reg.close(alias_str)
    });
    match result {
        Ok(closed) => {
            if !out_closed.is_null() {
                // SAFETY: `out_closed` was verified non-null above.
                unsafe {
                    *out_closed = closed;
                }
            }
            StatusCode::Ok.as_i32()
        }
        Err(err) => {
            // SAFETY: `out_err` is checked for null inside `write_err`.
            unsafe { write_err(out_err, err) }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn cabi_roundtrip_handles_search_policy_and_errors() -> FfiResult<()> {
        let bytes = crate::core::tests::sample_silt_bytes()?;
        let mut handle: *mut SiltIndexHandle = ptr::null_mut();
        let mut err: *mut c_char = ptr::null_mut();

        // SAFETY: Calling C-ABI entry points with valid local buffers in test.
        unsafe {
            assert_eq!(
                CStr::from_ptr(silt_version()).to_str().ok(),
                Some(env!("CARGO_PKG_VERSION"))
            );
            let rc = silt_index_from_bytes(
                bytes.as_ptr(),
                bytes.len(),
                true,
                &raw mut handle,
                &raw mut err,
            );
            assert_eq!(rc, StatusCode::Ok.as_i32());
            assert!(!handle.is_null());
            assert!(err.is_null());
            assert_eq!(silt_index_doc_count(handle), 2);
            assert!(silt_index_term_count(handle) > 0);
            assert_eq!(
                silt_index_verify(handle, &raw mut err),
                StatusCode::Ok.as_i32()
            );

            let q = CString::new(r#"{"q":"まぐかっぷ","limit":5}"#).unwrap_or_default();
            let mut out_json: *mut c_char = ptr::null_mut();
            let src = silt_index_search(handle, q.as_ptr(), &raw mut out_json, &raw mut err);
            assert_eq!(src, StatusCode::Ok.as_i32());
            let json_str = CStr::from_ptr(out_json).to_str().unwrap_or("");
            assert!(json_str.contains("101"));
            silt_string_free(out_json);

            // Null pointer check returns clean error code and error message.
            let bad = silt_index_search(ptr::null(), q.as_ptr(), &raw mut out_json, &raw mut err);
            assert_eq!(bad, StatusCode::NullPtr.as_i32());
            assert!(!err.is_null());
            silt_string_free(err);

            silt_index_close(handle);
        }
        Ok(())
    }

    #[test]
    fn cabi_panic_boundary_traps_panics() {
        let res: FfiResult<()> = ffi_panic_boundary(|| {
            #[expect(clippy::panic, reason = "explicitly testing C-ABI panic boundary")]
            {
                panic!("simulated C FFI panic");
            }
        });
        assert_eq!(res.err().map(|e| e.code), Some(StatusCode::Panic));
    }
}
