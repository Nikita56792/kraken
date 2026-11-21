#!/bin/bash
# Asynchronous write-behind of the krakenfs kext (build 8: mount option kfs_async_writes, i.e.
# disk.toml kext feature "async-writes") on scratch volumes — no root needed, the user's disk is
# never touched. Prints a PASS/FAIL table; exit status = number of FAILs.
#
#   bench/kfs_async.sh <scratch dir>
#
# Env: ASYNC_GB   data per throughput / kill run, GiB (default 4)
#      KILLS      kill -9 rounds during a large write (default 10)
#      ASYNC_OPT  the mount option under test (default kfs_async_writes)
# Rows: smoke with the option (+ counters), A/B throughput sync vs async (fresh store each),
# integrity after a cold remount, kill -9 during a large write with fsyncs (fsynced prefix must
# survive), the supervisor kill -9 test with the feature, kill -STOP of the daemon (watchdog must
# end the writer: daemon_timeout 5 s), ENOSPC on a small disk image, SIGTERM during write-behind,
# exec of a binary right after copying it (×50). Not covered: memory pressure (it would press
# the whole Mac) and toggling tunables.async_writes (root).
set -u
ROOT="$(cd "$(dirname "$0")/.." && pwd)"
K="$ROOT/core/target/release/kraken"
BIN="$ROOT/nfs/target/release/kraken-nfs"
PY=/usr/bin/python3
S="${1:?scratch dir}"
GB="${ASYNC_GB:-4}"
KILLS="${KILLS:-10}"
OPT="${ASYNC_OPT:-kfs_async_writes}"
[ -d "$S" ] && chmod -R u+w "$S" 2>/dev/null; rm -rf "$S"; mkdir -p "$S" && S="$(cd "$S" && pwd -P)"
RES="$S/results.txt"; : > "$RES"; LOG="$S/server.log"
FAILS=0
row() { printf '%s\t%s\t%s\n' "$1" "$2" "$3" >> "$RES"; printf '%-44s %-5s %s\n' "$1" "$2" "$3"; [ "$2" = FAIL ] && FAILS=$((FAILS + 1)); return 0; }
nap() { $PY -c "import time; time.sleep($1)"; }
sysn() { sysctl -n "$1" 2>/dev/null || echo 0; }
mounted() { [ -d "$1" ] && [ "$(stat -f %d "$1" 2>/dev/null)" != "$(stat -f %d "$(dirname "$1")" 2>/dev/null)" ]; }

UUID=$(/usr/bin/kmutil showloaded --bundle-identifier com.kraken.filesystems.krakenfs 2>/dev/null | grep -o '[0-9A-F]\{8\}-[0-9A-F-]\{27\}' | head -1)
echo "kext loaded: ${UUID:-none}"
# (ASYNC_SELFTEST=1: run the script's mechanics on an older kext, e.g. with ASYNC_OPT=local)
if [ "${ASYNC_SELFTEST:-0}" != 1 ] && ! sysctl -n vfs.generic.krakenfs.tunables.neg_cache >/dev/null 2>&1; then
    echo "needs kext build 8 or later (per-mount kfs_async_writes)"; exit 1
fi
echo "tunables.async_writes = $(sysn vfs.generic.krakenfs.tunables.async_writes) (per mount with $OPT)"

PID=""
# start_daemon <store> <mnt> <extra mount opts> [VAR=value ...]: our own kraken-nfs, kext front-end
start_daemon() {
    local store="$1" mnt="$2" opts="$3"; shift 3
    mkdir -p "$mnt"
    [ -d "$store" ] || "$K" init "$store" >/dev/null || return 1
    env "$@" KRAKENFS_EXTRA_OPTS="$opts" "$BIN" "$store" --auto --frontend kfs --mountpoint "$mnt" --volname AsyncTest >> "$LOG" 2>&1 &
    PID=$!
    for _ in $(seq 1 300); do mounted "$mnt" && return 0; kill -0 "$PID" 2>/dev/null || break; nap 0.1; done
    return 1
}
# stop_daemon <mnt>: SIGTERM our daemon, wait ≤ 60 s; exit status of the daemon (99: had to kill)
stop_daemon() {
    local mnt="$1" rc=0
    [ -n "$PID" ] || return 0
    kill -TERM "$PID" 2>/dev/null
    for _ in $(seq 1 600); do kill -0 "$PID" 2>/dev/null || break; nap 0.1; done
    if kill -0 "$PID" 2>/dev/null; then kill -KILL "$PID"; rc=99; fi
    wait "$PID"; [ $rc -eq 0 ] && rc=$?
    PID=""
    mounted "$mnt" && umount -f "$mnt" 2>/dev/null
    return $rc
}
kill9_daemon() { # <mnt>: kill -9 our daemon, clear its dead mount
    kill -9 "$PID" 2>/dev/null; wait "$PID" 2>/dev/null; PID=""
    for _ in $(seq 1 50); do mounted "$1" || return 0; umount -f "$1" 2>/dev/null; nap 0.2; done
}
cleanup() {
    [ -n "$PID" ] && kill -9 "$PID" 2>/dev/null
    for m in "$S"/m-*; do mounted "$m" && umount -f "$m" 2>/dev/null; done
    [ -d "$S/img" ] && mount | grep -q " on $S/img " && hdiutil detach -force "$S/img" >/dev/null 2>&1
}
trap cleanup EXIT

