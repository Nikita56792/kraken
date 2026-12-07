/*
 * mount_krakenfs - mount helper for the KrakenFS kernel extension.
 *
 * Adapted from mount_osxfuse (osxfuse 3.x, support/mount_osxfuse), which is
 *
 *   Copyright (c) 2006-2008 Amit Singh/Google Inc.
 *   Copyright (c) 2011-2016 Benjamin Fleischer
 *   All rights reserved.
 *
 * and distributed under the BSD-style licence reproduced in NOTICE /
 * LICENSE.osxfuse.txt. The option table follows mntopts.h (Copyright (c) 1994
 * The Regents of the University of California).
 *
 * Differences to mount_osxfuse (see CHANGES.md):
 *   - The daemon opens /dev/krakenfsN itself and passes the descriptor to us
 *     (inherited, number given in KRAKENFS_COMMFD, normally 3). We do not open
 *     devices, load kernel extensions, pass descriptors over sockets, post
 *     distributed notifications or show UI.
 *   - Strict option parsing (unknown options are an error) with explicit
 *     range checks.
 *   - The caller must own the mount point (unless the caller is root).
 *
 * Interface:
 *
 *   KRAKENFS_COMMFD=3 mount_krakenfs -o <opt>[,<opt>...] <mountpoint>
 *
 *   mount_krakenfs -n -o <opt>[,<opt>...] <mountpoint>
 *
 *   -n is a dry run: options and the mount point are validated and the
 *   resulting mount arguments are printed; the device descriptor is not
 *   needed and nothing is mounted.
 *
 *   Exit status 0 on success. On failure a message is printed to stderr, the
 *   device is marked dead (FUSEDEVIOCSETDAEMONDEAD, as mount_osxfuse did) if
 *   the descriptor was a valid KrakenFS device, and the exit status is
 *   non-zero (sysexits.h codes).
 *
 * The helper is installed setuid root. Root privileges are only used to
 * create a missing mount point directly below /Volumes (as mount_osxfuse
 * did); mount(2) itself is always performed with the caller's real user and
 * group IDs, so the kernel's own "non-root users may only mount on
 * directories they own" rule applies in addition to our checks.
 */

#include <errno.h>
#include <fcntl.h>
#include <limits.h>
#include <stdarg.h>
#include <stdbool.h>
#include <stdint.h>
#include <stdio.h>
#include <stdlib.h>
#include <string.h>
#include <sys/ioctl.h>
#include <sys/mount.h>
#include <sys/param.h>
#include <sys/stat.h>
#include <sys/sysctl.h>
#include <sys/types.h>
#include <sysexits.h>
#include <unistd.h>

#include <fuse_ioctl.h>
#include <fuse_mount.h>
#include <fuse_param.h>
#include <fuse_version.h>

#define PROGNAME             "mount_" OSXFUSE_NAME
#define COMMFD_ENV           "KRAKENFS_COMMFD"
#define DEVICE_PREFIX        OSXFUSE_DEVICE_BASENAME   /* "krakenfs" */
#define HELPER_MAX_IOSIZE    FUSE_MAX_IOSIZE           /* 16 MiB */
#define HELPER_MIN_IOSIZE    4096
#define KERNEL_MNAMELEN      90                        /* xnu MNAMELEN */

/* Must match the kernel's layout (asserted there as well). */
_Static_assert(sizeof(fuse_mount_args) == 3128, "fuse_mount_args layout");

static int  g_devfd = -1;          /* validated KrakenFS device descriptor */
static bool g_mounted = false;

static void
mark_dead_on_failure(void)
{
    if (g_devfd >= 0 && !g_mounted) {
        uint32_t dummy = 0;
        (void)ioctl(g_devfd, FUSEDEVIOCSETDAEMONDEAD, &dummy);
    }
}

static void __attribute__((noreturn, format(printf, 2, 3)))
die(int status, const char *fmt, ...)
{
    va_list ap;

    fprintf(stderr, PROGNAME ": ");
    va_start(ap, fmt);
    vfprintf(stderr, fmt, ap);
    va_end(ap);
    fputc('\n', stderr);

    exit(status);
}

