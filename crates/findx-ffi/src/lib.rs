//! C ABI over findx-core search (AGENTS.md section 4).
//!
//! Conventions:
//! - Every `extern "C"` fn returns a `c_int` status (0 = OK) and runs its body
//!   inside `catch_unwind`, so no panic ever unwinds across the FFI boundary.
//! - On failure, a UTF-8 message is stored per thread and read with `findx_last_error`.
//! - Strings handed out are owned by the caller and must be released with
//!   `findx_free_string`. Result sets are released with `findx_free_search_results`.

use findx_core::db_repository::resolve_full_paths_batch;
use findx_core::fuzzy::FuzzyIndex;
use findx_core::search::{parse_query, LexicalIndex};
use rusqlite::{Connection, OpenFlags};
use std::cell::RefCell;
use std::collections::HashSet;
use std::ffi::{c_char, c_int, CStr, CString};
use std::panic::{catch_unwind, AssertUnwindSafe};
use std::path::Path;
use std::ptr::{null, null_mut};
use std::sync::atomic::{AtomicIsize, Ordering};

pub const FINDX_OK: c_int = 0;
pub const FINDX_ERR_NULL: c_int = 1;
pub const FINDX_ERR_UTF8: c_int = 2;
pub const FINDX_ERR_OPEN: c_int = 3;
pub const FINDX_ERR_SEARCH: c_int = 4;
pub const FINDX_ERR_RANGE: c_int = 5;
pub const FINDX_ERR_PANIC: c_int = 6;

#[cfg(test)]
const SCHEMA_SQL: &str = concat!(
        include_str!("../../../migrations/0001_init.sql"),
        "\n",
        include_str!("../../../migrations/0003_outbox_coalesce.sql")
    );

/// Live FFI allocations (handles, result sets, strings). Must return to zero.
static LIVE: AtomicIsize = AtomicIsize::new(0);

thread_local! {
    static LAST_ERROR: RefCell<Option<CString>> = const { RefCell::new(None) };
}

pub struct FindXHandle {
    conn: Connection,
    lexical: LexicalIndex,
    fuzzy: FuzzyIndex,
}

pub struct FindXResults {
    items: Vec<Hit>,
}

struct Hit {
    path: String,
    is_content: bool,
}

type FfiResult<T> = Result<T, (c_int, String)>;

fn err<T>(code: c_int, msg: impl Into<String>) -> FfiResult<T> {
    Err((code, msg.into()))
}

fn set_error(code: c_int, msg: impl Into<String>) -> c_int {
    let msg = msg.into().replace('\0', "?");
    LAST_ERROR.with(|e| *e.borrow_mut() = CString::new(msg).ok());
    code
}

fn guard(f: impl FnOnce() -> c_int) -> c_int {
    match catch_unwind(AssertUnwindSafe(f)) {
        Ok(status) => status,
        Err(_) => set_error(FINDX_ERR_PANIC, "internal panic in findx-ffi"),
    }
}

fn track<T>(value: T) -> *mut T {
    LIVE.fetch_add(1, Ordering::SeqCst);
    Box::into_raw(Box::new(value))
}

fn untrack() {
    LIVE.fetch_sub(1, Ordering::SeqCst);
}

/// # Safety
/// `p` must be null or a valid NUL-terminated string.
unsafe fn read_str<'a>(p: *const c_char, what: &str) -> FfiResult<&'a str> {
    if p.is_null() {
        return err(FINDX_ERR_NULL, format!("{what} is null"));
    }
    CStr::from_ptr(p)
        .to_str()
        .or_else(|_| err(FINDX_ERR_UTF8, format!("{what} is not valid UTF-8")))
}

#[cfg(test)]
fn live_allocations() -> isize {
    LIVE.load(Ordering::SeqCst)
}

/// Opens the read-only SQLite index at `db_path`; the Tantivy index is expected
/// in `<db dir>/tantivy` (same layout as the CLI). Writes the handle to `out`.
///
/// # Safety
/// `db_path` must be a valid NUL-terminated UTF-8 string; `out` must be valid for writes.
#[no_mangle]
pub unsafe extern "C" fn findx_open(db_path: *const c_char, out: *mut *mut FindXHandle) -> c_int {
    guard(|| match open_impl(db_path, out) {
        Ok(()) => FINDX_OK,
        Err((code, msg)) => set_error(code, msg),
    })
}

