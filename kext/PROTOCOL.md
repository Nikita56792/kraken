# KrakenFS kernel ⇄ daemon interface

KrakenFS speaks the **osxfuse 3.x dialect of the FUSE kernel protocol,
version 7.19** (Linux FUSE 7.19 plus the macOS extensions of osxfuse). This
document describes exactly what the kext sends, what it accepts, and how a
volume is mounted. Layouts were verified with compile-time assertions
(`_Static_assert` in `src/fuse_vfsops.c` and `mount/mount_krakenfs.c`) and
against `fuser` 0.18.0 (`src/ll/fuse_abi.rs`, built for `target_os = "macos"`).

Header: `src/fuse_kernel.h` (`FUSE_KERNEL_VERSION 7`, `FUSE_KERNEL_MINOR_VERSION 19`,
compiled with `__APPLE__`). All structures are little-endian, 64-bit aligned.

---

## 1. Mounting

### 1.1 Sequence (daemon side)

1. Open the first `/dev/krakenfsN` (N = 0…63) that opens with `O_RDWR`.
   Each device can be open **once**; `open` fails with `EBUSY` if the unit is
   in use or still has a lingering (dead) mount. `ENOENT` = kext not loaded.
2. Run the helper with the descriptor inherited as fd 3:

   ```
   KRAKENFS_COMMFD=3 /Library/Filesystems/krakenfs.fs/Contents/Resources/mount_krakenfs \
       -o volname=<name>,fsname=kraken,iosize=<bytes>,local,default_permissions,noappledouble,daemon_timeout=<s> \
       <mountpoint>
   ```

   The fd must stay open in the daemon (the helper's copy is closed when it
   exits; the device stays open through the daemon's descriptor).
   Exit status 0 = mounted. Non-zero = failed, reason on stderr (sysexits
   codes: 64 usage/option error, 69 kext not available, 71 mount(2) failed,
   77 permission, 72 cannot stat mount point). **On failure the helper marks
   the device dead** (as `mount_osxfuse` did): close the fd and start again
   from step 1.
3. **After** the helper returned 0, start the FUSE session on the fd (e.g.
   `fuser::Session::from_fd(fs, fd, SessionACL::RootAndOwner, config)`).
   The kernel queues `FUSE_INIT` at the end of `mount(2)`; `from_fd` performs
   the handshake synchronously, so it must not be called before the helper
   has finished (it would wait for an INIT that is only sent by the mount).
   Until INIT is answered, file system calls on the volume block (at most
   `daemon_timeout`; after that the volume is marked dead).
4. Serve requests until `read()` on the device returns `ENODEV` (volume
   unmounted or marked dead).
5. Unmount with `unmount(2)` / `umount <mountpoint>` (allowed for the user
   who mounted it); `diskutil unmount force <mountpoint>` if it is busy. The
   kernel sends `FUSE_DESTROY`, then the device reads `ENODEV`.

`mount_krakenfs -n -o … <mountpoint>` is a dry run: it validates options and
the mount point and prints the resulting mount arguments without needing a
device or mounting anything.

### 1.2 Helper checks

* `KRAKENFS_COMMFD` must name an open `O_RDWR` descriptor of a character
  device whose name is `krakenfsN` (0 ≤ N < 64).
* The kext must be loaded (`getvfsbyname("krakenfs")`, sysctl
  `vfs.generic.krakenfs.version.number`; a version mismatch only warns).
* The mount point is resolved with `realpath`, must be a directory, must be
  **owned by the calling user** (unless the caller is root), must not already
  be a mount point, and must not be on a krakenfs volume (unless
  `allow_recursion`). A missing `/Volumes/<name>` is created (as root, then
  chowned to the caller) – nothing else is ever created.
* The helper is setuid root, but runs with the caller's identity; root is only
  used for `/Volumes/<name>`. All privileges are dropped permanently before
  `mount(2)`, so the kernel's "non-root may only mount on directories it owns"
  rule applies too, and `nosuid,nodev` are always set.
* Option parsing is strict: unknown options, missing/extra values and
  out-of-range numbers are errors. Values cannot contain commas.

### 1.3 Options

| option | effect |
|---|---|
| `volname=<name>` | Volume name (Finder, `ATTR_VOL_NAME`). ≤ 1023 bytes. Default `KrakenFS Volume N`. |
| `fsname=<name>` | `f_mntfromname` (first column of `mount`). ≤ 89 bytes. Default `krakenfs@krakenfsN`. |
| `iosize=<bytes>` | Max bytes per READ/WRITE request and cluster I/O size. Multiple of 4096, 4096…16 MiB (16777216). The kernel rounds up to a power of two ≥ 16 KiB (page size). Default 1 MiB. |
| `blocksize=<bytes>` | "Device" block size (`f_bsize`, `io_devblocksize`). Power of two, 512…1 MiB. Default 4096. Any value is safe for paging now (see CHANGES.md). |
| `local` | Sets `MNT_LOCAL`: Finder/Spotlight treat the volume as a local disk. |
| `default_permissions` | Kernel enforces permissions from the returned attributes (mode/uid/gid/flags). |
| `defer_permissions` | Kernel allows everything; the daemon returns EACCES/EPERM from the operations. |
| `daemon_timeout=<s>` | 0…600, default 60. A request unanswered for `s` seconds gets a `FUSE_INTERRUPT`; unanswered for another `s` seconds the **whole volume is marked dead** (all calls fail, `VQ_DEAD`, must be unmounted). 0 = wait forever. |
| `noappledouble` | Refuse `._*` and `.DS_Store` (lookup → ENOENT, create → EPERM/EACCES, hidden in READDIR). No AppleDouble files are ever created on the volume. |
| `noapplexattr` | Refuse `com.apple.*` extended attributes (EPERM). |
| `allow_other` | Other users may access the volume. Needs root, membership in group `admin` (gid 80, sysctl `vfs.generic.krakenfs.tunables.admin_group`) or sysctl `…tunables.allow_other=1`. |
| `allow_root` | root may access the volume (mutually exclusive with `allow_other`). Same membership rule. |
| `allow_recursion` | Allow a mount point that is itself on a krakenfs volume. |
| `sparse` | `st_blocks` of the attributes is reported as the allocated size (`va_data_alloc` = blocks × 512). **Recommended for Kraken** so that "size on disk" shows the compressed size. |
| `auto_cache` | Purge a file's cached pages when its mtime changes in a reply. |
| `auto_xattr` | Kernel handles xattrs itself via `._` files (not with `noappledouble`). |
| `native_xattr` | Advertise native xattr support (`VOL_CAP_INT_EXTENDED_ATTR`); xnu then marks the mount `MNTK_EXTENDED_ATTRS` and drops its AppleDouble bookkeeping (no `._name` lookups after create/rename/unlink/chmod). **Used by Kraken** (build 8). |
| `slow_statfs` | Do not claim `VOL_CAP_FMT_FAST_STATFS`. |
| `excl_create` | Send `O_EXCL` in `FUSE_CREATE` only for exclusive creates. |
| `extended_security` | Enable ACLs (kernel-evaluated). |
| `jail_symlinks` | Prefix absolute symlink targets with the mount point. |
| `negative_vncache` | Also enter ENOENT answers as XNU negative name-cache entries. Correct since build 8 (every name creation drops all negative entries of the directory: XNU compares names byte-wise, the volume folds them), but not used by Kraken: the kext keeps its own fold-aware negative cache (`kfs_neg_cache`), which also serves create/rename lookups and does not need the per-creation purge. |
| `kfs_neg_cache` | (build 8) The kext's own negative name cache: a name the daemon answered ENOENT for is answered in the kernel until a name folding like it is created in that directory through the kext. Global kill switch `sysctl vfs.generic.krakenfs.tunables.neg_cache=0`. Not with `novncache`. |
| `kfs_async_writes` | (build 8) Asynchronous write-behind: up to `tunables.async_writes` (default 8) WRITEs in flight per mount, completion from the answer, drained by fsync/close/setattr (CHANGES.md "Build 7"). Without it write-back is synchronous. |
| `kfs_clone` | (build 10) clonefile(2) through the daemon (`FUSE_KFS_CLONEFILE`); advertises `VOL_CAP_INT_CLONE`. Without it clonefile(2) is ENOTSUP. |
| `kfs_renamex` | (build 10) renamex_np(2) `RENAME_SWAP` / `RENAME_EXCL` as `FUSE_RENAME2`; advertises `VOL_CAP_INT_RENAME_SWAP` / `_EXCL`. Without it: ENOTSUP. |
| `kfs_attr_identity` | (build 8) Answer getattrs asking only for identity attributes (mode, owner, flags, ids, type) from the cache kept across operations that change only times/size/link count. |
| `kfs_attr_reply` | (build 11) The daemon answers mutations with the attributes they left (§4.2 "Attributes in answers"); the kext caches them instead of asking with GETATTR. Global kill switch `sysctl vfs.generic.krakenfs.tunables.attr_reply=0` (answers' attributes ignored). |
| `kfs_complete_dirs` | (build 11) A directory made by this kext's MKDIR answers lookups of pure-ASCII names never created in it (or removed again) as absent, without the daemon (CHANGES.md "Build 11"). Global kill switch `tunables.complete_dirs=0`. Not with `novncache`. |
| `direct_io` | Bypass the unified buffer cache for all files (no mmap). |
| `nobrowse`, `noattrcache`, `noreadahead`, `noubc`, `novncache`, `nolocalcaches` | Disable the respective caches / Finder browsing. |
| `nosyncwrites` (+ `nosynconclose`) | Delayed (write-back) writes. **Not recommended** (data loss on daemon crash, possible pageout deadlocks under memory pressure). Default is write-through (`MNT_SYNCHRONOUS`). |
| `fsid=<n>`, `fssubtype=<n>`, `fstypename=<name>` | Custom fsid (1…0xFFFFFF), subtype, type name (`krakenfs_<name>`). |
| `ro`/`rdonly`, `rw`, `noexec`, `nosuid`, `nodev`, `noatime` | Standard mount flags (`nosuid,nodev` are always set). |
| `debug`, `use_ino` | Accepted, ignored (libfuse compatibility). |

The daemon's set (`volname,fsname=kraken,iosize,local,default_permissions,allow_other,nosyncwrites,daemon_timeout,native_xattr`
plus the kext features the loaded kext supports — `kfs_async_writes,kfs_neg_cache,kfs_attr_identity` (build 8),
`kfs_clone,kfs_renamex` (build 10), `kfs_attr_reply,kfs_complete_dirs` (build 11), each only if the kext's
marker sysctl exists: `tunables.neg_cache`, `counters.clones`, `counters.attr_replies`; see nfs/src/kfs/mod.rs) —
`./validate.sh` dry-runs this set.

---

## 2. Device semantics

* `read(2)` returns exactly one request (`fuse_in_header` + body). The buffer
  must hold the largest request: **≥ iosize + 4096 bytes** (fuser uses
  16 MiB + 4 KiB). If it is too small the request is failed with EIO
  (E2BIG for SETXATTR) and `read` returns EIO.
  Errors: `EAGAIN` (O_NONBLOCK, queue empty), `EINTR` (signal, or a request
  that was abandoned before being read – just retry), `ENODEV` (unmounted or
  dead: stop).
* `write(2)` takes exactly one reply (`fuse_out_header` + body, `len` must be
  the total size) or notification (`unique == 0`, `error` = notification
  code). Errors: `EINVAL` (malformed / wrong reply size – the request then
  fails with EIO), `ENOTCONN` (dead). Replies may come in any order and from
  any thread; unknown `unique` values are ignored.
* Any number of requests can be outstanding (one per blocked kernel thread);
  answering from multiple threads is encouraged.
* `select`/`poll` on the device is supported (readable = request queued or
  dead).
* ioctls: `FUSEDEVIOCGETHANDSHAKECOMPLETE` (0x40044602, u32: INIT done),
  `FUSEDEVIOCSETDAEMONDEAD` (0x80044603), `FUSEDEVIOCGETRANDOM`
  (0x40044605, used by the helper), `FUSEDEVIOCALTERVNODEFORINODE` (osxfuse
  "AVFI", `struct fuse_avfi_ioctl`, only when mounted).

## 3. FUSE_INIT

Kernel → daemon (`fuse_init_in`, **16 bytes**): `major 7, minor 19`,
`max_readahead = 16 × iosize`, `flags = 0xF8000008`:

| flag | bit | meaning when the daemon sets it in the reply |
|---|---|---|
| `FUSE_ATOMIC_O_TRUNC` | 1<<3 | `O_TRUNC` is passed in `FUSE_OPEN` flags (otherwise truncation is a separate SETATTR). |
| `FUSE_ALLOCATE` | 1<<27 | `FUSE_FALLOCATE` is used for `F_PREALLOCATE` (only honoured with minor ≥ 19). |
| `FUSE_EXCHANGE_DATA` | 1<<28 | `exchangedata(2)` is forwarded as `FUSE_EXCHANGE` (minor ≥ 19). |
| `FUSE_CASE_INSENSITIVE` | 1<<29 | Volume is reported case-insensitive (pathconf, volume capabilities). |
| `FUSE_VOL_RENAME` | 1<<30 | Volume rename is forwarded as `FUSE_SETVOLNAME`. |
| `FUSE_XTIMES` | 1<<31 | `FUSE_GETXTIMES` is used for backup/creation times. |

Daemon → kernel (`fuse_init_out`, ≥ 8 bytes, normally 24): `major` must be 7
(ABI ≥ 7.8 accepted); `minor` is used as negotiated minor; `flags` as above
(all other bits ignored – `ASYNC_READ`, `BIG_WRITES`, `POSIX_LOCKS` … are
neither offered nor needed); **`max_write` is honoured** if ≥ 4096 (WRITE
payloads are ≤ min(iosize, max_write)); `max_background`,
`congestion_threshold` ignored. An error reply or ABI < 7.8 marks the volume
dead.

Note for fuser: on macOS fuser requests `FUSE_CASE_INSENSITIVE |
FUSE_VOL_RENAME | FUSE_XTIMES` by default and also sets bit 30 as
`FUSE_INIT_EXT` – harmless here, it is `FUSE_VOL_RENAME`. See §8.

## 4. Requests sent by the kernel

`fuse_in_header` (40 bytes): `len, opcode, unique, nodeid, uid, gid, pid` of
the calling process (kernel threads: pid 0 / current credentials).

| opcode | # | body sent | reply expected (exact size unless noted) |
|---|---|---|---|
| LOOKUP | 1 | name\0 | `fuse_entry_out` 144 (nodeid 0 = negative entry → ENOENT; nodeid 1 is rejected) |
| FORGET | 2 | `fuse_forget_in` 8 (nlookup) | **no reply** |
| GETATTR | 3 | `fuse_getattr_in` 16 (flags 0 or FUSE_GETATTR_FH) | `fuse_attr_out` 120 |
| SETATTR | 4 | `fuse_setattr_in` 128 | `fuse_attr_out` 120 |
| READLINK | 5 | – | target, ≤ 16384 bytes, no \0 needed |
| SYMLINK | 6 | name\0 target\0 | `fuse_entry_out` 144 (build 11: + attributes, §4.2) |
| MKNOD | 8 | `fuse_mknod_in` 16 + name\0 | `fuse_entry_out` 144 (also used for create if CREATE → ENOSYS; build 11: + attributes, §4.2) |
| MKDIR | 9 | `fuse_mkdir_in` 8 + name\0 | `fuse_entry_out` 144 (build 11: + attributes, §4.2) |
| UNLINK / RMDIR | 10/11 | name\0 | empty (build 11: + attributes, §4.2) |
| RENAME | 12 | `fuse_rename_in` **8** (newdir) + old\0 new\0 | empty (build 11: + attributes, §4.2) |
| LINK | 13 | `fuse_link_in` 8 + name\0 | `fuse_entry_out` 144 (build 11: + attributes, §4.2) |
| OPEN / OPENDIR | 14/27 | `fuse_open_in` 8 (O_RDONLY/O_WRONLY/O_RDWR [+O_TRUNC]) | `fuse_open_out` 16 |
| READ / READDIR | 15/28 | `fuse_read_in` 40 | ≤ requested size. READ: a short reply makes the kernel ask again at the new offset; a 0-byte reply means EOF (rest of the page zero-filled). READDIR: packed `fuse_dirent`s, empty = end |
| WRITE | 16 | `fuse_write_in` 40 + data | `fuse_write_out` 8; `size` must equal the requested size, less makes the write fail (EIO) |
| STATFS | 17 | – (nodeid 1) | `fuse_statfs_out` 80 |
| RELEASE / RELEASEDIR | 18/29 | `fuse_release_in` 24 | empty (build 11: + attributes, §4.2) |
| FSYNC / FSYNCDIR | 20/30 | `fuse_fsync_in` 16 (fsync_flags 1) | empty (ENOSYS remembered) |
| SETXATTR | 21 | `fuse_setxattr_in` 16 (size, flags, **position**) + name\0 + value | empty (build 11: + attributes, §4.2) |
| GETXATTR | 22 | `fuse_getxattr_in` 16 (size, **position**) + name\0 | size 0: `fuse_getxattr_out` 8; else ≤ size bytes (ERANGE if bigger) |
| LISTXATTR | 23 | `fuse_getxattr_in` 16 | as GETXATTR |
| REMOVEXATTR | 24 | name\0 | empty (build 11: + attributes, §4.2) |
| FLUSH | 25 | `fuse_flush_in` 24 | empty (on every close of a regular file; ENOSYS remembered) |
| INIT | 26 | see §3 | see §3 |
| ACCESS | 34 | `fuse_access_in` 8 | empty (ENOSYS → kernel checks locally from then on) |
| CREATE | 35 | `fuse_create_in` 16 (flags O_CREAT\|O_RDWR[\|O_EXCL], mode, umask 0) + name\0 | `fuse_entry_out` 144 + `fuse_open_out` 16 = 160 (build 11: + attributes, §4.2) |
| INTERRUPT | 36 | `fuse_interrupt_in` 8 (nodeid 0) | optional; ENOSYS/ignored is fine; EAGAIN → re-sent |
| DESTROY | 38 | – (nodeid 1) | empty |
| IOCTL | 39 | `fuse_ioctl_in` 32 (arg = 0, restricted) + in data | `fuse_ioctl_out` 16 + out data |
| FALLOCATE | 43 | `fuse_fallocate_in` 32 (mode = macOS ALLOCATE* flags) | empty |
| SETVOLNAME | 61 | name\0 (nodeid 1) | empty |
| GETXTIMES | 62 | – | `fuse_getxtimes_out` 24 (ENOSYS remembered) |
| EXCHANGE | 63 | `fuse_exchange_in` 24 (olddir, newdir, options) + name1\0 name2\0 | empty |

Not sent: GETLK/SETLK/SETLKW (advisory locks are handled locally by the
kernel), BMAP, POLL, NOTIFY_REPLY, BATCH_FORGET, and anything newer than 7.19
(READDIRPLUS, RENAME2, LSEEK, COPY_FILE_RANGE, …).

Errors are returned as a negative errno in `fuse_out_header.error` with no
body. `ENOSYS` for ACCESS, CREATE, FLUSH, FSYNC(DIR), GETXATTR, LISTXATTR,
SETXATTR, REMOVEXATTR, FALLOCATE, GETXTIMES, SETVOLNAME, EXCHANGE, IOCTL is
remembered for the lifetime of the mount.

### 4.1 macOS structure extensions (vs. Linux 7.19)

* `fuse_attr` (104 bytes): `crtime` (u64, after `ctime`), `crtimensec`
  (after `ctimensec`), `flags` (u32 chflags(2) flags, after `rdev`), then
  `blksize, padding`.
* `fuse_setattr_in` (128 bytes): trailing `bkuptime, chgtime, crtime` (u64),
  `bkuptimensec, chgtimensec, crtimensec, flags` (u32). `valid` bits
  `FATTR_CRTIME 1<<28, FATTR_CHGTIME 1<<29, FATTR_BKUPTIME 1<<30,
  FATTR_FLAGS 1<<31` in addition to MODE/UID/GID/SIZE/ATIME/MTIME/FH.
  Times are always explicit (no ATIME_NOW/MTIME_NOW); `FATTR_FH` is set when
  a writable handle is open.
* `fuse_getxattr_in` / `fuse_setxattr_in` (16 bytes): `position` +
  padding (resource-fork offset).
* Opcodes 61–63 above; `FOPEN_PURGE_ATTR` (1<<30) and `FOPEN_PURGE_UBC`
  (1<<31) in `open_flags`.
* KrakenFS build 10, on mounts with `kfs_renamex`: `FUSE_RENAME2` (45) for
  renamex_np(2), `fuse_rename2_in` {`newdir` u64, `flags` u32, padding u32} +
  old name\0 + new name\0, no reply body; `flags` are macOS's
  (`VFS_RENAME_SWAP` 2: the two names exchange their nodes, both exist;
  `VFS_RENAME_EXCL` 4: fail with EEXIST if the target exists, decided
  atomically). On mounts with `kfs_clone`: `FUSE_KFS_CLONEFILE` (3900) for
  clonefile(2) of a file, symlink or directory, sent like `FUSE_LINK`
  (`nodeid` = target directory) with `fuse_kfs_clonefile_in` {`oldnodeid`
  u64, `valid` u32 (mode 1, uid 2, gid 4, flags 8), `mode, uid, gid, flags,
  padding` u32} + name\0, answered with a `fuse_entry_out`. The kext pushes
  the source's dirty pages (a directory: the mount's) before sending it; the
  daemon copies extended attributes and times from the source. ENOSYS from a
  daemon without them → ENOTSUP.

