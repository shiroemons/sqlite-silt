//! Eponymous SQLite table-valued function `silt_hits(alias, query_json[, policy_json])`.
//!
//! Yields rows `(rank INTEGER, doc_id INTEGER, score REAL, pinned INTEGER)` where `rank` is
//! 1-based and `doc_id` is the source catalog's `external_id` for direct SQLite `JOIN`s.

#![expect(
    unsafe_code,
    reason = "SQLite virtual table callbacks require C-ABI extern \"C\" functions and #[repr(C)] structs"
)]
#![expect(
    clippy::redundant_pub_crate,
    reason = "pub(crate) satisfies rustc unreachable_pub inside private module vtab"
)]

use std::ffi::{CStr, c_char, c_int, c_void};

use silt_engine::SearchHit;

use crate::ffi::{
    SQLITE_CONSTRAINT, SQLITE_ERROR, SQLITE_INDEX_CONSTRAINT_EQ, SQLITE_OK, Sqlite3,
    Sqlite3Context, Sqlite3IndexInfo, Sqlite3Module, Sqlite3Value, Sqlite3Vtab, Sqlite3VtabCursor,
    SqliteApi, api,
};
use crate::ffi_panic_boundary;
use crate::registry::global_registry;

const MODULE_NAME: &CStr = c"silt_hits";
const VTAB_SCHEMA: &CStr = c"CREATE TABLE x(rank INTEGER, doc_id INTEGER, score REAL, pinned INTEGER, alias HIDDEN, query_json HIDDEN, policy_json HIDDEN)";

const COL_RANK: c_int = 0;
const COL_DOC_ID: c_int = 1;
const COL_SCORE: c_int = 2;
const COL_PINNED: c_int = 3;
const COL_ALIAS: c_int = 4;
const COL_QUERY_JSON: c_int = 5;
const COL_POLICY_JSON: c_int = 6;

const IDX_BOTH_ARGS: c_int = 1;
const IDX_WITH_POLICY: c_int = 2;

static SILT_HITS_MODULE: Sqlite3Module = Sqlite3Module {
    i_version: 1,
    // `x_create = None` + `x_connect = Some(...)` defines an eponymous-only table-valued function.
    x_create: None,
    x_connect: Some(x_connect),
    x_best_index: Some(x_best_index),
    x_disconnect: Some(x_disconnect),
    x_destroy: None,
    x_open: Some(x_open),
    x_close: Some(x_close),
    x_filter: Some(x_filter),
    x_next: Some(x_next),
    x_eof: Some(x_eof),
    x_column: Some(x_column),
    x_rowid: Some(x_rowid),
    x_update: None,
    x_begin: None,
    x_sync: None,
    x_commit: None,
    x_rollback: None,
    x_find_function: None,
    x_rename: None,
};

/// Registers the `silt_hits` eponymous table-valued function on `db`.
///
/// # Safety
/// `db` must be a valid SQLite database handle during extension initialization.
pub(crate) unsafe fn register_silt_hits(
    db: *mut Sqlite3,
    sqlite: &SqliteApi,
) -> Result<(), String> {
    // SAFETY: `db` is valid and `SILT_HITS_MODULE` is `'static`.
    unsafe { sqlite.create_module(db, MODULE_NAME, &SILT_HITS_MODULE) }
}

/// Virtual table instance for `silt_hits`.
#[repr(C)]
struct SiltHitsTab {
    /// SQLite C base struct (MUST be first field per SQLite `VTab` ABI).
    base: Sqlite3Vtab,
}

/// Cursor streaming ranked hits returned by [`SiltHitsTab`].
#[derive(Default)]
#[repr(C)]
struct SiltHitsCursor {
    /// SQLite C cursor base struct (MUST be first field per SQLite `VTab` ABI).
    base: Sqlite3VtabCursor,
    hits: Vec<SearchHit>,
    pos: usize,
    alias: String,
    query_json: String,
    policy_json: Option<String>,
}

unsafe fn set_vtab_error(vtab: *mut Sqlite3Vtab, sqlite: &SqliteApi, msg: &str) {
    if vtab.is_null() {
        return;
    }
    // SAFETY: `vtab` is a live `Sqlite3Vtab` managed by SQLite; replace any previous `z_err_msg`.
    unsafe {
        if !(*vtab).z_err_msg.is_null() {
            sqlite.free_ptr((*vtab).z_err_msg.cast::<c_void>());
        }
        (*vtab).z_err_msg = sqlite.alloc_sqlite_cstring(msg);
    }
}

