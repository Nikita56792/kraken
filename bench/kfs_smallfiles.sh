#!/bin/bash
# bench/kfs_smallfiles.sh <scratch dir> <extra mount opts> [runs]: ditto /Applications/Utilities into a fresh kfs mount
L=$1; ROOT="$(cd "$(dirname "$0")/.." && pwd)"; RUNS=${3:-3}
[ -d $L ] && chmod -R u+w $L; rm -rf $L; mkdir -p "$L/mnt"; $ROOT/core/target/release/kraken init $L/store >/dev/null
KRAKENFS_EXTRA_OPTS="$2" $ROOT/nfs/target/release/kraken-nfs $L/store --auto --frontend kfs --mountpoint "$L/mnt" --volname SF >> $L/log 2>&1 & P=$!
for i in $(seq 1 100); do mount | grep -q " on $L/mnt (krakenfs" && break; /usr/bin/python3 -c 'import time; time.sleep(0.1)'; done
for r in $(seq 1 $RUNS); do
  T0=$(/usr/bin/python3 -c 'import time;print(time.time())'); ditto /Applications/Utilities "$L/mnt/u$r"; /usr/bin/python3 -c "import time;print('run $r: ditto %.2fs'%(time.time()-$T0))"
done
kill -TERM $P; wait $P; chmod -R u+w $L; rm -rf $L
