# KrakenFS — changes relative to osxfuse 3.8.3

Base: `https://github.com/osxfuse/kext`, branch `support/osxfuse-3`, commit
`416c143` (last open-source osxfuse 3.x kernel extension, osxfuse 3.8.3),
common headers from `osxfuse/osxfuse` branch `archive/osxfuse-3`, mount
helper from `osxfuse/support`. The complete source diff is
`osxfuse-port.diff`; every modified spot in the sources is marked
`KrakenFS:`.

Build target: arm64e, macOS 27.0 SDK, Apple clang 21, `-mkernel`, linked with
`-Xlinker -kext -lkmod -lcc_kext`, only `_kmod_info` exported, ad-hoc signed.

## 1. Port to arm64e / macOS 27 (KPI-only)

| # | change | why |
|---|---|---|
| P1 | `fuse_kludges.c` rewritten. Removed all reads/writes of `struct vnode` and `struct thread` at hard-coded offsets (`v_name`, `v_parent`, `v_lflag`, `sched_flags`). | Private layouts; on macOS 27 they would read/corrupt random kernel memory. |
| P2 | "Is this thread being killed?" = `proc_exiting()` \|\| SIGKILL pending (`proc_issignal()`), via `vfs_context_proc(vfs_context_current())`. | Replaces `thread->sched_flags & TH_SFLAG_ABORT` peek. |
| P3 | `exchangedata` identity swap uses `vnode_update_identity()` (with iocounts on both parents, biglock released) instead of swapping `v_name`/`v_parent` in place; `parentvp`/`parent_nodeid` are swapped too. NULL parents rejected. | KPI; keeps the kernel's parent usecounts and our node data consistent. |
| P4 | `vnode_isrecycled()` KPI instead of the kludge wrapper. | — |
| P5 | Hash table freed with `hashdestroy()` instead of `FREE()`. | `hashinit()` uses `kalloc_type()` now; `FREE` frees into the wrong heap (panic at kext unload). |
| P6 | `struct selinfo` storage: 256 bytes, 16-byte aligned (was 64 bytes, byte aligned); `selthreadclear()` before the session data is freed. | Embedded waitq lock uses atomics → alignment fault on arm64; no stale select-set links. |
| P7 | Size constants in bytes (`PAGE_SIZE` is a variable on arm64): min iosize 16 KiB, default 1 MiB, **max 16 MiB**. | Static initialisers; `FUSE_MAX_IOSIZE` was 8192 pages = 128 MiB (> 64 MiB UPL limit). |
| P8 | cdevsw uses the SDK's `eno_*` stubs; vnop default entry cast through `void (*)(void)`; deprecated `min()/max()` → `MIN()/MAX()` (same semantics as IOKit's macros). | Warning-clean with clang 21 (`-Wcast-function-type-mismatch`, `#pragma message`). |
| P9 | `-Wno-sign-conversion` (enabled implicitly by `-mkernel` in clang 21). All narrowing warnings (`-Wshorten-64-to-32`, `-Wimplicit-int-conversion`) stay on and were fixed (dirent fields, mode_t). Kernel headers via `-isystem`. | Rewriting hundreds of signed/unsigned conversions in mature code would be riskier than the warning is useful; SDK headers themselves are not warning-clean at a macOS 27 target. |
| P10 | `OSXFUSE_ENABLE_MACFUSE_MODE=0`: the legacy `macfuse.*` sysctl tree is never registered. | No clash with other FUSE implementations. |

## 2. Renaming (coexistence with macFUSE)

Bundle id `com.kraken.filesystems.krakenfs`, executable `KrakenFS`,
file system type `krakenfs` (`krakenfs_<fstypename>`), devices
`/dev/krakenfs0…63`, sysctl `vfs.generic.krakenfs.*`, lock group / malloc tag
named after the bundle id, log prefix `krakenfs:`, bundle path
`/Library/Filesystems/krakenfs.fs`, helper `mount_krakenfs`. The kext
exports only `_kmod_info`; all other symbols are local, so nothing can clash
with `io.macfuse.*` / `com.github.osxfuse.*`.

## 3. Performance-related changes

| # | change | details / safety |
|---|---|---|
| F1 | **Max iosize 16 MiB, default 1 MiB.** | `vfs_setioattr` (maxreadcnt/maxwritecnt/segcnt) follows iosize; the cluster layer allows UPLs up to 64 MiB. INIT `max_readahead` = 16 × iosize. |
| F2 | **Page-in/page-out offsets correct for any blocksize/iosize.** `VNOP_BLOCKMAP` returns the byte offset as the "physical block number" and the strategy routine uses `buf_blkno()` directly as the file offset. | osxfuse had the same bug as macFUSE 5.x: blockmap returned `foffset / blocksize`, strategy used `blkno * blocksize`, so every I/O not starting on a blocksize boundary was served from the rounded-down offset — with blocksize > page size (16 KiB on arm64) all page-ins of a small file read offset 0. xnu calls `VNOP_BLOCKMAP` for every cluster buffer and never interprets the unit; the run length is still clipped at EOF (the cluster layer relies on that to stop at EOF). The non-cluster buffer path maps the same way. |
| F3 | **`FOPEN_KEEP_CACHE` honoured.** With it, a file's pages stay in the unified buffer cache across opens; without it (and without `FOPEN_DIRECT_IO`/`FOPEN_PURGE_UBC`), a *new* file handle writes back and invalidates the file's cached pages (`ubc_msync(PUSHALL\|INVALIDATE\|SYNC)`), i.e. Linux semantics. No vnode/FSEvents notifications for this implicit purge. | osxfuse ignored `FOPEN_KEEP_CACHE` (kept the cache unless its private `FOPEN_PURGE_UBC` was set). Reused handles never purge. |
| F4 | **Timeouts honoured.** `attr_valid`/`entry_valid` are converted to absolute uptime deadlines with clamping (u64 seconds were cast to `time_t`: "forever" became −1, i.e. never cached). `entry_valid` is now tracked per reply: 0 → the name is not put in the name cache; >0 → an expired cached entry is purged and re-looked-up when `VNOP_LOOKUP` consults the cache. | Limitation: xnu's name-cache fast path may still resolve cached names without calling the file system (documented in PROTOCOL.md). |
| F5 | **`max_write` from the INIT reply honoured** (if ≥ 4096) for cache and direct-I/O writes. | osxfuse ignored it; a WRITE larger than the daemon's buffer failed. |
| F6 | GETXTIMES answered with ENOSYS is remembered. | fuser requests `FUSE_XTIMES` by default but answers ENOSYS → one round trip per getattrlist otherwise. |
| — | *Not done:* concurrent FUSE_READs for cluster read-ahead. | The strategy routine runs synchronously in the thread that issues the cluster I/O (and relies on the biglock/node-lock ownership of that thread). Issuing several READs in parallel needs worker threads completing buffers asynchronously — not a small or clearly safe change. With 1–16 MiB requests and sequential offsets the daemon can prefetch/decompress ahead itself. |

## 4. Robustness fixes (found in the line-by-line review)

Panics / memory safety
* R1 `fuse_device_open`: unlocked the global device mutex without holding it on the (unreachable) error paths.
* R2 `fuse_device_close` / `select`: `panic()` on missing session data → error return (use count still dropped).
* R3 `fuse_ipc_notify_audit`: `panic()` for notification code 0 (a daemon writing `unique=0,error=0`) → EINVAL. `fuse_body_audit`: panics for FORGET/GETLK/SETLK/SETLKW/unknown opcodes → EINVAL.
* R4 Notification payload length was never set (`iov.len = 0`), so the name bound check underflowed and up to 255 bytes were copied from beyond the buffer; now set, and notifications are limited to 4096 bytes.
* R5 Notifications before the mount completed dereferenced `data->mp == NULL` (`vfs_issynchronous(NULL)`); notifications are ignored unless INIT is done and the volume is mounted.
* R6 `FUSE_OSMalloc_canfail()` really can fail now (the "canfail" realloc path panicked on allocation failure) and rejects sizes > 2 GiB instead of truncating them to 32 bits; daemon-controlled reply sizes go through it.
* R7 GETXATTR/LISTXATTR/SETXATTR/REMOVEXATTR replies are audited (size query → 8 bytes, otherwise ≤ requested size) — previously unbounded kernel allocations.
* R8 `fusefs_lock()` FN_GETATTR wait: after a non-fatal signal it called `msleep(PDROP)` again without holding the mutex (unlock of an unowned mutex → panic) and spun; now bounded 100 ms sleeps, no spinning, and `FUSEFS_FORCE_LOCK` never fails.
* R9 Re-acquiring a node lock in the middle of a vnop (`open`, `mmap`, strategy, notification handlers) could fail and then return with the biglock/node lock not held while the wrapper unlocked them (panic); these re-locks use `FUSEFS_FORCE_LOCK`.
* R10 Strategy (`FN_CREATING` wait) unlocked/relocked the node lock unconditionally although `VNOP_STRATEGY` from page-in/page-out does not hold it (panic); now only if the current thread owns it; the `panic("no fufh")` became EIO + `buf_biodone`.
* R11 `fuse_filehandle_get/put` and flag translation panics → error returns; `vfs_unmount`/`vfs_getattr` without private data → no panic; `locked_vfsop` checks the private data.
* R12 FUSE_IOCTL reply: `param_len` bytes were copied regardless of the reply size (kernel heap over-read) → checked; the kernel address of the argument is no longer sent to the daemon.
* R13 Mount arguments: user-supplied strings are NUL-terminated before use.
* R14 `getxattr`/`listxattr` with a NULL `a_size` (in-kernel callers) no longer dereference it.
* R15 vfsstat update thread took the iocount *after* dropping its usecount on the root vnode.
* R16 `print_vnodes` sysctl with an open but unmounted device called `vfs_busy(NULL)`.

