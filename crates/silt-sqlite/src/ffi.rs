//! Minimal, version-safe SQLite 3.3.7+ C-ABI bindings for loadable extensions.
//!
//! SQLite's `sqlite3_api_routines` dispatch table is strictly append-only across all 3.x releases.
//! By targeting only the core prefix (slots `0..=113`, present since SQLite 3.3.7) and gating
//! `vtab_config` (slot `177`, SQLite 3.7.7+) and `estimatedRows` (SQLite 3.8.2+) on the runtime
//! `libversion_number()`, `libsilt.so` loads cleanly across Debian 12 (`3.40.1`), Ubuntu (`3.37+`),
//! macOS, and modern SQLite (`3.54+`) without `VersionMismatch` failures or C header dependencies.

#![expect(
    unsafe_code,
    reason = "SQLite loadable extension C-ABI definitions and function-pointer dispatch"
)]
#![expect(
    clippy::redundant_pub_crate,
    reason = "pub(crate) satisfies rustc unreachable_pub inside private module ffi"
)]

use std::ffi::{CStr, c_char, c_int, c_uchar, c_void};
use std::ptr;
use std::sync::RwLock;

pub(crate) const SQLITE_OK: c_int = 0;
pub(crate) const SQLITE_ERROR: c_int = 1;
pub(crate) const SQLITE_CONSTRAINT: c_int = 19;
pub(crate) const SQLITE_UTF8: c_int = 1;
const SQLITE_DIRECTONLY: c_int = 0x0008_0000;
pub(crate) const SQLITE_NULL: c_int = 5;
pub(crate) const SQLITE_INDEX_CONSTRAINT_EQ: c_uchar = 2;
pub(crate) const SQLITE_VTAB_INNOCUOUS: c_int = 2;

const MIN_SQLITE_VERSION: c_int = 3_003_007;
const SQLITE_VERSION_VTAB_CONFIG: c_int = 3_007_007;
const SQLITE_VERSION_ESTIMATED_ROWS: c_int = 3_008_002;
const SQLITE_VERSION_DIRECTONLY: c_int = 3_030_000;
const SQLITE_VERSION_VTAB_INNOCUOUS: c_int = 3_031_000;

/// Opaque SQLite database handle.
#[repr(C)]
#[derive(Debug)]
pub struct Sqlite3 {
    _unused: [u8; 0],
}

/// Opaque SQLite function context handle.
#[repr(C)]
#[derive(Debug)]
pub(crate) struct Sqlite3Context {
    _unused: [u8; 0],
}

/// Opaque SQLite typed value handle.
#[repr(C)]
#[derive(Debug)]
pub(crate) struct Sqlite3Value {
    _unused: [u8; 0],
}

pub(crate) type ScalarCallback =
    unsafe extern "C" fn(*mut Sqlite3Context, c_int, *mut *mut Sqlite3Value);
pub(crate) type DestructorFn = unsafe extern "C" fn(*mut c_void);
type CreateFunctionFn = unsafe extern "C" fn(
    *mut Sqlite3,
    *const c_char,
    c_int,
    c_int,
    *mut c_void,
    Option<ScalarCallback>,
    Option<ScalarCallback>,
    Option<unsafe extern "C" fn(*mut Sqlite3Context)>,
) -> c_int;
type UnusedFn = unsafe extern "C" fn();

/// Base struct for SQLite virtual tables (`sqlite3_vtab`).
#[repr(C)]
#[derive(Debug, Copy, Clone)]
pub(crate) struct Sqlite3Vtab {
    pub(crate) p_module: *const Sqlite3Module,
    pub(crate) n_ref: c_int,
    pub(crate) z_err_msg: *mut c_char,
}

impl Default for Sqlite3Vtab {
    fn default() -> Self {
        Self {
            p_module: ptr::null(),
            n_ref: 0,
            z_err_msg: ptr::null_mut(),
        }
    }
}

