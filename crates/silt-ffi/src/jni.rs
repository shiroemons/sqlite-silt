//! Zero-dependency JNI 1.6 C-ABI bindings for Android (`io.siltsearch.SiltNative`).
//!
//! Uses only standard UTF-8 `jbyteArray` payloads across the JNI boundary (instead of JNI
//! Modified UTF-8 strings) so 4-byte Unicode characters (emoji, CJK Extension B kanji) never
//! trigger Android ART `CheckJNI` aborts. Every `extern "C"` entry point traps Rust panics via
//! `catch_unwind` and throws a Java exception (`IllegalArgumentException` or `RuntimeException`)
//! instead of crashing the JVM/ART process.

#![expect(
    unsafe_code,
    reason = "Android JNI entry points require #[unsafe(no_mangle)] extern \"C\" and raw JNIEnv vtable dispatch"
)]

use std::ffi::{CString, c_char, c_void};
use std::panic::{AssertUnwindSafe, catch_unwind};
use std::ptr;

use silt_engine::SiltKey;
use zeroize::Zeroizing;

use crate::core::{FfiError, FfiIndex, FfiRegistry, FfiResult, StatusCode, ffi_version};

/// JNI primitive integer (`jint` = signed 32-bit).
pub type JInt = i32;
/// JNI array/string length (`jsize` = `jint`).
pub type JSize = i32;
/// JNI primitive long (`jlong` = signed 64-bit).
pub type JLong = i64;
/// JNI primitive byte (`jbyte` = signed 8-bit).
pub type JByte = i8;
/// JNI primitive boolean (`jboolean` = unsigned 8-bit).
pub type JBoolean = u8;
/// Opaque JNI object reference (`jobject`, `jclass`, `jbyteArray`, ...).
pub type JObject = *mut c_void;
/// Opaque JNI class reference (`jclass`).
pub type JClass = JObject;
/// Opaque JNI byte array reference (`jbyteArray`).
pub type JByteArray = JObject;

/// JNI `JNIEnv` pointer (`const struct JNINativeInterface_ *`).
pub type JniEnv = *const *const c_void;

// Official JNI 1.1–1.6 `JNINativeInterface_` function table slot indices (append-only ABI).
const SLOT_FIND_CLASS: usize = 6;
const SLOT_THROW_NEW: usize = 14;
const SLOT_DELETE_LOCAL_REF: usize = 23;
const SLOT_GET_ARRAY_LENGTH: usize = 171;
const SLOT_NEW_BYTE_ARRAY: usize = 176;
const SLOT_GET_BYTE_ARRAY_REGION: usize = 200;
const SLOT_SET_BYTE_ARRAY_REGION: usize = 208;
const SLOT_EXCEPTION_CHECK: usize = 228;

type FindClassFn = unsafe extern "C" fn(*mut JniEnv, *const c_char) -> JClass;
type ThrowNewFn = unsafe extern "C" fn(*mut JniEnv, JClass, *const c_char) -> JInt;
type DeleteLocalRefFn = unsafe extern "C" fn(*mut JniEnv, JObject);
type ExceptionCheckFn = unsafe extern "C" fn(*mut JniEnv) -> JBoolean;
type GetArrayLengthFn = unsafe extern "C" fn(*mut JniEnv, JObject) -> JSize;
type NewByteArrayFn = unsafe extern "C" fn(*mut JniEnv, JSize) -> JByteArray;
type GetByteArrayRegionFn = unsafe extern "C" fn(*mut JniEnv, JByteArray, JSize, JSize, *mut JByte);
type SetByteArrayRegionFn =
    unsafe extern "C" fn(*mut JniEnv, JByteArray, JSize, JSize, *const JByte);

unsafe fn vtable_slot(env: *mut JniEnv, slot: usize) -> FfiResult<*const c_void> {
    if env.is_null() {
        return Err(FfiError::new(StatusCode::NullPtr, "JNIEnv pointer is null"));
    }
    // SAFETY: Caller guarantees `env` is a valid JNIEnv* whose first word is the vtable pointer.
    let vtable = unsafe { *env };
    if vtable.is_null() {
        return Err(FfiError::new(
            StatusCode::NullPtr,
            "JNIEnv function table pointer is null",
        ));
    }
    // SAFETY: Standard JNI 1.6 vtables contain 233 entries; all slot constants are <= 228.
    let fn_ptr = unsafe { *vtable.add(slot) };
    if fn_ptr.is_null() {
        return Err(FfiError::new(
            StatusCode::Internal,
            format!("JNIEnv vtable slot {slot} is null"),
        ));
    }
    Ok(fn_ptr)
}

unsafe fn jni_throw(env: *mut JniEnv, err: &FfiError) {
    let class_name = match err.code {
        StatusCode::NullPtr | StatusCode::InvalidUtf8 | StatusCode::Query => {
            c"java/lang/IllegalArgumentException"
        }
        StatusCode::NotFound => c"java/util/NoSuchElementException",
        StatusCode::Ok
        | StatusCode::Open
        | StatusCode::Verify
        | StatusCode::Internal
        | StatusCode::Panic => c"java/lang/RuntimeException",
    };

    // Sanitize exception text to printable ASCII so ART CheckJNI never aborts on ThrowNew.
    let ascii_msg: String = err
        .message
        .chars()
        .map(|ch| if ch.is_ascii() && ch != '\0' { ch } else { '?' })
        .collect();
    let Ok(c_msg) = CString::new(ascii_msg) else {
        return;
    };

    // SAFETY: Dispatching standard JNI `ExceptionCheck`, `FindClass`, `ThrowNew`, and `DeleteLocalRef`.
    unsafe {
        // A JNI call that ran out of memory has already thrown. Java reports that exception, and ART
        // aborts when most other JNI functions are called before it does.
        if let Ok(check_raw) = vtable_slot(env, SLOT_EXCEPTION_CHECK) {
            let exception_check: ExceptionCheckFn = std::mem::transmute(check_raw);
            if exception_check(env) != 0 {
                return;
            }
        }
        let Ok(find_raw) = vtable_slot(env, SLOT_FIND_CLASS) else {
            return;
        };
        let Ok(throw_raw) = vtable_slot(env, SLOT_THROW_NEW) else {
            return;
        };
        let find_class: FindClassFn = std::mem::transmute(find_raw);
        let throw_new: ThrowNewFn = std::mem::transmute(throw_raw);

        let cls = find_class(env, class_name.as_ptr());
        if !cls.is_null() {
            let _ = throw_new(env, cls, c_msg.as_ptr());
            if let Ok(del_raw) = vtable_slot(env, SLOT_DELETE_LOCAL_REF) {
                let delete_local_ref: DeleteLocalRefFn = std::mem::transmute(del_raw);
                delete_local_ref(env, cls);
            }
        }
    }
}

