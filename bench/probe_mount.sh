#!/bin/sh
# Staged health probe + quick benchmark for a mounted Kraken volume. Every stage has a short
# deadline; the first failure aborts the rest, so a broken bridge costs seconds, not minutes.
#   bench/probe_mount.sh <mountpoint> [bigfile-rel-path] [tree-rel-path] [orig-bigfile]
M="${1:?mountpoint}"; BIG="${2:-OxygenNotIncluded.app/Contents/Game/OxygenNotIncluded.app/Contents/Resources/Data/sharedassets0.assets.resS}"
TREE="${3:-Microsoft Word.app}"; ORIG="${4:-/Applications/$BIG}"
run_timeout() {
    _secs="$1"; shift
    if command -v timeout >/dev/null 2>&1; then
        timeout "$_secs" "$@"
        return $?
    fi
    /usr/bin/python3 -c 'import subprocess, sys
try:
    sys.exit(subprocess.run(sys.argv[2:], timeout=float(sys.argv[1])).returncode)
except subprocess.TimeoutExpired:
    sys.exit(124)' "$_secs" "$@"
}
T() { _secs="$1"; shift; run_timeout "$_secs" "$@"; }
fail() { echo "ABORT: $*"; exit 1; }

printf "%-34s" "1 mount present";      T 3 sh -c 'mount | grep -qF " on $1 ("' _ "$M" && echo ok || fail "not mounted"
printf "%-34s" "2 ls root";            T 3 ls "$M" >/dev/null && echo ok || fail "ls hangs/fails"
printf "%-34s" "3 read sizes 4K..8M";  T 10 python3 - "$M/$BIG" <<'EOF' || fail "read broken"
import os, sys, signal
signal.alarm(8)
fd = os.open(sys.argv[1], os.O_RDONLY); bad = []
for sz in (4096, 65536, 131072, 1048576, 8388608):
    os.lseek(fd, 0, 0)
    try: n = len(os.read(fd, sz)); ok = n == sz
    except OSError as e: ok = False
    if not ok: bad.append(sz)
print("ok" if not bad else f"FAIL at {bad}"); sys.exit(1 if bad else 0)
EOF
printf "%-34s" "4 first 4 MB match original";  T 10 python3 -c "
import sys; a=open(sys.argv[1],'rb').read(4<<20); b=open(sys.argv[2],'rb').read(4<<20)
print('ok' if a==b and len(a)==4<<20 else 'DIFF'); sys.exit(0 if a==b else 1)" "$M/$BIG" "$ORIG" || fail "content differs"
printf "%-34s" "5 mmap+exec (tools/bin/zstd)"; T 10 sh -c '"$1/tools/bin/zstd" --version >/dev/null 2>&1' _ "$M" && echo ok || echo "FAIL (exec/mmap)"

printf "%-34s" "6 seq read, 15 s cap";  T 20 python3 - "$M/$BIG" <<'EOF'
import os, sys, time, signal
signal.alarm(18)
fd = os.open(sys.argv[1], os.O_RDONLY); t0 = time.time(); n = 0
while time.time() - t0 < 15:
    b = os.read(fd, 8 << 20)
    if not b: break
    n += len(b)
el = time.time() - t0; print(f"{n/1048576/el:.0f} MB/s ({n/1e9:.2f} GB in {el:.1f}s)")
EOF
printf "%-34s" "7 find -type f, 20 s cap"; /usr/bin/time -p sh -c 'run_t() { if command -v timeout >/dev/null 2>&1; then timeout "$@"; else /usr/bin/python3 -c "import subprocess,sys
try: sys.exit(subprocess.run(sys.argv[2:],timeout=float(sys.argv[1])).returncode)
except subprocess.TimeoutExpired: sys.exit(124)" "$@"; fi; }; run_t 20 sh -c '\''find "$1/$2" -type f | wc -l'\'' _ "$1" "$2"' _ "$M" "$TREE" 2>&1 | tr '\n' ' '; echo
printf "%-34s" "8 16-thread small files, 30 s cap"; T 35 python3 - "$M/$TREE" <<'EOF'
import os, sys, time, signal
from concurrent.futures import ThreadPoolExecutor
signal.alarm(33)
root = sys.argv[1]; t0 = time.time()
paths = [os.path.join(d, f) for d, _, fs in os.walk(root) for f in fs]
walk = time.time() - t0
def rd(p):
    try:
        with open(p, 'rb') as f:
            n = 0
            while time.time() - t0 < 28:
                b = f.read(1 << 20)
                if not b: return n
                n += len(b)
    except OSError: pass
    return 0
t1 = time.time()
with ThreadPoolExecutor(16) as ex: tot = sum(ex.map(rd, paths))
el = time.time() - t1
print(f"walk {walk:.2f}s; {len(paths)} files {tot/1e9:.2f} GB in {el:.2f}s = {tot/1048576/el:.0f} MB/s, {len(paths)/el:.0f} files/s")
EOF
exit 0
