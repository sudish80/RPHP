//! Phase 2 acceptance tests: HTTP requests served into PHP scripts.
//!
//! Spins the real server (hyper) on an ephemeral port and drives it with
//! reqwest: form POSTs, cookies, query strings, large bodies, and 404s.

use rphp_core::{Pool, PoolConfig};
use rphp_http::{serve_with_listener, HttpConfig};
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
    RT.get_or_init(|| Arc::new(PhpRuntime::new().expect("PHP runtime must bootstrap")))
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

struct TestServer {
    addr: SocketAddr,
    _shutdown: tokio::sync::oneshot::Sender<()>,
}

async fn start_server() -> TestServer {
    let listener = TcpListener::bind("127.0.0.1:0").await.expect("bind");
    let addr = listener.local_addr().expect("addr");

    let config = Arc::new(HttpConfig {
        docroot: fixtures(),
        max_body_size: 4 * 1024 * 1024,
        front_controller: Some(std::path::PathBuf::from("index.php")),
        static_dir: None,
        cache: Default::default(),
        gzip_enabled: true,
        brotli_enabled: true,
    });
    let pool = pool();

    let (tx, rx) = tokio::sync::oneshot::channel::<()>();
    tokio::spawn(async move {
        let _ = serve_with_listener(listener, pool, config, async move {
            let _ = rx.await;
        })
        .await;
    });

    TestServer {
        addr,
        _shutdown: tx,
    }
}

impl TestServer {
    fn base(&self) -> String {
        format!("http://{}", self.addr)
    }
}

#[tokio::test]
async fn form_post_is_visible_to_php() {
    let srv = start_server().await;
    let client = reqwest::Client::new();

    let resp = client
        .post(format!("{}/echo.php?a=1&b=%20x", srv.base()))
        .form(&[("field1", "value1"), ("field2", "two words")])
        .header("cookie", "t=abc123")
        .header("x-test", "hello")
        .send()
        .await
        .expect("request");

    assert_eq!(resp.status(), 200);
    let set_cookie = resp
        .headers()
        .get_all("set-cookie")
        .iter()
        .map(|v| v.to_str().unwrap_or_default().to_string())
        .collect::<Vec<_>>();
    let json: serde_json::Value = resp.json().await.expect("json");

    assert_eq!(json["method"], "POST");
    assert_eq!(json["get"]["a"], "1");
    assert_eq!(json["get"]["b"], " x");
    assert_eq!(json["post"]["field1"], "value1");
    assert_eq!(json["post"]["field2"], "two words");
    assert_eq!(json["cookies"]["t"], "abc123");
    assert_eq!(json["http_x_test"], "hello");
    assert_eq!(json["script_name"], "/echo.php");
    assert!(json["request_uri"]
        .as_str()
        .unwrap()
        .starts_with("/echo.php"));

    assert!(
        set_cookie.iter().any(|c| c.starts_with("tc=abc123")),
        "setcookie() must surface as Set-Cookie: {set_cookie:?}"
    );
}

#[tokio::test]
async fn multipart_upload_populates_files() {
    let srv = start_server().await;
    let client = reqwest::Client::new();

    let part = reqwest::multipart::Part::bytes(b"hello file contents".to_vec())
        .file_name("data.txt")
        .mime_str("text/plain")
        .expect("mime");
    let form = reqwest::multipart::Form::new().part("f", part);

    let resp = client
        .post(format!("{}/upload.php", srv.base()))
        .multipart(form)
        .send()
        .await
        .expect("request");

    assert_eq!(resp.status(), 200);
    let json: serde_json::Value = resp.json().await.expect("json");

    assert_eq!(json["file_name"], "data.txt");
    assert_eq!(json["file_size"], 19);
    assert_eq!(json["file_content"], "hello file contents");
}

#[tokio::test]
async fn large_body_roundtrips() {
    let srv = start_server().await;
    let client = reqwest::Client::new();

    let payload: Vec<u8> = (0..1_000_000u32).map(|i| (i % 251) as u8).collect();
    let expected_md5 = md5::compute(&payload);

    let resp = client
        .post(format!("{}/echo.php", srv.base()))
        .header("content-type", "application/octet-stream")
        .body(payload)
        .send()
        .await
        .expect("request");

    assert_eq!(resp.status(), 200);
    let json: serde_json::Value = resp.json().await.expect("json");

    assert_eq!(json["input_len"], 1_000_000);
    assert_eq!(json["input_md5"], format!("{expected_md5:x}"));
}

#[tokio::test]
async fn missing_script_is_404() {
    let srv = start_server().await;
    let client = reqwest::Client::new();

    let resp = client
        .get(format!("{}/does-not-exist.php", srv.base()))
        .send()
        .await
        .expect("request");

    assert_eq!(resp.status(), 404);
}

#[tokio::test]
async fn get_query_visible_to_php() {
    let srv = start_server().await;
    let client = reqwest::Client::new();

    let resp = client
        .get(format!("{}/echo.php?name=alice&lang=rust", srv.base()))
        .send()
        .await
        .expect("request");

    assert_eq!(resp.status(), 200);
    let json: serde_json::Value = resp.json().await.expect("json");
    assert_eq!(json["method"], "GET");
    assert_eq!(json["get"]["name"], "alice");
    assert_eq!(json["get"]["lang"], "rust");
}

#[tokio::test]
async fn head_request_suppresses_body() {
    let srv = start_server().await;
    let client = reqwest::Client::new();

    let resp = client
        .head(format!("{}/echo.php", srv.base()))
        .send()
        .await
        .expect("request");

    assert_eq!(resp.status(), 200);
    let body = resp.bytes().await.expect("body");
    assert!(body.is_empty(), "HEAD must not carry a body");
}
