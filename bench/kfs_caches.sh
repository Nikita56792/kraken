#!/bin/bash
# Kernel caches of the krakenfs kext — build 8: kfs_neg_cache (names the daemon said are absent)
# and kfs_attr_identity (mode/owner/flags-only getattrs); build 11: kfs_attr_reply (mutations
# answered with the attributes they left) and kfs_complete_dirs (directories made through the kext
# answer never-created names) — on scratch volumes: no root, the user's disk is never touched.
# Every correctness row runs on a volume WITH the caches and on one WITHOUT, and the answers must
# be identical. PASS/FAIL table; exit = number of FAILs.
#
#   bench/kfs_caches.sh <scratch dir>
#
# Env: CACHE_OPTS (default kfs_neg_cache,kfs_attr_identity, + kfs_attr_reply,kfs_complete_dirs on
#      a build-11 kext), CACHE_SRC (tree for copies and the request count; default
#      /Applications/Utilities), RUNS (timed copies per mode, default 3)
set -u
ROOT="$(cd "$(dirname "$0")/.." && pwd)"
K="$ROOT/core/target/release/kraken"
BIN="$ROOT/nfs/target/release/kraken-nfs"
PY=/usr/bin/python3
S="${1:?scratch dir}"
B11=0; sysctl -n vfs.generic.krakenfs.counters.attr_replies >/dev/null 2>&1 && B11=1
if [ $B11 = 1 ]; then OPTS="${CACHE_OPTS:-kfs_neg_cache,kfs_attr_identity,kfs_attr_reply,kfs_complete_dirs}"; else OPTS="${CACHE_OPTS:-kfs_neg_cache,kfs_attr_identity}"; fi
SRC="${CACHE_SRC:-/Applications/Utilities}"
RUNS="${RUNS:-3}"
[ -d "$S" ] && chmod -R u+w "$S" 2>/dev/null; rm -rf "$S"; mkdir -p "$S" && S="$(cd "$S" && pwd -P)"
RES="$S/results.txt"; : > "$RES"; LOG="$S/server.log"; FAILS=0
row() { printf '%s\t%s\t%s\n' "$1" "$2" "$3" >> "$RES"; printf '%-46s %-5s %s\n' "$1" "$2" "$3"; [ "$2" = FAIL ] && FAILS=$((FAILS + 1)); return 0; }
nap() { $PY -c "import time; time.sleep($1)"; }
sysn() { sysctl -n "$1" 2>/dev/null || echo 0; }
mounted() { [ -d "$1" ] && [ "$(stat -f %d "$1" 2>/dev/null)" != "$(stat -f %d "$(dirname "$1")" 2>/dev/null)" ]; }
echo "kext loaded: $(/usr/bin/kmutil showloaded --bundle-identifier com.kraken.filesystems.krakenfs 2>/dev/null | grep -o '[0-9A-F]\{8\}-[0-9A-F-]\{27\}' | head -1)"
sysctl -n vfs.generic.krakenfs.tunables.neg_cache >/dev/null 2>&1 || { echo "needs kext build 8 or later"; exit 1; }
[ $B11 = 1 ] || echo "note: kext before build 11 (no counters.attr_replies): the build-11 counter rows are skipped"
[ $B11 = 1 ] && [ "$(sysn vfs.generic.krakenfs.tunables.attr_reply)" != 1 ] && echo "note: tunables.attr_reply = 0 (answers' attributes are ignored everywhere)"
[ $B11 = 1 ] && [ "$(sysn vfs.generic.krakenfs.tunables.complete_dirs)" != 1 ] && echo "note: tunables.complete_dirs = 0 (complete directories are off everywhere)"
[ "$(sysn vfs.generic.krakenfs.tunables.neg_cache)" = 1 ] || echo "note: tunables.neg_cache = 0 (the negative cache is off everywhere)"