unsafe fn open_impl(db_path: *const c_char, out: *mut *mut FindXHandle) -> FfiResult<()> {
    if out.is_null() {
        return err(FINDX_ERR_NULL, "out is null");
    }
    *out = null_mut();
    let path = Path::new(read_str(db_path, "db_path")?);

    let conn = Connection::open_with_flags(path, OpenFlags::SQLITE_OPEN_READ_ONLY)
        .or_else(|e| err(FINDX_ERR_OPEN, e.to_string()))?;
    conn.pragma_update(None, "busy_timeout", 5000)
        .or_else(|e| err(FINDX_ERR_OPEN, e.to_string()))?;
    conn.pragma_update(None, "query_only", true)
        .or_else(|e| err(FINDX_ERR_OPEN, e.to_string()))?;

    let tantivy_dir = path.parent().unwrap_or(Path::new(".")).join("tantivy");
    if !tantivy_dir.join("meta.json").exists() {
        return err(
            FINDX_ERR_OPEN,
            format!("no lexical index at {}", tantivy_dir.display()),
        );
    }
    let lexical = LexicalIndex::open(&tantivy_dir).or_else(|e| err(FINDX_ERR_OPEN, e))?;
    let fuzzy = FuzzyIndex::hydrate(&conn).or_else(|e| err(FINDX_ERR_OPEN, e))?;

    *out = track(FindXHandle {
        conn,
        lexical,
        fuzzy,
    });
    Ok(())
}

/// Closes a handle returned by `findx_open`.
///
/// # Safety
/// `handle` must come from `findx_open` and must not be used afterwards.
#[no_mangle]
pub unsafe extern "C" fn findx_close(handle: *mut FindXHandle) -> c_int {
    guard(|| {
        if handle.is_null() {
            return set_error(FINDX_ERR_NULL, "handle is null");
        }
        drop(Box::from_raw(handle));
        untrack();
        FINDX_OK
    })
}

/// Runs a hybrid query (lexical + fuzzy, de-duplicated by path) and writes a
/// result set to `out`. Release it with `findx_free_search_results`.
///
/// # Safety
/// `handle` must be a live handle; `query` a valid NUL-terminated UTF-8 string;
/// `out` valid for writes.
#[no_mangle]
pub unsafe extern "C" fn findx_search(
    handle: *const FindXHandle,
    query: *const c_char,
    limit: u32,
    out: *mut *mut FindXResults,
) -> c_int {
    guard(|| match search_impl(handle, query, limit as usize, out) {
        Ok(()) => FINDX_OK,
        Err((code, msg)) => set_error(code, msg),
    })
}

unsafe fn search_impl(
    handle: *const FindXHandle,
    query: *const c_char,
    limit: usize,
    out: *mut *mut FindXResults,
) -> FfiResult<()> {
    if out.is_null() {
        return err(FINDX_ERR_NULL, "out is null");
    }
    *out = null_mut();
    if handle.is_null() {
        return err(FINDX_ERR_NULL, "handle is null");
    }
    let h = &*handle;
    let parsed = parse_query(read_str(query, "query")?);

    let mut items = Vec::new();
    if limit == 0 {
        *out = track(FindXResults { items });
        return Ok(());
    }

    let lexical = h
        .lexical
        .search_parsed(&parsed, limit)
        .or_else(|e| err(FINDX_ERR_SEARCH, e))?;
    let fuzzy_hits = h.fuzzy.search(&parsed.text, limit * 2);
    let ids: Vec<i64> = fuzzy_hits.iter().map(|hit| hit.entry_id as i64).collect();
    let fuzzy_paths = resolve_full_paths_batch(&h.conn, &ids)
        .or_else(|e| err(FINDX_ERR_SEARCH, e.to_string()))?;

    let mut seen = HashSet::new();
    for hit in lexical {
        if items.len() >= limit {
            break;
        }
        if seen.insert(hit.full_path.clone()) {
            items.push(Hit {
                path: hit.full_path,
                is_content: hit.chunk_id.is_some(),
            });
        }
    }
    for hit in fuzzy_hits {
        if items.len() >= limit {
            break;
        }
        let Some(path) = fuzzy_paths.get(&(hit.entry_id as i64)) else {
            continue;
        };
        if seen.insert(path.clone()) {
            items.push(Hit {
                path: path.clone(),
                is_content: false,
            });
        }
    }

    *out = track(FindXResults { items });
    Ok(())
}

/// Number of hits in a result set.
///
/// # Safety
/// `results` must be live; `out_len` valid for writes.
#[no_mangle]
pub unsafe extern "C" fn findx_results_len(
    results: *const FindXResults,
    out_len: *mut usize,
) -> c_int {
    guard(|| {
        if results.is_null() || out_len.is_null() {
            return set_error(FINDX_ERR_NULL, "results or out_len is null");
        }
        *out_len = (*results).items.len();
        FINDX_OK
    })
}

