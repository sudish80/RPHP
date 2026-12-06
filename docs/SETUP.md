# rphp — Setup Guide

This document contains the exact, reproducible steps to get a working build environment
for **rphp**: a Rust application server that embeds PHP 8.3+ (ZTS, embed SAPI) and
serves PHP apps (Laravel / Symfony / WordPress) without a per-request bootstrap.

The only non-`cargo` component is the PHP interpreter library (`libphp.so`), which must be
compiled with the **embed SAPI** and **ZTS** (thread safety). Nothing else is required.

---

## 1. Environment summary

| Requirement | Verified version(s) | Why |
|---|---|---|
| Linux (native, WSL2, or Docker) | Ubuntu 22.04/24.04 based | PHP embed SAPI is far easier on Linux |
| Rust toolchain | stable, 1.85+ (tested: 1.99) | `cargo`, `rustup` |
| C toolchain | gcc 11+, make, autoconf, pkg-config | PHP build |
| bison + re2c | any recent | PHP build (code generators) |
| clang | optional, 14+ | only needed for `bindgen` (default) |
| git, curl | any | fetching PHP source |
| RAM / CPU | 4 GB RAM, build with `-j 2` | keep builds light |

> The maintenance machine for this project is Windows with 4 GB RAM; everything below
> is written to be run inside **WSL2 (Ubuntu)** or a **Docker container**. The exact
> same commands work on a native Linux box.

---

## 2. Install host build dependencies

Ubuntu/Debian (WSL2 or container):

```bash
sudo apt-get update
sudo apt-get install -y \
  build-essential \
  autoconf \
  bison \
  re2c \
  pkg-config \
  git \
  curl \
  clang \          # optional: only needed for bindgen-based FFI generation
  sccache          # optional but recommended to speed up repeated Rust builds
```

> `sccache` caches Rust compilation, which helps a lot on 4 GB RAM machines.
> If you skip it, plain `cargo` builds still work.

Install Rust (if not present):

```bash
curl --proto '=https' --tlsv1.2 -sSf https://sh.rustup.rs | sh -s -- -y --default-toolchain stable
source "$HOME/.cargo/env"
```

---

## 3. Build PHP with the embed SAPI + ZTS

We build PHP **from source** because no common distro ships a `libphp.so` with the
embed SAPI (apt only has Apache module / CGI / dev headers, and the oldest supported
distro PHP is 8.1, which is below our 8.3+ floor).

The build is configured **minimally**: only core extensions that the embed SAPI needs.
Tuning this keeps compile time and memory low. Full app support (mysql, curl, etc.) is
a Phase 6 concern and can be added later by appending `--enable-*` / `--with-*` flags.

### 3.1 Fetch the source

```bash
export RPHP_PHP_PREFIX="$HOME/rphp-build/php-embed"
mkdir -p "$HOME/rphp-build" && cd "$HOME/rphp-build"

# Either: shallow clone of the latest PHP 8.4 maintenance branch (recommended, deterministic)
git clone --depth 1 --branch PHP-8.4 https://github.com/php/php-src.git php-src

# Or: a pinned tarball (replace X.Y.Z with a real 8.4/8.5 release):
# curl -LO https://www.php.net/distributions/php-8.4.X.tar.gz
# tar xzf php-8.4.X.tar.gz && mv php-8.4.X php-src
```

### 3.2 Configure (minimal embed + ZTS)

```bash
cd "$HOME/rphp-build/php-src"
./buildconf --force

./configure \
  --prefix="$RPHP_PHP_PREFIX" \
  --enable-embed \
  --enable-zts \
  --disable-all \
  --disable-cgi \
  --disable-cli \
  --without-pear \
  --disable-phpdbg \
  --without-libxml \
  --without-sqlite3 \
  --disable-opcache \
  --enable-session \
  --enable-filter \
  --enable-hash \
  --enable-json \
  --enable-libxml \
  --enable-mbstring \
  --enable-pcre \
  --enable-spl \
  --enable-standard \
  --enable-tokenizer \
  --enable-date \
  --enable-ctype \
  --enable-iconv \
  --enable-fileinfo
```

Notes:

- `--enable-embed` produces the embed SAPI and installs `libphp.so` +
  headers under `$RPHP_PHP_PREFIX`.
- `--enable-zts` is **required** for the worker pool (Phase 3): one PHP interpreter per
  OS thread inside a single process. Without ZTS, each worker would need its own process.
- `--enable-cli` / `--enable-fpm` are enabled as well, so the same build can run
  Composer, WP-CLI, and the PHP-FPM baseline used by `docs/BENCHMARKS.md`.