PID=""
start_daemon() { # <store> <mnt> <extra opts> [VAR=value ...]
    local store="$1" mnt="$2" opts="$3"; shift 3
    mkdir -p "$mnt"; [ -d "$store" ] || "$K" init "$store" >/dev/null || return 1
    env "$@" KRAKENFS_EXTRA_OPTS="$opts" "$BIN" "$store" --auto --profile max --frontend kfs --mountpoint "$mnt" --volname CacheTest >> "$LOG" 2>&1 &
    PID=$!
    for _ in $(seq 1 300); do mounted "$mnt" && return 0; kill -0 "$PID" 2>/dev/null || break; nap 0.1; done
    return 1
}
stop_daemon() {
    [ -n "$PID" ] || return 0
    kill -TERM "$PID" 2>/dev/null; for _ in $(seq 1 600); do kill -0 "$PID" 2>/dev/null || break; nap 0.1; done
    kill -0 "$PID" 2>/dev/null && kill -KILL "$PID"; wait "$PID"; local rc=$?; PID=""
    mounted "$1" && umount -f "$1" 2>/dev/null; return $rc
}
cleanup() { [ -n "$PID" ] && kill -9 "$PID" 2>/dev/null; for m in "$S"/m-*; do mounted "$m" && umount -f "$m" 2>/dev/null; done; }
trap cleanup EXIT

# ---------------------------------------------------------------- probes (same script on both volumes)
# names.py <dir>: the namespace answers a program sees; one line per step, compared across volumes.
cat > "$S/names.py" <<'EOF'
import os, sys, errno, unicodedata
d = sys.argv[1]
def ex(p):
    try:
        os.stat(os.path.join(d, p)); return "yes"
    except OSError as e:
        return errno.errorcode.get(e.errno, str(e.errno))
def step(msg, f):
    try:
        r = f()
        print(msg, "ok" if r is None else r)
    except OSError as e:
        print(msg, errno.errorcode.get(e.errno, str(e.errno)))
def touch(p, flags=os.O_CREAT | os.O_WRONLY):
    fd = os.open(os.path.join(d, p), flags, 0o644); os.close(fd)
nfc, nfd = unicodedata.normalize("NFC", "café"), unicodedata.normalize("NFD", "café")
kelvin = "Key"
cases = [
    ("foo", "FOO"), ("Readme.md", "README.MD"), (nfc, nfd), (nfd, nfc.upper()), ("key", kelvin), (kelvin, "KEY"),
]
for i, (probe, make) in enumerate(cases):
    sub = f"c{i}"; os.mkdir(os.path.join(d, sub))
    print(i, "before", ex(f"{sub}/{probe}"), ex(f"{sub}/{probe}"))          # twice: the 2nd may come from the cache
    step(f"{i} create {ascii(make)}", lambda: touch(f"{sub}/{make}", os.O_CREAT | os.O_EXCL | os.O_WRONLY))
    print(i, "after", ex(f"{sub}/{probe}"))
    step(f"{i} open probe", lambda: os.close(os.open(os.path.join(d, sub, probe), os.O_RDONLY)))
    step(f"{i} touch probe (O_CREAT)", lambda: touch(f"{sub}/{probe}"))
    step(f"{i} O_EXCL probe", lambda: touch(f"{sub}/{probe}", os.O_CREAT | os.O_EXCL | os.O_WRONLY))
    print(i, "listing", sorted(ascii(n) for n in os.listdir(os.path.join(d, sub))))
