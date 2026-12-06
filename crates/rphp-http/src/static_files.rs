//! Static file serving: MIME, ETag, Last-Modified, Range, path containment.

use bytes::Bytes;
use std::path::Path;
use std::time::SystemTime;
use tracing::debug;

/// Metadata + contents of a static file.
pub struct StaticFile {
    pub bytes: Vec<u8>,
    pub mime: String,
    pub last_modified: SystemTime,
    pub etag: String,
    pub len: u64,
}

/// Load a file, computing its MIME, ETag and Last-Modified.
pub fn load(path: &Path) -> std::io::Result<StaticFile> {
    let meta = std::fs::metadata(path)?;
    let bytes = std::fs::read(path)?;
    let mime = mime_guess::from_path(path).first_or_octet_stream();
    let modified = meta.modified().unwrap_or(SystemTime::UNIX_EPOCH);
    // Strong-ish ETag from (len, mtime) — good enough for conditional GETs.
    let etag = format!(
        "\"{:x}-{:x}\"",
        meta.len(),
        modified
            .duration_since(SystemTime::UNIX_EPOCH)
            .map(|d| d.as_secs())
            .unwrap_or(0)
    );
    let len = meta.len();
    Ok(StaticFile {
        bytes,
        mime: mime.to_string(),
        last_modified: modified,
        etag,
        len,
    })
}

/// Parse a single `Range: bytes=a-b` header. Returns (start, end_inclusive).
pub fn parse_range(range: &str, len: u64) -> Option<(u64, u64)> {
    let spec = range.strip_prefix("bytes=")?;
    let (start_s, end_s) = spec.split_once('-')?;
    if start_s.is_empty() {
        // suffix range: last N bytes
        let n: u64 = end_s.parse().ok()?;
        if n == 0 {
            return None;
        }
        let start = len.saturating_sub(n);
        return Some((start, len.saturating_sub(1)));
    }
    let start: u64 = start_s.parse().ok()?;
    if start >= len {
        return None;
    }
    let end = if end_s.is_empty() {
        len.saturating_sub(1)
    } else {
        end_s.parse::<u64>().ok()?.min(len.saturating_sub(1))
    };
    if end < start {
        return None;
    }
    Some((start, end))
}

/// Build the static response: returns (status, headers, body).
pub fn build(
    file: &StaticFile,
    if_none_match: Option<&str>,
    if_modified_since: Option<&str>,
    range: Option<&str>,
) -> (u16, Vec<(String, String)>, Bytes) {
    let mut headers: Vec<(String, String)> = Vec::with_capacity(6);
    headers.push(("content-type".to_string(), file.mime.clone()));
    headers.push(("etag".to_string(), file.etag.clone()));
    headers.push((
        "last-modified".to_string(),
        httpdate::fmt_http_date(file.last_modified),
    ));
    headers.push(("accept-ranges".to_string(), "bytes".to_string()));

    let not_modified = if_none_match.is_some_and(|v| v.split(',').any(|t| t.trim() == file.etag));
    // HTTP dates have second granularity; the mtime may carry sub-second
    // precision, so accept equality within the same second.
    let not_modified_since = if_modified_since
        .and_then(|v| httpdate::parse_http_date(v).ok())
        .is_some_and(|t| {
            file.last_modified
                .duration_since(t)
                .map(|d| d.as_secs() <= 1)
                .unwrap_or(false)
        });
    if not_modified || not_modified_since {
        return (304, headers, Bytes::new());
    }

    let (start, end) = if let Some(r) = range {
        match parse_range(r, file.len) {
            Some((s, e)) => (s, e),
            None => {
                headers.push(("content-range".to_string(), format!("bytes */{}", file.len)));
                return (
                    416,
                    headers,
                    Bytes::from_static(
                        b"Range Not Satisfiable
",
                    ),
                );
            }
        }
    } else {
        (0, file.len.saturating_sub(1))
    };

    let slice = &file.bytes[start as usize..=end as usize];
    let status = if start != 0 || end != file.len.saturating_sub(1) {
        headers.push((
            "content-range".to_string(),
            format!("bytes {start}-{end}/{}", file.len),
        ));
        206
    } else {
        200
    };
    headers.push(("content-length".to_string(), slice.len().to_string()));
    debug!(len = slice.len(), "static file served");
    (status, headers, Bytes::copy_from_slice(slice))
}

/// True if the decoded path escapes the document root (traversal).
pub fn is_safe_rel(rel: &str) -> bool {
    if rel.is_empty() || rel == "/" {
        return false;
    }
    for seg in rel.split('/') {
        if seg == ".." || seg.contains('\0') {
            return false;
        }
    }
    true
}
