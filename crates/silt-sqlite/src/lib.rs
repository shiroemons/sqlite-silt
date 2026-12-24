//! Thin SQLite loadable extension wrapping `silt-engine`.
//!
//! All FFI entry points and SQLite callbacks pass through [`ffi_panic_boundary`] so Rust panics
//! can never unwind across the C ABI boundary into SQLite.

use std::ffi::{c_char, c_int};
use std::panic::{AssertUnwindSafe, catch_unwind};

use zeroize::Zeroizing;

mod ffi;
pub mod registry;
mod vtab;

pub use ffi::{Sqlite3, Sqlite3ApiRoutines};
pub use registry::{IndexRegistry, global_registry};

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

/// SQLite C-ABI entry point invoked when SQLite loads `libsilt.so` / `libsilt.dylib`.
///
/// Registers scalar functions (`silt_open`, `silt_reload`, `silt_info`, `silt_close`,
/// `silt_search`) and the `silt_hits` eponymous table-valued function.
///
/// # Safety
/// Must only be invoked by SQLite's extension loader with valid `db`, `pz_err_msg`, and `p_api`
/// pointers conforming to SQLite's loadable extension ABI.
#[expect(
    unsafe_code,
    reason = "SQLite loadable extensions require a C-ABI #[unsafe(no_mangle)] extern \"C\" entry point"
)]
#[unsafe(no_mangle)]
pub unsafe extern "C" fn sqlite3_silt_init(
    db: *mut Sqlite3,
    pz_err_msg: *mut *mut c_char,
    p_api: *const Sqlite3ApiRoutines,
) -> c_int {
    let outcome = ffi_panic_boundary(|| {
        if db.is_null() {
            return Err("sqlite3_silt_init received null db handle".to_owned());
        }
        // SAFETY: `p_api` is provided by SQLite's extension loader.
        let sqlite = unsafe { ffi::init_api(p_api)? };
        // SAFETY: `db` is a valid SQLite handle for the duration of extension initialization.
        unsafe {
            register_scalar_functions(db, &sqlite)?;
            vtab::register_silt_hits(db, &sqlite)?;
        }
        Ok(())
    });

    match outcome {
        Ok(()) => ffi::SQLITE_OK,
        Err(msg) => {
            if !pz_err_msg.is_null()
                && let Ok(sqlite) = ffi::api()
            {
                // SAFETY: `pz_err_msg` is writable and SQLite frees `*pz_err_msg` via `sqlite3_free`.
                unsafe {
                    *pz_err_msg = sqlite.alloc_sqlite_cstring(&msg);
                }
            }
            ffi::SQLITE_ERROR
        }
    }
}

#[expect(
    unsafe_code,
    reason = "registering C-ABI SQLite scalar functions via sqlite3_api_routines"
)]
unsafe fn register_scalar_functions(
    db: *mut Sqlite3,
    sqlite: &ffi::SqliteApi,
) -> Result<(), String> {
    let read_only = ffi::SQLITE_UTF8;
    // A database file from an untrusted source must not be able to open files or replace an index just
    // because somebody reads from one of its views.
    let direct_only = sqlite.direct_only_flags();
    // SAFETY: `db` is valid and all callbacks are static `extern "C"` functions wrapped in `ffi_panic_boundary`.
    unsafe {
        sqlite.create_scalar_function(db, c"silt_open", 2, direct_only, sql_silt_open)?;
        sqlite.create_scalar_function(
            db,
            c"silt_open_encrypted",
            3,
            direct_only,
            sql_silt_open_encrypted,
        )?;
        sqlite.create_scalar_function(
            db,
            c"silt_open_passphrase",
            3,
            direct_only,
            sql_silt_open_passphrase,
        )?;
        sqlite.create_scalar_function(db, c"silt_reload", 2, direct_only, sql_silt_reload)?;
        sqlite.create_scalar_function(
            db,
            c"silt_reload_encrypted",
            3,
            direct_only,
            sql_silt_reload_encrypted,
        )?;
        sqlite.create_scalar_function(
            db,
            c"silt_reload_passphrase",
            3,
            direct_only,
            sql_silt_reload_passphrase,
        )?;
        sqlite.create_scalar_function(db, c"silt_info", 1, read_only, sql_silt_info)?;
        sqlite.create_scalar_function(db, c"silt_info", 2, read_only, sql_silt_info_with_policy)?;
        sqlite.create_scalar_function(db, c"silt_close", 1, direct_only, sql_silt_close)?;
        sqlite.create_scalar_function(db, c"silt_search", 2, read_only, sql_silt_search)?;
        sqlite.create_scalar_function(
            db,
            c"silt_search",
            3,
            read_only,
            sql_silt_search_with_policy,
        )?;
    }
    Ok(())
}

