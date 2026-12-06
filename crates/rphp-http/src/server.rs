//! The hyper server loop (HTTP/1.1 + HTTP/2, optional TLS via rustls).

use crate::cache::Cache;
use crate::handler::{handle, HttpConfig};
use http_body_util::Full;
use hyper::body::Bytes;
use hyper::service::service_fn;
use hyper_util::rt::TokioExecutor;
use hyper_util::server::conn::auto::Builder as AutoBuilder;
use rphp_core::Pool;
use std::net::SocketAddr;
use std::sync::Arc;
use tokio::net::{TcpListener, TcpStream};
use tracing::info;

/// TLS material (DER-encoded certificate chain + private key).
#[derive(Debug, Clone)]
pub struct TlsConfig {
    pub cert_der: Vec<u8>,
    pub key_der: Vec<u8>,
}

impl TlsConfig {
    /// Build a rustls `ServerConfig`.
    pub fn into_rustls(self) -> std::io::Result<rustls::ServerConfig> {
        // Ensure a crypto provider is installed (ring is always available).
        let _ = rustls::crypto::ring::default_provider().install_default();
        let certs: Vec<rustls::pki_types::CertificateDer<'static>> =
            vec![rustls::pki_types::CertificateDer::from(self.cert_der)];
        let key = rustls::pki_types::PrivateKeyDer::try_from(self.key_der).map_err(|_| {
            std::io::Error::new(std::io::ErrorKind::InvalidData, "invalid private key")
        })?;
        let mut cfg = rustls::ServerConfig::builder()
            .with_no_client_auth()
            .with_single_cert(certs, key)
            .map_err(|e| std::io::Error::new(std::io::ErrorKind::InvalidData, e.to_string()))?;
        cfg.alpn_protocols = vec![b"h2".to_vec(), b"http/1.1".to_vec()];
        Ok(cfg)
    }
}

/// Serve on a listener (plain TCP) until `shutdown` resolves.
pub async fn serve_with_listener(
    listener: TcpListener,
    pool: Arc<Pool>,
    config: Arc<HttpConfig>,
    shutdown: impl std::future::Future<Output = ()>,
) -> std::io::Result<()> {
    let cache = Arc::new(Cache::new(config.cache));
    serve_with_listener_inner(listener, pool, config, cache, None, shutdown).await
}

/// Serve on a listener with TLS until `shutdown` resolves.
pub async fn serve_tls_with_listener(
    listener: TcpListener,
    pool: Arc<Pool>,
    config: Arc<HttpConfig>,
    tls: TlsConfig,
    shutdown: impl std::future::Future<Output = ()>,
) -> std::io::Result<()> {
    let tls = Arc::new(tls.into_rustls()?);
    let cache = Arc::new(Cache::new(config.cache));
    serve_with_listener_inner(listener, pool, config, cache, Some(tls), shutdown).await
}

#[allow(clippy::too_many_arguments)]
async fn serve_with_listener_inner(
    listener: TcpListener,
    pool: Arc<Pool>,
    config: Arc<HttpConfig>,
    cache: Arc<Cache>,
    tls: Option<Arc<rustls::ServerConfig>>,
    shutdown: impl std::future::Future<Output = ()>,
) -> std::io::Result<()> {
    use tokio::select;

    tokio::pin!(shutdown);

    loop {
        select! {
            _ = &mut shutdown => {
                info!("shutdown requested, stopping accept loop");
                break;
            }
            accepted = listener.accept() => {
                let (stream, peer) = match accepted {
                    Ok(ok) => ok,
                    Err(e) => {
                        info!(error = %e, "accept failed");
                        continue;
                    }
                };
                let pool = pool.clone();
                let config = config.clone();
                let cache = cache.clone();
                let tls = tls.clone();
                tokio::spawn(async move {
                    if let Err(e) = serve_conn(stream, peer, pool, config, cache, tls).await {
                        info!(peer = %peer, error = %e, "connection error");
                    }
                });
            }
        }
    }
    Ok(())
}

/// Convenience: bind `addr` and serve (plain TCP).
pub async fn serve(
    addr: SocketAddr,
    pool: Arc<Pool>,
    config: Arc<HttpConfig>,
    shutdown: impl std::future::Future<Output = ()>,
) -> std::io::Result<()> {
    let listener = TcpListener::bind(addr).await?;
    info!(addr = %addr, "rphp listening");
    serve_with_listener(listener, pool, config, shutdown).await
}

