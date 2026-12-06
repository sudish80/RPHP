//! Direct (no HTTP) coverage for PhpRuntime::execute_request.

use rphp_php::{PhpRequest, PhpRuntime};
use std::path::PathBuf;
use std::sync::OnceLock;

fn fixtures() -> PathBuf {
    PathBuf::from(concat!(env!("CARGO_MANIFEST_DIR"), "/../../php/fixtures"))
        .canonicalize()
        .expect("fixtures dir")
}

fn runtime() -> &'static PhpRuntime {
    static RT: OnceLock<PhpRuntime> = OnceLock::new();
    RT.get_or_init(|| PhpRuntime::new().expect("boot"))
}

fn request() -> PhpRequest {
    PhpRequest {
        method: "GET".to_string(),
        uri: "/echo.php?a=1".to_string(),
        query_string: "a=1".to_string(),
        host: "localhost".to_string(),
        server_name: "localhost".to_string(),
        scheme: "http".to_string(),
        proto: "HTTP/1.1".to_string(),
        document_root: fixtures().to_string_lossy().into_owned(),
        script_name: "/echo.php".to_string(),
        path_translated: fixtures().join("echo.php").to_string_lossy().into_owned(),
        ..Default::default()
    }
}

#[test]
fn execute_request_runs_script_with_server_vars() {
    let out = runtime()
        .execute_request(&request(), fixtures().join("echo.php"))
        .expect("request should succeed");

    assert_eq!(out.status, 200);
    eprintln!("BODY: {}", String::from_utf8_lossy(&out.body));
    let json: serde_json::Value = serde_json::from_slice(&out.body).expect("json");
    assert_eq!(json["method"], "GET");
    assert_eq!(json["get"]["a"], "1");
    assert_eq!(json["script_name"], "/echo.php");
}

#[test]
fn execute_request_two_threads() {
    let rt = runtime();
    let mut handles = Vec::new();
    for i in 0..4 {
        let script = fixtures().join("echo.php");
        let req = request();
        handles.push(std::thread::spawn(move || {
            for _ in 0..5 {
                let out = rt
                    .execute_request(&req, &script)
                    .unwrap_or_else(|e| panic!("thread {i} request failed: {e}"));
                assert_eq!(out.status, 200);
            }
        }));
    }
    for h in handles {
        h.join().expect("worker join");
    }
}