unsafe fn jni_read_bytes(env: *mut JniEnv, arr: JByteArray, label: &str) -> FfiResult<Vec<u8>> {
    if arr.is_null() {
        return Err(FfiError::new(
            StatusCode::NullPtr,
            format!("{label} byte[] must not be null"),
        ));
    }
    // SAFETY: Dispatching standard JNI `GetArrayLength` and `GetByteArrayRegion`.
    unsafe {
        let len_raw = vtable_slot(env, SLOT_GET_ARRAY_LENGTH)?;
        let get_len: GetArrayLengthFn = std::mem::transmute(len_raw);
        let len_j = get_len(env, arr);
        let len = usize::try_from(len_j).map_err(|_| {
            FfiError::new(
                StatusCode::Internal,
                format!("negative {label} array length"),
            )
        })?;
        if len == 0 {
            return Ok(Vec::new());
        }
        let region_raw = vtable_slot(env, SLOT_GET_BYTE_ARRAY_REGION)?;
        let get_region: GetByteArrayRegionFn = std::mem::transmute(region_raw);
        let mut buf = vec![0_u8; len];
        get_region(env, arr, 0, len_j, buf.as_mut_ptr().cast::<JByte>());
        Ok(buf)
    }
}

unsafe fn jni_read_utf8(env: *mut JniEnv, arr: JByteArray, label: &str) -> FfiResult<String> {
    // SAFETY: Validated inside `jni_read_bytes`.
    let bytes = unsafe { jni_read_bytes(env, arr, label)? };
    String::from_utf8(bytes).map_err(|err| {
        FfiError::new(
            StatusCode::InvalidUtf8,
            format!("{label} is not valid UTF-8: {err}"),
        )
    })
}

unsafe fn jni_read_optional_utf8(
    env: *mut JniEnv,
    arr: JByteArray,
    label: &str,
) -> FfiResult<Option<String>> {
    if arr.is_null() {
        return Ok(None);
    }
    // SAFETY: `arr` was verified non-null above.
    unsafe { jni_read_utf8(env, arr, label).map(Some) }
}

unsafe fn jni_new_bytes(env: *mut JniEnv, data: &[u8]) -> FfiResult<JByteArray> {
    let len_j = JSize::try_from(data.len()).map_err(|_| {
        FfiError::new(
            StatusCode::Internal,
            "response payload exceeds JNI jsize maximum",
        )
    })?;
    // SAFETY: Dispatching standard JNI `NewByteArray` and `SetByteArrayRegion`.
    unsafe {
        let new_raw = vtable_slot(env, SLOT_NEW_BYTE_ARRAY)?;
        let new_arr: NewByteArrayFn = std::mem::transmute(new_raw);
        let jarr = new_arr(env, len_j);
        if jarr.is_null() {
            return Err(FfiError::new(
                StatusCode::Internal,
                "JNI NewByteArray returned null",
            ));
        }
        if len_j > 0 {
            let set_raw = vtable_slot(env, SLOT_SET_BYTE_ARRAY_REGION)?;
            let set_region: SetByteArrayRegionFn = std::mem::transmute(set_raw);
            set_region(env, jarr, 0, len_j, data.as_ptr().cast::<JByte>());
        }
        Ok(jarr)
    }
}

fn jni_boundary<T, F>(env: *mut JniEnv, default: T, f: F) -> T
where
    F: FnOnce() -> FfiResult<T>,
{
    let outcome = catch_unwind(AssertUnwindSafe(f)).unwrap_or_else(|_| {
        Err(FfiError::new(
            StatusCode::Panic,
            "silt internal panic trapped at JNI boundary",
        ))
    });
    match outcome {
        Ok(val) => val,
        Err(err) => {
            // SAFETY: `env` is checked for null inside `jni_throw`.
            unsafe { jni_throw(env, &err) };
            default
        }
    }
}

fn handle_to_jlong<T>(boxed: Box<T>) -> JLong {
    address_to_jlong(Box::into_raw(boxed) as usize)
}

/// Keeps all bits of `address`. Android tags heap pointers in their top byte on 64-bit devices, so the
/// handle of a valid object can be negative.
fn address_to_jlong(address: usize) -> JLong {
    u64::try_from(address).unwrap_or(0).cast_signed()
}

/// Returns the address in `handle` unless it is null or too large for this platform.
fn jlong_to_address(handle: JLong) -> Option<usize> {
    usize::try_from(handle.cast_unsigned())
        .ok()
        .filter(|&address| address != 0)
}

