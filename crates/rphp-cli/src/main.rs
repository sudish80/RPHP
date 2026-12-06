//! rphp-cli: the `rphp` binary (`rphp serve`, `rphp check`).

use clap::{Parser, Subcommand};
use rphp_config::{version_string, ServerConfig};
use rphp_core::{Pool, PoolConfig};
use rphp_http::{serve, serve_tls, HttpConfig, TlsConfig};
use rphp_php::PhpRuntime;
use std::net::SocketAddr;
use std::path::PathBuf;
use std::sync::Arc;
use tracing::{error, info};

#[derive(Parser)]
#[command(name = "rphp", version = env!("CARGO_PKG_VERSION"), about = "Embedded-PHP application server")]
struct Cli {
    #[command(subcommand)]
    command: Command,
}

#[derive(Subcommand)]
enum Command {
    /// Validate a configuration file and print effective settings.
    Check {
        #[arg(long, default_value = "rphp.toml")]
        config: PathBuf,
    },
    /// Run the server.
    Serve {
        #[arg(long, default_value = "rphp.toml")]
        config: PathBuf,
        #[arg(long)]
        workers: Option<usize>,
        #[arg(long)]
        listen: Option<String>,
        #[arg(long)]
        worker_script: Option<String>,
    },
}

fn log_init() {
    tracing_subscriber::fmt()
        .with_env_filter(
            tracing_subscriber::EnvFilter::try_from_default_env()
                .unwrap_or_else(|_| tracing_subscriber::EnvFilter::new("info")),
        )
        .init();
}

