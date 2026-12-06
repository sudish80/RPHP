//! HTTP request/response types for executing PHP scripts against a real
//! request environment (`$_GET`, `$_POST`, `$_COOKIE`, `$_FILES`,
//! `php://input`, `$_SERVER`).

use crate::error::{MessageKind, PhpError};
use crate::sys;
use std::ffi::{CStr, CString};
use std::ptr;

/// An incoming HTTP request to run through PHP.
#[derive(Debug, Clone, Default, serde::Serialize, serde::Deserialize)]
pub struct PhpRequest {
    /// HTTP method (GET, POST, ...).
    pub method: String,
    /// Raw request target as received (`/echo.php?x=1`).
    pub uri: String,
    /// The query string (without `?`).
    pub query_string: String,
    /// Raw `Cookie` header value.
    pub cookies: String,
    /// `Content-Type` header value, if any.
    pub content_type: Option<String>,
    /// Client address.
    pub remote_addr: String,
    /// Server name used in `$_SERVER`.
    pub server_name: String,
    /// `Host` header value.
    pub host: String,
    /// Scheme: `http` or `https`.
    pub scheme: String,
    /// Request protocol, e.g. `HTTP/1.1`.
    pub proto: String,
    /// Filesystem path of the document root.
    pub document_root: String,
    /// Script name as seen by the client (`/index.php`).
    pub script_name: String,
    /// Filesystem path of the script to execute.
    pub path_translated: String,
    /// Request body (raw).
    pub body: Vec<u8>,
    /// Extra `$_SERVER` variables, e.g. `HTTP_X_TEST` from request headers.
    pub extra_server_vars: Vec<(String, String)>,
}

impl PhpRequest {
    fn content_length(&self) -> i64 {
        self.body.len() as i64
    }
}

/// The response produced by a PHP script.
#[derive(Debug, Clone, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
pub struct PhpResponse {
    pub status: u16,
    pub headers: Vec<(String, String)>,
    pub body: Vec<u8>,
}

/// Build the C-side request descriptor, keeping all CStrings alive.
struct RawRequest {
    raw: sys::RphpRequestRaw,
    _owners: Vec<CString>,
    _blob: Vec<u8>,
}

impl RawRequest {
    fn new(req: &PhpRequest) -> Result<Self, PhpError> {
        let mut owners: Vec<CString> = Vec::new();
        let mut c = |s: &str| -> Result<*const i8, PhpError> {
            let cs = CString::new(s).map_err(|_| {
                PhpError::InvalidPath("request field contains a NUL byte".to_string())
            })?;
            let p = cs.as_ptr();
            owners.push(cs);
            Ok(p)
        };

        // Serialize extras as a self-contained, length-prefixed blob:
        // [u32 key_len][key][u32 val_len][val] ... — the C side decodes it
        // inline, so no cross-lifetime pointer array is needed.
        let mut extra_blob: Vec<u8> = Vec::new();
        for (k, v) in &req.extra_server_vars {
            extra_blob.extend_from_slice(&(k.len() as u32).to_le_bytes());
            extra_blob.extend_from_slice(k.as_bytes());
            extra_blob.extend_from_slice(&(v.len() as u32).to_le_bytes());
            extra_blob.extend_from_slice(v.as_bytes());
        }
        let extra_count = req.extra_server_vars.len();
        let extra_ptr = extra_blob.as_ptr();
        let extra_len = extra_blob.len();

        let content_type = req.content_type.as_deref().unwrap_or("");
        let raw = sys::RphpRequestRaw {
            method: c(&req.method)?,
            uri: c(&req.uri)?,
            query_string: c(&req.query_string)?,
            cookie_data: c(&req.cookies)?,
            content_type: c(content_type)?,
            remote_addr: c(&req.remote_addr)?,
            server_name: c(&req.server_name)?,
            host: c(&req.host)?,
            scheme: c(&req.scheme)?,
            proto: c(&req.proto)?,
            document_root: c(&req.document_root)?,
            script_name: c(&req.script_name)?,
            path_translated: c(&req.path_translated)?,
            content_length: req.content_length(),
            post_body: req.body.as_ptr(),
            post_body_len: req.body.len(),
            extra_blob: extra_ptr,
            extra_blob_len: extra_len,
            extra_count,
        };
        Ok(Self {
            raw,
            _owners: owners,
            _blob: extra_blob,
        })
    }
}

pub(crate) fn execute_request_locked(
    req: &PhpRequest,
    script_path: &std::path::Path,
    run_script: impl FnOnce(&std::path::Path) -> Result<(), PhpError>,
) -> Result<PhpResponse, PhpError> {
    use crate::capture::{IN_RUN, MESSAGE_BUF, STDOUT_BUF};

    // SAFETY: initializes this thread's ZTS resource block; required before
    // any PHP global access on threads created after bootstrap. Idempotent.
    let thread_rc = unsafe { crate::sys::rphp_thread_init() };
    if thread_rc != 0 {
        return Err(PhpError::Request(format!(
            "rphp_thread_init returned {thread_rc}"
        )));
    }

    let raw = RawRequest::new(req)?;

    STDOUT_BUF.with(|b| b.borrow_mut().clear());
    MESSAGE_BUF.with(|b| b.borrow_mut().clear());

    // SAFETY: begins a request on this thread with the given descriptor. The
    // runtime lock guarantees exclusive interpreter access; every pointer in
    // `raw` is borrowed from CStrings/Vecs that outlive the call.
    let begin = unsafe { sys::rphp_request_begin(&raw.raw) };
    if begin != 0 {
        return Err(PhpError::Request(format!(
            "php_request_startup returned {begin}"
        )));
    }

    IN_RUN.with(|f| f.set(true));
    let exec_result = run_script(script_path);
    IN_RUN.with(|f| f.set(false));

    let mut status: i32 = 0;
    let mut headers_ptr: *mut *mut i8 = ptr::null_mut();
    let mut nheaders: i32 = 0;
    // SAFETY: ends the request (RSHUTDOWN) and yields the captured status +
    // headers; pointers are valid until rphp_free_response_headers.
    unsafe {
        sys::rphp_request_end(&mut status, &mut headers_ptr, &mut nheaders);
    }

    let mut headers: Vec<(String, String)> = Vec::with_capacity(nheaders.max(0) as usize);
    if !headers_ptr.is_null() {
        // SAFETY: the array holds `nheaders` valid NUL-terminated strings.
        for i in 0..nheaders.max(0) as usize {
            let p = unsafe { *headers_ptr.add(i) };
            if p.is_null() {
                continue;
            }
            // SAFETY: `p` is a valid C string owned by the shim.
            let line = unsafe { CStr::from_ptr(p) }.to_string_lossy().into_owned();
            if let Some((name, value)) = line.split_once(':') {
                headers.push((name.trim().to_string(), value.trim().to_string()));
            } else {
                headers.push((line, String::new()));
            }
        }
        // SAFETY: frees the strings captured by rphp_request_end.
        unsafe {
            sys::rphp_free_response_headers(headers_ptr, nheaders);
        }
    }

    let stdout = STDOUT_BUF.with(|b| std::mem::take(&mut *b.borrow_mut()));
    let messages = MESSAGE_BUF.with(|b| std::mem::take(&mut *b.borrow_mut()));

    if let Some(fatal) = messages.iter().find(|m| m.kind == MessageKind::Fatal) {
        return Err(PhpError::Fatal(fatal.message.clone()));
    }

    exec_result?;

    Ok(PhpResponse {
        status: status.max(0) as u16,
        headers,
        body: stdout.into_bytes(),
    })
}
