//! Phase 5 acceptance tests: static files (MIME/ETag/Last-Modified/Range),
//! path traversal blocking, front-controller routing, gzip/brotli, HTTP/2
//! over TLS, and the response cache.

use rphp_core::{Pool, PoolConfig};
use rphp_http::{serve_tls_with_listener, serve_with_listener, HttpConfig, TlsConfig};
use rphp_php::PhpRuntime;
use std::net::SocketAddr;
use std::path::PathBuf;
use std::sync::Arc;
use std::sync::OnceLock;
use tokio::net::TcpListener;

fn fixtures() -> PathBuf {
    PathBuf::from(concat!(env!("CARGO_MANIFEST_DIR"), "/../../php/fixtures"))
        .canonicalize()
        .expect("fixtures dir")
}

fn runtime_arc() -> Arc<PhpRuntime> {
    static RT: OnceLock<Arc<PhpRuntime>> = OnceLock::new();
    RT.get_or_init(|| Arc::new(PhpRuntime::new().expect("boot")))
        .clone()
}

fn pool() -> Arc<Pool> {
    static P: OnceLock<Arc<Pool>> = OnceLock::new();
    P.get_or_init(|| {
        Arc::new(Pool::start(
            PoolConfig {
                workers: 2,
                max_queue: 128,
                request_timeout: std::time::Duration::from_secs(10),
                ..Default::default()
            },
            runtime_arc(),
        ))
    })
    .clone()
}

fn config(cache_enabled: bool) -> Arc<HttpConfig> {
    Arc::new(HttpConfig {
        docroot: fixtures(),
        max_body_size: 4 * 1024 * 1024,
        front_controller: Some(PathBuf::from("index.php")),
        static_dir: None,
        cache: rphp_http::CacheConfig {
            enabled: cache_enabled,
            ttl: std::time::Duration::from_secs(60),
            max_mb: 8,
        },
        gzip_enabled: true,
        brotli_enabled: true,
    })
}

async fn start_plain(cache: bool) -> (SocketAddr, tokio::sync::oneshot::Sender<()>) {
    let listener = TcpListener::bind("127.0.0.1:0").await.expect("bind");
    let addr = listener.local_addr().expect("addr");
    let cfg = config(cache);
    let pool = pool();
    let (tx, rx) = tokio::sync::oneshot::channel::<()>();
    tokio::spawn(async move {
        let _ = serve_with_listener(listener, pool, cfg, async move {
            let _ = rx.await;
        })
        .await;
    });
    (addr, tx)
}

#[tokio::test]
async fn static_file_served_with_metadata() {
    let (addr, _tx) = start_plain(false).await;
    let client = reqwest::Client::new();
    let resp = client
        .get(format!("http://{addr}/static/hello.txt"))
        .send()
        .await
        .expect("request");

    assert_eq!(resp.status(), 200);
    let headers = resp.headers().clone();
    assert_eq!(resp.text().await.expect("body"), "hello static\n");
    assert_eq!(headers.get("content-type").unwrap(), "text/plain");
    assert!(headers.contains_key("etag"));
    assert!(headers.contains_key("last-modified"));
    assert_eq!(headers.get("accept-ranges").unwrap(), "bytes");
}

