//! Memory soak test: sustained load on a worker-mode pool with recycling.
//!
//! By default this runs for 10 minutes and asserts that process RSS growth
//! stays below a threshold. It is `#[ignore]`d; run explicitly with:
//!
//! ```text
//! RPHP_SOAK_SECONDS=600 RPHP_SOAK_MAX_GROWTH_MB=256 \
//!   cargo test -p rphp-core --test soak --release -- --ignored --nocapture
//! ```

use rphp_core::{Pool, PoolConfig, PoolError};
use rphp_php::{PhpRequest, PhpRuntime};
use std::path::PathBuf;
use std::sync::Arc;
use std::sync::OnceLock;
use std::time::{Duration, Instant};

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

/// Resident set size in bytes from /proc/self/statm (field 2, pages).
fn rss_bytes() -> u64 {
    let statm = std::fs::read_to_string("/proc/self/statm").unwrap_or_default();
    let rss_pages: u64 = statm
        .split_whitespace()
        .nth(1)
        .and_then(|v| v.parse().ok())
        .unwrap_or(0);
    rss_pages * 4096
}

fn env_u64(name: &str, default: u64) -> u64 {
    std::env::var(name)
        .ok()
        .and_then(|v| v.parse().ok())
        .unwrap_or(default)
}

async fn run_soak(seconds: u64, max_growth_mb: u64) {
    let pool = Arc::new(Pool::start(
        PoolConfig {
            workers: 2,
            max_queue: 512,
            request_timeout: Duration::from_secs(30),
            max_requests_per_worker: 2_000,
            worker_script: Some(PathBuf::from(concat!(
                env!("CARGO_MANIFEST_DIR"),
                "/../../php/worker.php"
            ))),
            ..Default::default()
        },
        runtime_arc(),
    ));
    let script = fixtures().join("echo.php");

    let deadline = Instant::now() + Duration::from_secs(seconds);
    let mut total = 0u64;
    let mut errors = 0u64;
    let mut batch = 0u64;
    let mut rss_at_start = 0u64;
    let mut rss_max = 0u64;

    while Instant::now() < deadline {
        let mut tasks = Vec::new();
        for i in 0..64 {
            let pool = pool.clone();
            let script = script.clone();
            tasks.push(tokio::spawn(async move {
                pool.execute(req(&format!("/soak-{i}")), script.clone())
                    .await
            }));
        }
        for t in tasks {
            match t.await.expect("task join") {
                Ok(resp) => {
                    assert_eq!(resp.status, 200);
                }
                Err(PoolError::QueueFull) => {
                    errors += 1;
                }
                Err(e) => panic!("soak request failed: {e}"),
            }
        }
        total += 64;
        batch += 1;
        if batch % 8 == 0 {
            let rss = rss_bytes();
            if rss_at_start == 0 {
                rss_at_start = rss;
            }
            rss_max = rss_max.max(rss);
        }
    }

    let rss_end = rss_bytes();
    let growth = rss_end.saturating_sub(rss_at_start);
    eprintln!(
        "soak: total={total} errors={errors} rss_start={} rss_end={} rss_max={} growth_mb={:.1}",
        rss_at_start,
        rss_end,
        rss_max,
        growth as f64 / (1024.0 * 1024.0)
    );
    assert!(
        growth < max_growth_mb * 1024 * 1024,
        "memory growth {} bytes exceeds threshold {} MB",
        growth,
        max_growth_mb
    );
}

#[tokio::test]
async fn soak_smoke_short_run() {
    // A fast, always-on sanity check (10 seconds of load).
    run_soak(10, 256).await;
}

#[tokio::test]
#[ignore = "long soak; run explicitly with --ignored (default 10 minutes)"]
async fn soak_ten_minutes() {
    let seconds = env_u64("RPHP_SOAK_SECONDS", 600);
    let max_mb = env_u64("RPHP_SOAK_MAX_GROWTH_MB", 256);
    run_soak(seconds, max_mb).await;
}
