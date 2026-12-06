//! rphp-config: central configuration types and the single codename constant.
//!
//! This crate holds the project codename (used by every other crate and binary)
//! and the TOML configuration used by `rphp serve` / `rphp check`.

/// The project codename. Centralized here; rename once to rename everywhere.
pub const CODENAME: &str = "rphp";

/// The crate version as published in Cargo.toml.
pub const VERSION: &str = env!("CARGO_PKG_VERSION");

/// Full version banner for CLI output.
pub fn version_string() -> String {
    format!("{CODENAME} {VERSION}")
}

use serde::Deserialize;
use std::path::PathBuf;
use std::time::Duration;

/// Top-level configuration file (rphp.toml).
#[derive(Debug, Clone, Default, Deserialize)]
pub struct ServerConfig {
    #[serde(default)]
    pub server: ServerSection,
    #[serde(default)]
    pub docroot: DocrootSection,
    #[serde(default)]
    pub compression: CompressionSection,
    #[serde(default)]
    pub tls: TlsSection,
    #[serde(default)]
    pub cache: CacheSection,
}

#[derive(Debug, Clone, Deserialize)]
pub struct ServerSection {
    pub listen: Option<String>,
    pub workers: Option<usize>,
    pub max_queue: Option<usize>,
    pub request_timeout_ms: Option<u64>,
    pub max_body_size: Option<String>,
    pub max_requests_per_worker: Option<usize>,
    pub worker_script: Option<String>,
    pub user: Option<String>,
    /// Soft per-worker memory ceiling (MiB). A worker that exceeds it is
    /// recycled (worker mode) or retired (one-shot mode).
    pub max_worker_memory_mb: Option<usize>,
}

impl Default for ServerSection {
    fn default() -> Self {
        Self {
            listen: Some("0.0.0.0:8080".to_string()),
            workers: Some(4),
            max_queue: Some(1024),
            request_timeout_ms: Some(30_000),
            max_body_size: Some("10M".to_string()),
            max_requests_per_worker: Some(10_000),
            worker_script: None,
            user: None,
            max_worker_memory_mb: None,
        }
    }
}

#[derive(Debug, Clone, Deserialize)]
pub struct DocrootSection {
    pub root: Option<String>,
    pub index: Option<String>,
    /// Subdirectory of `root` from which static assets are served. When set,
    /// non-PHP requests resolve against `<root>/<static_dir>` first.
    pub static_dir: Option<String>,
}

impl Default for DocrootSection {
    fn default() -> Self {
        Self {
            root: Some("public".to_string()),
            index: Some("index.php".to_string()),
            static_dir: None,
        }
    }
}

#[derive(Debug, Clone, Deserialize)]
pub struct CompressionSection {
    pub gzip: Option<bool>,
    pub brotli: Option<bool>,
}

impl Default for CompressionSection {
    fn default() -> Self {
        Self {
            gzip: Some(true),
            brotli: Some(true),
        }
    }
}

#[derive(Debug, Clone, Deserialize)]
pub struct TlsSection {
    pub enabled: Option<bool>,
    pub cert: Option<PathBuf>,
    pub key: Option<PathBuf>,
}

impl Default for TlsSection {
    fn default() -> Self {
        Self {
            enabled: Some(false),
            cert: None,
            key: None,
        }
    }
}

#[derive(Debug, Clone, Deserialize)]
pub struct CacheSection {
    pub enabled: Option<bool>,
    pub ttl_seconds: Option<u64>,
    pub max_mb: Option<usize>,
}

impl Default for CacheSection {
    fn default() -> Self {
        Self {
            enabled: Some(false),
            ttl_seconds: Some(60),
            max_mb: Some(64),
        }
    }
}

impl ServerConfig {
    /// Load and validate a config file.
    pub fn load(path: &std::path::Path) -> Result<Self, String> {
        let text = std::fs::read_to_string(path)
            .map_err(|e| format!("cannot read config {}: {e}", path.display()))?;
        let cfg: Self =
            toml::from_str(&text).map_err(|e| format!("invalid config {}: {e}", path.display()))?;
        cfg.validate()?;
        Ok(cfg)
    }