#[tokio::test]
async fn range_requests_and_conditional_get() {
    let (addr, _tx) = start_plain(false).await;
    let client = reqwest::Client::new();

    let first = client
        .get(format!("http://{addr}/static/hello.txt"))
        .send()
        .await
        .expect("request");
    let etag = first
        .headers()
        .get("etag")
        .unwrap()
        .to_str()
        .unwrap()
        .to_string();
    let last_mod = first
        .headers()
        .get("last-modified")
        .unwrap()
        .to_str()
        .unwrap()
        .to_string();
    drop(first);

    // Partial content.
    let part = client
        .get(format!("http://{addr}/static/hello.txt"))
        .header("range", "bytes=0-4")
        .send()
        .await
        .expect("request");
    assert_eq!(part.status(), 206);
    assert_eq!(part.headers().get("content-range").unwrap(), "bytes 0-4/13");
    assert_eq!(part.text().await.expect("body"), "hello");

    // Not modified.
    let not_mod = client
        .get(format!("http://{addr}/static/hello.txt"))
        .header("if-none-match", &etag)
        .send()
        .await
        .expect("request");
    assert_eq!(not_mod.status(), 304);

    let not_mod2 = client
        .get(format!("http://{addr}/static/hello.txt"))
        .header("if-modified-since", &last_mod)
        .send()
        .await
        .expect("request");
    assert_eq!(not_mod2.status(), 304);

    // Unsatisfiable range.
    let bad = client
        .get(format!("http://{addr}/static/hello.txt"))
        .header("range", "bytes=100-200")
        .send()
        .await
        .expect("request");
    assert_eq!(bad.status(), 416);
}

#[tokio::test]
async fn path_traversal_is_blocked() {
    let (addr, _tx) = start_plain(false).await;
    let client = reqwest::Client::new();

    // Raw HTTP/1.1 requests keep dot segments and encodings intact; the
    // server must reject them (reqwest would normalize before the server
    // ever sees the raw path, so we always use raw sockets here).
    let raw_paths = [
        "/../etc/passwd",
        "/static/../../etc/passwd",
        "/a/../b/..",
        "/%2e%2e/etc/passwd",
        "/static/..%2fetc/passwd",
    ];
    for raw_path in raw_paths {
        let mut stream = tokio::net::TcpStream::connect(addr).await.expect("connect");
        use tokio::io::AsyncWriteExt;
        let req = format!("GET {raw_path} HTTP/1.1\r\nHost: test\r\nConnection: close\r\n\r\n");
        stream.write_all(req.as_bytes()).await.expect("write");
        use tokio::io::AsyncReadExt;
        let mut buf = Vec::new();
        let _ = stream.read_to_end(&mut buf).await;
        let head = String::from_utf8_lossy(&buf);
        assert!(
            head.starts_with("HTTP/1.1 404"),
            "raw traversal must be blocked: {raw_path} -> {head}"
        );
    }

    // The document root itself is still reachable.
    let ok = client
        .get(format!("http://{addr}/static/hello.txt"))
        .send()
        .await
        .expect("request");
    assert_eq!(ok.status(), 200);
}

#[tokio::test]
async fn front_controller_receives_original_uri() {
    let (addr, _tx) = start_plain(false).await;
    let client = reqwest::Client::new();

    let resp = client
        .get(format!("http://{addr}/some/pretty/route?x=1"))
        .send()
        .await
        .expect("request");
    assert_eq!(resp.status(), 200);
    let json: serde_json::Value = resp.json().await.expect("json");
    assert_eq!(json["script"], "/index.php");
    assert_eq!(json["uri"], "/some/pretty/route?x=1");
}

#[tokio::test]
async fn gzip_compression() {
    let (addr, _tx) = start_plain(false).await;
    let client = reqwest::Client::new();

    let resp = client
        .get(format!("http://{addr}/big.php"))
        .header("accept-encoding", "gzip")
        .send()
        .await
        .expect("request");
    assert_eq!(resp.status(), 200);
    assert_eq!(resp.headers().get("content-encoding").unwrap(), "gzip");

    let raw = resp.bytes().await.expect("body");
    let mut dec = flate2::read::GzDecoder::new(&raw[..]);
    use std::io::Read;
    let mut text = String::new();
    dec.read_to_string(&mut text).expect("inflate");
    assert!(text.contains("rphp benchmark line 199"));
}

