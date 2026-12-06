# rphp — Architecture

A single Rust binary that embeds PHP and serves PHP apps (Laravel, Symfony, WordPress)
with persistent worker processes, HTTP/1.1 + HTTP/2 + TLS managed entirely in Rust.

## Design principles

1. **All unsafe code lives in `crates/rphp-php`.** Every `unsafe` block carries a
   `// SAFETY:` comment. Every other crate is 100% safe Rust.
2. **One PHP interpreter per worker thread (ZTS).** PHP is not thread-safe unless built
   with `--enable-zts`; we build embed SAPI + ZTS and give each worker OS thread its own
   interpreter state.
3. **The heavy lifting is in Rust.** HTTP/1.1, HTTP/2, TLS (rustls), static files,
   compression, caching, scheduling, timeouts — all Rust. PHP only executes application
   code.
4. **Worker mode is the point.** The app boots once per worker; requests are dispatched
   into an already-booted interpreter, avoiding per-request bootstrap (the PHP-FPM
   penalty).

## Crate layout

| Crate | Responsibility |
|---|---|
| `rphp-config` | TOML config parsing/validation; central codename constant |
| `rphp-php` | PHP embedding: FFI layer, worker per interpreter, safe wrappers |
| `rphp-core` | Request/response types, worker pool, scheduling, backpressure |
| `rphp-http` | Hyper server: HTTP/1.1 & 2, TLS, static files, compression |
| `rphp-cli` | Binary entrypoint: `rphp serve`, `rphp check` |

## Phase 1 details (embed + execute)

The `rphp-php` crate:

- Links `libphp.so` (embed SAPI, ZTS) produced by the PHP build described in
  `docs/SETUP.md`.
- At startup:
  1. `php_tsrm_startup()` (ZTS bootstrap) + `zend_signal_startup()`;
  2. copies the engine's exported `php_embed_module` (`sapi_module_struct`) into our own
     static, patches `ub_write` / `log_message` / `error_handler` to route output into
     per-thread Rust buffers, sets a minimal INI policy
     (`display_errors=0`, `log_errors=0`, `date.timezone=UTC`, …);
  3. `sapi_startup(&module)` + `php_module_startup(&module, NULL)` via the module's own
     `startup` field — i.e. the exact sequence the embed SAPI itself uses.
- Error capture: we install `zend_error_cb` (the engine's single choke point for every
  diagnostic). Our callback formats the message into a per-thread Rust buffer; for fatal
  levels (`E_ERROR | E_CORE_ERROR | E_COMPILE_ERROR | E_PARSE | E_USER_ERROR |
  E_RECOVERABLE_ERROR`) it records the message and calls `zend_bailout()`.
- Fatal recovery: `php_execute_script` is invoked inside a `zend_try` /
  `zend_catch` barrier implemented in a small C shim (`cshim/rphp_shim.c`). `longjmp`
  across Rust frames is undefined behaviour, so the barrier lives in C; the barrier
  returns `-1` on bailout, and Rust maps that to `Err(PhpError::Fatal { .. })`. The
  interpreter is then torn down cleanly via `php_request_shutdown()` and remains usable
  for the next request.
- C shim is the only C code in the project; it is ~60 lines, compiled by the `cc`
  crate, and exposes: `rphp_bootstrap`, `rphp_shutdown`, `rphp_request_begin`,
  `rphp_request_end`, `rphp_exec_file`, `rphp_install_error_cb`.

### Safety model

- Rust `extern "C"` callbacks (`ub_write`, error callback) always wrap their bodies in
  `std::panic::catch_unwind` so a Rust panic can never unwind through PHP frames
- No `RefCell` borrow is held across `zend_bailout()` (longjmp discards the frame, so a
  live borrow would poison the per-thread buffer)
- The runtime is single-interpreter with an internal `Mutex` in Phase 1; Phase 3 adds
  the worker pool.

## Phase roadmap (status)

1. Embed + execute + error capture — done
2. HTTP request → PHP, superglobals, headers/cookies/body — done
3. Worker pool: queue, backpressure (503/504), graceful shutdown — done
4. Worker mode: persistent app loop, recycling, crash isolation — done
   (per-worker Unix-socket protocol, JSON lines; no per-request bootstrap)
5. Production HTTP: static files (MIME/ETag/Last-Modified/Range), traversal
   protection, gzip/brotli, HTTP/2 + TLS (rustls), front-controller, TTL
   response cache — done
6. Real apps (Laravel/WordPress) + benchmarks vs PHP-FPM+nginx — done
   (see docs/BENCHMARKS.md)

## Codename

`rphp` is defined once, in `crates/rphp-config/src/lib.rs` (`CODENAME`), and reused by
every crate/binary.
