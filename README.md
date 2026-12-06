<p align="center">
  <img src="logo.jpg" alt="rphp logo" width="200"/>
</p>

<h1 align="center">rphp</h1>

<p align="center">
  <strong>A single Rust binary that embeds PHP and serves PHP apps with persistent workers.</strong>
</p>

<p align="center">
  <a href="https://github.com/sudish80/RPHP"><img src="https://img.shields.io/badge/license-MIT-blue.svg" alt="License: MIT"/></a>
  <a href="https://github.com/sudish80/RPHP"><img src="https://img.shields.io/badge/rust-1.85+-orange.svg" alt="Rust: 1.85+"/></a>
  <a href="https://github.com/sudish80/RPHP"><img src="https://img.shields.io/badge/php-8.4+-purple.svg" alt="PHP: 8.4+"/></a>
</p>

---

## What is rphp?

**rphp** replaces **nginx + PHP-FPM** with a single Rust binary. It embeds the real PHP engine (`libphp.so`, built with `--enable-embed --enable-zts`) and runs your PHP apps (Laravel, Symfony, WordPress) with persistent worker processes — no per-request bootstrap.

| Traditional Stack | rphp |
|---|---|
| nginx + PHP-FPM | Single `rphp` binary |
| Per-request PHP boot | Worker boots once, serves 10k+ requests |
| Separate configs | One `rphp.toml` |
| TLS, static files, compression, caching in nginx | All in Rust (hyper, rustls, in-memory) |

## Performance

| Metric | PHP-FPM + nginx | rphp (worker mode) |
|---|---|---|
| Throughput | baseline | **+32%** |
| p50 latency | baseline | **-26%** |

## Quick Start

```bash
# 1. Build PHP with embed SAPI + ZTS (see docs/SETUP.md)
export RPHP_PHP_PREFIX="$HOME/rphp-build/php-embed"

# 2. Build rphp
cargo build --release

# 3. Configure (rphp.toml)
# [server]
# listen = "0.0.0.0:8080"
# workers = 4
# [docroot]
# root = "./public"

# 4. Run
./target/release/rphp serve --config rphp.toml
```

## Features

- **Persistent workers** — PHP boots once, handles thousands of requests
- **HTTP/1.1 + HTTP/2** with TLS (rustls)
- **Static files** with ETag, Last-Modified, Range requests
- **gzip / brotli** compression
- **In-memory response cache** (TTL-based)
- **Path traversal protection**
- **Front-controller routing** (Laravel/Symfony/WordPress)
- **Worker recycling** (max requests, memory limit, crash isolation)
- **Graceful shutdown** (drains in-flight requests)
- **Single binary deployment**

## Architecture

```
┌─────────────────────────────────────┐
│           rphp (Rust)               │
│  ┌─────────────┐  ┌───────────────┐ │
│  │ HTTP/1.1+2  │  │ Static Files  │ │
│  │ TLS (rustls)│  │ Cache/Compress│ │
│  └──────┬──────┘  └───────────────┘ │
│         │                           │
│  ┌──────▼──────┐                     │
│  │ Worker Pool │  ← 4 threads        │
│  │ (crossbeam) │                     │
│  └──────┬──────┘                     │
└─────────│────────────────────────────┘
         │ per worker
         ▼
┌─────────────────────────────────────┐
│     libphp.so (ZTS, embed SAPI)     │
│  ┌───────────────────────────────┐  │
│  │  Your PHP App (Laravel, etc.) │  │
│  └───────────────────────────────┘  │
└─────────────────────────────────────┘
```

## Documentation

- [Setup Guide](docs/SETUP.md) — Build PHP with embed SAPI + ZTS
- [Architecture](docs/ARCHITECTURE.md) — Design principles, crate layout
- [Benchmarks](docs/BENCHMARKS.md) — Reproducible wrk results vs PHP-FPM+nginx

## License

MIT — see [LICENSE](LICENSE)