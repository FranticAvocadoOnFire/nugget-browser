//! Synchronous-looking wrapper over WebKitGTK's async
//! `WebKitUserContentFilterStore` (the high-level `webkit2gtk` crate does
//! not bind `UserContentFilter`/`…FilterStore`, so we call the sys FFI
//! directly and pump the GLib main context until done).
//!
//! Important GLib detail (verified by a minimal C reproduction): the
//! `*_finish` function must be called *inside* the async callback —
//! deferring it until after the callback returns crashes in
//! `g_task_propagate_pointer` because WebKit's task is tied to the
//! callback's source lifetime. The callback therefore runs `finish`,
//! publishes the resulting filter through atomics, and marks completion.
//! Loading/compiling happens at startup and on filter updates, before
//! navigating, so pumping a nested loop here never races a page load.

use std::ffi::CString;
use std::path::Path;
use std::ptr;
use std::sync::atomic::{AtomicBool, AtomicPtr, Ordering};
use std::sync::Mutex;
use std::time::{Duration, Instant};

use glib::translate::{FromGlibPtrFull, ToGlibPtr};
use webkit2gtk::ffi;

type FinishFn = unsafe extern "C" fn(
    *mut ffi::WebKitUserContentFilterStore,
    *mut gio_sys::GAsyncResult,
    *mut *mut glib_sys::GError,
) -> *mut ffi::WebKitUserContentFilter;

struct AsyncState {
    done: AtomicBool,
    filter: AtomicPtr<ffi::WebKitUserContentFilter>,
    error: Mutex<Option<String>>,
    store: *mut ffi::WebKitUserContentFilterStore,
    finish: FinishFn,
}

// The callback may run on a WebKit worker thread while the main thread
// pumps the main context, hence the atomics (Release store of `done`
// after publishing `filter`).
unsafe extern "C" fn on_ready(
    _source: *mut gobject_sys::GObject,
    result: *mut gio_sys::GAsyncResult,
    user_data: *mut std::ffi::c_void,
) {
    let state = &*(user_data as *const AsyncState);
    let mut err: *mut glib_sys::GError = ptr::null_mut();
    let filter = (state.finish)(state.store, result, &mut err);
    if !err.is_null() {
        let e = glib::Error::from_glib_full(err);
        if let Ok(mut slot) = state.error.lock() {
            *slot = Some(e.to_string());
        }
    }
    state.filter.store(filter, Ordering::Release);
    state.done.store(true, Ordering::Release);
}

fn pump_until_done(state: &AsyncState, timeout: Duration) -> bool {
    let ctx = glib::MainContext::default();
    let start = Instant::now();
    while !state.done.load(Ordering::Acquire) {
        let dispatched = ctx.iteration(false);
        if start.elapsed() > timeout {
            return false;
        }
        if !dispatched {
            std::thread::sleep(Duration::from_millis(2));
        }
    }
    true
}

fn fnv1a(bytes: &[u8]) -> u64 {
    let mut hash: u64 = 0xcbf2_9ce4_8422_2325;
    for b in bytes {
        hash ^= *b as u64;
        hash = hash.wrapping_mul(0x0000_0100_0000_01b3);
    }
    hash
}

/// Compile `json_path` (a WebKit content-blocker JSON file) into a filter
/// under `store_dir`, or load the previously compiled filter with the
/// same content hash. Returns a raw `WebKitUserContentFilter*` that the
/// caller keeps alive for the process lifetime (one leaked GObject ref is
/// intentional — every tab manager borrows it).
pub fn load_or_compile(
    json_path: &Path,
    store_dir: &Path,
) -> Result<*mut ffi::WebKitUserContentFilter, String> {
    let json = std::fs::read(json_path).map_err(|e| format!("read {}: {e}", json_path.display()))?;
    load_or_compile_bytes(&json, json_path, store_dir)
}

pub fn load_or_compile_bytes(
    json_bytes: &[u8],
    json_path: &Path,
    store_dir: &Path,
) -> Result<*mut ffi::WebKitUserContentFilter, String> {
    std::fs::create_dir_all(store_dir).map_err(|e| format!("mkdir filter store: {e}"))?;
    let identifier = format!("nugget-{:016x}", fnv1a(json_bytes));
    let id_c = CString::new(identifier.clone()).unwrap();
    let store_path_c = CString::new(store_dir.to_string_lossy().as_ref()).unwrap();

    unsafe {
        let store = ffi::webkit_user_content_filter_store_new(store_path_c.as_ptr());
        if store.is_null() {
            return Err("WebKitUserContentFilterStore::new returned null".into());
        }

        // 1) Try loading the already-compiled filter for this identifier.
        let mut state = AsyncState {
            done: AtomicBool::new(false),
            filter: AtomicPtr::new(ptr::null_mut()),
            error: Mutex::new(None),
            store,
            finish: ffi::webkit_user_content_filter_store_load_finish,
        };
        ffi::webkit_user_content_filter_store_load(
            store,
            id_c.as_ptr(),
            ptr::null_mut(),
            Some(on_ready),
            &mut state as *mut AsyncState as *mut std::ffi::c_void,
        );
        if pump_until_done(&state, Duration::from_secs(20)) {
            let filter = state.filter.load(Ordering::Acquire);
            if !filter.is_null() {
                gobject_sys::g_object_unref(store as *mut gobject_sys::GObject);
                return Ok(filter);
            }
            // Missing/expired compiled filter: fall through to compile.
        }

        // 2) Compile from the JSON file on disk.
        let file = gio::File::for_path(json_path);
        let mut state2 = AsyncState {
            done: AtomicBool::new(false),
            filter: AtomicPtr::new(ptr::null_mut()),
            error: Mutex::new(None),
            store,
            finish: ffi::webkit_user_content_filter_store_save_from_file_finish,
        };
        ffi::webkit_user_content_filter_store_save_from_file(
            store,
            id_c.as_ptr(),
            file.to_glib_none().0,
            ptr::null_mut(),
            Some(on_ready),
            &mut state2 as *mut AsyncState as *mut std::ffi::c_void,
        );
        if !pump_until_done(&state2, Duration::from_secs(60)) {
            gobject_sys::g_object_unref(store as *mut gobject_sys::GObject);
            return Err("content-blocker compile timed out".into());
        }
        let filter = state2.filter.load(Ordering::Acquire);
        let err_msg = state2.error.lock().ok().and_then(|g| g.clone());
        gobject_sys::g_object_unref(store as *mut gobject_sys::GObject);
        if let Some(msg) = err_msg {
            return Err(format!("WebKit rejected filter list: {msg}"));
        }
        if filter.is_null() {
            return Err("WebKit content-blocker compile returned null filter".into());
        }
        Ok(filter)
    }
}

/// Add a compiled filter to a user-content manager (raw FFI; the safe
/// binding for `add_filter` is missing upstream).
pub fn add_filter_to_manager(
    manager: &webkit2gtk::UserContentManager,
    filter: *mut ffi::WebKitUserContentFilter,
) {
    if filter.is_null() {
        return;
    }
    unsafe {
        ffi::webkit_user_content_manager_add_filter(manager.to_glib_none().0, filter);
    }
}
