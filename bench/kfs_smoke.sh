#!/bin/bash
# End-to-end check of `kraken-nfs --frontend kfs` on a real mount (needs the KrakenFS kext
# loaded: /dev/krakenfs0, and mount_krakenfs installed). Everything happens in a scratch
# directory with a scratch store; the user's Kraken Disk is never touched. Prints a
# PASS/FAIL table; exit status = number of FAILs.
#
#   bench/kfs_smoke.sh [scratch-dir]
#
# Env: KFS_SRC     tree copied with ditto (default /Applications/Utilities; e.g. VS Code.app)
#      KFS_BIG_MB  big file for the read-speed rows (default 1024)
#      KFS_FRONTEND kfs (default) | macfuse (a `--features macfuse` build on macFUSE)
#      KFS_BIN / KFS_KRAKEN  kraken-nfs / kraken binaries (default: this checkout's release builds)
#      KFS_KEEP=1  keep the scratch directory
set -u
ROOT="$(cd "$(dirname "$0")/.." && pwd)"
S="${1:-${TMPDIR:-/tmp}/kfs-smoke.$$}"
SRC="${KFS_SRC:-/Applications/Utilities}"
BIG_MB="${KFS_BIG_MB:-1024}"
FE="${KFS_FRONTEND:-kfs}"
BIN="${KFS_BIN:-$ROOT/nfs/target/release/kraken-nfs}"
KRAKEN="${KFS_KRAKEN:-$ROOT/core/target/release/kraken}"
PY=/usr/bin/python3
mkdir -p "$S" && S="$(cd "$S" && pwd -P)"
M="$S/mnt"; STORE="$S/store"; LOG="$S/server.log"; RES="$S/results.txt"
: > "$RES"
# macOS CPython has no os.*xattr (Linux only): a ctypes helper every snippet imports.
export PYTHONPATH="$S"
cat > "$S/xa.py" <<'EOF'
import ctypes, os
_c = ctypes.CDLL(None, use_errno=True)
for _f, _a in (('getxattr', [ctypes.c_char_p, ctypes.c_char_p, ctypes.c_void_p, ctypes.c_size_t, ctypes.c_uint32, ctypes.c_int]),
               ('setxattr', [ctypes.c_char_p, ctypes.c_char_p, ctypes.c_void_p, ctypes.c_size_t, ctypes.c_uint32, ctypes.c_int]),
               ('listxattr', [ctypes.c_char_p, ctypes.c_void_p, ctypes.c_size_t, ctypes.c_int]),
               ('removexattr', [ctypes.c_char_p, ctypes.c_char_p, ctypes.c_int])):
    getattr(_c, _f).argtypes = _a
    getattr(_c, _f).restype = ctypes.c_ssize_t
XATTR_NOFOLLOW, XATTR_CREATE, XATTR_REPLACE = 1, 2, 4
def _chk(n):
    if n < 0:
        e = ctypes.get_errno(); raise OSError(e, os.strerror(e))
    return n
def listxattr(p, follow=True):
    o = 0 if follow else XATTR_NOFOLLOW
    n = _chk(_c.listxattr(p.encode(), None, 0, o)); b = ctypes.create_string_buffer(n + 1)
    n = _chk(_c.listxattr(p.encode(), b, n, o))
    return [x.decode() for x in b.raw[:n].split(b'\0') if x]
def getxattr(p, name, follow=True):
    o = 0 if follow else XATTR_NOFOLLOW
    n = _chk(_c.getxattr(p.encode(), name.encode(), None, 0, 0, o)); b = ctypes.create_string_buffer(n + 1)
    n = _chk(_c.getxattr(p.encode(), name.encode(), b, n, 0, o))  # before b.raw is read
    return b.raw[:n]
def setxattr(p, name, value, flags=0):
    _chk(_c.setxattr(p.encode(), name.encode(), value, len(value), 0, flags))
def removexattr(p, name):
    _chk(_c.removexattr(p.encode(), name.encode(), 0))
EOF
echo "kext loaded: $(/usr/bin/kmutil showloaded --bundle-identifier com.kraken.filesystems.krakenfs 2>/dev/null | grep -o '[0-9A-F]\{8\}-[0-9A-F-]\{27\}' | head -1)"
PID=""

