//! rphp-http — the HTTP layer for rphp.
//!
//! Hyper-based HTTP/1.1 + HTTP/2 server (TLS via rustls) that translates
//! incoming requests into [`PhpRequest`](rphp_php::PhpRequest) descriptors,
//! runs them through the worker pool, serves static files with Range/ETag
//! support, applies gzip/brotli, caches GET responses, and maps results back.
//! Front-controller routing sends unmatched paths to `index.php`.

mod cache;
mod compress;
mod handler;
mod server;
mod static_files;

pub use cache::{Cache, CacheConfig};
pub use compress::{compress, negotiate, Encoding};
pub use handler::{HttpConfig, HttpError};
pub use server::{serve, serve_tls, serve_tls_with_listener, serve_with_listener, TlsConfig};
pub use static_files::{parse_range, StaticFile};

pub use rphp_php::{PhpRequest, PhpResponse};