unsafe fn jlong_to_ref<'a, T>(handle: JLong, label: &str) -> FfiResult<&'a T> {
    let Some(address) = jlong_to_address(handle) else {
        return Err(FfiError::new(
            StatusCode::NullPtr,
            format!("{label} handle is closed or null"),
        ));
    };
    let ptr = address as *const T;
    // SAFETY: Caller guarantees non-zero `handle` was created by `handle_to_jlong` and not freed.
    unsafe { ptr.as_ref() }
        .ok_or_else(|| FfiError::new(StatusCode::NullPtr, format!("{label} handle is null")))
}

unsafe fn jlong_free<T>(handle: JLong) {
    if let Some(address) = jlong_to_address(handle) {
        let ptr = address as *mut T;
        // SAFETY: `ptr` was created via `Box::into_raw` and is exclusively owned on close.
        let _owned = unsafe { Box::from_raw(ptr) };
    }
}

/// JNI: `io.siltsearch.SiltNative.nativeVersion(): ByteArray`
///
/// # Safety
/// Must be called by the JVM/ART with a valid `env`.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn Java_io_siltsearch_SiltNative_nativeVersion(
    env: *mut JniEnv,
    _cls: JClass,
) -> JByteArray {
    jni_boundary(env, ptr::null_mut(), || {
        // SAFETY: `env` is provided by JVM/ART.
        unsafe { jni_new_bytes(env, ffi_version().as_bytes()) }
    })
}

/// JNI: `io.siltsearch.SiltNative.nativeOpenFile(pathUtf8: ByteArray, verify: Boolean): Long`
///
/// # Safety
/// Must be called by the JVM/ART with valid JNI references.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn Java_io_siltsearch_SiltNative_nativeOpenFile(
    env: *mut JniEnv,
    _cls: JClass,
    path_utf8: JByteArray,
    verify: JBoolean,
) -> JLong {
    jni_boundary(env, 0, || {
        // SAFETY: `env` and `path_utf8` are validated by `jni_read_utf8`.
        let path = unsafe { jni_read_utf8(env, path_utf8, "path")? };
        #[cfg(feature = "mmap")]
        {
            let idx = FfiIndex::open_path(&path, verify != 0)?;
            Ok(handle_to_jlong(Box::new(idx)))
        }
        #[cfg(not(feature = "mmap"))]
        {
            let _ = (path, verify);
            Err(FfiError::new(
                StatusCode::Open,
                "mmap feature is disabled; use nativeOpenBytes",
            ))
        }
    })
}

/// JNI: `io.siltsearch.SiltNative.nativeOpenBytes(bytes: ByteArray, verify: Boolean): Long`
///
/// # Safety
/// Must be called by the JVM/ART with valid JNI references.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn Java_io_siltsearch_SiltNative_nativeOpenBytes(
    env: *mut JniEnv,
    _cls: JClass,
    data: JByteArray,
    verify: JBoolean,
) -> JLong {
    jni_boundary(env, 0, || {
        // SAFETY: `env` and `data` are validated by `jni_read_bytes`.
        let bytes = unsafe { jni_read_bytes(env, data, "index")? };
        let idx = FfiIndex::from_bytes(bytes, verify != 0)?;
        Ok(handle_to_jlong(Box::new(idx)))
    })
}

/// JNI: `io.siltsearch.SiltNative.nativeOpenFileWithKey(pathUtf8, keyBytes, verify): Long`
///
/// # Safety
/// Must be called by the JVM/ART with valid JNI references.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn Java_io_siltsearch_SiltNative_nativeOpenFileWithKey(
    env: *mut JniEnv,
    _cls: JClass,
    path_utf8: JByteArray,
    key_bytes: JByteArray,
    verify: JBoolean,
) -> JLong {
    jni_boundary(env, 0, || {
        // SAFETY: Validated inside `jni_read_utf8` and `jni_read_bytes`.
        let path = unsafe { jni_read_utf8(env, path_utf8, "path")? };
        // SAFETY: Validated inside `jni_read_bytes`.
        let raw_key = Zeroizing::new(unsafe { jni_read_bytes(env, key_bytes, "key")? });
        let key = SiltKey::from_raw_slice(&raw_key)
            .map_err(|err| FfiError::new(StatusCode::Open, err.to_string()))?;
        #[cfg(feature = "mmap")]
        {
            let idx = FfiIndex::open_path_with_key(&path, &key, verify != 0)?;
            Ok(handle_to_jlong(Box::new(idx)))
        }
        #[cfg(not(feature = "mmap"))]
        {
            let _ = (path, key, verify);
            Err(FfiError::new(
                StatusCode::Open,
                "mmap feature is disabled; use nativeOpenBytesWithKey",
            ))
        }
    })
}

/// JNI: `io.siltsearch.SiltNative.nativeOpenFileWithPassphrase(pathUtf8, passphraseUtf8, verify): Long`
///
/// # Safety
/// Must be called by the JVM/ART with valid JNI references.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn Java_io_siltsearch_SiltNative_nativeOpenFileWithPassphrase(
    env: *mut JniEnv,
    _cls: JClass,
    path_utf8: JByteArray,
    passphrase_utf8: JByteArray,
    verify: JBoolean,
) -> JLong {
    jni_boundary(env, 0, || {
        // SAFETY: Validated inside `jni_read_utf8`.
        let path = unsafe { jni_read_utf8(env, path_utf8, "path")? };
        // SAFETY: Validated inside `jni_read_utf8`.
        let pass = unsafe { jni_read_utf8(env, passphrase_utf8, "passphrase")? };
        let key = SiltKey::from_passphrase(pass)
            .map_err(|err| FfiError::new(StatusCode::Open, err.to_string()))?;
        #[cfg(feature = "mmap")]
        {
            let idx = FfiIndex::open_path_with_key(&path, &key, verify != 0)?;
            Ok(handle_to_jlong(Box::new(idx)))
        }
        #[cfg(not(feature = "mmap"))]
        {
            let _ = (path, key, verify);
            Err(FfiError::new(
                StatusCode::Open,
                "mmap feature is disabled; use nativeOpenBytesWithPassphrase",
            ))
        }
    })
}

