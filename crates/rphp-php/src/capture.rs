//! Per-thread capture buffers and the C -> Rust callbacks that fill them.
//!
//! PHP runs in the calling thread; output and diagnostics are stored in
//! `thread_local!` buffers owned by Rust. The callbacks below are referenced
//! by the C shim and are the only C -> Rust entry points in this crate.

use crate::error::{MessageKind, PhpMessage};
use crate::sys::{
    c_char, c_int, zend_string, ErrorCb, LogMessageCb, UbWriteCb, E_ALL, E_DONT_BAIL,
};
use std::cell::{Cell, RefCell};
use std::ffi::CStr;
use std::panic::{catch_unwind, AssertUnwindSafe};
use std::slice;

thread_local! {
    /// Output captured via the SAPI's `ub_write` (echo/print).
    pub(crate) static STDOUT_BUF: RefCell<String> = const { RefCell::new(String::new()) };

    /// Diagnostics captured via `zend_error_cb`.
    pub(crate) static MESSAGE_BUF: RefCell<Vec<PhpMessage>> = const { RefCell::new(Vec::new()) };

    /// True only while a script is actually executing (between
    /// `rphp_request_begin` and `rphp_request_end`). Fatal errors that fire
    /// outside this window (e.g. during module startup) are recorded but must
    /// not bail out — there is no jump buffer to catch them.
    pub(crate) static IN_RUN: Cell<bool> = const { Cell::new(false) };
}

const FATAL_BITS: u32 = crate::sys::E_ERROR
    | crate::sys::E_CORE_ERROR
    | crate::sys::E_COMPILE_ERROR
    | crate::sys::E_PARSE
    | crate::sys::E_USER_ERROR
    | crate::sys::E_RECOVERABLE_ERROR;

/// Map an engine error level to our public [`MessageKind`].
fn kind_of(type_: c_int) -> MessageKind {
    let t = type_ as u32 & E_ALL;
    if t & FATAL_BITS != 0 {
        MessageKind::Fatal
    } else if t
        & (crate::sys::E_WARNING | crate::sys::E_CORE_WARNING | crate::sys::E_COMPILE_WARNING)
        != 0
    {
        MessageKind::Warning
    } else if t & (crate::sys::E_NOTICE | crate::sys::E_USER_NOTICE) != 0 {
        MessageKind::Notice
    } else if t & (crate::sys::E_DEPRECATED | crate::sys::E_USER_DEPRECATED) != 0 {
        MessageKind::Deprecated
    } else if t & crate::sys::E_STRICT != 0 {
        MessageKind::Strict
    } else {
        MessageKind::Other
    }
}

fn level_name(kind: MessageKind) -> &'static str {
    match kind {
        MessageKind::Fatal => "Fatal error",
        MessageKind::Warning => "Warning",
        MessageKind::Notice => "Notice",
        MessageKind::Deprecated => "Deprecated",
        MessageKind::Strict => "Strict Standards",
        MessageKind::Other => "Error",
    }
}

/// Copy the contents of a `zend_string` into an owned `String`.
///
/// # Safety
///
/// `z` must be a valid, non-null `zend_string` (its `len`/`val` fields are
/// consistent) and must remain alive for the duration of the call. The engine
/// guarantees this for arguments passed to the error callback.
unsafe fn zstr_to_string(z: *mut zend_string) -> Option<String> {
    if z.is_null() {
        return None;
    }
    // SAFETY: the caller guarantees `z` is a live zend_string; reading the
    // `len` field and the `val` array is valid for that object.
    let meta = unsafe { &*z };
    let len = meta.len;
    if len == 0 {
        return Some(String::new());
    }
    // SAFETY: PHP's zend_string allocates `len + 1` bytes with a trailing NUL
    // (the `val[1]` field is a flexible-array stand-in), so `len` bytes at
    // `val` are readable.
    let bytes = unsafe { slice::from_raw_parts(meta.val.as_ptr() as *const u8, len) };
    Some(String::from_utf8_lossy(bytes).into_owned())
}