### 4.2 Attributes and caching

**Attributes in answers (build 11, mounts with `kfs_attr_reply`).** These answers may carry, after
their build-10 body, `fuse_attr_out` records (120 bytes each, the same struct as a GETATTR answer,
`attr_valid` honoured) describing nodes as the daemon has them after the operation. The body is
either the build-10 size or exactly the size below; anything else is a malformed answer. Without
the option the kext accepts only the build-10 sizes.

| opcode | body with attributes | records (in this order) |
|---|---|---|
| SETXATTR, REMOVEXATTR | 120 | the node |
| RELEASE, RELEASEDIR | 120 | the node (none if the release deleted it) |
| UNLINK, RMDIR | 120 | the directory |
| RENAME, RENAME2 | 360 | source directory, target directory (the same again if equal), the node now at the target name — **sent only when the source entry left its directory**: never for RENAME_SWAP, a rename between two names of one inode (a POSIX no-op) or a change of spelling only |
| MKDIR, MKNOD, SYMLINK, LINK, KFS_CLONEFILE | 144 + 120 | `fuse_entry_out`, then the directory |
| CREATE | 144 + 16 + 120 | `fuse_entry_out`, `fuse_open_out`, then the directory |

A record whose `ino` or file type does not match the node is ignored. The kext caches a record
only if no other change of that node completed after the request was sent (per-node change
counter, CHANGES.md "Build 11"); otherwise, and whenever the records are absent, it invalidates as
build 10 did. The daemon must build every record from its state *after* the operation; it may
always send the build-10 body instead (the kext then asks with GETATTR later). A RENAME answer with
records also tells the kext that the source name is gone (complete directories rely on it).