/// Convenience: bind `addr` and serve with TLS.
pub async fn serve_tls(
    addr: SocketAddr,
    pool: Arc<Pool>,
    config: Arc<HttpConfig>,
    tls: TlsConfig,
    shutdown: impl std::future::Future<Output = ()>,
) -> std::io::Result<()> {
    let listener = TcpListener::bind(addr).await?;
    info!(addr = %addr, "rphp listening (TLS)");
    serve_tls_with_listener(listener, pool, config, tls, shutdown).await
}

/// Boxed stream that can be either plain TCP or TLS.
enum StreamBox {
    Plain(TcpStream),
    Tls(Box<tokio_rustls::server::TlsStream<TcpStream>>),
}

impl tokio::io::AsyncRead for StreamBox {
    fn poll_read(
        mut self: std::pin::Pin<&mut Self>,
        cx: &mut std::task::Context<'_>,
        buf: &mut tokio::io::ReadBuf<'_>,
    ) -> std::task::Poll<std::io::Result<()>> {
        match &mut *self {
            StreamBox::Plain(s) => std::pin::Pin::new(s).poll_read(cx, buf),
            StreamBox::Tls(s) => std::pin::Pin::new(s).poll_read(cx, buf),
        }
    }
}

impl tokio::io::AsyncWrite for StreamBox {
    fn poll_write(
        mut self: std::pin::Pin<&mut Self>,
        cx: &mut std::task::Context<'_>,
        buf: &[u8],
    ) -> std::task::Poll<std::io::Result<usize>> {
        match &mut *self {
            StreamBox::Plain(s) => std::pin::Pin::new(s).poll_write(cx, buf),
            StreamBox::Tls(s) => std::pin::Pin::new(s).poll_write(cx, buf),
        }
    }

    fn poll_flush(
        mut self: std::pin::Pin<&mut Self>,
        cx: &mut std::task::Context<'_>,
    ) -> std::task::Poll<std::io::Result<()>> {
        match &mut *self {
            StreamBox::Plain(s) => std::pin::Pin::new(s).poll_flush(cx),
            StreamBox::Tls(s) => std::pin::Pin::new(s).poll_flush(cx),
        }
    }

    fn poll_shutdown(
        mut self: std::pin::Pin<&mut Self>,
        cx: &mut std::task::Context<'_>,
    ) -> std::task::Poll<std::io::Result<()>> {
        match &mut *self {
            StreamBox::Plain(s) => std::pin::Pin::new(s).poll_shutdown(cx),
            StreamBox::Tls(s) => std::pin::Pin::new(s).poll_shutdown(cx),
        }
    }
}

async fn serve_conn(
    stream: TcpStream,
    peer: SocketAddr,
    pool: Arc<Pool>,
    config: Arc<HttpConfig>,
    cache: Arc<Cache>,
    tls: Option<Arc<rustls::ServerConfig>>,
) -> Result<(), Box<dyn std::error::Error + Send + Sync>> {
    let stream = if let Some(tls_cfg) = tls {
        let acceptor = tokio_rustls::TlsAcceptor::from(tls_cfg);
        let tls_stream = acceptor
            .accept(stream)
            .await
            .map_err(|e| format!("tls handshake: {e}"))?;
        StreamBox::Tls(Box::new(tls_stream))
    } else {
        StreamBox::Plain(stream)
    };
    let stream = hyper_util::rt::TokioIo::new(stream);

    let service = service_fn(move |req| {
        let pool = pool.clone();
        let config = config.clone();
        let cache = cache.clone();
        async move {
            match handle(req, &pool, &config, &cache).await {
                Ok(resp) => Ok::<_, std::convert::Infallible>(resp),
                Err(e) => {
                    info!(peer = %peer, error = %e, "handler error");
                    let mut resp = http::Response::new(Full::new(Bytes::from_static(
                        b"Internal Server Error\n",
                    )));
                    *resp.status_mut() = http::StatusCode::INTERNAL_SERVER_ERROR;
                    resp.headers_mut().insert(
                        http::header::CONTENT_TYPE,
                        http::HeaderValue::from_static("text/plain; charset=utf-8"),
                    );
                    Ok(resp)
                }
            }
        }
    });

    AutoBuilder::new(TokioExecutor::new())
        .serve_connection(stream, service)
        .await?;
    Ok(())
}
