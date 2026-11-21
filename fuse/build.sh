#!/bin/sh
# Builds the read-only macFUSE front-end. Requires macFUSE (libfuse3 in /usr/local) and the core staticlib.
set -e
cd "$(dirname "$0")/.."
(cd core && cargo build --release)
clang -O2 -mmacosx-version-min=26.5 -D_FILE_OFFSET_BITS=64 -I/usr/local/include -Ifuse fuse/kraken_fuse.c \
  core/target/release/libkraken_core.a -L/usr/local/lib -lfuse3 \
  -framework Foundation -framework Security -lcompression -liconv -o fuse/kraken_fuse
echo "built fuse/kraken_fuse"