static void
usage(void)
{
    fprintf(stderr,
        "usage: " COMMFD_ENV "=<fd> " PROGNAME " -o <options> <mountpoint>\n"
        "\n"
        "The descriptor <fd> (normally 3) must be an open, O_RDWR descriptor of\n"
        "/dev/" DEVICE_PREFIX "N inherited from the file system daemon.\n"
        "\n"
        "Options (comma separated, may be given with several -o):\n"
        "  volname=<name>       volume name shown by Finder\n"
        "  fsname=<name>        f_mntfromname (\"device\" column of mount(8))\n"
        "  iosize=<bytes>       maximum I/O size, multiple of 4096, <= 16 MiB\n"
        "                       (the kernel rounds up to a power of two >= 16 KiB)\n"
        "  blocksize=<bytes>    block size, power of two, 512 .. 1 MiB\n"
        "  daemon_timeout=<s>   request timeout in seconds, 0 (none) .. 600\n"
        "  local                mark the volume local (MNT_LOCAL)\n"
        "  default_permissions  let the kernel check permissions from attributes\n"
        "  defer_permissions    defer permission checks to the daemon\n"
        "  noappledouble        refuse ._* and .DS_Store files\n"
        "  noapplexattr         refuse com.apple.* extended attributes\n"
        "  allow_other          allow access by other users\n"
        "  allow_root           allow access by root\n"
        "  allow_recursion      allow mounting on a " OSXFUSE_DISPLAY_NAME " volume\n"
        "  auto_cache           purge cached data when mtime/size change\n"
        "  auto_xattr           handle xattrs in the kernel (._ files)\n"
        "  native_xattr         advertise native extended attribute support\n"
        "  sparse               report allocated size from st_blocks\n"
        "  slow_statfs          do not claim fast statfs\n"
        "  excl_create          only pass O_EXCL for exclusive creates\n"
        "  kfs_neg_cache        answer lookups of names the daemon said are absent in the kernel\n"
        "  kfs_attr_identity    answer mode/owner/flags-only getattrs from the kernel's cache\n"
        "  kfs_async_writes     asynchronous write-behind (tunables.async_writes in flight)\n"
        "  kfs_clone            clonefile(2) through the daemon (FUSE_KFS_CLONEFILE)\n"
        "  kfs_renamex          renamex_np(2) RENAME_SWAP / RENAME_EXCL (FUSE_RENAME2)\n"
        "  kfs_attr_reply       mutations are answered with the attributes they left (build 11)\n"
        "  kfs_complete_dirs    directories made here answer never-created names absent (build 11)\n"
        "  extended_security    enable ACLs\n"
        "  jail_symlinks        prefix absolute symlinks with the mount point\n"
        "  negative_vncache     cache negative lookups\n"
        "  direct_io            bypass the unified buffer cache\n"
        "  fsid=<n>             custom fsid (1 .. 0xFFFFFF)\n"
        "  fssubtype=<n>        file system subtype number\n"
        "  fstypename=<name>    type name suffix (" OSXFUSE_TYPE_NAME_PREFIX "<name>)\n"
        "  nobrowse noattrcache noreadahead noubc novncache nolocalcaches\n"
        "  nosyncwrites nosynconclose\n"
        "  ro rdonly rw noexec nosuid nodev noatime  (standard mount flags)\n"
        "  debug use_ino        accepted for compatibility, ignored\n"
        "\n"
        "  -n                   dry run: validate and print, do not mount\n");
    exit(EX_USAGE);
}

/* ------------------------------------------------------------------------ */
/* Option parsing                                                           */
/* ------------------------------------------------------------------------ */

struct opts {
    uint64_t altflags;
    int      mntflags;
    uint32_t blocksize;
    uint32_t iosize;
    uint32_t daemon_timeout;
    uint32_t fsid;
    uint32_t fssubtype;
    char     fsname[MAXPATHLEN];
    char     volname[MAXPATHLEN];
    char     fstypename[MFSTYPENAMELEN];
    bool     have_fsname;
    bool     have_volname;
    bool     have_fstypename;
};

enum opt_kind {
    OPT_ALTFLAG,        /* sets a FUSE_MOPT_* bit */
    OPT_MNTFLAG_SET,    /* sets an MNT_* flag */
    OPT_MNTFLAG_CLEAR,  /* clears an MNT_* flag */
    OPT_IGNORE,         /* accepted, no effect */
    OPT_VALUE           /* name=value, handled explicitly */
};

struct opt_desc {
    const char   *name;
    enum opt_kind kind;
    uint64_t      flag;
};

