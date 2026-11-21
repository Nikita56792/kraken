/*
 * Copyright (c) 2006-2008 Amit Singh/Google Inc.
 * Copyright (c) 2010 Tuxera Inc.
 * Copyright (c) 2011-2018 Benjamin Fleischer
 * All rights reserved.
 */

#ifndef _FUSE_PARAM_H_
#define _FUSE_PARAM_H_

#include "fuse_preprocessor.h"
#include "fuse_version.h"

#include <mach/vm_param.h>

#ifdef KERNEL
    #include <libkern/version.h>
#endif

/*
 * Compile-time tunables
 */

#ifdef KERNEL
    /* Kernel-space compile-time tunables */

    #define M_OSXFUSE_ENABLE_FIFOFS                     0
    #define M_OSXFUSE_ENABLE_SPECFS                     0
    #define M_OSXFUSE_ENABLE_TSLOCKING                  1
    #define M_OSXFUSE_ENABLE_UNSUPPORTED                1

    /*
     * KrakenFS: never register the legacy "macfuse" sysctl tree (it would
     * clash with other FUSE implementations).
     */
    #ifndef OSXFUSE_ENABLE_MACFUSE_MODE
        #define OSXFUSE_ENABLE_MACFUSE_MODE             0
    #endif
    #define M_OSXFUSE_ENABLE_XATTR                      1
    #define M_OSXFUSE_ENABLE_DSELECT                    1

    #if VERSION_MAJOR >= 15
        #define M_OSXFUSE_ENABLE_VNODE_NOTIFY           1
    #endif

    #if M_OSXFUSE_ENABLE_UNSUPPORTED
        #define M_OSXFUSE_ENABLE_EXCHANGE               1
        #define M_OSXFUSE_ENABLE_INTERIM_FSNODE_LOCK    1

        /*
         * In Mac OS X 10.5 the file system implementation is responsible for
         * posting kqueue events. Starting with Mac OS X 10.6 the VFS layer
         * takes over the job.
         */
        #if VERSION_MAJOR < 10
            #define M_OSXFUSE_ENABLE_KQUEUE             1
        #endif
    #endif /* M_OSXFUSE_ENABLE_UNSUPPORTED */

    #if M_OSXFUSE_ENABLE_INTERIM_FSNODE_LOCK
        /*
         * Options M_OSXFUSE_ENABLE_BIG_LOCK and M_OSXFUSE_ENABLE_HUGE_LOCK are
         * mutually exclusive.
         */
        #define M_OSXFUSE_ENABLE_HUGE_LOCK              0
        #define M_OSXFUSE_ENABLE_BIG_LOCK               1

        #define M_OSXFUSE_ENABLE_LOCK_LOGGING           0
    #endif /* M_OSXFUSE_ENABLE_INTERIM_FSNODE_LOCK */

#endif /* KERNEL */

/*
 * Availability
 */

// Minimum supported Darwin version
#define OSXFUSE_MIN_DARWIN_VERSION      9 /* Mac OS X 10.5 */

/* Compatible API version */

#define FUSE_ABI_VERSION_MAX            (FUSE_KERNEL_VERSION * 100 + FUSE_KERNEL_MINOR_VERSION)
#define FUSE_ABI_VERSION_MIN            708

/*
 * Paths
 */

#ifndef OSXFUSE_BUNDLE_PREFIX_LITERAL
    #define OSXFUSE_BUNDLE_PREFIX_LITERAL
#endif
#define OSXFUSE_BUNDLE_PREFIX           FUSE_PP_STRINGIFY(OSXFUSE_BUNDLE_PREFIX_LITERAL)

#define OSXFUSE_BUNDLE_PATH             OSXFUSE_BUNDLE_PREFIX "/Library/Filesystems/" OSXFUSE_NAME ".fs"
#define OSXFUSE_RESOURCES_PATH          OSXFUSE_BUNDLE_PATH "/Contents/Resources"
#define OSXFUSE_EXTENSIONS_PATH         OSXFUSE_BUNDLE_PATH "/Contents/Extensions"
#define OSXFUSE_KEXT_NAME               OSXFUSE_DISPLAY_NAME ".kext"
#define OSXFUSE_MOUNT_PROG              OSXFUSE_RESOURCES_PATH "/mount_" OSXFUSE_NAME
#define OSXFUSE_VOLUME_ICON             OSXFUSE_RESOURCES_PATH "/Volume.icns"

/*
 * User Control
 */

#define MACOSX_ADMIN_GROUP_NAME         "admin"
#define FUSE_DEFAULT_ALLOW_OTHER        0

#define OSXFUSE_SYSCTL_TUNABLES_ADMIN   "vfs.generic." OSXFUSE_NAME ".tunables.admin_group"
#define OSXFUSE_SYSCTL_VERSION_NUMBER   "vfs.generic." OSXFUSE_NAME ".version.number"

#if OSXFUSE_ENABLE_MACFUSE_MODE
    #define OSXFUSE_SYSCTL_MACFUSE_MODE "vfs.generic." OSXFUSE_NAME ".control.macfuse_mode"
#endif

/*
 * Device interface
 */

/*
 * This is the prefix of the name of a FUSE device node in devfs. The suffix is
 * the device number. "/dev/osxfuse0" is the first FUSE device by default.
 */
#define OSXFUSE_DEVICE_BASENAME                 OSXFUSE_NAME

/*
 * This is the number of /dev/osxfuse{n} nodes we will create. {n} goes from
 * 0 to (OSXFUSE_NDEVICES - 1).
 */
#define OSXFUSE_NDEVICES                        64

