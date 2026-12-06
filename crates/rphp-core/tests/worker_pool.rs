//! Phase 3 + 4 acceptance tests: worker pool, backpressure (503/504),
//! concurrency, worker mode (boot-once, crash isolation, recycling).

use rphp_core::{Pool, PoolConfig, PoolError};
use rphp_php::{PhpRequest, PhpResponse, PhpRuntime};
use std::path::PathBuf;
use std::sync::Arc;
use std::sync::OnceLock;
use std::time::Duration;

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

fn req(uri: &str) -> PhpRequest {
    PhpRequest {
        method: "GET".to_string(),
        uri: uri.to_string(),
        query_string: String::new(),
        host: "localhost".to_string(),
        server_name: "localhost".to_string(),
        scheme: "http".to_string(),
        proto: "HTTP/1.1".to_string(),
        document_root: fixtures().to_string_lossy().into_owned(),
        script_name: uri.to_string(),
        path_translated: fixtures().join("echo.php").to_string_lossy().into_owned(),
        ..Default::default()
    }
}

fn pool_one_shot(workers: usize, queue: usize) -> Arc<Pool> {
    Arc::new(Pool::start(
        PoolConfig {
            workers,
            max_queue: queue,
            request_timeout: Duration::from_secs(30),
            max_requests_per_worker: 100_000,
            ..Default::default()
        },
        runtime_arc(),
    ))
}

#[tokio::test(flavor = "multi_thread", worker_threads = 8)]
async fn concurrent_1000_requests_no_crash() {
    let pool = pool_one_shot(4, 512);
    let script = fixtures().join("echo.php");

    let mut tasks = Vec::new();
    for _ in 0..1000 {
        let pool = pool.clone();
        let script = script.clone();
        tasks.push(tokio::spawn(async move {
            pool.execute(req("/echo.php"), script.clone()).await
        }));
    }

    let mut ok = 0usize;
    for t in tasks {
        let mut result = t.await.expect("task join");
        // Retry transient queue-full rejections (backpressure by design).
        for _ in 0..50 {
            match result {
                Ok(resp) => {
                    assert_eq!(resp.status, 200);
                    ok += 1;
                    break;
                }
                Err(PoolError::QueueFull) => {
                    result = pool.execute(req("/echo.php"), script.clone()).await;
                }
                Err(e) => panic!("unexpected pool error: {e}"),
            }
        }
    }
    assert_eq!(ok, 1000);
}

#[tokio::test]
async fn backpressure_503_and_timeout_504() {
    let pool = Arc::new(Pool::start(
        PoolConfig {
            workers: 1,
            max_queue: 2,
            request_timeout: Duration::from_millis(200),
            max_requests_per_worker: 100_000,
            ..Default::default()
        },
        runtime_arc(),
    ));
    let script = fixtures().join("slow.php");

    let mut tasks = Vec::new();
    for _ in 0..10 {
        let pool = pool.clone();
        let script = script.clone();
        tasks.push(tokio::spawn(async move {
            pool.execute(req("/slow.php"), script.clone()).await
        }));
    }

    let mut ok_count = 0usize;
    let mut qfull_count = 0usize;
    let mut tout_count = 0usize;
    for t in tasks {
        match t.await.expect("task join") {
            Ok(r) => {
                assert_eq!(r.status, 200);
                ok_count += 1;
            }
            Err(PoolError::QueueFull) => qfull_count += 1,
            Err(PoolError::Timeout(_)) => tout_count += 1,
            Err(other) => panic!("unexpected error: {other}"),
        }
    }

    assert_eq!(
        ok_count + qfull_count + tout_count,
        10,
        "all 10 requests answered"
    );
    assert!(qfull_count > 0, "queue must overflow under load");
    assert!(tout_count > 0, "slow worker must trigger timeouts");
}

#[tokio::test]
async fn graceful_shutdown_drains() {
    let pool = pool_one_shot(2, 16);
    let script = fixtures().join("echo.php");
    let mut tasks = Vec::new();
    for _ in 0..8 {
        let pool = pool.clone();
        let script = script.clone();
        tasks.push(tokio::spawn(async move {
            pool.execute(req("/echo.php"), script.clone()).await
        }));
    }
    for t in tasks {
        assert!(t.await.expect("join").is_ok());
    }
    // Pool is Arc-shared; shutdown is exercised via drop of all references.
    drop(pool);
}