* `attr_valid` (entry_out/attr_out) is honoured: GETATTR is not sent again
  before it expires. Values are clamped to 10 years (u64::MAX = "forever").
* `entry_valid`: 0 → the name is **not** entered in the VFS name cache
  (every path lookup of it reaches the daemon). > 0 → cached; an expired
  entry is re-looked-up when the kernel consults the cache through
  `VNOP_LOOKUP`. xnu's name-cache fast path can resolve a cached name without
  asking the file system until the entry is purged (rename/unlink through
  the volume, `FUSE_NOTIFY_INVAL_ENTRY`/`FUSE_NOTIFY_DELETE`, vnode
  recycling). Kraken, as the only writer, should use long timeouts.
* `attr.blksize`: 0 → the mount `iosize` is used as this file's I/O size;
  otherwise it is rounded to a power of two in [16 KiB, 16 MiB] and used as
  the READ/WRITE chunk size. **Return 0 or iosize** – 4096 would make every
  request 16 KiB.
* `attr.size` changes observed in replies purge the file's cached pages
  (write-through mode).
* `generation`: a node id returned with a different generation revokes the
  old vnode (ESTALE); a changed file type revokes it (EIO).
* `open_flags`: `FOPEN_KEEP_CACHE` keeps the file's pages in the unified
  buffer cache across opens; **without it, every new file handle (every
  `FUSE_OPEN` the kernel sends for a regular file) writes back and drops the
  file's cached pages** (Linux semantics). `FOPEN_DIRECT_IO` bypasses the
  cache for that file (and makes mmap fail with ENODEV).

