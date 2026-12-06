//! Request handler: hyper `Request` -> routing -> `PhpRequest`/static file
//! -> compression + cache -> hyper `Response`.

use crate::cache::{Cache, CacheConfig};
use crate::compress::{compress, is_compressible, negotiate};
use crate::static_files::{build as static_build, is_safe_rel, load as static_load};
use bytes::Bytes;
use http::header::{HeaderName, HeaderValue};
use http::{Request, Response, StatusCode};
use http_body_util::{BodyExt, Full};
use percent_encoding::percent_decode_str;
use rphp_core::{Pool, PoolError};
use rphp_php::{PhpError, PhpRequest};
use std::path::{Path, PathBuf};
use std::sync::Arc;
use thiserror::Error;
use tracing::info;

/// Configuration for request handling.
#[derive(Debug, Clone)]
pub struct HttpConfig {
    /// Document root: scripts and static files live here.
    pub docroot: PathBuf,
    /// Maximum accepted request body size in bytes.
    pub max_body_size: usize,
    /// Optional front controller (relative to docroot): when no file matches,
    /// this script is run with the original URI.
    pub front_controller: Option<PathBuf>,
    /// Optional subdirectory of `docroot` from which static assets are served
    /// (looked up before falling back to the docroot root).
    pub static_dir: Option<PathBuf>,
    /// Response cache settings.
    pub cache: CacheConfig,
    /// Whether gzip response compression is enabled (default: enabled).
    pub gzip_enabled: bool,
    /// Whether brotli response compression is enabled (default: enabled).
    pub brotli_enabled: bool,
}

impl Default for HttpConfig {
    fn default() -> Self {
        Self {
            docroot: PathBuf::from("."),
            max_body_size: 10 * 1024 * 1024,
            front_controller: Some(PathBuf::from("index.php")),
            static_dir: None,
            cache: CacheConfig::default(),
            gzip_enabled: true,
            brotli_enabled: true,
        }
    }
}

/// Errors raised while handling an HTTP request.
#[derive(Debug, Error)]
pub enum HttpError {
    #[error("request body exceeds the configured limit")]
    BodyTooLarge,

    #[error("failed to read request body: {0}")]
    BodyRead(String),