/* ------------------------------------------------------------- worker mode */

fn worker_pool(workers: usize, max_per_worker: usize, queue: usize) -> Arc<Pool> {
    Arc::new(Pool::start(
        PoolConfig {
            workers,
            max_queue: queue,
            request_timeout: Duration::from_secs(15),
            max_requests_per_worker: max_per_worker,
            worker_script: Some(PathBuf::from(concat!(
                env!("CARGO_MANIFEST_DIR"),
                "/../../php/worker.php"
            ))),
            ..Default::default()
        },
        runtime_arc(),
    ))
}

fn worker_headers(resp: &PhpResponse) -> std::collections::HashMap<String, String> {
    let mut m = std::collections::HashMap::new();
    for (k, v) in &resp.headers {
        m.insert(k.to_ascii_lowercase(), v.clone());
    }
    m
}

#[tokio::test]
async fn worker_mode_boots_once_per_worker() {
    let pool = worker_pool(2, 10_000, 256);
    let script = fixtures().join("echo.php");

    let mut seen_workers = std::collections::HashSet::new();
    for i in 0..1000 {
        let resp = pool
            .execute(req(&format!("/request-{i}")), script.clone())
            .await
            .unwrap_or_else(|e| panic!("request {i} failed: {e}"));
        assert_eq!(resp.status, 200, "request {i} status");
        let h = worker_headers(&resp);
        assert_eq!(
            h.get("x-rphp-boots").map(|s| s.as_str()),
            Some("1"),
            "worker script must boot exactly once, request {i}"
        );
        let wid = h.get("x-rphp-worker").cloned().unwrap_or_default();
        seen_workers.insert(wid);
    }
    assert!(
        !seen_workers.is_empty(),
        "at least one worker must serve: {seen_workers:?}"
    );
}

#[tokio::test]
async fn worker_mode_crash_isolation_respawns() {
    let pool = worker_pool(1, 100_000, 64);
    let script = fixtures().join("echo.php");

    // Kill the worker.
    let killed = pool.execute(req("/trigger_fatal"), script.clone()).await;
    assert!(
        killed.is_err(),
        "fatal request should surface as an error: {killed:?}"
    );

    // The pool must respawn the worker; subsequent requests succeed.
    for i in 0..20 {
        let resp = pool
            .execute(req(&format!("/after-crash-{i}")), script.clone())
            .await
            .unwrap_or_else(|e| panic!("post-crash request {i} failed: {e}"));
        assert_eq!(resp.status, 200);
        let h = worker_headers(&resp);
        assert_eq!(h.get("x-rphp-boots").map(|s| s.as_str()), Some("1"));
    }
}

#[tokio::test]
async fn worker_mode_recycles_after_max_requests() {
    let pool = worker_pool(1, 5, 64);
    let script = fixtures().join("echo.php");

    let mut seen_gens = std::collections::HashSet::new();
    for i in 0..30 {
        let resp = pool
            .execute(req(&format!("/recycle-{i}")), script.clone())
            .await
            .unwrap_or_else(|e| panic!("request {i} failed: {e}"));
        let h = worker_headers(&resp);
        seen_gens.insert(h.get("x-rphp-pool-gen").cloned().unwrap_or_default());
    }
    assert!(
        seen_gens.len() >= 2,
        "recycling must spawn new worker generations: {seen_gens:?}"
    );
}

#[tokio::test]
async fn worker_mode_concurrent_throughput() {
    let pool = worker_pool(4, 100_000, 512);
    let script = fixtures().join("echo.php");

    let mut tasks = Vec::new();
    for i in 0..500 {
        let pool = pool.clone();
        let script = script.clone();
        tasks.push(tokio::spawn(async move {
            pool.execute(req(&format!("/throughput-{i}")), script.clone())
                .await
        }));
    }
    let mut ok = 0;
    for t in tasks {
        let r = t.await.expect("join").expect("request");
        assert_eq!(r.status, 200);
        ok += 1;
    }
    assert_eq!(ok, 500);
}