#[tokio::test]
async fn brotli_compression() {
    let (addr, _tx) = start_plain(false).await;
    let client = reqwest::Client::new();

    let resp = client
        .get(format!("http://{addr}/big.php"))
        .header("accept-encoding", "br")
        .send()
        .await
        .expect("request");
    assert_eq!(resp.status(), 200);
    assert_eq!(resp.headers().get("content-encoding").unwrap(), "br");

    let raw = resp.bytes().await.expect("body");
    let mut dec = brotli::Decompressor::new(&raw[..], 4096);
    use std::io::Read;
    let mut text = String::new();
    dec.read_to_string(&mut text).expect("inflate");
    assert!(text.contains("rphp benchmark line 199"));
}

#[tokio::test]
async fn response_cache_hit_after_miss() {
    let (addr, _tx) = start_plain(true).await;
    let client = reqwest::Client::new();

    let miss = client
        .get(format!("http://{addr}/echo.php?a=1"))
        .send()
        .await
        .expect("request");
    assert_eq!(miss.status(), 200);
    assert_eq!(miss.headers().get("x-rphp-cache").unwrap(), "MISS");
    let _ = miss.text().await.expect("body");

    let hit = client
        .get(format!("http://{addr}/echo.php?a=1"))
        .send()
        .await
        .expect("request");
    assert_eq!(hit.status(), 200);
    assert_eq!(hit.headers().get("x-rphp-cache").unwrap(), "HIT");
    let json: serde_json::Value = hit.json().await.expect("json");
    assert_eq!(json["get"]["a"], "1");
}

/// Generate a self-signed certificate for TLS tests.
fn self_signed() -> TlsConfig {
    let certified =
        rcgen::generate_simple_self_signed(vec!["localhost".to_string()]).expect("rcgen");
    TlsConfig {
        cert_der: certified.cert.der().to_vec(),
        key_der: certified.key_pair.serialize_der(),
    }
}

#[tokio::test]
async fn http2_over_tls() {
    let listener = TcpListener::bind("127.0.0.1:0").await.expect("bind");
    let addr = listener.local_addr().expect("addr");
    let cfg = config(false);
    let pool = pool();
    let tls = self_signed();
    let (_tx, rx) = tokio::sync::oneshot::channel::<()>();
    tokio::spawn(async move {
        let _ = serve_tls_with_listener(listener, pool, cfg, tls, async move {
            let _ = rx.await;
        })
        .await;
    });

    let client = reqwest::Client::builder()
        .use_rustls_tls()
        .danger_accept_invalid_certs(true)
        .build()
        .expect("client");

    let resp = client
        .get(format!("https://{addr}/echo.php?h2=1"))
        .send()
        .await
        .expect("request");
    assert_eq!(resp.status(), 200);
    assert_eq!(
        resp.version(),
        reqwest::Version::HTTP_2,
        "HTTP/2 must be negotiated"
    );
    let json: serde_json::Value = resp.json().await.expect("json");
    assert_eq!(json["get"]["h2"], "1");
}

#[tokio::test]
async fn static_dir_serves_assets_outside_docroot_lookup() {
    let listener = TcpListener::bind("127.0.0.1:0").await.expect("bind");
    let addr = listener.local_addr().expect("addr");
    let cfg = Arc::new(HttpConfig {
        static_dir: Some(PathBuf::from("static")),
        ..(*config(false)).clone()
    });
    let pool = pool();
    let (_tx, rx) = tokio::sync::oneshot::channel::<()>();
    tokio::spawn(async move {
        let _ = serve_with_listener(listener, pool, cfg, async move {
            let _ = rx.await;
        })
        .await;
    });

    let client = reqwest::Client::new();

    // hello.txt lives only under static/; static_dir makes it servable at /.
    let resp = client
        .get(format!("http://{addr}/hello.txt"))
        .send()
        .await
        .expect("request");
    assert_eq!(resp.status(), 200);
    assert_eq!(resp.headers().get("content-type").unwrap(), "text/plain");
    assert_eq!(resp.text().await.expect("body"), "hello static\n");

    // A docroot file still wins when present in both places.
    let index = client
        .get(format!("http://{addr}/index.php"))
        .send()
        .await
        .expect("request");
    assert_eq!(index.status(), 200);
}
