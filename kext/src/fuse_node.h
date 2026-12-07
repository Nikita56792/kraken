/*
 * Copyright (c) 2006-2008 Amit Singh/Google Inc.
 * Copyright (c) 2011-2018 Benjamin Fleischer
 * All rights reserved.
 */

#ifndef _FUSE_NODE_H_
#define _FUSE_NODE_H_

#include "fuse.h"

#include "fuse_file.h"
#include "fuse_knote.h"
#include "fuse_nodehash.h"

#include <stdbool.h>

extern errno_t (**fuse_vnode_operations)(void *);

#if M_OSXFUSE_ENABLE_FIFOFS
extern errno_t (**fuse_fifo_operations)(void *);
#endif /* M_OSXFUSE_ENABLE_FIFOFS */

#if M_OSXFUSE_ENABLE_SPECFS
extern errno_t (**fuse_spec_operations)(void *);
#endif /* M_OSXFUSE_ENABLE_SPECFS */

enum {
    kFSNodeMagic    = 'FUSE',
    kFSNodeBadMagic = 'FU**',
    kHNodeMagic     = 'HNOD',
};

#define FN_CREATING          0x00000001
#define FN_DIRECT_IO         0x00000002
#define FN_IS_ROOT           0x00000004
#define FN_REVOKED           0x00000008
#define FN_GETATTR           0x00000010
#define FN_NO_AUTO_NOTIFY    0x00000020
/* KrakenFS (build 11): fuse_vget_i() of the node a FUSE_MKDIR just made (never stored in flag). */
#define FN_KFS_NEWDIR        0x00000040
/* KrakenFS (build 12): fuse_vget_i() of a brand-new node with no xattrs (never stored in flag). */
#define FN_KFS_NEWNODE       0x00000080

/*
 * KrakenFS (build 12): per-vnode negative cache bitmask for hot macOS xattrs
 * that return ENOATTR on >99% of lookups (com.apple.macl, FinderInfo,
 * quarantine, ResourceFork, decmpfs). Cleared on setxattr, removexattr,
 * fuse_invalidate_attr(), and reclaim. Protected by the mount's biglock.
 */
#define KFS_XATTR_BIT_MACL          (1U << 0)
#define KFS_XATTR_BIT_FINDERINFO    (1U << 1)
#define KFS_XATTR_BIT_QUARANTINE    (1U << 2)
#define KFS_XATTR_BIT_RESOURCEFORK  (1U << 3)
#define KFS_XATTR_BIT_DECMPFS       (1U << 4)
#define KFS_XATTR_ALL_HOT           (KFS_XATTR_BIT_MACL | \
                                     KFS_XATTR_BIT_FINDERINFO | \
                                     KFS_XATTR_BIT_QUARANTINE | \
                                     KFS_XATTR_BIT_RESOURCEFORK | \
                                     KFS_XATTR_BIT_DECMPFS)

#define C_NEED_RVNODE_PUT    0x000000001
#define C_NEED_DVNODE_PUT    0x000000002
#define C_ZFWANTSYNC         0x000000004
#define C_FROMSYNC           0x000000008
#define C_MODIFIED           0x000000010
#define C_NOEXISTS           0x000000020
#define C_DELETED            0x000000040
#define C_HARDLINK           0x000000080
#define C_FORCEUPDATE        0x000000100
#define C_HASXATTRS          0x000000200
#define C_NEED_DATA_SETSIZE  0x000001000
#define C_NEED_RSRC_SETSIZE  0x000002000
#define C_CREATING           0x000004000
#define C_ACCESS_NOOP        0x000008000
#define C_TOUCH_ACCTIME      0x000010000
#define C_TOUCH_CHGTIME      0x000020000
#define C_TOUCH_MODTIME      0x000040000
#define C_XTIMES_VALID       0x000080000

struct fuse_vnode_data {

    bool       fInitialised;

    /** self **/
    vnode_t    vp;
    uint64_t   nodeid;
    uint64_t   generation;

