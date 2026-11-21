# Write engine: getting large writes past the SSD (design notes, 2026-09-27)

## Measurements (M4 Max, 1 GiB realistic file, ~2–2.8× compressible, 8 MiB pwrites + fsync)

| | first file | 10 GiB unique, sustained |
|---|---|---|
| APFS | 6–8 GB/s (the controller cache takes ~4 GB) | ~1.5 GB/s |
| Kraken (kext, daemon of 27 Sep) | ~5 GB/s | 1.56 GB/s (10.7 → 3.8 GB stored, all sealed 1.3 s after the last fsync) |

* Kernel → daemon write path alone (daemon answers without storing): ~10.5 GB/s.
* The kext keeps ONE 8 MiB WRITE in flight per writing thread: `cluster_write` sends a full
  cluster through `fuse_internal_strategy`, which waits for the answer (`fdisp_wait_answ`,
  kext/src/fuse_internal.c ~1610) inside the program's write(2). Throughput = 8 MiB / (copy into
  the page cache + transfer + daemon latency). Daemon latency is paid 1:1.
* Deferring sealing does not remove the slowdown of a write series: the raw bytes written into
  the APFS hot files are written back by APFS and hit APFS's sustained limit.

Done so far: WRITE handled on the session thread straight from its buffer (no copy, no pool
hand-off: 3.7 → ~5 GB/s); 2 fuser session threads (macOS enabled in the vendored fuser) so a
lookup never waits long behind a write.

## Experiment: hot files kept off the SSD (RAM disk, 27 Sep)

The scratch store's `hot/` pointed at an APFS RAM disk (`hdiutil attach -nomount ram://…` +
`diskutil erasevolume APFS`, no root needed); 10 × 1 GiB unique data, 8 MiB pwrites + fsync each:

| | sustained, 10 GiB |
|---|---|
| APFS | 1.52 GB/s |
| Kraken, hot files on the SSD | 1.56 GB/s |
| Kraken, hot files in RAM (stream from 128 MiB, checkpoints 256 MiB) | 2.05 GB/s (all sealed 1.1 s after the last fsync) |
| Kraken, hot files in RAM, sealing deferred (write path alone) | 3.45 GB/s (6 GB/s for the first 6 GiB) |

So keeping raw bytes off the SSD is worth ~+35 % sustained today; the rest is the ingest
competing with the writer for CPU / memory bandwidth (zstd-3 on 16 threads ≈ 5 GB/s alone;
zstd-1 only ~30 % faster). Beyond that: fewer copies (compress straight from the WRITE buffer,
design B) and several WRITEs in flight (stage 3).

## Current path (what B changes)

write(2) → kext `cluster_write` (nosyncwrites) → 8 MiB FUSE WRITE → `KfsFs::write`
(nfs/src/kfs/adapter.rs) → `KfsCore::write` (write_locks[ino % 64]) → `Store::write_at`
(core/src/store/mutate.rs: `media_write_gate` holds `seal_gate` shared; `try_cow_append` /
`prepare_write`; `hot_fd` → pwrite into the APFS page cache; `note_write`; `write_meta_impl`
= `Op::WriteMeta`, non-durable) → RELEASE → `notify_commit` → sealer (`seal_batch` 100 ms
later, or `stream_advance` for tails ≥ `stream_min_bytes` = 1 GiB) → chunk (CDC), BLAKE3,
`compress_smart`, `append_batch` (segment writer, F_FULLFSYNC at 256 MiB rotations) →
`segs.sync()` F_FULLFSYNC → `seal_gate` exclusive → durable redb transaction → hot file deleted.

Crash invariants today: data before size for hot files (I1); copy-on-write append: metadata
before data (I2); overlay F_BARRIERFSYNC'd before `CowRange` is logged (I3); records
F_FULLFSYNC'd before a durable transaction references them, punches only after that commit (I4);
hot files of deleted inodes removed only once durable (I5); inode numbers never reused (I6); log
replay stops at the first torn record or gap — recovery is a prefix (I7); unpublished stream
records protected by `FloorRegistry` (I8). A WRITE reply survives a daemon kill -9 (the hot
file is in the page cache); fsync survives a kernel panic; F_FULLFSYNC survives power loss.