row() { printf '%s\t%s\t%s\n' "$1" "$2" "$3" >> "$RES"; printf '%-38s %-5s %s\n' "$1" "$2" "$3"; }
check() { # check "name" command... : PASS if it exits 0 (its last output line is the detail)
  local name="$1"; shift
  local out; out="$("$@" 2>&1)"; local rc=$?
  local detail; detail="$(printf '%s' "$out" | tail -1 | cut -c1-110)"
  if [ $rc -eq 0 ]; then row "$name" PASS "$detail"; else row "$name" FAIL "$detail"; printf '%s\n' "$out" | tail -20 | sed 's/^/    /'; fi
}
stop_check() { # stop_server must run in this shell (it waits for its child), not in $(...)
  stop_server > "$S/stop.out" 2>&1
  if [ $? -eq 0 ]; then row "$1" PASS "exit 0, unmounted"; else row "$1" FAIL "$(tail -1 "$S/stop.out")"; fi
}
mounted() { [ -d "$1" ] && [ "$(stat -f %d "$1" 2>/dev/null)" != "$(stat -f %d "$(dirname "$1")" 2>/dev/null)" ]; }
start_server() {
  "$BIN" "$STORE" --auto --status-every 1 --frontend "$FE" --mountpoint "$M" --volname KfsSmoke >> "$LOG" 2>&1 &
  PID=$!
  for _ in $(seq 1 300); do mounted "$M" && return 0; kill -0 "$PID" 2>/dev/null || break; sleep 0.1; done
  return 1
}
stop_server() { # SIGTERM our own server only; exit status must be 0 and the mount gone
  [ -n "$PID" ] || return 0
  kill -TERM "$PID" 2>/dev/null
  local rc=0
  for _ in $(seq 1 600); do kill -0 "$PID" 2>/dev/null || break; sleep 0.1; done
  if kill -0 "$PID" 2>/dev/null; then echo "server $PID did not exit within 60 s"; kill -KILL "$PID"; rc=1; fi
  wait "$PID"; local st=$?; PID=""
  [ $st -eq 0 ] || { echo "server exit status $st"; rc=1; }
  mounted "$M" && { echo "still mounted"; rc=1; }
  return $rc
}
run_timeout() {
  local secs="$1"; shift
  if command -v timeout >/dev/null 2>&1; then
    timeout "$secs" "$@"
    return $?
  fi
  "$PY" -c 'import subprocess, sys
try:
    sys.exit(subprocess.run(sys.argv[2:], timeout=float(sys.argv[1])).returncode)
except subprocess.TimeoutExpired:
    sys.exit(124)' "$secs" "$@"
}
cleanup() {
  [ -n "$PID" ] && stop_server >/dev/null 2>&1
  mounted "$M" && run_timeout 10 umount "$M" 2>/dev/null
  [ "${KFS_KEEP:-0}" = 1 ] || rm -rf "$S"
}
trap cleanup EXIT
backlog_zero() { # wait until the real-time ingest has sealed everything (≤ 180 s)
  for _ in $(seq 1 360); do
    $PY -c "import json,sys; s=json.load(open(sys.argv[1])); sys.exit(0 if s['ingest_backlog_files']==0 else 1)" "$STORE/status.json" 2>/dev/null && return 0
    sleep 0.5
  done; return 1
}

echo "kfs smoke test: frontend $FE, scratch $S, source $SRC, big file $BIG_MB MB"
# ---------------------------------------------------------------- preflight
[ -x "$BIN" ] || { echo "no $BIN (cargo build --release in nfs/)"; exit 1; }
[ -x "$KRAKEN" ] || { echo "no $KRAKEN (cargo build --release in core/)"; exit 1; }
if [ "$FE" = kfs ] && [ ! -e /dev/krakenfs0 ]; then echo "no /dev/krakenfs0: the KrakenFS kext is not loaded"; exit 1; fi
[ -d "$SRC" ] || { echo "no source tree $SRC"; exit 1; }