# ---------------------------------------------------------------- source data
# ~2x compressible and unique per 64 KiB (half random, half text), so dedup cannot shortcut it.
$PY - "$S/src.bin" "$GB" <<'EOF'
import os, sys
path, gb = sys.argv[1], int(sys.argv[2])
text = (b"kraken async write-behind test line with some words 0123456789\n" * 600)[:32768]
with open(path, "wb") as f:
    for _ in range(gb * 16384):
        f.write(os.urandom(32768) + text)
EOF
cat "$S/src.bin" > /dev/null
SRC_SHA=$(shasum -a 256 "$S/src.bin" | cut -d' ' -f1)
echo "source: $GB GiB, sha256 ${SRC_SHA:0:16}…"

# writer.py <src> <dst> [sync_every_mb] [log]: sequential 8 MiB writes, fsync every N MiB and at
# the end; prints "write_s fsync_s"; logs "synced <bytes>" after every fsync
cat > "$S/writer.py" <<'EOF'
import os, sys, time
src, dst = sys.argv[1], sys.argv[2]
every = int(sys.argv[3]) << 20 if len(sys.argv) > 3 else 0
log = open(sys.argv[4], "w", buffering=1) if len(sys.argv) > 4 else None
fi = os.open(src, os.O_RDONLY)
fo = os.open(dst, os.O_WRONLY | os.O_CREAT | os.O_TRUNC, 0o644)
t0, done, last = time.time(), 0, 0
while True:
    b = os.read(fi, 8 << 20)
    if not b:
        break
    os.write(fo, b)
    done += len(b)
    if every and done - last >= every:
        os.fsync(fo)
        last = done
        if log: log.write(f"synced {done}\n")
t1 = time.time()
os.fsync(fo)
if log: log.write(f"synced {done}\n")
t2 = time.time()
os.close(fo)
print(f"{t1 - t0:.3f} {t2 - t1:.3f}")
EOF

# ---------------------------------------------------------------- 1. smoke with the option
KRAKENFS_EXTRA_OPTS="$OPT" KFS_BIG_MB=1024 bash "$ROOT/bench/kfs_smoke.sh" "$S/smoke" > "$S/smoke.out" 2>&1
SM=$(grep -E "^[0-9]+ PASS" "$S/smoke.out" | tail -1)
case "$SM" in *" 0 FAIL"*) row "smoke with $OPT" PASS "$SM" ;; *) row "smoke with $OPT" FAIL "${SM:-no summary} (see $S/smoke.out)" ;; esac

