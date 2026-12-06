//! The bounded worker pool.
//!
//! Two modes:
//! - **One-shot** (`worker_script: None`): every request runs a PHP file from
//!   scratch.
//! - **Worker mode** (`worker_script: Some(..)`): each worker boots the given
//!   script once (e.g. `worker.php`) and then serves many requests over a
//!   per-worker socket-pair protocol (JSON lines). When a worker dies (fatal
//!   error), is recycled after `max_requests_per_worker`, or times out, it is
//!   respawned with a fresh interpreter session.

use crossbeam_channel::{bounded, Receiver, Sender, TrySendError};
use rphp_php::{PhpError, PhpRequest, PhpResponse, PhpRuntime};
use std::io::{self, Read, Write};
use std::os::unix::io::AsRawFd;
use std::os::unix::net::{UnixListener, UnixStream};
use std::path::PathBuf;
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::Arc;
use std::thread::JoinHandle;
use std::time::{Duration, Instant};
use thiserror::Error;
use tokio::sync::oneshot;
use tracing::{debug, info, warn};

/// Pool parameters.
#[derive(Debug, Clone)]
pub struct PoolConfig {
    /// Number of worker threads (each owns one PHP interpreter session).
    pub workers: usize,
    /// Bounded queue capacity between the server and the workers.
    pub max_queue: usize,
    /// Deadline for a request from submission to response (queue + execution).
    pub request_timeout: Duration,
    /// Maximum requests served by a worker before it is recycled (respawned).
    pub max_requests_per_worker: usize,
    /// Maximum accepted request body size (bytes); enforced by the HTTP layer.
    pub max_body_size: usize,
    /// When set, workers boot this script once and serve requests through it
    /// (worker mode). When `None`, every request runs a fresh script.
    pub worker_script: Option<PathBuf>,
    /// Soft per-worker memory ceiling (MiB). In worker mode a worker exceeding
    /// it is recycled (respawned with a fresh interpreter); in one-shot mode
    /// it is retired. `None` disables the limit.
    pub max_worker_memory_mb: Option<usize>,
}

impl Default for PoolConfig {
    fn default() -> Self {
        Self {
            workers: 4,
            max_queue: 1024,
            request_timeout: Duration::from_secs(30),
            max_requests_per_worker: 10_000,
            max_body_size: 10 * 1024 * 1024,
            worker_script: None,
            max_worker_memory_mb: None,
        }
    }
}

/// Current resident set size of this process in MiB, read from
/// `/proc/self/status` (Linux). Returns `None` when unavailable.
fn current_rss_mb() -> Option<u64> {
    let status = std::fs::read_to_string("/proc/self/status").ok()?;
    for line in status.lines() {
        if let Some(rest) = line.strip_prefix("VmRSS:") {
            let kb: u64 = rest.trim().trim_end_matches(" kB").trim().parse().ok()?;
            return Some(kb / 1024);
        }
    }
    None
}

/// Whether the worker's current RSS has exceeded `max_worker_memory_mb`.
fn over_memory_limit(cfg: &PoolConfig) -> bool {
    match cfg.max_worker_memory_mb {
        None => false,
        Some(max_mb) => current_rss_mb().is_some_and(|rss| rss > max_mb as u64),
    }
}

/// Errors reported by the pool.
#[derive(Debug, Error)]
pub enum PoolError {
    /// The queue is full: reject with 503.
    #[error("worker queue is full")]
    QueueFull,

    /// The request ran over the configured timeout: reject with 504.
    #[error("request timed out after {0:?}")]
    Timeout(Duration),

    /// The worker failed to execute the script.
    #[error("worker error: {0}")]
    Worker(String),

    /// The requested script does not exist: map to 404.
    #[error("script not found: {0}")]
    NotFound(String),

    /// The pool is shutting down.
    #[error("pool is shutting down")]
    ShuttingDown,
}

type JobReply = Result<PhpResponse, PoolError>;

struct Job {
    id: u64,
    req: PhpRequest,
    script: PathBuf,
    reply: oneshot::Sender<JobReply>,
}

/// A pool of PHP worker threads.
pub struct Pool {
    tx: Option<Sender<Job>>,
    handles: Vec<JoinHandle<()>>,
    cfg: PoolConfig,
}

static NEXT_JOB_ID: AtomicU64 = AtomicU64::new(1);