static const struct opt_desc option_table[] = {
    /* FUSE options understood by the kernel extension */
    { "allow_other",         OPT_ALTFLAG, FUSE_MOPT_ALLOW_OTHER },
    { "allow_recursion",     OPT_ALTFLAG, FUSE_MOPT_ALLOW_RECURSION },
    { "allow_root",          OPT_ALTFLAG, FUSE_MOPT_ALLOW_ROOT },
    { "auto_cache",          OPT_ALTFLAG, FUSE_MOPT_AUTO_CACHE },
    { "auto_xattr",          OPT_ALTFLAG, FUSE_MOPT_AUTO_XATTR },
    { "default_permissions", OPT_ALTFLAG, FUSE_MOPT_DEFAULT_PERMISSIONS },
    { "defer_permissions",   OPT_ALTFLAG, FUSE_MOPT_DEFER_PERMISSIONS },
    { "direct_io",           OPT_ALTFLAG, FUSE_MOPT_DIRECT_IO },
    { "excl_create",         OPT_ALTFLAG, FUSE_MOPT_EXCL_CREATE },
    { "kfs_neg_cache",       OPT_ALTFLAG, FUSE_MOPT_KFS_NEG_CACHE },
    { "kfs_attr_identity",   OPT_ALTFLAG, FUSE_MOPT_KFS_ATTR_IDENTITY },
    { "kfs_async_writes",    OPT_ALTFLAG, FUSE_MOPT_KFS_ASYNC_WRITES },
    { "kfs_clone",           OPT_ALTFLAG, FUSE_MOPT_KFS_CLONE },
    { "kfs_renamex",         OPT_ALTFLAG, FUSE_MOPT_KFS_RENAMEX },
    { "kfs_attr_reply",      OPT_ALTFLAG, FUSE_MOPT_KFS_ATTR_REPLY },
    { "kfs_complete_dirs",   OPT_ALTFLAG, FUSE_MOPT_KFS_COMPLETE_DIRS },
    { "extended_security",   OPT_ALTFLAG, FUSE_MOPT_EXTENDED_SECURITY },
    { "jail_symlinks",       OPT_ALTFLAG, FUSE_MOPT_JAIL_SYMLINKS },
    { "local",               OPT_ALTFLAG, FUSE_MOPT_LOCALVOL },
    { "native_xattr",        OPT_ALTFLAG, FUSE_MOPT_NATIVE_XATTR },
    { "negative_vncache",    OPT_ALTFLAG, FUSE_MOPT_NEGATIVE_VNCACHE },
    { "slow_statfs",         OPT_ALTFLAG, FUSE_MOPT_SLOW_STATFS },
    { "sparse",              OPT_ALTFLAG, FUSE_MOPT_SPARSE },
    { "noappledouble",       OPT_ALTFLAG, FUSE_MOPT_NO_APPLEDOUBLE },
    { "noapplexattr",        OPT_ALTFLAG, FUSE_MOPT_NO_APPLEXATTR },
    { "noattrcache",         OPT_ALTFLAG, FUSE_MOPT_NO_ATTRCACHE },
    { "nobrowse",            OPT_ALTFLAG, FUSE_MOPT_NO_BROWSE },
    { "nolocalcaches",       OPT_ALTFLAG, FUSE_MOPT_NO_LOCALCACHES },
    { "noreadahead",         OPT_ALTFLAG, FUSE_MOPT_NO_READAHEAD },
    { "nosynconclose",       OPT_ALTFLAG, FUSE_MOPT_NO_SYNCONCLOSE },
    { "nosyncwrites",        OPT_ALTFLAG, FUSE_MOPT_NO_SYNCWRITES },
    { "noubc",               OPT_ALTFLAG, FUSE_MOPT_NO_UBC },
    { "novncache",           OPT_ALTFLAG, FUSE_MOPT_NO_VNCACHE },

    /* Standard mount flags */
    { "ro",                  OPT_MNTFLAG_SET,   MNT_RDONLY },
    { "rdonly",              OPT_MNTFLAG_SET,   MNT_RDONLY },
    { "rw",                  OPT_MNTFLAG_CLEAR, MNT_RDONLY },
    { "noexec",              OPT_MNTFLAG_SET,   MNT_NOEXEC },
    { "nosuid",              OPT_MNTFLAG_SET,   MNT_NOSUID },
    { "nodev",               OPT_MNTFLAG_SET,   MNT_NODEV },
    { "noatime",             OPT_MNTFLAG_SET,   MNT_NOATIME },

    /* User-space (libfuse) options; accepted and ignored */
    { "debug",               OPT_IGNORE, 0 },
    { "use_ino",             OPT_IGNORE, 0 },

    /* name=value options */
    { "blocksize",           OPT_VALUE, FUSE_MOPT_BLOCKSIZE },
    { "daemon_timeout",      OPT_VALUE, FUSE_MOPT_DAEMON_TIMEOUT },
    { "fsid",                OPT_VALUE, FUSE_MOPT_FSID },
    { "fsname",              OPT_VALUE, FUSE_MOPT_FSNAME },
    { "fssubtype",           OPT_VALUE, FUSE_MOPT_FSSUBTYPE },
    { "fstypename",          OPT_VALUE, FUSE_MOPT_FSTYPENAME },
    { "iosize",              OPT_VALUE, FUSE_MOPT_IOSIZE },
    { "volname",             OPT_VALUE, FUSE_MOPT_VOLNAME },
};