### 4.3 File handles and data I/O

* The kernel keeps **at most one file handle per vnode and access mode**
  (RDONLY, WRONLY, RDWR) and shares it between all openers; `FLUSH` is sent
  on each close of a regular file, `RELEASE` when the last user is gone (may
  be at vnode inactivation, i.e. later than close(2)).
* Data goes through the unified buffer cache and the cluster layer: READ and
  WRITE offsets/sizes are page-granular (16 KiB on Apple silicon) except at
  EOF, sizes ≤ min(iosize, file I/O size) (WRITE also ≤ max_write). Partial
  page writes are read-modify-write in the kernel, so a WRITE may cover more
  bytes than the application wrote (the data is always correct). Writes from
  the cache carry `write_flags = FUSE_WRITE_CACHE`, `lock_owner = 0`, and use
  whichever writable handle is open; if none is, the kernel opens one
  (`FUSE_OPEN O_RDWR`) for the page-out.
* Writes are synchronous (write-through) unless `nosyncwrites`.
* Read-ahead: the cluster layer reads ahead; FUSE_READs for one file are
  issued sequentially by the thread doing the I/O (see CHANGES.md). The
  daemon may prefetch on its own.

## 5. Notifications (daemon → kernel, `unique = 0`)

Accepted only after INIT while mounted; payload ≤ 4096 bytes.

