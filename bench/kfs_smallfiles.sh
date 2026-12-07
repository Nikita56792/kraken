#!/bin/bash
# bench/kfs_smallfiles.sh <scratch dir> [extra mount opts] [runs]: ditto /Applications/Utilities into a fresh kfs mount
set -u
L="${1:?scratch dir}"
OPTS="${2:-}"
RUNS="${3:-3}"
ROOT="$(cd "$(dirname "$0")/.." && pwd)"
P=""
is_mounted() { mount | grep -qF " on $L/mnt ("; }
cleanup() {
  if [ -n "$P" ] && kill -0 "$P" 2>/dev/null; then
    kill -TERM "$P" 2>/dev/null || true
    wait "$P" 2>/dev/null || true
  fi
  if is_mounted; then
    "$ROOT/bench/unmount_safe.sh" "$L/mnt" || true
  fi
  if is_mounted; then
    echo "WARN: $L/mnt is still mounted; skipping rm -rf $L" >&2
  elif [ -d "$L" ]; then
    chmod -R u+w "$L" 2>/dev/null || true
    rm -rf "$L"
  fi
}
trap cleanup EXIT
if is_mounted; then
  "$ROOT/bench/unmount_safe.sh" "$L/mnt" || { echo "FAIL: $L/mnt is still mounted; refusing rm -rf $L" >&2; exit 1; }
fi
if is_mounted; then
  echo "FAIL: $L/mnt is still mounted; refusing rm -rf $L" >&2
  exit 1
fi
[ -d "$L" ] && chmod -R u+w "$L"; rm -rf "$L"; mkdir -p "$L/mnt"
"$ROOT/core/target/release/kraken" init "$L/store" >/dev/null
KRAKENFS_EXTRA_OPTS="$OPTS" "$ROOT/nfs/target/release/kraken-nfs" "$L/store" --auto --frontend kfs --mountpoint "$L/mnt" --volname SF >> "$L/log" 2>&1 & P=$!
for i in $(seq 1 100); do mount | grep -qF " on $L/mnt (krakenfs" && break; /usr/bin/python3 -c 'import time; time.sleep(0.1)'; done
mount | grep -qF " on $L/mnt (krakenfs" || { echo "FAIL: $L/mnt did not mount" >&2; cat "$L/log" >&2; exit 1; }
for r in $(seq 1 "$RUNS"); do
  T0=$(/usr/bin/python3 -c 'import time;print(time.time())')
  ditto /Applications/Utilities "$L/mnt/u$r"
  /usr/bin/python3 -c 'import sys,time;print("run %s: ditto %.2fs"%(sys.argv[1],time.time()-float(sys.argv[2])))' "$r" "$T0"
done