#[expect(unsafe_code, reason = "SQLite scalar function callback ABI")]
unsafe fn dispatch_text_scalar<F>(ctx: *mut ffi::Sqlite3Context, f: F)
where
    F: FnOnce(&ffi::SqliteApi) -> Result<String, String>,
{
    let outcome = ffi_panic_boundary(|| {
        let sqlite = ffi::api()?;
        let out = f(&sqlite)?;
        Ok((sqlite, out))
    });
    match outcome {
        Ok((sqlite, text)) => {
            // SAFETY: `ctx` is a valid SQLite function context.
            unsafe { sqlite.result_text(ctx, &text) };
        }
        Err(msg) => {
            if let Ok(sqlite) = ffi::api() {
                // SAFETY: `ctx` is a valid SQLite function context.
                unsafe { sqlite.result_error(ctx, &msg) };
            }
        }
    }
}

#[expect(unsafe_code, reason = "SQLite scalar function callback ABI")]
unsafe extern "C" fn sql_silt_open(
    ctx: *mut ffi::Sqlite3Context,
    arg_count: c_int,
    args: *mut *mut ffi::Sqlite3Value,
) {
    // SAFETY: SQLite provides valid `ctx`, `arg_count`, and `args` for the duration of this callback.
    unsafe {
        dispatch_text_scalar(ctx, |sqlite| {
            let alias = sqlite.arg_string(args, arg_count, 0, "silt_open alias")?;
            let path = sqlite.arg_string(args, arg_count, 1, "silt_open path")?;
            global_registry().open(&alias, &path)
        });
    }
}

#[expect(unsafe_code, reason = "SQLite scalar function callback ABI")]
unsafe extern "C" fn sql_silt_open_encrypted(
    ctx: *mut ffi::Sqlite3Context,
    arg_count: c_int,
    args: *mut *mut ffi::Sqlite3Value,
) {
    // SAFETY: SQLite provides valid `ctx`, `arg_count`, and `args` for the duration of this callback.
    unsafe {
        dispatch_text_scalar(ctx, |sqlite| {
            let alias = sqlite.arg_string(args, arg_count, 0, "silt_open_encrypted alias")?;
            let path = sqlite.arg_string(args, arg_count, 1, "silt_open_encrypted path")?;
            let key_hex = Zeroizing::new(sqlite.arg_string(
                args,
                arg_count,
                2,
                "silt_open_encrypted key_hex",
            )?);
            let key = silt_engine::SiltKey::from_hex(&key_hex)
                .map_err(|err| format!("silt_open_encrypted invalid key: {err}"))?;
            global_registry().open_with_key(&alias, &path, &key)
        });
    }
}

#[expect(unsafe_code, reason = "SQLite scalar function callback ABI")]
unsafe extern "C" fn sql_silt_reload_encrypted(
    ctx: *mut ffi::Sqlite3Context,
    arg_count: c_int,
    args: *mut *mut ffi::Sqlite3Value,
) {
    // SAFETY: SQLite provides valid `ctx`, `arg_count`, and `args` for the duration of this callback.
    unsafe {
        dispatch_text_scalar(ctx, |sqlite| {
            let alias = sqlite.arg_string(args, arg_count, 0, "silt_reload_encrypted alias")?;
            let path = sqlite.arg_string(args, arg_count, 1, "silt_reload_encrypted path")?;
            let key_hex = Zeroizing::new(sqlite.arg_string(
                args,
                arg_count,
                2,
                "silt_reload_encrypted key_hex",
            )?);
            let key = silt_engine::SiltKey::from_hex(&key_hex)
                .map_err(|err| format!("silt_reload_encrypted invalid key: {err}"))?;
            global_registry().reload_with_key(&alias, &path, &key)
        });
    }
}

#[expect(unsafe_code, reason = "SQLite scalar function callback ABI")]
unsafe extern "C" fn sql_silt_open_passphrase(
    ctx: *mut ffi::Sqlite3Context,
    arg_count: c_int,
    args: *mut *mut ffi::Sqlite3Value,
) {
    // SAFETY: SQLite provides valid `ctx`, `arg_count`, and `args` for the duration of this callback.
    unsafe {
        dispatch_text_scalar(ctx, |sqlite| {
            let alias = sqlite.arg_string(args, arg_count, 0, "silt_open_passphrase alias")?;
            let path = sqlite.arg_string(args, arg_count, 1, "silt_open_passphrase path")?;
            let passphrase =
                sqlite.arg_string(args, arg_count, 2, "silt_open_passphrase passphrase")?;
            let key = silt_engine::SiltKey::from_passphrase(passphrase)
                .map_err(|err| format!("silt_open_passphrase invalid passphrase: {err}"))?;
            global_registry().open_with_key(&alias, &path, &key)
        });
    }
}

#[expect(unsafe_code, reason = "SQLite scalar function callback ABI")]
unsafe extern "C" fn sql_silt_reload_passphrase(
    ctx: *mut ffi::Sqlite3Context,
    arg_count: c_int,
    args: *mut *mut ffi::Sqlite3Value,
) {
    // SAFETY: SQLite provides valid `ctx`, `arg_count`, and `args` for the duration of this callback.
    unsafe {
        dispatch_text_scalar(ctx, |sqlite| {
            let alias = sqlite.arg_string(args, arg_count, 0, "silt_reload_passphrase alias")?;
            let path = sqlite.arg_string(args, arg_count, 1, "silt_reload_passphrase path")?;
            let passphrase =
                sqlite.arg_string(args, arg_count, 2, "silt_reload_passphrase passphrase")?;
            let key = silt_engine::SiltKey::from_passphrase(passphrase)
                .map_err(|err| format!("silt_reload_passphrase invalid passphrase: {err}"))?;
            global_registry().reload_with_key(&alias, &path, &key)
        });
    }
}