# case-only rename, hard link, mkdir, rename onto an absent name, symlink, rmdir
os.mkdir(os.path.join(d, "r"))
print("r a", ex("r/A")); touch("r/a"); step("mv a A", lambda: os.rename(os.path.join(d, "r/a"), os.path.join(d, "r/A")))
print("r after mv", sorted(os.listdir(os.path.join(d, "r"))), ex("r/a"), ex("r/A"))
print("r X", ex("r/X")); touch("r/x"); step("ln x X", lambda: os.link(os.path.join(d, "r/x"), os.path.join(d, "r/X")))
print("r D", ex("r/D"), ex("r/d")); step("mkdir d", lambda: os.mkdir(os.path.join(d, "r/d"))); print("r D after", ex("r/D"))
print("r new", ex("r/new.txt")); touch("r/tmp"); step("mv tmp new.txt", lambda: os.rename(os.path.join(d, "r/tmp"), os.path.join(d, "r/new.txt")))
print("r new after", ex("r/new.txt"), ex("r/NEW.TXT"), ex("r/tmp"))
print("r link", ex("r/lnk")); step("symlink", lambda: os.symlink("new.txt", os.path.join(d, "r/lnk"))); print("r link after", ex("r/lnk"), ex("r/LNK"))
step("rmdir d", lambda: os.rmdir(os.path.join(d, "r/d"))); print("r d gone", ex("r/d"), ex("r/D"))
step("mkdir D again", lambda: os.mkdir(os.path.join(d, "r/D"))); print("r d back", ex("r/d"), ex("r/D"))
# unlink then re-create under another case
touch("r/gone"); os.unlink(os.path.join(d, "r/gone")); print("r gone", ex("r/gone"), ex("r/GONE"))
touch("r/GONE"); print("r gone recreated", ex("r/gone"), ex("r/GONE"))
EOF
# attrs.py <dir>: stat fields after each metadata operation; times reported as "changed or not".
cat > "$S/attrs.py" <<'EOF'
import os, sys, stat
d = sys.argv[1]
p = os.path.join(d, "f"); q = os.path.join(d, "dir")
open(p, "w").write("x"); os.mkdir(q)
def st(tag, path, prev):
    s = os.lstat(path)
    t = (s.st_mtime_ns, s.st_ctime_ns)
    ch = "-" if prev is None else ("m" if t[0] != prev[0] else ".") + ("c" if t[1] != prev[1] else ".")
    print(tag, oct(s.st_mode), s.st_uid, s.st_gid, s.st_flags, s.st_size, s.st_nlink, ch)
    return t
def seq(path, ops):
    prev = st("start", path, None)
    for tag, f in ops:
        f(); prev = st(tag, path, prev)
seq(p, [
    ("chmod 600", lambda: os.chmod(p, 0o600)),
    ("chmod 4755", lambda: os.chmod(p, 0o4755)),
    ("write", lambda: open(p, "a").write("more")),
    ("utimes", lambda: os.utime(p, (1_000_000_000, 1_000_000_000))),
    ("setxattr", lambda: os.system(f"xattr -w user.k v '{p}'")),
    ("removexattr", lambda: os.system(f"xattr -d user.k '{p}'")),
    ("chflags hidden", lambda: os.chflags(p, stat.UF_HIDDEN)),
    ("link", lambda: os.link(p, p + ".2")),
    ("rename", lambda: os.rename(p + ".2", p + ".3")),
    ("unlink link", lambda: os.unlink(p + ".3")),
    ("truncate", lambda: os.truncate(p, 2)),
    ("chflags 0", lambda: os.chflags(p, 0)),
])
seq(q, [
    ("dir create child", lambda: open(os.path.join(q, "c"), "w").close()),
    ("dir mkdir child", lambda: os.mkdir(os.path.join(q, "sub"))),
    ("dir rename child", lambda: os.rename(os.path.join(q, "c"), os.path.join(q, "c2"))),
    ("dir unlink child", lambda: os.unlink(os.path.join(q, "c2"))),
    ("dir rmdir child", lambda: os.rmdir(os.path.join(q, "sub"))),
    ("dir chmod 700", lambda: os.chmod(q, 0o700)),
])
# permission checks answered from the identity cache must follow chmod at once
os.chmod(p, 0o000)
try:
    open(p).read(); print("read after chmod 000: allowed")
except PermissionError:
    print("read after chmod 000: denied")
os.chmod(p, 0o644); print("read after chmod 644:", open(p).read())
EOF

# dirs.py <dir>: complete directories (build 11): every answer about names in directories made on
# the volume, compared across volumes. Absent/present, create/rename/unlink/rmdir, case and
# normalization variants, hard links, renamex, clonefile, a directory past the table limit.
cat > "$S/dirs.py" <<'EOF'
import os, sys, errno, unicodedata, ctypes
d = sys.argv[1]
libc = ctypes.CDLL(None, use_errno=True)
def ex(p):
    try:
        os.lstat(os.path.join(d, p)); return "yes"
    except OSError as e:
        return errno.errorcode.get(e.errno, str(e.errno))
def step(msg, f):
    try:
        r = f(); print(msg, "ok" if r is None else r)
    except OSError as e:
        print(msg, errno.errorcode.get(e.errno, str(e.errno)))
def touch(p, flags=os.O_CREAT | os.O_WRONLY | os.O_EXCL):
    fd = os.open(os.path.join(d, p), flags, 0o644); os.write(fd, b"x"); os.close(fd)