/// Base struct for SQLite virtual table cursors (`sqlite3_vtab_cursor`).
#[repr(C)]
#[derive(Debug, Copy, Clone)]
pub(crate) struct Sqlite3VtabCursor {
    pub(crate) p_vtab: *mut Sqlite3Vtab,
}

impl Default for Sqlite3VtabCursor {
    fn default() -> Self {
        Self {
            p_vtab: ptr::null_mut(),
        }
    }
}

/// Constraint entry inside `sqlite3_index_info`.
#[repr(C)]
#[derive(Debug, Copy, Clone)]
pub(crate) struct Sqlite3IndexConstraint {
    pub(crate) i_column: c_int,
    pub(crate) op: c_uchar,
    pub(crate) usable: c_uchar,
    pub(crate) i_term_offset: c_int,
}

/// `ORDER BY` term inside `sqlite3_index_info`.
#[repr(C)]
#[derive(Debug, Copy, Clone)]
pub(crate) struct Sqlite3IndexOrderBy {
    pub(crate) i_column: c_int,
    pub(crate) desc: c_uchar,
}

/// Constraint usage output inside `sqlite3_index_info`.
#[repr(C)]
#[derive(Debug, Copy, Clone)]
pub(crate) struct Sqlite3IndexConstraintUsage {
    pub(crate) argv_index: c_int,
    pub(crate) omit: c_uchar,
}

/// Query planner descriptor passed to `xBestIndex` (`sqlite3_index_info`).
#[repr(C)]
#[derive(Debug, Copy, Clone)]
pub(crate) struct Sqlite3IndexInfo {
    pub(crate) n_constraint: c_int,
    pub(crate) a_constraint: *mut Sqlite3IndexConstraint,
    pub(crate) n_order_by: c_int,
    pub(crate) a_order_by: *mut Sqlite3IndexOrderBy,
    pub(crate) a_constraint_usage: *mut Sqlite3IndexConstraintUsage,
    pub(crate) idx_num: c_int,
    pub(crate) idx_str: *mut c_char,
    pub(crate) need_to_free_idx_str: c_int,
    pub(crate) order_by_consumed: c_int,
    pub(crate) estimated_cost: f64,
    // Present since SQLite 3.8.2 (`SQLITE_VERSION_ESTIMATED_ROWS`).
    pub(crate) estimated_rows: i64,
}

/// SQLite virtual table module method table (`sqlite3_module`, `iVersion = 1`).
#[repr(C)]
#[derive(Debug, Copy, Clone)]
pub(crate) struct Sqlite3Module {
    pub(crate) i_version: c_int,
    pub(crate) x_create: Option<
        unsafe extern "C" fn(
            *mut Sqlite3,
            *mut c_void,
            c_int,
            *const *const c_char,
            *mut *mut Sqlite3Vtab,
            *mut *mut c_char,
        ) -> c_int,
    >,
    pub(crate) x_connect: Option<
        unsafe extern "C" fn(
            *mut Sqlite3,
            *mut c_void,
            c_int,
            *const *const c_char,
            *mut *mut Sqlite3Vtab,
            *mut *mut c_char,
        ) -> c_int,
    >,
    pub(crate) x_best_index:
        Option<unsafe extern "C" fn(*mut Sqlite3Vtab, *mut Sqlite3IndexInfo) -> c_int>,
    pub(crate) x_disconnect: Option<unsafe extern "C" fn(*mut Sqlite3Vtab) -> c_int>,
    pub(crate) x_destroy: Option<unsafe extern "C" fn(*mut Sqlite3Vtab) -> c_int>,
    pub(crate) x_open:
        Option<unsafe extern "C" fn(*mut Sqlite3Vtab, *mut *mut Sqlite3VtabCursor) -> c_int>,
    pub(crate) x_close: Option<unsafe extern "C" fn(*mut Sqlite3VtabCursor) -> c_int>,
    pub(crate) x_filter: Option<
        unsafe extern "C" fn(
            *mut Sqlite3VtabCursor,
            c_int,
            *const c_char,
            c_int,
            *mut *mut Sqlite3Value,
        ) -> c_int,
    >,
    pub(crate) x_next: Option<unsafe extern "C" fn(*mut Sqlite3VtabCursor) -> c_int>,
    pub(crate) x_eof: Option<unsafe extern "C" fn(*mut Sqlite3VtabCursor) -> c_int>,
    pub(crate) x_column:
        Option<unsafe extern "C" fn(*mut Sqlite3VtabCursor, *mut Sqlite3Context, c_int) -> c_int>,
    pub(crate) x_rowid: Option<unsafe extern "C" fn(*mut Sqlite3VtabCursor, *mut i64) -> c_int>,
    pub(crate) x_update: Option<UnusedFn>,
    pub(crate) x_begin: Option<UnusedFn>,
    pub(crate) x_sync: Option<UnusedFn>,
    pub(crate) x_commit: Option<UnusedFn>,
    pub(crate) x_rollback: Option<UnusedFn>,
    pub(crate) x_find_function: Option<UnusedFn>,
    pub(crate) x_rename: Option<UnusedFn>,
}

