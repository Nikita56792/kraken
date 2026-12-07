#!/bin/bash
# kill -9 of the daemon under the real supervisor in kext mode (scratch store, port 11251 or $KFS_PORT,
# no launchd job; needs the KrakenFS kext loaded). Usage: bench/kfs_kill9.sh <scratch dir>.
# A writer writes files and fsyncs each; a file counts as saved only when write+fsync+close all
# returned 0. After the kill the supervisor must clear the dead mount and
# remount; every saved file must then read back intact.
set -u
ROOT="$(cd "$(dirname "$0")/.." && pwd)"
K="$ROOT/core/target/release/kraken"
NFSBIN="$ROOT/nfs/target/release/kraken-nfs"
S="${1:?scratch dir}"
M="$S/Kill Test"
SUP=""
W=""
R=""
mounted() { mount | grep -F " on $M (krakenfs" >/dev/null; }
any_mounted() { mount | grep -F " on $M (" >/dev/null; }
cleanup() {
  [ -d "$S" ] && touch "$S/STOP" 2>/dev/null || true
  for p in "$W" "$R"; do
    if [ -n "$p" ] && kill -0 "$p" 2>/dev/null; then
      kill -TERM "$p" 2>/dev/null || true
      wait "$p" 2>/dev/null || true
    fi
  done
  if [ -n "$SUP" ] && kill -0 "$SUP" 2>/dev/null; then
    kill -TERM "$SUP" 2>/dev/null || true
    wait "$SUP" 2>/dev/null || true
  fi
  if any_mounted; then
    "$ROOT/bench/unmount_safe.sh" "$M" || true
  fi
}
trap cleanup EXIT
echo "kext loaded: $(/usr/bin/kmutil showloaded --bundle-identifier com.kraken.filesystems.krakenfs 2>/dev/null | grep -o '[0-9A-F]\{8\}-[0-9A-F-]\{27\}' | head -1)"
if any_mounted; then
  "$ROOT/bench/unmount_safe.sh" "$M" || { echo "FAIL: $M is still mounted; refusing rm -rf $S" >&2; exit 1; }
fi
if any_mounted; then
  echo "FAIL: $M is still mounted; refusing rm -rf $S" >&2
  exit 1
fi
[ -d "$S" ] && chmod -R u+w "$S"; rm -rf "$S"; mkdir -p "$S/cfg"
"$K" init "$S/store" >/dev/null || exit 1
cat > "$S/cfg/disk.toml" <<EOF
store = "$S/store"
mountpoint = "$M"
name = "Kill Test"
port = ${KFS_PORT:-11251}
profile = "balanced"
frontend = "kext"
EOF
# KFS_FEATURES="async-writes,neg-cache": disk.toml kext_features (kext build 8)
if [ -n "${KFS_FEATURES:-}" ]; then
  echo "kext_features = [$(echo "$KFS_FEATURES" | sed 's/[^,][^,]*/"&"/g')]" >> "$S/cfg/disk.toml"
fi
KRAKEN_NFS_BIN="$NFSBIN" "$K" --config "$S/cfg/disk.toml" disk serve > "$S/sup.log" 2>&1 &
SUP=$!
for i in $(seq 1 300); do mounted && break; /usr/bin/python3 -c 'import time; time.sleep(0.2)'; done
mounted || { echo "FAIL: not mounted"; cat "$S/sup.log"; exit 1; }
D1=$(pgrep -P "$SUP" | head -1)
echo "mounted, supervisor $SUP daemon $D1"

cat > "$S/writer.py" <<'EOF'
import os, sys, time, hashlib, errno
m, log, stop = sys.argv[1], sys.argv[2], sys.argv[3]
out = open(log, 'w', buffering=1)
i = 0
while not os.path.exists(stop):
    data = os.urandom(8 << 20) * 1  # 8 MiB, incompressible
    p = os.path.join(m, f"f{i:05d}.bin")
    try:
        fd = os.open(p, os.O_WRONLY | os.O_CREAT | os.O_TRUNC, 0o644)
        try:
            os.write(fd, data)
            os.fsync(fd)
        finally:
            os.close(fd)
        out.write(f"ok {i} {hashlib.sha256(data).hexdigest()}\n")
    except OSError as e:
        out.write(f"err {i} {errno.errorcode.get(e.errno, e.errno)}\n")
        time.sleep(0.2)
    i += 1
EOF
cat > "$S/reader.py" <<'EOF'
import os, sys, time
m, log, stop = sys.argv[1], sys.argv[2], sys.argv[3]
out = open(log, 'w', buffering=1)
p = os.path.join(m, "stable.bin")
want = open(p, 'rb').read()
f = open(p, 'rb')
while not os.path.exists(stop):
    try:
        f.seek(0); got = f.read()
        out.write("same\n" if got == want else "DIFF\n")
    except OSError as e:
        out.write(f"err {e.errno}\n")
        try:
            f = open(p, 'rb')
        except OSError:
            pass
    time.sleep(0.3)
EOF
head -c 50000000 /dev/urandom > "$M/stable.bin"; /usr/bin/python3 -c 'import os,sys;fd=os.open(sys.argv[1],os.O_RDONLY);os.fsync(fd);os.close(fd)' "$M/stable.bin"
/usr/bin/python3 "$S/writer.py" "$M" "$S/w.log" "$S/STOP" & W=$!
/usr/bin/python3 "$S/reader.py" "$M" "$S/r.log" "$S/STOP" & R=$!
/usr/bin/python3 -c 'import time; time.sleep(4)'
echo "kill -9 daemon $D1 (by pid)"; kill -9 "$D1"
T0=$(date +%s)
for i in $(seq 1 600); do
  D2=$(pgrep -P "$SUP" | head -1)
  [ -n "$D2" ] && [ "$D2" != "$D1" ] && mounted && break
  /usr/bin/python3 -c 'import time; time.sleep(0.2)'
done
echo "remounted: daemon $D2 after $(( $(date +%s) - T0 )) s"
/usr/bin/python3 -c 'import time; time.sleep(5)'
touch "$S/STOP"; wait "$W"; wait "$R"
echo "writer: $(grep -c '^ok' "$S/w.log") ok, $(grep -c '^err' "$S/w.log") errors: $(grep '^err' "$S/w.log" | awk '{print $3}' | sort | uniq -c | tr '\n' ' ')"
echo "reader: $(grep -c same "$S/r.log") same, $(grep -c DIFF "$S/r.log") DIFF, $(grep -c '^err' "$S/r.log") errors"
bad=0
while read -r st i h; do
  [ "$st" = ok ] || continue
  f="$M/$(printf 'f%05d.bin' "$i")"
  g=$(shasum -a 256 "$f" 2>/dev/null | awk '{print $1}')
  [ "$g" = "$h" ] || { echo "LOST: $f (saved ok, now ${g:-missing})"; bad=$((bad+1)); }
done < "$S/w.log"
echo "saved files verified, $bad lost"
kill -TERM "$SUP"; wait "$SUP"; echo "supervisor exit $?"
SUP=""
mounted && echo "FAIL: still mounted" || echo "unmounted"
"$K" fsck "$S/store" 2>&1 | tail -2
grep -iE "dead|exited|restart|mounted" "$S/sup.log" | tail -8