# ---------------------------------------------------------------- 2. A/B throughput + integrity
for mode in sync async; do
    opts=""; [ $mode = async ] && opts="$OPT"
    st="$S/store-$mode"; m="$S/m-$mode"
    c0=$(sysn vfs.generic.krakenfs.counters.async_writes)
    # (sync: without any kext feature — async-writes is built in since 28 Sep)
    if [ $mode = sync ]; then start_daemon "$st" "$m" "" KRAKENFS_NO_KEXT_FEATURES=1; else start_daemon "$st" "$m" "$opts"; fi || { row "$mode: mount" FAIL "see $LOG"; continue; }
    r=$($PY "$S/writer.py" "$S/src.bin" "$m/big.bin" 2>&1)
    c1=$(sysn vfs.generic.krakenfs.counters.async_writes)
    set -- $r
    if [ $# -eq 2 ]; then
        gbs=$($PY -c "print(f'{$GB*1.073741824/($1+$2):.2f} GB/s write+fsync ({$GB*1.073741824/$1:.2f} GB/s to close of the last write, fsync {$2} s)')")
        row "$mode: $GB GiB write + fsync" PASS "$gbs"
    else
        row "$mode: $GB GiB write + fsync" FAIL "$r"
    fi
    n=$((c1 - c0))
    # copyfile(3) (cp, Finder, FileManager): F_NOCACHE + page-aligned 1 MiB writes (kext build 9
    # sends them through asynchronous write-behind as well)
    d0=$(sysn vfs.generic.krakenfs.counters.async_writes); t0=$($PY -c 'import time; print(time.time())')
    cp "$S/src.bin" "$m/cp.bin"
    t=$($PY -c "import time; print(f'{$GB*1.073741824/(time.time()-$t0):.2f}')"); d1=$(sysn vfs.generic.krakenfs.counters.async_writes)
    row "$mode: cp (copyfile) $GB GiB" PASS "$t GB/s, $((d1 - d0)) asynchronous WRITEs"
    cmp -s "$S/src.bin" "$m/cp.bin" && row "$mode: cp copy = source" PASS "" || row "$mode: cp copy = source" FAIL "differs"
    rm -f "$m/cp.bin"
    if [ $mode = async ]; then
        [ "$n" -gt 0 ] && row "async: WRITEs issued asynchronously" PASS "$n" || row "async: WRITEs issued asynchronously" FAIL "counters.async_writes did not grow"
    else
        [ "$n" -eq 0 ] && row "sync: no asynchronous WRITE" PASS "0" || row "sync: no asynchronous WRITE" FAIL "$n (another krakenfs mount writing?)"
    fi
    stop_daemon "$m"; rc=$?
    [ $rc -eq 0 ] || row "$mode: stop" FAIL "exit $rc"
    if [ $mode = sync ]; then start_daemon "$st" "$m" "" KRAKENFS_NO_KEXT_FEATURES=1; else start_daemon "$st" "$m" "$opts"; fi || { row "$mode: remount" FAIL "see $LOG"; continue; }
    got=$(shasum -a 256 "$m/big.bin" | cut -d' ' -f1)
    [ "$got" = "$SRC_SHA" ] && row "$mode: cold read after remount = source" PASS "sha256 ${got:0:16}…" || row "$mode: cold read after remount = source" FAIL "sha256 ${got:0:16}…"
    stop_daemon "$m"
    f=$("$K" fsck "$st" 2>&1 | tail -2 | tr '\n' ' ')
    case "$f" in *" 0 problems"*" 0 errors"*) row "$mode: fsck + scrub" PASS "$f" ;; *) row "$mode: fsck + scrub" FAIL "$f" ;; esac
    rm -rf "$st"
done

# ---------------------------------------------------------------- 3. kill -9 during a large write
st="$S/store-k"; m="$S/m-k"; lost=0; bad=0; rounds=0
for i in $(seq 1 "$KILLS"); do
    start_daemon "$st" "$m" "$OPT" || { row "kill -9 round $i: mount" FAIL "see $LOG"; bad=$((bad + 1)); break; }
    rm -f "$S/k.log"
    $PY "$S/writer.py" "$S/src.bin" "$m/big-$i.bin" 256 "$S/k.log" > /dev/null 2>&1 & W=$!
    nap "$($PY -c "import random; print(round(random.uniform(1, 5), 2))")"
    kill9_daemon "$m"
    wait $W 2>/dev/null
    synced=$(grep synced "$S/k.log" 2>/dev/null | tail -1 | awk '{print $2}'); synced=${synced:-0}
    start_daemon "$st" "$m" "$OPT" || { row "kill -9 round $i: remount" FAIL "see $LOG"; bad=$((bad + 1)); break; }
    if [ "$synced" -gt 0 ]; then
        if ! cmp -n "$synced" "$S/src.bin" "$m/big-$i.bin" > /dev/null 2>&1; then lost=$((lost + 1)); echo "round $i: fsynced prefix $synced differs"; fi
        size=$(stat -f %z "$m/big-$i.bin")
        [ "$size" -ge "$synced" ] || { lost=$((lost + 1)); echo "round $i: size $size < fsynced $synced"; }
    fi
    rm -f "$m/big-$i.bin"
    stop_daemon "$m"
    rounds=$((rounds + 1))
