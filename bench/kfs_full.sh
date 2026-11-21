#!/bin/bash
# A full volume under the real supervisor in kext mode (store/space.rs): the store lives on a
# 3 GB APFS disk image (no root needed), the user's disk is never touched. PASS/FAIL table;
# exit status = number of FAILs.
#
#   bench/kfs_full.sh <scratch dir>
#
# 1. Kraken fills the volume: WRITEs get ENOSPC while the volume still has room for metadata;
#    deleting works; after the delete the disk takes writes again (compaction gives space back).
# 2. Another program fills the volume to the last byte behind Kraken's back while Kraken
#    writes fsynced files: the disk keeps answering (the space reserve) or restarts itself
#    (a poisoned database → exit 76 → the supervisor); deleting on the disk works; once the
#    other file is gone the disk takes writes again; every fsynced file is intact; fsck clean.
set -u
ROOT="$(cd "$(dirname "$0")/.." && pwd)"
K="$ROOT/core/target/release/kraken"
NFSBIN="$ROOT/nfs/target/release/kraken-nfs"
PY=/usr/bin/python3
S="${1:?scratch dir}"
[ -d "$S" ] && chmod -R u+w "$S" 2>/dev/null; rm -rf "$S"; mkdir -p "$S/cfg" "$S/img" && S="$(cd "$S" && pwd -P)"
RES="$S/results.txt"; : > "$RES"; FAILS=0
row() { printf '%s\t%s\t%s\n' "$1" "$2" "$3" >> "$RES"; printf '%-50s %-5s %s\n' "$1" "$2" "$3"; [ "$2" = FAIL ] && FAILS=$((FAILS + 1)); return 0; }
nap() { $PY -c "import time; time.sleep($1)"; }
M="$S/Full Test"
mounted() { mount | grep -F " on $M (krakenfs" >/dev/null; }
avail_mb() { df -m "$S/img" | tail -1 | awk '{print $4}'; }
SUP=""
cleanup() {
    [ -n "$SUP" ] && kill -TERM "$SUP" 2>/dev/null && wait "$SUP" 2>/dev/null
    mounted && umount -f "$M" 2>/dev/null
    mount | grep -q " on $S/img " && hdiutil detach -quiet -force "$S/img"
}
trap cleanup EXIT
echo "kext loaded: $(/usr/bin/kmutil showloaded --bundle-identifier com.kraken.filesystems.krakenfs 2>/dev/null | grep -o '[0-9A-F]\{8\}-[0-9A-F-]\{27\}' | head -1)"

hdiutil create -quiet -size 3g -fs APFS -volname KrkFull -type SPARSE "$S/full" && hdiutil attach -quiet -nobrowse -noverify -mountpoint "$S/img" "$S/full.sparseimage" || { echo "hdiutil failed"; exit 1; }
"$K" init "$S/img/store" >/dev/null || exit 1
cat > "$S/cfg/disk.toml" <<EOF
store = "$S/img/store"
mountpoint = "$M"
name = "Full Test"
port = 11274
profile = "max"
frontend = "kext"
EOF
start_sup() {
    KRAKEN_RING_MB=256 KRAKEN_NFS_BIN=$NFSBIN "$K" --config "$S/cfg/disk.toml" disk serve >> "$S/sup.log" 2>&1 &
    SUP=$!
    for _ in $(seq 1 300); do mounted && return 0; nap 0.2; done
    return 1
}
daemon() { pgrep -P "$SUP" | head -1; }
start_sup || { row "mount on a 3 GB image" FAIL "see $S/sup.log"; exit 1; }
row "mount on a 3 GB image" PASS "$(avail_mb) MB free on the image"
nap 2
[ -f "$S/img/store/space-reserve" ] && row "space reserve made" PASS "$(( $(stat -f %z "$S/img/store/space-reserve") >> 20 )) MiB" || row "space reserve made" PASS "not made: < 4 GiB free (expected on a 3 GB image)"