/// JNI: `io.siltsearch.SiltNative.nativeOpenBytesWithKey(bytes, keyBytes, verify): Long`
///
/// # Safety
/// Must be called by the JVM/ART with valid JNI references.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn Java_io_siltsearch_SiltNative_nativeOpenBytesWithKey(
    env: *mut JniEnv,
    _cls: JClass,
    data: JByteArray,
    key_bytes: JByteArray,
    verify: JBoolean,
) -> JLong {
    jni_boundary(env, 0, || {
        // SAFETY: Validated inside `jni_read_bytes`.
        let bytes = unsafe { jni_read_bytes(env, data, "index")? };
        // SAFETY: Validated inside `jni_read_bytes`.
        let raw_key = Zeroizing::new(unsafe { jni_read_bytes(env, key_bytes, "key")? });
        let key = SiltKey::from_raw_slice(&raw_key)
            .map_err(|err| FfiError::new(StatusCode::Open, err.to_string()))?;
        let idx = FfiIndex::from_bytes_with_key(bytes, &key, verify != 0)?;
        Ok(handle_to_jlong(Box::new(idx)))
    })
}

/// JNI: `io.siltsearch.SiltNative.nativeOpenBytesWithPassphrase(bytes, passphraseUtf8, verify): Long`
///
/// # Safety
/// Must be called by the JVM/ART with valid JNI references.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn Java_io_siltsearch_SiltNative_nativeOpenBytesWithPassphrase(
    env: *mut JniEnv,
    _cls: JClass,
    data: JByteArray,
    passphrase_utf8: JByteArray,
    verify: JBoolean,
) -> JLong {
    jni_boundary(env, 0, || {
        // SAFETY: Validated inside `jni_read_bytes`.
        let bytes = unsafe { jni_read_bytes(env, data, "index")? };
        // SAFETY: Validated inside `jni_read_utf8`.
        let pass = unsafe { jni_read_utf8(env, passphrase_utf8, "passphrase")? };
        let key = SiltKey::from_passphrase(pass)
            .map_err(|err| FfiError::new(StatusCode::Open, err.to_string()))?;
        let idx = FfiIndex::from_bytes_with_key(bytes, &key, verify != 0)?;
        Ok(handle_to_jlong(Box::new(idx)))
    })
}

/// JNI: `io.siltsearch.SiltNative.nativeIsEncrypted(handle: Long): Boolean`
///
/// # Safety
/// `handle` must be a live `FfiIndex` handle.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn Java_io_siltsearch_SiltNative_nativeIsEncrypted(
    env: *mut JniEnv,
    _cls: JClass,
    handle: JLong,
) -> JBoolean {
    jni_boundary(env, 0, || {
        // SAFETY: Validated inside `jlong_to_ref`.
        let idx: &FfiIndex = unsafe { jlong_to_ref(handle, "index")? };
        Ok(JBoolean::from(idx.is_encrypted()))
    })
}

/// JNI: `io.siltsearch.SiltNative.nativeClose(handle: Long)`
///
/// # Safety
/// `handle` must be 0 or a live handle created by `nativeOpenFile` / `nativeOpenBytes`.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn Java_io_siltsearch_SiltNative_nativeClose(
    env: *mut JniEnv,
    _cls: JClass,
    handle: JLong,
) {
    jni_boundary(env, (), || {
        // SAFETY: Caller guarantees `handle` is exclusively owned on close.
        unsafe { jlong_free::<FfiIndex>(handle) };
        Ok(())
    });
}

/// JNI: `io.siltsearch.SiltNative.nativeDocCount(handle: Long): Long`
///
/// # Safety
/// `handle` must be a live `FfiIndex` handle.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn Java_io_siltsearch_SiltNative_nativeDocCount(
    env: *mut JniEnv,
    _cls: JClass,
    handle: JLong,
) -> JLong {
    jni_boundary(env, 0, || {
        // SAFETY: Validated inside `jlong_to_ref`.
        let idx: &FfiIndex = unsafe { jlong_to_ref(handle, "index")? };
        Ok(JLong::from(idx.doc_count()))
    })
}

/// JNI: `io.siltsearch.SiltNative.nativeTermCount(handle: Long): Long`
///
/// # Safety
/// `handle` must be a live `FfiIndex` handle.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn Java_io_siltsearch_SiltNative_nativeTermCount(
    env: *mut JniEnv,
    _cls: JClass,
    handle: JLong,
) -> JLong {
    jni_boundary(env, 0, || {
        // SAFETY: Validated inside `jlong_to_ref`.
        let idx: &FfiIndex = unsafe { jlong_to_ref(handle, "index")? };
        Ok(JLong::from(idx.term_count()))
    })
}

/// JNI: `io.siltsearch.SiltNative.nativeVerify(handle: Long)`
///
/// # Safety
/// `handle` must be a live `FfiIndex` handle.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn Java_io_siltsearch_SiltNative_nativeVerify(
    env: *mut JniEnv,
    _cls: JClass,
    handle: JLong,
) {
    jni_boundary(env, (), || {
        // SAFETY: Validated inside `jlong_to_ref`.
        let idx: &FfiIndex = unsafe { jlong_to_ref(handle, "index")? };
        idx.verify_payload()
    });
}

/// JNI: `io.siltsearch.SiltNative.nativeInfo(handle: Long): ByteArray`
///
/// # Safety
/// `handle` must be a live `FfiIndex` handle.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn Java_io_siltsearch_SiltNative_nativeInfo(
    env: *mut JniEnv,
    _cls: JClass,
    handle: JLong,
) -> JByteArray {
    jni_boundary(env, ptr::null_mut(), || {
        // SAFETY: Validated inside `jlong_to_ref` and `jni_new_bytes`.
        let idx: &FfiIndex = unsafe { jlong_to_ref(handle, "index")? };
        let json_str = idx.info_json()?;
        // SAFETY: `env` is valid for JNI calls.
        unsafe { jni_new_bytes(env, json_str.as_bytes()) }
    })
}