static uint64_t
parse_uint(const char *name, const char *value, uint64_t min, uint64_t max)
{
    char *end = NULL;
    unsigned long long v;

    if (value[0] == '\0' || value[0] == '-' || value[0] == '+' ||
        value[0] == ' ') {
        die(EX_USAGE, "invalid value for option '%s': '%s'", name, value);
    }

    errno = 0;
    v = strtoull(value, &end, 0);
    if (errno != 0 || end == value || *end != '\0') {
        die(EX_USAGE, "invalid value for option '%s': '%s'", name, value);
    }
    if (v < min || v > max) {
        die(EX_USAGE, "value for option '%s' out of range (%llu .. %llu): %s",
            name, (unsigned long long)min, (unsigned long long)max, value);
    }

    return (uint64_t)v;
}

static bool
is_power_of_two(uint64_t v)
{
    return v != 0 && (v & (v - 1)) == 0;
}

static void
copy_string_option(const char *name, const char *value, char *dst,
                   size_t dstsize)
{
    size_t len = strlen(value);

    if (len == 0) {
        die(EX_USAGE, "option '%s' needs a non-empty value", name);
    }
    if (len >= dstsize) {
        die(EX_USAGE, "value of option '%s' is too long (max %zu bytes)",
            name, dstsize - 1);
    }
    memcpy(dst, value, len + 1);
}

static void
apply_value_option(struct opts *o, const struct opt_desc *d, const char *value)
{
    uint64_t v;

    switch (d->flag) {
        case FUSE_MOPT_BLOCKSIZE:
            v = parse_uint(d->name, value, 512, FUSE_MAX_BLOCKSIZE);
            if (!is_power_of_two(v)) {
                die(EX_USAGE, "blocksize must be a power of two: %s", value);
            }
            o->blocksize = (uint32_t)v;
            break;

        case FUSE_MOPT_DAEMON_TIMEOUT:
            o->daemon_timeout = (uint32_t)parse_uint(d->name, value,
                                                     FUSE_MIN_DAEMON_TIMEOUT,
                                                     FUSE_MAX_DAEMON_TIMEOUT);
            break;

        case FUSE_MOPT_FSID:
            o->fsid = (uint32_t)parse_uint(d->name, value, 1, FUSE_MINOR_MASK);
            break;

        case FUSE_MOPT_FSNAME:
            /*
             * The kernel copies at most MNAMELEN - 1 bytes to f_mntfromname,
             * with the kernel's MNAMELEN of 90 (user space MNAMELEN is
             * MAXPATHLEN with 64-bit inodes).
             */
            copy_string_option(d->name, value, o->fsname, KERNEL_MNAMELEN);
            o->have_fsname = true;
            break;

        case FUSE_MOPT_FSSUBTYPE:
            o->fssubtype = (uint32_t)parse_uint(d->name, value, 0, INT32_MAX);
            break;

        case FUSE_MOPT_FSTYPENAME:
            copy_string_option(d->name, value, o->fstypename,
                               FUSE_TYPE_NAME_MAXLEN + 1);
            o->have_fstypename = true;
            break;

        case FUSE_MOPT_IOSIZE:
            v = parse_uint(d->name, value, HELPER_MIN_IOSIZE, HELPER_MAX_IOSIZE);
            if (v % 4096 != 0) {
                die(EX_USAGE, "iosize must be a multiple of 4096: %s", value);
            }
            o->iosize = (uint32_t)v;
            break;

        case FUSE_MOPT_VOLNAME:
            copy_string_option(d->name, value, o->volname, sizeof(o->volname));
            o->have_volname = true;
            break;

        default:
            die(EX_SOFTWARE, "internal error: unhandled option '%s'", d->name);
    }

    o->altflags |= d->flag;
}