def sysc(rc):
    if rc != 0:
        e = ctypes.get_errno(); raise OSError(e, os.strerror(e))
def renamex(a, b, flags): sysc(libc.renamex_np(os.path.join(d, a).encode(), os.path.join(d, b).encode(), flags))
def ls(p): return sorted(ascii(n) for n in os.listdir(os.path.join(d, p)))
# ditto's pattern: name absent, temp absent, create temp, rename temp -> name; afterwards the temp
# name must be absent again (fseventsd/mds look it up), the name present in any case.
os.mkdir(os.path.join(d, "a"))
for i in range(40):
    n, t = f"file{i}.txt", f".BC.T_{i:06d}"
    r = (ex(f"a/{n}"), ex(f"a/{t}"))
    touch(f"a/{t}"); os.rename(os.path.join(d, "a", t), os.path.join(d, "a", n))
    r += (ex(f"a/{n}"), ex(f"a/{t}"), ex(f"a/{n.upper()}"), ex(f"a/{t.upper()}"))
    print("ditto", i, r)
print("a listing", len(os.listdir(os.path.join(d, "a"))))
# case variants of created / removed names
os.mkdir(os.path.join(d, "c"))
print("c absent", ex("c/Foo"), ex("c/foo"))
touch("c/Foo"); print("c after Foo", ex("c/foo"), ex("c/FOO"), ex("c/Foo"))
step("c excl foo", lambda: touch("c/foo"))
os.unlink(os.path.join(d, "c/FOO")); print("c after unlink FOO", ex("c/foo"), ex("c/Foo"))
touch("c/foo"); print("c recreated", ex("c/FOO"), ls("c"))
step("c rename foo->Foo (case only)", lambda: os.rename(os.path.join(d, "c/foo"), os.path.join(d, "c/Foo")))
print("c after case rename", ex("c/foo"), ex("c/Foo"), ls("c"))
# hard links: a rename between two names of one file is a no-op (both stay)
os.mkdir(os.path.join(d, "h"))
touch("h/one"); os.link(os.path.join(d, "h/one"), os.path.join(d, "h/two"))
step("h rename two->one", lambda: os.rename(os.path.join(d, "h/two"), os.path.join(d, "h/one")))
print("h after", ex("h/one"), ex("h/two"), ls("h"))
step("h rename one->three", lambda: os.rename(os.path.join(d, "h/one"), os.path.join(d, "h/three")))
print("h after 2", ex("h/one"), ex("h/two"), ex("h/three"), ls("h"))
# renamex_np: RENAME_SWAP 2, RENAME_EXCL 4
os.mkdir(os.path.join(d, "x")); touch("x/p"); touch("x/q")
step("x swap p q", lambda: renamex("x/p", "x/q", 2)); print("x after swap", ex("x/p"), ex("x/q"))
step("x excl p->q", lambda: renamex("x/p", "x/q", 4)); step("x excl p->r", lambda: renamex("x/p", "x/r", 4))
print("x after excl", ex("x/p"), ex("x/q"), ex("x/r"), ls("x"))
# non-ASCII names: NFC/NFD and KELVIN SIGN fold like other spellings
nfc, nfd = unicodedata.normalize("NFC", "café"), unicodedata.normalize("NFD", "café")
for i, (make, probes) in enumerate([(nfc, [nfd, nfc.upper(), "cafe"]), ("Key", ["key", "KEY", "Key"]), ("key", ["Key", "KEY"])]):
    sub = f"u{i}"; os.mkdir(os.path.join(d, sub))
    print(sub, "before", [ex(f"{sub}/{p}") for p in probes])
    touch(f"{sub}/{make}")
    print(sub, "after", [ex(f"{sub}/{p}") for p in probes], ex(f"{sub}/other"))
    touch(f"{sub}/plain"); print(sub, "plain", ex(f"{sub}/PLAIN"), ex(f"{sub}/nothere"))
