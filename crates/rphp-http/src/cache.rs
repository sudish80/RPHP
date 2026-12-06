//! In-memory response cache (TTL-based) for GET/HEAD responses.

use bytes::Bytes;
use http::{Response, StatusCode};
use http_body_util::Full;
use std::collections::HashMap;
use std::sync::Mutex;
use std::time::{Duration, Instant};

/// Cache configuration.
#[derive(Debug, Clone, Copy)]
pub struct CacheConfig {
    pub enabled: bool,
    pub ttl: Duration,
    pub max_mb: usize,
}

impl Default for CacheConfig {
    fn default() -> Self {
        Self {
            enabled: false,
            ttl: Duration::from_secs(60),
            max_mb: 64,
        }
    }
}

struct Entry {
    expires: Instant,
    status: u16,
    headers: Vec<(String, String)>,
    body: Bytes,
    hits: u64,
}

/// A tiny TTL cache with a byte budget.
pub struct Cache {
    inner: Mutex<HashMap<String, Entry>>,
    cfg: CacheConfig,
}

impl Cache {
    pub fn new(cfg: CacheConfig) -> Self {
        Self {
            inner: Mutex::new(HashMap::new()),
            cfg,
        }
    }

    pub fn get(&self, key: &str) -> Option<Response<Full<Bytes>>> {
        if !self.cfg.enabled {
            return None;
        }
        let mut guard = self.inner.lock().map_err(|_| ()).ok()?;
        if let Some(e) = guard.get_mut(key) {
            if e.expires > Instant::now() {
                e.hits += 1;
                let mut resp = Response::new(Full::new(e.body.clone()));
                *resp.status_mut() = StatusCode::from_u16(e.status).unwrap_or(StatusCode::OK);
                for (k, v) in &e.headers {
                    if let (Ok(n), Ok(vv)) = (
                        http::HeaderName::try_from(k.as_str()),
                        http::HeaderValue::try_from(v.as_str()),
                    ) {
                        resp.headers_mut().insert(n, vv);
                    }
                }
                resp.headers_mut()
                    .insert("x-rphp-cache", http::HeaderValue::from_static("HIT"));
                return Some(resp);
            } else {
                guard.remove(key);
            }
        }
        None
    }

    pub fn put(&self, key: &str, status: u16, headers: Vec<(String, String)>, body: Bytes) {
        if !self.cfg.enabled {
            return;
        }
        if status != 200 {
            return;
        }
        let mut guard = match self.inner.lock() {
            Ok(g) => g,
            Err(_) => return,
        };
        if body.len() > self.cfg.max_mb * 1024 * 1024 {
            return;
        }
        guard.insert(
            key.to_string(),
            Entry {
                expires: Instant::now() + self.cfg.ttl,
                status,
                headers,
                body,
                hits: 1,
            },
        );

        // Enforce the byte budget (drop oldest entries).
        let max_bytes = self.cfg.max_mb * 1024 * 1024;
        let mut total: usize = guard.values().map(|e| e.body.len()).sum();
        while total > max_bytes && !guard.is_empty() {
            let oldest = guard
                .iter()
                .min_by_key(|(_, e)| e.expires)
                .map(|(k, _)| k.clone());
            if let Some(k) = oldest {
                if let Some(e) = guard.remove(&k) {
                    total = total.saturating_sub(e.body.len());
                }
            } else {
                break;
            }
        }
    }
}
