#!/bin/sh
# Mounts a Kraken store as a read-write volume via the NFS-loopback front-end (no kext, no sudo).
#   nfs/kraken-mount.sh <store> [mountpoint=~/KrakenVol] [port=11111]
#   nfs/kraken-mount.sh --umount [mountpoint]
# Env: KRAKEN_PROFILE=max|balanced|eco (default balanced), KRAKEN_SEAL_AFTER=secs (default 30)
set -e
DIR="$(cd "$(dirname "$0")" && pwd)"
BIN="$DIR/target/release/kraken-nfs"
if [ "$1" = "--umount" ]; then
  MNT="${2:-$HOME/KrakenVol}"
  # Stop only the server behind this mountpoint: its port is recorded at mount time in
  # <mountpoint>/.. sibling file "<mountpoint>.kraken-port" (the mount table does not show it).
  PORT=$(cat "$MNT.kraken-port" 2>/dev/null || echo "${3:-}")
  umount "$MNT" 2>/dev/null || diskutil unmount "$MNT" >/dev/null 2>&1 || true
  if [ -n "$PORT" ]; then pkill -INT -f "kraken-nfs .*--port $PORT( |$)" 2>/dev/null || true; rm -f "$MNT.kraken-port"
  else echo "note: unknown server port for $MNT (pass it as the 3rd argument); kraken-nfs left running" >&2; fi
  echo "unmounted $MNT"; exit 0
fi
[ "$1" = "--no-build" ] && { NO_BUILD=1; shift; }
STORE="${1:?store path required}"; MNT="${2:-$HOME/KrakenVol}"; PORT="${3:-11111}"
[ -x "$BIN" ] || { [ -n "$NO_BUILD" ] && { echo "kraken-nfs is not built: run 'cd $DIR && cargo build --release'" >&2; exit 1; }; (cd "$DIR" && cargo build --release); }
mkdir -p "$MNT"
if ! pgrep -f "kraken-nfs $STORE --port $PORT" >/dev/null; then
  nohup "$BIN" "$STORE" --port "$PORT" --profile "${KRAKEN_PROFILE:-balanced}" --seal-after "${KRAKEN_SEAL_AFTER:-30}" > "$HOME/Library/Logs/kraken-nfs.log" 2>&1 &
  for i in 1 2 3 4 5 6 7 8 9 10; do sleep 0.3; nc -z 127.0.0.1 "$PORT" 2>/dev/null && break; done
fi
# locallocks: flock/fcntl locks are handled by the kernel client (single-client loopback volume);
# soft: a wedged server fails calls instead of hanging processes forever.
mount_nfs -o vers=3,tcp,port="$PORT",mountport="$PORT",locallocks,soft,rsize=1048576,wsize=1048576,readahead=64,rdirplus 127.0.0.1:/ "$MNT"
echo "$PORT" > "$MNT.kraken-port"
echo "mounted $STORE at $MNT (read-write). Unmount: $0 --umount $MNT"