static void
parse_options(struct opts *o, const char *arg)
{
    char *copy = strdup(arg);
    char *cursor = copy;
    char *token;

    if (!copy) {
        die(EX_OSERR, "out of memory");
    }

    while ((token = strsep(&cursor, ",")) != NULL) {
        const struct opt_desc *d = NULL;
        char *value = strchr(token, '=');
        size_t namelen;
        size_t i;

        if (token[0] == '\0') {
            continue; /* tolerate ",," and trailing commas */
        }

        namelen = value ? (size_t)(value - token) : strlen(token);

        for (i = 0; i < sizeof(option_table) / sizeof(option_table[0]); i++) {
            if (strlen(option_table[i].name) == namelen &&
                strncmp(option_table[i].name, token, namelen) == 0) {
                d = &option_table[i];
                break;
            }
        }

        if (!d) {
            die(EX_USAGE, "unknown option '%s'", token);
        }

        if (d->kind == OPT_VALUE) {
            if (!value) {
                die(EX_USAGE, "option '%s' needs a value (%s=...)", d->name,
                    d->name);
            }
            apply_value_option(o, d, value + 1);
            continue;
        }

        if (value) {
            die(EX_USAGE, "option '%s' does not take a value", d->name);
        }

        switch (d->kind) {
            case OPT_ALTFLAG:
                o->altflags |= d->flag;
                break;
            case OPT_MNTFLAG_SET:
                o->mntflags |= (int)d->flag;
                break;
            case OPT_MNTFLAG_CLEAR:
                o->mntflags &= ~(int)d->flag;
                break;
            case OPT_IGNORE:
            case OPT_VALUE:
                break;
        }
    }

    free(copy);
}

/* Consistency checks inherited from mount_osxfuse. */
static void
check_option_combinations(struct opts *o)
{
    if (o->altflags & FUSE_MOPT_NO_LOCALCACHES) {
        o->altflags |= FUSE_MOPT_NO_ATTRCACHE;
        o->altflags |= FUSE_MOPT_NO_READAHEAD;
        o->altflags |= FUSE_MOPT_NO_UBC;
        o->altflags |= FUSE_MOPT_NO_VNCACHE;
    }

    if ((o->altflags & FUSE_MOPT_NEGATIVE_VNCACHE) &&
        (o->altflags & FUSE_MOPT_NO_VNCACHE)) {
        die(EX_USAGE, "'negative_vncache' can't be used with 'novncache'");
    }

    if ((o->altflags & FUSE_MOPT_NO_SYNCWRITES) &&
        (o->altflags & (FUSE_MOPT_NO_UBC | FUSE_MOPT_NO_READAHEAD))) {
        die(EX_USAGE, "disabling local caching can't be used with "
            "'nosyncwrites'");
    }

    if ((o->altflags & FUSE_MOPT_NO_SYNCONCLOSE) &&
        !(o->altflags & FUSE_MOPT_NO_SYNCWRITES)) {
        die(EX_USAGE, "the 'nosynconclose' option requires 'nosyncwrites'");
    }

    if ((o->altflags & FUSE_MOPT_DEFAULT_PERMISSIONS) &&
        (o->altflags & FUSE_MOPT_DEFER_PERMISSIONS)) {
        die(EX_USAGE, "'default_permissions' can't be used with "
            "'defer_permissions'");
    }

    if ((o->altflags & FUSE_MOPT_AUTO_XATTR) &&
        (o->altflags & FUSE_MOPT_NATIVE_XATTR)) {
        die(EX_USAGE, "'auto_xattr' can't be used with 'native_xattr'");
    }

    if ((o->altflags & FUSE_MOPT_ALLOW_ROOT) &&
        (o->altflags & FUSE_MOPT_ALLOW_OTHER)) {
        die(EX_USAGE, "'allow_root' can't be used with 'allow_other'");
    }

    if (o->iosize < o->blocksize) {
        die(EX_USAGE, "iosize (%u) must not be smaller than blocksize (%u)",
            o->iosize, o->blocksize);
    }
}

/* ------------------------------------------------------------------------ */
/* Device descriptor                                                        */
/* ------------------------------------------------------------------------ */