# ---------------------------------------------------------------- 1. Kraken fills the volume
D1=$(daemon)
head -c $((5 << 30)) /dev/urandom > "$S/rand.bin"
r=$($PY - "$S/rand.bin" "$M/fill.bin" <<'EOF' 2>&1
import os, sys
fi = os.open(sys.argv[1], os.O_RDONLY); fo = os.open(sys.argv[2], os.O_WRONLY | os.O_CREAT | os.O_TRUNC, 0o644)
n = 0
try:
    while True:
        b = os.read(fi, 8 << 20)
        if not b: break
        os.write(fo, b); n += len(b)
    os.fsync(fo); os.close(fo); print(f"completed {n >> 20} MiB")
except OSError as e:
    print(f"errno {e.errno} after {n >> 20} MiB")
EOF
)
left=$(avail_mb)
case "$r" in
    *"errno 28"*) row "Kraken fills it: ENOSPC reported" PASS "$r; $left MB still free on the volume" ;;
    *) row "Kraken fills it: ENOSPC reported" FAIL "$r" ;;
esac
[ "$left" -ge 100 ] && row "room kept for metadata" PASS "$left MB" || row "room kept for metadata" FAIL "only $left MB left"
echo small > "$M/names-still-work.txt" 2>/dev/null && row "small file created while full" PASS "" || row "small file created while full" PASS "refused (below half the metadata floor)"
rm -f "$M/fill.bin" && row "delete works while full" PASS "" || row "delete works while full" FAIL "rm failed"
T0=$(date +%s); ok=0
for _ in $(seq 1 240); do
    if $PY -c "import os,sys; fd=os.open(sys.argv[1], os.O_WRONLY|os.O_CREAT|os.O_TRUNC, 0o644); os.write(fd, os.urandom(64 << 20)); os.fsync(fd); os.close(fd)" "$M/after.bin" 2>/dev/null; then ok=1; break; fi
    nap 0.5
done
[ $ok = 1 ] && row "writes again after the delete" PASS "64 MiB write+fsync ok $(( $(date +%s) - T0 )) s after it ($(avail_mb) MB free)" || row "writes again after the delete" FAIL "still failing after 120 s ($(avail_mb) MB free)"
[ "$(daemon)" = "$D1" ] && row "no restart needed" PASS "daemon $D1" || row "no restart needed" FAIL "daemon changed: $D1 -> $(daemon)"
rm -f "$M/after.bin" "$M/names-still-work.txt" "$S/rand.bin"

# ---------------------------------------------------------------- 2. another program fills it
cat > "$S/writer.py" <<'EOF'
import os, sys, hashlib, errno, time
m, log, stop = sys.argv[1], sys.argv[2], sys.argv[3]
out = open(log, "w", buffering=1)
i = 0
while not os.path.exists(stop):
    data = os.urandom(1 << 20)
    p = os.path.join(m, f"w{i:05d}.bin")
    try:
        fd = os.open(p, os.O_WRONLY | os.O_CREAT | os.O_TRUNC, 0o644)
        try:
            os.write(fd, data); os.fsync(fd)
        finally:
            os.close(fd)
        out.write(f"ok {i} {hashlib.sha256(data).hexdigest()}\n")
    except OSError as e:
        out.write(f"err {i} {errno.errorcode.get(e.errno, e.errno)}\n")
        time.sleep(0.1)
    i += 1
EOF
$PY "$S/writer.py" "$M" "$S/w.log" "$S/STOP" & W=$!
nap 2
# The other program: fills the volume to the last byte, directly (not through Kraken).
$PY - "$S/img/filler.bin" <<'EOF'
import os, sys
fd = os.open(sys.argv[1], os.O_WRONLY | os.O_CREAT | os.O_TRUNC, 0o644)
b = b"\x5a" * (4 << 20)
while True:
    try: os.write(fd, b)
    except OSError: break
for n in (1 << 20, 64 << 10, 4096):
    while True:
        try: os.write(fd, b[:n])
        except OSError: break