# ---------------------------------------------------------------- fixtures on the internal SSD
F="$S/fixtures"; mkdir -p "$F/sub" "$M"
$PY - "$F" <<'EOF'
import os, sys, plistlib, xa
d = sys.argv[1]
def w(p, b): open(os.path.join(d, p), 'wb').write(b)
w('plain.txt', b'hello kfs\n' * 1000)
w('quarantined.dmg', os.urandom(100_000))
xa.setxattr(os.path.join(d, 'quarantined.dmg'), 'com.apple.quarantine', b'0083;66f00000;Safari;9A1B2C3D-0000-0000-0000-000000000000')
w('tagged.txt', b'tags')
tags = plistlib.dumps(['Red\n6', 'Work'], fmt=plistlib.FMT_BINARY)
xa.setxattr(os.path.join(d, 'tagged.txt'), 'com.apple.metadata:_kMDItemUserTags', tags)
xa.setxattr(os.path.join(d, 'tagged.txt'), 'com.apple.FinderInfo', b'\0' * 9 + b'\x0c' + b'\0' * 22)
w('forked.rsrc', b'data fork')
fork = bytes((i * 131 + 7) % 256 for i in range(300_000))  # > the kernel's 128 KiB chunk
xa.setxattr(os.path.join(d, 'forked.rsrc'), 'com.apple.ResourceFork', fork)
w('sub/big-xattr.bin', b'x')
xa.setxattr(os.path.join(d, 'sub/big-xattr.bin'), 'user.big', os.urandom(200_000))
os.symlink('plain.txt', os.path.join(d, 'link-to-plain'))
os.symlink('/nonexistent/target', os.path.join(d, 'dangling'))
os.chmod(os.path.join(d, 'plain.txt'), 0o640)
EOF
chflags hidden "$F/sub/big-xattr.bin"
cp "$KRAKEN" "$F/kraken-copy"; printf '#!/bin/sh\necho script-ok "$@"\n' > "$F/script.sh"; chmod 755 "$F/script.sh"
$PY - "$S/big.src" "$SRC" "$BIG_MB" <<'EOF'
# A big file with the compressibility of real application data: the source tree's files concatenated.
import os, sys
out, src, mb = sys.argv[1], sys.argv[2], int(sys.argv[3])
want, n = mb << 20, 0
with open(out, 'wb') as o:
    while n < want:
        before = n
        for dp, _, fs in os.walk(src):
            for f in fs:
                p = os.path.join(dp, f)
                if os.path.islink(p): continue
                try: b = open(p, 'rb').read(want - n)
                except OSError: continue
                o.write(b); n += len(b)
                if n >= want: break
            if n >= want: break
        if n == before: o.write(b'\0' * (want - n)); n = want
EOF

# ---------------------------------------------------------------- mount
check "init scratch store" "$KRAKEN" init "$STORE"
if start_server; then row "mount ($FE)" PASS "$(mount | grep -F " $M " | head -1 | cut -c1-100)"; else row "mount ($FE)" FAIL "see $LOG"; tail -20 "$LOG"; exit 1; fi
check "statfs" $PY -c "
import os, sys; s = os.statvfs(sys.argv[1])
assert s.f_blocks > 0 and s.f_bavail > 0 and s.f_bsize > 0, s
print(f'{s.f_blocks * s.f_frsize / 1e9:.1f} GB total, {s.f_bavail * s.f_frsize / 1e9:.1f} GB free, bsize {s.f_bsize}')" "$M"

# ---------------------------------------------------------------- copies
check "ditto fixtures" ditto "$F" "$M/fixtures"
tree_copy() { local t0 t1; t0=$($PY -c 'import time; print(time.time())'); ditto "$SRC" "$M/tree" || return 1; t1=$($PY -c 'import time; print(time.time())')
  $PY -c "import sys,os; t=float(sys.argv[2])-float(sys.argv[1]); n=sum(len(f) for _,_,f in os.walk(sys.argv[3])); print(f'{n} files in {t:.1f} s ({n/t:.0f} files/s)')" "$t0" "$t1" "$M/tree"; }
check "ditto tree (small-file copy time)" tree_copy
# The same ditto onto the internal SSD: the time baseline, and the reference the mounted copy
# is verified against (ditto itself does not keep every attribute of every source file).
check "ditto tree to internal SSD (baseline)" bash -c 't0=$("$1" -c "import time;print(time.time())"); ditto "$2" "$3" && "$1" -c "import time,sys; print(f\"{time.time()-float(sys.argv[1]):.1f} s\")" "$t0"' _ "$PY" "$SRC" "$S/tree-ssd"