#[tokio::main]
async fn main() {
    log_init();
    let cli = Cli::parse();

    match cli.command {
        Command::Check { config } => match ServerConfig::load(&config) {
            Ok(cfg) => {
                println!("{} config OK: {}", version_string(), config.display());
                println!(
                    "  listen      = {}",
                    cfg.server.listen.as_deref().unwrap_or("-")
                );
                println!("  workers     = {}", cfg.server.workers.unwrap_or(0));
                println!("  max_queue   = {}", cfg.server.max_queue.unwrap_or(0));
                println!(
                    "  timeout     = {} ms",
                    cfg.server.request_timeout_ms.unwrap_or(0)
                );
                println!(
                    "  docroot     = {}",
                    cfg.docroot.root.as_deref().unwrap_or("-")
                );
                println!(
                    "  index       = {}",
                    cfg.docroot.index.as_deref().unwrap_or("-")
                );
                println!(
                    "  static_dir  = {}",
                    cfg.docroot.static_dir.as_deref().unwrap_or("-")
                );
                println!("  tls         = {}", cfg.tls.enabled.unwrap_or(false));
                println!("  cache       = {}", cfg.cache.enabled.unwrap_or(false));
                println!(
                    "  worker_mem  = {} MiB",
                    cfg.server.max_worker_memory_mb.unwrap_or(0)
                );
            }
            Err(e) => {
                error!("config invalid: {e}");
                std::process::exit(1);
            }
        },
        Command::Serve {
            config,
            workers,
            listen,
            worker_script,
        } => {
            let cfg = match ServerConfig::load(&config) {
                Ok(c) => c,
                Err(e) => {
                    error!("config invalid: {e}");
                    std::process::exit(1);
                }
            };

            // Drop privileges if configured and we are root.
            if let Some(user) = &cfg.server.user {
                // SAFETY: geteuid() takes no arguments and returns the real
                // effective UID; it cannot affect Rust memory safety.
                if unsafe { libc::geteuid() } == 0 {
                    drop_privileges(user);
                }
            }

            let runtime = match PhpRuntime::new() {
                Ok(r) => Arc::new(r),
                Err(e) => {
                    error!("failed to boot PHP: {e}");
                    std::process::exit(1);
                }
            };

            let worker_script = worker_script
                .map(PathBuf::from)
                .or_else(|| cfg.server.worker_script.clone().map(PathBuf::from))
                .map(|p| p.canonicalize().unwrap_or(p));
            let pool_cfg = PoolConfig {
                workers: workers.unwrap_or(cfg.server.workers.unwrap_or(4)),
                max_queue: cfg.server.max_queue.unwrap_or(1024),
                request_timeout: cfg.request_timeout(),
                max_requests_per_worker: cfg.server.max_requests_per_worker.unwrap_or(10_000),
                max_body_size: cfg.max_body_bytes(),
                worker_script,
                max_worker_memory_mb: cfg.server.max_worker_memory_mb,
            };
            let pool = Arc::new(Pool::start(pool_cfg, runtime));

            let root = PathBuf::from(cfg.docroot.root.as_deref().unwrap_or("public"));
            let http_cfg = Arc::new(HttpConfig {
                docroot: root,
                max_body_size: cfg.max_body_bytes(),
                front_controller: Some(PathBuf::from(
                    cfg.docroot.index.as_deref().unwrap_or("index.php"),
                )),
                static_dir: cfg.docroot.static_dir.as_deref().map(PathBuf::from),
                cache: rphp_http::CacheConfig {
                    enabled: cfg.cache.enabled.unwrap_or(false),
                    ttl: std::time::Duration::from_secs(cfg.cache.ttl_seconds.unwrap_or(60)),
                    max_mb: cfg.cache.max_mb.unwrap_or(64),
                },
                gzip_enabled: cfg.compression.gzip.unwrap_or(true),
                brotli_enabled: cfg.compression.brotli.unwrap_or(true),
            });

            let addr: SocketAddr = match listen
                .or_else(|| cfg.server.listen.clone())
                .unwrap_or_else(|| "0.0.0.0:8080".to_string())
                .parse()
            {
                Ok(a) => a,
                Err(e) => {
                    error!("invalid listen address: {e}");
                    std::process::exit(1);
                }
            };

            let shutdown = async {
                let _ = tokio::signal::ctrl_c().await;
                info!("SIGINT received, shutting down");
                let _ = tokio::signal::unix::signal(tokio::signal::unix::SignalKind::terminate())
                    .map(|mut s| async move {
                        while s.recv().await.is_some() {
                            info!("SIGTERM received, shutting down");
                        }
                    })
                    .map(Box::pin);
            };

            if cfg.tls.enabled.unwrap_or(false) {
                let cert_path = match &cfg.tls.cert {
                    Some(p) => p,
                    None => {
                        error!("tls.enabled requires tls.cert");
                        std::process::exit(1);
                    }
                };
                let key_path = match &cfg.tls.key {
                    Some(p) => p,
                    None => {
                        error!("tls.enabled requires tls.key");
                        std::process::exit(1);
                    }
                };
                let cert = match std::fs::read(cert_path) {
                    Ok(c) => c,
                    Err(e) => {
                        error!("read tls cert {}: {e}", cert_path.display());
                        std::process::exit(1);
                    }
                };
                let key = match std::fs::read(key_path) {
                    Ok(k) => k,
                    Err(e) => {
                        error!("read tls key {}: {e}", key_path.display());
                        std::process::exit(1);
                    }
                };
                let tls = TlsConfig {
                    cert_der: cert,
                    key_der: key,
                };
                if let Err(e) = serve_tls(addr, pool.clone(), http_cfg.clone(), tls, shutdown).await
                {
                    error!("server error: {e}");
                    std::process::exit(1);
                }
            } else if let Err(e) = serve(addr, pool.clone(), http_cfg.clone(), shutdown).await {
                error!("server error: {e}");
                std::process::exit(1);
            }

            drop(pool);
            info!("rphp exited cleanly");
        }
    }
}

fn drop_privileges(user: &str) {
    use std::ffi::CString;
    let c_user = CString::new(user).expect("user name");
    // SAFETY: getpwnam returns a pointer to a static passwd entry, or NULL on
    // lookup failure; we read pw_uid/pw_gid immediately and keep no alias.
    let pw = unsafe { libc::getpwnam(c_user.as_ptr()) };
    if pw.is_null() {
        error!("unknown user: {user}");
        std::process::exit(1);
    }
    // SAFETY: pw is non-null here; reading pw_uid/pw_gid is a plain copy.
    let uid = unsafe { (*pw).pw_uid };
    let gid = unsafe { (*pw).pw_gid };
    // SAFETY: standard privilege-drop sequence. Each call is checked and the
    // process exits on failure rather than continuing with elevated privileges.
    unsafe {
        if libc::setgroups(0, std::ptr::null()) != 0 {
            error!("setgroups failed: {}", std::io::Error::last_os_error());
            std::process::exit(1);
        }
        if libc::setgid(gid) != 0 {
            error!("setgid failed: {}", std::io::Error::last_os_error());
            std::process::exit(1);
        }
        if libc::setuid(uid) != 0 {
            error!("setuid failed: {}", std::io::Error::last_os_error());
            std::process::exit(1);
        }
    }
    info!(user, "dropped privileges");
}