/// JNI: `io.siltsearch.SiltNative.nativeFastFieldBounds(handle: Long): ByteArray`
///
/// # Safety
/// `handle` must be a live `FfiIndex` handle.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn Java_io_siltsearch_SiltNative_nativeFastFieldBounds(
    env: *mut JniEnv,
    _cls: JClass,
    handle: JLong,
) -> JByteArray {
    jni_boundary(env, ptr::null_mut(), || {
        // SAFETY: Validated inside `jlong_to_ref`.
        let idx: &FfiIndex = unsafe { jlong_to_ref(handle, "index")? };
        let json_str = idx.fast_field_bounds_json()?;
        // SAFETY: `env` is valid for JNI calls.
        unsafe { jni_new_bytes(env, json_str.as_bytes()) }
    })
}

/// JNI: `io.siltsearch.SiltNative.nativeSearch(handle: Long, queryUtf8: ByteArray): ByteArray`
///
/// # Safety
/// `handle` must be a live `FfiIndex` handle; `query_utf8` must be a valid JNI byte array.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn Java_io_siltsearch_SiltNative_nativeSearch(
    env: *mut JniEnv,
    _cls: JClass,
    handle: JLong,
    query_utf8: JByteArray,
) -> JByteArray {
    jni_boundary(env, ptr::null_mut(), || {
        // SAFETY: Validated inside helpers.
        let idx: &FfiIndex = unsafe { jlong_to_ref(handle, "index")? };
        // SAFETY: `env` and `query_utf8` validated by `jni_read_utf8`.
        let query = unsafe { jni_read_utf8(env, query_utf8, "query")? };
        let json_str = idx.search_json(&query)?;
        // SAFETY: `env` is valid for JNI calls.
        unsafe { jni_new_bytes(env, json_str.as_bytes()) }
    })
}

/// JNI: `io.siltsearch.SiltNative.nativeSearchWithPolicy(handle: Long, queryUtf8: ByteArray, policyUtf8: ByteArray?): ByteArray`
///
/// # Safety
/// `handle` must be a live `FfiIndex` handle; `query_utf8` and optional `policy_utf8` must be valid JNI byte arrays.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn Java_io_siltsearch_SiltNative_nativeSearchWithPolicy(
    env: *mut JniEnv,
    _cls: JClass,
    handle: JLong,
    query_utf8: JByteArray,
    policy_utf8: JByteArray,
) -> JByteArray {
    jni_boundary(env, ptr::null_mut(), || {
        // SAFETY: Validated inside helpers.
        let idx: &FfiIndex = unsafe { jlong_to_ref(handle, "index")? };
        // SAFETY: Validated by `jni_read_utf8`.
        let query = unsafe { jni_read_utf8(env, query_utf8, "query")? };
        // SAFETY: Validated by `jni_read_optional_utf8`.
        let policy = unsafe { jni_read_optional_utf8(env, policy_utf8, "policy")? };
        let json_str = idx.search_with_policy_json(&query, policy.as_deref())?;
        // SAFETY: `env` is valid for JNI calls.
        unsafe { jni_new_bytes(env, json_str.as_bytes()) }
    })
}

/// JNI: `io.siltsearch.SiltNative.nativeRegistryNew(): Long`
///
/// # Safety
/// Must be called by the JVM/ART with a valid `env`.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn Java_io_siltsearch_SiltNative_nativeRegistryNew(
    env: *mut JniEnv,
    _cls: JClass,
) -> JLong {
    jni_boundary(env, 0, || Ok(handle_to_jlong(Box::new(FfiRegistry::new()))))
}

/// JNI: `io.siltsearch.SiltNative.nativeRegistryFree(handle: Long)`
///
/// # Safety
/// `handle` must be 0 or a live handle returned by `nativeRegistryNew`.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn Java_io_siltsearch_SiltNative_nativeRegistryFree(
    env: *mut JniEnv,
    _cls: JClass,
    handle: JLong,
) {
    jni_boundary(env, (), || {
        // SAFETY: Caller guarantees exclusive ownership on close.
        unsafe { jlong_free::<FfiRegistry>(handle) };
        Ok(())
    });
}

/// JNI: `io.siltsearch.SiltNative.nativeRegistryOpenFile(handle, aliasUtf8, pathUtf8, verify): ByteArray`
///
/// # Safety
/// `handle` and byte arrays must be valid JNI values.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn Java_io_siltsearch_SiltNative_nativeRegistryOpenFile(
    env: *mut JniEnv,
    _cls: JClass,
    handle: JLong,
    alias_utf8: JByteArray,
    path_utf8: JByteArray,
    verify: JBoolean,
) -> JByteArray {
    jni_boundary(env, ptr::null_mut(), || {
        // SAFETY: Validated by helpers.
        let reg: &FfiRegistry = unsafe { jlong_to_ref(handle, "registry")? };
        // SAFETY: Validated by `jni_read_utf8`.
        let alias = unsafe { jni_read_utf8(env, alias_utf8, "alias")? };
        // SAFETY: Validated by `jni_read_utf8`.
        let path = unsafe { jni_read_utf8(env, path_utf8, "path")? };
        #[cfg(feature = "mmap")]
        {
            let res = reg.open_path(&alias, &path, verify != 0)?;
            // SAFETY: `env` is valid for JNI calls.
            unsafe { jni_new_bytes(env, res.as_bytes()) }
        }
        #[cfg(not(feature = "mmap"))]
        {
            let _ = (reg, alias, path, verify);
            Err(FfiError::new(
                StatusCode::Open,
                "mmap feature is disabled; use nativeRegistryOpenBytes",
            ))
        }
    })
}