// `Sqlite3Module` contains only immutable `i32` and C function pointers; safe to share in a static.
// SAFETY: Function pointers have no interior mutability and are thread-safe to read concurrently.
unsafe impl Sync for Sqlite3Module {}

/// Core prefix of SQLite's `sqlite3_api_routines` dispatch table (slots `0..=113`, SQLite 3.3.7+).
#[repr(C)]
#[derive(Debug)]
pub struct Sqlite3ApiRoutines {
    _pad0: [Option<UnusedFn>; 45],
    // Slot 45
    create_function: Option<CreateFunctionFn>,
    _pad1: [Option<UnusedFn>; 1],
    // Slot 47
    create_module: Option<
        unsafe extern "C" fn(
            *mut Sqlite3,
            *const c_char,
            *const Sqlite3Module,
            *mut c_void,
        ) -> c_int,
    >,
    _pad2: [Option<UnusedFn>; 2],
    // Slot 50
    declare_vtab: Option<unsafe extern "C" fn(*mut Sqlite3, *const c_char) -> c_int>,
    _pad3: [Option<UnusedFn>; 7],
    // Slot 58
    free: Option<DestructorFn>,
    _pad4: [Option<UnusedFn>; 8],
    // Slot 67
    libversion_number: Option<unsafe extern "C" fn() -> c_int>,
    // Slot 68
    malloc: Option<unsafe extern "C" fn(c_int) -> *mut c_void>,
    _pad5: [Option<UnusedFn>; 10],
    // Slot 79
    result_double: Option<unsafe extern "C" fn(*mut Sqlite3Context, f64)>,
    // Slot 80
    result_error: Option<unsafe extern "C" fn(*mut Sqlite3Context, *const c_char, c_int)>,
    _pad6: [Option<UnusedFn>; 2],
    // Slot 83
    result_int64: Option<unsafe extern "C" fn(*mut Sqlite3Context, i64)>,
    // Slot 84
    result_null: Option<unsafe extern "C" fn(*mut Sqlite3Context)>,
    // Slot 85
    result_text: Option<
        unsafe extern "C" fn(*mut Sqlite3Context, *const c_char, c_int, Option<DestructorFn>),
    >,
    _pad7: [Option<UnusedFn>; 17],
    // Slot 103
    value_bytes: Option<unsafe extern "C" fn(*mut Sqlite3Value) -> c_int>,
    _pad8: [Option<UnusedFn>; 5],
    // Slot 109
    value_text: Option<unsafe extern "C" fn(*mut Sqlite3Value) -> *const c_uchar>,
    _pad9: [Option<UnusedFn>; 3],
    // Slot 113
    value_type: Option<unsafe extern "C" fn(*mut Sqlite3Value) -> c_int>,
}

