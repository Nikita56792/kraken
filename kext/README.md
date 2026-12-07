# KrakenFS kernel extension

KrakenFS is the kernel half of Kraken Disk: a FUSE kernel extension for
macOS 27 on Apple silicon (arm64e). The file system itself — compression and
deduplication — is implemented by the Kraken daemon (Rust, `fuser` crate);
the kext forwards VFS operations to it over `/dev/krakenfsN`.

It is a port of the open-source **osxfuse 3.8.3** kernel extension and its
`mount_osxfuse` helper (BSD-style licence, see `NOTICE`), renamed so that it
coexists with macFUSE (`com.kraken.filesystems.krakenfs`, file system type
`krakenfs`, `/dev/krakenfs*`, `vfs.generic.krakenfs.*`). It speaks the
osxfuse 3 dialect of FUSE 7.19 — see `PROTOCOL.md`. What was changed and why
is in `CHANGES.md` (full diff: `osxfuse-port.diff`).

```
kext/
  build.sh            build build/KrakenFS.kext and build/mount_krakenfs
  validate.sh         offline checks (codesign, arch, KPI symbol resolution, kmutil diagnostics)
  install.sh          install (run as root, later, by you)
  uninstall.sh        remove (run as root)
  src/                kernel sources (osxfuse kext + common headers)
  mount/              mount_krakenfs.c
  PROTOCOL.md         kernel <-> daemon ABI, mount helper interface and options
  CHANGES.md          port / fixes / performance changes, review checklist
```

## Build

Requirements: Xcode (or the Command Line Tools) with the macOS 27 SDK
(`Kernel.framework`, `usr/lib/libkmod.a`).

```sh
./build.sh          # -> build/KrakenFS.kext (arm64e, ad-hoc signed), build/mount_krakenfs
./validate.sh       # read-only checks, results in build/validation/
```

`build.sh` never loads or installs anything. The build is warning-free
(`-Wall -Wextra -Werror`).

## Install (you, as root)

Every new build of the kext needs approval and a restart (Auxiliary Kernel
Collection rebuild). Your Mac must be in Reduced Security with kext signing
disabled (`csrutil enable --without kext`), because the kext is ad-hoc signed.

```sh
sudo ./install.sh
```

This installs

| path | what |
|---|---|
| `/Library/Filesystems/krakenfs.fs/Contents/Extensions/KrakenFS.kext` | the kext (root:wheel) |
| `/Library/Filesystems/krakenfs.fs/Contents/Resources/mount_krakenfs` | mount helper, setuid root (4755) |
| `/Library/LaunchDaemons/com.kraken.krakenfs.load.plist` | runs `kmutil load -p /Library/Filesystems/krakenfs.fs/Contents/Extensions/KrakenFS.kext` at every boot (skip with `KRAKENFS_NO_BOOT_LOAD=1`) |

and runs `kmutil load -p` on the kext. `install.sh` exits `0` when loaded immediately, `27` or `28` when staged and awaiting Privacy & Security approval and/or a restart, or another non-zero code on a genuine error. When `27`/`28` is returned:

1. System Settings → Privacy & Security → allow the KrakenFS system software
   (at the bottom of the page); confirm the restart / collection rebuild.
2. Restart.

Why `/Library/Filesystems/krakenfs.fs` and not `/Library/Extensions`: this is
the layout osxfuse used (`OSXFUSE_EXTENSIONS_PATH`, `OSXFUSE_RESOURCES_PATH`)
and macFUSE still uses. The kext and the setuid helper live in one bundle
that belongs only to KrakenFS and is removed as a unit; the kext is loaded
explicitly (`kmutil load -p`, at install and by the boot LaunchDaemon) rather
than being picked up with all other `/Library/Extensions` kexts, and it is
still staged into the Auxiliary Kernel Collection by `kmutil` like any
third-party kext. Nothing is placed in `/System`.

## Verify after the restart

```sh
kmutil showloaded --collection aux | grep krakenfs   # loaded from the AuxKC
ls /dev/krakenfs*                                    # /dev/krakenfs0 … /dev/krakenfs63
sysctl vfs.generic.krakenfs                          # version, counters, tunables
```

If it is listed in the collection but not loaded: `sudo kmutil load -p /Library/Filesystems/krakenfs.fs/Contents/Extensions/KrakenFS.kext`.

Mounting is done by the daemon (PROTOCOL.md §1). By hand, for a test with any
FUSE daemon that accepts an already open device descriptor:

```sh
exec 3<>/dev/krakenfs0
KRAKENFS_COMMFD=3 /Library/Filesystems/krakenfs.fs/Contents/Resources/mount_krakenfs \
    -o volname=Kraken,fsname=kraken,iosize=1048576,local,default_permissions,noappledouble,daemon_timeout=60 \
    ~/KrakenMount
```

Dry run (validates options and the mount point, needs no device):
`mount_krakenfs -n -o <options> <mountpoint>`.

Useful sysctls: `vfs.generic.krakenfs.version.number`,
`…resourceusage.{mounts,vnodes,filehandles,ipc_tickets,memory_bytes}`,
`…tunables.admin_group` (80), `…control.kill=<N>` (mark `/dev/krakenfsN`
dead; root or the daemon's user).

## Recovery (kernel panic at boot)

A panic in the kext during or after boot (the boot LaunchDaemon loads it)
can make the Mac restart repeatedly. Then:

1. Shut down. Press and hold the power button until "Loading startup
   options", choose **Options** → Recovery.
2. Utilities → Terminal:

   ```sh
   kmutil trigger-panic-medic --volume-root "/Volumes/Macintosh HD"
   ```

   This disables loading of all third-party kexts on that volume. Optionally
   also remove the boot loader so KrakenFS is not loaded again:

   ```sh
   rm "/Volumes/Macintosh HD - Data/Library/LaunchDaemons/com.kraken.krakenfs.load.plist"
   ```
3. Restart, run `sudo ./uninstall.sh`, and re-approve other third-party
   kexts (e.g. macFUSE) in Privacy & Security if you use them.

Safe Mode (hold Shift at startup) also skips third-party kexts.

## Uninstall

```sh
sudo ./uninstall.sh
```

Refuses to run while a krakenfs volume is mounted; unloads the kext (if no
device is open), removes the LaunchDaemon and `/Library/Filesystems/krakenfs.fs`.
Idempotent.

## Notes

* Unmount: `umount <mountpoint>` or `diskutil unmount force <mountpoint>`.
  If the daemon dies the volume is marked dead and must be unmounted.
* Current kext version is **build 12** (running live on macOS 27 / arm64e, Apple M4 Max),
  including write-back error propagation, asynchronous write-behind, `clonefile`,
  `renamex_np` (`RENAME_SWAP` / `RENAME_EXCL`), `attr-reply`, `complete-dirs`,
  shared read locks (`FUSEFS_SHARED_LOCK`), and per-vnode hot macOS xattr negative caching
  (`vfs.generic.krakenfs.counters.xattr_neg_hits`). See `CHANGES.md` for full build history.