    #[error("PHP request environment failed: {0}")]
    Php(#[from] PhpError),

    #[error("pool error: {0}")]
    Pool(#[from] PoolError),

    #[error("unsupported request")]
    Unsupported,
}

/// An internal response representation (status, headers, bytes).
struct FinalResp {
    status: u16,
    headers: Vec<(String, String)>,
    body: Bytes,
}

impl FinalResp {
    fn text(status: u16, msg: &str) -> Self {
        Self {
            status,
            headers: vec![(
                "content-type".to_string(),
                "text/plain; charset=utf-8".to_string(),
            )],
            body: Bytes::from(format!("{msg}\n")),
        }
    }

    fn into_http(self) -> Response<Full<Bytes>> {
        let mut resp = Response::new(Full::new(self.body));
        *resp.status_mut() =
            StatusCode::from_u16(self.status).unwrap_or(StatusCode::INTERNAL_SERVER_ERROR);
        for (name, value) in &self.headers {
            if let (Ok(n), Ok(v)) = (
                HeaderName::try_from(name.as_str()),
                HeaderValue::try_from(value.as_str()),
            ) {
                resp.headers_mut().insert(n, v);
            }
        }
        resp
    }
}

fn error_text(status: u16) -> &'static str {
    match status {
        404 => "Not Found",
        413 => "Request Entity Too Large",
        503 => "Service Unavailable",
        504 => "Gateway Timeout",
        _ => "Internal Server Error",
    }
}

/// Resolve a path inside the document root. Returns the canonical file path if
/// it exists inside `docroot`.
fn resolve_in_docroot(docroot: &Path, rel: &str) -> Option<PathBuf> {
    if !is_safe_rel(rel) {
        return None;
    }
    let candidate = docroot.join(rel.trim_start_matches('/'));
    let resolved = candidate.canonicalize().ok()?;
    let root = docroot.canonicalize().ok()?;
    if resolved.starts_with(&root) {
        Some(resolved)
    } else {
        None
    }
}

/// Resolve a static asset: prefer the configured `static_dir` (relative to the
/// docroot), then fall back to the docroot root itself.
fn resolve_static(config: &HttpConfig, rel: &str) -> Option<PathBuf> {
    if let Some(dir) = &config.static_dir {
        if let Some(file) = resolve_in_docroot(&config.docroot.join(dir), rel) {
            return Some(file);
        }
    }
    resolve_in_docroot(&config.docroot, rel)
}

/// Load and fully build a static response (ETag/Last-Modified/Range handling).
fn build_static(file: &Path, method: &http::Method, req_headers: &http::HeaderMap) -> FinalResp {
    match static_load(file) {
        Ok(f) => {
            let (status, headers, bytes) = static_build(
                &f,
                req_headers
                    .get("if-none-match")
                    .and_then(|v| v.to_str().ok()),
                req_headers
                    .get("if-modified-since")
                    .and_then(|v| v.to_str().ok()),
                req_headers.get("range").and_then(|v| v.to_str().ok()),
            );
            let is_head = method == http::Method::HEAD;
            FinalResp {
                status,
                headers,
                body: if is_head { Bytes::new() } else { bytes },
            }
        }
        Err(e) => {
            info!(path = %file.display(), error = %e, "static load failed");
            FinalResp::text(500, error_text(500))
        }
    }
}

/// Percent-decode the request path.
fn decoded_path(uri: &http::Uri) -> String {
    percent_decode_str(uri.path())
        .decode_utf8_lossy()
        .into_owned()
}

/// Extract headers that should appear in `$_SERVER` as `HTTP_*`.
fn server_headers(headers: &http::HeaderMap) -> Vec<(String, String)> {
    let mut out = Vec::new();
    for (name, value) in headers {
        let n = name.as_str();
        if n.eq_ignore_ascii_case("host")
            || n.eq_ignore_ascii_case("cookie")
            || n.eq_ignore_ascii_case("content-type")
            || n.eq_ignore_ascii_case("content-length")
            || n.eq_ignore_ascii_case("connection")
            || n.eq_ignore_ascii_case("accept-encoding")
        {
            continue;
        }
        let key = format!("HTTP_{}", n.to_ascii_uppercase().replace('-', "_"));
        out.push((key, value.to_str().unwrap_or_default().to_string()));
    }
    out
}

async fn collect_body<B>(body: B, max: usize) -> Result<Bytes, HttpError>
where
    B: hyper::body::Body<Data = Bytes> + Unpin,
    B::Error: std::fmt::Display,
{
    let mut acc = Vec::new();
    let mut stream = body.into_data_stream();
    use futures_util::StreamExt;
    while let Some(chunk) = stream.next().await {
        match chunk {
            Ok(c) => {
                if acc.len() + c.len() > max {
                    return Err(HttpError::BodyTooLarge);
                }
                acc.extend_from_slice(&c);
            }
            Err(e) => return Err(HttpError::BodyRead(e.to_string())),
        }
    }
    Ok(Bytes::from(acc))
}

/// Apply content negotiation + compression to a final response.
fn apply_compression(
    mut resp: FinalResp,
    accept_encoding: Option<&str>,
    gzip: bool,
    brotli: bool,
) -> FinalResp {
    let mime = resp
        .headers
        .iter()
        .find(|(k, _)| k.eq_ignore_ascii_case("content-type"))
        .map(|(_, v)| v.clone())
        .unwrap_or_else(|| "text/html".to_string());
    if !is_compressible(&mime) {
        return resp;
    }
    if resp.body.len() < 1024 {
        return resp;
    }
    let Some(enc) = negotiate(accept_encoding, gzip, brotli) else {
        return resp;
    };
    let compressed = compress(&resp.body, enc);
    if compressed.len() >= resp.body.len() {
        return resp;
    }
    let enc_name = match enc {
        crate::compress::Encoding::Gzip => "gzip",
        crate::compress::Encoding::Brotli => "br",
    };
    resp.headers
        .push(("content-encoding".to_string(), enc_name.to_string()));
    resp.headers
        .push(("content-length".to_string(), compressed.len().to_string()));
    resp.headers
        .push(("vary".to_string(), "Accept-Encoding".to_string()));
    resp.body = Bytes::from(compressed);
    resp
}

fn cache_key(method: &http::Method, uri: &str, accept_encoding: Option<&str>) -> String {
    format!("{method} {uri} ae={}", accept_encoding.unwrap_or(""))
}

/// Handle a single HTTP request against the given pool/config.
pub async fn handle<B>(
    req: Request<B>,
    pool: &Pool,
    config: &Arc<HttpConfig>,
    cache: &Cache,
) -> Result<Response<Full<Bytes>>, HttpError>
where
    B: hyper::body::Body<Data = Bytes> + Unpin,
    B::Error: std::fmt::Display,
{
    let started = std::time::Instant::now();
    let method = req.method().clone();
    let uri = req.uri().clone();
    let headers = req.headers().clone();
    let accept_encoding = headers.get("accept-encoding").and_then(|v| v.to_str().ok());
    let host = headers
        .get("host")
        .and_then(|h| h.to_str().ok())
        .unwrap_or("localhost")
        .to_string();

    if method == http::Method::GET {
        let key = cache_key(&method, &uri.to_string(), accept_encoding);
        if let Some(mut hit) = cache.get(&key) {
            hit.headers_mut()
                .insert("x-rphp-cache", HeaderValue::from_static("HIT"));
            info!(method = %method, path = %uri.path(), status = hit.status().as_u16(), elapsed_ms = started.elapsed().as_millis(), "cache hit");
            return Ok(hit);
        }
    }

    let body = collect_body(req.into_body(), config.max_body_size).await?;
    let path = decoded_path(&uri);

    // Block path traversal outright (also covers encoded forms).
    if path != "/" && !is_safe_rel(path.trim_start_matches('/')) {
        info!(path = %path, status = 404, "path traversal blocked");
        return Ok(FinalResp::text(404, error_text(404)).into_http());
    }

    let final_resp = if path == "/" {
        match &config.front_controller {
            Some(index) => {
                let script = config.docroot.join(index);
                if !script.is_file() {
                    FinalResp::text(404, error_text(404))
                } else {
                    run_php(
                        &method,
                        &uri,
                        &path,
                        &headers,
                        &host,
                        config,
                        body,
                        "/index.php",
                        &script,
                        pool,
                    )
                    .await?
                }
            }
            None => FinalResp::text(404, error_text(404)),
        }
    } else if let Some(file) = resolve_in_docroot(&config.docroot, &path) {
        if file.extension().map(|e| e == "php").unwrap_or(false) {
            let script_name = format!("/{}", path.trim_start_matches('/'));
            run_php(
                &method,
                &uri,
                &path,
                &headers,
                &host,
                config,
                body,
                &script_name,
                &file,
                pool,
            )
            .await?
        } else {
            build_static(&file, &method, &headers)
        }
    } else if let Some(static_file) = resolve_static(config, path.trim_start_matches('/')) {
        // Not found in the docroot but present under the configured static
        // directory (or the docroot when static_dir is unset).
        build_static(&static_file, &method, &headers)
    } else {
        // A missing .php script is a real 404 (never front-controller
        // fallback); other paths fall through to the controller.
        if path.ends_with(".php") {
            FinalResp::text(404, error_text(404))
        } else {
            match &config.front_controller {
                Some(index) => {
                    let script = config.docroot.join(index);
                    if !script.is_file() {
                        FinalResp::text(404, error_text(404))
                    } else {
                        run_php(
                            &method,
                            &uri,
                            &path,
                            &headers,
                            &host,
                            config,
                            body,
                            "/index.php",
                            &script,
                            pool,
                        )
                        .await?
                    }
                }
                None => FinalResp::text(404, error_text(404)),
            }
        }
    };

    let final_resp = apply_compression(
        final_resp,
        accept_encoding,
        config.gzip_enabled,
        config.brotli_enabled,
    );

    if method == http::Method::GET && final_resp.status == 200 {
        let key = cache_key(&method, &uri.to_string(), accept_encoding);
        cache.put(
            &key,
            final_resp.status,
            final_resp.headers.clone(),
            final_resp.body.clone(),
        );
    }

    if method == http::Method::GET
        && config.cache.enabled
        && final_resp
            .headers
            .iter()
            .all(|(k, _)| !k.eq_ignore_ascii_case("x-rphp-cache"))
    {
        let mut resp = final_resp;
        resp.headers
            .push(("x-rphp-cache".to_string(), "MISS".to_string()));
        info!(method = %method, path = %path, status = resp.status, elapsed_ms = started.elapsed().as_millis(), "request complete");
        return Ok(resp.into_http());
    }

    info!(method = %method, path = %path, status = final_resp.status, elapsed_ms = started.elapsed().as_millis(), "request complete");

    Ok(final_resp.into_http())
}

#[allow(clippy::too_many_arguments)]
async fn run_php(
    method: &http::Method,
    uri: &http::Uri,
    path: &str,
    headers: &http::HeaderMap,
    host: &str,
    config: &Arc<HttpConfig>,
    body: Bytes,
    script_name: &str,
    script: &Path,
    pool: &Pool,
) -> Result<FinalResp, HttpError> {
    let query_string = uri.query().unwrap_or("").to_string();
    let cookies = headers
        .get("cookie")
        .and_then(|c| c.to_str().ok())
        .unwrap_or("")
        .to_string();
    let content_type = headers
        .get("content-type")
        .and_then(|c| c.to_str().ok())
        .map(|s| s.to_string());

    let php_req = PhpRequest {
        method: method.to_string(),
        uri: if query_string.is_empty() {
            path.to_string()
        } else {
            format!("{path}?{query_string}")
        },
        query_string,
        cookies,
        content_type,
        remote_addr: "127.0.0.1".to_string(),
        server_name: host.to_string(),
        host: host.to_string(),
        scheme: "http".to_string(),
        proto: "HTTP/1.1".to_string(),
        document_root: config.docroot.to_string_lossy().into_owned(),
        script_name: script_name.to_string(),
        path_translated: script.to_string_lossy().into_owned(),
        body: body.to_vec(),
        extra_server_vars: server_headers(headers),
    };

    let php_resp = match pool.execute(php_req, script.to_path_buf()).await {
        Ok(r) => r,
        Err(PoolError::NotFound(_)) => return Ok(FinalResp::text(404, error_text(404))),
        Err(PoolError::QueueFull) => return Ok(FinalResp::text(503, error_text(503))),
        Err(PoolError::Timeout(_)) => return Ok(FinalResp::text(504, error_text(504))),
        Err(e) => {
            info!(error = %e, "php handler error");
            return Ok(FinalResp::text(500, error_text(500)));
        }
    };

    let body = if method == http::Method::HEAD {
        Bytes::new()
    } else {
        Bytes::from(php_resp.body.clone())
    };

    Ok(FinalResp {
        status: php_resp.status,
        headers: php_resp.headers,
        body,
    })
}
