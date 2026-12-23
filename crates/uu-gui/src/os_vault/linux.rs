//! The desktop Secret Service is used through libsecret's public synchronous
//! ABI. Callers run it off the render thread; there is no plaintext fallback.
use super::{Entry, MAX_PASSWORD};
use anyhow::{ensure, Context, Result};
use libloading::Library;
use std::{
    ffi::{c_char, c_void, CStr, CString},
    ptr,
    sync::{mpsc, OnceLock},
    time::Duration,
};
use zeroize::Zeroizing;

type Object = *mut c_void;
type ErrorOut = *mut Object;
type Unref = unsafe extern "C" fn(Object);
type Search = unsafe extern "C" fn(Object, Object, u32, Object, ErrorOut) -> Object;
const ALL: u32 = 2;
const UNLOCK: u32 = 4;
// An encoded JSON string can contain escaped control characters.
const MAX_ENCODED: usize = MAX_PASSWORD * 6 + 16;

struct Api {
    table_new: unsafe extern "C" fn(
        Option<unsafe extern "C" fn(*const c_void) -> u32>,
        Option<unsafe extern "C" fn(*const c_void, *const c_void) -> i32>,
    ) -> Object,
    hash: unsafe extern "C" fn(*const c_void) -> u32,
    equal: unsafe extern "C" fn(*const c_void, *const c_void) -> i32,
    insert: unsafe extern "C" fn(Object, Object, Object) -> i32,
    table_unref: Unref,
    list_free: unsafe extern "C" fn(Object, Option<Unref>),
    object_unref: Unref,
    error_free: Unref,
    cancel_new: unsafe extern "C" fn() -> Object,
    cancel: Unref,
    search: Search,
    lookup: unsafe extern "C" fn(Object, Object, Object, ErrorOut) -> *mut c_char,
    store: unsafe extern "C" fn(
        Object,
        Object,
        *const c_char,
        *const c_char,
        *const c_char,
        Object,
        ErrorOut,
    ) -> i32,
    clear: unsafe extern "C" fn(Object, Object, Object, ErrorOut) -> i32,
    password_free: unsafe extern "C" fn(*mut c_char),
    // Keep GLib and its registered types loaded for the process lifetime.
    _libraries: [Library; 4],
}
fn api() -> Result<&'static Api> {
    static API: OnceLock<Result<Api, String>> = OnceLock::new();
    API.get_or_init(|| Api::open().map_err(|_| "system Secret Service library unavailable".into()))
        .as_ref()
        .map_err(|error| anyhow::anyhow!("{error}"))
}
impl Api {
    fn open() -> Result<Self> {
        // These are system libraries, not plug-ins or user-supplied helpers.
        unsafe {
            let secret = Library::new("libsecret-1.so.0")?;
            let glib = Library::new("libglib-2.0.so.0")?;
            let gio = Library::new("libgio-2.0.so.0")?;
            let object = Library::new("libgobject-2.0.so.0")?;
            Ok(Self {
                table_new: *glib.get(b"g_hash_table_new\0")?,
                hash: *glib.get(b"g_str_hash\0")?,
                equal: *glib.get(b"g_str_equal\0")?,
                insert: *glib.get(b"g_hash_table_insert\0")?,
                table_unref: *glib.get(b"g_hash_table_unref\0")?,
                list_free: *glib.get(b"g_list_free_full\0")?,
                object_unref: *object.get(b"g_object_unref\0")?,
                error_free: *glib.get(b"g_error_free\0")?,
                cancel_new: *gio.get(b"g_cancellable_new\0")?,
                cancel: *gio.get(b"g_cancellable_cancel\0")?,
                search: *secret.get(b"secret_password_searchv_sync\0")?,
                lookup: *secret.get(b"secret_password_lookupv_sync\0")?,
                store: *secret.get(b"secret_password_storev_sync\0")?,
                clear: *secret.get(b"secret_password_clearv_sync\0")?,
                password_free: *secret.get(b"secret_password_free\0")?,
                _libraries: [secret, glib, gio, object],
            })
        }
    }

    fn check(&self, error: Object) -> Result<()> {
        if !error.is_null() {
            unsafe { (self.error_free)(error) };
            anyhow::bail!("system Secret Service operation failed or was cancelled");
        }
        Ok(())
    }

    fn search(&self, attrs: Object, flags: u32, cancel: Object) -> Result<bool> {
        let mut error = ptr::null_mut();
        let list = unsafe { (self.search)(ptr::null_mut(), attrs, flags, cancel, &mut error) };
        let exists = !list.is_null();
        if exists {
            unsafe { (self.list_free)(list, Some(self.object_unref)) };
        }
        self.check(error)?;
        Ok(exists)
    }
}