unsafe extern "C" fn x_connect(
    db: *mut Sqlite3,
    _p_aux: *mut c_void,
    _argc: c_int,
    _argv: *const *const c_char,
    pp_vtab: *mut *mut Sqlite3Vtab,
    pz_err: *mut *mut c_char,
) -> c_int {
    let outcome = ffi_panic_boundary(|| {
        if db.is_null() || pp_vtab.is_null() {
            return Err("silt_hits xConnect received null pointer".to_owned());
        }
        let sqlite = api()?;
        // SAFETY: `db` is a valid SQLite handle in `xConnect`.
        unsafe {
            sqlite.declare_vtab(db, VTAB_SCHEMA)?;
            sqlite.mark_vtab_innocuous(db);
        }
        let tab = Box::new(SiltHitsTab {
            base: Sqlite3Vtab::default(),
        });
        // SAFETY: `pp_vtab` is non-null and SQLite owns the returned pointer until `xDisconnect`.
        unsafe {
            *pp_vtab = Box::into_raw(tab).cast::<Sqlite3Vtab>();
        }
        Ok(())
    });

    match outcome {
        Ok(()) => SQLITE_OK,
        Err(msg) => {
            if !pz_err.is_null()
                && let Ok(sqlite) = api()
            {
                // SAFETY: `pz_err` is writable and SQLite frees `*pz_err` via `sqlite3_free`.
                unsafe {
                    *pz_err = sqlite.alloc_sqlite_cstring(&msg);
                }
            }
            SQLITE_ERROR
        }
    }
}

unsafe extern "C" fn x_disconnect(p_vtab: *mut Sqlite3Vtab) -> c_int {
    let outcome = ffi_panic_boundary(|| {
        if !p_vtab.is_null() {
            // SAFETY: `p_vtab` was allocated via `Box::into_raw(Box<SiltHitsTab>)` in `x_connect`.
            drop(unsafe { Box::from_raw(p_vtab.cast::<SiltHitsTab>()) });
        }
        Ok(())
    });
    if outcome.is_ok() {
        SQLITE_OK
    } else {
        SQLITE_ERROR
    }
}

unsafe extern "C" fn x_best_index(
    p_vtab: *mut Sqlite3Vtab,
    p_info: *mut Sqlite3IndexInfo,
) -> c_int {
    let outcome = ffi_panic_boundary(|| {
        if p_info.is_null() {
            return Err("silt_hits xBestIndex received null index_info".to_owned());
        }
        let sqlite = api()?;
        // SAFETY: `p_info` is a valid `Sqlite3IndexInfo` provided by SQLite's query planner.
        let info = unsafe { &mut *p_info };
        let n_constraint = usize::try_from(info.n_constraint).unwrap_or(0);
        let constraints = if n_constraint > 0 && !info.a_constraint.is_null() {
            // SAFETY: SQLite guarantees `a_constraint` holds `n_constraint` valid entries.
            unsafe { std::slice::from_raw_parts(info.a_constraint, n_constraint) }
        } else {
            &[]
        };

        let mut alias_idx: Option<usize> = None;
        let mut query_idx: Option<usize> = None;
        let mut policy_idx: Option<usize> = None;
        let mut has_policy = false;

        for (idx, c) in constraints.iter().enumerate() {
            if c.op != SQLITE_INDEX_CONSTRAINT_EQ {
                continue;
            }
            has_policy |= c.i_column == COL_POLICY_JSON;
            if c.usable == 0 {
                continue;
            }
            match c.i_column {
                COL_ALIAS => alias_idx = Some(idx),
                COL_QUERY_JSON => query_idx = Some(idx),
                COL_POLICY_JSON => policy_idx = Some(idx),
                _ => {}
            }
        }

        let (Some(a_idx), Some(q_idx)) = (alias_idx, query_idx) else {
            return Ok(SQLITE_CONSTRAINT);
        };
        if has_policy && policy_idx.is_none() {
            // The policy comes from a table that this plan reads later, so the search would run
            // without it. SQLite has to try another order.
            return Ok(SQLITE_CONSTRAINT);
        }

        if info.a_constraint_usage.is_null() {
            return Err("silt_hits xBestIndex received null aConstraintUsage".to_owned());
        }
        // SAFETY: SQLite guarantees `a_constraint_usage` holds `n_constraint` writable entries.
        let usage =
            unsafe { std::slice::from_raw_parts_mut(info.a_constraint_usage, n_constraint) };
        let arguments = [Some(a_idx), Some(q_idx), policy_idx];
        for (argv_index, idx) in (1..).zip(arguments.into_iter().flatten()) {
            if let Some(u) = usage.get_mut(idx) {
                u.argv_index = argv_index;
                u.omit = 1;
            }
        }

        let n_order_by = usize::try_from(info.n_order_by).unwrap_or(0);
        if n_order_by > 0 && !info.a_order_by.is_null() {
            // SAFETY: SQLite guarantees `a_order_by` holds `n_order_by` valid entries.
            let order_bys = unsafe { std::slice::from_raw_parts(info.a_order_by, n_order_by) };
            if order_bys
                .first()
                .is_some_and(|ob| ob.i_column == COL_RANK && ob.desc == 0)
            {
                info.order_by_consumed = 1;
            }
        }

        info.idx_num = match policy_idx {
            Some(_) => IDX_WITH_POLICY,
            None => IDX_BOTH_ARGS,
        };
        info.estimated_cost = 10.0;
        if sqlite.supports_estimated_rows() {
            info.estimated_rows = 200;
        }
        Ok(SQLITE_OK)
    });

    match outcome {
        Ok(code) => code,
        Err(msg) => {
            if let Ok(sqlite) = api() {
                // SAFETY: `p_vtab` is valid for the `xBestIndex` call.
                unsafe { set_vtab_error(p_vtab, &sqlite, &msg) };
            }
            SQLITE_ERROR
        }
    }
}