# subdirectories: mkdir, moving a directory, rmdir, re-mkdir under another case
os.mkdir(os.path.join(d, "s")); os.mkdir(os.path.join(d, "s/in"))
touch("s/in/f"); print("s", ex("s/in/f"), ex("s/in/g"), ex("s/IN/F"))
os.rename(os.path.join(d, "s/in"), os.path.join(d, "a/moved"))
print("s moved", ex("s/in"), ex("a/moved/f"), ex("a/moved/g"))
touch("a/moved/g"); print("s moved 2", ex("a/moved/g"), ls("a/moved"))
os.unlink(os.path.join(d, "a/moved/f")); os.unlink(os.path.join(d, "a/moved/g")); os.rmdir(os.path.join(d, "a/moved"))
print("s gone", ex("a/moved"), ex("a/MOVED"))
os.mkdir(os.path.join(d, "a/MOVED")); print("s back", ex("a/moved"), ex("a/moved/f"))
# symlink and clonefile (build 10) into made directories
os.symlink("file1.txt", os.path.join(d, "a/lnk")); print("a lnk", ex("a/lnk"), ex("a/LNK"))
step("clonefile", lambda: sysc(libc.clonefile(os.path.join(d, "a/file1.txt").encode(), os.path.join(d, "a/clone.txt").encode(), 0)))
print("a clone", ex("a/clone.txt"), ex("a/CLONE.TXT"))
# a directory past the table limit (2 048 names): still exact
os.mkdir(os.path.join(d, "big"))
for i in range(2300):
    fd = os.open(os.path.join(d, f"big/n{i}"), os.O_CREAT | os.O_WRONLY | os.O_EXCL, 0o644); os.close(fd)
print("big", ex("big/n0"), ex("big/n2299"), ex("big/N1234"), ex("big/n2300"), ex("big/zzz"), len(os.listdir(os.path.join(d, "big"))))
for i in range(0, 2300, 2): os.unlink(os.path.join(d, f"big/n{i}"))
print("big 2", ex("big/n0"), ex("big/n1"), ex("big/n2298"), ex("big/n2299"), len(os.listdir(os.path.join(d, "big"))))
EOF
# attrs11.py <dir>: every stat field a program sees after each mutation whose answer carries
# attributes on build 11 (times as "changed or not" relative to the step before, and mtime vs
# ctime), for the node and its directories.
cat > "$S/attrs11.py" <<'EOF'
import os, sys, stat, subprocess
d = sys.argv[1]
def st(path):
    s = os.lstat(path)
    return (oct(s.st_mode), s.st_uid, s.st_gid, s.st_flags, s.st_size, s.st_nlink, s.st_mtime_ns, s.st_ctime_ns)
prev = {}
def show(tag, *paths):
    out = []
    for p in paths:
        try:
            s = st(p)
        except OSError:
            out.append(f"{os.path.basename(p)}:gone"); prev.pop(p, None); continue
        o = prev.get(p)
        ch = "-" if o is None else ("m" if s[6] != o[6] else ".") + ("c" if s[7] != o[7] else ".")
        rel = "m=c" if s[6] == s[7] else ("m<c" if s[6] < s[7] else "m>c")
        out.append(f"{os.path.basename(p)}:{s[0]},{s[1]},{s[2]},{s[3]},{s[4]},{s[5]},{ch},{rel}")
        prev[p] = s
    print(tag, " ".join(out))
dd = os.path.join(d, "dir"); os.mkdir(dd)
f, g = os.path.join(dd, "f"), os.path.join(dd, "g")
show("mkdir", dd)
fd = os.open(f, os.O_CREAT | os.O_WRONLY | os.O_EXCL, 0o600); show("create", f, dd)
os.write(fd, b"hello"); os.close(fd); show("write+close", f, dd)
subprocess.run(["xattr", "-w", "user.k", "v", f]); show("setxattr", f, dd)
subprocess.run(["xattr", "-d", "user.k", f]); show("removexattr", f, dd)
os.chmod(f, 0o644); show("chmod", f)
os.utime(f, (1_000_000_000, 1_000_000_000)); show("utimes", f)
fd = os.open(f, os.O_RDWR); os.ftruncate(fd, 2); show("ftruncate (open)", f); os.close(fd); show("ftruncate+close", f)
fd = os.open(f, os.O_WRONLY | os.O_APPEND); os.write(fd, b"more"); os.close(fd); show("append+close", f)
os.link(f, g); show("link", f, g, dd)
os.rename(g, os.path.join(dd, "g2")); g = os.path.join(dd, "g2"); show("rename link", f, g, dd)
os.unlink(g); show("unlink link", f, dd)
e = os.path.join(d, "other"); os.mkdir(e); show("mkdir other", e, d)
os.rename(f, os.path.join(e, "f")); f = os.path.join(e, "f"); show("rename across", f, dd, e)
os.symlink("f", os.path.join(e, "l")); show("symlink", os.path.join(e, "l"), e)
os.mkdir(os.path.join(e, "sub")); show("mkdir sub", e); os.rmdir(os.path.join(e, "sub")); show("rmdir sub", e)
subprocess.run(["xattr", "-w", "user.d", "v", e]); show("setxattr dir", e)
os.listdir(e); show("readdir", e)
open(f).read(); show("read", f)
fd = os.open(f, os.O_RDONLY); os.close(fd); show("open ro+close", f)
os.unlink(f); show("unlink", f, e)
os.chflags(e, stat.UF_HIDDEN); show("chflags dir", e)
EOF

