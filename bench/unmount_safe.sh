#!/bin/sh
# Unmounts a Kraken test volume without ever hanging the shell: normal umount (5 s) →
# stop our daemon → kill the macFUSE FSKit appex (releases a wedged FSKit mount) → verify.
M="${1:?mountpoint}"
timeout 5 umount "$M" 2>/dev/null
timeout 3 sh -c "mount | grep -q ' $M '" || { echo "unmounted $M"; exit 0; }
pkill -f "fuse/kraken_ll|fuse/kraken_fuse|kraken-nfs" 2>/dev/null; sleep 1
timeout 3 sh -c "mount | grep -q ' $M '" || { echo "unmounted $M (daemon stopped)"; exit 0; }
pkill -9 -f "fsmodule.macfuse " 2>/dev/null; sleep 2
timeout 3 sh -c "mount | grep -q ' $M '" && { echo "STILL MOUNTED: $M (reboot may be required)"; exit 1; }
echo "unmounted $M (FSKit appex killed)"