unsafe extern "C" fn x_open(
    _p_vtab: *mut Sqlite3Vtab,
    pp_cursor: *mut *mut Sqlite3VtabCursor,
) -> c_int {
    let outcome = ffi_panic_boundary(|| {
        if pp_cursor.is_null() {
            return Err("silt_hits xOpen received null ppCursor".to_owned());
        }
        let cursor = Box::new(SiltHitsCursor::default());
        // SAFETY: `pp_cursor` is non-null and SQLite owns the returned cursor until `xClose`.
        unsafe {
            *pp_cursor = Box::into_raw(cursor).cast::<Sqlite3VtabCursor>();
        }
        Ok(())
    });
    if outcome.is_ok() {
        SQLITE_OK
    } else {
        SQLITE_ERROR
    }
}

unsafe extern "C" fn x_close(p_cursor: *mut Sqlite3VtabCursor) -> c_int {
    let outcome = ffi_panic_boundary(|| {
        if !p_cursor.is_null() {
            // SAFETY: `p_cursor` was allocated via `Box::into_raw(Box<SiltHitsCursor>)` in `x_open`.
            drop(unsafe { Box::from_raw(p_cursor.cast::<SiltHitsCursor>()) });
        }
        Ok(())
    });
    if outcome.is_ok() {
        SQLITE_OK
    } else {
        SQLITE_ERROR
    }
}

unsafe extern "C" fn x_filter(
    p_cursor: *mut Sqlite3VtabCursor,
    idx_num: c_int,
    _idx_str: *const c_char,
    arg_count: c_int,
    args: *mut *mut Sqlite3Value,
) -> c_int {
    let outcome = ffi_panic_boundary(|| {
        if p_cursor.is_null() {
            return Err("silt_hits xFilter received null cursor".to_owned());
        }
        let sqlite = api()?;
        // SAFETY: `p_cursor` points to a live `SiltHitsCursor` created by `x_open`.
        let cursor = unsafe { &mut *p_cursor.cast::<SiltHitsCursor>() };
        cursor.hits.clear();
        cursor.pos = 0;
        cursor.alias.clear();
        cursor.query_json.clear();
        cursor.policy_json = None;

        let has_policy = match idx_num {
            IDX_BOTH_ARGS => false,
            IDX_WITH_POLICY => true,
            _ => return Err("silt_hits requires both (alias, query_json) arguments".to_owned()),
        };

        // SAFETY: SQLite guarantees `args` has `arg_count` valid value pointers.
        let alias = unsafe { sqlite.arg_string(args, arg_count, 0, "silt_hits alias")? };
        // SAFETY: SQLite guarantees `args` has `arg_count` valid value pointers.
        let query_json = unsafe { sqlite.arg_string(args, arg_count, 1, "silt_hits query_json")? };

        let resp = if has_policy {
            // SAFETY: SQLite guarantees `args` has `arg_count` valid value pointers.
            let policy_json =
                unsafe { sqlite.arg_string(args, arg_count, 2, "silt_hits policy_json")? };
            let resp =
                global_registry().search_response_with_policy(&alias, &query_json, &policy_json)?;
            cursor.policy_json = Some(policy_json);
            resp
        } else {
            global_registry().search_response(&alias, &query_json)?
        };
        cursor.hits = resp.hits;
        cursor.alias = alias;
        cursor.query_json = query_json;
        Ok(())
    });

    match outcome {
        Ok(()) => SQLITE_OK,
        Err(msg) => {
            if !p_cursor.is_null()
                && let Ok(sqlite) = api()
            {
                // SAFETY: `p_cursor` is valid and `p_vtab` is initialized by SQLite after `xOpen`.
                unsafe {
                    let vtab = (*p_cursor).p_vtab;
                    set_vtab_error(vtab, &sqlite, &msg);
                }
            }
            SQLITE_ERROR
        }
    }
}