# ---------------------------------------------------------------- verification
VERIFY=$(cat <<'EOF'
import os, sys, hashlib, stat, xa
from concurrent.futures import ThreadPoolExecutor
src, dst = sys.argv[1], sys.argv[2]
IGNORE = {'com.apple.provenance', 'com.apple.macl', 'com.apple.rootless', 'com.apple.lastuseddate#PS'}
def sha(p):
    h = hashlib.sha256()
    with open(p, 'rb') as f:
        while b := f.read(1 << 20): h.update(b)
    return h.hexdigest()
def xattrs_of(p):
    try: names = xa.listxattr(p, follow=False)
    except OSError: return {}
    return {n: xa.getxattr(p, n, follow=False) for n in names if n not in IGNORE}
bad, files, xattrs, entries = [], [], 0, 0
for dp, dns, fns in os.walk(src):
    rel = os.path.relpath(dp, src)
    for n in dns + fns:
        entries += 1
        a, b = os.path.join(dp, n), os.path.join(dst, rel, n)
        try: sa, sb = os.lstat(a), os.lstat(b)
        except OSError as e: bad.append(f'{b}: {e}'); continue
        if stat.S_IFMT(sa.st_mode) != stat.S_IFMT(sb.st_mode) or (sa.st_mode & 0o7777) != (sb.st_mode & 0o7777):
            bad.append(f'{b}: mode {oct(sa.st_mode)} != {oct(sb.st_mode)}')
        if stat.S_ISLNK(sa.st_mode):
            if os.readlink(a) != os.readlink(b): bad.append(f'{b}: link target')
        elif stat.S_ISREG(sa.st_mode):
            if sa.st_size != sb.st_size: bad.append(f'{b}: size {sa.st_size} != {sb.st_size}')
            else: files.append((a, b))
        # ditto keeps no symlink times on any file system (APFS included): not compared.
        if int(sa.st_mtime) != int(sb.st_mtime) and not stat.S_ISDIR(sa.st_mode) and not stat.S_ISLNK(sa.st_mode): bad.append(f'{b}: mtime')
        xs, xd = xattrs_of(a), xattrs_of(b)
        for x in (xs, xd):  # re-stamped by macOS on copy (see the quarantine row): flags + UUID only
            if 'com.apple.quarantine' in x:
                q = x['com.apple.quarantine'].split(b';'); x['com.apple.quarantine'] = q[0] + b';' + q[-1]
        xattrs += len(xs)
        if xs != xd: bad.append(f'{b}: xattrs {sorted(xs)} != {sorted(xd)}' + (' (values differ)' if set(xs) == set(xd) else ''))
    try:
        la = sorted(os.listdir(dp)); lb = sorted(os.listdir(os.path.join(dst, rel)))
        if la != lb: bad.append(f'{rel}: listing differs: {sorted(set(la) ^ set(lb))[:5]}')
    except OSError as e: bad.append(f'{rel}: {e}')
def cmp(ab):
    return None if sha(ab[0]) == sha(ab[1]) else ab[1]
with ThreadPoolExecutor(8) as ex:
    bad += [f'{p}: SHA-256 differs' for p in ex.map(cmp, files) if p]
for b in bad[:20]: print(b)
print(f'{entries} entries, {len(files)} files hashed, {xattrs} xattrs compared, {len(bad)} problems')
sys.exit(1 if bad else 0)
EOF
)
check "verify fixtures (SHA-256, modes, xattrs)" $PY -c "$VERIFY" "$F" "$M/fixtures"
check "verify tree (SHA-256, modes, xattrs)" $PY -c "$VERIFY" "$S/tree-ssd" "$M/tree"
rm -rf "$S/tree-ssd"
# macOS' quarantine policy re-stamps a copied quarantine (time, agent) on this volume; what
# Gatekeeper relies on — the flags and the event UUID — must survive.
check "quarantine xattr (flags + UUID kept)" bash -c 'xattr -p com.apple.quarantine "$1" | grep -Eq "^0083;[0-9a-f]+;[^;]*;9A1B2C3D-0000-0000-0000-000000000000" && xattr -p com.apple.quarantine "$1"' _ "$M/fixtures/quarantined.dmg"
check "Finder tags (mdls-free: xattr plist)" $PY -c "
import xa, plistlib, sys; t = plistlib.loads(xa.getxattr(sys.argv[1], 'com.apple.metadata:_kMDItemUserTags'))
assert t == ['Red\n6', 'Work'], t; print(t)" "$M/fixtures/tagged.txt"
check "resource fork (xattr + ..namedfork/rsrc)" $PY -c "
import os, sys, xa
p = sys.argv[1]; want = bytes((i * 131 + 7) % 256 for i in range(300_000))
assert xa.getxattr(p, 'com.apple.ResourceFork') == want, 'xattr'
assert open(p + '/..namedfork/rsrc', 'rb').read() == want, 'namedfork read (chunked, positions)'
q = sys.argv[2]; open(q, 'wb').write(b'data')
open(q + '/..namedfork/rsrc', 'wb').write(want[:150_000] + b'Z' * 70_000)
assert xa.getxattr(q, 'com.apple.ResourceFork') == want[:150_000] + b'Z' * 70_000, 'namedfork write'
print('300000-byte fork read through both paths, 220000-byte fork written through ..namedfork')" "$M/fixtures/forked.rsrc" "$M/fork-written"
check "xattr flags (CREATE/REPLACE, ENOATTR)" $PY -c "
import sys, errno, xa
p = sys.argv[1]
xa.setxattr(p, 'user.k', b'1', xa.XATTR_CREATE)
try: xa.setxattr(p, 'user.k', b'2', xa.XATTR_CREATE); raise SystemExit('CREATE on existing succeeded')
except OSError as e: assert e.errno == errno.EEXIST, e
try: xa.setxattr(p, 'user.none', b'2', xa.XATTR_REPLACE); raise SystemExit('REPLACE on missing succeeded')
except OSError as e: assert e.errno == errno.ENOATTR, e
xa.removexattr(p, 'user.k')
try: xa.getxattr(p, 'user.k'); raise SystemExit('removed xattr still there')
except OSError as e: assert e.errno == errno.ENOATTR, e
print('ok')" "$M/fixtures/plain.txt"
check "chflags hidden kept" bash -c 'ls -lO "$1" | grep -q hidden && echo hidden' _ "$M/fixtures/sub/big-xattr.bin"
# Creation time: settable (setattrlist ATTR_CMN_CRTIME, what SetFile/Finder use) and kept. (ditto
# carries it only through an APFS clone — onto any other volume, APFS or HFS+ images included,
# the copy gets a new one; so a ditto copy is not the reference here.)
echo crtime > "$M/crtime.txt"
if SetFile -d "01/02/2003 04:05:06" "$M/crtime.txt" 2>/dev/null; then
  CT=$(stat -f %B "$M/crtime.txt"); CT_WANT=$(date -j -f "%m/%d/%Y %H:%M:%S" "01/02/2003 04:05:06" +%s)
  if [ "$CT" = "$CT_WANT" ]; then row "creation time settable + kept" PASS "$CT"; else row "creation time settable + kept" FAIL "got $CT, want $CT_WANT"; fi