| code | # | body |
|---|---|---|
| INVAL_INODE | 2 | `fuse_notify_inval_inode_out` 24: `ino, off, len` (off < 0: attributes only) |
| INVAL_ENTRY | 3 | `fuse_notify_inval_entry_out` 16 + name (namelen ≤ 255) |
| DELETE | 6 | `fuse_notify_delete_out` 24 + name |
| POLL, STORE, RETRIEVE | 1,4,5 | accepted, ignored |

**Caveat:** the kernel takes the vnode lock of the affected node(s) while
processing a notification, and vnode operations hold that lock while
waiting for the daemon. Send notifications only from a thread that is not
needed to answer requests (the `write` may block until in-flight requests on
that node are answered), and never from inside a request handler.

## 6. Interrupts, timeouts, death

* A signal to a thread waiting for a reply: if the request has not been read
  yet it is abandoned on a fatal signal (SIGKILL/exit), otherwise it stays
  queued and `FUSE_INTERRUPT` follows once it has been read; the waiter then
  waits (uninterruptibly) for the answer. If the daemon answers the original
  request with `EINTR`, the system call is interrupted (restarted if
  `SA_RESTART`).
* `daemon_timeout` (see §1.3): first expiry → `FUSE_INTERRUPT`, second →
  volume dead. Also bounds the wait for the INIT reply.