## Design B: compress-before-write

Never write the raw bytes of a large sequential write into the APFS hot file.

* **Staging ring**: POSIX shared memory (`shm_open`, ~1 GiB): survives the daemon process (not a
  reboot), is not file-backed (nothing written back to the SSD), gives back-pressure. The
  restarted daemon reattaches.
* **B1 WRITE fast path** (`try_stage` in `write_at`, before `try_cow_append`): hot, not media,
  WRITE at the stream frontier of a new/truncated file, first WRITE ≥ 1 MiB → copy into a ring
  slot {ino, off, len, gen, xxh3} (the copy replaces today's pwrite) → `WriteMeta` (size) →
  wake the ingest → reply.
* **B2 ingest**: a per-inode WriteStream reusing `stream.rs` (source abstraction for
  `read_window`: ring or file; `Cdc::ends`, `stream_ingest` unchanged). Publishing via a new
  logged, non-durable `Op::Append { ino, base, end, size, extents, now }` — same table changes as
  `stream_publish`, no `seal_gate`, no punch; before logging it, `Segments::flush()` pushes the
  BufWriter into the fd (kill -9 safe). Ring slots freed up to the published end; the leftover
  after the last cut (< max chunk) stays in the ring. `Op::Append` is non-critical (no 50 ms log
  F_FULLFSYNC).
* **B3 fsync**: drain this inode's ring to the last cut, publish, write the leftover into the
  overlay file (the existing "streamed copy-on-write tail" state), then `segs.sync(Plain|Full)` +
  overlay fsync + `sync_log(Plain|Full)`. No raw GiB ever reaches the disk.
* **B4 fallback ("detach")**: publish what is ready, write the rest of the ring into the overlay
  file, drop the stream → an ordinary copy-on-write-tail file. Triggers: WRITE off the frontier
  (after a small reorder window; covers mmap writes via page-out), truncate/size change, a read of
  the unpublished tail (unless served from the ring), ENOSPC on append, shutdown; unlink drops.
  `scan_hot` skips attached inodes; RELEASE finishes the stream at once.
* **B5 recovery**: after `replay_log`, `recover_ring` writes every valid slot at/after the
  published end into the overlay file, then `recover_hot` as today. After an OS crash the ring is
  gone: trim the size to the data present (as `recover_hot` does). Nothing fsynced depends on it.
* Invariants: W1 an acknowledged WRITE is in a checksummed slot or in published records; W2 an
  `Append` is logged only after its records reached the segment fd; W3 any `sync_log` covering
  an `Append` first syncs the segments at least as strongly; W4 recovery ignores slots below the
  published end (idempotent); W5 refcounts change only in logged transactions, floors protect
  unpublished records. ENOSPC: stage only while free space ≥ ring bytes + reserve, else the hot
  path (errors reach fsync/close via the kext's write-back error tracking).
* Expected: sustained ≈ SSD sustained × compression ratio (~1.5 × 2.8 ≈ 4 GB/s), first file
  ~5 GB/s with the kext unchanged.

## Stage plan

0. Interference: F_BARRIERFSYNC instead of F_FULLFSYNC where a later F_FULLFSYNC redb commit
   follows (segment rotations `segment.rs` ~431/467/499), plain fsync for parity sidecars
   (`parity.rs` ~303); unlink sealed hot files after releasing `seal_gate` via a rename under it.
1. Logged publishes: `Op::Append`, `publish_logged`, `Segments::flush`/`sync(mode)`, the
   `sync_log` pre-hook; first used for today's stream checkpoints (stream_min ~64 MiB). Tests:
   wire round trip, replay idempotence, `simulate_crash` at every step, OS-crash hook truncating
   segments to their synced length (no dangling extent).
   **Done (27 Sep).** Segment rotations, `rotate` and the record sync before every durable
   commit are F_BARRIERFSYNC (`Journal::sync_segments`); sidecars plain fsync (a torn one is
   `Stale` and rebuilt by `parity_verify(true)`); sealed hot files are renamed to
   `hot/<ino>.trash-<n>` under `seal_gate` and unlinked after it. `Op::Append` (tag 17) through
   `append_impl` → `publish_tables` (shared with the durable final seal), exclusion by the
   per-inode gate (`inode_gates`, held shared by `write_at` / size changes), W3 in
   `Journal::sync_appends` (called by `sync_log`, `Journal::sync`, `durable_txn`), per-strength
   flush tracking (`durable_at`), replay verifies every record it inserts a row for. The punch
   of a logged checkpoint follows `sync_log(Barrier)`. Test hooks: `Store::simulate_kill9`,
   `simulate_os_crash`, `stop_logged_publish_at(PublishStage)`; KRAKEN_IO_PROFILE=1 prints
   flush / gate / WRITE timings with the ingest log line. Thresholds stay 1 GiB / 1 GiB (64/256
   measured ~5–7 % slower: the hot pages reach the SSD before a checkpoint can punch them).
   The remaining writer stall is the durable final seal (`seal_gate` + `wlock` across the redb
   F_FULLFSYNC: 20–100 ms under write-back).
2. Ring + WriteStream + fsync drain + detach + `recover_ring`. Tests: `simulate_kill9` at every
   point (after slot copy, after WriteMeta, after append before flush, after flush before
   Append, before slot free, mid-detach, mid-fsync — all acknowledged bytes present); OS-crash
   simulation (ring dropped, log cut to synced length: fsynced prefix intact, fsck clean);
   F_FULLFSYNC; dedup of a second and of a shifted copy; every fallback; ENOSPC on a small
   sparse-image store; audio files; all profiles; kext runs: 20 random kill -9 during a 4 GiB dd,
   fsync-then-kill, 6 × 1 GiB distinct/identical series.

   **Done (28 Sep)**, with the final seal of every stream a logged publish too (no durable
   commit, no `seal_gate`; the hot file is unlinked after `sync_log(Barrier)`). core/src/store/
   ring.rs: `Ring` (shm `/krk-<path hash>`, 1 MiB slots, {ino, off, len, seq, xxh3} per slot,
   FREE → FILLING → VALID), `WriteStream`, `ring_stage` (B1), `ring_detach` / `ring_drop` /
   `ring_published`, `ring_read` (the unpublished tail is served from the ring, no detach),
   `recover_ring` (B5, before `recover_hot`), `ring_shutdown`. stream.rs: `Source::{File, Ring}`,
   `ring_drain` (B3). seal.rs `ring_pass` (step 0; RELEASE → `notify_release` finishes at once).
   The daemon enables it (`KRAKEN_RING_MB`, default 1024; the engine alone does not). Kext, auto
   profile, 10 × 1 GiB unique + fsync: SSD writes 15.4 → 4.7 GB, everything sealed < 1 s after
   the last fsync (was 6.5 s), writer stalls ≤ 57 ms (were up to 255 ms); write+fsync is now
   bounded by the ingest (1.2 GB/s on balanced's 6 threads, 2.35 GB/s on max's 16). Found on the
   way: a failed segment flush (ENOSPC) between a record's header and payload shifted every later
   record's location — `append_batch` now buffers records whole.
3. Asynchronous kext writes (several WRITEs in flight, completion callback as for fsync:
   `fuse_insert_callback` + `fuse_insert_message`), errors recorded, EIO for all outstanding on
   daemon death; needs install + reboot per build. Only this lifts the first-file speed above
   APFS's 6–8 GB/s burst.
   *Implemented as kext build 7* (kext/CHANGES.md, "Build 7: asynchronous write-behind"): one
   WRITE per write-behind cluster buffer (≤ max_write), up to 8 per mount in flight
   (`sysctl vfs.generic.krakenfs.tunables.async_writes`, 0 = off), payload mapped only inside the
   daemon's device read, completion from the answer; fsync/close/release/reclaim/setattr drain
   the file's outstanding WRITEs; a per-mount watchdog declares a hung daemon dead after
   2 × daemon_timeout. Reviewed twice adversarially; built and statically validated.
   *Build 8:* per mount — asynchronous only with the mount option `kfs_async_writes` (disk.toml
   `kext_features = ["async-writes"]`, `kraken disk set-option kext-async-writes on`, taken at
   the next mount; the daemon passes kext features only when the loaded kext is build 8+), so it
   is tested on scratch volumes without root (`bench/kfs_async.sh`: smoke, A/B, kill -9 during
   large writes, kill -STOP watchdog, ENOSPC, SIGTERM, exec after copy) before the user's disk
   gets it; `tunables.async_writes` (default 8) = 0 turns it off everywhere.

   **Found by its ENOSPC row (28 Sep, any build):** when the store's volume fills up completely,
   a redb commit fails with ENOSPC and redb then refuses every later transaction ("Previous I/O
   error occurred. Please close and re-open the database") — unlink, mkdir, create all returned
   EIO until the daemon restarted, so space could not be freed through the disk. **Fixed** by
   core/src/store/space.rs: floors (client WRITEs get ENOSPC below 256 MiB + 512 MiB + the ring,
   new names below 128 MiB, segment appends below 256 MiB — sealing waits, data stays in hot
   files / the ring; deletes, renames, truncations never refused), a 256 MiB `space-reserve`
   file the daemon keeps (released below 128 MiB free, made again above 4 GiB), and a poisoned
   database → reserve released → exit 76 → supervisor restart (the open replays the log).
   bench/kfs_full.sh (3 GB image, supervisor, kext): Kraken fills it → ENOSPC with 785 MB left,
   delete works, writes again 3 s later, no restart; another program fills it to 32 MB → the
   disk keeps answering, delete works, writes resume at once; floors off → reserve released at
   124 MiB, still no poisoning; forced poisoning → remount in 0.5 s; fsynced files intact and
   fsck clean in every case (21/21).

## Small files (28 Sep)

* **Through the ring, sealed in batches** (ring.rs `ring_small` / `ring_seal_small`): 64 KiB
  slots; any first WRITE at offset 0 attaches the file; a file ≤ 1 MiB never starts a stream —
  once released / quiet / committed it joins one batch per sealer pass: bytes copied out after
  reading each file's write generation, one ingest (INLINE row up to `inline_max`, chunks above),
  `Segments::flush` (W2), the files' inode gates taken exclusively in stripe order, generations
  re-checked, ONE logged `Op::SealSmall` (tag 18, non-critical, raises `append_hi` so W3
  applies), then slots freed (W4). No APFS hot file is created, read or unlinked for them. More
  than 256 WRITEs < 16 KiB between two publishes detaches the file to the hot path.
* **Cheaper mutations:** the first 16 MiB of the intent log are preallocated and mapped shared
  (a record = memcpy; `sync_log` msyncs the dirty range before its fsync / barrier / full flush;
  after a checkpoint the region is reused from 0 — stale records carry sequence numbers the
  durable commit covers, `read_log` skips them; `KRAKEN_LOG_PWRITE=1` = pwrite as before);
  tables opened lazily per transaction; the inode high-water mark committed 1024 ahead; short
  metadata ops on the fuser session thread unless a durable commit holds the mutation lock
  (`KRAKEN_KFS_INLINE_META=0` = pool).
* Residual risk accepted: with APFS snapshots (Time Machine local snapshots) overwriting the
  mapped log region needs new blocks, so on a full SSD the error surfaces at the next msync
  (fsync / periodic flush) instead of at the mutation — the same failure domain as the redb
  commits and segments on a full disk.
* Measured (kext, eco profile, battery): ditto /Applications/Utilities (3 026 items) 2.05–2.4 →
  1.46–1.6 s (APFS 0.45); Xcode (166 836 items) 137 → 108 s (APFS 26); rm -rf of ~12 100 items
  2.65–2.8 → 2.28–2.41 s. Per mutation (µs): create 43.9 → 19.5, setattr 13.4 → 6.8, set_xattr
  19.1 → 9.8, rename 29.1 → 20.7, mkdir 26.3 → 17.5, unlink 56.7 → 50.6.
* Evaluated, not done: a write-back metadata cache over redb (≤ ~8 % left after the above; every
  reader, the sealer, compaction and fsck would have to see the uncommitted batch). What remains
  is kernel round trips: kext build 8's caches (opt-in mount options, kext/CHANGES.md).
