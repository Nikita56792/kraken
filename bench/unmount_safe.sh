#!/bin/sh
# Unmounts a Kraken test volume without ever hanging the shell: normal umount (5 s) →
# force umount for krakenfs/NFS → stop the daemon serving this mountpoint (kraken-nfs or legacy
# macFUSE) → kill legacy macFUSE FSKit appex if still mounted → verify.
M="${1:?mountpoint}"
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
is_mounted() {
    run_timeout 3 sh -c 'mount | grep -qF " on $1 ("' _ "$M"
}
is_kfs_mount() {
    run_timeout 3 sh -c 'mount | grep -qF " on $1 (krakenfs"' _ "$M"
}
run_timeout 5 umount "$M" 2>/dev/null
is_mounted || { echo "unmounted $M"; exit 0; }
if is_kfs_mount; then
    run_timeout 5 umount -f "$M" 2>/dev/null
    is_mounted || { echo "unmounted $M (forced krakenfs)"; exit 0; }
fi
# Stop only daemons associated with this mountpoint (never touch an unrelated Kraken Disk).
/usr/bin/python3 - "$M" <<'PY'
import ctypes, os, re, signal, subprocess, sys

m = sys.argv[1]
m_norm = m.rstrip("/") if m != "/" else m
targets = {m, m_norm}

libc = ctypes.CDLL(None)

def get_argv(pid):
    mib = (ctypes.c_int * 3)(1, 49, pid)  # CTL_KERN, KERN_PROCARGS2
    sz = ctypes.c_size_t(0)
    if libc.sysctl(mib, 3, None, ctypes.byref(sz), None, 0) != 0 or sz.value < 4:
        return None
    buf = ctypes.create_string_buffer(sz.value)
    if libc.sysctl(mib, 3, buf, ctypes.byref(sz), None, 0) != 0:
        return None
    raw = buf.raw[:sz.value]
    argc = int.from_bytes(raw[:4], "little", signed=True)
    i = raw.find(b"\0", 4)
    if i < 0:
        return None
    while i < len(raw) and raw[i] == 0:
        i += 1
    argv = []
    for _ in range(argc):
        j = raw.find(b"\0", i)
        if j < 0:
            break
        argv.append(raw[i:j].decode("utf-8", "surrogateescape"))
        i = j + 1
    return argv

def token_matches(tok):
    if tok in targets:
        return True
    tok_norm = tok.rstrip("/") if tok != "/" else tok
    if tok_norm in targets:
        return True
    if "=" in tok:
        val = tok.split("=", 1)[1]
        val_norm = val.rstrip("/") if val != "/" else val
        if val in targets or val_norm in targets:
            return True
    return False

token_re = re.compile(r'(?:^|\s|=)(?:' + '|'.join(re.escape(t) for t in targets) + r')/?(?:$|\s)')

out = subprocess.check_output(["ps", "-axo", "pid=,command="], text=True)
for line in out.splitlines():
    parts = line.strip().split(None, 1)
    if len(parts) != 2:
        continue
    pid, cmd = int(parts[0]), parts[1]
    if pid == os.getpid():
        continue
    if not any(k in cmd for k in ("kraken-nfs", "fuse/kraken_ll", "fuse/kraken_fuse")):
        continue
    argv = get_argv(pid)
    if argv is not None:
        matched = any(token_matches(a) for a in argv)
    else:
        matched = bool(token_re.search(cmd))
    if matched:
        try:
            os.kill(pid, signal.SIGTERM)
        except OSError:
            pass
PY
sleep 1
run_timeout 5 umount -f "$M" 2>/dev/null
is_mounted || { echo "unmounted $M (daemon stopped)"; exit 0; }
if run_timeout 3 sh -c 'mount | grep -F " on $1 (" | grep -qi macfuse' _ "$M"; then
    pkill -9 -f "fsmodule.macfuse " 2>/dev/null; sleep 2
    is_mounted || { echo "unmounted $M (FSKit appex killed)"; exit 0; }
fi
echo "STILL MOUNTED: $M (reboot may be required)"
exit 1