    /** parent **/
    vnode_t    parentvp;
    uint64_t   parent_nodeid;

    /** I/O **/
    struct     fuse_filehandle fufh[FUFH_MAXTYPE];

    /** flags **/
    uint32_t   flag;
    uint32_t   c_flag;

    /** meta **/
    struct timespec   modify_time;
    struct timespec   entry_valid;
    struct timespec   attr_valid;
    /*
     * KrakenFS (build 8): deadline up to which the IDENTITY part of
     * cached_attr is exact: type, mode, uid, gid, flags, rdev, iosize, fileid
     * (plus fsid/linkid and the kext-kept gen/parentid). Set together with
     * attr_valid from every attribute reply; kept when an operation of this
     * kext changes only times/size/nlink (fuse_invalidate_attr_times). See
     * CHANGES.md "Build 8" and fuse_vnop_getattr().
     */
    struct timespec   attr_valid_id;
    /*
     * KrakenFS (build 11): change counter of the node's attributes in the
     * daemon. attr_gen is incremented (atomically; the write-behind completion
     * runs without the biglock) whenever a request that may have changed the
     * node in the daemon has completed -- every fuse_invalidate_attr*(), every
     * answered WRITE -- and by a request that caches its own reply's
     * attributes (fuse_attr_gen_claim). attr_fill_gen is the value the cached
     * attributes belong to: they are used only while attr_gen still has that
     * value (fuse_attr_cache_current). A reply is thereby never cached over a
     * change that completed after the request was sent. See CHANGES.md
     * "Build 11".
     */
    uint64_t          attr_gen;
    uint64_t          attr_fill_gen;
    /*
     * KrakenFS (build 11): "complete directory" (fuse_node.c): this directory
     * was made by this kext's FUSE_MKDIR (it started empty) and every name
     * created in it since is counted in dirset (NULL = no name yet). A lookup
     * of a pure-ASCII name whose folded key has no count is absent without
     * asking the daemon. Protected by the biglock.
     */
    bool              dir_complete;
    struct fuse_dirset *dirset;
    struct vnode_attr cached_attr;
    off_t             filesize;
    uint64_t          nlookup;
    enum vtype        vtype;

    /*
     * KrakenFS: the first write-back error (a failed or short FUSE_WRITE at
     * page-out / write-behind, e.g. ENOSPC in the store) since it was last
     * reported. With nosyncwrites write() only fills the UBC, so the error
     * would otherwise be lost; fsync()/close() report and clear it, as the NFS
     * client does with n_error. Set with OSCompareAndSwap from page-out
     * threads; read-and-cleared the same way.
     */
    volatile UInt32   werror;
    /* KrakenFS: set when a write-back failed: pages it left dirty are no longer tracked by the
     * cluster layer, so the next fsync / writable close pushes them again with ubc_msync. */
    volatile UInt32   wretry;

    /*
     * KrakenFS (build 7): asynchronous write-behind WRITEs of this vnode that
     * are reserved (possibly waiting for a slot) or in flight. Protected by
     * fuse_data.async_mtx. Decremented only after the buffer was completed
     * (buf_biodone), as the completion's last access to this structure, so a
     * thread that saw it reach 0 under async_mtx may free the node
     * (reclaim) or release the file handle the WRITEs used (FUSE_RELEASE).
     * See fuse_async_write_drain().
     */
    uint32_t          async_writes;

    /* KrakenFS: com.apple.provenance, cached — the kernel reads it ~4.6 times per new file, each
     * a round trip to the daemon. Every change goes through this kext (set/removexattr), which
     * keeps it current; prov_gen tells a GETXATTR answer that raced with a change not to cache.
     * prov_state: 0 unknown, 1 absent, 2 prov_val[0..prov_len). */
    UInt32            prov_state;
    UInt32            prov_gen;
    UInt32            prov_len;
    char              prov_val[32];