else row "creation time settable + kept" INFO "SetFile not available"; fi
check "no ._ AppleDouble files" bash -c 'n=$(find "$1" -name "._*" | wc -l | tr -d " "); [ "$n" = 0 ] && echo 0' _ "$M"

# ---------------------------------------------------------------- exec, mmap
check "exec Mach-O + script from the mount" bash -c '"$1" --version && "$2" ok' _ "$M/fixtures/kraken-copy" "$M/fixtures/script.sh"
APPBIN=$(find "$M/tree" -path '*/Contents/MacOS/*' -type f -perm -u+x 2>/dev/null | head -1)
if [ -n "$APPBIN" ]; then check "app binary maps (otool -L)" bash -c 'otool -L "$1" | head -2 | tail -1' _ "$APPBIN"; fi
check "mmap read + MAP_SHARED write" $PY -c "
import mmap, os, sys, hashlib
src = sys.argv[1]; p = sys.argv[2] + '/mm.bin'
with open(src, 'rb') as f, mmap.mmap(f.fileno(), 0, prot=mmap.PROT_READ) as m:
    assert hashlib.sha256(m).digest() == hashlib.sha256(open(src, 'rb').read()).digest()
with open(p, 'wb') as f: f.truncate(8 << 20)
with open(p, 'r+b') as f, mmap.mmap(f.fileno(), 8 << 20) as m:
    for i in range(0, 8 << 20, 4096): m[i:i + 8] = i.to_bytes(8, 'little')
    m.flush()
d = open(p, 'rb').read()
assert all(d[i:i + 8] == i.to_bytes(8, 'little') for i in range(0, 8 << 20, 4096))
print('mmap ok')" "$M/fixtures/quarantined.dmg" "$M"