Deadlocks / hangs
* D1 **Lock order** device mutex → aw_mtx → tk_mtx was violated twice: a request timeout called `fdata_set_dead()` (device mutex) while holding its ticket mutex; and `fuse_reject_answers()` (device close) took ticket mutexes under `aw_mtx` while a signalled request held its ticket mutex and queued a FUSE_INTERRUPT (`aw_mtx`). Now `fdata_set_dead()` is called after `tk_mtx` is dropped, and rejected tickets are answered outside `aw_mtx`.
* D2 A request interrupted by a non-fatal signal before the daemon read it made the thread spin in `msleep(PCATCH)` until the daemon read it (with no timeout accounting). Now: fatal signal → abandoned (daemon never sees it); otherwise wait in 100 ms uninterruptible slices, then INTERRUPT + wait (Linux behaviour), bounded by `daemon_timeout`.
* D3 Waiting for the INIT reply had no timeout (a daemon that never answered hung every process touching the volume); now bounded by `daemon_timeout`, after which the volume is dead.
* D4 FN_GETATTR lost wakeup: the notification getattr thread woke `fvdat->getattr_thread`, which a second INVAL_INODE could have replaced → waiters slept forever. Now wakes its own channel; waiters also time out and re-check.
* D5 AVFI device ioctl did vnode work while holding the device mutex (deadlock with D1 paths); it now drops the mutex first and requires a mounted, initialised session.

Leaks / misc
* L1 `setattr` leaked a ticket on the early exits (no valid attributes, EISDIR, EROFS).
* L2 `allow_other`/`allow_root` checked membership in gid 0; default admin group is now 80 (`admin`), which osxfuse's loader used to set via sysctl.
* L3 Debug hash dump skipped the last bucket.
* L4 `preflight` authorisation passes `NULLVP` as the directory (only used for DELETE; avoids handing an unreferenced parent pointer to kauth listeners).

## 5. Review checklist (what was checked, line by line)

* **Device read/write** (`fuse_device.c`): unit range checks; `data` lifetime (only freed at device close when unmounted, or at unmount after close — never while an fd is in use); ticket ownership (message queue and answer list each hold a reference; the side that removes a ticket from a list owns that reference); reply header audit (`len` = header + body, no body with error); uiomove sizes ≤ INT_MAX; too-small daemon buffers fail only that request; notifications (R3–R5).
* **Ticket life cycle** (`fuse_ipc.c`): retain/release with CAS; interrupt tickets are never reused (`FT_KILL`); answered tickets skipped by the reader; all wait paths end with the callback removed; no path returns with `tk_mtx` held; D1–D3.
* **Locks**: only mutexes and rw-locks are used (no spinlocks are held across calls that can block; `msleep` always with a mutex; the OSMalloc tag spinlock is internal to the kernel). Global order: device mutex → biglock → node locks (parent before child, then address order) → ms_mtx/aw_mtx/ticket_mtx → tk_mtx is never taken under them. The biglock is dropped around every call into VFS/UBC/cluster/vnode KPIs that can re-enter the file system (vnode_put/rele, ubc_*, cluster_*, vnode_create, cache_*).
* **vnops** (`fuse_vnops.c`, `fuse_biglock_vnops.c`): every early return after `fdisp_make*` releases the ticket (L1); `fdisp_wait_answ` releases the ticket on error; NULL checks on optional arguments (R14); node re-locks cannot fail (R9); open/create hand-off (`FN_CREATING`); readdir bounds (`namelen ≤ 255`, record size vs. buffer, `d_reclen` fits 16 bits); readlink ≤ page; setattr size change updates UBC after the reply; reclaim/inactive release all handles (FORGET is never waited for); lookup `.`/`..`/negative/expired entries; rename updates identity with iocounts held by VFS.
* **64-bit sizes**: file sizes/offsets are `off_t`/`uint64_t` end to end; request sizes ≤ 16 MiB fit `uint32_t`; `OSMalloc`'s 32-bit size guarded (R6); `uio_resid` checked before `(int)` casts; `-Wshorten-64-to-32` clean.
* **Unmount / daemon death** (`fuse_vfsops.c`): forced unmount of a dead volume skips DESTROY; non-forced unmount of a busy volume returns EBUSY without freeing anything; session data is freed exactly once (device close if unmounted, otherwise unmount if the device is closed) under the device mutex; `VQ_DEAD` only signalled while mounted; waiting requests are woken with ENOTCONN on device close.
* **Mount path**: string termination (R13), option consistency, daemon credential check, error paths release the biglock and free the session only when the device is already closed.
* **ABI**: `_Static_assert` on `fuse_mount_args` (3128), `fuse_attr` (104), `fuse_entry_out` (144), `fuse_attr_out` (120), `fuse_setattr_in` (128), `fuse_init_out` (24), xattr ins (16), `fuse_rename_in` (8), cross-checked with fuser 0.18 macOS layouts.

## 6. Validation performed (without loading)

`./build.sh && ./validate.sh` (results in `build/validation/`):