    /* KrakenFS (build 12): per-vnode negative cache for hot macOS xattrs (bounded by attr_valid). */
    uint16_t          absent_xattrs;
    uint16_t          absent_xattrs_pad;
    uint32_t          xattr_gen;
    struct timespec   xattr_valid;

    /** locking **/

    lck_mtx_t *createlock;
    void      *creator;

    lck_mtx_t *getattr_lock;
    void      *getattr_thread;

#if M_OSXFUSE_ENABLE_TSLOCKING
    /*
     * The nodelock must be held when data in the FUSE node is accessed or
     * modified. Typically, we would take this lock at the beginning of a
     * vnop and drop it at the end of the vnop.
     */
    lck_rw_t  *nodelock;
    void      *nodelockowner;

    /*
     * The truncatelock guards against the EOF changing on us (that is, a
     * file resize) unexpectedly.
     */
    lck_rw_t  *truncatelock;
#endif

    /** miscellaneous **/

#if M_OSXFUSE_ENABLE_KQUEUE
    struct klist c_knotes;
#endif /* M_OSXFUSE_ENABLE_KQUEUE */
};
typedef struct fuse_vnode_data * fusenode_t;

#define VTOFUD(vp) \
    ((struct fuse_vnode_data *)FSNodeGenericFromHNode(vnode_fsnode(vp)))
#define VTOI(vp)    (VTOFUD(vp)->nodeid)
#define VTOVA(vp)   (&(VTOFUD(vp)->cached_attr))
#define VTOILLU(vp) ((uint64_t)(VTOFUD(vp) ? VTOI(vp) : 0))

#define FUSE_NULL_ID 0

/*
 * KrakenFS (build 11): the attribute change counter (see attr_gen above).
 * 64-bit, naturally aligned: plain atomic loads and read-modify-writes.
 */
FUSE_INLINE
uint64_t
fuse_attr_gen_get(struct fuse_vnode_data *fvd)
{
    return __atomic_load_n(&fvd->attr_gen, __ATOMIC_ACQUIRE);
}

/* A change of this node in the daemon has completed. */
FUSE_INLINE
void
fuse_attr_gen_bump(struct fuse_vnode_data *fvd)
{
    (void)__atomic_add_fetch(&fvd->attr_gen, 1, __ATOMIC_SEQ_CST);
}

/*
 * A request that changed this node was sent when attr_gen was `gen` and its
 * answer is being processed: count this change, and return true iff no other
 * change completed meanwhile (the answer's attributes are then current).
 */
FUSE_INLINE
bool
fuse_attr_gen_claim(struct fuse_vnode_data *fvd, uint64_t gen)
{
    uint64_t expected = gen;

    if (__atomic_compare_exchange_n(&fvd->attr_gen, &expected, gen + 1, false,
                                    __ATOMIC_SEQ_CST, __ATOMIC_SEQ_CST)) {
        return true;
    }
    fuse_attr_gen_bump(fvd);
    return false;
}

/* The cached attributes belong to the node's current change count. */
FUSE_INLINE
bool
fuse_attr_cache_current(struct fuse_vnode_data *fvd)
{
    return fvd->attr_fill_gen == fuse_attr_gen_get(fvd);
}

FUSE_INLINE
void
fuse_invalidate_attr(vnode_t vp)
{
    struct fuse_vnode_data *fvd = VTOFUD(vp);

    if (fvd) {
        fvd->flag |= FN_NO_AUTO_NOTIFY;

        bzero(&fvd->attr_valid, sizeof(struct timespec));
        bzero(&fvd->attr_valid_id, sizeof(struct timespec));
        fvd->c_flag &= ~C_XTIMES_VALID;
        fvd->absent_xattrs = 0;
        fvd->xattr_gen++;
        bzero(&fvd->xattr_valid, sizeof(struct timespec));
        fuse_attr_gen_bump(fvd); /* KrakenFS (build 11) */
    }
}

