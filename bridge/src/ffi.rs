//! The C ABI: one call, one callback. See `include/rust_local_ai.h`.

use std::{
    ffi::{c_char, c_void, CStr, CString},
    ptr,
};

use serde_json::json;

use crate::{Bridge, BridgeError, Event};

/// Bumped when a change would break an existing binding.
pub const ABI_VERSION: u32 = 1;

const DONE: i32 = 0;
const ERROR: i32 = 1;
const CHUNK: i32 = 2;

/// Receives `(context, kind, json)`. The receiver owns `json` and releases it
/// with [`ula_string_free`].
pub type UlaCallback = extern "C" fn(*mut c_void, i32, *mut c_char);

struct Context(*mut c_void);
// SAFETY: the pointer is never dereferenced here, only handed back. The header
// tells callers it comes back on another thread.
unsafe impl Send for Context {}
unsafe impl Sync for Context {}

#[no_mangle]
pub extern "C" fn ula_abi_version() -> u32 {
    ABI_VERSION
}

/// Starts a request and returns immediately.
///
/// # Safety
/// `request` is null or a NUL-terminated string valid for this call.
/// `callback` stays callable from any thread until it has received the
/// request's final event.
#[no_mangle]
pub unsafe extern "C" fn ula_call(
    request: *const c_char,
    callback: UlaCallback,
    context: *mut c_void,
) {
    let context = Context(context);
    let emit = move |event: Event| {
        let context = &context;
        let (kind, value) = match event {
            Event::Done(value) => (DONE, value),
            Event::Error(error) => (ERROR, json!(error)),
            Event::Chunk(text) => (CHUNK, json!(text)),
        };
        // JSON escapes control characters, so it never contains a NUL.
        let json = CString::new(value.to_string()).map_or(ptr::null_mut(), CString::into_raw);
        callback(context.0, kind, json);
    };
    let request = if request.is_null() {
        Err("request is null".to_owned())
    } else {
        // SAFETY: non-null, and valid per this function's contract.
        unsafe { CStr::from_ptr(request) }
            .to_str()
            .map_err(|error| error.to_string())
    };
    match (request, Bridge::global()) {
        (Ok(request), Ok(bridge)) => bridge.call(request, emit),
        (Err(message), _) => emit(Event::Error(BridgeError::new("invalid_config", message))),
        (_, Err(error)) => emit(Event::Error(error)),
    }
}

/// Releases a string the callback received. Null is allowed.
///
/// # Safety
/// `value` came from a callback and has not been freed.
#[no_mangle]
pub unsafe extern "C" fn ula_string_free(value: *mut c_char) {
    if !value.is_null() {
        // SAFETY: created by `CString::into_raw` in `ula_call`.
        drop(unsafe { CString::from_raw(value) });
    }
}