done
f=$("$K" fsck "$st" 2>&1 | tail -2 | tr '\n' ' ')
[ $lost -eq 0 ] && [ $bad -eq 0 ] && row "kill -9 during $GB GiB write ×$rounds" PASS "every fsynced prefix intact" || row "kill -9 during $GB GiB write ×$rounds" FAIL "$lost lost, $bad failed rounds"
case "$f" in *" 0 problems"*" 0 errors"*) row "kill -9 store fsck + scrub" PASS "$f" ;; *) row "kill -9 store fsck + scrub" FAIL "$f" ;; esac
rm -rf "$st"

# ---------------------------------------------------------------- 4. supervisor kill -9 test with the feature
KFS_FEATURES=async-writes bash "$ROOT/bench/kfs_kill9.sh" "$S/k9" > "$S/k9.out" 2>&1
if grep -q "saved files verified, 0 lost" "$S/k9.out" && grep -q " 0 problems" "$S/k9.out" && grep -q "kext features: kfs_async_writes" "$S/k9/sup.log"; then
    row "supervisor kill -9 (kext feature async-writes)" PASS "$(grep -E '^writer:' "$S/k9.out")"
else
    row "supervisor kill -9 (kext feature async-writes)" FAIL "see $S/k9.out"
fi

# ---------------------------------------------------------------- 5. kill -STOP: the watchdog ends the wait
st="$S/store-stop"; m="$S/m-stop"
if start_daemon "$st" "$m" "$OPT" KRAKENFS_DAEMON_TIMEOUT=5; then
    $PY - "$S/src.bin" "$m/stopped.bin" > "$S/stop.out" 2>&1 <<'EOF' &
import os, sys, time
t0 = time.time()
try:
    fi = os.open(sys.argv[1], os.O_RDONLY)
    fo = os.open(sys.argv[2], os.O_WRONLY | os.O_CREAT | os.O_TRUNC, 0o644)
    for _ in range(3):
        os.lseek(fi, 0, 0)
        while True:
            b = os.read(fi, 8 << 20)
            if not b: break
            os.write(fo, b)
    os.fsync(fo); os.close(fo)
    print(f"completed {time.time() - t0:.1f}")
except OSError as e:
    print(f"error {e.errno} {os.strerror(e.errno)} after {time.time() - t0:.1f} s")
EOF
    W=$!
    nap 0.3; kill -STOP "$PID"
    T0=$(date +%s); ended=0
    for _ in $(seq 1 1200); do kill -0 $W 2>/dev/null || { ended=1; break; }; nap 0.1; done
    T=$(( $(date +%s) - T0 ))
    kill -CONT "$PID" 2>/dev/null; kill9_daemon "$m"
    if [ $ended = 1 ]; then row "kill -STOP daemon: writer released" PASS "$(cat "$S/stop.out") (${T} s after the stop; timeout 5 s)"
    else row "kill -STOP daemon: writer released" FAIL "writer still blocked after ${T} s"; kill -9 $W 2>/dev/null; fi
    wait $W 2>/dev/null
    mounted "$m" && row "kill -STOP: dead mount cleared" FAIL "still mounted" || row "kill -STOP: dead mount cleared" PASS ""
else
    row "kill -STOP: mount" FAIL "see $LOG"
fi
rm -rf "$st"