impl Pool {
    /// Start `cfg.workers` worker threads sharing one booted ZTS runtime.
    pub fn start(cfg: PoolConfig, runtime: Arc<PhpRuntime>) -> Self {
        let (tx, rx) = bounded::<Job>(cfg.max_queue.max(1));
        let mut handles = Vec::with_capacity(cfg.workers);
        for i in 0..cfg.workers {
            let rx = rx.clone();
            let rt = runtime.clone();
            let c = cfg.clone();
            let h = std::thread::Builder::new()
                .name(format!("rphp-worker-{i}"))
                .spawn(move || worker_entry(i, rx, rt, c))
                .expect("failed to spawn worker thread");
            handles.push(h);
        }
        Self {
            tx: Some(tx),
            handles,
            cfg,
        }
    }

    /// Submit a request and await its response.
    ///
    /// Returns [`PoolError::QueueFull`] immediately when the queue is full
    /// (503) and [`PoolError::Timeout`] when `request_timeout` elapses before
    /// a worker answers (504).
    pub async fn execute(
        &self,
        req: PhpRequest,
        script: PathBuf,
    ) -> Result<PhpResponse, PoolError> {
        let tx = self.tx.as_ref().ok_or(PoolError::ShuttingDown)?;
        let (reply_tx, reply_rx) = oneshot::channel();
        let id = NEXT_JOB_ID.fetch_add(1, Ordering::Relaxed);
        let job = Job {
            id,
            req,
            script,
            reply: reply_tx,
        };

        tx.try_send(job).map_err(|e| match e {
            TrySendError::Full(_) => PoolError::QueueFull,
            TrySendError::Disconnected(_) => PoolError::ShuttingDown,
        })?;

        match tokio::time::timeout(self.cfg.request_timeout, reply_rx).await {
            Ok(Ok(res)) => res,
            Ok(Err(_)) => Err(PoolError::Worker("response channel closed".to_string())),
            Err(_) => {
                warn!(
                    job = id,
                    timeout_ms = self.cfg.request_timeout.as_millis(),
                    "request timed out"
                );
                Err(PoolError::Timeout(self.cfg.request_timeout))
            }
        }
    }

    /// Number of workers.
    pub fn worker_count(&self) -> usize {
        self.handles.len()
    }

    /// Graceful shutdown: stop accepting jobs, drain the queue and finish
    /// in-flight work, then join all workers.
    pub fn shutdown(mut self) {
        info!("pool shutdown: draining {} workers", self.handles.len());
        drop(self.tx.take());
        for h in self.handles.drain(..) {
            match h.join() {
                Ok(()) => {}
                Err(_) => warn!("worker thread panicked during shutdown"),
            }
        }
        info!("pool shutdown complete");
    }
}

fn worker_entry(id: usize, rx: Receiver<Job>, runtime: Arc<PhpRuntime>, cfg: PoolConfig) {
    if let Some(script) = cfg.worker_script.clone() {
        worker_loop_mode(id, rx, runtime, cfg, script);
    } else {
        worker_loop(id, rx, runtime, cfg);
    }
}

/* ------------------------------------------------------------- one-shot mode */

fn worker_loop(id: usize, rx: Receiver<Job>, runtime: Arc<PhpRuntime>, cfg: PoolConfig) {
    let mut served: usize = 0;
    debug!(worker = id, "worker started (one-shot)");

    while let Ok(job) = rx.recv() {
        let started = Instant::now();
        let result = match runtime.execute_request(&job.req, &job.script) {
            Ok(r) => Ok(r),
            Err(PhpError::NotFound(msg)) => Err(PoolError::NotFound(msg)),
            Err(PhpError::Fatal(msg)) => Err(PoolError::Worker(msg)),
            Err(e) => Err(PoolError::Worker(e.to_string())),
        };
        let _ = job.reply.send(result);

        served += 1;
        debug!(
            worker = id,
            job = job.id,
            elapsed_ms = started.elapsed().as_millis(),
            served,
            "job complete"
        );

        if over_memory_limit(&cfg) {
            warn!(worker = id, "worker exceeded memory limit; retiring");
            break;
        }
    }

    info!(worker = id, served, "worker exiting");
}

/* ----------------------------------------------------------------- worker mode */

const MAX_WORKER_RESPAWNS: usize = 32;