* Daemon exit/crash (device closed): all waiting requests fail with
  ENOTCONN, the volume is dead (`VQ_DEAD`), every call returns ENXIO/ENOTCONN
  until it is unmounted (`umount -f`). The device unit becomes free after the
  unmount.
* Unmount: `FUSE_DESTROY`, then the session is dead (`read` → ENODEV).

## 7. Limits

| item | value |
|---|---|
| devices | 64 (`/dev/krakenfs0` … `/dev/krakenfs63`), mode 0666 root:operator, exclusive open |
| iosize (max READ/WRITE payload) | 16 KiB … 16 MiB (power of two), default 1 MiB |
| WRITE payload | ≤ min(iosize, max_write if ≥ 4096) |
| READLINK reply | ≤ 16384 bytes |
| name length | 1023 bytes (build 10; the daemon limits names to 255 characters) |
| xattr value (SETXATTR) | ≤ 16 MiB (`vfs.generic.krakenfs.tunables.userkernel_bufsize`) |
| notification | ≤ 4096 bytes |
| minimum daemon ABI | 7.8 |

## 8. What the daemon must do differently from macFUSE

1. Use `/dev/krakenfsN` + `mount_krakenfs` with `KRAKENFS_COMMFD=3` (no
   `mount_macfuse`, no `_FUSE_COMMFD` socket passing, no libfuse). Run the
   helper to completion, **then** `Session::from_fd` (§1.1).