/// Path of hit `index` as an owned UTF-8 string; free with `findx_free_string`.
///
/// # Safety
/// `results` must be live; `out_path` valid for writes.
#[no_mangle]
pub unsafe extern "C" fn findx_results_get_path(
    results: *const FindXResults,
    index: usize,
    out_path: *mut *mut c_char,
) -> c_int {
    guard(|| {
        if results.is_null() || out_path.is_null() {
            return set_error(FINDX_ERR_NULL, "results or out_path is null");
        }
        *out_path = null_mut();
        let Some(hit) = (&*results).items.get(index) else {
            return set_error(FINDX_ERR_RANGE, format!("index {index} out of range"));
        };
        // Paths come from SQLite/Tantivy text, which cannot contain NUL in practice;
        // a NUL is replaced rather than failing the call.
        let cstr = CString::new(hit.path.replace('\0', "?")).unwrap_or_default();
        LIVE.fetch_add(1, Ordering::SeqCst);
        *out_path = cstr.into_raw();
        FINDX_OK
    })
}

/// Writes 1 if hit `index` is a content (chunk) match, 0 for a name match.
///
/// # Safety
/// `results` must be live; `out_is_content` valid for writes.
#[no_mangle]
pub unsafe extern "C" fn findx_results_get_is_content(
    results: *const FindXResults,
    index: usize,
    out_is_content: *mut u8,
) -> c_int {
    guard(|| {
        if results.is_null() || out_is_content.is_null() {
            return set_error(FINDX_ERR_NULL, "results or out is null");
        }
        let Some(hit) = (&*results).items.get(index) else {
            return set_error(FINDX_ERR_RANGE, format!("index {index} out of range"));
        };
        *out_is_content = hit.is_content as u8;
        FINDX_OK
    })
}

/// Frees a result set. Null is a no-op.
///
/// # Safety
/// `results` must come from `findx_search` and not be used afterwards.
#[no_mangle]
pub unsafe extern "C" fn findx_free_search_results(results: *mut FindXResults) -> c_int {
    guard(|| {
        if !results.is_null() {
            drop(Box::from_raw(results));
            untrack();
        }
        FINDX_OK
    })
}

/// Frees a string returned by this crate. Null is a no-op.
///
/// # Safety
/// `s` must come from `findx_results_get_path` and not be used afterwards.
#[no_mangle]
pub unsafe extern "C" fn findx_free_string(s: *mut c_char) -> c_int {
    guard(|| {
        if !s.is_null() {
            drop(CString::from_raw(s));
            untrack();
        }
        FINDX_OK
    })
}

/// Last error message on the calling thread (NUL-terminated UTF-8), or null.
/// Borrowed: valid until the next failing call on this thread. Do not free.
#[no_mangle]
pub extern "C" fn findx_last_error() -> *const c_char {
    catch_unwind(|| LAST_ERROR.with(|e| e.borrow().as_ref().map_or(null(), |s| s.as_ptr())))
        .unwrap_or(null())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn ten_thousand_search_free_cycles_leak_nothing() {
        let dir = tempfile::tempdir().unwrap();
        let db = dir.path().join("findx.sqlite3");
        Connection::open(&db).unwrap().execute_batch(SCHEMA_SQL).unwrap();
        {
            // Lexical index is written through findx-core; dropped before the FFI opens it.
            let mut lexical = LexicalIndex::open(&dir.path().join("tantivy")).unwrap();
            lexical
                .upsert_entry(
                    42,
                    "architecture.rs",
                    Path::new(r"C:\Projects\architecture.rs"),
                    Some("rs"),
                )
                .unwrap();
        }

        let db_c = CString::new(db.to_str().unwrap()).unwrap();
        let query = CString::new("architecture").unwrap();
        unsafe {
            assert_eq!(live_allocations(), 0);
            let mut h = null_mut();
            assert_eq!(findx_open(db_c.as_ptr(), &mut h), FINDX_OK);

            for _ in 0..10_000 {
                let mut r = null_mut();
                assert_eq!(findx_search(h, query.as_ptr(), 10, &mut r), FINDX_OK);
                let mut n = 0usize;
                assert_eq!(findx_results_len(r, &mut n), FINDX_OK);
                assert_eq!(n, 1);
                let mut p = null_mut();
                assert_eq!(findx_results_get_path(r, 0, &mut p), FINDX_OK);
                assert_eq!(
                    CStr::from_ptr(p).to_str().unwrap(),
                    r"C:\Projects\architecture.rs"
                );
                assert_eq!(findx_free_string(p), FINDX_OK);
                assert_eq!(findx_free_search_results(r), FINDX_OK);
            }

            assert_eq!(findx_close(h), FINDX_OK);
        }
        assert_eq!(live_allocations(), 0);
    }
}