static int
validate_device_fd(dev_t *rdev_out)
{
    const char *env = getenv(COMMFD_ENV);
    char *end = NULL;
    long fd;
    int fl;
    struct stat sb;
    char devname_buf[64];
    const char *suffix;
    long unit;

    if (!env || env[0] == '\0') {
        die(EX_USAGE, COMMFD_ENV " is not set (the daemon must pass the "
            "/dev/" DEVICE_PREFIX "N descriptor, normally fd 3)");
    }

    errno = 0;
    fd = strtol(env, &end, 10);
    if (errno != 0 || end == env || *end != '\0' || fd < 0 || fd > INT_MAX) {
        die(EX_USAGE, "invalid " COMMFD_ENV " value '%s'", env);
    }

    fl = fcntl((int)fd, F_GETFL);
    if (fl == -1) {
        die(EX_USAGE, COMMFD_ENV "=%ld: descriptor is not open: %s", fd,
            strerror(errno));
    }
    if ((fl & O_ACCMODE) != O_RDWR) {
        die(EX_USAGE, COMMFD_ENV "=%ld: descriptor must be open O_RDWR", fd);
    }

    if (fstat((int)fd, &sb) == -1) {
        die(EX_OSERR, "fstat of descriptor %ld failed: %s", fd,
            strerror(errno));
    }
    if (!S_ISCHR(sb.st_mode)) {
        die(EX_USAGE, COMMFD_ENV "=%ld is not a character device", fd);
    }

    if (devname_r(sb.st_rdev, S_IFCHR, devname_buf,
                  (int)sizeof(devname_buf)) == NULL) {
        die(EX_USAGE, COMMFD_ENV "=%ld: cannot determine device name", fd);
    }
    if (strncmp(devname_buf, DEVICE_PREFIX, strlen(DEVICE_PREFIX)) != 0) {
        die(EX_USAGE, COMMFD_ENV "=%ld refers to /dev/%s, not /dev/"
            DEVICE_PREFIX "N", fd, devname_buf);
    }
    suffix = devname_buf + strlen(DEVICE_PREFIX);
    errno = 0;
    unit = strtol(suffix, &end, 10);
    if (errno != 0 || end == suffix || *end != '\0' || unit < 0 ||
        unit >= OSXFUSE_NDEVICES) {
        die(EX_USAGE, "invalid " OSXFUSE_DISPLAY_NAME " device /dev/%s",
            devname_buf);
    }

    *rdev_out = sb.st_rdev;
    return (int)fd;
}

static void
check_kext_loaded(void)
{
    struct vfsconf vfc;
    char version[64] = { 0 };
    size_t version_len = sizeof(version) - 1;

    if (getvfsbyname(OSXFUSE_NAME, &vfc) != 0) {
        die(EX_UNAVAILABLE, "the " OSXFUSE_DISPLAY_NAME " kernel extension "
            "is not loaded (no '" OSXFUSE_NAME "' file system type)");
    }

    if (sysctlbyname(OSXFUSE_SYSCTL_VERSION_NUMBER, version, &version_len,
                     NULL, 0) != 0) {
        die(EX_UNAVAILABLE, "cannot query " OSXFUSE_SYSCTL_VERSION_NUMBER
            ": %s", strerror(errno));
    }
    if (strcmp(version, OSXFUSE_VERSION) != 0) {
        /* The mount ABI is identical across 1.x; only warn. */
        fprintf(stderr, PROGNAME ": warning: kernel extension version %s, "
                "helper version %s\n", version, OSXFUSE_VERSION);
    }
}

/* ------------------------------------------------------------------------ */
/* Mount point                                                              */
/* ------------------------------------------------------------------------ */