fn worker_loop_mode(
    id: usize,
    rx: Receiver<Job>,
    runtime: Arc<PhpRuntime>,
    cfg: PoolConfig,
    script: PathBuf,
) {
    let mut respawns = 0usize;
    let mut total_served = 0usize;

    loop {
        // A generation = one boot of the worker script plus the requests it
        // serves. It ends on fatal errors, recycling (max_requests), a
        // timeout, or when the pool is shutting down.
        let outcome = worker_generation(id, respawns, &rx, &runtime, &cfg, script.as_path());

        match outcome {
            GenerationOutcome::Shutdown => break,
            GenerationOutcome::Recycle => {
                total_served += 1;
                if respawns >= MAX_WORKER_RESPAWNS {
                    warn!(worker = id, "worker exceeded respawn limit");
                    break;
                }
                respawns += 1;
                debug!(worker = id, respawns, "worker recycled");
            }
            GenerationOutcome::Fatal(msg) => {
                total_served += 1;
                warn!(worker = id, error = %msg, "worker died fatally; respawning");
                if respawns >= MAX_WORKER_RESPAWNS {
                    warn!(worker = id, "worker exceeded respawn limit");
                    break;
                }
                respawns += 1;
            }
        }
    }

    info!(
        worker = id,
        respawns, total_served, "worker exiting (worker mode)"
    );
}

#[derive(Debug)]
enum GenerationOutcome {
    Shutdown,
    Recycle,
    Fatal(String),
}

struct GenerationIo {
    /// Request socket (Rust -> PHP).
    req_w: UnixStream,
    /// Response socket (PHP -> Rust).
    resp_r: UnixStream,
    /// The Unix socket path handed to PHP via argv.
    sock_path: String,
}