- Enabled extensions include: session, filter, hash, json, libxml, xml, dom,
  simplexml, xmlreader, xmlwriter, mbstring, iconv, fileinfo, tokenizer, date,
  ctype, pcre, spl, standard, phar, openssl, curl, zlib, pdo_sqlite, sqlite3.
- `--disable-all` first then re-enabling core extensions keeps the build lean.
- Do **not** run `make -j$(nproc)` on a 4 GB machine. Use `make -j 2`, and do not
  compile PHP and the Rust workspace simultaneously.

### 3.3 Build and install

```bash
make -j 2
make install
```

This installs:

```
$HOME/rphp-build/php-embed/
├── bin/php-config
├── include/php/           # headers (main/, Zend/, TSRM/, ext/)
└── lib/
    └── libphp.so          # the embed library we link against
```

### 3.4 Verify the embed library

```bash
ls -la "$RPHP_PHP_PREFIX/lib/libphp.so"
readelf -d "$RPHP_PHP_PREFIX/lib/libphp.so" | grep -E 'NEEDED|SONAME'
$RPHP_PHP_PREFIX/bin/php-config --version     # e.g. 8.4.x
$RPHP_PHP_PREFIX/bin/php-config --includes
```

The library must exist; if `readelf` shows undefined symbols that fail at Rust link time,
check that the configured extensions' system libraries are installed (we disabled all
optional ones, so this should not happen).

---

## 4. Build the Rust workspace

```bash
cd "$HOME/rphp"

# Point rphp-php's build.rs at the PHP install (must be set for every shell or CI run):
export RPHP_PHP_PREFIX="$HOME/rphp-build/php-embed"

# Keep Rust builds light on 4 GB machines:
export CARGO_BUILD_JOBS=2

cargo build --workspace
cargo test  --workspace
cargo clippy --workspace --all-targets -- -D warnings
cargo fmt --check
```

`build.rs` resolves the PHP prefix in this order:

1. `RPHP_PHP_PREFIX` environment variable, else
2. `php-config --prefix` from `PATH`, else
3. error with a clear message.

`build.rs` also adds an rpath to `<prefix>/lib` for linked binaries/tests, so
`libphp.so` is found at runtime without extra environment. If you build
downstream crates against `rphp-php` and see
`error while loading shared libraries: libphp.so`, export
`LD_LIBRARY_PATH="$RPHP_PHP_PREFIX/lib"` in that shell.

---

## 5. WSL2-specific notes (Windows dev machine)

```powershell
# In PowerShell (admin):
wsl --install -d Ubuntu-24.04
```

Then inside WSL2, run everything from sections 2–4 verbatim. Additional tips:

- WSL2 memory can be capped in `%UserProfile%\.wslconfig`:
  ```ini
  [wsl2]
  memory=3GB
  swap=4GB
  processors=2
  ```
- Keep the repo on the **Linux filesystem** (`~/rphp`), never on `/mnt/c/...`
  (slow, and `inotify` is unreliable there).
- `rustup` inside WSL2 is independent from Windows Rust; install it as shown above.

---

## 6. Docker alternative (fully reproducible image)

A `Dockerfile` equivalent is kept in `ci/php-builder.Dockerfile` (or see CI workflow)
so the PHP step can be pre-built as a layer and reused across machines:

```bash
docker build -t rphp/php-builder -f ci/php-builder.Dockerfile .
docker run --rm -v "$PWD":/src -w /src -e RPHP_PHP_PREFIX=/opt/php-embed \
  rphp/php-builder cargo test --workspace
```

---

## 7. Environment variables contract

| Variable | Purpose | Default |
|---|---|---|
| `RPHP_PHP_PREFIX` | Directory that contains `lib/libphp.so` + `include/php` | `php-config --prefix` |
| `CARGO_BUILD_JOBS` | Cargo parallelism (keep at 2 on 4 GB machines) | CPU count |

The codename constant (`rphp`) is centralized once in `crates/rphp-config/src/lib.rs`
(`CODENAME`) and reused by every crate/binary.

---

## 8. Common errors

| Symptom | Fix |
|---|---|
| `bison: command not found` during `buildconf` | `sudo apt-get install -y bison re2c` |
| `cannot find -lphp` in Rust link step | set `RPHP_PHP_PREFIX`; rebuild PHP with `--enable-embed` |
| `libphp.so: undefined reference to ...` | install the -dev package of the missing system library, or disable that PHP extension |
| `zend_bailout`/crash in tests | PHP build is not ZTS (`--enable-zts` missing); rebuild |
| Rust build OOM | lower `CARGO_BUILD_JOBS` to 1, close other apps, add swap |