/// JNI: `io.siltsearch.SiltNative.nativeRegistryOpenBytes(handle, aliasUtf8, data, verify): ByteArray`
///
/// # Safety
/// `handle` and byte arrays must be valid JNI values.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn Java_io_siltsearch_SiltNative_nativeRegistryOpenBytes(
    env: *mut JniEnv,
    _cls: JClass,
    handle: JLong,
    alias_utf8: JByteArray,
    data: JByteArray,
    verify: JBoolean,
) -> JByteArray {
    jni_boundary(env, ptr::null_mut(), || {
        // SAFETY: Validated by helpers.
        let reg: &FfiRegistry = unsafe { jlong_to_ref(handle, "registry")? };
        // SAFETY: Validated by `jni_read_utf8`.
        let alias = unsafe { jni_read_utf8(env, alias_utf8, "alias")? };
        // SAFETY: Validated by `jni_read_bytes`.
        let bytes = unsafe { jni_read_bytes(env, data, "index")? };
        let res = reg.open_bytes(&alias, bytes, verify != 0)?;
        // SAFETY: `env` is valid for JNI calls.
        unsafe { jni_new_bytes(env, res.as_bytes()) }
    })
}

/// JNI: `io.siltsearch.SiltNative.nativeRegistryReloadFile(handle, aliasUtf8, pathUtf8, verify): ByteArray`
///
/// # Safety
/// `handle` and byte arrays must be valid JNI values.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn Java_io_siltsearch_SiltNative_nativeRegistryReloadFile(
    env: *mut JniEnv,
    _cls: JClass,
    handle: JLong,
    alias_utf8: JByteArray,
    path_utf8: JByteArray,
    verify: JBoolean,
) -> JByteArray {
    jni_boundary(env, ptr::null_mut(), || {
        // SAFETY: Validated by helpers.
        let reg: &FfiRegistry = unsafe { jlong_to_ref(handle, "registry")? };
        // SAFETY: Validated by `jni_read_utf8`.
        let alias = unsafe { jni_read_utf8(env, alias_utf8, "alias")? };
        // SAFETY: Validated by `jni_read_utf8`.
        let path = unsafe { jni_read_utf8(env, path_utf8, "path")? };
        #[cfg(feature = "mmap")]
        {
            let res = reg.reload_path(&alias, &path, verify != 0)?;
            // SAFETY: `env` is valid for JNI calls.
            unsafe { jni_new_bytes(env, res.as_bytes()) }
        }
        #[cfg(not(feature = "mmap"))]
        {
            let _ = (reg, alias, path, verify);
            Err(FfiError::new(
                StatusCode::Open,
                "mmap feature is disabled; use nativeRegistryReloadBytes",
            ))
        }
    })
}

/// JNI: `io.siltsearch.SiltNative.nativeRegistryReloadBytes(handle, aliasUtf8, data, verify): ByteArray`
///
/// # Safety
/// `handle` and byte arrays must be valid JNI values.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn Java_io_siltsearch_SiltNative_nativeRegistryReloadBytes(
    env: *mut JniEnv,
    _cls: JClass,
    handle: JLong,
    alias_utf8: JByteArray,
    data: JByteArray,
    verify: JBoolean,
) -> JByteArray {
    jni_boundary(env, ptr::null_mut(), || {
        // SAFETY: Validated by helpers.
        let reg: &FfiRegistry = unsafe { jlong_to_ref(handle, "registry")? };
        // SAFETY: Validated by `jni_read_utf8`.
        let alias = unsafe { jni_read_utf8(env, alias_utf8, "alias")? };
        // SAFETY: Validated by `jni_read_bytes`.
        let bytes = unsafe { jni_read_bytes(env, data, "index")? };
        let res = reg.reload_bytes(&alias, bytes, verify != 0)?;
        // SAFETY: `env` is valid for JNI calls.
        unsafe { jni_new_bytes(env, res.as_bytes()) }
    })
}

/// JNI: `io.siltsearch.SiltNative.nativeRegistrySearch(handle, aliasUtf8, queryUtf8, policyUtf8?): ByteArray`
///
/// # Safety
/// `handle` and byte arrays must be valid JNI values.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn Java_io_siltsearch_SiltNative_nativeRegistrySearch(
    env: *mut JniEnv,
    _cls: JClass,
    handle: JLong,
    alias_utf8: JByteArray,
    query_utf8: JByteArray,
    policy_utf8: JByteArray,
) -> JByteArray {
    jni_boundary(env, ptr::null_mut(), || {
        // SAFETY: Validated by helpers.
        let reg: &FfiRegistry = unsafe { jlong_to_ref(handle, "registry")? };
        // SAFETY: Validated by `jni_read_utf8`.
        let alias = unsafe { jni_read_utf8(env, alias_utf8, "alias")? };
        // SAFETY: Validated by `jni_read_utf8`.
        let query = unsafe { jni_read_utf8(env, query_utf8, "query")? };
        // SAFETY: Validated by `jni_read_optional_utf8`.
        let policy = unsafe { jni_read_optional_utf8(env, policy_utf8, "policy")? };
        let res = if let Some(p) = policy.as_deref() {
            reg.search_with_policy_json(&alias, &query, Some(p))?
        } else {
            reg.search_json(&alias, &query)?
        };
        // SAFETY: `env` is valid for JNI calls.
        unsafe { jni_new_bytes(env, res.as_bytes()) }
    })
}