# ---------------------------------------------------------------- namespace
# Kext build 10 (sysctl counters.clones) with a daemon that asks for them: renamex_np and
# clonefile must work; before, they must be refused cleanly.
KFS_B10=0; sysctl -n vfs.generic.krakenfs.counters.clones >/dev/null 2>&1 && grep -q "kfs_clone" "$LOG" && KFS_B10=1
export KFS_B10
check "renames (case-only, replace, EXCL, SWAP)" $PY -c "
import os, sys, ctypes, errno
strict = os.environ.get('KFS_B10') == '1'
d = sys.argv[1] + '/ren'; os.mkdir(d)
def w(n, b): open(f'{d}/{n}', 'wb').write(b)
def r(n): return open(f'{d}/{n}', 'rb').read()
w('a', b'A'); w('b', b'B')
os.rename(f'{d}/a', f'{d}/A'); assert 'A' in os.listdir(d) and 'a' not in os.listdir(d), os.listdir(d)
assert r('a') == b'A'  # case-insensitive
os.rename(f'{d}/A', f'{d}/b'); assert r('b') == b'A' and sorted(os.listdir(d)) == ['b']
libc = ctypes.CDLL(None, use_errno=True)
w('c', b'C')
assert libc.renamex_np(f'{d}/c'.encode(), f'{d}/b'.encode(), 4) != 0 and ctypes.get_errno() == errno.EEXIST, 'EXCL'
rc = libc.renamex_np(f'{d}/c'.encode(), f'{d}/c2'.encode(), 4); e = ctypes.get_errno()
if rc == 0: excl = 'EXCL ok'
else:  # before kext build 10: refused cleanly, nothing moved
    assert not strict, ('EXCL refused on build 10', errno.errorcode[e])
    assert e in (errno.ENOTSUP, errno.EINVAL) and r('c') == b'C', (e, 'EXCL refused but files changed'); excl = f'EXCL to a new name refused ({errno.errorcode[e]})'
    os.rename(f'{d}/c', f'{d}/c2')
rc = libc.renamex_np(f'{d}/c2'.encode(), f'{d}/b'.encode(), 2); e = ctypes.get_errno()
if rc == 0: assert r('b') == b'C' and r('c2') == b'A', 'SWAP result'; how = 'swapped'
else:
    assert not strict, ('SWAP refused on build 10', errno.errorcode[e])
    assert e in (errno.ENOTSUP, errno.EINVAL) and r('b') == b'A' and r('c2') == b'C', (e, 'SWAP refused but files changed'); how = f'SWAP refused ({errno.errorcode[e]}), files intact'
if strict:  # a directory and a file swap too
    os.mkdir(f'{d}/dir'); w('dir/in', b'I')
    assert libc.renamex_np(f'{d}/dir'.encode(), f'{d}/b'.encode(), 2) == 0, errno.errorcode[ctypes.get_errno()]
    assert r('b/in') == b'I' and r('dir') == b'C', 'dir <-> file swap'
print('ok;', excl + ';', how)" "$M"
check "clonefile (file, symlink, folder; cp -c, FileManager)" $PY -c "
import os, sys, ctypes, errno, subprocess, hashlib, xa
strict = os.environ.get('KFS_B10') == '1'
m, src = sys.argv[1], sys.argv[2]
libc = ctypes.CDLL(None, use_errno=True)
libc.clonefile.argtypes = [ctypes.c_char_p, ctypes.c_char_p, ctypes.c_uint32]
d = m + '/cl'; os.mkdir(d)
data = open(src, 'rb').read(20 << 20)
open(f'{d}/f', 'wb').write(data); os.chmod(f'{d}/f', 0o640); xa.setxattr(f'{d}/f', 'user.tag', b'red')
os.utime(f'{d}/f', (1_000_000_000, 1_000_000_000))
rc = libc.clonefile(f'{d}/f'.encode(), f'{d}/g'.encode(), 0); e = ctypes.get_errno()
if rc != 0:
    assert not strict, ('clonefile refused on build 10', errno.errorcode[e])
    assert e == errno.ENOTSUP and not os.path.exists(f'{d}/g'), errno.errorcode[e]
    print('refused (ENOTSUP) before kext build 10'); raise SystemExit(0)