/// Extended prefix of `sqlite3_api_routines` up to `vtab_config` (slot `177`, SQLite 3.7.7+).
#[repr(C)]
struct Sqlite3ApiRoutines30707 {
    core: Sqlite3ApiRoutines,
    _pad10: [Option<UnusedFn>; 63],
    // Slot 177
    vtab_config: Option<unsafe extern "C" fn(*mut Sqlite3, c_int, ...) -> c_int>,
}

/// Resolved SQLite C-API dispatch pointers initialized by `sqlite3_silt_init`.
#[derive(Copy, Clone)]
pub(crate) struct SqliteApi {
    version: c_int,
    create_function: CreateFunctionFn,
    create_module: unsafe extern "C" fn(
        *mut Sqlite3,
        *const c_char,
        *const Sqlite3Module,
        *mut c_void,
    ) -> c_int,
    declare_vtab: unsafe extern "C" fn(*mut Sqlite3, *const c_char) -> c_int,
    free: DestructorFn,
    malloc: unsafe extern "C" fn(c_int) -> *mut c_void,
    result_double: unsafe extern "C" fn(*mut Sqlite3Context, f64),
    result_error: unsafe extern "C" fn(*mut Sqlite3Context, *const c_char, c_int),
    result_int64: unsafe extern "C" fn(*mut Sqlite3Context, i64),
    result_null: unsafe extern "C" fn(*mut Sqlite3Context),
    result_text:
        unsafe extern "C" fn(*mut Sqlite3Context, *const c_char, c_int, Option<DestructorFn>),
    value_bytes: unsafe extern "C" fn(*mut Sqlite3Value) -> c_int,
    value_text: unsafe extern "C" fn(*mut Sqlite3Value) -> *const c_uchar,
    value_type: unsafe extern "C" fn(*mut Sqlite3Value) -> c_int,
    vtab_config: Option<unsafe extern "C" fn(*mut Sqlite3, c_int, ...) -> c_int>,
}

static SQLITE_API: RwLock<Option<SqliteApi>> = RwLock::new(None);

/// Initializes the global SQLite API table from the host `p_api` passed to `sqlite3_silt_init`.
///
/// # Safety
/// `p_api` must be a valid pointer to SQLite's `sqlite3_api_routines` table (or null).
pub(crate) unsafe fn init_api(p_api: *const Sqlite3ApiRoutines) -> Result<SqliteApi, String> {
    if p_api.is_null() {
        return Err("SQLite passed a null sqlite3_api_routines pointer".to_owned());
    }

    // SAFETY: Non-null `p_api` conforms to SQLite's loadable extension ABI (core slots 0..=113).
    let core = unsafe { &*p_api };

    let libversion_number = core
        .libversion_number
        .ok_or_else(|| "SQLite API missing libversion_number".to_owned())?;
    // SAFETY: `libversion_number` is a pure C query function with no arguments.
    let version = unsafe { libversion_number() };
    if version < MIN_SQLITE_VERSION {
        return Err(format!(
            "SQLite runtime version {version} is older than required {MIN_SQLITE_VERSION}"
        ));
    }

    let vtab_config = if version >= SQLITE_VERSION_VTAB_CONFIG {
        // SAFETY: Runtime SQLite is >= 3.7.7, so `p_api` includes slot 177 (`vtab_config`).
        let ext = unsafe { &*p_api.cast::<Sqlite3ApiRoutines30707>() };
        ext.vtab_config
    } else {
        None
    };

    let api = SqliteApi {
        version,
        create_function: core
            .create_function
            .ok_or_else(|| "SQLite API missing create_function".to_owned())?,
        create_module: core
            .create_module
            .ok_or_else(|| "SQLite API missing create_module".to_owned())?,
        declare_vtab: core
            .declare_vtab
            .ok_or_else(|| "SQLite API missing declare_vtab".to_owned())?,
        free: core
            .free
            .ok_or_else(|| "SQLite API missing free".to_owned())?,
        malloc: core
            .malloc
            .ok_or_else(|| "SQLite API missing malloc".to_owned())?,
        result_double: core
            .result_double
            .ok_or_else(|| "SQLite API missing result_double".to_owned())?,
        result_error: core
            .result_error
            .ok_or_else(|| "SQLite API missing result_error".to_owned())?,
        result_int64: core
            .result_int64
            .ok_or_else(|| "SQLite API missing result_int64".to_owned())?,
        result_null: core
            .result_null
            .ok_or_else(|| "SQLite API missing result_null".to_owned())?,
        result_text: core
            .result_text
            .ok_or_else(|| "SQLite API missing result_text".to_owned())?,
        value_bytes: core
            .value_bytes
            .ok_or_else(|| "SQLite API missing value_bytes".to_owned())?,
        value_text: core
            .value_text
            .ok_or_else(|| "SQLite API missing value_text".to_owned())?,
        value_type: core
            .value_type
            .ok_or_else(|| "SQLite API missing value_type".to_owned())?,
        vtab_config,
    };

    let mut guard = SQLITE_API
        .write()
        .map_err(|_| "SQLite API registry lock poisoned".to_owned())?;
    *guard = Some(api);
    drop(guard);
    Ok(api)
}