/// JNI: `io.siltsearch.SiltNative.nativeRegistryInfo(handle, aliasUtf8): ByteArray`
///
/// # Safety
/// `handle` and `alias_utf8` must be valid JNI values.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn Java_io_siltsearch_SiltNative_nativeRegistryInfo(
    env: *mut JniEnv,
    _cls: JClass,
    handle: JLong,
    alias_utf8: JByteArray,
) -> JByteArray {
    jni_boundary(env, ptr::null_mut(), || {
        // SAFETY: Validated by helpers.
        let reg: &FfiRegistry = unsafe { jlong_to_ref(handle, "registry")? };
        // SAFETY: Validated by `jni_read_utf8`.
        let alias = unsafe { jni_read_utf8(env, alias_utf8, "alias")? };
        let res = reg.info_json(&alias)?;
        // SAFETY: `env` is valid for JNI calls.
        unsafe { jni_new_bytes(env, res.as_bytes()) }
    })
}

/// JNI: `io.siltsearch.SiltNative.nativeRegistryClose(handle, aliasUtf8): Boolean`
///
/// # Safety
/// `handle` and `alias_utf8` must be valid JNI values.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn Java_io_siltsearch_SiltNative_nativeRegistryClose(
    env: *mut JniEnv,
    _cls: JClass,
    handle: JLong,
    alias_utf8: JByteArray,
) -> JBoolean {
    jni_boundary(env, 0, || {
        // SAFETY: Validated by helpers.
        let reg: &FfiRegistry = unsafe { jlong_to_ref(handle, "registry")? };
        // SAFETY: Validated by `jni_read_utf8`.
        let alias = unsafe { jni_read_utf8(env, alias_utf8, "alias")? };
        Ok(JBoolean::from(reg.close(&alias)?))
    })
}

#[cfg(test)]
mod tests {
    use std::cell::RefCell;
    use std::ffi::CStr;

    use super::*;

    struct MockJniState {
        arrays: Vec<Vec<u8>>,
        last_exception: Option<(String, String)>,
    }

    thread_local! {
        static MOCK_STATE: RefCell<MockJniState> = const {
            RefCell::new(MockJniState {
                arrays: Vec::new(),
                last_exception: None,
            })
        };
    }

    unsafe extern "C" fn mock_find_class(_env: *mut JniEnv, name: *const c_char) -> JClass {
        // SAFETY: `name` is a valid C string passed by `jni_throw`.
        let s = unsafe { CStr::from_ptr(name) }
            .to_string_lossy()
            .into_owned();
        Box::into_raw(Box::new(s)).cast::<c_void>()
    }

    unsafe extern "C" fn mock_throw_new(
        _env: *mut JniEnv,
        cls: JClass,
        msg: *const c_char,
    ) -> JInt {
        // SAFETY: `cls` was allocated by `mock_find_class`, `msg` is a valid C string.
        let class_name = unsafe { &*cls.cast::<String>() }.clone();
        // SAFETY: `msg` is a valid C string from `jni_throw`.
        let msg_str = unsafe { CStr::from_ptr(msg) }
            .to_string_lossy()
            .into_owned();
        MOCK_STATE.with(|s| {
            s.borrow_mut().last_exception = Some((class_name, msg_str));
        });
        0
    }

    unsafe extern "C" fn mock_delete_local_ref(_env: *mut JniEnv, obj: JObject) {
        if !obj.is_null() {
            // SAFETY: `obj` was allocated by `mock_find_class`.
            let _ = unsafe { Box::from_raw(obj.cast::<String>()) };
        }
    }

    unsafe extern "C" fn mock_get_array_length(_env: *mut JniEnv, arr: JObject) -> JSize {
        let idx = (arr as usize).saturating_sub(1);
        MOCK_STATE.with(|s| {
            let state = s.borrow();
            let len = state.arrays.get(idx).map_or(0, Vec::len);
            JSize::try_from(len).unwrap_or(0)
        })
    }

    unsafe extern "C" fn mock_new_byte_array(_env: *mut JniEnv, len: JSize) -> JByteArray {
        let size = usize::try_from(len).unwrap_or(0);
        MOCK_STATE.with(|s| {
            let mut state = s.borrow_mut();
            state.arrays.push(vec![0_u8; size]);
            state.arrays.len() as JByteArray
        })
    }

    unsafe extern "C" fn mock_get_byte_array_region(
        _env: *mut JniEnv,
        arr: JByteArray,
        start: JSize,
        len: JSize,
        buf: *mut JByte,
    ) {
        let idx = (arr as usize).saturating_sub(1);
        let start_u = usize::try_from(start).unwrap_or(0);
        let len_u = usize::try_from(len).unwrap_or(0);
        MOCK_STATE.with(|s| {
            let state = s.borrow();
            if let Some(src) = state
                .arrays
                .get(idx)
                .and_then(|v| v.get(start_u..start_u.saturating_add(len_u)))
            {
                // SAFETY: Caller allocated `buf` for `len_u` bytes.
                unsafe {
                    ptr::copy_nonoverlapping(src.as_ptr(), buf.cast::<u8>(), len_u);
                }
            }
        });
    }

    unsafe extern "C" fn mock_set_byte_array_region(
        _env: *mut JniEnv,
        arr: JByteArray,
        start: JSize,
        len: JSize,
        buf: *const JByte,
    ) {
        let idx = (arr as usize).saturating_sub(1);
        let start_u = usize::try_from(start).unwrap_or(0);
        let len_u = usize::try_from(len).unwrap_or(0);
        // SAFETY: Caller guarantees `buf` is valid for `len_u` bytes.
        let src = unsafe { std::slice::from_raw_parts(buf.cast::<u8>(), len_u) };
        MOCK_STATE.with(|s| {
            let mut state = s.borrow_mut();
            if let Some(dst) = state
                .arrays
                .get_mut(idx)
                .and_then(|v| v.get_mut(start_u..start_u.saturating_add(len_u)))
            {
                dst.copy_from_slice(src);
            }
        });
    }