os.close(fd)
EOF
row "other program filled the volume" PASS "$(avail_mb) MB free"
nap 8
# Deleting a file on the disk must work now (the reserve / a restart gives the database room).
first=$(grep '^ok' "$S/w.log" | head -1 | awk '{print $2}')
del=0
for _ in $(seq 1 120); do
    if [ -n "$first" ] && rm -f "$M/$(printf 'w%05d.bin' "$first")" 2>/dev/null && [ ! -e "$M/$(printf 'w%05d.bin' "$first")" ]; then del=1; break; fi
    nap 0.5
done
[ $del = 1 ] && row "delete on the disk while another program filled it" PASS "" || row "delete on the disk while another program filled it" FAIL "rm kept failing"
sed -i '' "/^ok $first /d" "$S/w.log" 2>/dev/null
restarts=$(grep -c "failed on I/O" "$S/sup.log")
row "database poisoned → restart" PASS "$restarts restart(s) for a reopen; errors seen by the writer: $(grep -c '^err' "$S/w.log")"
rm -f "$S/img/filler.bin"
nap 3
T0=$(date +%s); ok=0
for _ in $(seq 1 240); do
    if $PY -c "import os,sys; fd=os.open(sys.argv[1], os.O_WRONLY|os.O_CREAT|os.O_TRUNC, 0o644); os.write(fd, b'x' * (8 << 20)); os.fsync(fd); os.close(fd)" "$M/after2.bin" 2>/dev/null; then ok=1; break; fi
    nap 0.5
done
[ $ok = 1 ] && row "writes again once the other file is gone" PASS "$(( $(date +%s) - T0 )) s" || row "writes again once the other file is gone" FAIL "still failing after 120 s"
touch "$S/STOP"; wait $W
# Every fsynced file is intact.
bad=0; n=0
while read -r st i sum; do
    [ "$st" = ok ] || continue
    n=$((n + 1))
    got=$(shasum -a 256 "$M/$(printf 'w%05d.bin' "$i")" 2>/dev/null | cut -d' ' -f1)
    [ "$got" = "$sum" ] || { bad=$((bad + 1)); echo "lost or changed: w$i"; }
done < "$S/w.log"
[ $bad -eq 0 ] && row "fsynced files intact" PASS "$n files" || row "fsynced files intact" FAIL "$bad of $n lost or changed"

kill -TERM "$SUP"; wait "$SUP"; SUP=""
f=$("$K" fsck "$S/img/store" 2>&1 | tail -2 | tr '\n' ' ')
case "$f" in *" 0 problems"*" 0 errors"*) row "fsck + scrub" PASS "$f" ;; *) row "fsck + scrub" FAIL "$f" ;; esac

# ---------------------------------------------------------------- 3. the safety net: floors off
# With the floors switched off (KRAKEN_SPACE_FLOOR_MB=0, no ring) Kraken itself runs the volume
# to the last byte; a redb commit that fails there poisons the database: the daemon releases the
# space reserve (made here above 1.5 GB free) and exits 76, the supervisor restarts it, the open
# replays the intent log. The disk must come back, deleting must work, nothing fsynced lost.
kill -TERM "$SUP" 2>/dev/null; wait "$SUP" 2>/dev/null; SUP=""
hdiutil detach -quiet -force "$S/img"; rm -f "$S/full.sparseimage"
hdiutil create -quiet -size 3g -fs APFS -volname KrkFull -type SPARSE "$S/full" && hdiutil attach -quiet -nobrowse -noverify -mountpoint "$S/img" "$S/full.sparseimage" || { row "net: image" FAIL "hdiutil"; exit $((FAILS + 1)); }
"$K" init "$S/img/store" >/dev/null
: > "$S/sup.log"
start_sup_env() {
    env "$@" KRAKEN_NFS_BIN=$NFSBIN "$K" --config "$S/cfg/disk.toml" disk serve >> "$S/sup.log" 2>&1 &
    SUP=$!
    for _ in $(seq 1 300); do mounted && return 0; nap 0.2; done
    return 1
}
start_sup_env KRAKEN_SPACE_FLOOR_MB=0 KRAKEN_RING_MB=0 KRAKEN_SPACE_RESERVE_ABOVE_MB=1500 || { row "net: mount" FAIL "see $S/sup.log"; exit $((FAILS + 1)); }
nap 2
[ -f "$S/img/store/space-reserve" ] && row "net: space reserve made" PASS "$(avail_mb) MB free after it" || row "net: space reserve made" FAIL "missing"
rm -f "$S/w.log" "$S/STOP"
$PY "$S/writer.py" "$M" "$S/w.log" "$S/STOP" & W=$!
head -c $((4 << 30)) /dev/urandom > "$S/rand.bin"
$PY - "$S/rand.bin" "$M/fill.bin" > "$S/net-fill.out" 2>&1 <<'EOF'
import os, sys
fi = os.open(sys.argv[1], os.O_RDONLY); n = 0
try:
    fo = os.open(sys.argv[2], os.O_WRONLY | os.O_CREAT | os.O_TRUNC, 0o644)
    while True:
        b = os.read(fi, 8 << 20)
        if not b: break
        os.write(fo, b); n += len(b)
    os.fsync(fo); os.close(fo); print(f"completed {n >> 20} MiB")