/// Returns the initialized SQLite API dispatch table.
pub(crate) fn api() -> Result<SqliteApi, String> {
    let guard = SQLITE_API
        .read()
        .map_err(|_| "SQLite API registry lock poisoned".to_owned())?;
    guard.ok_or_else(|| "SQLite API not initialized".to_owned())
}

impl SqliteApi {
    pub(crate) const fn supports_estimated_rows(&self) -> bool {
        self.version >= SQLITE_VERSION_ESTIMATED_ROWS
    }

    /// Text encoding of a function that views, triggers and other parts of a schema must not call.
    pub(crate) const fn direct_only_flags(&self) -> c_int {
        if self.version >= SQLITE_VERSION_DIRECTONLY {
            SQLITE_UTF8 | SQLITE_DIRECTONLY
        } else {
            SQLITE_UTF8
        }
    }

    pub(crate) unsafe fn create_scalar_function(
        &self,
        db: *mut Sqlite3,
        name: &CStr,
        n_arg: c_int,
        flags: c_int,
        callback: ScalarCallback,
    ) -> Result<(), String> {
        // SAFETY: `db` is a valid SQLite handle and `name` is a static NUL-terminated C string.
        let rc = unsafe {
            (self.create_function)(
                db,
                name.as_ptr(),
                n_arg,
                flags,
                ptr::null_mut(),
                Some(callback),
                None,
                None,
            )
        };
        if rc == SQLITE_OK {
            Ok(())
        } else {
            Err(format!(
                "sqlite3_create_function({}) failed with code {rc}",
                name.to_string_lossy()
            ))
        }
    }

    pub(crate) unsafe fn create_module(
        &self,
        db: *mut Sqlite3,
        name: &CStr,
        module: &'static Sqlite3Module,
    ) -> Result<(), String> {
        // SAFETY: `db` is valid, `name` is NUL-terminated, and `module` has `'static` lifetime.
        let rc = unsafe {
            (self.create_module)(db, name.as_ptr(), ptr::from_ref(module), ptr::null_mut())
        };
        if rc == SQLITE_OK {
            Ok(())
        } else {
            Err(format!(
                "sqlite3_create_module({}) failed with code {rc}",
                name.to_string_lossy()
            ))
        }
    }

    pub(crate) unsafe fn declare_vtab(
        &self,
        db: *mut Sqlite3,
        schema: &CStr,
    ) -> Result<(), String> {
        // SAFETY: `db` is a valid SQLite connection in `xConnect` and `schema` is NUL-terminated.
        let rc = unsafe { (self.declare_vtab)(db, schema.as_ptr()) };
        if rc == SQLITE_OK {
            Ok(())
        } else {
            Err(format!("sqlite3_declare_vtab failed with code {rc}"))
        }
    }