sg, sf = os.stat(f'{d}/g'), os.stat(f'{d}/f')
assert open(f'{d}/g', 'rb').read() == data and xa.getxattr(f'{d}/g', 'user.tag') == b'red'
assert (sg.st_mode & 0o7777, int(sg.st_mtime)) == (0o640, 1_000_000_000), (oct(sg.st_mode), sg.st_mtime)
assert sg.st_ino != sf.st_ino
open(f'{d}/g', 'r+b').write(b'CHANGED'); assert open(f'{d}/f', 'rb').read() == data, 'clone is independent'
os.symlink('f', f'{d}/l'); assert libc.clonefile(f'{d}/l'.encode(), f'{d}/l2'.encode(), 1) == 0 and os.readlink(f'{d}/l2') == 'f'
os.makedirs(f'{d}/tree/sub'); open(f'{d}/tree/sub/x', 'wb').write(b'X' * 100000); os.symlink('sub/x', f'{d}/tree/lnk')
assert libc.clonefile(f'{d}/tree'.encode(), f'{d}/tree2'.encode(), 0) == 0, errno.errorcode[ctypes.get_errno()]
assert open(f'{d}/tree2/sub/x', 'rb').read() == b'X' * 100000 and os.readlink(f'{d}/tree2/lnk') == 'sub/x'
assert libc.clonefile(f'{d}/f'.encode(), f'{d}/g'.encode(), 0) != 0 and ctypes.get_errno() == errno.EEXIST
subprocess.run(['/bin/cp', '-c', f'{d}/f', f'{d}/cpc'], check=True); assert open(f'{d}/cpc', 'rb').read() == data
subprocess.run(['/usr/bin/swift', '-e', 'import Foundation; try! FileManager.default.copyItem(atPath: CommandLine.arguments[1], toPath: CommandLine.arguments[2])', f'{d}/tree', f'{d}/tree3'], check=True, capture_output=True)
assert open(f'{d}/tree3/sub/x', 'rb').read() == b'X' * 100000
print('ok; file, symlink, folder, cp -c, FileManager')" "$M" "$S/big.src"
check "long names (255 characters, 398+ bytes)" $PY -c "
import os, sys, subprocess
strict = os.environ.get('KFS_B10') == '1'
d = sys.argv[1] + '/long'; os.mkdir(d)
title = 'Стресс в образовательной среде и его влияние на академическую успешность и психологическое благополучие обучающихся ' * 2
title = title[:228] + '.pdf'
try:
    open(f'{d}/{title}', 'wb').write(b'pdf')
except OSError as e:
    assert not strict, ('long name refused on build 10', e)
    print('refused before kext build 10:', e.strerror); raise SystemExit(0)
assert title in os.listdir(d) and open(f'{d}/{title}', 'rb').read() == b'pdf'
assert os.path.exists(f'{d}/{title.upper()}'), 'case-insensitive'
os.makedirs(f'{d}/src'); open(f'{d}/src/{title}', 'wb').write(b'x')
subprocess.run(['/usr/bin/ditto', f'{d}/src', f'{d}/copy'], check=True)
assert open(f'{d}/copy/{title}', 'rb').read() == b'x'
try: open(f'{d}/' + 'я' * 256, 'wb'); raise SystemExit('256 characters accepted')
except OSError as e: assert e.errno == 63, e
print(f'ok; {len(title.encode())} bytes, {len(title)} characters')" "$M"
check "hard links, symlinks" $PY -c "
import os, sys
d = sys.argv[1]; open(f'{d}/h1', 'wb').write(b'same')
os.link(f'{d}/h1', f'{d}/h2'); assert os.stat(f'{d}/h1').st_nlink == 2 and os.stat(f'{d}/h1').st_ino == os.stat(f'{d}/h2').st_ino
open(f'{d}/h2', 'ab').write(b'!'); assert open(f'{d}/h1', 'rb').read() == b'same!'
os.unlink(f'{d}/h1'); assert os.stat(f'{d}/h2').st_nlink == 1
os.symlink('h2', f'{d}/s'); assert os.readlink(f'{d}/s') == 'h2' and open(f'{d}/s', 'rb').read() == b'same!'
assert os.path.islink(f'{d}/fixtures/dangling') and not os.path.exists(f'{d}/fixtures/dangling')
print('ok')" "$M"
check "unlink / replace while open" $PY -c "
import os, sys
d = sys.argv[1]; open(f'{d}/tmpf', 'wb').write(b'x' * 100000)
f = open(f'{d}/tmpf', 'rb'); os.unlink(f'{d}/tmpf')
assert f.read() == b'x' * 100000 and not os.path.exists(f'{d}/tmpf'); f.close()
open(f'{d}/doc', 'wb').write(b'old'); g = open(f'{d}/doc', 'rb')
open(f'{d}/doc.new', 'wb').write(b'new'); os.rename(f'{d}/doc.new', f'{d}/doc')
assert g.read() == b'old' and open(f'{d}/doc', 'rb').read() == b'new'
print('ok')" "$M"
check "rm -rf tree (then empty)" bash -c 'cp -R "$1" "$2" && rm -rf "$2" && [ ! -e "$2" ] && echo ok' _ "$M/fixtures" "$M/todelete"