# ---------------------------------------------------------------- 1. same answers with and without
# plain: no kernel cache at all (the kext features are built in since 28 Sep), but clonefile and
# renamex (build 10: functions, not caches) stay, so that the probes compare like with like.
PLAIN_OPTS=""; sysctl -n vfs.generic.krakenfs.counters.clones >/dev/null 2>&1 && PLAIN_OPTS="kfs_clone,kfs_renamex"
for mode in plain cache; do
    opts=""; [ $mode = cache ] && opts="$OPTS"
    st="$S/store-$mode"; m="$S/m-$mode"
    if [ $mode = plain ]; then start_daemon "$st" "$m" "$PLAIN_OPTS" KRAKENFS_NO_KEXT_FEATURES=1; else start_daemon "$st" "$m" "$opts"; fi || { row "$mode: mount" FAIL "see $LOG"; continue; }
    n0=$(sysn vfs.generic.krakenfs.counters.neg_cache_hits); a0=$(sysn vfs.generic.krakenfs.counters.attr_identity_hits)
    mkdir -p "$m/names" "$m/attrs"
    $PY "$S/names.py" "$m/names" > "$S/names-$mode.txt" 2>&1
    $PY "$S/attrs.py" "$m/attrs" > "$S/attrs-$mode.txt" 2>&1
    mkdir -p "$m/dirs" "$m/attrs11"
    r0=$(sysn vfs.generic.krakenfs.counters.attr_replies); d0=$(sysn vfs.generic.krakenfs.counters.dir_absent_hits)
    $PY "$S/dirs.py" "$m/dirs" > "$S/dirs-$mode.txt" 2>&1
    $PY "$S/attrs11.py" "$m/attrs11" > "$S/attrs11-$mode.txt" 2>&1
    r1=$(sysn vfs.generic.krakenfs.counters.attr_replies); d1=$(sysn vfs.generic.krakenfs.counters.dir_absent_hits)
    echo "$((r1 - r0)) $((d1 - d0))" > "$S/hits11-$mode.txt"
    # git: clone, status, branch switch, commit
    if [ -d "$ROOT/nfs/.git" ]; then
        { git clone -q "$ROOT/nfs" "$m/repo" && cd "$m/repo" && git status --porcelain && git checkout -q -b cache-test && echo change >> README.md 2>/dev/null; git add -A && git -c user.name=t -c user.email=t@t commit -qm test && git status --porcelain && git checkout -q - && git status --porcelain && git log --oneline -1 cache-test | cut -c9-; cd "$S"; } > "$S/git-$mode.txt" 2>&1
    fi
    # tree copy with ditto, compared byte for byte
    ditto "$SRC" "$m/tree" 2> "$S/ditto-$mode.err"
    diff -r "$SRC" "$m/tree" > "$S/diff-$mode.txt" 2>&1; echo "diff exit $?" >> "$S/diff-$mode.txt"
    n1=$(sysn vfs.generic.krakenfs.counters.neg_cache_hits); a1=$(sysn vfs.generic.krakenfs.counters.attr_identity_hits)
    echo "$((n1 - n0)) $((a1 - a0))" > "$S/hits-$mode.txt"
    stop_daemon "$m"
    f=$("$K" fsck "$st" 2>&1 | tail -2 | tr '\n' ' ')
    case "$f" in *" 0 problems"*" 0 errors"*) row "$mode: fsck + scrub" PASS "" ;; *) row "$mode: fsck + scrub" FAIL "$f" ;; esac