    pub(crate) unsafe fn mark_vtab_innocuous(&self, db: *mut Sqlite3) {
        if self.version >= SQLITE_VERSION_VTAB_INNOCUOUS
            && let Some(vtab_config) = self.vtab_config
        {
            // SAFETY: Runtime SQLite >= 3.31.0 supports `SQLITE_VTAB_INNOCUOUS` with 0 variadic args.
            let _ = unsafe { vtab_config(db, SQLITE_VTAB_INNOCUOUS) };
        }
    }

    /// Allocates a NUL-terminated copy of `msg` with `sqlite3_malloc` for SQLite error pointers.
    pub(crate) unsafe fn alloc_sqlite_cstring(&self, msg: &str) -> *mut c_char {
        let bytes = msg.as_bytes();
        let alloc_len = bytes.len().saturating_add(1);
        let Ok(n) = c_int::try_from(alloc_len) else {
            return ptr::null_mut();
        };
        // SAFETY: `sqlite3_malloc` returns null or a writable buffer of at least `n` bytes.
        let buf = unsafe { (self.malloc)(n) };
        if buf.is_null() {
            return ptr::null_mut();
        }
        let dst = buf.cast::<u8>();
        // SAFETY: `dst` has `bytes.len() + 1` writable bytes and does not overlap `bytes`.
        unsafe {
            ptr::copy_nonoverlapping(bytes.as_ptr(), dst, bytes.len());
            *dst.add(bytes.len()) = 0;
        }
        buf.cast::<c_char>()
    }

    pub(crate) unsafe fn free_ptr(&self, ptr: *mut c_void) {
        if !ptr.is_null() {
            // SAFETY: `ptr` was allocated by `sqlite3_malloc`.
            unsafe { (self.free)(ptr) };
        }
    }

    /// Extracts a non-null UTF-8 string argument from a SQLite value.
    pub(crate) unsafe fn arg_string(
        &self,
        args: *mut *mut Sqlite3Value,
        arg_count: c_int,
        index: usize,
        label: &str,
    ) -> Result<String, String> {
        let Ok(count_usize) = usize::try_from(arg_count) else {
            return Err(format!("{label}: negative argument count"));
        };
        if args.is_null() || index >= count_usize {
            return Err(format!("{label}: missing argument at index {index}"));
        }
        // SAFETY: `index < count_usize` and SQLite passes an `arg_count`-element `args` array.
        let val = unsafe { *args.add(index) };
        if val.is_null() {
            return Err(format!("{label}: null argument pointer"));
        }
        // SAFETY: `val` is a valid SQLite value handle.
        let val_type = unsafe { (self.value_type)(val) };
        if val_type == SQLITE_NULL {
            return Err(format!("{label}: argument must not be NULL"));
        }
        // SAFETY: SQLite guarantees `value_text` followed by `value_bytes` returns a valid byte slice.
        let (ptr, len) = unsafe { ((self.value_text)(val), (self.value_bytes)(val)) };
        let Ok(len_usize) = usize::try_from(len) else {
            return Err(format!("{label}: negative UTF-8 byte length"));
        };
        if len_usize == 0 {
            return Ok(String::new());
        }
        if ptr.is_null() {
            return Err(format!("{label}: failed to decode text argument"));
        }
        // SAFETY: `ptr` points to `len_usize` valid bytes owned by SQLite for the callback duration.
        let bytes = unsafe { std::slice::from_raw_parts(ptr, len_usize) };
        std::str::from_utf8(bytes)
            .map(str::to_owned)
            .map_err(|err| format!("{label}: invalid UTF-8: {err}"))
    }