static void
resolve_mountpoint(const char *arg, char resolved[MAXPATHLEN], uid_t ruid,
                   gid_t rgid, bool dry_run)
{
    struct stat sb;

    if (realpath(arg, resolved) != NULL) {
        goto check;
    }

    if (errno != ENOENT) {
        die(EX_USAGE, "%s: %s", arg, strerror(errno));
    }

    if (dry_run) {
        die(EX_USAGE, "%s: mount point does not exist", arg);
    }

    /*
     * mount_osxfuse behaviour: a missing mount point directly below /Volumes
     * (which is root-owned) is created as root and handed to the caller.
     * Nothing else is ever created.
     */
    {
        char tmp[MAXPATHLEN];
        const char *name;

        if (strlcpy(tmp, arg, sizeof(tmp)) >= sizeof(tmp)) {
            die(EX_USAGE, "mount point path too long");
        }
        if (strncmp(tmp, "/Volumes/", 9) != 0) {
            die(EX_USAGE, "%s: mount point does not exist", arg);
        }
        name = tmp + 9;
        if (name[0] == '\0' || strchr(name, '/') != NULL ||
            strcmp(name, ".") == 0 || strcmp(name, "..") == 0) {
            die(EX_USAGE, "%s: mount point does not exist", arg);
        }

        if (seteuid(0) != 0 || setegid(0) != 0) {
            die(EX_NOPERM, "cannot create %s: " PROGNAME " is not installed "
                "setuid root", arg);
        }
        if (mkdir(tmp, 0755) != 0) {
            int e = errno;
            (void)setegid(rgid);
            (void)seteuid(ruid);
            die(EX_CANTCREAT, "%s: %s", tmp, strerror(e));
        }
        if (chown(tmp, ruid, rgid) != 0) {
            int e = errno;
            (void)rmdir(tmp);
            (void)setegid(rgid);
            (void)seteuid(ruid);
            die(EX_OSERR, "chown %s: %s", tmp, strerror(e));
        }
        if (setegid(rgid) != 0 || seteuid(ruid) != 0) {
            die(EX_OSERR, "cannot drop privileges");
        }

        if (realpath(tmp, resolved) == NULL) {
            die(EX_OSERR, "%s: %s", tmp, strerror(errno));
        }
    }

check:
    if (stat(resolved, &sb) != 0) {
        die(EX_USAGE, "%s: %s", resolved, strerror(errno));
    }
    if (!S_ISDIR(sb.st_mode)) {
        die(EX_USAGE, "%s: not a directory", resolved);
    }
    if (ruid != 0 && sb.st_uid != ruid) {
        die(EX_NOPERM, "%s: mount point is owned by uid %u, caller is uid %u "
            "(the caller must own the mount point)", resolved,
            (unsigned)sb.st_uid, (unsigned)ruid);
    }
}

static void
check_mountpoint_fs(const char *mntpath, uint64_t altflags)
{
    struct statfs sfs;

    if (statfs(mntpath, &sfs) != 0) {
        die(EX_OSFILE, "cannot stat the mount point %s: %s", mntpath,
            strerror(errno));
    }

    if (strcmp(sfs.f_mntonname, mntpath) == 0) {
        die(EX_USAGE, "%s is already a mount point (unmount it first)",
            mntpath);
    }

    if (strcmp(sfs.f_fstypename, OSXFUSE_NAME) == 0 ||
        strncmp(sfs.f_fstypename, OSXFUSE_TYPE_NAME_PREFIX,
                strlen(OSXFUSE_TYPE_NAME_PREFIX)) == 0) {
        if (!(altflags & FUSE_MOPT_ALLOW_RECURSION)) {
            die(EX_USAGE, "mount point %s is itself on a "
                OSXFUSE_DISPLAY_NAME " volume", mntpath);
        }
    }
}

/* ------------------------------------------------------------------------ */

