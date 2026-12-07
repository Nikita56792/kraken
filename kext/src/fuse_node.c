/*
 * Copyright (c) 2006-2008 Amit Singh/Google Inc.
 * Copyright (c) 2010 Tuxera Inc.
 * Copyright (c) 2011-2017 Benjamin Fleischer
 * All rights reserved.
 */

#include "fuse_node.h"

#include "fuse_internal.h"
#include "fuse_ipc.h"
#include "fuse_locking.h"

#include <fuse_mount.h> /* KrakenFS (build 11): FUSE_MOPT_KFS_COMPLETE_DIRS */

#if M_OSXFUSE_ENABLE_BIG_LOCK
#  include "fuse_biglock_vnops.h"
#endif

#include <stdbool.h>

void
FSNodeScrub(struct fuse_vnode_data *fvdat)
{
    lck_mtx_free(fvdat->createlock, fuse_lock_group);
    lck_mtx_free(fvdat->getattr_lock, fuse_lock_group);
#if M_OSXFUSE_ENABLE_TSLOCKING
    lck_rw_free(fvdat->nodelock, fuse_lock_group);
    lck_rw_free(fvdat->truncatelock, fuse_lock_group);
#endif
}

errno_t
FSNodeGetOrCreateFileVNodeByID(vnode_t              *vnPtr,
                               uint32_t              flags,
                               struct fuse_abi_data *feo,
                               mount_t               mp,
                               vnode_t               dvp,
                               vfs_context_t         context,
                               uint32_t             *oflags)
{
    int   err;

    vnode_t  vn    = NULLVP;
    HNodeRef hn    = NULL;

    struct fuse_vnode_data *fvdat   = NULL;
    struct fuse_data       *mntdata = NULL;
    fuse_device_t           dummy_device;

    struct fuse_abi_data fa;

    enum vtype vtyp;

    fuse_abi_data_init(&fa, feo->fad_version, fuse_entry_out_get_attr(feo));

    vtyp = IFTOVT(fuse_attr_get_mode(&fa));

    if ((vtyp >= VBAD) || (vtyp == VNON)) {
        return EINVAL;
    }

    int      markroot   = (flags & FN_IS_ROOT) ? 1 : 0;
    uint64_t size       = (flags & FN_IS_ROOT) ? 0 : fuse_attr_get_size(&fa);
    uint32_t rdev       = (flags & FN_IS_ROOT) ? 0 : fuse_attr_get_rdev(&fa);
    uint64_t generation = fuse_entry_out_get_generation(feo);

    mntdata = fuse_get_mpdata(mp);
    dummy_device = mntdata->fdev;

    err = HNodeLookupCreatingIfNecessary(dummy_device, fuse_entry_out_get_nodeid(feo),
                                         0 /* fork index */, &hn, &vn);
    if ((err == 0) && (vn == NULL)) {

        struct vnode_fsparam params;

        fvdat = (struct fuse_vnode_data *)FSNodeGenericFromHNode(hn);

        if (!fvdat->fInitialised) {

            fvdat->fInitialised = true;

            /* self */
            fvdat->vp           = NULLVP; /* hold on */
            fvdat->nodeid       = fuse_entry_out_get_nodeid(feo);
            fvdat->generation   = generation;

            /* parent */
            fvdat->parentvp     = dvp;
            if (dvp) {
                fvdat->parent_nodeid = VTOI(dvp);
            } else {
                fvdat->parent_nodeid = 0;
            }

            /* I/O */
            {
                int k;
                for (k = 0; k < FUFH_MAXTYPE; k++) {
                    FUFH_USE_RESET(&(fvdat->fufh[k]));
                }
            }

            /* flags */
            fvdat->flag         = flags;
            fvdat->c_flag       = 0;
            fvdat->werror       = 0;

            /* meta */

            /*
             * KrakenFS: absolute uptime deadline (was a raw, truncated
             * relative value that was never used).
             */
            fuse_valid_to_deadline(&fvdat->entry_valid,
                                   fuse_entry_out_get_entry_valid(feo),
                                   fuse_entry_out_get_entry_valid_nsec(feo));

            /* XXX: truncation */
            fvdat->attr_valid.tv_sec   = 0;

            fvdat->attr_valid.tv_nsec  = 0;

            /* XXX: truncation */
            fvdat->modify_time.tv_sec  = (time_t)fuse_attr_get_mtime(&fa);

            fvdat->modify_time.tv_nsec = fuse_attr_get_mtimensec(&fa);

            fvdat->filesize            = size;
            fvdat->nlookup             = 0;
            fvdat->vtype               = vtyp;
            fvdat->absent_xattrs       = 0;
            fvdat->xattr_gen           = 0;
            bzero(&fvdat->xattr_valid, sizeof(fvdat->xattr_valid));

            /* locking */
            fvdat->createlock = lck_mtx_alloc_init(fuse_lock_group,
                                                   fuse_lock_attr);
            fvdat->creator = current_thread();
            fvdat->getattr_lock = lck_mtx_alloc_init(fuse_lock_group,
                                                     fuse_lock_attr);
#if M_OSXFUSE_ENABLE_TSLOCKING
            fvdat->nodelock = lck_rw_alloc_init(fuse_lock_group,
                                                fuse_lock_attr);
            fvdat->nodelockowner = NULL;
            fvdat->truncatelock  = lck_rw_alloc_init(fuse_lock_group,
                                                     fuse_lock_attr);
#endif
        }

        if (err == 0) {
            params.vnfs_mp     = mp;
            params.vnfs_vtype  = vtyp;
            params.vnfs_str    = NULL;
            params.vnfs_dvp    = dvp; /* NULLVP for the root vnode */
            params.vnfs_fsnode = hn;

#if M_OSXFUSE_ENABLE_SPECFS
            if ((vtyp == VBLK) || (vtyp == VCHR)) {
                params.vnfs_vops = fuse_spec_operations;
                params.vnfs_rdev = (dev_t)rdev;
#else
            if (0) {
#endif
#if M_OSXFUSE_ENABLE_FIFOFS
            } else if (vtyp == VFIFO) {
                params.vnfs_vops = fuse_fifo_operations;
                params.vnfs_rdev = 0;
                (void)rdev;
#else
            } else if (0) {
#endif
            } else {
                params.vnfs_vops = fuse_vnode_operations;
                params.vnfs_rdev = 0;
                (void)rdev;
            }

            params.vnfs_marksystem = 0;
            params.vnfs_cnp        = NULL;
            params.vnfs_flags      = VNFS_NOCACHE | VNFS_CANTCACHE;
            params.vnfs_filesize   = size;
            params.vnfs_markroot   = markroot;

#if M_OSXFUSE_ENABLE_BIG_LOCK
            fuse_biglock_unlock(mntdata->biglock);
#endif
            err = vnode_create(VNCREATE_FLAVOR, (uint32_t)sizeof(params),
                               &params, &vn);
#if M_OSXFUSE_ENABLE_BIG_LOCK
            fuse_biglock_lock(mntdata->biglock);
#endif
        }

        if (err == 0) {
            if (markroot) {
                fvdat->parentvp = vn;
            } else {
                fvdat->parentvp = dvp;
            }
            if (oflags) {
                *oflags |= MAKEENTRY;
            }

            /* Need VT_OSXFUSE from xnu */
            vnode_settag(vn, VT_OTHER);

            cache_attrs(vn, fuse_entry_out, feo);

            HNodeAttachVNodeSucceeded(hn, 0 /* forkIndex */, vn);
            FUSE_OSAddAtomic(1, (SInt32 *)&fuse_vnodes_current);
        } else {
            if (HNodeAttachVNodeFailed(hn, 0 /* forkIndex */)) {
                FSNodeScrub(fvdat);
                HNodeScrubDone(hn);
            }
        }
    }

    if (err == 0) {
        if (vnode_vtype(vn) != vtyp) {
            IOLog("krakenfs: vnode changed type behind us (old=%d, new=%d)\n",
                  vnode_vtype(vn), vtyp);
#if M_OSXFUSE_ENABLE_BIG_LOCK
            fuse_biglock_unlock(mntdata->biglock);
#endif
            fuse_internal_vnode_disappear(vn, context, REVOKE_SOFT);
            vnode_put(vn);
#if M_OSXFUSE_ENABLE_BIG_LOCK
            fuse_biglock_lock(mntdata->biglock);
#endif
            err = EIO;
        } else if (VTOFUD(vn)->generation != generation) {
            IOLog("krakenfs: vnode changed generation\n");
#if M_OSXFUSE_ENABLE_BIG_LOCK
            fuse_biglock_unlock(mntdata->biglock);
#endif
            fuse_internal_vnode_disappear(vn, context, REVOKE_SOFT);
            vnode_put(vn);
#if M_OSXFUSE_ENABLE_BIG_LOCK
            fuse_biglock_lock(mntdata->biglock);
#endif
            err = ESTALE;
        }
    }

    if (err == 0) {
        *vnPtr = vn;
    }

    /* assert((err == 0) == (*vnPtr != NULL); */

    return err;
}

int
fuse_vget_i(vnode_t              *vpp,
            uint32_t              flags,
            struct fuse_abi_data *feo,
            struct componentname *cnp,
            vnode_t               dvp,
            mount_t               mp,
            vfs_context_t         context)
{
    int err = 0;

    if (!feo || !feo->fad_data) {
        return EINVAL;
    }

    err = FSNodeGetOrCreateFileVNodeByID(vpp,
                                         flags & ~(FN_KFS_NEWDIR | FN_KFS_NEWNODE),
                                         feo, mp, dvp, context, NULL);
    if (err) {
        return err;
    }

    /*
     * KrakenFS (build 11): the vnode of a directory FUSE_MKDIR just made
     * (a new node: nobody looked it up yet, nlookup is still 0) is complete
     * -- before the name cache entry below makes it reachable.
     */
    if ((flags & FN_KFS_NEWDIR) && VTOFUD(*vpp)->nlookup == 0) {
        fuse_dir_make_complete(*vpp);
    }

    /*
     * KrakenFS (build 12): initialize provenance and hot-xattr negative cache
     * on a brand-new node (nlookup == 0) BEFORE fuse_vncache_enter() drops the
     * biglock and exposes the vnode to concurrent lookup/setxattr callers.
     * FSNodeGetOrCreateFileVNodeByID() already populated attr_valid via
     * cache_attrs().
     */
    if ((flags & FN_KFS_NEWNODE) && VTOFUD(*vpp)->nlookup == 0) {
        struct fuse_vnode_data *fvdat = VTOFUD(*vpp);

        fvdat->prov_gen++;
        fvdat->prov_state = 1;
        if (!fuse_isnoattrcache(*vpp) &&
            (fvdat->attr_valid.tv_sec != 0 || fvdat->attr_valid.tv_nsec != 0)) {
            fvdat->xattr_gen++;
            fvdat->absent_xattrs = KFS_XATTR_ALL_HOT;
            fvdat->xattr_valid = fvdat->attr_valid;
        }
    }

    /*
     * KrakenFS: honour the entry timeout of the reply.
     *
     * - The deadline is refreshed on every reply (it used to be set once,
     *   when the node was created, and never looked at).
     * - A zero timeout means "do not cache": the name is not entered into
     *   the VFS name cache, so every lookup of it reaches the daemon.
     * - A non-zero timeout is checked in fuse_vnop_lookup() when the name
     *   cache is consulted from there. Note that xnu's name-cache fast path
     *   (cache_lookup_path) can still resolve a cached name without calling
     *   VNOP_LOOKUP until the entry is purged (rename, unlink,
     *   FUSE_NOTIFY_INVAL_ENTRY, FUSE_NOTIFY_DELETE, vnode recycling).
     */
    {
        uint64_t ev_sec = fuse_entry_out_get_entry_valid(feo);
        uint32_t ev_nsec = fuse_entry_out_get_entry_valid_nsec(feo);

        fuse_valid_to_deadline(&VTOFUD(*vpp)->entry_valid, ev_sec, ev_nsec);

        if (!fuse_isnovncache_mp(mp) && (cnp->cn_flags & MAKEENTRY) &&
            !fuse_valid_is_zero(ev_sec, ev_nsec)) {
            fuse_vncache_enter(dvp, *vpp, cnp);
        }
    }

/* found: */

    VTOFUD(*vpp)->nlookup++;

    return 0;
}

void
fuse_vncache_enter(vnode_t dvp, vnode_t vp, struct componentname *cnp)
{
#if FUSE_TRACE_VNCACHE
    IOLog("krakenfs: cache enter dvp=%p, vp=%p, %s\n", dvp, vp, cnp->cn_nameptr);
#endif

#if M_OSXFUSE_ENABLE_BIG_LOCK
    struct fuse_data *data = fuse_get_mpdata(vnode_mount(dvp));
    bool biglock_locked = fuse_biglock_have_lock(data->biglock);

    if (biglock_locked) {
        fuse_biglock_unlock(data->biglock);
    }
#endif /* M_OSXFUSE_ENABLE_BIG_LOCK */
    cache_enter(dvp, vp, cnp);
#if M_OSXFUSE_ENABLE_BIG_LOCK
    if (biglock_locked) {
        fuse_biglock_lock(data->biglock);
    }
#endif
}

void
fuse_vncache_purge(vnode_t vp)
{
#if FUSE_TRACE_VNCACHE
    IOLog("krakenfs: cache purge vp=%p\n", vp);
#endif

#if M_OSXFUSE_ENABLE_BIG_LOCK
    struct fuse_data *data = fuse_get_mpdata(vnode_mount(vp));
    bool biglock_locked = fuse_biglock_have_lock(data->biglock);

    if (biglock_locked) {
        fuse_biglock_unlock(data->biglock);
    }
#endif /* M_OSXFUSE_ENABLE_BIG_LOCK */
    cache_purge(vp);
#if M_OSXFUSE_ENABLE_BIG_LOCK
    if (biglock_locked) {
        fuse_biglock_lock(data->biglock);
    }
#endif
}

int
fuse_vncache_lookup(vnode_t dvp, vnode_t *vpp, struct componentname *cnp)
{
#if M_OSXFUSE_ENABLE_BIG_LOCK
    /*
     * Make sure that biglock is actually held by the thread calling us before
     * trying to unlock it. fuse_vncache_lookup is called by notification
     * handlers that do not hold biglock. Trying to unlock it in this case would
     * result in a kernel panic.
     */

    struct fuse_data *data = fuse_get_mpdata(vnode_mount(dvp));
    bool biglock_locked = fuse_biglock_have_lock(data->biglock);

    if (biglock_locked) {
        fuse_biglock_unlock(data->biglock);
    }
#endif /* M_OSXFUSE_ENABLE_BIG_LOCK */
    int ret = cache_lookup(dvp, vpp, cnp);
#if M_OSXFUSE_ENABLE_BIG_LOCK
    if (biglock_locked) {
        fuse_biglock_lock(data->biglock);
    }
#endif

#if FUSE_TRACE_VNCACHE
    IOLog("krakenfs: cache lookup ret=%d, dvp=%p, *vpp=%p, %s\n",
          ret, dvp, *vpp, cnp->cn_nameptr);
#endif
    return ret;
}

/*
 * KrakenFS (build 8): XNU negative name-cache entries are entered only with the
 * negative_vncache mount option (fuse_vnop_lookup). XNU's name cache compares
 * names byte for byte while this volume is case- and normalization-insensitive,
 * so after ANY name is created in a directory every negative entry of that
 * directory has to go ("foo" must not stay absent after "FOO" was created) --
 * the rule HFS+/APFS follow on case-insensitive volumes. Without the option no
 * such entries exist and the (O(entries in dvp)) purge is skipped.
 */
void
fuse_vncache_purge_negatives(vnode_t dvp)
{
    if (!fuse_isnegativevncache_mp(vnode_mount(dvp))) {
        return;
    }
#if M_OSXFUSE_ENABLE_BIG_LOCK
    struct fuse_data *data = fuse_get_mpdata(vnode_mount(dvp));
    bool biglock_locked = (data != NULL && fuse_biglock_have_lock(data->biglock));

    if (biglock_locked) {
        fuse_biglock_unlock(data->biglock);
    }
#endif /* M_OSXFUSE_ENABLE_BIG_LOCK */
    cache_purge_negatives(dvp);
#if M_OSXFUSE_ENABLE_BIG_LOCK
    if (biglock_locked) {
        fuse_biglock_lock(data->biglock);
    }
#endif
}

/*
 * KrakenFS (build 8): the kext's own negative name cache.
 *
 * Remembers names the daemon answered ENOENT for, as (directory node id, exact
 * name), so that a later lookup of exactly that name -- a plain lookup, or the
 * lookup that precedes a create or a rename onto that name -- is answered
 * without a round trip. XNU negative entries cannot do this here: they are
 * compared byte for byte, so every creation in a directory has to drop all of
 * them (see fuse_vncache_purge_negatives), and XNU's cache_lookup() discards a
 * negative entry for CREATE/RENAME lookups anyway.
 *
 * Exactness. The store resolves a name as the exact stored spelling, else the
 * spelling that folds to the same key (meta.rs fold_name: ASCII names ->
 * ASCII lower case; UTF-8 -> NFD, lower case, NFD). An ENOENT answer for N in D
 * therefore means: no spelling folding like N exists in D. That stays true
 * until a name folding like N is created in D, which on a mounted volume
 * happens only through this kext -- FUSE_CREATE / MKNOD / MKDIR / SYMLINK /
 * LINK / RENAME onto D -- (the daemon changes the namespace only before it
 * mounts; a FUSE_NOTIFY_INVAL_ENTRY/DELETE drops the directory, see
 * fuse_notify.c). Every such request calls fuse_negcache_created() after its
 * answer, whatever the answer (a failed request may still have created the
 * name), which removes:
 *   - for an ASCII name: the one slot the name's case variants share (slots
 *     are indexed by the ASCII-lower-cased name, only pure-ASCII names are
 *     stored, and two ASCII names fold alike iff they are equal ignoring
 *     ASCII case);
 *   - for a name with any byte >= 0x80: every entry of D (such a name can
 *     fold like an ASCII one, e.g. KELVIN SIGN + "ey" -> "key").
 * Entries are not added after unlink/rename-away: in a directory that holds
 * case variants of one key (written case-sensitively, FOLD_VARIANTS) another
 * spelling inherits the key, so the removed name may still resolve.
 *
 * Races. A lookup reads the generation of the name's slot (and the table's)
 * before it sends FUSE_LOOKUP and enters the name only if they are unchanged:
 * fuse_negcache_created() bumps the slot's generation (every name folding like
 * the looked-up one lives in that slot), forget_dir the table's; an entry that
 * raced in before the creation finished is removed by that creation's
 * invalidation, which comes after its answer.
 *
 * Bounded: a direct-mapped table per mount, names of at most
 * FUSE_NEGCACHE_NAMEMAX bytes; an entry is simply overwritten by a newer one
 * in the same slot. Used only on mounts with the kfs_neg_cache option (the
 * daemon opts in); disabled on all of them by vfs.generic.krakenfs.tunables.neg_cache=0
 * (lookups and inserts stop; invalidation always runs, so re-enabling is safe)
 * and on novncache mounts.
 */

#define FUSE_NEGCACHE_SLOTS   1024 /* power of two */
#define FUSE_NEGCACHE_NAMEMAX 54

struct fuse_negcache_slot {
    uint64_t dir;                          /* 0: empty (node ids start at 1) */
    uint8_t  len;
    char     name[FUSE_NEGCACHE_NAMEMAX];
    uint8_t  pad;
};

struct fuse_negcache {
    lck_mtx_t                *mtx;
    uint32_t                  gen;                       /* bumped by forget_dir */
    uint32_t                  sgen[FUSE_NEGCACHE_SLOTS]; /* bumped by created() */
    struct fuse_negcache_slot slot[FUSE_NEGCACHE_SLOTS];
};

static inline char
fuse_negcache_lower(char c)
{
    return (c >= 'A' && c <= 'Z') ? (char)(c - 'A' + 'a') : c;
}

static inline bool
fuse_negcache_ascii(const char *name, size_t len)
{
    for (size_t i = 0; i < len; i++) {
        if ((unsigned char)name[i] >= 0x80) {
            return false;
        }
    }
    return true;
}

/* FNV-1a over the directory id and the ASCII-lower-cased name. */
static inline uint32_t
fuse_negcache_index(uint64_t dir, const char *name, size_t len)
{
    uint64_t h = 1469598103934665603ULL;

    for (int i = 0; i < 8; i++) {
        h ^= (uint8_t)(dir >> (8 * i));
        h *= 1099511628211ULL;
    }
    for (size_t i = 0; i < len; i++) {
        h ^= (uint8_t)fuse_negcache_lower(name[i]);
        h *= 1099511628211ULL;
    }
    return (uint32_t)(h ^ (h >> 32)) & (FUSE_NEGCACHE_SLOTS - 1);
}

struct fuse_negcache *
fuse_negcache_alloc(void)
{
    struct fuse_negcache *nc;

    /* No cache (every lookup asks the daemon) rather than a panic. */
    nc = (struct fuse_negcache *)FUSE_OSMalloc_canfail(sizeof(*nc), fuse_malloc_tag);
    if (nc == NULL) {
        return NULL;
    }
    bzero(nc, sizeof(*nc));
    nc->mtx = lck_mtx_alloc_init(fuse_lock_group, fuse_lock_attr);
    if (nc->mtx == NULL) {
        FUSE_OSFree(nc, sizeof(*nc), fuse_malloc_tag);
        return NULL;
    }
    return nc;
}

void
fuse_negcache_free(struct fuse_negcache *nc)
{
    if (nc == NULL) {
        return;
    }
    lck_mtx_free(nc->mtx, fuse_lock_group);
    FUSE_OSFree(nc, sizeof(*nc), fuse_malloc_tag);
}

/* May this name be looked up in / entered into the cache on this mount? */
bool
fuse_negcache_usable(mount_t mp, const char *name, size_t len)
{
    struct fuse_data *data = fuse_get_mpdata(mp);

    return fuse_negcache_enabled && data != NULL && data->negcache != NULL &&
           (data->dataflags & FSESS_KFS_NEG_CACHE) && !fuse_isnovncache_mp(mp) && len > 0 &&
           len <= FUSE_NEGCACHE_NAMEMAX && fuse_negcache_ascii(name, len);
}

/* The generation a later fuse_negcache_enter() of this name must still find. */
uint64_t
fuse_negcache_gen(struct fuse_data *data, uint64_t dir, const char *name,
                  size_t len)
{
    struct fuse_negcache *nc = data->negcache;
    uint32_t idx;
    uint64_t gen;

    if (nc == NULL) {
        return 0;
    }
    idx = fuse_negcache_index(dir, name, len);
    lck_mtx_lock(nc->mtx);
    gen = ((uint64_t)nc->gen << 32) | nc->sgen[idx];
    lck_mtx_unlock(nc->mtx);
    return gen;
}

/* True if the daemon said `name` is absent from `dir` and nothing folding like it was created since. */
bool
fuse_negcache_absent(struct fuse_data *data, uint64_t dir, const char *name,
                     size_t len)
{
    struct fuse_negcache *nc = data->negcache;
    struct fuse_negcache_slot *s;
    bool hit;

    if (nc == NULL || dir == 0 || len == 0 || len > FUSE_NEGCACHE_NAMEMAX) {
        return false;
    }
    s = &nc->slot[fuse_negcache_index(dir, name, len)];
    lck_mtx_lock(nc->mtx);
    hit = (s->dir == dir && s->len == len && memcmp(s->name, name, len) == 0);
    lck_mtx_unlock(nc->mtx);
    if (hit) {
        FUSE_OSAddAtomic(1, (SInt32 *)&fuse_negcache_hits);
    }
    return hit;
}

/* The daemon answered ENOENT for `name` in `dir`; `gen` was read before the request was sent. */
void
fuse_negcache_enter(struct fuse_data *data, uint64_t dir, const char *name,
                    size_t len, uint64_t gen)
{
    struct fuse_negcache *nc = data->negcache;
    struct fuse_negcache_slot *s;
    uint32_t idx;

    if (nc == NULL || dir == 0 || len == 0 || len > FUSE_NEGCACHE_NAMEMAX ||
        !fuse_negcache_ascii(name, len)) {
        return;
    }
    idx = fuse_negcache_index(dir, name, len);
    s = &nc->slot[idx];
    lck_mtx_lock(nc->mtx);
    if ((((uint64_t)nc->gen << 32) | nc->sgen[idx]) == gen) {
        s->dir = dir;
        s->len = (uint8_t)len;
        memcpy(s->name, name, len);
    }
    lck_mtx_unlock(nc->mtx);
}

/*
 * A request that creates `name` in `dir` has been answered (successfully or
 * not): forget every absent name that may fold like it.
 */
void
fuse_negcache_created(struct fuse_data *data, uint64_t dir, const char *name,
                      size_t len)
{
    struct fuse_negcache *nc = data->negcache;

    if (nc == NULL) {
        return;
    }
    if (len > 0 && fuse_negcache_ascii(name, len)) {
        uint32_t idx = fuse_negcache_index(dir, name, len);
        struct fuse_negcache_slot *s = &nc->slot[idx];

        lck_mtx_lock(nc->mtx);
        nc->sgen[idx]++;
        if (s->dir == dir && s->len == len) {
            bool same = true;
            for (size_t i = 0; i < len; i++) {
                if (fuse_negcache_lower(s->name[i]) != fuse_negcache_lower(name[i])) {
                    same = false;
                    break;
                }
            }
            if (same) {
                s->dir = 0;
            }
        }
        lck_mtx_unlock(nc->mtx);
    } else {
        fuse_negcache_forget_dir(data, dir);
    }
}

/* Forget every absent name of `dir` (and end in-flight inserts). */
void
fuse_negcache_forget_dir(struct fuse_data *data, uint64_t dir)
{
    struct fuse_negcache *nc = data->negcache;

    if (nc == NULL) {
        return;
    }
    lck_mtx_lock(nc->mtx);
    nc->gen++;
    for (int i = 0; i < FUSE_NEGCACHE_SLOTS; i++) {
        if (nc->slot[i].dir == dir) {
            nc->slot[i].dir = 0;
        }
    }
    lck_mtx_unlock(nc->mtx);
}

/*
 * KrakenFS (build 11): complete directories.
 *
 * A directory this kext made with FUSE_MKDIR started empty. From then on every
 * name that can come to exist in it is created by a request of this kext
 * through the directory's vnode -- FUSE_CREATE / MKNOD / MKDIR / SYMLINK /
 * LINK / RENAME(2) onto it / KFS_CLONEFILE -- (the daemon changes the namespace
 * only before it mounts, in its own orphan directory in the root, inside a
 * directory it is cloning, or by removing names; a FUSE_NOTIFY_* from the
 * daemon ends all of this for the mount, see dirs_off). The kext therefore
 * counts, per such directory, the folded key of every name it asks the daemon
 * to create there, BEFORE the request is sent, whatever the answer; and it
 * uncounts a key only AFTER the daemon confirmed that an entry with that key
 * left the directory (UNLINK/RMDIR answered 0; RENAME away answered with the
 * attributes of kfs_attr_reply, which the daemon sends only when the source
 * entry really left its directory -- not for a rename between two names of
 * one node, which POSIX makes a no-op). So at every moment, for every key K:
 *     count(K) >= number of entries of the directory whose name folds to K,
 * and a lookup of a name whose key has count 0 is answered ENOENT (or
 * EJUSTRETURN for the last component of a create/rename) exactly as the
 * daemon would answer it. The store folds names (meta.rs fold_name): a pure
 * ASCII name to its ASCII lower case, anything else by NFD/lower case/NFD,
 * and resolves a name by exact spelling, else by folded key -- so only
 * pure-ASCII names can be decided here: any name with a byte >= 0x80
 * created in the directory makes it incomplete (a non-ASCII name can fold
 * like an ASCII one, KELVIN SIGN + "ey" -> "key"), and lookups of such names
 * always go to the daemon.
 *
 * Keys are 64-bit FNV-1a hashes of the ASCII-lower-cased name (0 is mapped to
 * 1): two different names sharing a hash only make a key look present (the
 * daemon is asked), never absent. Counts saturate at UINT32_MAX and are then
 * never decremented. The table is open-addressed with linear probing; keys
 * that dropped to 0 stay as tombstones until the table is rebuilt on growth.
 *
 * Concurrency: every access runs with the mount's biglock held, in code that
 * does not drop it, so each count/uncount/lookup is atomic with respect to
 * the others. A creation is counted before its request can reach the daemon
 * and a removal is uncounted after the daemon's answer, so a lookup racing
 * with either is answered by the daemon or sees a count that is at least the
 * truth (lookup and create/mkdir/mknod/symlink/clonefile/rename hold the
 * directory's node lock as well; link and rmdir do not, which the counting
 * rule does not need).
 *
 * Lifetime: the state lives in the directory's vnode data and dies with the
 * vnode (reclaim); a later vnode for the same directory starts incomplete.
 * Anything unexpected -- a table that cannot grow (FUSE_KFS_DIRSET_MAXNAMES,
 * the per-mount budget, allocation failure), a removal of an uncounted key --
 * makes the directory incomplete for good, which only costs round trips.
 */

struct fuse_dirset_slot {
    uint64_t hash;  /* 0: empty */
    uint32_t count; /* entries that may have this key; 0: tombstone */
    uint32_t pad;
};

struct fuse_dirset {
    uint32_t nslots; /* power of two */
    uint32_t used;   /* slots with hash != 0 (tombstones included) */
    uint32_t live;   /* slots with count != 0 */
    uint32_t pad;
    struct fuse_dirset_slot slot[];
};

static inline size_t
fuse_dirset_size(uint32_t nslots)
{
    return sizeof(struct fuse_dirset) + (size_t)nslots * sizeof(struct fuse_dirset_slot);
}

static bool
fuse_dir_enabled(vnode_t vp)
{
    struct fuse_data *data = fuse_get_mpdata(vnode_mount(vp));

    return data != NULL && (data->mountaltflags & FUSE_MOPT_KFS_COMPLETE_DIRS) &&
           !data->dirs_off && !fuse_isnovncache_mp(vnode_mount(vp));
}

static uint64_t
fuse_dir_key(const char *name, size_t len)
{
    uint64_t h = 1469598103934665603ULL;

    for (size_t i = 0; i < len; i++) {
        h ^= (uint8_t)fuse_negcache_lower(name[i]);
        h *= 1099511628211ULL;
    }
    return h ? h : 1;
}

/* The slot holding `key`, or the empty slot where it would go. */
static struct fuse_dirset_slot *
fuse_dirset_find(struct fuse_dirset *ds, uint64_t key)
{
    uint32_t mask = ds->nslots - 1;
    uint32_t i = (uint32_t)(key ^ (key >> 32)) & mask;

    for (;;) {
        struct fuse_dirset_slot *s = &ds->slot[i];
        if (s->hash == key || s->hash == 0) {
            return s;
        }
        i = (i + 1) & mask;
    }
}

/* Drops the tracking of a directory for good (it is no longer complete). */
void
fuse_dir_forget(vnode_t vp)
{
    struct fuse_vnode_data *fvdat = VTOFUD(vp);
    struct fuse_data *data = fuse_get_mpdata(vnode_mount(vp));

    if (fvdat == NULL) {
        return;
    }
    fvdat->dir_complete = false;
    if (fvdat->dirset != NULL) {
        size_t size = fuse_dirset_size(fvdat->dirset->nslots);
        FUSE_OSFree(fvdat->dirset, size, fuse_malloc_tag);
        fvdat->dirset = NULL;
        if (data != NULL) {
            data->dirset_bytes -= size;
        }
        FUSE_OSAddAtomic(-(SInt32)size, (SInt32 *)&fuse_dirset_bytes_current);
    }
}

/* A directory this kext just made with FUSE_MKDIR (answered 0): it is empty. */
void
fuse_dir_make_complete(vnode_t vp)
{
    struct fuse_vnode_data *fvdat = VTOFUD(vp);

    if (fvdat == NULL || !vnode_isdir(vp) || !fuse_complete_dirs_enabled ||
        !fuse_dir_enabled(vp) || fvdat->dir_complete || fvdat->dirset != NULL) {
        return;
    }
    fvdat->dir_complete = true;
}

/* Rebuilds the table with `nslots` slots, dropping tombstones. */
static bool
fuse_dirset_resize(vnode_t vp, uint32_t nslots)
{
    struct fuse_vnode_data *fvdat = VTOFUD(vp);
    struct fuse_data *data = fuse_get_mpdata(vnode_mount(vp));
    struct fuse_dirset *old = fvdat->dirset;
    struct fuse_dirset *ds;
    size_t size = fuse_dirset_size(nslots);
    size_t oldsize = old ? fuse_dirset_size(old->nslots) : 0;

    if (nslots > FUSE_KFS_DIRSET_MAXSLOTS ||
        data->dirset_bytes - oldsize + size > FUSE_KFS_DIRSET_BUDGET) {
        return false;
    }
    ds = (struct fuse_dirset *)FUSE_OSMalloc_canfail(size, fuse_malloc_tag);
    if (ds == NULL) {
        return false;
    }
    bzero(ds, size);
    ds->nslots = nslots;
    if (old != NULL) {
        for (uint32_t i = 0; i < old->nslots; i++) {
            struct fuse_dirset_slot *s = &old->slot[i];
            if (s->hash != 0 && s->count != 0) {
                struct fuse_dirset_slot *t = fuse_dirset_find(ds, s->hash);
                *t = *s;
                ds->used++;
                ds->live++;
            }
        }
        FUSE_OSFree(old, oldsize, fuse_malloc_tag);
    }
    fvdat->dirset = ds;
    data->dirset_bytes = data->dirset_bytes - oldsize + size;
    FUSE_OSAddAtomic((SInt32)size - (SInt32)oldsize, (SInt32 *)&fuse_dirset_bytes_current);
    return true;
}

/*
 * A request that may create `name` in directory vp is about to be sent: count
 * its key (see above). Called before the request is queued.
 */
void
fuse_dir_created(vnode_t vp, const char *name, size_t len)
{
    struct fuse_vnode_data *fvdat = VTOFUD(vp);
    struct fuse_dirset_slot *s;
    uint64_t key;

    if (fvdat == NULL || !fvdat->dir_complete) {
        return;
    }
    if (len == 0 || !fuse_negcache_ascii(name, len) || !fuse_dir_enabled(vp)) {
        fuse_dir_forget(vp);
        return;
    }
    key = fuse_dir_key(name, len);
    if (fvdat->dirset == NULL &&
        !fuse_dirset_resize(vp, FUSE_KFS_DIRSET_MINSLOTS)) {
        fuse_dir_forget(vp);
        return;
    }
    s = fuse_dirset_find(fvdat->dirset, key);
    if (s->hash == key) {
        if (s->count == 0) {
            fvdat->dirset->live++;
        }
        if (s->count != UINT32_MAX) {
            s->count++;
        }
        return;
    }
    /*
     * A new key: keep the table at most half full (tombstones included).
     * Rebuild at twice the size, or at the same size when at most a quarter
     * of the slots are live (dropping the tombstones is enough).
     */
    if ((fvdat->dirset->used + 1) * 2 > fvdat->dirset->nslots) {
        uint32_t n = fvdat->dirset->nslots;
        if ((fvdat->dirset->live + 1) * 4 > n) {
            n *= 2;
        }
        if (!fuse_dirset_resize(vp, n)) {
            fuse_dir_forget(vp);
            return;
        }
        s = fuse_dirset_find(fvdat->dirset, key);
    }
    s->hash = key;
    s->count = 1;
    fvdat->dirset->used++;
    fvdat->dirset->live++;
}

/*
 * The daemon confirmed that an entry named like `name` left directory vp
 * (UNLINK/RMDIR answered 0, a RENAME away answered with attributes).
 */
void
fuse_dir_removed(vnode_t vp, const char *name, size_t len)
{
    struct fuse_vnode_data *fvdat = VTOFUD(vp);
    struct fuse_dirset_slot *s;

    if (fvdat == NULL || !fvdat->dir_complete) {
        return;
    }
    if (len == 0 || !fuse_negcache_ascii(name, len) || fvdat->dirset == NULL) {
        /* Cannot be: every entry of a complete directory was counted. */
        fuse_dir_forget(vp);
        return;
    }
    s = fuse_dirset_find(fvdat->dirset, fuse_dir_key(name, len));
    if (s->hash == 0 || s->count == 0) {
        fuse_dir_forget(vp);
        return;
    }
    if (s->count != UINT32_MAX) {
        s->count--;
        if (s->count == 0) {
            fvdat->dirset->live--;
        }
    }
}

/*
 * True if `name` cannot exist in directory vp: vp is complete and no name
 * folding like it was created there (or every one of them was removed).
 */
bool
fuse_dir_absent(vnode_t vp, const char *name, size_t len)
{
    struct fuse_vnode_data *fvdat = VTOFUD(vp);
    bool absent;

    if (fvdat == NULL || !fvdat->dir_complete || !fuse_complete_dirs_enabled ||
        len == 0 || len > FUSE_MAXNAMLEN || !fuse_negcache_ascii(name, len) ||
        !fuse_dir_enabled(vp)) {
        return false;
    }
    if (fvdat->dirset == NULL) {
        absent = true;
    } else {
        struct fuse_dirset_slot *s = fuse_dirset_find(fvdat->dirset, fuse_dir_key(name, len));
        absent = (s->hash == 0 || s->count == 0);
    }
    if (absent) {
        FUSE_OSAddAtomic(1, (SInt32 *)&fuse_dir_absent_hits);
    }
    return absent;
}