fn worker_generation(
    id: usize,
    gen: usize,
    rx: &Receiver<Job>,
    runtime: &Arc<PhpRuntime>,
    cfg: &PoolConfig,
    script: &std::path::Path,
) -> GenerationOutcome {
    let script_owned = script.to_path_buf();
    // A per-generation Unix socket; PHP connects to it and then serves both
    // directions over the single duplex connection.
    let sock_path = format!(
        "/tmp/rphp-w-{}-{}-{}.sock",
        std::process::id(),
        id,
        Instant::now().elapsed().as_nanos() % 100_000
    );
    let listener = match UnixListener::bind(&sock_path) {
        Ok(l) => l,
        Err(e) => return GenerationOutcome::Fatal(format!("bind unix sock: {e}")),
    };
    let (req_dummy, _resp_dummy) = match UnixStream::pair() {
        Ok(p) => p,
        Err(e) => return GenerationOutcome::Fatal(format!("sock pair: {e}")),
    };
    let (_, resp_dummy) = match UnixStream::pair() {
        Ok(p) => p,
        Err(e) => return GenerationOutcome::Fatal(format!("sock pair: {e}")),
    };
    let mut io = GenerationIo {
        req_w: req_dummy,
        resp_r: resp_dummy,
        sock_path: sock_path.clone(),
    };
    let _ = listener;

    // Spawn the interpreter thread: it boots the worker script once and then
    // blocks inside PHP reading requests from its fds.
    let rt = runtime.clone();
    let script = script_owned;
    let interpreter = match std::thread::Builder::new()
        .name(format!("rphp-interpreter-{id}"))
        .spawn(move || {
            use std::ffi::CString;
            let argv = vec![
                CString::new(script.to_string_lossy().into_owned()).expect("script cstring"),
                CString::new(sock_path.clone()).expect("sock cstring"),
            ];
            rt.execute_file_with_argv(&script, &argv)
        }) {
        Ok(h) => h,
        Err(e) => return GenerationOutcome::Fatal(format!("spawn interpreter: {e}")),
    };

    let mut reader = LineReader::new();
    let mut served: usize = 0;

    // Accept the worker's connection (PHP stream_socket_client). Bounded by a
    // deadline: if the interpreter dies before connecting, accept() would
    // otherwise block forever and strand this worker thread.
    let conn = {
        const BOOT_ACCEPT_TIMEOUT: Duration = Duration::from_secs(10);
        let _ = listener.set_nonblocking(true);
        let deadline = Instant::now() + BOOT_ACCEPT_TIMEOUT;
        let mut accepted: Option<UnixStream> = None;
        while Instant::now() < deadline {
            match listener.accept() {
                Ok((stream, _)) => {
                    accepted = Some(stream);
                    break;
                }
                Err(e) if e.kind() == io::ErrorKind::WouldBlock => {
                    if interpreter.is_finished() {
                        break;
                    }
                    std::thread::sleep(Duration::from_millis(25));
                }
                Err(e) => {
                    let _ = interpreter.join();
                    return GenerationOutcome::Fatal(format!("accept unix sock: {e}"));
                }
            }
        }
        match accepted {
            Some(s) => s,
            None => {
                let reason = if interpreter.is_finished() {
                    "worker exited before connecting".to_string()
                } else {
                    "worker did not connect in time".to_string()
                };
                let _ = interpreter.join();
                return GenerationOutcome::Fatal(reason);
            }
        }
    };
    io.req_w = match conn.try_clone() {
        Ok(c) => c,
        Err(e) => {
            let _ = interpreter.join();
            return GenerationOutcome::Fatal(format!("clone conn: {e}"));
        }
    };
    io.resp_r = conn;
    drop(listener);
    let _ = std::fs::remove_file(&io.sock_path);

    // Wait for the worker's READY banner (validates the protocol early).
    match read_line_timeout(&mut reader, &mut io.resp_r, Duration::from_secs(5)) {
        Ok(Some(_line)) => {}
        Ok(None) => {
            let _ = io.resp_r.shutdown(std::net::Shutdown::Both);
            let _ = interpreter.join();
            return GenerationOutcome::Fatal("worker did not report READY".to_string());
        }
        Err(e) => {
            eprintln!("[gen] READY error: {e}");
            let _ = io.resp_r.shutdown(std::net::Shutdown::Both);
            let _ = interpreter.join();
            return GenerationOutcome::Fatal(format!("worker READY error: {e}"));
        }
    }

    loop {
        let job = match rx.recv() {
            Ok(job) => job,
            Err(_) => {
                // Sender dropped: pool is shutting down. Stop the interpreter.
                let _ = io.resp_r.shutdown(std::net::Shutdown::Both);
                let _ = io.resp_r.shutdown(std::net::Shutdown::Both);
                let _ = interpreter.join();
                return GenerationOutcome::Shutdown;
            }
        };

        let started = Instant::now();

        // Serialize the request as one JSON line.
        let line = match serde_json::to_string(&job.req) {
            Ok(l) => l,
            Err(e) => {
                let _ = job
                    .reply
                    .send(Err(PoolError::Worker(format!("serialize: {e}"))));
                continue;
            }
        };
        if let Err(e) = writeln!(io.req_w, "{line}") {
            let _ = job
                .reply
                .send(Err(PoolError::Worker(format!("write req: {e}"))));
            let _ = io.resp_r.shutdown(std::net::Shutdown::Both);
            let _ = interpreter.join();
            return GenerationOutcome::Fatal(format!("write req: {e}"));
        }
        if let Err(e) = io.req_w.flush() {
            let _ = job
                .reply
                .send(Err(PoolError::Worker(format!("flush req: {e}"))));
            continue;
        }

        // Wait for the response line, honoring the request timeout.
        match read_line_timeout(&mut reader, &mut io.resp_r, cfg.request_timeout) {
            Ok(Some(line)) => {
                let resp = match serde_json::from_str::<serde_json::Value>(&line) {
                    Ok(v) => v,
                    Err(e) => {
                        let _ = job
                            .reply
                            .send(Err(PoolError::Worker(format!("bad response JSON: {e}"))));
                        continue;
                    }
                };
                let status = resp.get("status").and_then(|s| s.as_u64()).unwrap_or(500) as u16;
                let body = resp
                    .get("body")
                    .and_then(|b| b.as_str())
                    .unwrap_or("")
                    .as_bytes()
                    .to_vec();
                let mut headers = Vec::new();
                if let Some(h) = resp.get("headers").and_then(|h| h.as_object()) {
                    for (k, v) in h {
                        if let Some(vs) = v.as_str() {
                            headers.push((k.clone(), vs.to_string()));
                        }
                    }
                }
                headers.push(("x-rphp-pool-gen".to_string(), gen.to_string()));
                let _ = job.reply.send(Ok(PhpResponse {
                    status,
                    headers,
                    body,
                }));
            }
            Ok(None) => {
                let _ = job.reply.send(Err(PoolError::Timeout(cfg.request_timeout)));
                let _ = io.resp_r.shutdown(std::net::Shutdown::Both);
                let _ = io.resp_r.shutdown(std::net::Shutdown::Both);
                let _ = interpreter.join();
                return GenerationOutcome::Fatal("worker timed out".to_string());
            }
            Err(e) => {
                let _ = job
                    .reply
                    .send(Err(PoolError::Worker(format!("read resp: {e}"))));
                let _ = io.resp_r.shutdown(std::net::Shutdown::Both);
                let _ = interpreter.join();
                return GenerationOutcome::Fatal(format!("read resp: {e}"));
            }
        }

        served += 1;
        debug!(
            worker = id,
            job = job.id,
            elapsed_ms = started.elapsed().as_millis(),
            served,
            "worker-mode job complete"
        );

        // Recycling: bounded interpreter lifetime keeps memory growth in check.
        if served >= cfg.max_requests_per_worker {
            let _ = io.resp_r.shutdown(std::net::Shutdown::Both);
            let _ = io.resp_r.shutdown(std::net::Shutdown::Both);
            let _ = interpreter.join();
            return GenerationOutcome::Recycle;
        }

        // Recycling on memory pressure: the ZTS runtime shares one process,
        // so the RSS check is process-wide; exceeding it recycles every
        // worker generation as each finishes its current request.
        if over_memory_limit(cfg) {
            let _ = io.resp_r.shutdown(std::net::Shutdown::Both);
            let _ = io.resp_r.shutdown(std::net::Shutdown::Both);
            let _ = interpreter.join();
            return GenerationOutcome::Recycle;
        }

        // Check whether the interpreter died (job response read succeeded but
        // the script may have exited after responding). Peek by attempting a
        // non-blocking EOF check is complex; instead rely on the next write
        // failing. If the interpreter finished cleanly (EOF), the next request
        // write will error and we respawn.
        if interpreter.is_finished() {
            let _ = io.resp_r.shutdown(std::net::Shutdown::Both);
            let _ = io.resp_r.shutdown(std::net::Shutdown::Both);
            let _ = interpreter.join();
            return GenerationOutcome::Fatal("interpreter exited unexpectedly".to_string());
        }
    }
}