int
main(int argc, char **argv)
{
    uid_t ruid = getuid();
    gid_t rgid = getgid();
    struct opts o;
    fuse_mount_args args;
    dev_t rdev = 0;
    char mntpath[MAXPATHLEN];
    uint32_t drandom = 0;
    int unit;
    int c;

    /*
     * Run with the caller's identity; the saved set-user-ID (root) is only
     * used in resolve_mountpoint() to create /Volumes/<name>.
     */
    if (setegid(rgid) != 0 || seteuid(ruid) != 0) {
        die(EX_OSERR, "cannot drop privileges");
    }

    memset(&o, 0, sizeof(o));
    o.blocksize      = FUSE_DEFAULT_BLOCKSIZE;
    o.iosize         = FUSE_DEFAULT_IOSIZE;
    o.daemon_timeout = FUSE_DEFAULT_DAEMON_TIMEOUT;
    o.mntflags       = MNT_NOSUID | MNT_NODEV;

    bool dry_run = false;

    while ((c = getopt(argc, argv, "hno:qv")) != -1) {
        switch (c) {
            case 'n':
                dry_run = true;
                break;
            case 'o':
                parse_options(&o, optarg);
                break;
            case 'q':
                /* mount_osxfuse compatibility ("quiet"); nothing to silence */
                break;
            case 'v':
                fprintf(stderr, PROGNAME " %s\n", OSXFUSE_VERSION);
                exit(EX_OK);
            case 'h':
            default:
                usage();
        }
    }
    argc -= optind;
    argv += optind;

    if (argc != 1) {
        usage();
    }

    check_option_combinations(&o);

    if (dry_run) {
        resolve_mountpoint(argv[0], mntpath, ruid, rgid, true);
        check_mountpoint_fs(mntpath, o.altflags);
        printf("mntpath=%s\n", mntpath);
        printf("fsname=%s\n", o.have_fsname ? o.fsname : "(default: "
               OSXFUSE_NAME "@" DEVICE_PREFIX "N)");
        printf("volname=%s\n", o.have_volname ? o.volname : "(default: "
               OSXFUSE_DISPLAY_NAME " Volume N)");
        if (o.have_fstypename) {
            printf("fstypename=%s%s\n", OSXFUSE_TYPE_NAME_PREFIX, o.fstypename);
        } else {
            printf("fstypename=%s\n", OSXFUSE_NAME);
        }
        printf("altflags=0x%016llx\n", (unsigned long long)o.altflags);
        printf("mntflags=0x%08x\n", (unsigned)o.mntflags);
        printf("blocksize=%u\n", o.blocksize);
        printf("iosize=%u\n", o.iosize);
        printf("daemon_timeout=%u\n", o.daemon_timeout);
        printf("fsid=%u fssubtype=%u\n", o.fsid, o.fssubtype);
        printf("local=%s default_permissions=%s noappledouble=%s "
               "allow_other=%s\n",
               (o.altflags & FUSE_MOPT_LOCALVOL) ? "yes" : "no",
               (o.altflags & FUSE_MOPT_DEFAULT_PERMISSIONS) ? "yes" : "no",
               (o.altflags & FUSE_MOPT_NO_APPLEDOUBLE) ? "yes" : "no",
               (o.altflags & FUSE_MOPT_ALLOW_OTHER) ? "yes" : "no");
        return EX_OK;
    }

    /* The descriptor first: from here on failures mark the session dead. */
    g_devfd = validate_device_fd(&rdev);
    atexit(mark_dead_on_failure);

    unit = (int)minor(rdev);

    check_kext_loaded();

    resolve_mountpoint(argv[0], mntpath, ruid, rgid, false);
    check_mountpoint_fs(mntpath, o.altflags);

    if (ioctl(g_devfd, FUSEDEVIOCGETRANDOM, &drandom) != 0) {
        die(EX_UNAVAILABLE, "failed to negotiate with /dev/" DEVICE_PREFIX
            "%d: %s", unit, strerror(errno));
    }

    memset(&args, 0, sizeof(args));
    if (strlcpy(args.mntpath, mntpath, sizeof(args.mntpath)) >=
        sizeof(args.mntpath)) {
        die(EX_USAGE, "mount point path too long");
    }
    if (o.have_fsname) {
        (void)strlcpy(args.fsname, o.fsname, sizeof(args.fsname));
    } else {
        (void)snprintf(args.fsname, sizeof(args.fsname),
                       OSXFUSE_NAME "@" DEVICE_PREFIX "%d", unit);
    }
    if (o.have_fstypename) {
        (void)strlcpy(args.fstypename, o.fstypename, sizeof(args.fstypename));
    }
    if (o.have_volname) {
        (void)strlcpy(args.volname, o.volname, sizeof(args.volname));
    } else {
        (void)snprintf(args.volname, sizeof(args.volname),
                       OSXFUSE_DISPLAY_NAME " Volume %d", unit);
    }
    args.altflags       = o.altflags;
    args.blocksize      = o.blocksize;
    args.daemon_timeout = o.daemon_timeout;
    args.fsid           = o.fsid;
    args.fssubtype      = o.fssubtype;
    args.iosize         = o.iosize;
    args.random         = drandom;
    args.rdev           = (uint32_t)rdev;

    /*
     * Drop all privileges for good before mount(2).
     *
     * KrakenFS (independent review): setuid()/setgid() only replace the
     * saved set-user-ID when called with euid 0; we are running with
     * euid == ruid here, so the original sequence left the saved ID at 0.
     * Regain root first (fails harmlessly if not installed setuid root),
     * then drop real, effective and saved IDs, and verify that root cannot
     * be regained.
     */
    (void)seteuid(0);
    if (setgid(rgid) != 0 || setuid(ruid) != 0) {
        die(EX_OSERR, "cannot drop privileges");
    }
    if (ruid != 0 && (geteuid() == 0 || getuid() == 0 || getegid() != rgid ||
                      seteuid(0) == 0)) {
        die(EX_OSERR, "privileges were not dropped");
    }

    if (mount(OSXFUSE_NAME, mntpath, o.mntflags, &args) != 0) {
        die(EX_OSERR, "failed to mount %s on /dev/" DEVICE_PREFIX "%d: %s",
            mntpath, unit, strerror(errno));
    }

    g_mounted = true;
    return EX_OK;
}