/*
 * File system interface
 */

/*
 * This is the default block size of the virtual storage devices that are
 * implicitly implemented by the FUSE kernel extension. This can be changed
 * on a per-mount basis.
 */
#define FUSE_DEFAULT_BLOCKSIZE                  4096

#define FUSE_MIN_BLOCKSIZE                      128
#define FUSE_MAX_BLOCKSIZE                      MAXBSIZE

/*
 * This is the default I/O size used while accessing the virtual storage
 * devices. It can be changed on a per-mount and per-file basis.
 *
 * Nevertheless, the I/O size must be at least as big as the block size.
 *
 * KrakenFS: PAGE_SIZE is not a compile-time constant on arm64 (it is 16 KiB on
 * Apple silicon), so the limits are given in bytes. The kernel rounds the
 * requested I/O size up to a power of two in [FUSE_MIN_IOSIZE,
 * FUSE_MAX_IOSIZE]. FUSE_MAX_IOSIZE must not exceed the maximum UPL size of
 * the cluster layer (64 MiB, MAX_UPL_SIZE_BYTES).
 */
#define FUSE_DEFAULT_IOSIZE                     (1024 * 1024)        /*  1 MiB */

#define FUSE_MIN_IOSIZE                         (16 * 1024)          /* 16 KiB */
#define FUSE_MAX_IOSIZE                         (16 * 1024 * 1024)   /* 16 MiB */

/* User-Kernel IPC buffer */

#define FUSE_DEFAULT_USERKERNEL_BUFSIZE         FUSE_MAX_IOSIZE
#define FUSE_MIN_USERKERNEL_BUFSIZE             (128 * 1024)
#define FUSE_MAX_USERKERNEL_BUFSIZE             FUSE_MAX_IOSIZE

/* Daemon timeout */

#define FUSE_DEFAULT_DAEMON_TIMEOUT             60  /* s */
#define FUSE_MIN_DAEMON_TIMEOUT                 0   /* s */
#define FUSE_MAX_DAEMON_TIMEOUT                 600 /* s */

#ifdef KERNEL
    /*
     * This is the soft upper limit on the number of "request tickets" FUSE's
     * user-kernel IPC layer can have for a given mount. This can be modified
     * through the vfs.generic.osxfuse.* sysctl interface.
     */
    #define FUSE_DEFAULT_MAX_FREE_TICKETS       1024

    /*
     * KrakenFS: upper bound for the size of an unsolicited notification
     * (FUSE_NOTIFY_*) written by the daemon. The largest supported
     * notification carries a name of at most FUSE_MAXNAMLEN bytes.
     */
    #define FUSE_MAX_NOTIFY_SIZE                4096

    /*
     * KrakenFS: a max_write value announced in the FUSE_INIT reply is only
     * honoured if it is at least this large (0 or garbage means "no limit
     * announced", which is what osxfuse assumed).
     */
    #define FUSE_MIN_MAX_WRITE                  4096

    /*
     * KrakenFS (build 7): the number of asynchronous write-behind WRITEs one
     * mount keeps in flight (each at most max_write, i.e. one cluster I/O
     * buffer). The cluster layer itself lets about 6 buffers of one file be
     * outstanding before the writer waits (cluster_io's vnode_waitforwrites
     * throttle). FUSE_MAX_ASYNC_WRITES caps a value written through sysctl.
     */
    /*
     * KrakenFS (build 8): write-behind is asynchronous only on mounts with the
     * kfs_async_writes option (the daemon opts in), with this many WRITEs in
     * flight; `sysctl -w vfs.generic.krakenfs.tunables.async_writes=0` turns it
     * off on all of them at once. Build 7 used 0 here and a global switch.
     */
    #define FUSE_DEFAULT_ASYNC_WRITES           8
    #define FUSE_MAX_ASYNC_WRITES               64
    #define FUSE_DEFAULT_IOV_PERMANENT_BUFSIZE  (1 << 19)
    #define FUSE_DEFAULT_IOV_CREDIT             16

    #define FUSE_REASONABLE_XATTRSIZE           FUSE_MIN_USERKERNEL_BUFSIZE

    #define FUSE_LINK_MAX                       LINK_MAX
    #define FUSE_UIO_BACKUP_MAX                 8

    #define FUSE_MAXNAMLEN                      255
    /*
     * KrakenFS (build 10): a name component may take up to this many bytes.
     * APFS counts 255 characters, not bytes: a name of 228 Cyrillic letters is
     * 398 bytes of UTF-8. The daemon enforces the character count
     * (store check_name); FUSE_MAXNAMLEN stays what pathconf reports and what a
     * legacy struct dirent holds.
     */
    #define FUSE_KFS_MAXNAMEBYTES               1023

    /*
     * KrakenFS (build 11): complete directories (fuse_node.c). A directory
     * stops being tracked once it holds more than FUSE_KFS_DIRSET_MAXNAMES
     * distinct folded names (its table would exceed 64 KiB); all tables of one
     * mount together stay below FUSE_KFS_DIRSET_BUDGET bytes (a directory that
     * would exceed it is no longer tracked).
     */
    #define FUSE_KFS_DIRSET_MINSLOTS            16
    #define FUSE_KFS_DIRSET_MAXSLOTS            4096
    #define FUSE_KFS_DIRSET_MAXNAMES            (FUSE_KFS_DIRSET_MAXSLOTS / 2)
    #define FUSE_KFS_DIRSET_BUDGET              (32 * 1024 * 1024)
#endif /* KERNEL */

#endif /* _FUSE_PARAM_H_ */
