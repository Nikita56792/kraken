#!/bin/sh
# Builds the read-only macFUSE front-end on the libfuse3 LOW-LEVEL API (fuse/kraken_ll.c).
# Requires macFUSE (libfuse3 in /usr/local) and the core staticlib.  SKIP_CARGO=1 reuses an existing staticlib.
set -e
cd "$(dirname "$0")/.."
[ -n "$SKIP_CARGO" ] || (cd core && cargo build --release)
clang -O2 -Wall -Wextra -mmacosx-version-min=26.5 -D_FILE_OFFSET_BITS=64 -I/usr/local/include -Ifuse fuse/kraken_ll.c \
  core/target/release/libkraken_core.a -L/usr/local/lib -lfuse3 \
  -framework Foundation -framework Security -lcompression -liconv -o fuse/kraken_ll
echo "built fuse/kraken_ll"