# ---------------------------------------------------------------- 6. ENOSPC on a small volume
if hdiutil create -quiet -size 3g -fs APFS -volname KrkFull -type SPARSE "$S/full" && mkdir -p "$S/img" &&
   hdiutil attach -quiet -nobrowse -noverify -mountpoint "$S/img" "$S/full.sparseimage"; then
    st="$S/img/store"; m="$S/m-full"
    if start_daemon "$st" "$m" "$OPT" KRAKEN_RING_MB=256; then
        head -c $((5 << 30)) /dev/urandom > "$S/rand.bin"
        r=$($PY "$S/writer.py" "$S/rand.bin" "$m/fill.bin" 2>&1 | tail -1)
        alive=$(kill -0 "$PID" 2>/dev/null && echo alive || echo dead)
        case "$r" in *"No space"*|*"Errno 28"*|*"Errno 5"*|*"Input/output"*) row "ENOSPC: 5 GiB into a 3 GB volume" PASS "error reported: $(echo "$r" | grep -o 'Errno [0-9]*[^:]*' | head -1); daemon $alive" ;;
                     *) row "ENOSPC: 5 GiB into a 3 GB volume" FAIL "writer: $r; daemon $alive" ;; esac
        rm -f "$m/fill.bin" "$S/rand.bin"
        # The space comes back when compaction drops the dead segments (unlink trigger / 30 s check).
        T0=$(date +%s); usable=0
        for _ in $(seq 1 240); do
            if $PY -c "import os,sys; fd=os.open(sys.argv[1], os.O_WRONLY|os.O_CREAT|os.O_TRUNC, 0o644); os.write(fd, b'after'); os.fsync(fd); os.close(fd)" "$m/after.txt" 2>/dev/null; then usable=1; break; fi
            nap 0.5
        done
        [ $usable = 1 ] && row "ENOSPC: volume usable after deleting" PASS "write+fsync ok $(( $(date +%s) - T0 )) s after the delete" || row "ENOSPC: volume usable after deleting" FAIL "still failing after 120 s"
        stop_daemon "$m"; rc=$?
        f=$("$K" fsck "$st" 2>&1 | tail -2 | tr '\n' ' ')
        case "$f" in *" 0 problems"*) row "ENOSPC: stop + fsck" PASS "exit $rc; $f" ;; *) row "ENOSPC: stop + fsck" FAIL "exit $rc; $f" ;; esac
    else
        row "ENOSPC: mount" FAIL "see $LOG"
    fi
    hdiutil detach -quiet -force "$S/img"
else
    row "ENOSPC: disk image" FAIL "hdiutil failed"
fi

# ---------------------------------------------------------------- 7. SIGTERM during write-behind
st="$S/store-term"; m="$S/m-term"
if start_daemon "$st" "$m" "$OPT"; then
    $PY "$S/writer.py" "$S/src.bin" "$m/term.bin" > "$S/term.out" 2>&1 & W=$!
    nap 1
    kill -TERM "$PID"; T0=$(date +%s)
    for _ in $(seq 1 900); do kill -0 "$PID" 2>/dev/null || break; nap 0.1; done
    if kill -0 "$PID" 2>/dev/null; then row "SIGTERM during write-behind" FAIL "daemon still running after 90 s"; kill -9 "$PID"; fi
    wait "$PID"; rc=$?; PID=""
    for _ in $(seq 1 300); do kill -0 $W 2>/dev/null || break; nap 0.1; done
    kill -0 $W 2>/dev/null && { row "SIGTERM: writer released" FAIL "still blocked"; kill -9 $W; } || row "SIGTERM: writer released" PASS "$(tail -1 "$S/term.out" | cut -c1-80)"
    wait $W 2>/dev/null
    mounted "$m" && umount -f "$m" 2>/dev/null
    row "SIGTERM: daemon exit" PASS "exit $rc after $(( $(date +%s) - T0 )) s"
    f=$("$K" fsck "$st" 2>&1 | tail -2 | tr '\n' ' ')
    case "$f" in *" 0 problems"*" 0 errors"*) row "SIGTERM: fsck + scrub" PASS "$f" ;; *) row "SIGTERM: fsck + scrub" FAIL "$f" ;; esac
else
    row "SIGTERM: mount" FAIL "see $LOG"
fi
rm -rf "$st"

# ---------------------------------------------------------------- 8. exec right after copying (×50)
st="$S/store-exec"; m="$S/m-exec"
if start_daemon "$st" "$m" "$OPT"; then
    ok=0
    for i in $(seq 1 50); do
        cp "$K" "$m/k$i" && "$m/k$i" --version > /dev/null 2>&1 && ok=$((ok + 1))
    done
    [ $ok -eq 50 ] && row "exec right after cp ×50" PASS "50/50" || row "exec right after cp ×50" FAIL "$ok/50"
    stop_daemon "$m"
else
    row "exec: mount" FAIL "see $LOG"
fi
rm -rf "$st"

echo
echo "===================== kfs async: summary ====================="
column -t -s $'\t' "$RES"
echo "=============================================================="
echo "$(grep -c $'\tPASS\t' "$RES") PASS, $FAILS FAIL"
rm -f "$S/src.bin"
exit $FAILS