unsafe extern "C" fn x_next(p_cursor: *mut Sqlite3VtabCursor) -> c_int {
    let outcome = ffi_panic_boundary(|| {
        if p_cursor.is_null() {
            return Err("silt_hits xNext received null cursor".to_owned());
        }
        // SAFETY: `p_cursor` points to a live `SiltHitsCursor`.
        let cursor = unsafe { &mut *p_cursor.cast::<SiltHitsCursor>() };
        cursor.pos = cursor.pos.saturating_add(1);
        Ok(())
    });
    if outcome.is_ok() {
        SQLITE_OK
    } else {
        SQLITE_ERROR
    }
}

unsafe extern "C" fn x_eof(p_cursor: *mut Sqlite3VtabCursor) -> c_int {
    let outcome = ffi_panic_boundary(|| {
        if p_cursor.is_null() {
            return Ok(1);
        }
        // SAFETY: `p_cursor` points to a live `SiltHitsCursor`.
        let cursor = unsafe { &*p_cursor.cast::<SiltHitsCursor>() };
        Ok(c_int::from(cursor.pos >= cursor.hits.len()))
    });
    outcome.unwrap_or(1)
}

unsafe extern "C" fn x_column(
    p_cursor: *mut Sqlite3VtabCursor,
    ctx: *mut Sqlite3Context,
    col: c_int,
) -> c_int {
    let outcome = ffi_panic_boundary(|| {
        if p_cursor.is_null() || ctx.is_null() {
            return Err("silt_hits xColumn received null pointer".to_owned());
        }
        let sqlite = api()?;
        // SAFETY: `p_cursor` points to a live `SiltHitsCursor`.
        let cursor = unsafe { &*p_cursor.cast::<SiltHitsCursor>() };
        let Some(hit) = cursor.hits.get(cursor.pos) else {
            return Err("silt_hits cursor positioned past EOF".to_owned());
        };
        // SAFETY: `ctx` is a valid SQLite result context for the duration of `xColumn`.
        unsafe {
            match col {
                COL_RANK => {
                    let rank = i64::try_from(cursor.pos.saturating_add(1)).unwrap_or(i64::MAX);
                    sqlite.result_int64(ctx, rank);
                }
                COL_DOC_ID => sqlite.result_int64(ctx, hit.external_id),
                COL_SCORE => sqlite.result_double(ctx, hit.score),
                COL_PINNED => sqlite.result_int64(ctx, i64::from(hit.pinned)),
                COL_ALIAS => sqlite.result_text(ctx, &cursor.alias),
                COL_QUERY_JSON => sqlite.result_text(ctx, &cursor.query_json),
                COL_POLICY_JSON => match &cursor.policy_json {
                    Some(policy_json) => sqlite.result_text(ctx, policy_json),
                    None => sqlite.result_null(ctx),
                },
                _ => sqlite.result_null(ctx),
            }
        }
        Ok(())
    });

    match outcome {
        Ok(()) => SQLITE_OK,
        Err(msg) => {
            if !ctx.is_null()
                && let Ok(sqlite) = api()
            {
                // SAFETY: `ctx` is valid for reporting an error message.
                unsafe { sqlite.result_error(ctx, &msg) };
            }
            SQLITE_ERROR
        }
    }
}

unsafe extern "C" fn x_rowid(p_cursor: *mut Sqlite3VtabCursor, p_rowid: *mut i64) -> c_int {
    let outcome = ffi_panic_boundary(|| {
        if p_cursor.is_null() || p_rowid.is_null() {
            return Err("silt_hits xRowid received null pointer".to_owned());
        }
        // SAFETY: `p_cursor` points to a live `SiltHitsCursor`.
        let cursor = unsafe { &*p_cursor.cast::<SiltHitsCursor>() };
        let rowid = i64::try_from(cursor.pos.saturating_add(1)).unwrap_or(i64::MAX);
        // SAFETY: `p_rowid` is a non-null output pointer provided by SQLite.
        unsafe {
            *p_rowid = rowid;
        }
        Ok(())
    });
    if outcome.is_ok() {
        SQLITE_OK
    } else {
        SQLITE_ERROR
    }
}