/// Buffered line reader over a UnixStream.
struct LineReader {
    buf: Vec<u8>,
}

impl LineReader {
    fn new() -> Self {
        Self { buf: Vec::new() }
    }
}

/// Read one LF-terminated line from `stream`, waiting up to `timeout`.
/// `Ok(None)` means the deadline elapsed without a full line.
fn read_line_timeout(
    reader: &mut LineReader,
    stream: &mut UnixStream,
    timeout: Duration,
) -> io::Result<Option<String>> {
    let deadline = Instant::now() + timeout;
    let fd = stream.as_raw_fd();

    loop {
        if let Some(pos) = reader.buf.iter().position(|&b| b == b'\n') {
            let line: Vec<u8> = reader.buf.drain(..=pos).collect();
            let line = line[..line.len() - 1].to_vec();
            return Ok(Some(String::from_utf8_lossy(&line).into_owned()));
        }

        let now = Instant::now();
        if now >= deadline {
            return Ok(None);
        }
        let remain = deadline.saturating_duration_since(now);
        let mut pfd = libc::pollfd {
            fd,
            events: libc::POLLIN,
            revents: 0,
        };
        let rc =
            unsafe { libc::poll(&mut pfd, 1, remain.as_millis().min(i32::MAX as u128) as i32) };
        if rc < 0 {
            return Err(io::Error::last_os_error());
        }
        if rc == 0 {
            return Ok(None);
        }
        if pfd.revents & (libc::POLLHUP | libc::POLLERR | libc::POLLNVAL) != 0 {
            // EOF: drain whatever remains and report closure.
            if reader.buf.is_empty() {
                return Err(io::Error::new(
                    io::ErrorKind::UnexpectedEof,
                    "worker closed response pipe",
                ));
            }
            let line: Vec<u8> = std::mem::take(&mut reader.buf);
            return Ok(Some(String::from_utf8_lossy(&line).into_owned()));
        }

        let mut chunk = [0u8; 4096];
        let n = stream.read(&mut chunk)?;
        if n == 0 {
            return Err(io::Error::new(
                io::ErrorKind::UnexpectedEof,
                "worker closed response pipe",
            ));
        }
        reader.buf.extend_from_slice(&chunk[..n]);
    }
}

#[cfg(test)]
mod memory_limit_tests {
    use super::*;

    #[test]
    fn current_rss_mb_is_sane_on_linux() {
        let rss = current_rss_mb().expect("/proc/self/status must be readable on Linux");
        assert!(rss > 0, "rss must be positive, got {rss}");
        assert!(rss < 64 * 1024, "rss implausibly large: {rss} MiB");
    }

    #[test]
    fn over_memory_limit_is_false_when_disabled() {
        let cfg = PoolConfig::default();
        assert!(cfg.max_worker_memory_mb.is_none());
        assert!(!over_memory_limit(&cfg));
    }

    #[test]
    fn over_memory_limit_fires_below_current_rss() {
        let rss = current_rss_mb().unwrap_or(1);
        let cfg = PoolConfig {
            max_worker_memory_mb: Some(rss.saturating_sub(1).max(1) as usize),
            ..Default::default()
        };
        assert!(over_memory_limit(&cfg));
    }
}