* warning-free build (`-Wall -Wextra -Werror -Wshorten-64-to-32`);
* `codesign`: valid, `Signature=adhoc`, identifier `com.kraken.filesystems.krakenfs`, Mach-O `arm64e` `KEXTBUNDLE` (same header as macFUSE 5.4's kext);
* `kmutil libraries -p build/KrakenFS.kext --undef-symbols`: all 232 imported symbols resolve against the running kernel (27.0.0): bsd 190, libkern 34, mach 4, iokit 2, 2 in both unsupported and private (`vfs_context_current`, `vfs_update_vfsstat`; resolved through the declared `com.apple.kpi.unsupported`);
* `kmutil print-diagnostics`: dependencies OK; the only findings are file ownership (user-owned build directory; `install.sh` sets root:wheel) and, without `-z`, "Bad code signature" — reported for any ad-hoc signed kext; loading relies on "Kext Signing: disabled";
* mount helper: error paths and a dry run with the daemon's option set.

## 7. Known risks

* The kext has only been compiled and statically checked; it has never run.
  The first load happens after an AuxKC rebuild — see README "Recovery".
* Notifications take node locks in the daemon's write path (PROTOCOL.md §5).
* The per-mount "biglock" of osxfuse serialises kernel-side processing of
  vnops (not the daemon's work: it is dropped while waiting for replies).
* `nosyncwrites` (write-back) keeps osxfuse's semantics and pageout-under-memory-pressure risks; not recommended.
* Name-cache entries can outlive `entry_valid` via xnu's fast path.

## Independent review

A second review was done before the first load. It covered the port diff against pristine osxfuse 3.8.3, the xnu-12377 KPI semantics for everything the port touches, the page-in path through `cluster_io`, the ticket lifecycle, the mount helper and the install scripts. The build and `./validate.sh` are still clean after the changes below.

Fixed:

* **IR1 (panic)** `fuse_vfsop_root()` set `FN_NO_AUTO_NOTIFY` through `VTOFUD(vp)` before checking the result of `FSNodeGetOrCreateFileVNodeByID()`, so a failed root-vnode creation at mount dereferenced NULL. The flag is now set only on success. This bug is in upstream too.
* **IR2 (panic window at unload)** `fuse_stop()` freed the per-device mutexes (`fuse_devices_stop`) and the lock group (`fini_stuff`) while the sysctls were still registered. `control.kill` is writable by anybody and locks those mutexes, so a write during unload hit freed memory. This also applied forever if `vfs_fsremove()` failed. The sysctls are now unregistered first and re-registered if the devices are still in use. `fuse_sysctl_start/stop` are idempotent: a double `sysctl_unregister_oid()` dereferences NULL in `SLIST_REMOVE`, and a retried unload would otherwise do exactly that.
* **IR3 (helper hardening)** `mount_krakenfs` claimed to drop root for good before `mount(2)`. It called `setuid(ruid)` while its euid was already `ruid`, and xnu then changes only the effective ID, so the saved set-user-ID stayed 0. The helper now regains euid 0, calls `setgid`/`setuid` (which then replace the real, effective and saved IDs), and verifies that `seteuid(0)` fails. `mount(2)` still runs with the caller's credentials, as before.

Verified and left unchanged:

* **F2 (blockmap/strategy offsets).** `cluster_io` calls `VNOP_BLOCKMAP` for every buffer it builds and stores the result only in `b_blkno` (plus the I/O-scheduler hint). The byte-offset scheme is therefore consistent for page-in, page-out, `cluster_read/write`, `ubc_msync` and `cluster_bp`. The run is clipped at EOF, so file tails are zero-filled by `cluster_EOT` and never written past EOF.
* **PAC.** `clang -mkernel -arch arm64e` enables function-pointer type discrimination, and the kernel ABI uses it too. None of the structs the kext hands to the kernel have `__ptrauth` fields in either header (cdevsw, vfsops, vnodeopv, sysctl_oid). Every vnop descriptor in the table is in xnu's `vfs_op_descs`, so `vfs_fsadd` does not panic. `vnode_fsparam` is fully initialised.
* **Lock order** is biglock → device mutex → ms/ticket/aw → tk_mtx on all paths the daemon exercises. `fdata_set_dead()` from a timeout holds the biglock and then takes the device mutex, which matches unmount.
* **Ticket replies from concurrent daemon threads.** They are copied under `tk_mtx` after an "answered" check, so a requester that gives up never has its buffer written after `buf_unmap`/`biodone`.

Known, not changed (upstream behaviour; see the review report):

* A `VNOP_CREATE` that is not followed by `VNOP_OPEN` leaves `FN_CREATING` set, and contenders then sleep without a timeout.
* `uiomove()` into a user buffer with the biglock held (readdir, getxattr, listxattr) panics on the recursive biglock if that buffer is an mmap of a non-resident page of the same volume.
* `inactive`/`reclaim` send `FUSE_RELEASE` and wait for it. The daemon's reader thread must never block on anything that can recycle krakenfs vnodes.

## First real run: SPTM panic on page-out of executable pages (2026-09-26)

Panic on the M4 Max (macOS 27, 26A428) during `bench/kfs_smoke.sh`, in the process that ran a
binary just copied onto the volume (`kraken-copy`):
`[SPTM] VIOLATION_ILLEGAL_PERMS: sptm_map_page - page_fte->type(XNU_USER_EXEC), new_perms(3)`.
Symbolicated kext frames: `fuse_vnop_mnomap` → `fuse_vnop_pageout` → `fuse_biglock_vnop_strategy`
→ `fuse_internal_strategy` (write branch, `buf_map`). The binary's pages were still dirty in the
UBC; the process mapped them executable, which types them XNU_USER_EXEC under the Secure Page
Table Monitor; on unmap the kext flushed them and `buf_map()` asked for a read-write kernel
mapping of those pages — forbidden by SPTM (osxfuse predates SPTM).

Fix (`src/fuse_internal.c`, `fuse_strategy_map`): buffers with a UPL are mapped with
`buf_map_range_with_prot()` — VM_PROT_READ for writes to the daemon (page-out only reads the
pages), VM_PROT_READ|VM_PROT_WRITE for reads (page-in fills fresh, untyped pages) — and unmapped
with `buf_unmap_range()` in the same thread; buffers without a UPL keep `buf_map()`/`buf_unmap()`.
These were the only two places the kext maps pages. Both KPIs resolve in com.apple.kpi.bsd 27.0.

## Second run: smoke test findings (2026-09-26)

With the SPTM fix the full smoke test ran without a panic: cold read 6.8 GB/s (internal SSD
5.0 GB/s), warm 26 GB/s; with the daemon's new `nosyncwrites,nosynconclose` mount options a
1 GiB write reaches the daemon at ~4.2 GB/s end to end (456 MB/s synchronous). Kext fixes:
- `fuse_vnop_ioctl`: unhandled ioctl/fsctl → ENOTTY (as APFS) instead of EINVAL, and instead of
  EIO when there is no open file handle (a path-based fsctl). ditto/BOMCopier probes an fsctl on
  files with Finder info (every UF_HIDDEN file has some) and aborted the copy on EIO.
- `fuse_vnop_setattr`: before setting access/modify times of a regular file, dirty pages are
  pushed synchronously (`ubc_msync(UBC_PUSHDIRTY | UBC_SYNC)`, biglock released around it as in
  `fuse_internal_fsync_vp`): with write-back, page-out after `cp -p`/ditto's utimes made the
  daemon stamp the arrival time as mtime (324 of 2 722 files in the tree copy).
- `fuse_internal_fsync_vp`: `cluster_push(vp, IO_SYNC)` — fsync must not return before the dirty
  pages reached the daemon.
Not changed: `renamex` (RENAME_EXCL to a new name, RENAME_SWAP) stays ENOTSUP — XNU already
answers EXCL onto an existing name with EEXIST; callers fall back to rename.
- `fuse_vfsop_getattr`: the XTIMES bits (creation/backup/change time) are added to
  `validattr.commonattr` after its assignment instead of before (osxfuse overwrote them), so copy
  tools see that the volume keeps creation dates (ditto did not even try to set them).
Third run (after the fixes above): 27/32; the remaining "failures" were the test's own: ditto
keeps no symlink times on any file system, and macOS re-stamps a copied quarantine's time and
agent on this volume (flags and event UUID kept — Gatekeeper unaffected); both rows now compare
what must survive.

## Build 5: write-back errors reach the writer (2026-09-26)

With `nosyncwrites` a `write()` only fills the page cache; the data reaches the daemon later
(page-out, fsync, a writer's close). osxfuse dropped an error on that path (the buffer was
marked failed and the pages stayed dirty), so `cp` could exit 0 although the daemon had refused
the data (disk full, store error). Now:
- `fuse_vnode_data.werror`: the first error of a failed or short write-back (strategy; a write
  buffer or page-out on a dead daemon), recorded by `fuse_record_werror` — EINTR/EFAULT/none
  become EIO. It also sets `wretry`: pages a failed write-back left dirty are no longer tracked by
  the cluster layer.
- `fsync` pushes synchronously (`cluster_push(IO_SYNC)`); if `wretry` is set it pushes every page
  still dirty once more (`ubc_msync(UBC_PUSHDIRTY | UBC_SYNC)`, the retry — only then, since it
  scans every resident page of the file); then it reports and clears `werror`
  (`fuse_take_werror`).
- `close` of a descriptor opened for writing does the same push unconditionally (it waits behind
  a write-back the syncer has in flight) and reports the error; a reader's close (Spotlight,
  QuickLook) neither pushes nor clears it.
- Dead file system (the daemon exited): `close` of a writer and `fsync` push the pages still
  dirty into the dead page-out path (which records the loss) and return the recorded error, or
  EIO while the file still has dirty buffers, instead of 0.
Known limit: the error is per file (vnode), not per descriptor — an fsync through a read-only
descriptor also reports and clears it (Linux' errseq_t would need per-handle bookkeeping).

## Build 6: fewer round trips, volume rename, F_FULLFSYNC (2026-09-27)

Measured before (a 3 026-item ditto copy, 2.3 s against 0.45 s on APFS): ~74 000 requests to the
daemon, ~24 per item, ~20 µs each — the round trips, not the store, dominate. Changes:
- `com.apple.provenance` is cached per vnode (`fuse_vnode_data.prov_*`): the kernel reads it ~4.6
  times per new file (13 953 GETXATTR in that copy). Every change goes through this kext
  (set/removexattr update the cache; `prov_gen` keeps a GETXATTR answer that raced with a change
  out of it), so the cache stays exact.
- The STATFS answer is reused for up to 1 s (`fuse_data.sfc_*`): ditto asked once per copied file
  (2 404 times).
- `VOL_CAP_INT_VOL_RENAME` is advertised when the daemon implements SETVOLNAME: Finder offers
  Rename for the volume; the daemon keeps the name (the mountpoint path does not change).
- fcntl(F_FULLFSYNC) sends FSYNC with `KFS_FSYNC_FULL` (0x80000000) in fsync_flags; the daemon
  then F_FULLFSYNCs the hot file and fully syncs its log (before, F_FULLFSYNC had plain fsync
  durability: the drive's cache was not flushed).
Daemon side (no kext change needed): FLUSH answers ENOSYS once, so the kext stops sending it on
every close (RELEASE already hands a written file to the ingest).

## Build 7: asynchronous write-behind (2026-09-27, not loaded yet)

Before: with `nosyncwrites`, a full write-behind cluster reached `VNOP_STRATEGY`, which sent the
FUSE_WRITE and waited for the answer in the writer's own write(2): one WRITE in flight per writer,
the daemon's latency paid 1:1. Now a write-behind buffer is queued and completed from the answer,
so several WRITEs of one file (and of several files) are in flight at once.

**Which buffers.** Only write-behind buffers of the cluster layer: `B_ASYNC|B_CLUSTER` with a UPL,
not `B_READ`, `B_PAGEIO` (page-out), `B_PHYS` (direct I/O) or `B_RAW`, a regular file, and the
whole buffer fits in one WRITE (≤ the daemon's `max_write`; Kraken: iosize 8 MiB ≤ 16 MiB). Such a
buffer becomes ONE WRITE of the buffer's size (the synchronous path splits at the file's
`va_iosize`, 1 MiB for Kraken's st_blksize — the async WRITE is larger; the protocol limit is
`max_write`). Everything else — reads, page-in, page-out (also the SPTM mnomap path), direct I/O,
IO_SYNC pushes of fsync/close, dead-file-system paths — takes the build 6 code unchanged.
`sysctl vfs.generic.krakenfs.tunables.async_writes` (default 8, cap 64) is the per-mount limit of
WRITEs in flight; **0 turns the feature off at run time** (build 6 behaviour). Statistics:
`resourceusage.async_writes` (in flight), `counters.async_writes` (issued),
`counters.async_write_waits` (writers that waited for a slot). The cluster layer itself also
throttles: a writer waits in `cluster_io` when a file has more than 5 buffers outstanding.

**Design** (comment block "asynchronous write-behind" in `src/fuse_internal.c`):
- *Issue* (`fuse_internal_strategy_async`, writer's thread, biglock held as before): reserve a
  per-vnode count (`fuse_vnode_data.async_writes`) and a per-mount slot (`fuse_data.async_inflight`;
  if full, wait with the biglock released), build the WRITE as a new message type `FT_M_UPL`
  (payload = the buffer's UPL range, **not mapped here**), put it on the answer list with the
  completion handler, then on the message queue, return 0.
- *Copy* (`fuse_device_read`, daemon thread): map the UPL range read-only
  (`buf_map_range_with_prot(VM_PROT_READ)`), copy header + data, `buf_unmap_range` — both in that
  thread, under the ticket mutex.
- *Complete* (`fuse_internal_strategy_async_handler`, exactly once, guarded by `FT_ANSWERED` under
  `tk_mtx`): in the thread that took the ticket off the answer list — the daemon's write(2) of the
  answer, `fdata_set_dead` → `fuse_reject_async_answers`, device close → `fuse_reject_answers`, the
  device read's error path, or the issuer when the session died while queueing. Same buffer
  semantics as the synchronous path (error → resid = count + `buf_seterror`; short write → resid;
  both recorded with `fuse_record_werror`), then `buf_biodone`, then — last access to the node —
  `async_writes--`/`async_inflight--` under `async_mtx` with wakeups.
- *Drain* (`fuse_async_write_drain(vp)`: wait for `async_writes == 0`, biglock released while
  sleeping): in fsync (after `cluster_push(IO_SYNC)`), a writer's close (also with
  `nosynconclose`: close still reports the errors of every write-back issued before it), the dead
  fsync/close paths, before every FUSE_RELEASE of a writable handle (`fuse_filehandle_put`, which
  now captures fh/flags before waiting), reclaim (before the node is freed), setattr of times/size
  (after the existing pre-flush), open with atomic O_TRUNC and the open-time purges, exchangedata,
  and the syncer's `fuse_sync_callback` between `cluster_push(vp, 0)` and FSYNC.

**Invariants** (I1–I6 in the source): a buffer is completed exactly once and never touched after
`buf_biodone`; the device read maps it only while `FT_ANSWERED` is clear; the UPL mapping never
outlives `fuse_device_read`; buffers sharing a UPL are either all asynchronous or the synchronous
one first drains the asynchronous ones (`B_ASYNC` buffers only — never page-outs or direct I/O);
the completion never takes the biglock or a node lock (only its `tk_mtx` and the leaf lock
`async_mtx`); nobody frees a node, releases a handle, fsyncs, closes, truncates or sets times while
a WRITE issued before is in flight; a dead session fails every outstanding asynchronous WRITE with
EIO; a live daemon that completes no WRITE for 2 × daemon_timeout is declared dead by the per-mount
watchdog, whatever is waiting (see below).

**Review fixes (F1, F2).**
- *F1 — unbounded waits.* A file's pending-write count now drops only when the daemon answers, and
  xnu waits on it without a timeout (`vnode_waitforwrites(…, 0)` in `cluster_io`'s write throttle —
  a writer sleeps once a file has more than 5 buffers outstanding — and in `cluster_push(IO_SYNC)`
  of fsync, close and vclean). The stall check of the first version lived only in the kext's own
  drain and slot waits, which those threads never reach; with a live but stuck daemon (deadlocked
  worker, SIGSTOP, a request read but never answered) the writer (holding its node lock and the
  cluster lock), the syncer, fsync/close and unmount could sleep unkillably forever. Build 6 was
  bounded (a synchronous request declared the volume dead after its timeout + interrupt timeout).
  Now a **per-mount watchdog** (`fuse_async_watchdog`, `src/fuse_ipc.c`) restores that bound: a
  `THREAD_CALL_OPTIONS_ONCE` thread call (allocated in `fdata_alloc`, freed in `fdata_destroy`),
  armed when a WRITE takes a slot, re-armed by itself every daemon_timeout/2 while WRITEs are in
  flight; if the completion counter did not move for 2 × daemon_timeout it calls
  `fdata_set_dead(data, false)` holding no kext lock, which fails every outstanding asynchronous
  WRITE and so wakes every wait on them, xnu's included. No daemon timeout → no watchdog (as for a
  synchronous request). *Lifetime:* `async_wd_armed` is true from scheduling until the invocation
  has finished its last access to the session data, and is set/cleared only under the global
  `fuse_async_wd_mutex` (lives as long as the kext), so the callout's final unlock touches no session
  memory. `fuse_async_watchdog_stop` (unmount, after its final vflush — no vnode, hence no WRITE, is
  left — without the device mutex or biglock, before FUSE_DESTROY and before the data can be freed)
  sets `async_wd_stop` (never re-armed afterwards), cancels a pending invocation with
  `thread_call_cancel` and otherwise sleeps until the running one disarms. `thread_call_cancel_wait`
  was not usable: it resolves only from `com.apple.kpi.private` (validate.sh rejects it). Verified
  in the kernel: `thread_call_allocate_with_options` sets flag 0x20 for ONCE; `thread_call_cancel` on
  a ONCE call that re-armed itself while running clears its reschedule flag (0x40) and returns TRUE —
  the running instance is then past its last data access; a callout that has begun makes cancel
  return FALSE and the stop waits for it; `thread_call_free` of a call still returning is deferred by
  its reference count. `fdata_destroy` stops/frees it again (idle there; in both destroy paths the
  session is dead, so even a running callout would only disarm).
  *Defence in depth:* fsync and a writer's close drain the file's asynchronous WRITEs *before*
  `cluster_push(IO_SYNC)` (and after), setattr before its synchronous msync — lock-safe there (node
  lock held, biglock released, completions need neither) — so they wait in the kext's bounded drain
  rather than first in xnu's untimed one.
- *F2 — fairness, signals.* A writer takes a free slot directly only when nobody is queued
  (`async_waiters`); otherwise it queues, hands a free slot to the longest waiter (`wakeup_one`;
  msleep queues are FIFO) and sleeps; each completion wakes one waiter. The slot wait honours a fatal
  signal: a dying writer takes a slot anyway (the limit is exceeded by that one WRITE, which is
  written normally) instead of sleeping on. The drain stays uninterruptible on purpose (node lifetime,
  FUSE_RELEASE ordering) and is bounded by the watchdog.

**XNU facts relied on — verified by disassembling `/System/Library/Kernels/kernel.release.t6041`
(the M4 Max kernel of this macOS 27 install):**
- `cluster_push_now` passes `CL_THROTTLE|CL_COMMIT|CL_AGE`, plus `CL_ASYNC` unless the push flags
  contain IO_SYNC (`eor w5, flags&IO_SYNC, #0x42c` before the `cluster_io` call).
- `cluster_io` with `CL_ASYNC` sets `B_CALL|B_ASYNC` (0x800002) and `b_iodone = cluster_iodone`
  on each buffer (inlined `buf_setcallback`); for every write buffer it increments `v_numoutput`
  (inlined `vnode_startwrite`, `ldadd +1` at vnode+0xac) before the inlined `VNOP_STRATEGY`; with
  `CL_THROTTLE` it calls `vnode_waitforwrites(vp, async_throttle, …, "cluster_io")`, where
  async_throttle = min(15·ioscale, scale·max_cluster/cluster − 1), scale 6 (2 if MNTK_SSD).
- `buf_biodone` calls `vnode_writedone(bp->b_vp)` for non-`B_READ`, non-`B_RAW` buffers *before*
  the `B_CALL` callout; the callout (cluster_iodone) owns and frees the buffer.
- `cluster_push_err` with IO_SYNC ends with `vnode_waitforwrites(vp, 0, 0, 0, "cluster_push")`.
- `vnode_reclaim_internal` panics with "clean vnode has pending I/O's" (string present).
- `buf_map_range_with_prot` takes a per-UPL lock whose owner is the calling thread (other mappers
  of that UPL sleep with it as turnstile inheritor) and `buf_unmap_range` releases it — hence the
  header's "must be called from the same thread", hence mapping in the daemon's read, never across
  threads. A UPL mapped by the issuer during an asynchronous WRITE would make the next buffer of
  the same UPL sleep on itself.

**Verified here:** `./build.sh && ./validate.sh` clean (warning-free, arm64e; 242 imports, all
resolved from declared KPIs — new: `thread_call_allocate_with_options`, `thread_call_enter_delayed`,
`thread_call_cancel`, `thread_call_free`, `clock_interval_to_deadline`, all `com.apple.kpi.mach`).
Not loaded: needs install + reboot. Test plan in the build-7 report (smoke; kill -9 during a 4 GiB
write; ENOSPC; unmount during write-behind; exec of a freshly copied binary; memory pressure;
`async_writes=0` fallback) plus, for the watchdog, `kill -STOP` of the daemon during a write with a
short `daemon_timeout` (e.g. 10 s: volume declared dead after ~20–25 s, writer gets EIO, then
unmount works).

**Daemon side:** with build 7 the daemon routinely receives several 8 MiB WRITEs of the same file
concurrently, on different session threads and in any order (disjoint ranges), and a WRITE may still
be in flight when a later WRITE of the file is answered. The daemon must be tested for that
(`KfsCore::write` serialises per inode; stream/staging code must not assume sequential arrival).

**Known risks:** the async path has never run; recycling a Kraken vnode inside a daemon thread
would now also wait for that vnode's asynchronous WRITEs (same class as the FUSE_RELEASE wait noted
in "Independent review"); a close/fsync/utimes/truncate waits for up to `async_writes` WRITEs in
flight (bounded, milliseconds with a healthy daemon); a hung-but-alive daemon (stuck worker,
SIGSTOP, a request read but never answered) blocks writers, fsync, close, the syncer and unmount —
in the kext's waits and in xnu's untimed `vnode_waitforwrites` alike — until the watchdog declares
the volume dead, 2 × daemon_timeout plus up to one watchdog period (20–25 min for Kraken's 600 s);
build 6 had the same bound. Without a daemon timeout they wait for good (as build 6 did). `osxfuse-port.diff` is not regenerated (it was not for builds 5–6 either).

Rollout: `tunables.async_writes` defaults to **0** (synchronous write-back, build-6 behaviour) —
the kext is loaded at every boot, so the asynchronous path runs only after it was enabled on
purpose on a running system (`sudo sysctl -w vfs.generic.krakenfs.tunables.async_writes=8`); a
reboot switches it off again. The default becomes 8 once the test plan passed on this machine.
*Build 8:* per mount instead — asynchronous only on mounts with the `kfs_async_writes` option,
`tunables.async_writes` default 8 (0 = off on every mount). Testing needs no root (scratch mounts
with `KRAKENFS_EXTRA_OPTS=kfs_async_writes`), and a daemon release — not a reboot — turns it on
for the user's disk.

## Build 8: kernel cache upkeep (2026-09-28, not loaded yet)

Goal: fewer kernel→daemon round trips for small-file work. Measured on the loaded build-7 kext with
the daemon's trace (`KRAKEN_TRACE_OPS=1`), ditto of /Applications/Utilities (3 026 items) into a
fresh scratch volume, current daemon options: **70 881 requests** — LOOKUP 36 792, GETATTR 11 257,
SETATTR 5 728, SETXATTR 3 178, GETXATTR 3 029, WRITE 2 735, RENAME 2 723, RELEASE 2 403, CREATE
2 401, SYMLINK 324, MKDIR 303. (The earlier 56 776 were taken with `noappledouble`, since dropped.)
Per copied file ditto does: lstat name (ENOENT), lstat temp (ENOENT), open(temp, O_CREAT|O_EXCL),
[kernel: GETXATTR + SETXATTR provenance], write, close, setxattr(provenance), chmod, utimes, rename
temp→name; other processes then look the temp and final names up again (3–6 times).

**Opt-in per mount.** The caches of 2 and 4 are used only on mounts with the mount options
`kfs_neg_cache` / `kfs_attr_identity` (FUSE_MOPT_KFS_*, FSESS_KFS_*): after this kext is loaded
nothing changes for a volume until its daemon passes them, so they are first run on scratch
volumes (`KRAKENFS_EXTRA_OPTS=kfs_neg_cache,kfs_attr_identity`) and turned on for the user's disk by
a daemon release, without another kext build or reboot. `tunables.neg_cache=0` still switches the
negative cache off on every mount at once. Items 1, 3 and 5 and the rename invalidation fix are
always on.

Every namespace change of a mounted volume goes through this kext (the daemon changes the
namespace only before it mounts; it sends no notifications) — the rules below rely on that, and
each one says why it is exact.

**1. `native_xattr` (daemon mount option, nfs/src/kfs/mod.rs).** With `VOL_CAP_INT_EXTENDED_ATTR`
advertised, xnu marks the mount `MNTK_EXTENDED_ATTRS` (mount_common, verified in the kernel: `vfc
flags & 0x10` or the capability → `mnt_kern_flag |= 0x80000`; `vfs_nativexattrs()` reads that bit)
and its VNOP_CREATE/REMOVE/RENAME/SETATTR wrappers skip the AppleDouble bookkeeping (verified:
`ldrb [mp,#0x76]; tbnz #3` before the `._%s` helpers) — no more LOOKUP of `._name` after every
create, rename, unlink, chmod. Exact: extended attributes are stored natively (the kext never
returns ENOTSUP for them with this daemon), so no `._` companion ever holds one; APFS behaves the
same; a `._x` a program writes stays a plain file (it is no longer renamed/removed with `x`).
**Measured** with the build-7 kext (`KRAKENFS_EXTRA_OPTS=native_xattr`): LOOKUP 36 792 → 26 381
(−10 411).

**2. The kext's own negative name cache** (`fuse_node.c`, `fuse_negcache_*`; sysctl
`tunables.neg_cache`, default 1; `counters.neg_cache_hits`). An ENOENT answer to FUSE_LOOKUP is
remembered as (directory node id, exact name) — pure-ASCII names of ≤ 54 bytes, 1 024
direct-mapped slots per mount (~68 KiB). A later VNOP_LOOKUP of exactly that name is answered
without the daemon: ENOENT, or EJUSTRETURN for the last component of a create or rename (the
lookups before open(O_CREAT) and before rename onto a new name). *Exact:* the store resolves a
name as its exact stored spelling, else the spelling folding to the same key (`meta.rs
fold_name`: ASCII → ASCII lower case; UTF-8 → NFD + lower case + NFD), so ENOENT for N means no
spelling folding like N exists; that can only change when a name folding like N is created in the
directory, i.e. by CREATE/MKNOD/MKDIR/SYMLINK/LINK/RENAME-onto through this kext. After each such
request — whatever its answer, a lost answer may hide a completed operation —
`fuse_negcache_created()` removes: for an ASCII name the one slot all its case variants share
(slots are indexed by the lower-cased name; two ASCII names fold alike iff equal ignoring ASCII
case); for any name with a byte ≥ 0x80 every entry of the directory (KELVIN SIGN + "ey" folds to
"key"). Hits compare bytes exactly. Races: a lookup reads the generation of its slot (all names
folding like it share the slot) before sending and enters the name only if no creation of such a
name finished since; an entry that raced in before is removed by the creation's invalidation,
which follows its answer (lookup and create/mkdir/mknod/symlink/rename
hold the directory's node lock anyway; LINK does not). Not entered after unlink/rename-away: in a
directory holding case variants of one key (FOLD_VARIANTS) another spelling inherits the key.
rmdir and FUSE_NOTIFY_INVAL_ENTRY/DELETE drop the directory's entries; `neg_cache=0` stops lookups
and inserts (invalidation keeps running, so re-enabling is safe); novncache mounts never use it.
XNU negative entries (`negative_vncache`) stay off: XNU compares names byte-wise, so every creation
would have to purge all negatives of the directory (O(cached names) per create), and
`cache_lookup()` throws them away for CREATE/RENAME lookups. The option is now nevertheless
correct: every creation path purges the directory's XNU negatives when it is set
(`fuse_vncache_purge_negatives`; build 7 did so only in CREATE, not MKDIR/SYMLINK/MKNOD/LINK/RENAME).
**Simulated** on the native_xattr trace (replaying names, creations, renames): LOOKUP −13 912.

**3. Positive name after RENAME** (`fuse_vnop_rename`). After the purges, the new name is entered
for the moved vnode (`cache_enter(tdvp, fvp, tcnp)`), unless name caching is off or the entry
timeout of fvp's last LOOKUP/CREATE reply has passed. *Exact:* the store's rename stores exactly
tcnp's spelling pointing to fvp's inode, and a lookup resolves the exact spelling first; xnu's
rename then calls `vnode_update_identity` with PARENT|NAME only (verified: never CACHE/PURGE), which
keeps the entry. **Simulated:** LOOKUP −2 723. After CREATE/MKDIR/SYMLINK/MKNOD the name was
already entered (fuse_vget_i, with the reply's attributes); unlink/rmdir keep purging the vnode's
names (`cache_purge`).

**4. Identity attribute cache** (`fuse_node.h attr_valid_id`, `fuse_invalidate_attr_times`,
`fuse_vnop_getattr`; `counters.attr_identity_hits`). Every attribute reply sets both deadlines;
`fuse_invalidate_attr()` clears both; the new `fuse_invalidate_attr_times()` clears only the full
one. It replaces full invalidation where the daemon changes only times, size, blocks or nlink: the
parent after CREATE/MKDIR/MKNOD/SYMLINK/LINK/UNLINK/RMDIR/RENAME, the node after LINK/UNLINK, both
directories, the moved node and a replaced target after RENAME (build 7 did not invalidate the
moved node and the replaced target at all, although the store sets their ctime/nlink — fixed), the
node after SETXATTR/REMOVEXATTR (the store sets ctime only), after a write, a FUSE_RELEASE and a
READDIR/READLINK. VNOP_GETATTR then answers a request whose attributes are all in the identity set
— type, mode, uid, gid, flags, rdev, iosize, fileid/linkid/fsid, the kext-kept gen/parentid, and
attributes it never returns (ACL/UUIDs, document_id) — from the cache; anything else (sizes, link
count, any time) goes to the daemon as before, so stat() is never stale. *Exact:* the store changes
mode/uid/gid/flags only in SETATTR (verified: no suid/sgid clearing on write, flags only in
setattr), whose reply the kext caches; type/fileid/rdev/iosize never change. Typical identity-only
requesters after a mutation: `vnode_authorize()` (mode, flags, uid, gid, acl) and the fsevents
producer `get_fse_info()` (fsid, fileid, mode, uid, document_id). Side effects of the full path that
detect changes made elsewhere (size check on synchronous mounts, `auto_cache`) wait for the next
full getattr — there are no changes made elsewhere. **Estimate:** most of the ~5 GETATTRs per copied
file follow such a mutation (after the kernel's provenance SETXATTR, after close, after ditto's
setxattr before chmod, the parent before and after RENAME); how many are identity-only can only be
counted on the loaded kext (`attr_identity_hits`): expected several thousand of 11 257. The fresh
ctime after RENAME can add a GETATTR where something stats the moved file.

**5. Provenance of new nodes** (`fuse_prov_new_node`). A node made by CREATE with O_EXCL, MKNOD,
MKDIR or SYMLINK (each fails with EEXIST instead of returning an existing node) starts with
com.apple.provenance "absent" in the build-6 provenance cache instead of "unknown". *Exact:* the
store creates a fresh inode (numbers never reused) without extended attributes. **Counted:** all
3 027 provenance GETXATTRs of the trace are the kernel's first read on a just-created node.

**Expected for the trace** (ditto of /Applications/Utilities): LOOKUP 36 792 → ~8 500, GETXATTR
3 029 → ~2, total 70 881 → ~40 800 before the identity cache, ~33 000 if it takes ~8 000 GETATTRs.

**Verified here:** `./build.sh && ./validate.sh` clean (warning-free; one new import, `memcmp`,
libkern); validate.sh now dry-runs the daemon's current option set incl. `native_xattr`; nfs
`cargo check --tests` and `kfs::tests::options_and_mount_options` pass. Not loaded.

**Risks:** the negative cache rests on "every namespace change goes through this kext"; a daemon
that changed names on its own while mounted would have to send FUSE_NOTIFY_INVAL_ENTRY (which drops
the directory's entries) — `tunables.neg_cache=0` switches it off at run time. An error in the
fold reasoning would surface as a false ENOENT or an EEXIST on create after a case-variant
creation (the case-variant test below targets exactly that). The identity cache relies on the list
of daemon-side attribute changes above; a future daemon that changes mode/flags outside SETATTR
must call `fuse_invalidate_attr` (e.g. via FUSE_NOTIFY_INVAL_INODE). Async write-behind (build 7)
is untouched.

## Build 9: F_NOCACHE writes through write-behind (2026-09-28, not loaded yet)

Measured on build 8 (1C63A17F) with asynchronous write-behind on a scratch mount, 1 GiB, profile
max: `ditto` 6.05 GB/s and a plain write loop 6.40 GB/s with 120 asynchronous WRITEs each, but `cp`
3.04 GB/s with **0**: copyfile(3) — cp, Finder, FileManager — marks the file F_NOCACHE and writes
page-aligned 1 MiB buffers, so cluster_write took `cluster_write_direct`, one synchronous 1 MiB
WRITE per write(2) (daemon trace: WRITE size 1048576, one at a time). `fuse_vnop_write` now drops
IO_NOCACHE (not IO_SYNC) when the mount has asynchronous write-behind (`fuse_async_writes_on`:
kfs_async_writes, tunables.async_writes > 0, not dead): the data goes through the cache and leaves
in max_write-sized asynchronous WRITEs like any other. F_NOCACHE is a caching hint; what reaches
the daemon and what fsync/close/write-back error reporting guarantee are unchanged; the written
pages are clean after write-back and reclaimed normally. O_SYNC writers keep the direct path.

## Build 10: renamex_np and clonefile (2026-09-28, not loaded yet)

Until build 9 renamex_np(2) with `RENAME_SWAP` / `RENAME_EXCL` and clonefile(2) returned ENOTSUP
(no `vnop_renamex` / `vnop_clonefile`); programs fell back (a non-atomic check-then-rename, a
full copy). Both are public KPI (`vnop_renamex_desc`, `vnop_clonefile_desc` in
com.apple.kpi.bsd), now implemented; each is used only on mounts whose daemon asks for it
(`kfs_renamex`, `kfs_clone`), which also gates the volume capabilities `VOL_CAP_INT_RENAME_SWAP`,
`_RENAME_EXCL` and `VOL_CAP_INT_CLONE`. The daemon asks only when the loaded kext has
`counters.clones` (build 10), so a new daemon on an older kext mounts as before.

* **renamex** (`fuse_vnop_renamex` → `fuse_rename_common`, shared with `fuse_vnop_rename`): flags
  0 = rename; `VFS_RENAME_EXCL` or `VFS_RENAME_SWAP` travel in `FUSE_RENAME2` (opcode 45,
  `fuse_rename2_in`, macOS flag values); SECLUDE, both flags together or unknown flags: ENOTSUP /
  EINVAL. EXCL: the daemon refuses an existing target inside its store transaction (no race
  between the check and the rename); the rest is a rename (negative cache: the target name now
  exists). SWAP: both nodes keep existing under each other's name — `fuse_internal_rename`
  updates the identity (parent + name) of both vnodes, both name-cache entries are purged (and
  both directories' when a directory moves), attributes of all four invalidated, no NOTE_DELETE,
  no positive entry.
* **clonefile** (`fuse_vnop_clonefile`): files, symlinks and directories of the same mount.
  The source's data still in the kernel is pushed to the daemon first (`ubc_msync` PUSHDIRTY|SYNC
  + drain of write-behind WRITEs; a directory: every dirty file of the mount via `vnode_iterate`),
  then `FUSE_KFS_CLONEFILE` (3900) goes out like `FUSE_LINK` through `fuse_internal_newentry`
  with the attributes XNU prepared (`va_mode, va_uid, va_gid, va_flags` → `valid` bits) and the
  new vnode comes back from the entry reply (marked supported for XNU's fallback). The daemon
  (nfs/src/kfs/core.rs `clonefile`, store `clone_file`): a sealed file or symlink in one logged
  transaction sharing the source's chunks (refcounts + 1; INLINE, xattrs, MEDIA row copied; mtime
  / btime / atime from the source, ctime now — as APFS), a just-written source copied, a
  directory entry by entry after checking that the caller (`fuse_in_header` uid/gid) may read
  every entry below (EACCES, nothing made), never into itself (EINVAL); a failure removes what
  was made. Counter `vfs.generic.krakenfs.counters.clones`.

**Build 10, also: long names.** A name component may take up to 1 023 bytes
(`FUSE_KFS_MAXNAMEBYTES`; the daemon allows 255 characters, as APFS does): a 228-letter Cyrillic
file name is 398 bytes of UTF-8 and was refused with ENAMETOOLONG at lookup (the old 255-byte
limit), which stopped a Free Up Space move. Extended readdir entries (`struct direntry`, 1 024-byte
names) carry such names; a legacy `struct dirent` cannot, so getdirentries(2) leaves them out.
`_PC_NAME_MAX` stays 255 (characters, like APFS).

**Build 10, fix (after the first install):** renamex_np and clonefile still answered ENOTSUP and
never reached the daemon. With `M_OSXFUSE_ENABLE_INTERIM_FSNODE_LOCK` the kernel is given
`fuse_biglock_vnode_operation_entries` (fuse_biglock_vnops.c: every vnop wrapped in node locks +
the big lock), not `fuse_vnode_operation_entries` — the new entries were only in the latter, so
XNU's vector held `vn_default_error`. Found by disassembling the running kernel
(/System/Library/Kernels/kernel.release.t6041: VNOP_CLONEFILE calls the vector entry directly;
clonefile_internal returns ENOTSUP only for named streams) and the kext's relocations. Now
`fuse_biglock_vnop_renamex` (the four nodes, as rename) and `fuse_biglock_vnop_clonefile` (source
+ target directory, as exchange; pageout takes only the big lock, so pushing the source's pages
with the big lock released cannot deadlock) are in the registered table.

## Build 11: attributes in answers, complete directories (2026-09-29; live in builds 11–12 on macOS 27)

**Measured first** (loaded build 10 with every build-8/10 feature, a trace of every request and
its answer — temporary daemon logging, pid of the caller — for a ditto of /Applications/Utilities
into a fresh scratch volume; counts do not depend on load): **44 624 requests** — GETATTR 13 725,
LOOKUP 11 109, SETATTR 5 728, SETXATTR 3 178, RENAME 2 723, WRITE 2 716, RELEASE 2 405, CREATE
2 402, SYMLINK 324, MKDIR 303. Per copied regular file (the third and later file of a directory):

| # | request | cause | build 11 |
|---|---|---|---|
| 1 | LOOKUP name → ENOENT | ditto lstat of the target (first time) | complete directory |
| 2 | LOOKUP temp → ENOENT | open(temp, O_CREAT\|O_EXCL) (first time) | complete directory |
| 3 | GETATTR directory | after the previous CREATE/RENAME in it | CREATE/RENAME answer |
| 4 | CREATE temp | | — |
| 5 | SETXATTR provenance | the kernel, during the create | — |
| 6 | GETATTR file | after 5 | SETXATTR answer |
| 7 | WRITE, RELEASE | close | — |
| 8 | GETATTR file | after RELEASE | RELEASE answer |
| 9 | SETXATTR (when the source has attributes) + GETATTR | | SETXATTR answer |
| 10 | SETATTR mode, SETATTR times | answers already carry attributes | — |
| 11 | GETATTR directory | after CREATE of 4 | CREATE answer |
| 12 | RENAME temp → name | | — |
| 13 | GETATTR file | after RENAME (ctime) | RENAME answer |
| 14 | LOOKUP temp → ENOENT ×2 | fseventsd and mds, later, off ditto's path | complete directory (name removed) |

All 13 725 GETATTRs followed a mutation of the node or in the directory: file after SETXATTR
2 442 / RELEASE 2 405 / RENAME 2 399 (+ symlinks 648); directory after RENAME 2 503 / CREATE 2 401 /
SETXATTR 334 / SYMLINK 324 / MKDIR 266 (13 078 by ditto, 647 by fseventsd/mds). Of the LOOKUPs,
11 052 were negative: 5 748 first-time lookups by ditto in directories ditto had just made
(3 025 target names, 2 723 temp names — the build-8 cache only remembers names the daemon
denied), 5 304 repeats by fseventsd/mds of temp names that had been renamed away (the build-8
cache does not enter removed names, and its 1 024 slots are long overwritten when they come).
cp -R (copyfile) and tar -x of the same tree show the same GETATTR causes (plus GETATTR after a
size-changing SETATTR, 2 389, which build 10 always invalidated) and 3 025 / 3 101 first-time
negative LOOKUPs. Replaying the three traces against the rules below (kx/simulate.py): Utilities
ditto **44 624 → ~19 800** (GETATTR → ~0, LOOKUP → ~40), cp -R 63 869 → ~46 100, tar -x 47 172 →
~31 200; what remains are the mutations themselves (SETATTR, SETXATTR, RENAME, WRITE, RELEASE,
CREATE) and, for cp -R, its LISTXATTR/GETXATTR(com.apple.macl) — not addressed here.

Both features are opt-in per mount (`kfs_attr_reply`, `kfs_complete_dirs`; mount helper and
`FUSE_MOPT_KFS_*`, read from `data->mountaltflags`) and have run-time kill switches for all mounts
(`tunables.attr_reply`, `tunables.complete_dirs`, default 1). The daemon passes the options only
when the loaded kext has `counters.attr_replies` (the build-11 marker), so a new daemon on an
older kext mounts as before. New statistics: `counters.attr_replies` (attributes cached from an
answer), `counters.dir_absent_hits` (lookups answered absent), `resourceusage.dirset_bytes`.

### 1. The change counter (all mounts)

Every node has `attr_gen` (64 bit, atomic), incremented whenever a request that may have changed
the node in the daemon has **completed**: every `fuse_invalidate_attr()` /
`fuse_invalidate_attr_times()` (the existing post-mutation invalidations — those already run after
the answer of every request that changes a node), every answered WRITE of the page-out /
write-behind path (synchronous: `fuse_internal_strategy`; asynchronous: the completion, before
`buf_biodone`, lock-free, before the node can be freed), and a request that caches its own
answer's attributes. `attr_fill_gen` records the value the cached attributes belong to, and the
full attribute cache is used only while `attr_gen` still has it (`fuse_attr_cache_current`).
A request whose answer carries a node's attributes reads `attr_gen` just before it is sent (`g`):

* it **changed** the node (SETATTR, SETXATTR, REMOVEXATTR, a namespace change of a directory,
  RENAME of the moved node): `fuse_attr_gen_claim` compare-and-swaps `g → g+1`; only if that
  succeeds — no other change of the node completed since the request was sent — are the
  attributes cached, with `attr_fill_gen = g+1`; otherwise the counter is incremented anyway and
  the caller invalidates as build 10 did;
* it did **not** change the node (GETATTR, RELEASE): the attributes are cached with
  `attr_fill_gen = g`, i.e. they are current only if `attr_gen` is still `g`.

*Exactness.* Let R be sent at time s and its answer processed at time k; the daemon applied R at
d (s < d < k) and built the attributes after d. A change Q of the node that the daemon applied
after R's snapshot and whose answer was processed before k has its completion (and increment) in
(d, k) ⊂ (s, k): the claim fails / the counts differ, nothing is cached. A Q completing after k
increments the counter after the fill, which makes the fill stale at that moment. A Q still in
flight at k is concurrent with every stat that sees R's attributes (its system call has not
returned). So a cached attribute is always what a GETATTR sent at k would have returned, until the
next completed change — the invariant build 10's invalidations maintained, now also against
changes that complete while an answer is on its way (build 10 cached a GETATTR/SETATTR answer that
raced with a page-out WRITE or a LINK/RMDIR in the directory — those take no lock of the node —
for up to an hour; now it is not reused). The attributes are written into the vnode only with the
biglock held, in code that does not drop it, so fills never interleave; the lock-free write-behind
increment can only make a fill stale, never torn. Requests that are abandoned are either never
read by the daemon (a fatal signal before it read them) or end with the volume dead (no attribute
is served on a dead volume: `fuse_vnop_getattr` returns ENXIO first). The identity cache of build 8
(`attr_valid_id`) is unaffected: identity attributes change only in SETATTR, which holds the node
lock like every other request that fills the node's attributes about that node.

*Behaviour change on all mounts:* a completed write-back WRITE now invalidates the cached full
attributes (build 10 kept them until close/utimes, so a stat between a page-out and the close
showed the pre-page-out mtime); a stat during a long write therefore asks the daemon once per
completed WRITE.

### 2. Attributes in answers (`kfs_attr_reply`)

With the option the daemon (nfs/src/kfs/adapter.rs) appends `fuse_attr_out` records taken from
the store right after the operation: SETXATTR / REMOVEXATTR / RELEASE / RELEASEDIR → the node;
UNLINK / RMDIR → the directory; RENAME / RENAME2 → source directory, target directory, moved node,
only when the source entry left (store `rename_moved`); CREATE / MKNOD / MKDIR / SYMLINK / LINK /
KFS_CLONEFILE → after the entry, the directory (PROTOCOL.md §4.2). `fuse_body_audit` accepts
exactly the build-10 size or that size plus the records, and the records only on such mounts. The
kext (`fuse_attr_reply` → `fuse_attr_cache_reply`) checks that a record's `ino` and file type are
the node's, applies §1, and caches it in place of the build-10 invalidation
(`fuse_invalidate_attr_times`); every path that does not cache — no records, a mismatch, a
changed counter, an error answer, the kill switch — invalidates as before (error answers now
invalidate the directory of CREATE/MKDIR/… and all four nodes of RENAME too: a failed request
may still have changed them). Callers no longer repeat the directory invalidations
(`fuse_vnop_mkdir/mknod/symlink/link/remove/rmdir`, `fuse_rename_common`): the one place that sees
the answer (`fuse_internal_newentry_core`, `fuse_vnop_create`, `fuse_internal_remove`,
`fuse_internal_rename`, `fuse_filehandle_put`, `fuse_vnop_setxattr/removexattr`) decides. A
size-changing SETATTR's answer is now cached too (on kfs_attr_reply, write-back mounts: the cached
size is the kernel's own, `fuse_internal_attr_fat2vat`; build 10 always invalidated).

*Exactness* of each record, in addition to §1: the daemon is the only writer of the store and
changes attributes only while serving a request (store: times/size only in write, setattr,
namespace and xattr operations; sealing, compaction, media conversion and the ring change no
attribute; reads never touch atime), so its state right after the operation is what a GETATTR
would read. RELEASE: a writer's close pushes and drains every WRITE of the file before the
RELEASE is sent (build 5/7), and any WRITE through another handle that completes in between
changes the counter (§1). Times are the daemon's own clock, so the cached mtime/ctime are exact,
not estimates. The record of the directory after CREATE is cached before `fuse_vget_i()` drops
the biglock (vnode creation, name cache), i.e. no other fill of that directory can interleave.

### 3. Complete directories (`kfs_complete_dirs`)

A directory made by this kext's FUSE_MKDIR started empty. `fuse_vget_i()` marks its new vnode
(`dir_complete`, only a fresh node: `nlookup == 0`) **before** the name cache entry makes it
reachable; until then nobody else can reach it (the parent's node lock is held by the MKDIR and
the name is in no cache). From then on the kext counts, per complete directory, the folded key of
every name it asks the daemon to create in it — CREATE (and its MKNOD fallback), MKDIR, MKNOD,
SYMLINK, LINK, KFS_CLONEFILE (`fuse_internal_newentry_core`, `fuse_vnop_create`) and the target of
RENAME/RENAME2 (`fuse_internal_rename`) — **before** the request is sent, whatever the answer; and
it uncounts a key only **after** the daemon confirmed that an entry with that key left: UNLINK /
RMDIR answered 0 (the store removes the entry the name resolves to: same key), or a RENAME whose
answer carries the records of §2 (the daemon sends them only if its transaction moved the source
entry: `Store::rename_moved`). Invariant: at every moment, for every key K,
`count(K) ≥ number of entries of the directory whose name folds to K` — a creation is counted
before the daemon can perform it, a removal uncounted after it happened; an unconfirmed removal
(error, lost answer, no records, RENAME_SWAP, a hard-link no-op, a change of spelling only) is
never uncounted; a failed creation stays counted. A lookup (`fuse_vnop_lookup`, before the
build-8 negative cache) of a name whose key has count 0 in a complete directory is answered like
the daemon's ENOENT: EJUSTRETURN for the last component of a create/rename, else ENOENT (and an
XNU negative entry only with `negative_vncache`, as build 8 does).

*Why only these requests matter.* Every name that can appear in a directory of a mounted volume
is created through the kext (the vnode table has no copyfile, whiteout or compound vnops); the
daemon changes the namespace on its own only before it mounts (orphans, AppleDouble absorption),
in its orphan directory in the root (never complete: not made by MKDIR), inside a directory it is
cloning (made by KFS_CLONEFILE, never complete), and by removing names (clone roll-back) — removals
only make counts too high. A daemon notification (INVAL_ENTRY, INVAL_INODE, DELETE) turns the
feature off for the whole mount for good (`dirs_off`).

*Folding.* The store resolves a name by exact spelling, else by folded key (meta.rs `fold_name`:
pure ASCII → ASCII lower case; anything else → NFD, lower case, NFD), and keeps one entry per
folded key and directory through all of its create/rename paths. The kext decides only pure-ASCII
names of at most 255 bytes, keyed by a 64-bit FNV-1a hash of the ASCII-lower-cased name: a hash
collision can only make a key look present (the daemon is asked). Creating any name with a byte
≥ 0x80 makes the directory incomplete (such a name can fold like an ASCII one: KELVIN SIGN + "ey"
→ "key"); lookups of non-ASCII names always go to the daemon.

*Races.* All table operations run with the biglock held in code that does not drop it. Lookup and
create/mkdir/mknod/symlink/clonefile/rename hold the directory's node lock too; link and rmdir do
not (they lock only the node), which the rule does not need: a lookup that runs before a
creation's count sees a state in which that request has not been sent; one that runs between a
removal and its uncount asks the daemon. *Vnode reclaim:* the table lives in the vnode data and is
freed in reclaim (and when the directory is removed); a later vnode of the directory starts
incomplete (FN_KFS_NEWDIR is set only for a node MKDIR just made). *Dead daemon:* lookups on a dead
volume return ENXIO before any cache is consulted. *Failed/lost answers:* see the invariant.
*Bounds:* open addressing, at most half full, tombstones dropped on rebuild; more than 2 048 live
keys (FUSE_KFS_DIRSET_MAXSLOTS 4 096), allocation failure, or the per-mount budget of 32 MiB
(FUSE_KFS_DIRSET_BUDGET) make the directory incomplete; a table starts at 16 slots (272 bytes)
and is allocated only at the first name. An uncount of a key that is not counted (cannot happen)
also makes it incomplete. `tunables.complete_dirs=0` stops the answers but not the counting, so
turning it on again is safe; directories made while it is 0 are never complete.

**Verified here:** `./build.sh && ./validate.sh` clean (warning-free; still 246 imports, the same
set as build 10 — the atomics are compiler builtins); every changed vnop is an existing entry of
both op tables (no new vnop). Daemon: fuser reply layout tests (`reply_ok_with_attrs`,
`reply_entry_and_create_with_parent`), `rename_moved_only_when_the_source_entry_left`,
`kext_features_follow_the_loaded_kext_build`; the new daemon on the loaded build-10 kext passes
the smoke and kill -9 tests without the build-11 options. Not loaded.

**Risks.** The complete-directory rule rests on "every name is created through the kext" and on
the store's one-entry-per-key and `rename_moved`; a daemon that creates names by itself while
mounted must send a notification (which turns the feature off for the mount). The attribute rule
rests on "the daemon changes attributes only while serving a request, and answers with its state
after the change"; a daemon change that alters attributes in the background (e.g. a future
sealing that updates ctime) would have to send FUSE_NOTIFY_INVAL_INODE. A wrong "absent" would
surface as ENOENT for an existing name or a create that succeeds with EEXIST semantics violated;
a stale record as a wrong stat — bench/kfs_caches.sh compares every answer with and without the
options (names, case/normalization variants, hard links, renamex, 2 300-name directory, attributes
after every mutation, git, ditto tree). Kill switches: `sudo sysctl -w
vfs.generic.krakenfs.tunables.attr_reply=0` / `complete_dirs=0` (at once, all mounts),
`kraken disk set-option kext-attr-reply off` / `kext-complete-dirs off` (next mount).

**Test plan after install + reboot** (all on scratch volumes; the user's disk takes the options at
its next mount, only after these pass):
1. `sysctl vfs.generic.krakenfs.counters.attr_replies` exists (build 11 loaded; UUID from
   `kmutil showloaded`); `tunables.attr_reply` and `tunables.complete_dirs` are 1.
2. `bench/kfs_caches.sh <scratch>` — every row PASS: names/attrs/dirs/attrs11/git identical with
   and without the options, `attributes cached from answers (b11)` and `complete directories used
   (b11)` > 0, ditto tree = source; the request row should drop from ~44 000 to ~20 000 for
   /Applications/Utilities (GETATTR ~13 700 → ~0, LOOKUP ~10 500 → < 100).
3. Op counts per cause: a traced copy (`KRAKEN_TRACE_OPS=1`, with and without
   `KRAKENFS_NO_KEXT_FEATURES=1`) of Utilities with ditto, `cp -R` and `tar -x`; expected ≈ 19 800 /
   46 100 / 31 200 requests (kx/simulate.py replay of the build-10 traces).
4. `bench/kfs_smallfiles.sh` 3 runs with and without the build-11 options (timing only when
   `uptime` load < 5 and no `kraken move`/ditto runs): expected −0.2…0.4 s of ~1.36 s.
5. Exactness spot checks on a scratch volume with the options: `git clone` + `git checkout` of
   another branch + `git status` (clean); `rsync -ac src/ vol/` twice (second run transfers
   nothing), `rsync -c --dry-run -i` shows no difference; `stat -f '%m %c %z %p %l'` of every file
   of a copied tree compared with a copy on a volume without the options (same modes/sizes/links,
   ctime ≥ mtime); case-variant / NFC / NFD / KELVIN rows of dirs.py by hand in Finder-made
   folders (Finder's mkdir goes through the kext too).
6. Kill switches: repeat 2 with `sudo sysctl -w vfs.generic.krakenfs.tunables.attr_reply=0` and
   `…complete_dirs=0` (counters must not move, answers identical), then back to 1.
7. Robustness: `bench/kfs_smoke.sh`, `bench/kfs_kill9.sh` (KFS_PORT in 11270–11279), `bench/kfs_async.sh`
   (write-behind completions now bump the change counter), `bench/kfs_full.sh`.
8. Then `kraken disk stop --if-idle` + `start` for the user's disk (the built-in features include
   attr-reply and complete-dirs), check the daemon log line "kext features: …,kfs_attr_reply,
   kfs_complete_dirs" and that `counters.attr_replies` grows during normal use.

## Build 12: shared read locks, hot xattr negative cache, safety hardening (running live on macOS 27)

Builds 11 and 12 are loaded and running live on macOS 27 (arm64e, Apple M4 Max), with `attr-reply` and `complete-dirs` enabled by default (`KEXT_BUILTIN` in `core/src/disk.rs`). Build 12 adds read-path concurrency, hot macOS xattr negative caching, and kernel safety fixes:

- **Shared read locks (`FUSEFS_SHARED_LOCK`):** `fuse_biglock_vnops.h` / `fuse_locking.h` wrap read-only vnops with shared per-node locks (`FUSEFS_SHARED_LOCK`) so concurrent readers on the same vnode/directory no longer serialize exclusively.
- **Per-vnode negative cache for hot macOS xattrs (`fuse_vnops.c`, `fuse_sysctl.c`):** maps the five macOS system xattrs that return `ENOATTR` >99% of the time (`com.apple.macl`, `com.apple.FinderInfo`, `com.apple.quarantine`, `com.apple.ResourceFork`, `com.apple.decmpfs`) to a per-vnode bitmask (`fvdat->absent_xattrs`, guarded by `xattr_gen` and `xattr_valid`). Freshly created nodes start with all hot xattrs marked absent; `setxattr`, `removexattr`, and `reclaim` keep the cache exact. Exposed via `sysctl vfs.generic.krakenfs.counters.xattr_neg_hits` (build-12 marker).
- **Biglock dropped across `uiomove()`:** `fuse_internal.c` (`readdir` / dirent packing) and `fuse_vnops.c` (cached xattr copy onto stack before copying out) drop the per-mount biglock across `uiomove()`, closing the recursive-biglock panic window when a caller passes a buffer mmapped from a non-resident page of the same KrakenFS volume.
- **Directory & rename hardening:**
  - `VFS_RENAME_SWAP` keeps both names counted in `complete-dirs` (both entries remain present).
  - `readdir` pins the directory file handle for the duration of the operation; read-only `readdir` and `readlink` no longer invalidate cached attributes (no `atime` updates on KrakenFS).
  - Directory opens normalize to `FUFH_RDONLY` before handle lookup, and `fuse_file.c` re-validates state after `fdisp_wait_answ()` where the biglock was dropped.
  - `O_EXCL` stripping for `._*` AppleDouble files is scoped narrowly to AppleDouble paths only.
- **Additional kernel safety fixes:** `fvdat->filesize` updated before releasing locks on write/truncate; signed `off_t` overflow and negative-offset guards; per-file write errors no longer disable `nosyncwrites` mount-wide; parent vnode acquired safely via KPI rather than dereferencing unreferenced pointers; fallback `vfs_context` allocated only when `ap->a_context` is NULL.
- **Installer integration (`kext/install.sh`):** exits `0` when loaded immediately, `27`/`28` when staged pending Privacy & Security approval / reboot, and another non-zero exit code on real errors; `/Library/LaunchDaemons/com.kraken.krakenfs.load.plist` is always installed so the kext loads on every boot.