    /// Validate semantic constraints with clear messages.
    pub fn validate(&self) -> Result<(), String> {
        let s = &self.server;
        if s.workers.unwrap_or(0) == 0 {
            return Err("server.workers must be >= 1".to_string());
        }
        if s.max_queue.unwrap_or(0) == 0 {
            return Err("server.max_queue must be >= 1".to_string());
        }
        if s.request_timeout_ms.unwrap_or(0) == 0 {
            return Err("server.request_timeout_ms must be > 0".to_string());
        }
        if let Some(listen) = &s.listen {
            listen
                .parse::<std::net::SocketAddr>()
                .map_err(|e| format!("server.listen is not a valid socket address: {e}"))?;
        }
        if let Some(size) = &s.max_body_size {
            if parse_size(size) == Some(0) || parse_size(size).is_none() {
                return Err("server.max_body_size is not a valid size".to_string());
            }
        }
        if s.max_requests_per_worker.is_some_and(|n| n == 0) {
            return Err("server.max_requests_per_worker must be >= 1".to_string());
        }
        if s.max_worker_memory_mb.is_some_and(|n| n == 0) {
            return Err("server.max_worker_memory_mb must be >= 1".to_string());
        }
        if s.worker_script.as_deref().is_some_and(|w| w.is_empty()) {
            return Err("server.worker_script must not be empty".to_string());
        }
        if s.user.as_deref().is_some_and(|u| u.is_empty()) {
            return Err("server.user must not be empty".to_string());
        }
        if self
            .docroot
            .root
            .as_deref()
            .is_some_and(|r| r.trim().is_empty())
        {
            return Err("docroot.root must not be empty".to_string());
        }
        if self
            .docroot
            .index
            .as_deref()
            .is_some_and(|i| i.trim().is_empty())
        {
            return Err("docroot.index must not be empty".to_string());
        }
        if self
            .docroot
            .static_dir
            .as_deref()
            .is_some_and(|s| s.trim().is_empty())
        {
            return Err("docroot.static_dir must not be empty".to_string());
        }
        if self.cache.enabled.unwrap_or(false) {
            if self.cache.ttl_seconds.unwrap_or(0) == 0 {
                return Err("cache.ttl_seconds must be > 0".to_string());
            }
            if self.cache.max_mb.unwrap_or(0) == 0 {
                return Err("cache.max_mb must be > 0".to_string());
            }
        }
        if self.tls.enabled.unwrap_or(false) && (self.tls.cert.is_none() || self.tls.key.is_none())
        {
            return Err("tls.enabled requires tls.cert and tls.key".to_string());
        }
        Ok(())
    }

    pub fn max_body_bytes(&self) -> usize {
        self.server
            .max_body_size
            .as_deref()
            .and_then(parse_size)
            .unwrap_or(10 * 1024 * 1024)
    }

    pub fn request_timeout(&self) -> Duration {
        Duration::from_millis(self.server.request_timeout_ms.unwrap_or(30_000))
    }
}

/// Parse sizes like "10M", "512K", "1073741824". Returns `None` for an empty,
/// malformed, or non-numeric input (callers must treat `None` as invalid).
pub fn parse_size(s: &str) -> Option<usize> {
    let s = s.trim();
    if s.is_empty() {
        return None;
    }
    let (num, mult) = match s.chars().last() {
        Some('M') | Some('m') => (&s[..s.len() - 1], 1024 * 1024),
        Some('K') | Some('k') => (&s[..s.len() - 1], 1024),
        Some('G') | Some('g') => (&s[..s.len() - 1], 1024 * 1024 * 1024),
        _ => (s, 1),
    };
    num.trim()
        .parse::<usize>()
        .ok()
        .map(|n| n.saturating_mul(mult))
}