# ---------------------------------------------------------------- big file: speed
check "write big file ($BIG_MB MB)" bash -c 't0=$("$1" -c "import time;print(time.time())"); cp "$2" "$3" && "$1" -c "import time,sys; t=time.time()-float(sys.argv[1]); print(f\"{int(sys.argv[2])/t:.0f} MB/s\")" "$t0" "$4"' _ "$PY" "$S/big.src" "$M/big.bin" "$BIG_MB"
check "real-time ingest drained" backlog_zero
READ=$(cat <<'EOF'
import os, sys, time, hashlib, fcntl
p, want = sys.argv[1], sys.argv[2]
fd = os.open(p, os.O_RDONLY)
if len(sys.argv) > 3: fcntl.fcntl(fd, 48, 1)  # F_NOCACHE: the SSD, not the page cache
h = hashlib.sha256(); n = 0; t0 = time.time(); busy = 0.0
while True:
    b = os.read(fd, 8 << 20)
    if not b: break
    n += len(b); t1 = time.time(); h.update(b); busy += time.time() - t1
el = time.time() - t0 - busy
assert h.hexdigest() == want, 'content differs'
print(f'{n / el / 1e6:.0f} MB/s ({n / 1e9:.2f} GB)')
EOF
)
BIGSHA=$(shasum -a 256 "$S/big.src" | cut -d' ' -f1)
stop_check "stop (SIGTERM → unmount, exit 0)"
if start_server; then row "remount" PASS "$(grep -c 'serving' "$LOG") starts"; else row "remount" FAIL "see $LOG"; fi
check "big file cold read (after remount)" $PY -c "$READ" "$M/big.bin" "$BIGSHA"
check "big file warm read (page cache)" $PY -c "$READ" "$M/big.bin" "$BIGSHA"
# A copy written with F_NOCACHE is not in the page cache: its F_NOCACHE read comes from the SSD.
$PY -c "
import os, sys, fcntl
a, b = os.open(sys.argv[1], os.O_RDONLY), os.open(sys.argv[2], os.O_WRONLY | os.O_CREAT | os.O_TRUNC, 0o644)
fcntl.fcntl(a, 48, 1); fcntl.fcntl(b, 48, 1)
while d := os.read(a, 8 << 20): os.write(b, d)" "$S/big.src" "$S/big.ssd"
check "big file on internal SSD (F_NOCACHE)" $PY -c "$READ" "$S/big.ssd" "$BIGSHA" nocache
rm -f "$S/big.ssd"
check "tree re-verified after remount" $PY -c "$VERIFY" "$F" "$M/fixtures"

# ---------------------------------------------------------------- stop, store check
[ -n "${CT_WANT:-}" ] && { CT2=$(stat -f %B "$M/crtime.txt"); if [ "$CT2" = "$CT_WANT" ]; then row "creation time after remount" PASS "$CT2"; else row "creation time after remount" FAIL "got $CT2"; fi; }
stop_check "final stop (exit 0, unmounted)"
check "store fsck" bash -c 'set -o pipefail; "$1" fsck "$2" 2>&1 | tail -3' _ "$KRAKEN" "$STORE"
grep -E 'prefetch:|serving|shutdown|error|panic' "$LOG" | tail -5 | sed 's/^/  log: /'

echo; echo "===================== kfs smoke: summary ====================="
awk -F'\t' '{ printf "%-38s %-5s %s\n", $1, $2, $3 }' "$RES"
FAILS=$(awk -F'\t' '$2 == "FAIL"' "$RES" | wc -l | tr -d ' ')
echo "=============================================================="
echo "$(awk -F'\t' '$2 == "PASS"' "$RES" | wc -l | tr -d ' ') PASS, $FAILS FAIL, $(awk -F'\t' '$2 == "INFO"' "$RES" | wc -l | tr -d ' ') INFO"
[ "${KFS_KEEP:-0}" = 1 ] && echo "kept $S (server log: $LOG)"
exit "$FAILS"
