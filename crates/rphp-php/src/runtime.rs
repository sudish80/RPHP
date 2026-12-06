//! The `PhpRuntime` handle and the request execution path.
//!
//! Because PHP is built with ZTS (`--enable-zts`), executor/compiler/SAPI
//! globals are thread-local: a single booted runtime may serve concurrent
//! calls from different OS threads (exactly what the worker pool relies on).
//! Each thread must touch the interpreter only after its TSRM block exists
//! (`ensure_thread_ready`).

use crate::capture::{
    error_cb_pointer, log_message_pointer, ub_write_pointer, IN_RUN, MESSAGE_BUF, STDOUT_BUF,
};
use crate::error::{MessageKind, PhpError, PhpOutput};
use crate::request::{execute_request_locked, PhpRequest, PhpResponse};
use crate::sys;
use std::ffi::CString;
use std::path::Path;
use std::sync::atomic::{AtomicBool, Ordering};

/// True once `PhpRuntime::new()` has booted the embed SAPI. PHP's module
/// initialization is process-global, so a second runtime is an error.
static BOOTSTRAPPED: AtomicBool = AtomicBool::new(false);

/// A booted PHP runtime (embed SAPI, ZTS).
///
/// Construction boots PHP once per process. Requests execute on the calling
/// thread; multiple threads may call concurrently (ZTS). Dropping the runtime
/// shuts PHP down.
pub struct PhpRuntime {
    _private: (),
}

impl PhpRuntime {
    /// Boot the embedded PHP runtime.
    ///
    /// # Errors
    ///
    /// Returns [`PhpError::AlreadyInitialized`] if a runtime already exists in
    /// this process, or [`PhpError::Bootstrap`] if the embed SAPI fails to
    /// start.
    pub fn new() -> Result<Self, PhpError> {
        if BOOTSTRAPPED.swap(true, Ordering::SeqCst) {
            return Err(PhpError::AlreadyInitialized);
        }

        // SAFETY: rphp_bootstrap performs the ZTS bootstrap and module
        // startup exactly as the embed SAPI's own php_embed_init does; it is
        // called once, on this thread, before any request runs. It writes to
        // PHP's process-global module state, which no other code touches yet.
        // The Rust callbacks it stores only touch thread-local Rust buffers.
        let rc = unsafe { sys::rphp_bootstrap(ub_write_pointer(), log_message_pointer()) };
        if rc != 0 {
            return Err(PhpError::Bootstrap(format!("rphp_bootstrap returned {rc}")));
        }

        // SAFETY: installs our Rust callback as the engine's error hook. The
        // callback only touches thread-local Rust buffers and calls
        // zend_bailout (guarded by IN_RUN); it is safe to install here.
        unsafe {
            sys::rphp_install_error_cb(error_cb_pointer());
        }

        Ok(Self { _private: () })
    }

    /// Execute a PHP file and return its captured output and diagnostics.
    ///
    /// If the script dies with a PHP fatal error, [`PhpError::Fatal`] is
    /// returned and the runtime stays usable for subsequent calls.
    pub fn execute_file<P: AsRef<Path>>(&self, path: P) -> Result<PhpOutput, PhpError> {
        execute_file_locked(path.as_ref(), None)
    }

    /// Like [`PhpRuntime::execute_file`], but registers `argv` into the
    /// request (`$_SERVER['argv']`), used by worker-mode bootstrap scripts.
    pub fn execute_file_with_argv<P: AsRef<Path>>(
        &self,
        path: P,
        argv: &[CString],
    ) -> Result<PhpOutput, PhpError> {
        execute_file_locked(path.as_ref(), Some(argv))
    }

    /// Execute a PHP script against a full request environment, producing the
    /// script's response (status, headers, body).
    pub fn execute_request(
        &self,
        req: &PhpRequest,
        script_path: impl AsRef<Path>,
    ) -> Result<PhpResponse, PhpError> {
        execute_request_locked(req, script_path.as_ref(), |p| {
            if !p.is_file() {
                return Err(PhpError::NotFound(p.display().to_string()));
            }
            // Same double-resolution hazard as execute_file_locked: PHP chdirs
            // into the script directory before opening it, so pass an
            // absolute path.
            let p = p
                .canonicalize()
                .map_err(|_| PhpError::NotFound(p.display().to_string()))?;
            let script_c = CString::new(
                p.to_str()
                    .ok_or_else(|| PhpError::InvalidPath(p.display().to_string()))?,
            )
            .map_err(|_| PhpError::InvalidPath(p.display().to_string()))?;
            IN_RUN.with(|f| f.set(true));
            // SAFETY: script_c is a NUL-terminated UTF-8 path that outlives
            // the call; the request is active (begin succeeded) and the C
            // shim executes the file under a zend_try barrier. The barrier
            // returns -1 only when a bailout (fatal / exit) was caught;
            // php_execute_script's bool result (1 = success) is irrelevant.
            let rc = unsafe { sys::rphp_exec_file(script_c.as_ptr()) };
            IN_RUN.with(|f| f.set(false));
            if rc == -1 {
                return Err(PhpError::Request("PHP bailout (fatal or exit)".to_string()));
            }
            Ok(())
        })
    }
}