#[expect(unsafe_code, reason = "SQLite scalar function callback ABI")]
unsafe extern "C" fn sql_silt_reload(
    ctx: *mut ffi::Sqlite3Context,
    arg_count: c_int,
    args: *mut *mut ffi::Sqlite3Value,
) {
    // SAFETY: SQLite provides valid `ctx`, `arg_count`, and `args` for the duration of this callback.
    unsafe {
        dispatch_text_scalar(ctx, |sqlite| {
            let alias = sqlite.arg_string(args, arg_count, 0, "silt_reload alias")?;
            let path = sqlite.arg_string(args, arg_count, 1, "silt_reload path")?;
            global_registry().reload(&alias, &path)
        });
    }
}

#[expect(unsafe_code, reason = "SQLite scalar function callback ABI")]
unsafe extern "C" fn sql_silt_info(
    ctx: *mut ffi::Sqlite3Context,
    arg_count: c_int,
    args: *mut *mut ffi::Sqlite3Value,
) {
    // SAFETY: SQLite provides valid `ctx`, `arg_count`, and `args` for the duration of this callback.
    unsafe {
        dispatch_text_scalar(ctx, |sqlite| {
            let alias = sqlite.arg_string(args, arg_count, 0, "silt_info alias")?;
            global_registry().info(&alias)
        });
    }
}

#[expect(unsafe_code, reason = "SQLite scalar function callback ABI")]
unsafe extern "C" fn sql_silt_close(
    ctx: *mut ffi::Sqlite3Context,
    arg_count: c_int,
    args: *mut *mut ffi::Sqlite3Value,
) {
    let outcome = ffi_panic_boundary(|| {
        let sqlite = ffi::api()?;
        // SAFETY: SQLite provides valid `arg_count` and `args` for the duration of this callback.
        let alias = unsafe { sqlite.arg_string(args, arg_count, 0, "silt_close alias")? };
        let closed = global_registry().close(&alias)?;
        Ok((sqlite, closed))
    });
    match outcome {
        Ok((sqlite, closed)) => {
            // SAFETY: `ctx` is a valid SQLite function context.
            unsafe { sqlite.result_int64(ctx, closed) };
        }
        Err(msg) => {
            if let Ok(sqlite) = ffi::api() {
                // SAFETY: `ctx` is a valid SQLite function context.
                unsafe { sqlite.result_error(ctx, &msg) };
            }
        }
    }
}

#[expect(unsafe_code, reason = "SQLite scalar function callback ABI")]
unsafe extern "C" fn sql_silt_search(
    ctx: *mut ffi::Sqlite3Context,
    arg_count: c_int,
    args: *mut *mut ffi::Sqlite3Value,
) {
    // SAFETY: SQLite provides valid `ctx`, `arg_count`, and `args` for the duration of this callback.
    unsafe {
        dispatch_text_scalar(ctx, |sqlite| {
            let alias = sqlite.arg_string(args, arg_count, 0, "silt_search alias")?;
            let query_json = sqlite.arg_string(args, arg_count, 1, "silt_search query_json")?;
            global_registry().search_json(&alias, &query_json)
        });
    }
}

#[expect(unsafe_code, reason = "SQLite scalar function callback ABI")]
unsafe extern "C" fn sql_silt_search_with_policy(
    ctx: *mut ffi::Sqlite3Context,
    arg_count: c_int,
    args: *mut *mut ffi::Sqlite3Value,
) {
    // SAFETY: SQLite provides valid `ctx`, `arg_count`, and `args` for the duration of this callback.
    unsafe {
        dispatch_text_scalar(ctx, |sqlite| {
            let alias = sqlite.arg_string(args, arg_count, 0, "silt_search alias")?;
            let query_json = sqlite.arg_string(args, arg_count, 1, "silt_search query_json")?;
            let policy_json = sqlite.arg_string(args, arg_count, 2, "silt_search policy_json")?;
            global_registry().search_json_with_policy(&alias, &query_json, &policy_json)
        });
    }
}

#[expect(unsafe_code, reason = "SQLite scalar function callback ABI")]
unsafe extern "C" fn sql_silt_info_with_policy(
    ctx: *mut ffi::Sqlite3Context,
    arg_count: c_int,
    args: *mut *mut ffi::Sqlite3Value,
) {
    // SAFETY: SQLite provides valid `ctx`, `arg_count`, and `args` for the duration of this callback.
    unsafe {
        dispatch_text_scalar(ctx, |sqlite| {
            let alias = sqlite.arg_string(args, arg_count, 0, "silt_info alias")?;
            let policy_json = sqlite.arg_string(args, arg_count, 1, "silt_info policy_json")?;
            global_registry().info_with_policy(&alias, &policy_json)
        });
    }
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