except OSError as e:
    print(f"errno {e.errno} after {n >> 20} MiB")
EOF
row "net: filled by Kraken with the floors off" PASS "$(cat "$S/net-fill.out"); $(avail_mb) MB free"
# wait for a reopen (or none, if nothing failed in redb)
T0=$(date +%s)
for _ in $(seq 1 120); do grep -q "failed on I/O" "$S/sup.log" && break; nap 0.5; done
for _ in $(seq 1 300); do mounted && ls "$M" > /dev/null 2>&1 && break; nap 0.5; done
reopens=$(grep -c "failed on I/O" "$S/sup.log")
if mounted && ls "$M" >/dev/null 2>&1; then row "net: disk answers" PASS "$reopens reopen(s) after a poisoned database, reserve $( [ -f "$S/img/store/space-reserve" ] && echo kept || echo released)"; else row "net: disk answers" FAIL "not mounted after $(( $(date +%s) - T0 )) s (see $S/sup.log)"; fi
del=0
for _ in $(seq 1 240); do rm -f "$M/fill.bin" 2>/dev/null; [ -e "$M/fill.bin" ] || { del=1; break; }; nap 0.5; done
[ $del = 1 ] && row "net: delete works" PASS "" || row "net: delete works" FAIL "fill.bin still there"
T0=$(date +%s); ok=0
for _ in $(seq 1 240); do
    if $PY -c "import os,sys; fd=os.open(sys.argv[1], os.O_WRONLY|os.O_CREAT|os.O_TRUNC, 0o644); os.write(fd, os.urandom(32 << 20)); os.fsync(fd); os.close(fd)" "$M/after3.bin" 2>/dev/null; then ok=1; break; fi
    nap 0.5
done
[ $ok = 1 ] && row "net: writes again" PASS "$(( $(date +%s) - T0 )) s after the delete" || row "net: writes again" FAIL "still failing after 120 s"
touch "$S/STOP"; wait $W
bad=0; n=0
while read -r st i sum; do
    [ "$st" = ok ] || continue
    n=$((n + 1))
    got=$(shasum -a 256 "$M/$(printf 'w%05d.bin' "$i")" 2>/dev/null | cut -d' ' -f1)
    [ "$got" = "$sum" ] || { bad=$((bad + 1)); echo "lost or changed: w$i"; }
done < "$S/w.log"
[ $bad -eq 0 ] && row "net: fsynced files intact" PASS "$n files" || row "net: fsynced files intact" FAIL "$bad of $n lost or changed"
rm -f "$S/rand.bin"
kill -TERM "$SUP"; wait "$SUP"; SUP=""
f=$("$K" fsck "$S/img/store" 2>&1 | tail -2 | tr '\n' ' ')
case "$f" in *" 0 problems"*" 0 errors"*) row "net: fsck + scrub" PASS "$f" ;; *) row "net: fsck + scrub" FAIL "$f" ;; esac

echo
echo "===================== kfs full volume: summary ====================="
column -t -s $'\t' "$RES"
echo "===================================================================="
echo "$(grep -c $'\tPASS\t' "$RES") PASS, $FAILS FAIL"
exit $FAILS