done
for t in names attrs dirs attrs11 git; do
    [ -f "$S/$t-plain.txt" ] || continue
    if diff -u "$S/$t-plain.txt" "$S/$t-cache.txt" > "$S/$t.diff"; then
        row "$t: same answers with caches" PASS "$(wc -l < "$S/$t-cache.txt" | tr -d ' ') lines identical"
    else
        row "$t: same answers with caches" FAIL "see $S/$t.diff"
    fi
done
grep -q "diff exit 0" "$S/diff-cache.txt" && row "ditto tree with caches = source" PASS "diff -r clean" || row "ditto tree with caches = source" FAIL "see $S/diff-cache.txt"
read nh ah < "$S/hits-cache.txt"; read np ap < "$S/hits-plain.txt"
[ "$nh" -gt 0 ] && row "negative cache used" PASS "$nh lookups answered in the kernel" || row "negative cache used" FAIL "0 hits"
[ "$ah" -gt 0 ] && row "identity attribute cache used" PASS "$ah getattrs answered in the kernel" || row "identity attribute cache used" FAIL "0 hits"
[ "$np" -eq 0 ] && [ "$ap" -eq 0 ] && row "no cache hits without the options" PASS "" || row "no cache hits without the options" FAIL "neg $np, attr $ap (another mount with the options?)"
if [ $B11 = 1 ]; then
    read rh dh < "$S/hits11-cache.txt"; read rp dp < "$S/hits11-plain.txt"
    [ "$rh" -gt 0 ] && row "attributes cached from answers (b11)" PASS "$rh during the probes" || row "attributes cached from answers (b11)" FAIL "0"
    [ "$dh" -gt 0 ] && row "complete directories used (b11)" PASS "$dh lookups answered absent" || row "complete directories used (b11)" FAIL "0"
    [ "$rp" -eq 0 ] && [ "$dp" -eq 0 ] && row "no build-11 hits without the options" PASS "" || row "no build-11 hits without the options" FAIL "replies $rp, dirs $dp (another mount with the options? the counters are global)"
fi

# ---------------------------------------------------------------- 2. requests and time of a tree copy
for mode in plain cache; do
    opts=""; [ $mode = cache ] && opts="$OPTS"
    st="$S/store-t-$mode"; m="$S/m-t-$mode"
    : > "$S/trace-$mode.log"
    nf=""; [ $mode = plain ] && nf=1
    start_daemon "$st" "$m" "$opts" KRAKEN_TRACE_OPS=1 ${nf:+KRAKENFS_NO_KEXT_FEATURES=1} || { row "$mode: mount (trace)" FAIL ""; continue; }
    l0=$(grep -c "fuser debug" "$LOG")
    ditto "$SRC" "$m/t0"
    nap 1
    grep "fuser debug" "$LOG" | tail -n +$((l0 + 1)) | awk '{for (i=1;i<=NF;i++) if ($i ~ /^0x/) {print $(i+1); break}}' | sort | uniq -c | sort -rn > "$S/ops-$mode.txt"
    stop_daemon "$m"; rm -rf "$st"
    start_daemon "$st" "$m" "$opts" ${nf:+KRAKENFS_NO_KEXT_FEATURES=1} || continue
    times=""
    for r in $(seq 1 "$RUNS"); do
        rm -rf "$m/t"; nap 2
        t0=$($PY -c 'import time; print(time.time())'); ditto "$SRC" "$m/t"
        times="$times $($PY -c "import time; print(f'{time.time()-$t0:.2f}')")"
    done
    stop_daemon "$m"; rm -rf "$st"
    total=$(awk '{s+=$1} END {print s}' "$S/ops-$mode.txt")
    row "$mode: ditto $(basename "$SRC") requests" PASS "$total ($(head -4 "$S/ops-$mode.txt" | awk '{printf "%s %s, ", $2, $1}'))"
    row "$mode: ditto $(basename "$SRC") time (s)" PASS "$times"
done

echo
echo "===================== kfs caches: summary ====================="
column -t -s $'\t' "$RES"
echo "==============================================================="
echo "$(grep -c $'\tPASS\t' "$RES") PASS, $FAILS FAIL"
exit $FAILS
