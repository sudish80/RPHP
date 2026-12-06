#!/usr/bin/env bash
# Build PHP with the embed SAPI + ZTS, idempotently.
# Used by CI and documented in docs/SETUP.md.
set -euo pipefail

PREFIX="${RPHP_PHP_PREFIX:-$HOME/rphp-build/php-embed}"
SRC="$HOME/rphp-build/php-src"

mkdir -p "$(dirname "$PREFIX")"

if [ ! -d "$SRC" ]; then
  git clone --depth 1 --branch PHP-8.4 https://github.com/php/php-src.git "$SRC"
fi

cd "$SRC"

if [ ! -f Makefile ]; then
  ./buildconf --force
  ./configure \
    --prefix="$PREFIX" \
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
    --enable-pcre \
    --enable-spl \
    --enable-standard \
    --enable-tokenizer \
    --enable-date \
    --enable-ctype \
    --enable-iconv \
    --enable-fileinfo
fi

make -j "$(nproc)"
make install