2. The ABI is osxfuse 3 / 7.19, not macFUSE 4/5: **do not enable fuser's
   `macfuse-4-compat` feature** (it makes `fuse_rename_in` 16 bytes; the
   kext sends 8). No RENAME2, READDIRPLUS, LSEEK, COPY_FILE_RANGE.
3. fuser requests `FUSE_CASE_INSENSITIVE` on macOS by default, so the volume
   is reported case-insensitive: resolve names case-insensitively (like
   APFS) or patch fuser's default INIT flags.
4. `FUSE_XTIMES` is requested by fuser: implement `getxtimes` (bkuptime,
   crtime) or answer ENOSYS once (the kext then stops asking). `crtime` is
   also taken from `FileAttr::crtime`.
5. Reply to OPEN with `FOPEN_KEEP_CACHE` to keep cached data across opens
   (recommended – Kraken is the only writer).
6. Return `blksize = 0` (or iosize) in attributes; fill `blocks` (512-byte
   units) with the compressed size and mount with `sparse` for correct
   "size on disk".
7. Use `SessionACL::RootAndOwner` (or `All` with `allow_other`): root-owned
   system services (Spotlight `mds`, Finder helpers, `syspolicyd`) access the
   volume and the kext lets root through for several operations.
8. Expect shared file handles, page-granular I/O and write-back of mmap'ed
   pages with any writable handle (§4.3).
9. Answer every request within `daemon_timeout` (two timeouts kill the
   volume). Long operations (fsync of a large file, compression) should be
   well below it; use e.g. `daemon_timeout=600` if unsure.
10. Never access the mount point from the daemon process itself (deadlock:
    the kernel would wait for the thread that is supposed to answer).