    fn alloc_mock_bytes(data: &[u8]) -> JByteArray {
        MOCK_STATE.with(|s| {
            let mut state = s.borrow_mut();
            state.arrays.push(data.to_vec());
            state.arrays.len() as JByteArray
        })
    }

    fn read_mock_bytes(arr: JByteArray) -> Vec<u8> {
        let idx = (arr as usize).saturating_sub(1);
        MOCK_STATE.with(|s| s.borrow().arrays.get(idx).cloned().unwrap_or_default())
    }

    fn mock_vtable() -> [*const c_void; 233] {
        let mut vtable = [ptr::null::<c_void>(); 233];
        if let Some(slot) = vtable.get_mut(SLOT_FIND_CLASS) {
            *slot = mock_find_class as *const c_void;
        }
        if let Some(slot) = vtable.get_mut(SLOT_THROW_NEW) {
            *slot = mock_throw_new as *const c_void;
        }
        if let Some(slot) = vtable.get_mut(SLOT_DELETE_LOCAL_REF) {
            *slot = mock_delete_local_ref as *const c_void;
        }
        if let Some(slot) = vtable.get_mut(SLOT_GET_ARRAY_LENGTH) {
            *slot = mock_get_array_length as *const c_void;
        }
        if let Some(slot) = vtable.get_mut(SLOT_NEW_BYTE_ARRAY) {
            *slot = mock_new_byte_array as *const c_void;
        }
        if let Some(slot) = vtable.get_mut(SLOT_GET_BYTE_ARRAY_REGION) {
            *slot = mock_get_byte_array_region as *const c_void;
        }
        if let Some(slot) = vtable.get_mut(SLOT_SET_BYTE_ARRAY_REGION) {
            *slot = mock_set_byte_array_region as *const c_void;
        }
        vtable
    }

    #[test]
    fn jni_mock_vtable_end_to_end_open_search_policy_and_exception() -> FfiResult<()> {
        MOCK_STATE.with(|s| {
            let mut state = s.borrow_mut();
            state.arrays.clear();
            state.last_exception = None;
        });

        let vtable = mock_vtable();
        let mut env_ptr: JniEnv = vtable.as_ptr();
        let env: *mut JniEnv = &raw mut env_ptr;

        let bytes = crate::core::tests::sample_silt_bytes()?;
        let data_arr = alloc_mock_bytes(&bytes);
        let q_arr = alloc_mock_bytes(r#"{"q":"まぐかっぷ","limit":5}"#.as_bytes());
        let strict_policy = alloc_mock_bytes(br#"{"max_limit":2}"#);

        // SAFETY: Driving JNI entry points through our test mock `JNIEnv`.
        unsafe {
            let ver_arr = Java_io_siltsearch_SiltNative_nativeVersion(env, ptr::null_mut());
            assert_eq!(
                read_mock_bytes(ver_arr),
                env!("CARGO_PKG_VERSION").as_bytes()
            );

            let handle =
                Java_io_siltsearch_SiltNative_nativeOpenBytes(env, ptr::null_mut(), data_arr, 1);
            assert_ne!(handle, 0);
            assert_eq!(
                Java_io_siltsearch_SiltNative_nativeDocCount(env, ptr::null_mut(), handle),
                2
            );

            let res_arr =
                Java_io_siltsearch_SiltNative_nativeSearch(env, ptr::null_mut(), handle, q_arr);
            let res_str = String::from_utf8(read_mock_bytes(res_arr)).unwrap_or_default();
            assert!(res_str.contains("101"));

            // Exceeding policy max_limit throws IllegalArgumentException via JNI.
            let bad = Java_io_siltsearch_SiltNative_nativeSearchWithPolicy(
                env,
                ptr::null_mut(),
                handle,
                q_arr,
                strict_policy,
            );
            assert!(bad.is_null());
            let exc = MOCK_STATE.with(|s| s.borrow().last_exception.clone());
            assert_eq!(
                exc.as_ref().map(|(c, _)| c.as_str()),
                Some("java/lang/IllegalArgumentException")
            );

            Java_io_siltsearch_SiltNative_nativeClose(env, ptr::null_mut(), handle);
        }
        Ok(())
    }

    #[test]
    fn handles_keep_the_tag_that_android_puts_on_heap_pointers() {
        for address in [1, 0x7000_1234_5678, usize::MAX >> 1, usize::MAX] {
            assert_eq!(jlong_to_address(address_to_jlong(address)), Some(address));
        }
        #[cfg(target_pointer_width = "64")]
        {
            let tagged = 0xb400_0071_2345_6780_usize;
            assert!(address_to_jlong(tagged) < 0);
            assert_eq!(jlong_to_address(address_to_jlong(tagged)), Some(tagged));
        }
        assert_eq!(jlong_to_address(0), None);
    }

    unsafe extern "C" fn mock_exception_check(_env: *mut JniEnv) -> JBoolean {
        1
    }

    #[test]
    fn pending_java_exception_is_not_replaced() {
        MOCK_STATE.with(|s| s.borrow_mut().last_exception = None);
        let mut vtable = mock_vtable();
        if let Some(slot) = vtable.get_mut(SLOT_EXCEPTION_CHECK) {
            *slot = mock_exception_check as *const c_void;
        }
        let mut env_ptr: JniEnv = vtable.as_ptr();
        let err = FfiError::new(StatusCode::Internal, "JNI NewByteArray returned null");
        // SAFETY: Driving `jni_throw` through our test mock `JNIEnv`.
        unsafe { jni_throw(&raw mut env_ptr, &err) };
        assert_eq!(MOCK_STATE.with(|s| s.borrow().last_exception.clone()), None);
    }
}