impl Drop for PhpRuntime {
    fn drop(&mut self) {
        // SAFETY: we are the unique owner of the booted runtime (enforced by
        // BOOTSTRAPPED); no request can be running because Drop implies the
        // PhpRuntime is no longer reachable. rphp_shutdown mirrors the embed
        // SAPI's php_embed_shutdown tail.
        unsafe {
            sys::rphp_shutdown();
        }
    }
}

/// Ensure the calling thread's TSRM block exists (required by ZTS before any
/// PHP global access on threads created after bootstrap).
fn ensure_thread_ready() -> Result<(), PhpError> {
    // SAFETY: initializes this thread's ZTS resource block; idempotent.
    let rc = unsafe { sys::rphp_thread_init() };
    if rc != 0 {
        return Err(PhpError::Request(format!("rphp_thread_init returned {rc}")));
    }
    Ok(())
}

fn execute_file_locked(path: &Path, argv: Option<&[CString]>) -> Result<PhpOutput, PhpError> {
    if !path.is_file() {
        return Err(PhpError::NotFound(path.display().to_string()));
    }
    // php_execute_script chdirs into the script's directory before opening
    // the primary file, so a relative path would be resolved twice (and
    // typically fail). Hand PHP an absolute, symlink-resolved path instead.
    let path = path
        .canonicalize()
        .map_err(|_| PhpError::NotFound(path.display().to_string()))?;
    ensure_thread_ready()?;

    let path_c = CString::new(
        path.to_str()
            .ok_or_else(|| PhpError::InvalidPath(path.display().to_string()))?,
    )
    .map_err(|_| PhpError::InvalidPath(path.display().to_string()))?;

    STDOUT_BUF.with(|b| b.borrow_mut().clear());
    MESSAGE_BUF.with(|b| b.borrow_mut().clear());

    let mut argv_raw: Vec<*mut i8> = Vec::new();
    if let Some(argv) = argv {
        for a in argv {
            argv_raw.push(a.as_ptr() as *mut i8);
        }
        argv_raw.push(std::ptr::null_mut());
        // SAFETY: argv_raw points to NUL-terminated CStrings owned by the
        // caller (kept alive through this call); set before request startup
        // so php_hash_environment() can register them.
        unsafe {
            sys::rphp_set_request_argv(argv_raw.len() as i32 - 1, argv_raw.as_mut_ptr());
        }
    }

    // SAFETY: begins a request on this thread (RINIT).
    let begin = unsafe { sys::rphp_request_begin(std::ptr::null()) };
    if begin != 0 {
        return Err(PhpError::Request(format!(
            "php_request_startup returned {begin}"
        )));
    }

    IN_RUN.with(|f| f.set(true));
    // SAFETY: path_c is a NUL-terminated UTF-8 path that outlives the call.
    // The C shim executes the file under a zend_try barrier; -1 means a
    // bailout (fatal / exit) was caught.
    let exec_rc = unsafe { sys::rphp_exec_file(path_c.as_ptr()) };
    IN_RUN.with(|f| f.set(false));

    let mut _status: i32 = 0;
    let mut headers_ptr: *mut *mut i8 = std::ptr::null_mut();
    let mut nheaders: i32 = 0;
    // SAFETY: ends the request (RSHUTDOWN) regardless of outcome; captured
    // headers are freed immediately.
    unsafe {
        sys::rphp_request_end(&mut _status, &mut headers_ptr, &mut nheaders);
        if !headers_ptr.is_null() {
            sys::rphp_free_response_headers(headers_ptr, nheaders);
        }
    }

    let stdout = STDOUT_BUF.with(|b| std::mem::take(&mut *b.borrow_mut()));
    let messages = MESSAGE_BUF.with(|b| std::mem::take(&mut *b.borrow_mut()));

    // A fatal diagnostic means the request failed, whether the engine bailed
    // out (exec_rc != 0) or reported it with E_DONT_BAIL and ended normally.
    if let Some(fatal) = messages.iter().find(|m| m.kind == MessageKind::Fatal) {
        return Err(PhpError::Fatal(fatal.message.clone()));
    }
    let _ = exec_rc;

    Ok(PhpOutput { stdout, messages })
}