struct Attributes {
    table: Object,
    // The hash table borrows these strings; it has no destroy callbacks.
    _strings: Vec<CString>,
    api: &'static Api,
}
impl Attributes {
    fn new(api: &'static Api, entry: &Entry<'_>) -> Result<Self> {
        let strings = [
            "application",
            "eclipse",
            "purpose",
            entry.purpose,
            "identity",
            entry.target,
        ]
        .into_iter()
        .map(CString::new)
        .collect::<std::result::Result<Vec<_>, _>>()?;
        let table = unsafe { (api.table_new)(Some(api.hash), Some(api.equal)) };
        ensure!(!table.is_null(), "cannot allocate credential attributes");
        for pair in strings.chunks_exact(2) {
            unsafe {
                (api.insert)(
                    table,
                    pair[0].as_ptr().cast_mut().cast(),
                    pair[1].as_ptr().cast_mut().cast(),
                )
            };
        }
        Ok(Self {
            table,
            _strings: strings,
            api,
        })
    }
}
impl Drop for Attributes {
    fn drop(&mut self) {
        unsafe { (self.api.table_unref)(self.table) }
    }
}

struct Password {
    value: *mut c_char,
    api: &'static Api,
}
impl Drop for Password {
    fn drop(&mut self) {
        if !self.value.is_null() {
            unsafe { (self.api.password_free)(self.value) };
        }
    }
}

// GCancellable is explicitly cancellable from another thread. Its owner
// keeps it alive until the watchdog joins, even if the operation returns early.
struct Cancellation {
    value: Object,
    api: &'static Api,
}
unsafe impl Sync for Cancellation {}
impl Cancellation {
    fn cancel(&self) {
        unsafe { (self.api.cancel)(self.value) }
    }
}
impl Drop for Cancellation {
    fn drop(&mut self) {
        unsafe { (self.api.object_unref)(self.value) }
    }
}
fn operation<T>(
    entry: &Entry<'_>,
    f: impl FnOnce(&'static Api, Object, Object) -> Result<T>,
) -> Result<T> {
    let api = api()?;
    let attrs = Attributes::new(api, entry)?;
    let value = unsafe { (api.cancel_new)() };
    ensure!(!value.is_null(), "cannot allocate credential cancellation");
    let cancel = Cancellation { value, api };
    std::thread::scope(|scope| {
        let (done, wait) = mpsc::channel::<()>();
        let reference = &cancel;
        let watchdog = scope.spawn(move || {
            if matches!(
                wait.recv_timeout(Duration::from_secs(30)),
                Err(mpsc::RecvTimeoutError::Timeout)
            ) {
                reference.cancel();
            }
        });
        let result = f(api, attrs.table, cancel.value);
        drop(done);
        watchdog
            .join()
            .map_err(|_| anyhow::anyhow!("credential watchdog stopped"))?;
        result
    })
}

pub(super) fn load(entry: &Entry<'_>) -> Result<Option<Zeroizing<String>>> {
    operation(entry, |api, attrs, cancel| {
        if !api.search(attrs, ALL, cancel)? {
            return Ok(None);
        }
        let mut error = ptr::null_mut();
        let secret = Password {
            value: unsafe { (api.lookup)(ptr::null_mut(), attrs, cancel, &mut error) },
            api,
        };
        api.check(error)?;
        // A locked matching item is not the same thing as no stored record.
        ensure!(
            !secret.value.is_null(),
            "stored credential is locked or unavailable"
        );
        let bytes = unsafe { CStr::from_ptr(secret.value).to_bytes() };
        ensure!(bytes.len() <= MAX_ENCODED, "invalid stored credential size");
        Ok(Some(
            serde_json::from_slice::<Zeroizing<String>>(bytes)
                .context("invalid stored credential encoding")?,
        ))
    })
}

pub(super) fn save(entry: &Entry<'_>, password: &str) -> Result<()> {
    operation(entry, |api, attrs, cancel| {
        let label = CString::new(entry.label)?;
        let mut encoded = Zeroizing::new(serde_json::to_vec(password)?);
        encoded.push(0);
        let mut error = ptr::null_mut();
        let saved = unsafe {
            (api.store)(
                ptr::null_mut(),
                attrs,
                ptr::null(),
                label.as_ptr(),
                encoded.as_ptr().cast(),
                cancel,
                &mut error,
            )
        };
        api.check(error)?;
        ensure!(
            saved != 0,
            "system Secret Service did not save the credential"
        );
        Ok(())
    })
}

pub(super) fn forget(entry: &Entry<'_>) -> Result<()> {
    operation(entry, |api, attrs, cancel| {
        // libsecret's clear operation deletes unlocked items only. Unlock
        // the exact matches on this explicit user action and verify removal.
        if !api.search(attrs, ALL | UNLOCK, cancel)? {
            return Ok(());
        }
        let mut error = ptr::null_mut();
        unsafe { (api.clear)(ptr::null_mut(), attrs, cancel, &mut error) };
        api.check(error)?;
        ensure!(
            !api.search(attrs, ALL, cancel)?,
            "system Secret Service still has a matching credential"
        );
        Ok(())
    })
}