    pub(crate) unsafe fn result_text(&self, ctx: *mut Sqlite3Context, text: &str) {
        let bytes = text.as_bytes();
        if bytes.is_empty() {
            // SAFETY: Empty static C string with `None` (`SQLITE_STATIC`) destructor.
            unsafe { (self.result_text)(ctx, c"".as_ptr(), 0, None) };
            return;
        }
        let Ok(n) = c_int::try_from(bytes.len()) else {
            // SAFETY: Short static error string.
            unsafe { self.result_error(ctx, "silt result string exceeds c_int::MAX") };
            return;
        };
        // SAFETY: Allocate buffer via `sqlite3_malloc` and hand ownership to SQLite with `sqlite3_free`.
        let buf = unsafe { (self.malloc)(n) };
        if buf.is_null() {
            // SAFETY: `ctx` is valid for reporting an error message.
            unsafe { self.result_error(ctx, "sqlite3_malloc failed for text result") };
            return;
        }
        // SAFETY: `buf` has `bytes.len()` writable bytes and does not overlap `bytes`.
        unsafe {
            ptr::copy_nonoverlapping(bytes.as_ptr(), buf.cast::<u8>(), bytes.len());
            (self.result_text)(ctx, buf.cast::<c_char>(), n, Some(self.free));
        }
    }

    pub(crate) unsafe fn result_int64(&self, ctx: *mut Sqlite3Context, value: i64) {
        // SAFETY: `ctx` is a valid SQLite function context.
        unsafe { (self.result_int64)(ctx, value) };
    }

    pub(crate) unsafe fn result_double(&self, ctx: *mut Sqlite3Context, value: f64) {
        // SAFETY: `ctx` is a valid SQLite function context.
        unsafe { (self.result_double)(ctx, value) };
    }

    pub(crate) unsafe fn result_null(&self, ctx: *mut Sqlite3Context) {
        // SAFETY: `ctx` is a valid SQLite function context.
        unsafe { (self.result_null)(ctx) };
    }

    pub(crate) unsafe fn result_error(&self, ctx: *mut Sqlite3Context, msg: &str) {
        let bytes = msg.as_bytes();
        let n = c_int::try_from(bytes.len()).unwrap_or(c_int::MAX);
        // SAFETY: SQLite copies `n` bytes from `bytes.as_ptr()` before `result_error` returns.
        unsafe { (self.result_error)(ctx, bytes.as_ptr().cast::<c_char>(), n) };
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::mem::{offset_of, size_of};

    #[test]
    fn sqlite3_api_routines_slot_offsets_match_sqlite3ext_h() {
        let slot_offset = |slot: usize| slot.saturating_mul(size_of::<*const ()>());
        assert_eq!(
            offset_of!(Sqlite3ApiRoutines, create_function),
            slot_offset(45)
        );
        assert_eq!(
            offset_of!(Sqlite3ApiRoutines, create_module),
            slot_offset(47)
        );
        assert_eq!(
            offset_of!(Sqlite3ApiRoutines, declare_vtab),
            slot_offset(50)
        );
        assert_eq!(offset_of!(Sqlite3ApiRoutines, free), slot_offset(58));
        assert_eq!(
            offset_of!(Sqlite3ApiRoutines, libversion_number),
            slot_offset(67)
        );
        assert_eq!(offset_of!(Sqlite3ApiRoutines, malloc), slot_offset(68));
        assert_eq!(
            offset_of!(Sqlite3ApiRoutines, result_double),
            slot_offset(79)
        );
        assert_eq!(
            offset_of!(Sqlite3ApiRoutines, result_error),
            slot_offset(80)
        );
        assert_eq!(
            offset_of!(Sqlite3ApiRoutines, result_int64),
            slot_offset(83)
        );
        assert_eq!(offset_of!(Sqlite3ApiRoutines, result_null), slot_offset(84));
        assert_eq!(offset_of!(Sqlite3ApiRoutines, result_text), slot_offset(85));
        assert_eq!(
            offset_of!(Sqlite3ApiRoutines, value_bytes),
            slot_offset(103)
        );
        assert_eq!(offset_of!(Sqlite3ApiRoutines, value_text), slot_offset(109));
        assert_eq!(offset_of!(Sqlite3ApiRoutines, value_type), slot_offset(113));
        assert_eq!(
            offset_of!(Sqlite3ApiRoutines30707, vtab_config),
            slot_offset(177)
        );
    }
}
