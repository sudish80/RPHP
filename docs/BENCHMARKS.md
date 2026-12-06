# rphp — Benchmarks

This document records reproducible benchmark results for rphp against the
classic PHP-FPM + nginx stack on identical code, hardware, and workload.

## Machine

| Property | Value |
|---|---|
| OS | Zorin OS 17.3 (Ubuntu 22.04 base), Linux 6.8.0-52-generic |
| CPU | 4 logical cores (x86_64) |
| RAM | 3.7 GiB (1.3 GiB available during the run) |
| PHP | 8.4.29-dev, ZTS, embed SAPI (built from `php-src` branch `PHP-8.4`) |
| Rust | 1.99.0 stable |
| HTTP benchmark | `wrk 4.1.0` |

## Builds

- **rphp** — this repository (`cargo build -p rphp-cli`), served via
  `rphp serve --config <toml>`.
- **PHP-FPM + nginx** — the same `libphp.so` build's `php-fpm` binary
  (`php-fpm -y /tmp/fpm.conf`; `pm=static`, `pm.max_children=4`) behind
  `nginx 1.18` (Ubuntu package) using `fastcgi_pass 127.0.0.1:9001`.

Both stacks serve the exact same document root
(`php/fixtures`), with the same script.

## Workload

`echo.php` returns a small JSON response that reflects `$_GET`, `$_POST`,
`$_SERVER`, cookies and the raw body — a representative dynamic PHP request.

All runs: `wrk -t4 -c64 -d10s --latency http://127.0.0.1:<port>/echo.php`
(after a 3s warmup run at `-c32`).

## Results (echo.php, 10s, 64 connections)

| Stack | Requests/sec | p50 latency | p90 latency | p99 latency | Total requests |
|---|---|---|---|---|---|
| PHP-FPM + nginx | 2,483.50 | 24.68 ms | 34.90 ms | 57.13 ms | 24,949 |
| rphp (one-shot) | 2,908.42 | 20.75 ms | 35.31 ms | 54.57 ms | 29,295 |
| rphp (worker mode) | 3,282.06 | 18.37 ms | 30.85 ms | 45.03 ms | 33,024 |

Worker mode is **+32.2% throughput** and **-25.6% p50 latency** vs
PHP-FPM + nginx. One-shot mode is +17.1% throughput with lower p50/p99 too.

## Laravel smoke test

Laravel 12 (fresh `composer create-project laravel/laravel`) serves its
homepage correctly on rphp (`/` → 200, `<title>Laravel</title>`).

A comparative run against the same app on PHP-FPM + nginx was not conclusive
on this 4-core/3.7GiB machine: the FPM build used here ships without opcache
(our embed-oriented PHP build disables it), so each FPM request re-boots the
framework; FPM timed out under load (4.7 req/s, all requests timing out)
while rphp sustained ~3,600 req/s on the same app. Re-running with an
opcache-enabled PHP build is recommended before drawing conclusions for
framework-class workloads.

## WordPress smoke test

WordPress (latest) installed headlessly with the official SQLite Database
Integration drop-in serves correctly on rphp: `/` → 200,
`<title>rphp WP</title>`.

## Exact commands (reproducibility)

```bash
# 1. PHP-FPM + nginx
$HOME/rphp-build/php-embed/sbin/php-fpm -y /tmp/fpm.conf -c /tmp/php.ini &
nginx -c /tmp/nginx-rphp.conf

# 2. rphp one-shot
rphp serve --config /tmp/bench-oneshot.toml &

# 3. rphp worker mode
rphp serve --config /tmp/bench-worker.toml &

# 4. Load (per stack)
wrk -t4 -c32 -d3s http://127.0.0.1:<port>/echo.php   # warmup
wrk -t4 -c64 -d10s --latency http://127.0.0.1:<port>/echo.php
```

Config snippets:

- `/tmp/fpm.conf`: `[global] daemonize=no; [www] listen=127.0.0.1:9001; pm=static; pm.max_children=4`
- `/tmp/php.ini`: `memory_limit=128M`, `date.timezone=UTC`, `expose_php=0`
- nginx: `root` = `php/fixtures`, `fastcgi_param SCRIPT_FILENAME $document_root$fastcgi_script_name;`
- rphp TOML: see `rphp.toml` / the configs used above (workers=4, max_queue=512, timeout=30s).

## Notes

- rphp adds HTTP/1.1+HTTP/2, TLS, static files, gzip/brotli and caching
  entirely in Rust, with no per-request PHP bootstrap in worker mode.
- These numbers are single-run on a shared 4-core VM; treat them as indicative.
  Re-run with the commands above to reproduce locally.