/// Format a diagnostic the way PHP's CLI does, without the engine's own
/// display/log machinery.
fn format_error(
    type_: c_int,
    message: *mut zend_string,
    filename: *mut zend_string,
    lineno: u32,
) -> String {
    let kind = kind_of(type_);
    // SAFETY: `message`/`filename` are the `zend_string` arguments passed by
    // the engine to the error callback (or null) and remain alive for the
    // duration of this call (zstr_to_string copies before returning).
    let text = unsafe { zstr_to_string(message) }.unwrap_or_default();
    // SAFETY: see above; `filename` is null for some diagnostics.
    let file = unsafe { zstr_to_string(filename) }.unwrap_or_default();
    if file.is_empty() {
        format!("PHP {}: {}", level_name(kind), text)
    } else {
        format!(
            "PHP {}: {} in {} on line {}",
            level_name(kind),
            text,
            file,
            lineno
        )
    }
}

/// SAPI `ub_write` callback: PHP calls this with every chunk the script
/// prints. We append it to the current thread's stdout buffer.
///
/// # Safety
///
/// Called by the PHP engine during output. `str_` must point to `len`
/// readable bytes.
pub(crate) unsafe extern "C" fn rphp_ub_write(str_: *const c_char, len: usize) -> usize {
    let _ = catch_unwind(AssertUnwindSafe(|| {
        if len == 0 {
            return;
        }
        // SAFETY: the engine passes a valid buffer of `len` bytes.
        let bytes = unsafe { slice::from_raw_parts(str_ as *const u8, len) };
        STDOUT_BUF.with(|b| b.borrow_mut().push_str(&String::from_utf8_lossy(bytes)));
    }));
    len
}

/// SAPI `log_message` callback: the engine's fallback logger (rarely used —
/// diagnostics normally flow through `zend_error_cb`). We capture it too so
/// nothing ever reaches the process stderr.
///
/// # Safety
///
/// Called by the PHP engine; `message` is a NUL-terminated C string.
pub(crate) unsafe extern "C" fn rphp_log_message(message: *const c_char, _syslog_type: c_int) {
    let _ = catch_unwind(AssertUnwindSafe(|| {
        if message.is_null() {
            return;
        }
        // SAFETY: the engine passes a valid NUL-terminated string.
        let text = unsafe { CStr::from_ptr(message) }
            .to_string_lossy()
            .into_owned();
        MESSAGE_BUF.with(|m| {
            m.borrow_mut().push(PhpMessage {
                kind: MessageKind::Other,
                message: format!("PHP Log: {text}"),
            })
        });
    }));
}

/// The engine's error hook (installed via `rphp_install_error_cb`).
/// Records every diagnostic; for fatal levels (while a script is running) it
/// records the message and then bails out of the request via
/// [`zend_bailout`](crate::sys::zend_bailout), which the C barrier catches.
///
/// # Safety
///
/// Called by the engine while a request is executing. All pointers are valid
/// `zend_string`s (or null for `filename`).
pub(crate) unsafe extern "C" fn rphp_error_cb(
    type_: c_int,
    filename: *mut zend_string,
    lineno: u32,
    message: *mut zend_string,
) {
    let _ = catch_unwind(AssertUnwindSafe(|| {
        let kind = kind_of(type_);
        let text = format_error(type_, message, filename, lineno);

        // Scope the borrow so no RefCell guard is alive across zend_bailout():
        // longjmp discards this frame, which would otherwise poison the buffer.
        MESSAGE_BUF.with(|m| {
            m.borrow_mut().push(PhpMessage {
                kind,
                message: text,
            })
        });

        let t = type_ as u32;
        let fatal = t & FATAL_BITS != 0 && t & E_DONT_BAIL == 0;
        if fatal && IN_RUN.with(|f| f.get()) {
            // SAFETY: we only reach this point while a script is executing
            // under the C bailout barrier (IN_RUN is set around
            // rphp_exec_file), so a jump buffer is live and will catch this.
            unsafe { crate::sys::zend_bailout() }
        }
    }));
}

/// The callback pointers we hand to the shim.
pub(crate) fn error_cb_pointer() -> ErrorCb {
    rphp_error_cb
}

pub(crate) fn ub_write_pointer() -> UbWriteCb {
    rphp_ub_write
}

pub(crate) fn log_message_pointer() -> LogMessageCb {
    rphp_log_message
}