/*
 * KrakenFS (build 8): after an operation of this kext that the daemon answers
 * by changing only times, size, blocks or the link count of vp -- a name
 * created/removed/renamed in directory vp, an xattr set/removed on vp, vp
 * renamed or unlinked, a write or a close of vp -- the full attribute cache is
 * invalidated as before, but the identity attributes (attr_valid_id) stay
 * valid: the daemon changes mode/uid/gid/flags only in SETATTR, whose reply
 * this kext caches, and type/fileid/rdev/iosize never.
 */
FUSE_INLINE
void
fuse_invalidate_attr_times(vnode_t vp)
{
    struct fuse_vnode_data *fvd = VTOFUD(vp);

    if (fvd) {
        fvd->flag |= FN_NO_AUTO_NOTIFY;

        bzero(&fvd->attr_valid, sizeof(struct timespec));
        fvd->c_flag &= ~C_XTIMES_VALID;
        fuse_attr_gen_bump(fvd); /* KrakenFS (build 11) */
    }
}

void fuse_vnode_init(vnode_t vp, struct fuse_vnode_data *fvdat,
                     uint64_t nodeid, enum vtype vtyp, uint64_t parentid);
void fuse_vnode_ditch(vnode_t vp, vfs_context_t context);
void fuse_vnode_teardown(vnode_t vp, vfs_context_t context, enum vtype vtyp);

errno_t
FSNodeGetOrCreateFileVNodeByID(vnode_t              *vpp,
                               uint32_t              flags,
                               struct fuse_abi_data *feo,
                               mount_t               mp,
                               vnode_t               dvp,
                               vfs_context_t         context,
                               uint32_t             *oflags);

void FSNodeScrub(struct fuse_vnode_data *fvdat);

int
fuse_vget_i(vnode_t              *vpp,
            uint32_t              flags,
            struct fuse_abi_data *feo,
            struct componentname *cnp,
            vnode_t               dvp,
            mount_t               mp,
            vfs_context_t         context);

/* Name cache wrappers */

void
fuse_vncache_enter(vnode_t dvp, vnode_t vp, struct componentname *cnp);

void
fuse_vncache_purge(vnode_t vp);

int
fuse_vncache_lookup(vnode_t dvp, vnode_t *vpp, struct componentname *cnp);

/* KrakenFS (build 8): XNU negative entries are used only with negative_vncache. */
void
fuse_vncache_purge_negatives(vnode_t dvp);

/*
 * KrakenFS (build 8): the kext's own negative name cache ("absent names").
 * See fuse_node.c. `dir` is the directory's node id.
 */
struct fuse_data;
struct fuse_negcache;

struct fuse_negcache *fuse_negcache_alloc(void);
void     fuse_negcache_free(struct fuse_negcache *nc);
bool     fuse_negcache_usable(mount_t mp, const char *name, size_t len);
uint64_t fuse_negcache_gen(struct fuse_data *data, uint64_t dir,
                           const char *name, size_t len);
bool     fuse_negcache_absent(struct fuse_data *data, uint64_t dir,
                              const char *name, size_t len);
void     fuse_negcache_enter(struct fuse_data *data, uint64_t dir,
                             const char *name, size_t len, uint64_t gen);
void     fuse_negcache_created(struct fuse_data *data, uint64_t dir,
                               const char *name, size_t len);
void     fuse_negcache_forget_dir(struct fuse_data *data, uint64_t dir);

/*
 * KrakenFS (build 11): complete directories (see fuse_node.c). All called with
 * the biglock held; `vp` is the directory.
 */
struct fuse_dirset;

void     fuse_dir_make_complete(vnode_t vp);
bool     fuse_dir_absent(vnode_t vp, const char *name, size_t len);
void     fuse_dir_created(vnode_t vp, const char *name, size_t len);
void     fuse_dir_removed(vnode_t vp, const char *name, size_t len);
void     fuse_dir_forget(vnode_t vp);

#endif /* _FUSE_NODE_H_ */
