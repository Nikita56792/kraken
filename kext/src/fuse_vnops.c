/*
 * Copyright (c) 2006-2008 Amit Singh/Google Inc.
 * Copyright (c) 2010 Tuxera Inc.
 * Copyright (c) 2011-2012 Anatol Pomozov
 * Copyright (c) 2011-2018 Benjamin Fleischer
 * All rights reserved.
 */

#include "fuse_vnops.h"

#include "fuse_file.h"
#include "fuse_internal.h"
#include "fuse_ipc.h"
#include "fuse_knote.h"
#include "fuse_node.h"
#include "fuse_nodehash.h"

#if M_OSXFUSE_ENABLE_BIG_LOCK
#  include "fuse_biglock_vnops.h"
#endif

#include <fuse_ioctl.h>
#include <fuse_mount.h> /* KrakenFS (build 10): FUSE_MOPT_KFS_CLONE / _RENAMEX */

#include <sys/namei.h>

/*
    struct vnop_access_args {
        struct vnodeop_desc *a_desc;
        vnode_t              a_vp;
        int                  a_action;
        vfs_context_t        a_context;
    };
*/
/*
 * KrakenFS (build 12): map hot macOS xattrs (99%+ ENOATTR) to a bit in
 * fvdat->absent_xattrs. Fast prefix + 1-byte switch avoids repeated strcmp.
 * Note: brand-new nodes (CREATE+O_EXCL, MKDIR, MKNOD, SYMLINK) initialize
 * prov_state = 1 and absent_xattrs = KFS_XATTR_ALL_HOT inside fuse_vget_i()
 * before fuse_vncache_enter() drops biglock (see fuse_node.c).
 */
static inline uint16_t
kfs_hot_xattr_bit(const char *name)
{
    if (strncmp(name, "com.apple.", 10) != 0) {
        return 0;
    }
    const char *sub = name + 10;
    switch (sub[0]) {
        case 'm':
            if (strcmp(sub, "macl") == 0) {
                return KFS_XATTR_BIT_MACL;
            }
            break;
        case 'F':
            if (strcmp(sub, "FinderInfo") == 0) {
                return KFS_XATTR_BIT_FINDERINFO;
            }
            break;
        case 'q':
            if (strcmp(sub, "quarantine") == 0) {
                return KFS_XATTR_BIT_QUARANTINE;
            }
            break;
        case 'R':
            if (strcmp(sub, "ResourceFork") == 0) {
                return KFS_XATTR_BIT_RESOURCEFORK;
            }
            break;
        case 'd':
            if (strcmp(sub, "decmpfs") == 0) {
                return KFS_XATTR_BIT_DECMPFS;
            }
            break;
        default:
            break;
    }
    return 0;
}

FUSE_VNOP_EXPORT
int
fuse_vnop_access(struct vnop_access_args *ap)
{
    vnode_t       vp      = ap->a_vp;
    int           action  = ap->a_action;
    vfs_context_t context = ap->a_context;

    struct fuse_data *data = fuse_get_mpdata(vnode_mount(vp));

    fuse_trace_printf_vnop();

    if (fuse_isdeadfs(vp)) {
        if (vnode_isvroot(vp)) {
            return 0;
        } else {
            return ENXIO;
        }
    }

    if (!(data->dataflags & FSESS_INITED)) {
        if (vnode_isvroot(vp)) {
            if (fuse_vfs_context_issuser(context) ||
               (fuse_match_cred(data->daemoncred,
                                vfs_context_ucred(context)) == 0)) {
                return 0;
            }
        }
        return EBADF;
    }

    if (vnode_islnk(vp)) {
        return 0;
    }

    return fuse_internal_access(vp, action, context);
}

/*
    struct vnop_allocate_args {
	    struct vnodeop_desc *a_desc;
	    vnode_t              a_vp;
	    off_t                a_length;
	    u_int32_t            a_flags;
	    off_t               *a_bytesallocated;
	    off_t                a_offset;
	    vfs_context_t        a_context;
    };
*/
FUSE_VNOP_EXPORT
int
fuse_vnop_allocate(struct vnop_allocate_args *ap)
{
    vnode_t        vp             = ap->a_vp;
    off_t          length         = ap->a_length;
    u_int32_t      flags          = ap->a_flags;
    off_t         *bytesallocated = ap->a_bytesallocated;
    off_t          offset         = ap->a_offset;
    vfs_context_t  context        = ap->a_context;

    struct fuse_filehandle   *fufh = NULL;
    fufh_type_t               fufh_type = FUFH_WRONLY;
    struct fuse_vnode_data   *fvdat = VTOFUD(vp);
    struct fuse_dispatcher    fdi;
    struct fuse_abi_data      ffai;
    struct fuse_data         *data = fuse_get_mpdata(vnode_mount(vp));

    int err = 0;
    uint32_t mode = 0;

    fuse_trace_printf_vnop();

    *bytesallocated = 0;

    if (fuse_isdeadfs(vp)) {
        return ENXIO;
    }

    if (!fuse_implemented(data, FSESS_NOIMPLBIT(FALLOCATE))) {
        return ENOTSUP;
    }

    if (!vnode_isreg(vp)) {
        return EISDIR;
    }
	if (length < (off_t)0) {
        return EINVAL;
    }

    if ((flags & ALLOCATEFROMVOL) && (length < fvdat->filesize)) {
		/* See hfs_vnop_allocate */
        return EINVAL;
	}

    fufh = &(fvdat->fufh[fufh_type]);
    if (!FUFH_IS_VALID(fufh)) {
        fufh_type = FUFH_RDWR;
        fufh = &(fvdat->fufh[fufh_type]);
        if (!FUFH_IS_VALID(fufh)) {
            fufh = NULL;
        } else {
            /* Falling back to FUFH_RDWR. */
        }
    }

    if (!fufh) {
        /* Failing allocate because of no fufh. */
        return EIO;
    } else {
        /* Using existing fufh of type fufh_type. */
    }

    mode = flags;
    if (flags & PREALLOCATE) {
        /*
         * Note: FUSE_FALLOCATE does not return the actual number of bytes that
         * have been allocated. Therefore we set the ALLOCATEALL flag (allocate
         * all requested space or no space at all) and return a_length in case
         * FUSE_FALLOCATE succeeds.
         */
        mode |= ALLOCATEALL;
    }

    fdisp_init_abi(&fdi, fuse_fallocate_in, data);
    fdisp_make_vp(&fdi, FUSE_FALLOCATE, vp, context);
    fuse_abi_data_init(&ffai, DATOI(data), fdi.indata);

    fuse_fallocate_in_set_fh(&ffai, fufh->fh_id);
    fuse_fallocate_in_set_offset(&ffai, (uint64_t)offset);
    fuse_fallocate_in_set_length(&ffai, (uint64_t)length);
    fuse_fallocate_in_set_mode(&ffai, mode);

    err = fdisp_wait_answ(&fdi);
    if (err) {
        if (err == ENOSYS) {
            /* Make sure we don't come in here again. */
            fuse_clear_implemented(data, FSESS_NOIMPLBIT(FALLOCATE));
            err = ENOTSUP;
        }
    } else {
        fuse_ticket_release(fdi.tick);

        if (flags & ALLOCATEFROMVOL) {
            *bytesallocated = length - fvdat->filesize;
        } else {
            *bytesallocated = length;
        }
    }

    return err;
}

/*
    struct vnop_blktooff_args {
        struct vnodeop_desc *a_desc;
        vnode_t              a_vp;
        daddr64_t            a_lblkno;
        off_t               *a_offset;
    };
*/
FUSE_VNOP_EXPORT
int
fuse_vnop_blktooff(struct vnop_blktooff_args *ap)
{
    vnode_t    vp        = ap->a_vp;
    daddr64_t  lblkno    = ap->a_lblkno;
    off_t     *offsetPtr = ap->a_offset;

    struct fuse_data *data;

    fuse_trace_printf_vnop();

    if (fuse_isdeadfs(vp)) {
        return ENXIO;
    }

    data = fuse_get_mpdata(vnode_mount(vp));

    *offsetPtr = lblkno * (off_t)(data->blocksize);

    return 0;
}

/*
    struct vnop_blockmap_args {
        struct vnodeop_desc *a_desc;
        vnode_t              a_vp;
        off_t                a_foffset;
        size_t               a_size;
        daddr64_t           *a_bpn;
        size_t              *a_run;
        void                *a_poff;
        int                  a_flags;
        vfs_context_t        a_context;
    };
*/
FUSE_VNOP_EXPORT
int
fuse_vnop_blockmap(struct vnop_blockmap_args *ap)
{
    vnode_t       vp      = ap->a_vp;
    off_t         foffset = ap->a_foffset;
    size_t        size    = ap->a_size;
    daddr64_t    *bpnPtr  = ap->a_bpn;
    size_t       *runPtr  = ap->a_run;
    int          *poffPtr = (int *)ap->a_poff;

    /* Ignoring flags and context */

    struct fuse_vnode_data *fvdat;
    struct fuse_data       *data;

    off_t contiguousPhysicalBytes;

    fuse_trace_printf_vnop();

    if (fuse_isdeadfs(vp)) {
        return ENXIO;
    }

    if (vnode_isdir(vp)) {
        return ENOTSUP;
    }

    if (ap->a_bpn == NULL) {
        return 0;
    }

    fvdat = VTOFUD(vp);
    data = fuse_get_mpdata(vnode_mount(vp));

    /*
     * KrakenFS: the "physical" block number handed to the cluster layer is
     * the byte offset itself (a 1-byte "device block"); fuse_internal_strategy()
     * uses buf_blkno() directly as the file offset.
     *
     * The original code returned foffset / blocksize and the strategy
     * routine computed blkno * blocksize, which silently rounded the offset
     * of every I/O that does not start on a blocksize boundary down to the
     * previous boundary. With blocksize > PAGE_SIZE (16 KiB on arm64) this
     * corrupted page-ins: e.g. all page-ins of a file smaller than
     * blocksize were served from offset 0. The cluster layer calls
     * VNOP_BLOCKMAP for every buffer it builds, so no other code relies on
     * the unit of the physical block number.
     */
    (void)data;

    *bpnPtr = (daddr64_t)foffset;

    /* The file is one contiguous extent up to EOF. */
    contiguousPhysicalBytes = fvdat->filesize - foffset;

    if (contiguousPhysicalBytes <= 0) {
        /*
         * At or beyond EOF (not expected from the cluster layer, which clips
         * I/O to EOF). Keep the original behaviour of letting the I/O
         * proceed; fuse_internal_strategy() handles reads past EOF.
         */
        contiguousPhysicalBytes = (off_t)size;
    }

    if (contiguousPhysicalBytes > (off_t)size) {
        contiguousPhysicalBytes = (off_t)size;
    }

    if (runPtr != NULL) {
        *runPtr = (size_t)contiguousPhysicalBytes;
    }

    if (poffPtr != NULL) {
        *poffPtr = 0;
    }

    return 0;
}

/*
    struct vnop_close_args {
        struct vnodeop_desc *a_desc;
        vnode_t              a_vp;
        int                  a_fflag;
        vfs_context_t        a_context;
    };
*/
FUSE_VNOP_EXPORT
int
fuse_vnop_close(struct vnop_close_args *ap)
{
    vnode_t       vp      = ap->a_vp;
    int           fflag   = ap->a_fflag;
    vfs_context_t context = ap->a_context;

    int err   = 0;
    int close_werr = 0; /* KrakenFS: a write-back error reported by this close */
    int isdir = (vnode_isdir(vp)) ? 1 : 0;

    fufh_type_t fufh_type;
    struct fuse_data *data;

    struct fuse_vnode_data *fvdat = VTOFUD(vp);
    struct fuse_filehandle *fufh  = NULL;

    fuse_trace_printf_vnop();

    if (fuse_isdeadfs_mp(vnode_mount(vp))) {
        /*
         * KrakenFS: the daemon is gone; data that never reached it must not
         * look saved to a writer. Pages still dirty are pushed into the dead
         * page-out path, which records the loss.
         */
        if ((fflag & FWRITE) && !isdir) {
            if (vnode_isreg(vp)) {
                fvdat->wretry = 1;
#if M_OSXFUSE_ENABLE_BIG_LOCK
                struct fuse_data *dd = fuse_get_mpdata(vnode_mount(vp));
                fuse_biglock_unlock(dd->biglock);
#endif
                /*
                 * KrakenFS (build 7): write-behind WRITEs still outstanding are
                 * being failed by the dead session; wait for them so that their
                 * loss is recorded before we report.
                 */
                fuse_async_write_drain(vp);
                fuse_retry_dirty_pages(vp, fvdat);
#if M_OSXFUSE_ENABLE_BIG_LOCK
                fuse_biglock_lock(dd->biglock);
#endif
            }
            int werr = fuse_take_werror(fvdat);
            if (werr) {
                return werr;
            }
            if (vnode_hasdirtyblks(vp)) {
                return EIO;
            }
        }
        return 0;
    }

    /* vclean() calls VNOP_CLOSE with fflag set to IO_NDELAY. */
    if (fflag == IO_NDELAY) {
        return 0;
    }

    if (isdir) {
        fufh_type = FUFH_RDONLY;
    } else {
        fufh_type = fuse_filehandle_xlate_from_fflags(fflag);
    }

    fufh = &(fvdat->fufh[fufh_type]);

    if (!FUFH_IS_VALID(fufh)) {
        IOLog("krakenfs: fufh invalid in close [type=%d oc=%d vtype=%d cf=%d]\n",
              fufh_type, fufh->open_count, vnode_vtype(vp), fflag);
        return 0;
    }

    if (isdir) {
        goto skipdir;
    }

    data = fuse_get_mpdata(vnode_mount(vp));

    /*
     * Enforce sync-on-close unless explicitly told not to.
     *
     * We do this to maintain correct semantics in the not so common case when
     * you create a file with O_RDWR but without write permissions--you /are/
     * supposed to be able to write to such a file given the descriptor you
     * you got from open()/create(). Therefore, if we don't finish all our
     * writing before we close this precious writable descriptor, we might
     * be doomed.
     */
    /*
     * KrakenFS: a writer's close pushes unconditionally — cluster_push waits
     * behind a write-back another thread (the syncer) has in flight — and,
     * after a failed write-back, every page still dirty (such pages are no
     * longer tracked), so the error reported below reflects the file's pages as
     * they are now. Only a writable close reports (and clears) the error: a
     * reader's close (Spotlight, QuickLook) must not swallow it.
     */
    if ((fflag & FWRITE) && !fuse_isnosynconclose(vp)) {
#if M_OSXFUSE_ENABLE_BIG_LOCK
        fuse_biglock_unlock(data->biglock);
#endif
        fuse_async_write_drain(vp); /* KrakenFS (build 7): before and after, see fsync */
        (void)cluster_push(vp, IO_SYNC | IO_CLOSE);
        fuse_async_write_drain(vp);
        fuse_retry_dirty_pages(vp, fvdat);
#if M_OSXFUSE_ENABLE_BIG_LOCK
        fuse_biglock_lock(data->biglock);
#endif
    }
    if (fflag & FWRITE) {
        /*
         * KrakenFS (build 7): a writer's close reports the errors of every
         * write-back issued before it, as with the synchronous write-behind of
         * build 6 (where write() itself waited): wait for the asynchronous
         * WRITEs still in flight (also with nosynconclose; at most the per-mount
         * limit of WRITEs). This also orders the FUSE_RELEASE below after them.
         */
        fuse_async_write_drain(vp);
        close_werr = fuse_take_werror(fvdat);
    }

    if (fuse_implemented(data, FSESS_NOIMPLBIT(FLUSH))) {

        struct fuse_dispatcher fdi;
        struct fuse_abi_data   ffi;

        fdisp_init_abi(&fdi, fuse_flush_in, data);
        fdisp_make_vp(&fdi, FUSE_FLUSH, vp, context);
        fuse_abi_data_init(&ffi, DATOI(data), fdi.indata);

        fuse_flush_in_set_fh(&ffi, fufh->fh_id);
        fuse_flush_in_set_lock_owner(&ffi, 0);

        err = fdisp_wait_answ(&fdi);
        if (!err) {
            fuse_ticket_release(fdi.tick);
        } else if (err == ENOSYS) {
            fuse_clear_implemented(data, FSESS_NOIMPLBIT(FLUSH));
            err = 0;
        }
    }

skipdir:

    /* This must be done after we have flushed any pending I/O. */
    FUFH_USE_DEC(fufh);

    if (!FUFH_IS_VALID(fufh)) {
        (void)fuse_filehandle_put(vp, context, fufh_type, FUSE_OP_FOREGROUNDED);
    }

    if (!err && close_werr) {
        err = close_werr;
    }

    return err;
}

/*
    struct vnop_create_args {
        struct vnodeop_desc  *a_desc;
        vnode_t               a_dvp;
        vnode_t              *a_vpp;
        struct componentname *a_cnp;
        struct vnode_attr    *a_vap;
        vfs_context_t         a_context;
    };
*/
FUSE_VNOP_EXPORT
int
fuse_vnop_create(struct vnop_create_args *ap)
{
    vnode_t               dvp     = ap->a_dvp;
    vnode_t              *vpp     = ap->a_vpp;
    struct componentname *cnp     = ap->a_cnp;
    struct vnode_attr    *vap     = ap->a_vap;
    vfs_context_t         context = ap->a_context;

    struct fuse_abi_data    fci;
    struct fuse_mknod_in    fmni_data;
    struct fuse_abi_data    fmni;
    struct fuse_abi_data    feo;
    struct fuse_dispatcher  fdi;
    struct fuse_dispatcher *fdip = &fdi;

    uint32_t flags = 0;
    int err;
    bool gone_good_old = false;
    bool parent_cached = false;
    uint64_t dgen = 0;
    void *next;

    struct fuse_data *data = NULL;

    mount_t mp = vnode_mount(dvp);
    uint64_t parent_nodeid = VTOFUD(dvp)->nodeid;
    mode_t mode = (mode_t)MAKEIMODE(vap->va_type, vap->va_mode);

    fuse_trace_printf_vnop_novp();

    if (fuse_isdeadfs_fs(dvp)) {
        return ENXIO;
    }

    CHECK_BLANKET_DENIAL(dvp, context, EPERM);

    if (fuse_skip_apple_double_mp(mp, cnp->cn_nameptr, cnp->cn_namelen)) {
        return EPERM;
    }

    data = fuse_get_mpdata(mp);

    fdata_wait_init(data);
    fdisp_init(fdip, 0);

    /*
     * KrakenFS (build 11): dvp's change count when the request leaves; the new
     * name is counted in dvp (complete directories) before the daemon can
     * create it (CREATE or the MKNOD fallback below).
     */
    dgen = fuse_attr_gen_get(VTOFUD(dvp));
    fuse_dir_created(dvp, cnp->cn_nameptr, (size_t)cnp->cn_namelen);

    if (!fuse_implemented(data, FSESS_NOIMPLBIT(CREATE)) ||
        (vap->va_type != VREG)) {

        /* User-space file system does not implement CREATE */

        goto good_old;
    }

    fdi.iosize = fuse_create_in_sizeof(DATOI(data)) +
                 cnp->cn_namelen + 1;
    fdisp_make(fdip, FUSE_CREATE, vnode_mount(dvp), parent_nodeid, context);
    fuse_abi_data_init(&fci, DATOI(data), fdip->indata);

    /* We always create files like this. Wish we were on Linux. */
    flags = O_CREAT | O_RDWR;

    if (!(data->dataflags & FSESS_EXCL_CREATE)
        || vap->va_vaflags & VA_EXCLUSIVE) {
        /*
         * Note: The kernel expects creat to return EEXIST in case the file
         * already exists. If FSESS_EXCL_CREATE is set, O_EXCL will only be set
         * for "truly" exclusive create calls. This allows network file systems
         * to determine whether or not to acquire a potentially costly lock to
         * prevent remote create races.
         */
        flags |= O_EXCL;
    }

    /*
     * KrakenFS (build 12): only strip O_EXCL for Apple Double "._*" files when
     * native_xattr is NOT enabled (on native_xattr mounts the kernel does not
     * fall back to "._*" sidecars, so O_CREAT|O_EXCL must keep POSIX semantics).
     */
    if (!fuse_isnative_xattr_mp(mp)
        && cnp->cn_nameptr && cnp->cn_namelen > 2
        && cnp->cn_nameptr[0] == '.' && cnp->cn_nameptr[1] == '_') {
        /*
         * Note: The kernel's fallback mechanism for managing extended
         * attributes is not thread-safe. Creating Apple Double files with
         * O_EXCL set might result in setxattr(2) failing.
         */
        flags &= ~O_EXCL;
    }

    fuse_create_in_set_flags(&fci, flags);
    fuse_create_in_set_mode(&fci, mode);
    fuse_create_in_set_umask(&fci, 0);

    next = (char *)fdip->indata + fuse_create_in_sizeof(DATOI(data));

    memcpy(next, cnp->cn_nameptr, cnp->cn_namelen);
    ((char *)next)[cnp->cn_namelen] = '\0';

    err = fdisp_wait_answ(fdip);

    if (err == ENOSYS) {
        fuse_clear_implemented(data, FSESS_NOIMPLBIT(CREATE));
        goto good_old;
    } else if (err) {
        goto undo;
    }

    goto bringup;

good_old:
    gone_good_old = true;

    fuse_abi_data_init(&fmni, DATOI(data), &fmni_data);

    fuse_mknod_in_set_mode(&fmni, mode); /* fvdat->flags; */
    fuse_mknod_in_set_rdev(&fmni, 0);
    fuse_mknod_in_set_umask(&fmni, 0);

    fuse_internal_newentry_makerequest(vnode_mount(dvp), parent_nodeid, cnp,
                                       FUSE_MKNOD, fmni.fad_data,
                                       fuse_mknod_in_sizeof(DATOI(data)),
                                       fdip, context);
    err = fdisp_wait_answ(fdip);
    if (err) {
        goto undo;
    }

bringup:
    fuse_abi_data_init(&feo, DATOI(data), fdip->answ);
    next = (char *)fdip->answ + fuse_entry_out_sizeof(DATOI(data));

    /*
     * KrakenFS (build 11): with kfs_attr_reply the answer ends with dvp's
     * attributes after the creation (CREATE: entry + open + attr; MKNOD:
     * entry + attr). Cached now, before anything below drops the biglock.
     */
    {
        size_t eo = (size_t)fuse_entry_out_sizeof(DATOI(data));
        size_t oo = gone_good_old ? 0 : (size_t)fuse_open_out_sizeof(DATOI(data));
        if (fdip->iosize == eo + oo + fuse_attr_out_sizeof(DATOI(data))) {
            parent_cached = fuse_attr_reply(dvp, (char *)fdip->answ + eo + oo,
                                            dgen, true);
        }
        if (!parent_cached) {
            fuse_invalidate_attr_times(dvp);
        }
    }

    err = fuse_internal_checkentry(&feo, VREG);
    if (err) { // VBLK/VCHR not allowed
        fuse_ticket_release(fdip->tick);
        goto undo;
    }

    {
        uint32_t vget_flags = (gone_good_old) ? 0 : FN_CREATING;
        if (gone_good_old || (flags & O_EXCL)) {
            vget_flags |= FN_KFS_NEWNODE;
        }
        err = fuse_vget_i(vpp, vget_flags, &feo, cnp, dvp, mp, context);
    }
    if (err) {
        if (gone_good_old) {
            fuse_internal_forget_send(mp, context, fuse_entry_out_get_nodeid(&feo), 1, fdip);
        } else {
            struct fuse_abi_data foo;
            struct fuse_abi_data fri;
            uint64_t fh;
            uint64_t nodeid;

            fuse_abi_data_init(&foo, DATOI(data), next);
            /*
             * KrakenFS: extract fh and nodeid before fdisp_make() refreshes
             * and reallocates/zeroes the ticket's answer fiov.
             */
            fh = fuse_open_out_get_fh(&foo);
            nodeid = fuse_entry_out_get_nodeid(&feo);

            fdip->iosize = fuse_release_in_sizeof(DATOI(data));
            fdisp_make(fdip, FUSE_RELEASE, mp, nodeid, context);
            fuse_abi_data_init(&fri, DATOI(data), fdip->indata);

            fuse_release_in_set_fh(&fri, fh);
            fuse_release_in_set_flags(&fri, OFLAGS(mode));

            fuse_insert_callback(fdip->tick, fuse_internal_forget_callback);
            fuse_insert_message(fdip->tick);
        }
        fuse_ticket_release(fdip->tick);
        /* KrakenFS (build 8): the daemon did create the name. */
        fuse_negcache_created(data, parent_nodeid, cnp->cn_nameptr,
                              (size_t)cnp->cn_namelen);
        fuse_vncache_purge_negatives(dvp);
        return err;
    }

    if (!gone_good_old) {
        struct fuse_vnode_data *fvdat = VTOFUD(*vpp);
        struct fuse_filehandle *fufh = &(fvdat->fufh[FUFH_RDWR]);

        struct fuse_abi_data foo;

        fuse_abi_data_init(&foo, DATOI(data), next);

        fufh->fh_id = fuse_open_out_get_fh(&foo);
        fufh->open_flags = flags;
        fufh->fuse_open_flags = fuse_open_out_get_open_flags(&foo);

        /*
         * We're stashing this to be picked up by open. Meanwhile, we set
         * the use count to 1 because that's what it is. The use count will
         * later transfer to the slot that this handle ends up falling in.
         */
        fufh->open_count = 1;

        FUSE_OSAddAtomic(1, (SInt32 *)&fuse_fh_current);
    }

    /*
     * KrakenFS (build 8): the new name was entered positively by fuse_vget_i()
     * (with the attributes of the CREATE reply). Of the parent only times and
     * size changed: its identity attributes stay cached (build 11: or the
     * answer's attributes were cached, see bringup). Names folding like the
     * new one are no longer absent.
     */
    fuse_vncache_purge_negatives(dvp);
    fuse_negcache_created(data, parent_nodeid, cnp->cn_nameptr,
                          (size_t)cnp->cn_namelen);

    fuse_ticket_release(fdip->tick);

    FUSE_KNOTE(dvp, NOTE_WRITE);

    return 0;

undo:
    /*
     * KrakenFS (build 8): a failed CREATE/MKNOD may still have created the
     * name (e.g. the answer was lost): stop treating it as absent.
     */
    if (data != NULL) {
        fuse_negcache_created(data, parent_nodeid, cnp->cn_nameptr,
                              (size_t)cnp->cn_namelen);
        /* KrakenFS (build 11): nothing about dvp is known any more. */
        if (!parent_cached) {
            fuse_invalidate_attr_times(dvp);
        }
    }
    return err;
}

/*
    struct vnop_exchange_args {
        struct vnodeop_desc *a_desc;
        vnode_t              a_fvp;
        vnode_t              a_tvp;
        int                  a_options;
        vfs_context_t        a_context;
    };
*/
FUSE_VNOP_EXPORT
int
fuse_vnop_exchange(struct vnop_exchange_args *ap)
{

#if M_OSXFUSE_ENABLE_EXCHANGE

    vnode_t       fvp     = ap->a_fvp;
    vnode_t       tvp     = ap->a_tvp;
    int           options = ap->a_options;
    vfs_context_t context = ap->a_context;

    const char *fname = NULL;
    const char *tname = NULL;
    size_t flen = 0;
    size_t tlen = 0;

    struct fuse_data *data = fuse_get_mpdata(vnode_mount(fvp));

    int err = 0;

    fuse_trace_printf_vnop_novp();

    if (vnode_mount(fvp) != vnode_mount(tvp)) {
        return EXDEV;
    }

    /* We now know f and t are on the same volume. */

    if (!fuse_implemented(data, FSESS_NOIMPLBIT(EXCHANGE))) {
        return ENOTSUP;
    }

    if (fuse_isnovncache(fvp)) {
        return ENOTSUP;
    }

    if (fvp == tvp) {
        return EINVAL;
    }

    if (!vnode_isreg(fvp) || !vnode_isreg(tvp)) {
        return EINVAL;
    }

    if (fuse_isdeadfs_fs(fvp)) {
        return ENXIO;
    }

    fname = vnode_getname(fvp);
    if (!fname) {
        return EIO;
    }

    tname = vnode_getname(tvp);
    if (!tname) {
        vnode_putname(fname);
        return EIO;
    }

    flen = strlen(fname);
    tlen = strlen(tname);

    if ((flen > 2) && (*fname == '.') && (*(fname + 1) == '_')) {
        err = EINVAL;
        goto out;
    }

    if ((tlen > 2) && (*tname == '.') && (*(tname + 1) == '_')) {
        err = EINVAL;
        goto out;
    }

    err = fuse_internal_exchange(fvp, fname, flen, tvp, tname, tlen, options,
                                 context);

    if (err == ENOSYS) {
        fuse_clear_implemented(data, FSESS_NOIMPLBIT(EXCHANGE));
        err = ENOTSUP;
    }

out:

    vnode_putname(fname);
    vnode_putname(tname);

    if (err == 0) {
        FUSE_KNOTE(fvp, NOTE_ATTRIB);
        FUSE_KNOTE(tvp, NOTE_ATTRIB);
    }

    return err;

#else /* !M_OSXFUSE_ENABLE_EXCHANGE */

    (void)ap;

    return ENOTSUP;

#endif /* M_OSXFUSE_ENABLE_EXCHANGE */

}

/*
 * Our vnop_fsync roughly corresponds to the FUSE_FSYNC method. The Linux
 * version of FUSE also has a FUSE_FLUSH method.
 *
 * On Linux, fsync() synchronizes a file's complete in-core state with that
 * on disk. The call is not supposed to return until the system has completed
 * that action or until an error is detected.
 *
 * Linux also has an fdatasync() call that is similar to fsync() but is not
 * required to update the metadata such as access time and modification time.
 */

/*
    struct vnop_fsync_args {
        struct vnodeop_desc *a_desc;
        vnode_t              a_vp;
        int                  a_waitfor;
        vfs_context_t        a_context;
    };
*/
FUSE_VNOP_EXPORT
int
fuse_vnop_fsync(struct vnop_fsync_args *ap)
{
    vnode_t       vp      = ap->a_vp;
    int           waitfor = ap->a_waitfor;
    vfs_context_t context = ap->a_context;

    (void)waitfor;

    fuse_trace_printf_vnop();

    if (fuse_isdeadfs(vp)) {
        /*
         * KrakenFS: the daemon is gone: report a recorded write-back error,
         * or EIO while dirty data can no longer reach it. Pages still dirty
         * are pushed into the dead page-out path, which records the loss.
         */
        if (vnode_isreg(vp)) {
            VTOFUD(vp)->wretry = 1;
#if M_OSXFUSE_ENABLE_BIG_LOCK
            struct fuse_data *dd = fuse_get_mpdata(vnode_mount(vp));
            fuse_biglock_unlock(dd->biglock);
#endif
            fuse_async_write_drain(vp); /* KrakenFS (build 7), see close */
            fuse_retry_dirty_pages(vp, VTOFUD(vp));
#if M_OSXFUSE_ENABLE_BIG_LOCK
            fuse_biglock_lock(dd->biglock);
#endif
        }
        int werr = fuse_take_werror(VTOFUD(vp));
        if (werr) {
            return werr;
        }
        return (vnode_isreg(vp) && vnode_hasdirtyblks(vp)) ? EIO : 0;
    }

    return fuse_internal_fsync_vp(vp, context);
}

/*
    struct vnop_getattr_args {
        struct vnodeop_desc *a_desc;
        vnode_t              a_vp;
        struct vnode_attr   *a_vap;
        vfs_context_t        a_context;
    };
*/
FUSE_VNOP_EXPORT
int
fuse_vnop_getattr(struct vnop_getattr_args *ap)
{
    vnode_t            vp      = ap->a_vp;
    struct vnode_attr *vap     = ap->a_vap;
    vfs_context_t      context = ap->a_context;

    struct timespec uptsp;
    struct fuse_dispatcher  fdi;
    struct fuse_data       *data;
    struct fuse_abi_data    fao;
    struct fuse_abi_data    fa;
    struct fuse_abi_data    fgi;
    struct fuse_vnode_data *fvdat;

    int err = 0;
    int dataflags;
    uint64_t agen;
    bool own_context = false;

    data = fuse_get_mpdata(vnode_mount(vp));

    fuse_trace_printf_vnop();

    /*
     * Note: Third party kernel extensions might call us with a NULL context.
     * KrakenFS (build 12): only allocate a fallback context when ap->a_context
     * is NULL instead of allocating/freeing on every single getattr.
     */
    if (context == NULL) {
        context = vfs_context_create(NULL);
        own_context = true;
    }

    if (fuse_isdeadfs(vp)) {
        if (vnode_isvroot(vp)) {
            goto fake;
        } else {
            err = ENXIO;
            goto out;
        }
    }

    if (fuse_vfs_context_issuser(context)) {
        /*
         * Note: Starting with OS X 10.11 DesktopServicesHelper (which is
         * running as root) calls stat(2) on behalf of Finder when trying to
         * delete a directory. Returning ENOENT results in Finder aborting the
         * delete process. Therefore we are no longer blocking calls by root
         * even if allow_root and allow_other are not set.
         */
    } else if (fuse_blanket_deny(vp, context)) {
        err = ENOENT;
        goto out;
    }

    fvdat = VTOFUD(vp);
    dataflags = data->dataflags;

    /*
     * Note: We are not bailing out on a dead file system just yet
     */

    /*
     * Look for cached attributes. KrakenFS (build 11): only while no change of
     * the node completed after the request whose answer filled them was sent
     * (attr_gen, see fuse_node.h).
     */
    nanouptime(&uptsp);
    if (fuse_timespec_cmp(&uptsp, &fvdat->attr_valid, <=) &&
        fuse_attr_cache_current(fvdat)) {
        if (vap != VTOVA(vp)) {
            fuse_internal_attr_loadvap(vp, vap, context);
        }
        goto out;
    }

    /*
     * KrakenFS (build 8): a request for identity attributes only (mode, owner,
     * flags, ids -- vnode_authorize(), the fsevents producer) is answered from
     * the identity cache, which an operation of this kext that changed only
     * times/size/link count of vp did not invalidate (fuse_invalidate_attr_times).
     */
    if (vap != VTOVA(vp) &&
        (fuse_get_mpdata(vnode_mount(vp))->dataflags & FSESS_KFS_ATTR_IDENTITY) &&
        fuse_timespec_cmp(&uptsp, &fvdat->attr_valid_id, <=) &&
        (vap->va_active & ~((uint64_t)FUSE_ATTR_IDENTITY_MASK)) == 0) {
        fuse_internal_attr_loadvap_identity(vp, vap);
        FUSE_OSAddAtomic(1, (SInt32 *)&fuse_attr_identity_hits);
        goto out;
    }

    if (!(dataflags & FSESS_INITED) && !vnode_isvroot(vp)) {
        fdata_set_dead(data, false);
        err = ENOTCONN;
        goto out;
    }

    /*
     * If we got here due to a fstat(2) call on an open-remotely-moved file on
     * a shared file system, the FUSE user space daemon would not be able to
     * locate that file by name and fstat(2) would fail. But if we passed an
     * open file handle and FGETATTR was implemented by the daemon, the call
     * might succeed.
     *
     * We could do something like this:
     *
     * struct fuse_filehandle *fufh;
     * int type;
     * for (type = 0; type < FUFH_MAXTYPE; type++) {
     *     fufh = &(fvdat->fufh[type]);
     *     if (FUFH_IS_VALID(fufh)) {
     *         fgi->getattr_flags = FUSE_GETATTR_FH;
     *         fgi->fh = fufh->fh_id;
     *         break;
     *     }
     * }
     *
     * But by doing so, we would not get an ENOENT error in case the file does
     * no longer exist (under its original name) for as long as its vnode is in
     * the vnode name cache.
     */

    fdata_wait_init(data);
    fdisp_init_abi(&fdi, fuse_getattr_in, data);
    fdisp_make_vp(&fdi, FUSE_GETATTR, vp, context);
    fuse_abi_data_init(&fgi, DATOI(data), fdi.indata);

    fuse_getattr_in_set_fh(&fgi, 0);
    fuse_getattr_in_set_getattr_flags(&fgi, 0);

    agen = fuse_attr_gen_get(fvdat); /* KrakenFS (build 11) */

    err = fdisp_wait_answ(&fdi);
    if (err) {
        if ((err == ENOTCONN) && vnode_isvroot(vp)) {
            /* see comment at similar place in fuse_statfs() */
            goto fake;
        }
        if (err == ENOENT) {
#if M_OSXFUSE_ENABLE_BIG_LOCK
            fuse_biglock_unlock(data->biglock);
#endif
            fuse_internal_vnode_disappear(vp, context, REVOKE_SOFT);
#if M_OSXFUSE_ENABLE_BIG_LOCK
            fuse_biglock_lock(data->biglock);
#endif
        }
        goto out;
    }

    fuse_abi_data_init(&fao, DATOI(data), fdi.answ);
    fuse_abi_data_init(&fa, fao.fad_version, fuse_attr_out_get_attr(&fao));

    /* XXX: Could check the sanity/volatility of va_mode here. */

    if ((fuse_attr_get_mode(&fa) & S_IFMT) == 0) {
        fuse_ticket_release(fdi.tick);
        err = EIO;
        goto out;
    }

    enum vtype reply_vtype = IFTOVT(fuse_attr_get_mode(&fa));

    if (fuse_attr_gen_get(fvdat) == agen) {
        cache_attrs(vp, fuse_attr_out, &fao);
        /*
         * KrakenFS (build 11): the answer shows the node as of some moment
         * after the request was sent; if no change completed since, cache it
         * under this generation.
         */
        fvdat->attr_fill_gen = agen;

        fvdat->c_flag &= ~C_XTIMES_VALID;

        fuse_internal_attr_loadvap(vp, vap, context);

#if M_OSXFUSE_EXPERIMENTAL_JUNK
        if (vap != VTOVA(vp)) {
            memcpy(vap, VTOVA(vp), sizeof(*vap));
        }
#endif

        /* ATTR_FUDGE_CASE */
        if (vnode_isreg(vp) && fuse_isnoubc(vp)) {
            /*
             * This is for those cases when the file size changed without us
             * knowing, and we want to catch up.
             *
             * For the sake of sanity, we don't want to do it with UBC.
             * We also don't want to do it when we have asynchronous writes
             * enabled because we might have pending writes on *our* side.
             * We're not researching distributed file systems here!
             */

            off_t new_filesize = fuse_attr_get_size(&fa);
            fvdat->filesize = new_filesize;
        }
    } else if (vap != VTOVA(vp)) {
        /*
         * KrakenFS (build 12): a concurrent change (e.g. lock-free async
         * write-behind completion) bumped attr_gen while FUSE_GETATTR was in
         * flight. Return this reply to the caller's vap without overwriting
         * VTOVA(vp), fvdat->modify_time, or fvdat->filesize with stale values.
         */
        struct vnode_attr tmp_va;
        mount_t mp = vnode_mount(vp);

        fuse_internal_attr_fat2vat(vp, &fa, &tmp_va);
        VATTR_RETURN(vap, va_fsid, tmp_va.va_fsid);
        VATTR_RETURN(vap, va_fileid, tmp_va.va_fileid);
        VATTR_RETURN(vap, va_linkid, tmp_va.va_linkid);
        VATTR_RETURN(vap, va_gen,
            (typeof(vap->va_gen))fvdat->generation); /* XXX: truncation */
        if (!vnode_isvroot(vp)) {
            VATTR_RETURN(vap, va_parentid, fvdat->parent_nodeid);
        }
        VATTR_RETURN(vap, va_data_size, tmp_va.va_data_size);
        if (fuse_issparse_mp(mp)) {
            VATTR_RETURN(vap, va_data_alloc, tmp_va.va_data_alloc);
        }
        VATTR_RETURN(vap, va_mode, tmp_va.va_mode);
        VATTR_RETURN(vap, va_nlink, tmp_va.va_nlink);
        VATTR_RETURN(vap, va_uid, tmp_va.va_uid);
        VATTR_RETURN(vap, va_gid, tmp_va.va_gid);
        VATTR_RETURN(vap, va_rdev, tmp_va.va_rdev);
        VATTR_RETURN(vap, va_type, tmp_va.va_type);
        VATTR_RETURN(vap, va_iosize, tmp_va.va_iosize);
        VATTR_RETURN(vap, va_flags, tmp_va.va_flags);
        VATTR_RETURN(vap, va_access_time, tmp_va.va_access_time);
        VATTR_RETURN(vap, va_change_time, tmp_va.va_change_time);
        VATTR_RETURN(vap, va_modify_time, tmp_va.va_modify_time);
        if (tmp_va.va_create_time.tv_sec != (int64_t)-1) {
            VATTR_RETURN(vap, va_create_time, tmp_va.va_create_time);
        }
        if (VATTR_IS_ACTIVE(vap, va_backup_time) ||
            (VATTR_IS_ACTIVE(vap, va_create_time) &&
             !VATTR_IS_SUPPORTED(vap, va_create_time))) {
            (void)fuse_internal_loadxtimes(vp, vap, context);
        }
    }

    fuse_ticket_release(fdi.tick);

    if (vnode_vtype(vp) != reply_vtype) {
        if ((vnode_vtype(vp) == VNON) && (reply_vtype != VNON)) {
            /*
             * We should be doing the following:
             *
             * vp->vtype = vap->v_type
             */
        } else {

            /*
             * STALE vnode, ditch
             *
             * The vnode has changed its type "behind our back". There's
             * nothing really we can do, so let us just force an internal
             * revocation.
             */

#if M_OSXFUSE_ENABLE_BIG_LOCK
            fuse_biglock_unlock(data->biglock);
#endif
            fuse_internal_vnode_disappear(vp, context, REVOKE_SOFT);
#if M_OSXFUSE_ENABLE_BIG_LOCK
            fuse_biglock_lock(data->biglock);
#endif
            err = EIO;
            goto out;
        }
    }

    goto out;

fake:
    VATTR_RETURN(vap, va_type, vnode_vtype(vp));
    VATTR_RETURN(vap, va_uid, kauth_cred_getuid(data->daemoncred));
    VATTR_RETURN(vap, va_gid, kauth_cred_getgid(data->daemoncred));
    VATTR_RETURN(vap, va_mode, S_IRWXU);

out:
    if (own_context) {
        vfs_context_rele(context);
    }
    return err;
}

#if M_OSXFUSE_ENABLE_XATTR
/*
    struct vnop_getxattr_args {
        struct vnodeop_desc *a_desc;
        vnode_t              a_vp;
        char                *a_name;
        uio_t                a_uio;
        size_t              *a_size;
        int                  a_options;
        vfs_context_t        a_context;
    };
*/
FUSE_VNOP_EXPORT
int
fuse_vnop_getxattr(struct vnop_getxattr_args *ap)
{
    vnode_t       vp      = ap->a_vp;
    const char   *name    = ap->a_name;
    uio_t         uio     = ap->a_uio;
    vfs_context_t context = ap->a_context;

    struct fuse_dispatcher  fdi;
    struct fuse_abi_data    fgxi;
    struct fuse_data       *data;
    mount_t mp;

    int err = 0;
    size_t namelen;
    void *next;

    fuse_trace_printf_vnop();

    if (fuse_isdeadfs(vp)) {
        return ENXIO;
    }

    if (fuse_vfs_context_issuser(context)) {
        /*
         * Note: Starting with OS X 10.9 syspolicyd (which is running as root)
         * calls getxattr(2) when opening items in Finder. Blocking these calls
         * results in Finder displaying an error message. Therefore we are no
         * longer blocking calls by root even if allow_root and allow_other are
         * not set.
         */
    } else {
        CHECK_BLANKET_DENIAL(vp, context, ENOENT);
    }

    if (name == NULL || name[0] == '\0') {
        return EINVAL;
    }

    mp = vnode_mount(vp);
    data = fuse_get_mpdata(mp);

    if (fuse_skip_apple_xattr_mp(mp, name)) {
        return EPERM;
    }

    if (data->dataflags & FSESS_AUTO_XATTR) {
        return ENOTSUP;
    }

    if (!fuse_implemented(data, FSESS_NOIMPLBIT(GETXATTR))) {
        return ENOTSUP;
    }

    namelen = strlen(name);

    /* KrakenFS: com.apple.provenance and hot macOS xattrs from per-vnode cache. */
    struct fuse_vnode_data *fvdat = VTOFUD(vp);
    bool prov = (strcmp(name, KFS_PROVENANCE_XATTR) == 0);
    uint16_t hot_bit = prov ? 0 : kfs_hot_xattr_bit(name);
    off_t uoff = uio ? uio_offset(uio) : 0;
    UInt32 prov_gen = fvdat->prov_gen;
    uint32_t xattr_gen = fvdat->xattr_gen;

    if (prov && fvdat->prov_state != 0 && uoff == 0) {
        if (fvdat->prov_state == 1) {
            return ENOATTR;
        }
        if (ap->a_size) {
            *ap->a_size = fvdat->prov_len;
        }
        if (!uio) {
            return 0;
        }
        if ((user_ssize_t)fvdat->prov_len > uio_resid(uio)) {
            return ERANGE;
        }
        /*
         * KrakenFS (build 12): copy cached bytes onto stack and drop biglock
         * around uiomove() so a page fault into an mmap on this mount cannot
         * panic on max-locked recursive biglock.
         */
        size_t prov_len = fvdat->prov_len;
        if (prov_len <= sizeof(fvdat->prov_val)) {
            char prov_buf[sizeof(fvdat->prov_val)];
            memcpy(prov_buf, fvdat->prov_val, prov_len);
#if M_OSXFUSE_ENABLE_BIG_LOCK
            fuse_biglock_unlock(data->biglock);
#endif
            err = uiomove(prov_buf, (int)prov_len, uio);
#if M_OSXFUSE_ENABLE_BIG_LOCK
            fuse_biglock_lock(data->biglock);
#endif
            return err;
        }
    }

    if (hot_bit != 0 && (fvdat->absent_xattrs & hot_bit) &&
        !fuse_isnoattrcache(vp) && uoff == 0) {
        struct timespec uptsp;
        nanouptime(&uptsp);
        if (fuse_timespec_cmp(&uptsp, &fvdat->xattr_valid, <=) &&
            (fuse_timespec_cmp(&uptsp, &fvdat->attr_valid, <=) ||
             fuse_timespec_cmp(&uptsp, &fvdat->attr_valid_id, <=))) {
            FUSE_OSAddAtomic(1, (SInt32 *)&fuse_xattr_neg_hits);
            return ENOATTR;
        }
    }

    fdata_wait_init(data);
    fdisp_init(&fdi, fuse_getxattr_in_sizeof(DATOI(data)) + namelen + 1);
    fdisp_make_vp(&fdi, FUSE_GETXATTR, vp, context);
    fuse_abi_data_init(&fgxi, DATOI(data), fdi.indata);
    next = (char *)fdi.indata + fuse_getxattr_in_sizeof(DATOI(data));

    if (uio) {
        fuse_getxattr_in_set_size(&fgxi, (uint32_t)uio_resid(uio));
        fuse_getxattr_in_set_position(&fgxi, (uint32_t)uio_offset(uio));
    } else {
        fuse_getxattr_in_set_size(&fgxi, 0);
        fuse_getxattr_in_set_position(&fgxi, 0);
    }

    memcpy(next, name, namelen);
    ((char *)next)[namelen] = '\0';

    if (fuse_getxattr_in_get_size(&fgxi) > FUSE_REASONABLE_XATTRSIZE) {
        fticket_set_kill(fdi.tick);
    }

    err = fdisp_wait_answ(&fdi);
    if (err) {
        if (err == ENOSYS) {
            fuse_clear_implemented(data, FSESS_NOIMPLBIT(GETXATTR));
            return ENOTSUP;
        }
        if (err == ENOATTR && uoff == 0) {
            if (prov && fvdat->prov_gen == prov_gen) {
                fvdat->prov_state = 1;
            } else if (hot_bit != 0 && !fuse_isnoattrcache(vp) &&
                       fvdat->xattr_gen == xattr_gen) {
                struct timespec now, dl = { 0, 0 };
                bool has_dl = false;

                nanouptime(&now);
                if (fuse_timespec_cmp(&now, &fvdat->attr_valid, <=)) {
                    dl = fvdat->attr_valid;
                    has_dl = true;
                } else if (fuse_timespec_cmp(&now, &fvdat->attr_valid_id, <=)) {
                    dl = fvdat->attr_valid_id;
                    has_dl = true;
                }
                if (has_dl) {
                    if (fvdat->absent_xattrs == 0 ||
                        fuse_timespec_cmp(&now, &fvdat->xattr_valid, >)) {
                        fvdat->absent_xattrs = hot_bit;
                        fvdat->xattr_valid = dl;
                    } else {
                        fvdat->absent_xattrs |= hot_bit;
                        if (fuse_timespec_cmp(&dl, &fvdat->xattr_valid, <)) {
                            fvdat->xattr_valid = dl;
                        }
                    }
                }
            }
        }
        return err;
    }

    if (prov && uio && uoff == 0 && fdi.iosize <= sizeof(fvdat->prov_val) &&
        fvdat->prov_gen == prov_gen) {
        memcpy(fvdat->prov_val, fdi.answ, fdi.iosize);
        fvdat->prov_len = (UInt32)fdi.iosize;
        fvdat->prov_state = 2;
    }

    /* KrakenFS: a_size may be NULL for in-kernel callers. */
    if (uio) {
        if (ap->a_size) {
            *ap->a_size = fdi.iosize;
        }
        if ((user_ssize_t)fdi.iosize > uio_resid(uio)) {
            err = ERANGE;
        } else {
#if M_OSXFUSE_ENABLE_BIG_LOCK
            fuse_biglock_unlock(data->biglock);
#endif
            err = uiomove((char *)fdi.answ, (int)fdi.iosize, uio);
#if M_OSXFUSE_ENABLE_BIG_LOCK
            fuse_biglock_lock(data->biglock);
#endif
        }
    } else {
        struct fuse_abi_data fgxo;

        fuse_abi_data_init(&fgxo, DATOI(data), fdi.answ);
        if (ap->a_size) {
            *ap->a_size = fuse_getxattr_out_get_size(&fgxo);
        }
    }

    fuse_ticket_release(fdi.tick);

    return err;
}
#endif /* M_OSXFUSE_ENABLE_XATTR */

/*
    struct vnop_inactive_args {
        struct vnodeop_desc *a_desc;
        vnode_t              a_vp;
        vfs_context_t        a_context;
    };
*/
FUSE_VNOP_EXPORT
int
fuse_vnop_inactive(struct vnop_inactive_args *ap)
{
    vnode_t       vp      = ap->a_vp;
    vfs_context_t context = ap->a_context;

    struct fuse_vnode_data *fvdat = VTOFUD(vp);
    struct fuse_filehandle *fufh = NULL;

    int fufh_type;

    fuse_trace_printf_vnop();

    /*
     * Cannot do early bail out on a dead file system in this case.
     */

    for (fufh_type = 0; fufh_type < FUFH_MAXTYPE; fufh_type++) {

        fufh = &(fvdat->fufh[fufh_type]);

        if (FUFH_IS_VALID(fufh)) {
            FUFH_USE_RESET(fufh);
            (void)fuse_filehandle_put(vp, context, fufh_type,
                                      FUSE_OP_FOREGROUNDED);
        }
    }

    return 0;
}

extern int fuse_setextendedsecurity(mount_t mp, int state);

/*
    struct vnop_ioctl_args {
        struct vnodeop_desc *a_desc;
        vnode_t              a_vp;
        u_long               a_command;
        caddr_t              a_data;
        int                  a_fflag;
        vfs_context_t        a_context;
    };
*/
FUSE_VNOP_EXPORT
int
fuse_vnop_ioctl(struct vnop_ioctl_args *ap)
{
    vnode_t       vp      = ap->a_vp;
    u_long        cmd     = ap->a_command;
    vfs_context_t context = ap->a_context;

    mount_t mp;
    struct fuse_data *data;

    int err;

    fuse_trace_printf_vnop();

    if (fuse_isdeadfs(vp)) {
        return ENXIO;
    }

    CHECK_BLANKET_DENIAL(vp, context, EPERM);

    mp = vnode_mount(vp);
    data = fuse_get_mpdata(mp);

    if (cmd == FSCTLSETACLSTATE) {
        int state;
        kauth_cred_t cred = vfs_context_ucred(context);

        if (cred == NULL ||
            (kauth_cred_getuid(cred) != 0 &&
             kauth_cred_getuid(cred) != kauth_cred_getuid(data->daemoncred))) {
            return EPERM;
        }
        if (ap->a_data == NULL) {
            return EINVAL;
        }
        state = *(int *)ap->a_data;

        return fuse_setextendedsecurity(mp, state);
    }
    if (cmd == FSCTLALTERVNODEFORINODE) {
        /*
         * This is the fsctl() version of the AVFI device ioctl's in
         * fuse_device.c. Since the device ioctl's must be used from within the
         * file system (we don't allow multiple device opens), it's rather
         * painful to test/experiment with them. The fsctl version is easier to
         * use. To simplify things, the "path" in the fsctl() call must be the
         * root of the file system.
         */
        struct fuse_avfi_ioctl * avfi;
        kauth_cred_t cred = vfs_context_ucred(context);

        if (cred == NULL ||
            (kauth_cred_getuid(cred) != 0 &&
             kauth_cred_getuid(cred) != kauth_cred_getuid(data->daemoncred))) {
            return EPERM;
        }

        if (!vnode_isvroot(vp)) {
            return EINVAL;
        }

        avfi = (struct fuse_avfi_ioctl *)(ap->a_data);
        return fuse_internal_ioctl_avfi(vp, context, avfi);
    }
    if (cmd == F_FULLFSYNC) {
        /* KrakenFS: the daemon flushes the drive cache too (F_FULLFSYNC semantics). */
        return fuse_internal_fsync_vp_flags(vp, context, KFS_FSYNC_FULL);
    }

    /*
     * KrakenFS: an ioctl/fsctl the file system does not handle is ENOTTY, as on
     * APFS. osxfuse answered EINVAL here and EIO without an open file handle
     * (below); ditto/BOMCopier probes an fsctl on files with Finder info and
     * aborted the copy on EIO.
     */
    if (!fuse_abi_is_op_supported(DTOABI(data), FUSE_IOCTL) ||
        !fuse_implemented(data, FSESS_NOIMPLBIT(IOCTL))) {
        return ENOTTY;
    }

    /* Note: We made sure that IOCTLs are supported by the FUSE server. */

    int param_len = (int)IOCPARM_LEN(cmd);

    struct fuse_vnode_data *fvdat = VTOFUD(vp);
    fufh_type_t fufh_type;
    struct fuse_filehandle *fufh;

    struct fuse_abi_data fioi;
    struct fuse_abi_data fioo;

    struct fuse_dispatcher fdi;
    void *next;

    fufh_type = fuse_filehandle_xlate_from_fflags(ap->a_fflag);
    fufh = &(fvdat->fufh[fufh_type]);

    if (!FUFH_IS_VALID(fufh)) {
        fufh_type = FUFH_RDWR;
        fufh = &(fvdat->fufh[fufh_type]);
        if (!FUFH_IS_VALID(fufh)) {
            fufh = NULL;
        } else {
            /* Falling back to FUFH_RDWR. */
        }
    }

    if (!fufh) {
        /* No open file handle (a path-based fsctl): not an I/O error. */
        return ENOTTY;
    } else {
        /* Using existing fufh of type fufh_type. */
    }

    /*
	 * Note: Linux FUSE IOCTL flags like FUSE_IOCTL_UNRESTRICTED are not
     * supported on macOS. Enabling unrestricted mode by default would result in
     * security implications. We don't trust the FUSE file system
     * implementation. Therefor fall back on restricted mode.
     *
     * - Initialize I/O parameters as encoded in cmd.
     * - RETRY from server is not allowed.
	 */

    fdata_wait_init(data);
    fdisp_init(&fdi, fuse_ioctl_in_sizeof(DATOI(data)) +
               ((cmd & IOC_IN) ? param_len : 0));
    fdisp_make_vp(&fdi, FUSE_IOCTL, vp, context);

    fuse_abi_data_init(&fioi, DATOI(data), fdi.indata);
    next = (char *)fdi.indata + fuse_ioctl_in_sizeof(DATOI(data));

    fuse_ioctl_in_set_fh(&fioi, fufh->fh_id);
    fuse_ioctl_in_set_flags(&fioi, 0);
    fuse_ioctl_in_set_cmd(&fioi, (uint32_t)cmd);
    /*
     * KrakenFS: a_data is a kernel address (the ioctl argument has already
     * been copied in); do not leak it to user space. Restricted ioctls pass
     * their argument in the in/out buffers.
     */
    fuse_ioctl_in_set_arg(&fioi, 0);

    if (cmd & IOC_IN) {
        fuse_ioctl_in_set_in_size(&fioi, param_len);
    } else {
        fuse_ioctl_in_set_in_size(&fioi, 0);
    }

    if (cmd & IOC_OUT) {
        fuse_ioctl_in_set_out_size(&fioi, param_len);
    } else {
        fuse_ioctl_in_set_out_size(&fioi, 0);
    }

    if (cmd & IOC_IN) {
        memcpy(next, ap->a_data, param_len);
    }

    err = fdisp_wait_answ(&fdi);
    if (err) {
        if (err == ENOSYS) {
            fuse_clear_implemented(data, FSESS_NOIMPLBIT(IOCTL));
            err = ENOTTY;
        }
        return err;
    }

    fuse_abi_data_init(&fioo, DATOI(data), fdi.answ);
    next = (char *)fdi.answ + fuse_ioctl_out_sizeof(DATOI(data));
    {
        /*
         * KrakenFS: guard against positive result (would negate to a negative
         * internal errno) and INT32_MIN (signed negation overflow).
         */
        int32_t res = fuse_ioctl_out_get_result(&fioo);
        if (res > 0 || res == INT32_MIN) {
            err = EIO;
        } else {
            err = -res;
        }
    }

    if (!err && (ap->a_command & IOC_OUT)) {
        /*
         * KrakenFS: the reply must contain param_len bytes of output; the
         * original code copied param_len bytes regardless of the reply size.
         */
        if (fdi.iosize < fuse_ioctl_out_sizeof(DATOI(data)) + (size_t)param_len) {
            err = EIO;
        } else {
            memcpy(ap->a_data, next, param_len);
        }
    }

    fuse_ticket_release(fdi.tick);
    return err;
}

#if M_OSXFUSE_ENABLE_KQUEUE

/*
    struct vnop_kqfilt_add_args {
        struct vnodeop_desc  *a_desc;
        vnode_t               a_vp;
        struct knote         *a_kn;
        struct proc          *p;
        vfs_context_t         a_context;
    };
 */
FUSE_VNOP_EXPORT
int
fuse_vnop_kqfilt_add(struct vnop_kqfilt_add_args *ap)
{
    vnode_t       vp = ap->a_vp;
    struct knote *kn = ap->a_kn;

    fuse_trace_printf_vnop();

    if (fuse_isdeadfs(vp)) {
        return ENXIO;
    }

    switch (kn->kn_filter) {
    case EVFILT_READ:
        if (vnode_isreg(vp)) {
            kn->kn_fop = &fuseread_filtops;
        } else {
            return EINVAL;
        }
        break;

    case EVFILT_WRITE:
        if (vnode_isreg(vp)) {
            kn->kn_fop = &fusewrite_filtops;
        } else {
            return EINVAL;
        }
        break;

    case EVFILT_VNODE:
        kn->kn_fop = &fusevnode_filtops;
        break;

    default:
        return 1;
    }

    kn->kn_hook = (caddr_t)vp;
    kn->kn_hookid = vnode_vid(vp);

    /* lock */
    KNOTE_ATTACH(&VTOFUD(vp)->c_knotes, kn);
    /* unlock */

    return 0;
}

/*
    struct vnop_kqfilt_remove_args {
        struct vnodeop_desc  *a_desc;
        vnode_t               a_vp;
        uintptr_t             ident;
        vfs_context_t         a_context;
    };
*/
FUSE_VNOP_EXPORT
int
fuse_vnop_kqfilt_remove(__unused struct vnop_kqfilt_remove_args *ap)
{
    fuse_trace_printf_vnop_novp();

    return ENOTSUP;
}

#endif /* M_OSXFUSE_ENABLE_KQUEUE */

/*
    struct vnop_link_args {
        struct vnodeop_desc  *a_desc;
        vnode_t               a_vp;
        vnode_t               a_tdvp;
        struct componentname *a_cnp;
        vfs_context_t         a_context;
    };
*/
FUSE_VNOP_EXPORT
int
fuse_vnop_link(struct vnop_link_args *ap)
{
    vnode_t               vp      = ap->a_vp;
    vnode_t               tdvp    = ap->a_tdvp;
    struct componentname *cnp     = ap->a_cnp;
    vfs_context_t         context = ap->a_context;

    struct vnode_attr *vap = VTOVA(vp);

    vnode_t tvp = NULL;

    struct fuse_dispatcher  fdi;
    struct fuse_link_in     fli_data;
    struct fuse_abi_data    fli;
    struct fuse_data       *data;

    int err;

    fuse_trace_printf_vnop();

    if (fuse_isdeadfs_fs(vp)) {
        return ENXIO;
    }

    if (vnode_mount(tdvp) != vnode_mount(vp)) {
        return EXDEV;
    }

    if (vap->va_nlink >= FUSE_LINK_MAX) {
        return EMLINK;
    }

    CHECK_BLANKET_DENIAL(vp, context, EPERM);

    data = fuse_get_mpdata(vnode_mount(vp));

    fdata_wait_init(data);

    fuse_abi_data_init(&fli, DATOI(data), &fli_data);

    fuse_link_in_set_oldnodeid(&fli, VTOI(vp));

    fdisp_init(&fdi, 0);
    fuse_internal_newentry_makerequest(vnode_mount(tdvp), VTOI(tdvp), cnp,
                                       FUSE_LINK, fli.fad_data,
                                       fuse_link_in_sizeof(DATOI(data)),
                                       &fdi, context);

    /* Note: fuse_internal_newentry_core releases fdi.tick */
    err = fuse_internal_newentry_core(tdvp, &tvp, cnp, vnode_vtype(vp), &fdi,
                                      context);

    /*
     * KrakenFS (build 8): only times/nlink of tdvp and vp change (identity
     * attributes stay cached). Name caches and tdvp's attributes (build 11:
     * possibly from the answer): see fuse_internal_newentry_core().
     */
    fuse_invalidate_attr_times(vp);

    if (!err) {
#if M_OSXFUSE_ENABLE_BIG_LOCK
        fuse_biglock_unlock(data->biglock);
#endif
        vnode_put(tvp);
#if M_OSXFUSE_ENABLE_BIG_LOCK
        fuse_biglock_lock(data->biglock);
#endif

        FUSE_KNOTE(vp, NOTE_LINK);
        FUSE_KNOTE(tdvp, NOTE_WRITE);
    }

    return err;
}

#if M_OSXFUSE_ENABLE_XATTR
/*
    struct vnop_listxattr_args {
        struct vnodeop_desc *a_desc;
        vnode_t              a_vp;
        uio_t                a_uio;
        size_t              *a_size;
        int                  a_options;
        vfs_context_t        a_context;
    };
*/
FUSE_VNOP_EXPORT
int
fuse_vnop_listxattr(struct vnop_listxattr_args *ap)
{
    vnode_t       vp      = ap->a_vp;
    uio_t         uio     = ap->a_uio;
    vfs_context_t context = ap->a_context;

    struct fuse_dispatcher  fdi;
    struct fuse_abi_data    fgxi;
    struct fuse_abi_data    fgxo;
    struct fuse_data       *data;

    int err = 0;

    fuse_trace_printf_vnop();

    if (fuse_isdeadfs(vp)) {
        return ENXIO;
    }

    if (fuse_vfs_context_issuser(context)) {
        /*
         * Note: Do not block calls by root even if allow_root and allow_other
         * are not set. For details see fuse_vnop_getxattr().
         */
    } else {
        CHECK_BLANKET_DENIAL(vp, context, ENOENT);
    }

    data = fuse_get_mpdata(vnode_mount(vp));

    if (data->dataflags & FSESS_AUTO_XATTR) {
        return ENOTSUP;
    }

    if (!fuse_implemented(data, FSESS_NOIMPLBIT(LISTXATTR))) {
        return ENOTSUP;
    }

    fdisp_init_abi(&fdi, fuse_getxattr_in, data);
    fdisp_make_vp(&fdi, FUSE_LISTXATTR, vp, context);
    fuse_abi_data_init(&fgxi, DATOI(data), fdi.indata);

    if (uio) {
        fuse_getxattr_in_set_size(&fgxi, (uint32_t)uio_resid(uio));
    } else {
        fuse_getxattr_in_set_size(&fgxi, 0);
    }

    err = fdisp_wait_answ(&fdi);
    if (err) {
        if (err == ENOSYS) {
            fuse_clear_implemented(data, FSESS_NOIMPLBIT(LISTXATTR));
            return ENOTSUP;
        }
        return err;
    }

    /* KrakenFS: a_size may be NULL for in-kernel callers. */
    if (uio) {
        if (ap->a_size) {
            *ap->a_size = fdi.iosize;
        }
        if ((user_ssize_t)fdi.iosize > uio_resid(uio)) {
            err = ERANGE;
        } else {
#if M_OSXFUSE_ENABLE_BIG_LOCK
            fuse_biglock_unlock(data->biglock);
#endif
            err = uiomove((char *)fdi.answ, (int)fdi.iosize, uio);
#if M_OSXFUSE_ENABLE_BIG_LOCK
            fuse_biglock_lock(data->biglock);
#endif
        }
    } else {
        fuse_abi_data_init(&fgxo, DATOI(data), fdi.answ);
        if (ap->a_size) {
            *ap->a_size = fuse_getxattr_out_get_size(&fgxo);
        }
    }

    fuse_ticket_release(fdi.tick);

    return err;
}
#endif /* M_OSXFUSE_ENABLE_XATTR */

/*
    struct vnop_lookup_args {
        struct vnodeop_desc  *a_desc;
        vnode_t               a_dvp;
        vnode_t              *a_vpp;
        struct componentname *a_cnp;
        vfs_context_t         a_context;
    };
*/
FUSE_VNOP_EXPORT
int
fuse_vnop_lookup(struct vnop_lookup_args *ap)
{
    vnode_t dvp               = ap->a_dvp;
    vnode_t *vpp              = ap->a_vpp;
    struct componentname *cnp = ap->a_cnp;
    vfs_context_t context     = ap->a_context;

    int nameiop               = cnp->cn_nameiop;
    int flags                 = cnp->cn_flags;
    int wantparent            = flags & (LOCKPARENT|WANTPARENT);
    int islastcn              = flags & ISLASTCN;
    bool isdot                = false;
    bool isdotdot             = false;
    mount_t mp                = vnode_mount(dvp);

    int err                   = 0;
    int lookup_err            = 0;
    vnode_t vp                = NULL;

    struct fuse_dispatcher fdi;
    enum   fuse_opcode     op;

    uint64_t nodeid;

    struct fuse_abi_data  fgi;
    struct fuse_data     *data;
    struct fuse_abi_data  feo;
    struct fuse_abi_data  fattr;

    /* KrakenFS (build 8): the kext's negative name cache (fuse_node.c). */
    bool     negcache_ok  = false;
    uint64_t negcache_gen = 0;

    *vpp = NULLVP;

    fuse_trace_printf_vnop_novp();

    if (fuse_isdeadfs(dvp)) {
        *ap->a_vpp = NULLVP;
        return ENXIO;
    }

    if (fuse_skip_apple_double_mp(mp, cnp->cn_nameptr, cnp->cn_namelen)) {
        return ENOENT;
    }

    if (!vnode_isdir(dvp)) {
        return ENOTDIR;
    }

    if (islastcn && vfs_isrdonly(mp) && (nameiop != LOOKUP)) {
        return EROFS;
    }

    if (cnp->cn_namelen > FUSE_KFS_MAXNAMEBYTES) { /* KrakenFS (build 10): bytes, see fuse_param.h */
        return ENAMETOOLONG;
    }

    if (flags & ISDOTDOT) {
        isdotdot = true;
    } else if ((cnp->cn_nameptr[0] == '.') && (cnp->cn_namelen == 1)) {
        isdot = true;
    }

    data = fuse_get_mpdata(mp);

    if (isdotdot) {
        /*
         * KrakenFS (build 12): never dereference the unreferenced
         * VTOFUD(dvp)->parentvp pointer before or after fdisp_wait_answ().
         * Use dvp's own parent_nodeid (or FUSE_LOOKUP("..") if dvp has none).
         */
        if (vnode_isvroot(dvp)) {
            nodeid = VTOI(dvp);
            fdisp_init_abi(&fdi, fuse_getattr_in, data);
            op = FUSE_GETATTR;
        } else if (VTOFUD(dvp)->parent_nodeid != 0) {
            nodeid = VTOFUD(dvp)->parent_nodeid;
            fdisp_init_abi(&fdi, fuse_getattr_in, data);
            op = FUSE_GETATTR;
        } else {
            nodeid = VTOI(dvp);
            fdisp_init(&fdi, cnp->cn_namelen + 1);
            op = FUSE_LOOKUP;
        }
        goto calldaemon;
    } else if (isdot) {
        nodeid = VTOI(dvp);
        fdisp_init_abi(&fdi, fuse_getattr_in, data);
        op = FUSE_GETATTR;
        goto calldaemon;
    } else {
        err = fuse_vncache_lookup(dvp, vpp, cnp);
        switch (err) {

        case -1: /* positive match */
            /* We ignore cache hits when trying to create a file.
             * Indeed, the file could have disappeared below us,
             * and we do not want to return EEXIST in that case,
             * so we let the underlying filesystem decide. */
            /*
             * KrakenFS: also ignore (and purge) entries whose entry timeout
             * from the last FUSE_LOOKUP reply has expired.
             */
            if (fuse_isnovncache(*vpp) || (nameiop == CREATE) ||
                fuse_entry_expired(*vpp)) {
                fuse_vncache_purge(*vpp);
#if M_OSXFUSE_ENABLE_BIG_LOCK
                fuse_biglock_unlock(data->biglock);
#endif
                vnode_put(*vpp);
#if M_OSXFUSE_ENABLE_BIG_LOCK
                fuse_biglock_lock(data->biglock);
#endif
                *vpp = NULL;
                FUSE_OSAddAtomic(1, (SInt32 *)&fuse_lookup_cache_overrides);
                break; /* pretend it's a miss */
            }
            FUSE_OSAddAtomic(1, (SInt32 *)&fuse_lookup_cache_hits);
            return 0;

        case 0: /* no match in cache (or aged out) */
            FUSE_OSAddAtomic(1, (SInt32 *)&fuse_lookup_cache_misses);
            break;

        case ENOENT: /* negative match */
             /* fall through */
        default:
             return err;
        }

        /*
         * KrakenFS (build 8): the daemon said this exact name is absent and
         * nothing folding like it has been created in dvp since: answer as the
         * daemon's ENOENT would be answered below (create/rename of the last
         * component: EJUSTRETURN; otherwise ENOENT). The generation is read
         * before the request so that a creation finishing meanwhile prevents
         * the insert after an ENOENT answer.
         */
        /*
         * KrakenFS (build 11): a complete directory (fuse_node.c) in which no
         * name folding like this one was created (or all were removed again):
         * the daemon would answer ENOENT; answer as below. Not counted here:
         * that happens only when a request creating it is about to be sent.
         */
        if (fuse_dir_absent(dvp, cnp->cn_nameptr, (size_t)cnp->cn_namelen)) {
            if ((nameiop == CREATE || nameiop == RENAME) && islastcn) {
                return EJUSTRETURN;
            }
            if (fuse_isnegativevncache_mp(mp) &&
                (cnp->cn_flags & MAKEENTRY) && (nameiop != CREATE)) {
                fuse_vncache_enter(dvp, NULLVP, cnp);
            }
            return ENOENT;
        }

        negcache_ok = fuse_negcache_usable(mp, cnp->cn_nameptr,
                                           (size_t)cnp->cn_namelen);
        if (negcache_ok) {
            if (fuse_negcache_absent(data, VTOI(dvp), cnp->cn_nameptr,
                                     (size_t)cnp->cn_namelen)) {
                if ((nameiop == CREATE || nameiop == RENAME) && islastcn) {
                    return EJUSTRETURN;
                }
                if (fuse_isnegativevncache_mp(mp) &&
                    (cnp->cn_flags & MAKEENTRY) && (nameiop != CREATE)) {
                    fuse_vncache_enter(dvp, NULLVP, cnp);
                }
                return ENOENT;
            }
            negcache_gen = fuse_negcache_gen(data, VTOI(dvp), cnp->cn_nameptr,
                                             (size_t)cnp->cn_namelen);
        }
    }

    nodeid = VTOI(dvp);
    fdisp_init(&fdi, cnp->cn_namelen + 1);
    op = FUSE_LOOKUP;

calldaemon:
    fdisp_make(&fdi, op, mp, nodeid, context);

    if (op == FUSE_LOOKUP) {
        memcpy(fdi.indata, cnp->cn_nameptr, cnp->cn_namelen);
        ((char *)fdi.indata)[cnp->cn_namelen] = '\0';
    } else if (op == FUSE_GETATTR) {
        fuse_abi_data_init(&fgi, DATOI(data), fdi.indata);
        fuse_getattr_in_set_getattr_flags(&fgi, 0);
        fuse_getattr_in_set_fh(&fgi, 0);
    }

    lookup_err = fdisp_wait_answ(&fdi);

    if ((op == FUSE_LOOKUP) && !lookup_err) { /* lookup call succeeded */
        fuse_abi_data_init(&feo, DATOI(data), fdi.answ);
        nodeid = fuse_entry_out_get_nodeid(&feo);
        if (!nodeid) {
            fdi.answ_stat = ENOENT; /* XXX: negative_timeout case */
            lookup_err = ENOENT;

            fuse_ticket_release(fdi.tick);
            fdi.tick = NULL;
        } else if (nodeid == FUSE_ROOT_ID && !isdotdot) {
            lookup_err = EINVAL;

            fuse_ticket_release(fdi.tick);
            fdi.tick = NULL;
        }
    } else {
        feo.fad_data = NULL;
    }

    /*
     * If we get (lookup_err != 0), that means we didn't find what we were
     * looking for. This can still be OK if we're creating or renaming and
     * are at the end of the pathname.
     */

    if (lookup_err &&
        (!fdi.answ_stat || lookup_err != ENOENT || op != FUSE_LOOKUP)) {
        return lookup_err;
    }

    /* lookup_err, if non-zero, must be ENOENT at this point */

    if (lookup_err) {

        /* KrakenFS (build 8): remember the absent name (op is FUSE_LOOKUP here). */
        if (negcache_ok) {
            fuse_negcache_enter(data, VTOI(dvp), cnp->cn_nameptr,
                                (size_t)cnp->cn_namelen, negcache_gen);
        }

        if ((nameiop == CREATE || nameiop == RENAME) && islastcn
            /* && directory dvp has not been removed */) {

            /*
             * EROFS case has already been covered.
             *
             * if (vfs_isrdonly(mp)) {
             *     err = EROFS;
             *     goto out;
             * }
             */

            err = EJUSTRETURN;
            goto out;
        }

        if (fuse_isnegativevncache_mp(mp)) {
            if ((cnp->cn_flags & MAKEENTRY) && (nameiop != CREATE)) {
                fuse_vncache_enter(dvp, NULLVP, cnp);
            }
        }

        err = ENOENT;
        goto out;

    } else {

        /* !lookup_err */

        struct fuse_abi_data fao;

        fuse_abi_data_init(&fao, DATOI(data), NULL);
        if (op == FUSE_GETATTR) {
            fuse_abi_data_init(&fao, DATOI(data), fdi.answ);
            fuse_abi_data_init(&fattr, fao.fad_version, fuse_attr_out_get_attr(&fao));
        } else {
            fuse_abi_data_init(&fattr, feo.fad_version, fuse_entry_out_get_attr(&feo));
        }

        /* Sanity check(s) */

        if ((fuse_attr_get_mode(&fattr) & S_IFMT) == 0) {
            err = EIO;
            goto out;
        }

        if ((nameiop == RENAME) && islastcn && wantparent) {

            if (isdot) {
                err = EISDIR;
                goto out;
            }
            if (isdotdot) {
                err = EINVAL;
                goto out;
            }

            if ((err = fuse_vget_i(&vp, 0 /* flags */, &feo, cnp, dvp, mp,
                                   context))) {
                goto out;
            }

            *vpp = vp;

            goto out;
        }

        if (isdotdot) {
            if (vnode_isvroot(dvp)) {
                err = vnode_get(dvp);
                if (err == 0) {
                    *vpp = dvp;
                }
            } else if (op == FUSE_LOOKUP) {
                if (nodeid == FUSE_ROOT_ID) {
                    err = fuse_vfsop_root(mp, &vp, context);
                } else {
                    err = FSNodeGetOrCreateFileVNodeByID(&vp, 0, &feo, mp,
                                                         NULLVP, context, NULL);
                }
                if (err == 0) {
                    VTOFUD(vp)->nlookup++;
                    VTOFUD(dvp)->parentvp = vp;
                    VTOFUD(dvp)->parent_nodeid = nodeid;
                    *vpp = vp;
                }
            } else if (nodeid == FUSE_ROOT_ID) {
                /*
                 * KrakenFS (build 12): acquire the root vnode cleanly via
                 * fuse_vfsop_root() rather than touching data->rootvp without
                 * a vnode_ref().
                 */
                err = fuse_vfsop_root(mp, &vp, context);
                if (err == 0) {
                    VTOFUD(dvp)->parentvp = vp;
                    *vpp = vp;
                }
            } else {
                /*
                 * KrakenFS (build 12): safely acquire the parent vnode via the
                 * hash table (skipping revoked vnodes, using vnode_getwithvid
                 * under gHashMutex). If the parent vnode was recycled or
                 * revoked meanwhile, resolve ".." via FUSE_LOOKUP("..") and
                 * propagate any error without fabricating generation = 0.
                 */
                HNodeRef phn = NULL;
                vp = NULLVP;
                err = HNodeLookupRealQuickIfExists(data->fdev, nodeid, 0,
                                                   &phn, &vp);
                if (err != 0) {
                    struct fuse_dispatcher fdi2;
                    int err2;

                    fdisp_init(&fdi2, 3);
                    fdisp_make(&fdi2, FUSE_LOOKUP, mp, VTOI(dvp), context);
                    memcpy(fdi2.indata, "..", 3);
                    err2 = fdisp_wait_answ(&fdi2);
                    if (err2 != 0) {
                        err = err2;
                    } else {
                        struct fuse_abi_data feo2;
                        uint64_t nid2;

                        fuse_abi_data_init(&feo2, DATOI(data), fdi2.answ);
                        nid2 = fuse_entry_out_get_nodeid(&feo2);
                        if (nid2 == 0) {
                            err = ENOENT;
                        } else if (nid2 == FUSE_ROOT_ID) {
                            err = fuse_vfsop_root(mp, &vp, context);
                            if (err == 0) {
                                VTOFUD(vp)->nlookup++;
                                VTOFUD(dvp)->parent_nodeid = FUSE_ROOT_ID;
                            }
                        } else {
                            err = FSNodeGetOrCreateFileVNodeByID(&vp, 0,
                                                                 &feo2, mp,
                                                                 NULLVP,
                                                                 context, NULL);
                            if (err == 0) {
                                VTOFUD(vp)->nlookup++;
                                VTOFUD(dvp)->parent_nodeid = nid2;
                            } else {
                                fuse_internal_forget_send(mp, context,
                                                          nid2, 1, &fdi2);
                            }
                        }
                        fuse_ticket_release(fdi2.tick);
                    }
                }
                if (err == 0) {
                    VTOFUD(dvp)->parentvp = vp;
                    *vpp = vp;
                }
            }
        } else if (isdot) { /* nodeid == VTOI(dvp) */
            err = vnode_get(dvp);
            if (err == 0) {
                *vpp = dvp;
            }
        } else {
            if ((err  = fuse_vget_i(&vp, 0 /* flags */, &feo, cnp, dvp,
                                    mp, context))) {
                goto out;
            }
            *vpp = vp;
        }

        /*
         * Do not mess with *vpp's filesize or attributes. Doing so can cause data
         * corruption in case the file is currently being appended.
         *
         * // ATTR_FUDGE_CASE
         * if (vnode_isreg(*vpp) && fuse_isnoubc(vp)) {
         *     VTOFUD(*vpp)->filesize = fuse_attr_get_size(&fattr);
         * }
         *
         * if (op == FUSE_GETATTR) {
         *     cache_attrs(*vpp, fuse_attr_out, &fao);
         * } else {
         *     cache_attrs(*vpp, fuse_entry_out, &feo);
         * }
         */

        /*
         * We do this elsewhere...
         *
         * if (cnp->cn_flags & MAKEENTRY) {
         *     fuse_vncache_enter(dvp, *vpp, cnp);
         * }
         */
    }

out:
    if (!lookup_err) {

        /* No lookup error; need to clean up. */

        if (err) { /* Found inode; exit with no vnode. */
            if (op == FUSE_LOOKUP) {
                fuse_internal_forget_send(vnode_mount(dvp), context,
                                          nodeid, 1, &fdi);
            }
        } else {

            if (!islastcn) {

                int tmpvtype = vnode_vtype(*vpp);

                if ((tmpvtype != VDIR) && (tmpvtype != VLNK)) {
                    err = ENOTDIR;
                }

                /* if (!err && !vnode_mountedhere(*vpp)) { ... */

                if (err) {
#if M_OSXFUSE_ENABLE_BIG_LOCK
                    fuse_biglock_unlock(data->biglock);
#endif
                    vnode_put(*vpp);
#if M_OSXFUSE_ENABLE_BIG_LOCK
                    fuse_biglock_lock(data->biglock);
#endif
                    *vpp = NULL;
                }
            }
        }

        fuse_ticket_release(fdi.tick);
    }

    return err;
}

/*
    struct vnop_mkdir_args {
        struct vnodeop_desc  *a_desc;
        vnode_t               a_dvp;
        vnode_t              *a_vpp;
        struct componentname *a_cnp;
        struct vnode_attr    *a_vap;
        vfs_context_t         a_context;
    };
*/
FUSE_VNOP_EXPORT
int
fuse_vnop_mkdir(struct vnop_mkdir_args *ap)
{
    vnode_t               dvp     = ap->a_dvp;
    vnode_t              *vpp     = ap->a_vpp;
    struct componentname *cnp     = ap->a_cnp;
    struct vnode_attr    *vap     = ap->a_vap;
    vfs_context_t         context = ap->a_context;

    int err = 0;

    struct fuse_data     *data;
    struct fuse_mkdir_in  fmdi_data;
    struct fuse_abi_data  fmdi;

    fuse_trace_printf_vnop_novp();

    if (fuse_isdeadfs_fs(dvp)) {
        return ENXIO;
    }

    CHECK_BLANKET_DENIAL(dvp, context, EPERM);

    data = fuse_get_mpdata(vnode_mount(dvp));

    fdata_wait_init(data);
    fuse_abi_data_init(&fmdi, DATOI(data), &fmdi_data);

    fuse_mkdir_in_set_mode(&fmdi, MAKEIMODE(vap->va_type, vap->va_mode));
    fuse_mkdir_in_set_umask(&fmdi, 0);

    err = fuse_internal_newentry(dvp, vpp, cnp, FUSE_MKDIR, fmdi.fad_data,
                                 fuse_mkdir_in_sizeof(DATOI(data)),
                                 VDIR, context);

    if (err == 0) {
        /*
         * dvp's attributes: see fuse_internal_newentry_core (build 8/11), which
         * also marked the new directory complete (build 11) and initialized its
         * empty xattr/provenance cache (build 12) before it became reachable.
         */
        FUSE_KNOTE(dvp, NOTE_WRITE | NOTE_LINK);
    }

    return err;
}

/*
    struct vnop_mknod_args {
        struct vnodeop_desc  *a_desc;
        vnode_t               a_dvp;
        vnode_t              *a_vpp;
        struct componentname *a_cnp;
        struct vnode_attr    *a_vap;
        vfs_context_t         a_context;
    };
*/
FUSE_VNOP_EXPORT
int
fuse_vnop_mknod(struct vnop_mknod_args *ap)
{
    vnode_t               dvp     = ap->a_dvp;
    vnode_t              *vpp     = ap->a_vpp;
    struct componentname *cnp     = ap->a_cnp;
    struct vnode_attr    *vap     = ap->a_vap;
    vfs_context_t         context = ap->a_context;

    struct fuse_data     *data;
    struct fuse_mknod_in  fmni_data;
    struct fuse_abi_data  fmni;

    int err;

    fuse_trace_printf_vnop_novp();

    if (fuse_isdeadfs_fs(dvp)) {
        return ENXIO;
    }

    CHECK_BLANKET_DENIAL(dvp, context, EPERM);

    data = fuse_get_mpdata(vnode_mount(dvp));

    fdata_wait_init(data);
    fuse_abi_data_init(&fmni, DATOI(data), &fmni_data);

    fuse_mknod_in_set_mode(&fmni, MAKEIMODE(vap->va_type, vap->va_mode));
    fuse_mknod_in_set_rdev(&fmni, vap->va_rdev);
    fuse_mknod_in_set_umask(&fmni, 0);

    err = fuse_internal_newentry(dvp, vpp, cnp, FUSE_MKNOD, fmni.fad_data,
                                 fuse_mknod_in_sizeof(DATOI(data)),
                                 vap->va_type, context);

    if (err == 0) {
        /* dvp's attributes & new node xattr cache: see fuse_internal_newentry_core (build 8/11/12). */
        FUSE_KNOTE(dvp, NOTE_WRITE);
    }

    return err;
}

/*
    struct vnop_mmap_args {
        struct vnodeop_desc *a_desc;
        vnode_t              a_vp;
        int                  a_fflags;
        vfs_context_t        a_context;
    };
*/
FUSE_VNOP_EXPORT
int
fuse_vnop_mmap(struct vnop_mmap_args *ap)
{
    vnode_t       vp      = ap->a_vp;
    int           fflags  = ap->a_fflags;
    vfs_context_t context = ap->a_context;

    struct fuse_vnode_data *fvdat = VTOFUD(vp);
    struct fuse_filehandle *fufh = NULL;
    fufh_type_t fufh_type = fuse_filehandle_xlate_from_mmap(fflags);

    int err = 0;
    int deleted = 0;
    int retried = 0;
    int preflight = 0;

    fuse_trace_printf_vnop();

    if (fuse_isdeadfs_fs(vp)) {
        return ENXIO;
    }

    if (fuse_isdirectio(vp)) {
        return ENODEV;
    }

    CHECK_BLANKET_DENIAL(vp, context, ENOENT);

    if (fufh_type == FUFH_INVALID) { /* nothing to do */
        return 0;
    }

    /* XXX: For PROT_WRITE, we should only care if file is mapped MAP_SHARED. */

retry:
    fufh = &(fvdat->fufh[fufh_type]);

    if (FUFH_IS_VALID(fufh)) {
        FUFH_USE_INC(fufh);
        FUSE_OSAddAtomic(1, (SInt32 *)&fuse_fh_reuse_count);
        goto out;
    }

    if (!deleted && !preflight) {
#if M_OSXFUSE_ENABLE_BIG_LOCK
        struct fuse_data *data = fuse_get_mpdata(vnode_mount(vp));

        /*
         * fuse_filehandle_preflight_status eventually calls vnode_authorize
         * which might call VNOP_GETATTR. Release biglock and fusenode lock to
         * prevent a deadlock.
         *
         * Releasing the fusenode lock during a vnop is dangerous, but it is
         * considered safe at this point:
         *
         * - fufh_type is determined by fflags which is not going to change.
         * - We make sure that no other thread opens the file while the
         *   fusenode lock is released before proceeding.
         */
        fuse_biglock_unlock(data->biglock);
        fuse_nodelock_unlock(fvdat);
#endif
        /*
         * KrakenFS: pass NULLVP as the directory: vnode_authorize() only uses
         * it for KAUTH_VNODE_DELETE, and parentvp is not referenced by us.
         */
        err = fuse_filehandle_preflight_status(vp, NULLVP,
                                               context, fufh_type);
#if M_OSXFUSE_ENABLE_BIG_LOCK
        /*
         * KrakenFS: must not fail (the wrapper unlocks the node lock and the
         * biglock when we return), hence FUSEFS_FORCE_LOCK.
         */
        fuse_nodelock_lock(fvdat, FUSEFS_FORCE_LOCK);
        fuse_biglock_lock(data->biglock);
#endif

        if (err == ENOENT) {
            deleted = 1;
            err = 0;
        }

#if M_OSXFUSE_ENABLE_BIG_LOCK
        /*
         * Make sure that no other thread created a valid file handle by calling
         * fuse_filehandle_get while the fusenode lock was released. Calling
         * fuse_filehandle_get on a valid file handle results in a kernel panic.
         */
        preflight = 1;
        goto retry;
#endif
    }
    preflight = 0;

#if FUSE_DEBUG
    fuse_preflight_log(vp, fufh_type, err, "mmap");
#endif /* FUSE_DEBUG */

    if (!err) {
        err = fuse_filehandle_get(vp, context, fufh_type, 0 /* mode */);
    }

    if (err) {
        /*
         * XXX: This is a kludge because xnu doesn't tell us whether this
         *      is a MAP_SHARED or MAP_PRIVATE mapping. If we want shared
         *      library mapping to go well, we need to do this.
         */
        if (!retried && (err == EACCES) &&
            ((fufh_type == FUFH_RDWR) || (fufh_type == FUFH_WRONLY))) {
            IOLog("krakenfs: filehandle_get retrying (type=%d, err=%d)\n",
                  fufh_type, err);
            fufh_type = FUFH_RDONLY;
            retried = 1;
            goto retry;
        } else {
            IOLog("krakenfs: filehandle_get failed in mmap (type=%d, err=%d)\n",
                  fufh_type, err);
        }
        return EPERM;
    }

out:

    return 0;
}

/*
    struct vnop_mnomap_args {
        struct vnodeop_desc *a_desc;
        vnode_t              a_vp;
        vfs_context_t        a_context;
    };
*/
FUSE_VNOP_EXPORT
int
fuse_vnop_mnomap(struct vnop_mnomap_args *ap)
{
    vnode_t vp = ap->a_vp;

    fuse_trace_printf_vnop();

    if (fuse_isdeadfs(vp)) {
        return 0;
    }

    if (fuse_isdirectio(vp)) {
        /*
         * ubc_unmap() doesn't care about the return value.
         */
        return ENODEV;
    }

    /*
     * munmap(2) states:
     *
     *   If the mapping maps data from a file (MAP_SHARED), then the memory will
     *   eventually be written back to disk if it's dirty. This will happen
     *   automatically at some point in the future (implementation dependent).
     *
     * In our case this point is now. Maintaining a consistent file state on the
     * backing storage is important if we are dealing with distributed file
     * systems.
     *
     * Note:
     *
     * fuse_vnop_mnomap() is called when there are no more references to the
     * file's mapped data. In other words, we have no definate way of knowing
     * when a particular process unmaps a file since the file's data might
     * still be referenced by other processes (MAP_SHARED).
     *
     * Calling ubc_msync() in fuse_vnop_close() is not going to help because
     * the close(2) system call does not unmap the file. See mmap(2).
     *
     * Since vnop mnomap is considered a hint, returned errors are being
     * ignored. See ubc_unmap(). As a result ubc_msync() might fail without the
     * error being propagated back to user space.
     */

#if M_OSXFUSE_ENABLE_BIG_LOCK
    struct fuse_data *data = fuse_get_mpdata(vnode_mount(vp));
    fuse_biglock_unlock(data->biglock);
#endif
    (void)ubc_msync(vp, (off_t)0, ubc_getsize(vp), NULL, UBC_PUSHDIRTY);
#if M_OSXFUSE_ENABLE_BIG_LOCK
    fuse_biglock_lock(data->biglock);
#endif

    /*
     * Earlier, we used to go through our vnode's fufh list here, doing
     * something like the following:
     *
     * for (type = 0; type < FUFH_MAXTYPE; type++) {
     *     fufh = &(fvdat->fufh[type]);
     *     if ((fufh->fufh_flags & FUFH_VALID) &&
     *         (fufh->fufh_flags & FUFH_MAPPED)) {
     *         fufh->fufh_flags &= ~FUFH_MAPPED;
     *         if (fufh->open_count == 0) {
     *             (void)fuse_filehandle_put(vp, context, type,
     *                                       FUSE_OP_BACKGROUNDED);
     *         }
     *     }
     * }
     *
     * Now, cleanup is all taken care of in vnop_inactive/reclaim.
     */

    return 0;
}

/*
    struct vnop_offtoblk_args {
        struct vnodeop_desc *a_desc;
        vnode_t              a_vp;
        off_t                a_offset;
        daddr64_t           *a_lblkno;
    };
*/
FUSE_VNOP_EXPORT
int
fuse_vnop_offtoblk(struct vnop_offtoblk_args *ap)
{
    vnode_t    vp        = ap->a_vp;
    off_t      offset    = ap->a_offset;
    daddr64_t *lblknoPtr = ap->a_lblkno;

    struct fuse_data *data;

    fuse_trace_printf_vnop();

    if (fuse_isdeadfs(vp)) {
        return ENXIO;
    }

    data = fuse_get_mpdata(vnode_mount(vp));

    *lblknoPtr = offset / data->blocksize;

    return 0;
}

/*
    struct vnop_open_args {
        struct vnodeop_desc *a_desc;
        vnode_t              a_vp;
        int                  a_mode;
        vfs_context_t        a_context;
    };
*/
FUSE_VNOP_EXPORT
int
fuse_vnop_open(struct vnop_open_args *ap)
{
    vnode_t       vp      = ap->a_vp;
    int           mode    = ap->a_mode;
    vfs_context_t context = ap->a_context;

    bool blanket_allow = false;

    fufh_type_t             fufh_type;
    struct fuse_vnode_data *fvdat;
    struct fuse_filehandle *fufh = NULL;
    struct fuse_filehandle *fufh_rw = NULL;

    int error, isdir = 0;
    uint32_t events = 0;
    bool fresh_fh = false;

    struct fuse_data *data = fuse_get_mpdata(vnode_mount(vp));

    fuse_trace_printf_vnop();

    if (fuse_isdeadfs(vp)) {
        return ENXIO;
    }

#if !M_OSXFUSE_ENABLE_FIFOFS
    if (vnode_isfifo(vp)) {
        return EPERM;
    }
#endif

    if (fuse_vfs_context_issuser(context)) {
        /*
         * Note: Do not block calls from syspolicyd even if allow_root and
         * allow_other are not set. For details see fuse_vnop_getxattr().
         */

        char name[MAXCOMLEN + 1];
        proc_selfname(name, sizeof(name));
        blanket_allow = strncmp(name, "syspolicyd", sizeof("syspolicyd")) == 0;
    }

    if (!blanket_allow) {
        CHECK_BLANKET_DENIAL(vp, context, ENOENT);
    }

    fvdat = VTOFUD(vp);

    if (vnode_isdir(vp)) {
        isdir = 1;
    }

    if (isdir) {
        fufh_type = FUFH_RDONLY;
    } else {
        fufh_type = fuse_filehandle_xlate_from_fflags(mode);
    }

    fufh = &(fvdat->fufh[fufh_type]);

    if (!isdir && (fvdat->flag & FN_CREATING)) {

        fuse_lck_mtx_lock(fvdat->createlock);

        if (fvdat->flag & FN_CREATING) { // check again
            if (fvdat->creator == current_thread()) {

                /*
                 * For testing the race condition we want to prevent here,
                 * try something like the following:
                 *
                 *     int dummyctr = 0;
                 *
                 *     for (; dummyctr < 2048000000; dummyctr++);
                 */

                fufh_rw = &(fvdat->fufh[FUFH_RDWR]);

                fufh->open_flags = fufh_rw->open_flags;
                fufh->fuse_open_flags = fufh_rw->fuse_open_flags;
                fufh->fh_id = fufh_rw->fh_id;

                /* Note that fufh_rw can be the same as fufh! Order is key. */
                fufh_rw->open_count = 0;
                fufh->open_count = 1;

                /*
                 * Creator has picked up stashed handle and moved it to the
                 * fufh_type slot.
                 */

                fvdat->flag &= ~FN_CREATING;

                fuse_lck_mtx_unlock(fvdat->createlock);
                fuse_wakeup((caddr_t)fvdat->creator); // wake up all
                goto ok; /* return 0 */
            } else {

                /* Contender is going to sleep now. */

#if M_OSXFUSE_ENABLE_BIG_LOCK
                /*
                 * We assume, that a call to fuse_vnop_create is always
                 * followed by a call to fuse_vnop_open by the same thread.
                 *
                 * Once fuse_vnop_create returns, the vnode of the new file is
                 * accessible in subsequent fuse_vnop_lookup calls. This allows
                 * contenders to look up the vnode and try to open the file
                 * between the call to fuse_vnop_create and fuse_vnop_open.
                 * Contenders are prevented from completing the call to
                 * fuse_vnop_open as long as the flag FN_CREATING is set.
                 *
                 * Release biglock and fusenode lock before going to sleep, to
                 * allow the creator to enter fuse_vnop_open, clear the flag
                 * FN_CREATING and wake up the contenders. Releasing the
                 * fusenode lock during a vnop is dangerous, but it is
                 * considered safe at this point:
                 *
                 * - fufh_type is determined by the type of the vnode, which is
                 *   not going to change.
                 * - fufh points to the file handle determined by fufh_type and
                 *   is verified after the contender is woken up.
                 */
                fuse_biglock_unlock(data->biglock);
                fuse_nodelock_unlock(VTOFUD(vp));
#endif
                error = fuse_msleep(fvdat->creator, fvdat->createlock,
                                    PDROP | PINOD | PCATCH, "fuse_open", NULL, NULL);
#if M_OSXFUSE_ENABLE_BIG_LOCK
                /*
                 * KrakenFS: must not fail (the wrapper unlocks the node lock
                 * and the biglock when we return), hence FUSEFS_FORCE_LOCK.
                 */
                fuse_nodelock_lock(VTOFUD(vp), FUSEFS_FORCE_LOCK);
                fuse_biglock_lock(data->biglock);
#endif

                /*
                 * msleep will drop the mutex. since we have PDROP specified,
                 * it will NOT regrab the mutex when it returns.
                 */

                /* Contender is awake now. */

                if (error) {
                    /*
                     * Since we specified PCATCH above, we'll be woken up in
                     * case a signal arrives. The value of error could be
                     * EINTR or ERESTART.
                     */
                    return error;
                }
            }
        } else {
            fuse_lck_mtx_unlock(fvdat->createlock);
            /* Can proceed from here. */
        }
    }

    if (FUFH_IS_VALID(fufh)) {
        FUFH_USE_INC(fufh);
        FUSE_OSAddAtomic(1, (SInt32 *)&fuse_fh_reuse_count);
        goto ok; /* return 0 */
    }

    /*
     * KrakenFS (build 7): with atomic O_TRUNC the daemon truncates on this
     * FUSE_OPEN; write-behind WRITEs issued before must not land after it.
     */
    if ((mode & O_TRUNC) && (data->dataflags & FSESS_ATOMIC_O_TRUNC)) {
        fuse_async_write_drain(vp);
    }

    error = fuse_filehandle_get(vp, context, fufh_type, mode);
    if (error) {
        IOLog("krakenfs: filehandle_get failed in open (type=%d, err=%d)\n",
              fufh_type, error);
        if (error == ENOENT) {
            /* XXX: We could post a FUSE_VNODE_EVENT_DELETE here. */
            fuse_vncache_purge(vp);
        }
        return error;
    }
    fresh_fh = true;

ok:
    /*
     * Doing this here because when a vnode goes inactive, things like
     * no-cache and no-readahead are cleared by the kernel.
     */

    if ((fufh->fuse_open_flags & FOPEN_DIRECT_IO) || (fuse_isdirectio(vp))) {
        /*
         * direct_io for a vnode implies:
         * - no ubc for the vnode
         * - no readahead for the vnode
         * - no vncache for the vnode (handled in lookup)
         * KrakenFS (build 12): do NOT disable nosyncwrites mount-wide for a
         * single direct-I/O file; per-vnode FN_DIRECT_IO already handles it.
         */
#if M_OSXFUSE_ENABLE_BIG_LOCK
        fuse_biglock_unlock(data->biglock);
#endif
        ubc_msync(vp, (off_t)0, ubc_getsize(vp), NULL,
                  UBC_PUSHALL | UBC_INVALIDATE);
        fuse_async_write_drain(vp); /* KrakenFS (build 7): before direct WRITEs */
#if M_OSXFUSE_ENABLE_BIG_LOCK
        fuse_biglock_lock(data->biglock);
#endif
        vnode_setnocache(vp);
        vnode_setnoreadahead(vp);
        fvdat->flag |= FN_DIRECT_IO;
        goto out;

    } else if (fresh_fh && !isdir &&
               !(fufh->fuse_open_flags & (FOPEN_KEEP_CACHE | FOPEN_PURGE_UBC))) {
        /*
         * KrakenFS: Linux FUSE semantics for FOPEN_KEEP_CACHE. The daemon
         * answered a FUSE_OPEN without FOPEN_KEEP_CACHE, i.e. cached file
         * data may be stale: write back dirty pages and drop the cached
         * pages of this file. With FOPEN_KEEP_CACHE the unified buffer cache
         * is kept across opens (osxfuse 3 always kept it unless the osxfuse
         * specific FOPEN_PURGE_UBC flag was set). No vnode events are posted
         * for this implicit purge (FSEvents/Spotlight would otherwise see a
         * "modification" on every open).
         */
#if M_OSXFUSE_ENABLE_BIG_LOCK
        fuse_biglock_unlock(data->biglock);
#endif
        (void)ubc_msync(vp, (off_t)0, ubc_getsize(vp), NULL,
                        UBC_PUSHALL | UBC_INVALIDATE | UBC_SYNC);
        /* KrakenFS (build 7): the daemon's copy must include our writes. */
        fuse_async_write_drain(vp);
#if M_OSXFUSE_ENABLE_BIG_LOCK
        fuse_biglock_lock(data->biglock);
#endif

    } else if (fufh->fuse_open_flags & FOPEN_PURGE_UBC) {
#if M_OSXFUSE_ENABLE_BIG_LOCK
        fuse_biglock_unlock(data->biglock);
#endif
        ubc_msync(vp, (off_t)0, ubc_getsize(vp), NULL,
                  UBC_PUSHALL | UBC_INVALIDATE);
        fuse_async_write_drain(vp); /* KrakenFS (build 7), as above */
#if M_OSXFUSE_ENABLE_BIG_LOCK
        fuse_biglock_lock(data->biglock);
#endif
        fufh->fuse_open_flags &= ~FOPEN_PURGE_UBC;
        events |= FUSE_VNODE_EVENT_WRITE;
        if (fufh->fuse_open_flags & FOPEN_PURGE_ATTR) {
            struct fuse_dispatcher fdi;
            struct fuse_abi_data fgi;

            fuse_invalidate_attr(vp);
            events |= FUSE_VNODE_EVENT_ATTRIB;

            fdisp_init_abi(&fdi, fuse_getattr_in, data);
            fdisp_make_vp(&fdi, FUSE_GETATTR, vp, context);
            fuse_abi_data_init(&fgi, DATOI(data), fdi.indata);

            fuse_getattr_in_set_getattr_flags(&fgi, FUSE_GETATTR_FH);
            fuse_getattr_in_set_fh(&fgi, fufh->fh_id);

            if (fdisp_wait_answ(&fdi)) {
                /*
                 * The request failed. This means we won't be able to detect
                 * remote file changes reliably, until the next successful
                 * FUSE_GETATTR or FUSE_LOOKUP.
                 */
                fvdat->flag |= FN_NO_AUTO_NOTIFY;

            } else {
                struct fuse_abi_data fao;
                struct fuse_abi_data fa;

                fuse_abi_data_init(&fao, DATOI(data), fdi.answ);
                fuse_abi_data_init(&fa, fao.fad_version, fuse_attr_out_get_attr(&fao));

                /* XXX: Could check the sanity/volatility of va_mode here. */
                if ((fuse_attr_get_mode(&fa) & S_IFMT)) {
                    cache_attrs(vp, fuse_attr_out, &fao);

                    off_t new_filesize = fuse_attr_get_size(&fa);
                    if (new_filesize > fvdat->filesize) {
                        events |= FUSE_VNODE_EVENT_EXTEND;
                    }
                    fvdat->filesize = new_filesize;

#if M_OSXFUSE_ENABLE_BIG_LOCK
                    fuse_biglock_unlock(data->biglock);
#endif
                    ubc_setsize(vp, (off_t)new_filesize);
#if M_OSXFUSE_ENABLE_BIG_LOCK
                    fuse_biglock_lock(data->biglock);
#endif

                    fvdat->modify_time.tv_sec = (typeof(fvdat->modify_time.tv_sec))fuse_attr_get_mtime(&fa);
                    fvdat->modify_time.tv_nsec = fuse_attr_get_mtimensec(&fa);

                    fvdat->flag &= ~FN_NO_AUTO_NOTIFY;
                }
                fuse_ticket_release(fdi.tick);
            }
            fufh->fuse_open_flags &= ~FOPEN_PURGE_ATTR;
        }
    }

    if (events) {
        FUSE_KNOTE(vp, events);
        fuse_vnode_notify(vp, events);
    }

    if (fuse_isnoreadahead(vp)) {
        vnode_setnoreadahead(vp);
    }

    if (fuse_isnoubc(vp)) {
        vnode_setnocache(vp);
    }

out:
    return 0;
}

/*
    struct vnop_pagein_args {
        struct vnodeop_desc *a_desc;
        vnode_t              a_vp;
        upl_t                a_pl;
        vm_offset_t          a_pl_offset;
        off_t                a_f_offset;
        size_t               a_size;
        int                  a_flags;
        vfs_context_t        a_context;
    };
*/
FUSE_VNOP_EXPORT
int
fuse_vnop_pagein(struct vnop_pagein_args *ap)
{
    vnode_t       vp        = ap->a_vp;
    upl_t         pl        = ap->a_pl;
    vm_offset_t   pl_offset = ap->a_pl_offset;
    off_t         f_offset  = ap->a_f_offset;
    size_t        size      = ap->a_size;
    int           flags     = ap->a_flags;

    struct fuse_vnode_data *fvdat;
    int err;

#if M_OSXFUSE_ENABLE_BIG_LOCK
    struct fuse_data *data = fuse_get_mpdata(vnode_mount(vp));
#endif

    fuse_trace_printf_vnop();

    if (fuse_isdeadfs(vp) || fuse_isdirectio(vp)) {
        if (!(flags & UPL_NOCOMMIT)) {
            ubc_upl_abort_range(pl, (upl_offset_t)pl_offset, (int)size,
                                UPL_ABORT_FREE_ON_EMPTY | UPL_ABORT_ERROR);
        }
        /*
         * Will cause PAGER_ERROR (pager unable to read or write page).
         */
        return ENOTSUP;
    }

    fvdat = VTOFUD(vp);
    if (!fvdat) {
        return EIO;
    }

#if M_OSXFUSE_ENABLE_BIG_LOCK
    fuse_biglock_unlock(data->biglock);
#endif
    err = cluster_pagein(vp, pl, (upl_offset_t)pl_offset, f_offset, (int)size,
                         fvdat->filesize, flags);
#if M_OSXFUSE_ENABLE_BIG_LOCK
   fuse_biglock_lock(data->biglock);
#endif

    return err;
}

/*
    struct vnop_pageout_args {
        struct vnodeop_desc *a_desc;
        vnode_t              a_vp;
        upl_t                a_pl;
        vm_offset_t          a_pl_offset;
        off_t                a_f_offset;
        size_t               a_size;
        int                  a_flags;
        vfs_context_t        a_context;
    };
*/
FUSE_VNOP_EXPORT
int
fuse_vnop_pageout(struct vnop_pageout_args *ap)
{
    vnode_t       vp        = ap->a_vp;
    upl_t         pl        = ap->a_pl;
    vm_offset_t   pl_offset = ap->a_pl_offset;
    off_t         f_offset  = ap->a_f_offset;
    size_t        size      = ap->a_size;
    int           flags     = ap->a_flags;

    struct fuse_vnode_data *fvdat = VTOFUD(vp);
    int error;

#if M_OSXFUSE_ENABLE_BIG_LOCK
    struct fuse_data *data = fuse_get_mpdata(vnode_mount(vp));
#endif

    fuse_trace_printf_vnop();

    if (fuse_isdeadfs(vp) || fuse_isdirectio(vp)) {
        /* KrakenFS: data paged out to a dead daemon is lost: remember it for fsync/close. */
        if (fuse_isdeadfs(vp)) {
            fuse_record_werror(VTOFUD(vp), EIO);
        }
        if (!(flags & UPL_NOCOMMIT)) {
            ubc_upl_abort_range(pl, (upl_offset_t)pl_offset, (upl_size_t)size,
                                UPL_ABORT_FREE_ON_EMPTY | UPL_ABORT_ERROR);
        }
        /*
         * Will cause PAGER_ERROR (pager unable to read or write page).
         */
        return ENOTSUP;
    }

#if M_OSXFUSE_ENABLE_BIG_LOCK
    fuse_biglock_unlock(data->biglock);
#endif
    error = cluster_pageout(vp, pl, (upl_offset_t)pl_offset, f_offset,
                            (int)size, (off_t)fvdat->filesize, flags);
#if M_OSXFUSE_ENABLE_BIG_LOCK
   fuse_biglock_lock(data->biglock);
#endif

    return error;
}

/*
    struct vnop_pathconf_args {
        struct vnodeop_desc *a_desc;
        vnode_t              a_vp;
        int                  a_name;
        int                 *a_retval;
        vfs_context_t        a_context;
    };
*/
FUSE_VNOP_EXPORT
int
fuse_vnop_pathconf(struct vnop_pathconf_args *ap)
{
    vnode_t        vp        = ap->a_vp;
    int            name      = ap->a_name;
    int           *retvalPtr = ap->a_retval;
    vfs_context_t  context   = ap->a_context;

    int err;

    struct fuse_data *data = fuse_get_mpdata(vnode_mount(vp));

    fuse_trace_printf_vnop();

    if (fuse_isdeadfs(vp)) {
        return ENXIO;
    }

    if (fuse_vfs_context_issuser(context)) {
        /*
         * Note: coreservicesd calls pathconf(2) to determine the maximum
         * supported file size. Do not block calls from root even if allow_root
         * and allow_other are not set.
         */
    } else {
        CHECK_BLANKET_DENIAL(vp, context, ENOENT);
    }

    err = 0;
    switch (name) {
        case _PC_LINK_MAX:
            *retvalPtr = FUSE_LINK_MAX;
            break;
        case _PC_NAME_MAX:
            *retvalPtr = FUSE_MAXNAMLEN;
            break;
        case _PC_PATH_MAX:
            *retvalPtr = MAXPATHLEN;
            break;
        case _PC_PIPE_BUF:
            *retvalPtr = PIPE_BUF;
            break;
        case _PC_CHOWN_RESTRICTED:
            *retvalPtr = 1;
            break;
        case _PC_NO_TRUNC:
            *retvalPtr = 0;
            break;
        case _PC_NAME_CHARS_MAX:
            *retvalPtr = 255;   // chars as opposed to bytes
            break;
        case _PC_CASE_SENSITIVE:
            if (data->dataflags & FSESS_CASE_INSENSITIVE) {
                *retvalPtr = 0;
            } else {
                *retvalPtr = 1;
            }
            break;
        case _PC_CASE_PRESERVING:
            *retvalPtr = 1;
            break;
        case _PC_FILESIZEBITS:
            *retvalPtr = 64;
            break;

        /*
         * _PC_EXTENDED_SECURITY_NP and _PC_AUTH_OPAQUE_NP are handled
         * by the VFS.
         */

        // The following are terminal device stuff that we don't support:

        case _PC_MAX_CANON:
        case _PC_MAX_INPUT:
        case _PC_VDISABLE:
        default:
            err = EINVAL;
            break;
    }

    return err;
}

/*
    struct vnop_read_args {
        struct vnodeop_desc *a_desc;
        vnode_t              a_vp;
        struct uio          *a_uio;
        int                  a_ioflag;
        vfs_context_t        a_context;
    };
*/
FUSE_VNOP_EXPORT
int
fuse_vnop_read(struct vnop_read_args *ap)
{
    vnode_t       vp      = ap->a_vp;
    uio_t         uio     = ap->a_uio;
    int           ioflag  = ap->a_ioflag;
    vfs_context_t context = ap->a_context;

    struct fuse_vnode_data *fvdat;
    struct fuse_data       *data;

    off_t orig_resid;
    off_t orig_offset;

    int err = EIO;

    /*
     * XXX: Locking
     *
     * lock_shared(truncatelock)
     * call the cluster layer (note that we are always block-aligned)
     * lock(nodelock)
     * do cleanup
     * unlock(nodelock)
     * unlock(truncatelock)
     */

    fuse_trace_printf_vnop();

    if (fuse_isdeadfs(vp)) {
        if (!vnode_ischr(vp)) {
            return ENXIO;
        } else {
            return 0;
        }
    }

    if (!vnode_isreg(vp)) {
        if (vnode_isdir(vp)) {
            return EISDIR;
        } else {
            return EPERM;
        }
    }

    /*
     * if (uio_offset(uio) > SOME_MAXIMUM_SIZE) {
     *     return 0;
     * }
     */

    orig_resid = uio_resid(uio);
    if (orig_resid == 0) {
        return 0;
    }

    orig_offset = uio_offset(uio);
    if (orig_offset < 0) {
        return EINVAL;
    }

    fvdat = VTOFUD(vp);
    if (!fvdat) {
        return EINVAL;
    }

    /* Protect against size change here. */

    data = fuse_get_mpdata(vnode_mount(vp));

    if (!fuse_isdirectio(vp)) {
        int res;
        if (fuse_isnoubc(vp)) {
            /* In case we get here through a short cut (e.g. no open). */
            ioflag |= IO_NOCACHE;
        }
#if M_OSXFUSE_ENABLE_BIG_LOCK
        fuse_biglock_unlock(data->biglock);
#endif
        res = cluster_read(vp, uio, fvdat->filesize, ioflag);
#if M_OSXFUSE_ENABLE_BIG_LOCK
        fuse_biglock_lock(data->biglock);
#endif
        return res;
    }

    /* direct_io */
    {
        fufh_type_t             fufh_type = FUFH_RDONLY;
        struct fuse_dispatcher  fdi;
        struct fuse_filehandle *fufh = NULL;
        struct fuse_abi_data    fri;

        fufh = &(fvdat->fufh[fufh_type]);

        if (!FUFH_IS_VALID(fufh)) {
            fufh_type = FUFH_RDWR;
            fufh = &(fvdat->fufh[fufh_type]);
            if (!FUFH_IS_VALID(fufh)) {
                fufh = NULL;
            } else {
                /* Read falling back to FUFH_RDWR. */
            }
        }

        if (!fufh) {
            /* Failing direct I/O because of no fufh. */
            return EIO;
        } else {
            /* Using existing fufh of type fufh_type. */
        }

        fdata_wait_init(data);
        fdisp_init(&fdi, 0);

        while (uio_resid(uio) > 0) {
            fdi.iosize = fuse_read_in_sizeof(DATOI(data));
            fdisp_make_vp(&fdi, FUSE_READ, vp, context);
            fuse_abi_data_init(&fri, DATOI(data), fdi.indata);

            fuse_read_in_set_fh(&fri, fufh->fh_id);
            fuse_read_in_set_offset(&fri, uio_offset(uio));
            fuse_read_in_set_size(&fri, (uint32_t)FUSE_MIN((size_t)uio_resid(uio), VTOVA(vp)->va_iosize));
            fuse_read_in_set_flags(&fri, 0);

            err = fdisp_wait_answ(&fdi);
            if (err) {
                return err;
            }

#if M_OSXFUSE_ENABLE_BIG_LOCK
            fuse_biglock_unlock(data->biglock);
#endif
            err = uiomove(fdi.answ, (int)FUSE_MIN(fuse_read_in_get_size(&fri), fdi.iosize), uio);
#if M_OSXFUSE_ENABLE_BIG_LOCK
            fuse_biglock_lock(data->biglock);
#endif
            if (err) {
                break;
            }

            if (fdi.iosize < fuse_read_in_get_size(&fri)) {
                err = -1;
                break;
            }
        }

        if (fdi.tick) {
            fuse_ticket_release(fdi.tick);
        }

    } /* direct_io */

    return ((err == -1) ? 0 : err);
}

/*
    struct vnop_readdir_args {
        struct vnodeop_desc *a_desc;
        vnode_t              a_vp;
        struct uio          *a_uio;
        int                  a_flags;
        int                 *a_eofflag;
        int                 *a_numdirent;
        vfs_context_t        a_context;
    };
*/
FUSE_VNOP_EXPORT
int
fuse_vnop_readdir(struct vnop_readdir_args *ap)
{
    vnode_t        vp           = ap->a_vp;
    uio_t          uio          = ap->a_uio;
    int            flags        = ap->a_flags;
    __unused int  *eofflagPtr   = ap->a_eofflag;
    int           *numdirentPtr = ap->a_numdirent;
    vfs_context_t  context      = ap->a_context;

    struct fuse_filehandle *fufh = NULL;
    struct fuse_vnode_data *fvdat;
    struct fuse_iov         cookediov;

    int err = 0;

    fuse_trace_printf_vnop();

    if (fuse_isdeadfs(vp)) {
        return ENXIO;
    }

    CHECK_BLANKET_DENIAL(vp, context, EPERM);

    /* No cookies yet. */
    if (flags & (VNODE_READDIR_REQSEEKOFF)) {
        return EINVAL;
    }

#define DE_SIZE (int)(sizeof(struct fuse_dirent))

    if ((uio_iovcnt(uio) > 1) ||
        (uio_resid(uio) < (user_ssize_t)DE_SIZE)) {
        return EINVAL;
    }

    /*
     *  if ((uio_offset(uio) % DE_SIZE) != 0) { ...
     */

    fvdat = VTOFUD(vp);

    fufh = &(fvdat->fufh[FUFH_RDONLY]);

    /*
     * KrakenFS (build 12): pin the directory handle for the duration of
     * fuse_internal_readdir() (FUFH_USE_INC on reuse, or +1 from
     * fuse_filehandle_get()) so concurrent shared-locked readdir calls cannot
     * release the handle underneath another in-flight FUSE_READDIR.
     */
    if (!FUFH_IS_VALID(fufh)) {
        err = fuse_filehandle_get(vp, context, FUFH_RDONLY, 0 /* mode */);
        if (err) {
            IOLog("krakenfs: filehandle_get failed in readdir (err=%d)\n", err);
            return err;
        }
    } else {
        FUFH_USE_INC(fufh);
        FUSE_OSAddAtomic(1, (SInt32 *)&fuse_fh_reuse_count);
    }

#define DIRCOOKEDSIZE FUSE_DIRENT_ALIGN(FUSE_NAME_OFFSET + MAXNAMLEN + 1)

    fiov_init(&cookediov, DIRCOOKEDSIZE);

    err = fuse_internal_readdir(vp, uio, flags, context, fufh, &cookediov,
                                numdirentPtr);

    fiov_teardown(&cookediov);

    FUFH_USE_DEC(fufh);
    if (!FUFH_IS_VALID(fufh)) {
        (void)fuse_filehandle_put(vp, context, FUFH_RDONLY,
                                  FUSE_OP_FOREGROUNDED);
    }

    /* KrakenFS (build 12): do not invalidate attrs on read-only readdir (no atime update). */

    if (err != 0) {
        IOLog("krakenfs: fuse_vnop_readdir failed (err=%d)\n", err);
    }
    return err;
}

/*
    struct vnop_readlink_args {
        struct vnodeop_desc *a_desc;
        vnode_t              a_vp;
        struct uio          *a_uio;
        vfs_context_t        a_context;
    };
*/
FUSE_VNOP_EXPORT
int
fuse_vnop_readlink(struct vnop_readlink_args *ap)
{
    vnode_t       vp      = ap->a_vp;
    uio_t         uio     = ap->a_uio;
    vfs_context_t context = ap->a_context;

    struct fuse_dispatcher fdi;
    int err;

#if M_OSXFUSE_ENABLE_BIG_LOCK
    struct fuse_data *data = fuse_get_mpdata(vnode_mount(vp));
#endif

    fuse_trace_printf_vnop();

    if (fuse_isdeadfs(vp)) {
        return ENXIO;
    }

    CHECK_BLANKET_DENIAL(vp, context, ENOENT);

    if (!vnode_islnk(vp)) {
        return EINVAL;
    }

    err = fdisp_simple_putget_vp(&fdi, FUSE_READLINK, vp, context);
    if (err) {
        return err;
    }

    if (fdi.iosize > 0 && ((char *)fdi.answ)[0] == '/' &&
        (fuse_get_mpdata(vnode_mount(vp))->dataflags & FSESS_JAIL_SYMLINKS)) {
        char *mpth = vfs_statfs(vnode_mount(vp))->f_mntonname;
#if M_OSXFUSE_ENABLE_BIG_LOCK
        fuse_biglock_unlock(data->biglock);
#endif
        err = uiomove(mpth, (int)strlen(mpth), uio);
#if M_OSXFUSE_ENABLE_BIG_LOCK
        fuse_biglock_lock(data->biglock);
#endif
    }

    if (!err) {
#if M_OSXFUSE_ENABLE_BIG_LOCK
        fuse_biglock_unlock(data->biglock);
#endif
        err = uiomove(fdi.answ, (int)fdi.iosize, uio);
#if M_OSXFUSE_ENABLE_BIG_LOCK
        fuse_biglock_lock(data->biglock);
#endif
    }

    fuse_ticket_release(fdi.tick);
    /* KrakenFS (build 12): do not invalidate attrs on read-only readlink (no atime update). */

    return err;
}

/*
    struct vnop_reclaim_args {
        struct vnodeop_desc *a_desc;
        vnode_t              a_vp;
        vfs_context_t        a_context;
    };
*/
FUSE_VNOP_EXPORT
int
fuse_vnop_reclaim(struct vnop_reclaim_args *ap)
{
    vnode_t       vp      = ap->a_vp;
    vfs_context_t context = ap->a_context;

    struct fuse_vnode_data *fvdat = VTOFUD(vp);
    struct fuse_filehandle *fufh = NULL;

    int type;
    HNodeRef hn;

    fuse_trace_printf_vnop();

    if (!fvdat) {
        panic("krakenfs: no vnode data during recycling");
    }

    /*
     * KrakenFS (build 7): no asynchronous write-behind WRITE of this vnode may
     * be outstanding when its node is freed below (their completion updates
     * it) or when xnu finishes the reclaim (vnode_reclaim_internal() panics if
     * v_numoutput != 0). vclean() already pushed and waited (VNOP_FSYNC with
     * MNT_WAIT, ubc_msync(UBC_SYNC)); this makes it explicit. On a dead file
     * system the WRITEs are being failed, so this does not block for long.
     */
    fuse_async_write_drain(vp);

    /*
     * Cannot do early bail out on a dead file system in this case.
     */

    for (type = 0; type < FUFH_MAXTYPE; type++) {
        fufh = &(fvdat->fufh[type]);
        if (FUFH_IS_VALID(fufh)) {
            int open_count = fufh->open_count;
            int aux_count = fufh->aux_count;
            FUFH_USE_RESET(fufh);
            if (vfs_isforce(vnode_mount(vp))) {
                (void)fuse_filehandle_put(vp, context, type,
                                          FUSE_OP_FOREGROUNDED);
            } else {

                /*
                 * This is not a forced unmount. So why is the vnode being
                 * reclaimed if a fufh is valid? Well...
                 *
                 * One reason is that we are dead.
                 *
                 * Another reason is an unmount-time vlush race with ongoing
                 * vnops. Typically happens for a VDIR here.
                 *
                 * More often, the following happened:
                 *
                 *     open()
                 *     mmap()
                 *     close()
                 *     pagein... read... strategy
                 *     done... reclaim
                 */

                if (!fuse_isdeadfs(vp)) {

                    /*
                     * Miselading symptoms (can be seen at unmount time):
                     *
                     * open
                     * close
                     * inactive
                     * open
                     * reclaim <--
                     *
                     */

                    if (open_count != aux_count) {
#if M_OSXFUSE_ENABLE_UNSUPPORTED
                        const char *vname = vnode_getname(vp);
                        IOLog("krakenfs: vnode reclaimed with valid fufh "
                              "(%s type=%d, vtype=%d, open_count=%d, busy=%d, "
                              "aux_count=%d)\n",
                              (vname) ? vname : "?", type, vnode_vtype(vp),
                              open_count, vnode_isinuse(vp, 0), aux_count);
                        if (vname) {
                            vnode_putname(vname);
                        }
#else
                        IOLog("krakenfs: vnode reclaimed with valid fufh "
                              "(type=%d, vtype=%d, open_count=%d, busy=%d, "
                              "aux_count=%d)\n",
                              type, vnode_vtype(vp), open_count,
                              vnode_isinuse(vp, 0), aux_count);
#endif /* M_OSXFUSE_ENABLE_UNSUPPORTED */
                    } /* if counts did not match (both=1 for match currently) */
                    FUSE_OSAddAtomic(1, (SInt32 *)&fuse_fh_zombies);
                } /* !deadfs */

                (void)fuse_filehandle_put(vp, context, type,
                                          FUSE_OP_FOREGROUNDED);

            } /* !forced unmount */
        } /* valid fufh */
    } /* fufh loop */

    if ((!fuse_isdeadfs(vp)) && (fvdat->nlookup)) {
        mount_t mp = vnode_mount(vp);
        struct fuse_data *data = fuse_get_mpdata(mp);
        struct fuse_dispatcher fdi;

        fdata_wait_init(data);
        fdisp_init(&fdi, 0);
        fuse_internal_forget_send(mp, context, VTOI(vp), fvdat->nlookup, &fdi);
        fuse_ticket_release(fdi.tick);
    }

    fuse_vncache_purge(vp);

    /* KrakenFS (build 11): a complete directory's table dies with its vnode. */
    fuse_dir_forget(vp);

    /* KrakenFS (build 12): clear hot xattr negative cache on reclaim. */
    fvdat->absent_xattrs = 0;
    bzero(&fvdat->xattr_valid, sizeof(fvdat->xattr_valid));

    hn = HNodeFromVNode(vp);
    if (HNodeDetachVNode(hn, vp)) {
        FSNodeScrub(fvdat);
        HNodeScrubDone(hn);
        FUSE_OSAddAtomic(-1, (SInt32 *)&fuse_vnodes_current);
    }

    return 0;
}

/*
    struct vnop_remove_args {
        struct vnodeop_desc  *a_desc;
        vnode_t               a_dvp;
        vnode_t               a_vp;
        struct componentname *a_cnp;
        int                   a_flags;
        vfs_context_t         a_context;
    };
*/
FUSE_VNOP_EXPORT
int
fuse_vnop_remove(struct vnop_remove_args *ap)
{
    vnode_t               dvp     = ap->a_dvp;
    vnode_t               vp      = ap->a_vp;
    struct componentname *cnp     = ap->a_cnp;
    int                   flags   = ap->a_flags;
    vfs_context_t         context = ap->a_context;

    int err;

    fuse_trace_printf_vnop();

    if (fuse_isdeadfs_fs(vp)) {
        return ENXIO;
    }

    CHECK_BLANKET_DENIAL(vp, context, ENOENT);

    if (vnode_isdir(vp)) {
        return EPERM;
    }

    /* Check for Carbon delete semantics. */
    if ((flags & VNODE_REMOVE_NODELETEBUSY) && vnode_isinuse(vp, 0)) {
        return EBUSY;
    }

    fuse_vncache_purge(vp);

    err = fuse_internal_remove(dvp, vp, cnp, FUSE_UNLINK, context);

    if (err == 0) {
        FUSE_KNOTE(vp, NOTE_DELETE);
        FUSE_KNOTE(dvp, NOTE_WRITE);
        fuse_vncache_purge(vp);
        /* dvp's attributes: see fuse_internal_remove (build 8/11). */
        /*
         * If we really want, we could...
         * if (!vnode_isinuse(vp, 0)) {
         *     vnode_recycle(vp);
         * }
         */
    }

    return err;
}

#if M_OSXFUSE_ENABLE_XATTR
/*
    struct vnop_removexattr_args {
        struct vnodeop_desc *a_desc;
        vnode_t              a_vp;
        char                *a_name;
        int                  a_options;
        vfs_context_t        a_context;
    };
*/
FUSE_VNOP_EXPORT
int
fuse_vnop_removexattr(struct vnop_removexattr_args *ap)
{
    vnode_t        vp      = ap->a_vp;
    const char    *name    = ap->a_name;
    vfs_context_t  context = ap->a_context;

    struct fuse_dispatcher fdi;
    struct fuse_data      *data;

    mount_t mp;
    size_t  namelen;

    uint64_t agen; /* KrakenFS (build 11) */
    int err = 0;

    fuse_trace_printf_vnop();

    if (fuse_isdeadfs(vp)) {
        return ENXIO;
    }

    CHECK_BLANKET_DENIAL(vp, context, ENOENT);

    if (name == NULL || name[0] == '\0') {
        return EINVAL;  /* invalid name */
    }

    mp = vnode_mount(vp);
    data = fuse_get_mpdata(mp);

    if (fuse_skip_apple_xattr_mp(mp, name)) {
        return EPERM;
    }

    if (data->dataflags & FSESS_AUTO_XATTR) {
        return ENOTSUP;
    }

    if (!fuse_implemented(data, FSESS_NOIMPLBIT(REMOVEXATTR))) {
        return ENOTSUP;
    }

    namelen = strlen(name);

    fdisp_init(&fdi, namelen + 1);
    fdisp_make_vp(&fdi, FUSE_REMOVEXATTR, vp, context);

    memcpy((char *)fdi.indata, name, namelen);
    ((char *)fdi.indata)[namelen] = '\0';

    /* KrakenFS: keep the com.apple.provenance and hot xattr caches current. */
    bool prov = (strcmp(name, KFS_PROVENANCE_XATTR) == 0);
    uint16_t hot_bit = prov ? 0 : kfs_hot_xattr_bit(name);
    if (prov) {
        VTOFUD(vp)->prov_gen++;
        VTOFUD(vp)->prov_state = 0;
    } else if (hot_bit != 0) {
        VTOFUD(vp)->xattr_gen++;
        VTOFUD(vp)->absent_xattrs &= ~hot_bit;
    }

    agen = fuse_attr_gen_get(VTOFUD(vp)); /* KrakenFS (build 11) */

    err = fdisp_wait_answ(&fdi);
    if (!err) {
        if (prov) {
            VTOFUD(vp)->prov_state = 1;
        }
        VTOFUD(vp)->c_flag |= C_TOUCH_CHGTIME;
        /*
         * KrakenFS (build 8): the daemon sets ctime only (build 11: with
         * kfs_attr_reply the answer carries vp's attributes after the change).
         */
        if (!(fdi.iosize == fuse_attr_out_sizeof(DATOI(data)) &&
              fuse_attr_reply(vp, fdi.answ, agen, true))) {
            fuse_invalidate_attr_times(vp);
        }
        fuse_ticket_release(fdi.tick);
        FUSE_KNOTE(vp, NOTE_ATTRIB);
    } else {
        /* KrakenFS (build 11): a failed request may still have changed vp. */
        fuse_invalidate_attr_times(vp);
        if (err == ENOSYS) {
            fuse_clear_implemented(data, FSESS_NOIMPLBIT(REMOVEXATTR));
            return ENOTSUP;
        }
    }

    return err;
}
#endif /* M_OSXFUSE_ENABLE_XATTR */

/*
    struct vnop_rename_args {
        struct vnodeop_desc  *a_desc;
        vnode_t               a_fdvp;
        vnode_t               a_fvp;
        struct componentname *a_fcnp;
        vnode_t               a_tdvp;
        vnode_t               a_tvp;
        struct componentname *a_tcnp;
        vfs_context_t         a_context;
    };
*/
/*
 * rename(2) and (KrakenFS, build 10) renamex_np(2): `flags` 0, VFS_RENAME_EXCL
 * (the daemon refuses an existing target inside its transaction) or
 * VFS_RENAME_SWAP (fvp and tvp exchange their names; nothing is deleted).
 */
static int
fuse_rename_common(vnode_t fdvp, vnode_t fvp, struct componentname *fcnp,
                   vnode_t tdvp, vnode_t tvp, struct componentname *tcnp,
                   uint32_t flags, vfs_context_t context)
{
    int err = 0;
    bool swap = (flags & VFS_RENAME_SWAP) != 0;

    fuse_trace_printf_vnop_novp();

    if (fuse_isdeadfs_fs(fdvp)) {
        return ENXIO;
    }

    CHECK_BLANKET_DENIAL(fdvp, context, ENOENT);

    fuse_vncache_purge(fvp);
    if (swap && tvp != NULLVP) {
        fuse_vncache_purge(tvp);
    }

    err = fuse_internal_rename(fdvp, fvp, fcnp, tdvp, tvp, tcnp, flags, context);
    if (err == ENOSYS) {
        err = ENOTSUP; /* a daemon without FUSE_RENAME2 */
    }

    if (err == 0) {
        /* Attributes of fdvp/tdvp: see fuse_internal_rename (build 8/11). */
        FUSE_KNOTE(fdvp, NOTE_WRITE);
        if (tdvp != fdvp) {
            FUSE_KNOTE(tdvp, NOTE_WRITE);
        }
    }

    if (swap) {
        /* Both nodes keep existing under each other's name. */
        if (err == 0) {
            if (vnode_isdir(fvp) || (tvp != NULLVP && vnode_isdir(tvp))) {
                fuse_vncache_purge(fdvp);
                fuse_vncache_purge(tdvp);
            }
            FUSE_KNOTE(fvp, NOTE_RENAME);
            if (tvp != NULLVP) {
                FUSE_KNOTE(tvp, NOTE_RENAME);
            }
        }
        return err;
    }

    if (tvp != NULLVP) {
        if (tvp != fvp) {
            fuse_vncache_purge(tvp);
            FUSE_KNOTE(tvp, NOTE_DELETE);
        }
        if (err == 0) {

            /*
             * If we want the file to just "disappear" from the standpoint
             * of those who might have it open, we can do a revoke/recycle
             * here. Otherwise, don't do anything. Only doing a recycle will
             * make our fufh-checking code in reclaim unhappy, leading us to
             * proactively panic.
             */

            /*
             * 1. revoke
             * 2. recycle
             */
        }
    }

    if (vnode_isdir(fvp)) {
        if ((tvp != NULLVP) && vnode_isdir(tvp)) {
            fuse_vncache_purge(tdvp);
        }
        fuse_vncache_purge(fdvp);
    }

    /*
     * KrakenFS (build 8): after all purges, enter the new name for the moved
     * node, as a FUSE_LOOKUP of it would: the daemon stored exactly tcnp's
     * spelling, pointing to fvp's inode (store rename: add_dirent(to_name)),
     * and a lookup resolves the exact spelling first. Only while the entry
     * timeout of fvp's last LOOKUP/CREATE reply lasts (a zero timeout never
     * lets a name be cached) and unless the mount disables name caching. XNU's
     * rename updates the vnode's name/parent afterwards
     * (vnode_update_identity with PARENT|NAME, verified: never CACHE/PURGE),
     * which leaves this entry in place. Names folding like the target are no
     * longer absent: XNU negative entries of tdvp go (negative_vncache only);
     * the kext's own cache was updated in fuse_internal_rename().
     */
    if (err == 0) {
        fuse_vncache_purge_negatives(tdvp);
        if (!fuse_isnovncache_mp(vnode_mount(tdvp)) && !fuse_entry_expired(fvp)) {
            fuse_vncache_enter(tdvp, fvp, tcnp);
        }
    }

    if (err == 0) {
        FUSE_KNOTE(fvp, NOTE_RENAME);
    }

    return err;
}

FUSE_VNOP_EXPORT
int
fuse_vnop_rename(struct vnop_rename_args *ap)
{
    return fuse_rename_common(ap->a_fdvp, ap->a_fvp, ap->a_fcnp, ap->a_tdvp,
                              ap->a_tvp, ap->a_tcnp, 0, ap->a_context);
}

/*
 * KrakenFS (build 10): renamex_np(2). RENAME_EXCL and RENAME_SWAP go to the
 * daemon as FUSE_RENAME2 on mounts whose daemon handles it (kfs_renamex);
 * RENAME_SECLUDE and anything else: ENOTSUP, as before.
 */
FUSE_VNOP_EXPORT
int
fuse_vnop_renamex(struct vnop_renamex_args *ap)
{
    uint32_t flags = ap->a_flags;
    struct fuse_data *data = fuse_get_mpdata(vnode_mount(ap->a_fdvp));

    if (flags == 0) {
        return fuse_rename_common(ap->a_fdvp, ap->a_fvp, ap->a_fcnp, ap->a_tdvp,
                                  ap->a_tvp, ap->a_tcnp, 0, ap->a_context);
    }
    if (data == NULL || !(data->mountaltflags & FUSE_MOPT_KFS_RENAMEX) ||
        (flags & ~(uint32_t)(VFS_RENAME_SWAP | VFS_RENAME_EXCL))) {
        return ENOTSUP;
    }
    if ((flags & VFS_RENAME_SWAP) && (flags & VFS_RENAME_EXCL)) {
        return EINVAL;
    }
    if ((flags & VFS_RENAME_SWAP) && ap->a_tvp == NULLVP) {
        return ENOENT;
    }
    return fuse_rename_common(ap->a_fdvp, ap->a_fvp, ap->a_fcnp, ap->a_tdvp,
                              ap->a_tvp, ap->a_tcnp, flags, ap->a_context);
}

/*
 * KrakenFS (build 10): before a directory clone, every file of the mount
 * hands its dirty pages to the daemon (which clones what it has).
 */
static int
fuse_clone_flush_callback(vnode_t vp, void *cargs)
{
    int *errp = (int *)cargs;

    if (vnode_isreg(vp)) {
        fuse_async_write_drain(vp);
        if (vnode_hasdirtyblks(vp)) {
            int ferr = ubc_msync(vp, (off_t)0, ubc_getsize(vp), NULL,
                                 UBC_PUSHDIRTY | UBC_SYNC);
            if (ferr && errp && *errp == 0) {
                *errp = ferr;
            }
        }
        fuse_async_write_drain(vp);
    }
    return (errp && *errp) ? VNODE_RETURNED_DONE : VNODE_RETURNED;
}

/*
 * KrakenFS (build 10): clonefile(2) / fclonefileat(2) of a file, symlink or
 * directory tree on mounts whose daemon handles FUSE_KFS_CLONEFILE
 * (kfs_clone). The daemon makes the copy from its store: shared chunks, no
 * data written (a just-written source is copied), so the source's data still
 * in this kernel is pushed to it first (for a directory: every dirty file of
 * the mount). The new node comes back like a LINK's. The attributes XNU
 * prepared (the source's mode and flags, the caller as owner) travel with the
 * request; the daemon copies the extended attributes and times.
 */
FUSE_VNOP_EXPORT
int
fuse_vnop_clonefile(struct vnop_clonefile_args *ap)
{
    vnode_t               fvp     = ap->a_fvp;
    vnode_t               dvp     = ap->a_dvp;
    vnode_t              *vpp     = ap->a_vpp;
    struct componentname *cnp     = ap->a_cnp;
    struct vnode_attr    *vap     = ap->a_vap;
    vfs_context_t         context = ap->a_context;

    mount_t mp = vnode_mount(dvp);
    struct fuse_data *data;
    struct fuse_kfs_clonefile_in fci;
    enum vtype vtyp = vnode_vtype(fvp);
    int err;

    fuse_trace_printf_vnop();

    if (fuse_isdeadfs_fs(dvp)) {
        return ENXIO;
    }
    if (vnode_mount(fvp) != mp) {
        return EXDEV;
    }
    data = fuse_get_mpdata(mp);
    if (data == NULL || !(data->mountaltflags & FUSE_MOPT_KFS_CLONE)) {
        return ENOTSUP;
    }
    if (vtyp != VREG && vtyp != VLNK && vtyp != VDIR) {
        return ENOTSUP;
    }

    CHECK_BLANKET_DENIAL(dvp, context, EPERM);

    fdata_wait_init(data);

    off_t fsize = (vtyp == VREG) ? (off_t)VTOFUD(fvp)->filesize : 0;
    err = 0;

#if M_OSXFUSE_ENABLE_BIG_LOCK
    fuse_biglock_unlock(data->biglock);
#endif
    if (vtyp == VREG) {
        fuse_async_write_drain(fvp);
        err = ubc_msync(fvp, (off_t)0, fsize, NULL,
                        UBC_PUSHDIRTY | UBC_SYNC);
        fuse_async_write_drain(fvp);
    } else if (vtyp == VDIR) {
        vnode_iterate(mp, 0, fuse_clone_flush_callback, &err);
    }
#if M_OSXFUSE_ENABLE_BIG_LOCK
    fuse_biglock_lock(data->biglock);
#endif
    if (err) {
        return err;
    }

    bzero(&fci, sizeof(fci));
    fci.oldnodeid = VTOI(fvp);
    if (VATTR_IS_ACTIVE(vap, va_mode)) {
        fci.valid |= 1;
        fci.mode = vap->va_mode & 07777;
    }
    if (VATTR_IS_ACTIVE(vap, va_uid)) {
        fci.valid |= 2;
        fci.uid = vap->va_uid;
    }
    if (VATTR_IS_ACTIVE(vap, va_gid)) {
        fci.valid |= 4;
        fci.gid = vap->va_gid;
    }
    if (VATTR_IS_ACTIVE(vap, va_flags)) {
        fci.valid |= 8;
        fci.flags = vap->va_flags;
    }

    err = fuse_internal_newentry(dvp, vpp, cnp, FUSE_KFS_CLONEFILE, &fci,
                                 sizeof(fci), vtyp, context);
    if (err == ENOSYS) {
        err = ENOTSUP; /* a daemon without FUSE_KFS_CLONEFILE */
    }
    if (err == 0) {
        VATTR_SET_SUPPORTED(vap, va_type);
        VATTR_SET_SUPPORTED(vap, va_mode);
        VATTR_SET_SUPPORTED(vap, va_uid);
        VATTR_SET_SUPPORTED(vap, va_gid);
        VATTR_SET_SUPPORTED(vap, va_flags);
        FUSE_OSAddAtomic(1, (SInt32 *)&fuse_clones);
        FUSE_KNOTE(dvp, NOTE_WRITE | (vtyp == VDIR ? NOTE_LINK : 0));
    }
    return err;
}

/*
 *  struct vnop_revoke_args {
 *      struct vnodeop_desc  *a_desc;
 *      vnode_t               a_vp;
 *      int                   a_flags;
 *      vfs_context_t         a_context;
 *  };
 */
FUSE_VNOP_EXPORT
int
fuse_vnop_revoke(struct vnop_revoke_args *ap)
{
    vnode_t       vp      = ap->a_vp;
    vfs_context_t context = ap->a_context;

    fuse_trace_printf_vnop();

    CHECK_BLANKET_DENIAL(vp, context, ENOENT);

    return fuse_internal_revoke(ap->a_vp, ap->a_flags, ap->a_context, REVOKE_SOFT);
}

/*
    struct vnop_rmdir_args {
        struct vnodeop_desc  *a_desc;
        vnode_t               a_dvp;
        vnode_t               a_vp;
        struct componentname *a_cnp;
        vfs_context_t         a_context;
    };
*/
FUSE_VNOP_EXPORT
int
fuse_vnop_rmdir(struct vnop_rmdir_args *ap)
{
    vnode_t               dvp     = ap->a_dvp;
    vnode_t               vp      = ap->a_vp;
    struct componentname *cnp     = ap->a_cnp;
    vfs_context_t         context = ap->a_context;

    int err;

    fuse_trace_printf_vnop();

    if (fuse_isdeadfs_fs(vp)) {
        return ENXIO;
    }

    CHECK_BLANKET_DENIAL(vp, context, ENOENT);

    if (VTOFUD(vp) == VTOFUD(dvp)) {
        return EINVAL;
    }

    fuse_vncache_purge(vp);

    err = fuse_internal_remove(dvp, vp, cnp, FUSE_RMDIR, context);

    if (err == 0) {
        /* dvp's attributes: see fuse_internal_remove (build 8/11). */
        fuse_negcache_forget_dir(fuse_get_mpdata(vnode_mount(vp)), VTOI(vp));
        fuse_dir_forget(vp); /* KrakenFS (build 11): the directory is gone */
        FUSE_KNOTE(dvp, NOTE_WRITE | NOTE_LINK);
        FUSE_KNOTE(vp, NOTE_DELETE);
    }

    return err;
}

/*
struct vnop_select_args {
    struct vnodeop_desc *a_desc;
    vnode_t              a_vp;
    int                  a_which;
    int                  a_fflags;
    void                *a_wql;
    vfs_context_t        a_context;
};
*/
FUSE_VNOP_EXPORT
int
fuse_vnop_select(__unused struct vnop_select_args *ap)
{
    fuse_trace_printf_vnop_novp();

    return 1;
}

/*
    struct vnop_setattr_args {
        struct vnodeop_desc *a_desc;
        vnode_t              a_vp;
        struct vnode_attr   *a_vap;
        vfs_context_t        a_context;
    };
*/
FUSE_VNOP_EXPORT
int
fuse_vnop_setattr(struct vnop_setattr_args *ap)
{
    vnode_t            vp      = ap->a_vp;
    struct vnode_attr *vap     = ap->a_vap;
    vfs_context_t      context = ap->a_context;

    struct fuse_data       *data;
    struct fuse_dispatcher  fdi;
    struct fuse_abi_data    fsai;
    struct fuse_abi_data    fao;
    struct fuse_abi_data    fa;

    uint64_t agen; /* KrakenFS (build 11) */
    int err = 0;
    enum vtype vtyp;
    int sizechanged = 0;
    uint64_t newsize = 0;

    fuse_trace_printf_vnop();

    /*
     * XXX: Locking
     *
     * We need to worry about the file size changing in setattr(). If the call
     * is indeed altering the size, then:
     *
     * lock_exclusive(truncatelock)
     *   lock(nodelock)
     *     set the new size
     *   unlock(nodelock)
     *   adjust ubc
     *   lock(nodelock)
     *     do cleanup
     *   unlock(nodelock)
     * unlock(truncatelock)
     * ...
     */

    if (fuse_isdeadfs(vp)) {
        return ENXIO;
    }

    CHECK_BLANKET_DENIAL(vp, context, ENOENT);

    data = fuse_get_mpdata(vnode_mount(vp));

    /*
     * KrakenFS: with write-back caching (nosyncwrites) file data reaches the
     * daemon at page-out, possibly after this call, and the daemon sets mtime
     * when data arrives: an explicit time set now (cp -p, ditto, touch -r)
     * would be overwritten. Push the dirty pages synchronously first, as the
     * NFS client does. Page-out takes only the biglock, which is released here
     * (the node lock stays held: the same pattern as fuse_internal_fsync_vp).
     */
    /*
     * The same pre-flush before a size change: a page-out of pre-truncate data
     * still in flight could otherwise reach the daemon after FUSE_SETATTR and
     * re-extend the file (the node lock does not stop page-out).
     */
    if (vnode_isreg(vp) &&
        (VATTR_IS_ACTIVE(vap, va_modify_time) || VATTR_IS_ACTIVE(vap, va_access_time) ||
         VATTR_IS_ACTIVE(vap, va_data_size))) {
#if M_OSXFUSE_ENABLE_BIG_LOCK
        fuse_biglock_unlock(data->biglock);
#endif
        fuse_async_write_drain(vp); /* KrakenFS (build 7): bounded wait first */
        (void)ubc_msync(vp, (off_t)0, ubc_getsize(vp), NULL, UBC_PUSHDIRTY | UBC_SYNC);
        /*
         * KrakenFS (build 7): and the asynchronous write-behind WRITEs issued
         * before: the daemon must process them before this SETATTR (it would
         * stamp their arrival as mtime, or re-extend a truncated file).
         */
        fuse_async_write_drain(vp);
#if M_OSXFUSE_ENABLE_BIG_LOCK
        fuse_biglock_lock(data->biglock);
#endif
    }

    fdisp_init_abi(&fdi, fuse_setattr_in, data);
    fdisp_make_vp(&fdi, FUSE_SETATTR, vp, context);
    fuse_abi_data_init(&fsai, DATOI(data), fdi.indata);

    sizechanged = fuse_internal_attr_vat2fsai(vnode_mount(vp), vp, vap,
                                              &fsai, &newsize);

    /*
     * KrakenFS: the early exits below used to leak the ticket obtained by
     * fdisp_make_vp() (it was never returned to the free list).
     */
    if (!fuse_setattr_in_get_valid(&fsai)) {
        fuse_ticket_release(fdi.tick);
        goto out;
    }

    vtyp = vnode_vtype(vp);

    if (fuse_setattr_in_get_valid(&fsai) & FATTR_SIZE && vtyp == VDIR) {
        fuse_ticket_release(fdi.tick);
        err = EISDIR;
        goto out;
    }

    if (vnode_vfsisrdonly(vp) &&
        (fuse_setattr_in_get_valid(&fsai) & ~FATTR_SIZE || vtyp == VREG)) {
        fuse_ticket_release(fdi.tick);
        err = EROFS;
        goto out;
    }


    agen = fuse_attr_gen_get(VTOFUD(vp)); /* KrakenFS (build 11) */

    err = fdisp_wait_answ(&fdi);
    if (err) {
        fuse_invalidate_attr(vp);
        return err;
    }

    fuse_abi_data_init(&fao, DATOI(data), fdi.answ);
    fuse_abi_data_init(&fa, fao.fad_version, fuse_attr_out_get_attr(&fao));

    vtyp = IFTOVT(fuse_attr_get_mode(&fa));

    if (vnode_vtype(vp) != vtyp) {
        if ((vnode_vtype(vp) == VNON) && (vtyp != VNON)) {
            /* What just happened here? */
        } else {

            /*
             * STALE vnode, ditch
             *
             * The vnode has changed its type "behind our back". There's
             * nothing really we can do, so let us just force an internal
             * revocation and tell the caller to try again, if interested.
             */

#if M_OSXFUSE_ENABLE_BIG_LOCK
            fuse_biglock_unlock(data->biglock);
#endif
            fuse_internal_vnode_disappear(vp, context, REVOKE_SOFT);
#if M_OSXFUSE_ENABLE_BIG_LOCK
            fuse_biglock_lock(data->biglock);
#endif

            err = EAGAIN;
        }
    }

    if (!err) {
        if (sizechanged) {
            /*
             * KrakenFS (build 12): update fvdat->filesize BEFORE
             * fuse_attr_reply() so cache_attrs()/fuse_internal_attr_fat2vat()
             * caches the new size rather than the stale pre-truncate size.
             */
            VTOFUD(vp)->filesize = newsize;
            /*
             * KrakenFS (build 11): on a write-back (not synchronous) mount the
             * cached size is the kernel's own (fuse_internal_attr_fat2vat), so
             * the answer's other attributes can be kept -- on kfs_attr_reply
             * mounts, if no other change completed meanwhile.
             */
            if (vfs_issynchronous(vnode_mount(vp)) ||
                !fuse_attr_reply(vp, fdi.answ, agen, true)) {
                fuse_invalidate_attr(vp);
            }
        } else {
            /*
             * KrakenFS (build 11): cached only if no other change of vp
             * completed after this request was sent (a page-out WRITE does
             * not hold the node lock).
             */
            if (!fuse_attr_cache_reply(vp, fdi.answ, agen, true)) {
                fuse_invalidate_attr(vp);
            }
            if (fuse_setattr_in_get_valid(&fsai) & FATTR_BKUPTIME ||
                fuse_setattr_in_get_valid(&fsai) & FATTR_CRTIME) {
                VTOFUD(vp)->c_flag &= ~C_XTIMES_VALID;
            }
        }
    }

    fuse_ticket_release(fdi.tick);

out:
    if (!err && sizechanged) {
        VTOFUD(vp)->filesize = newsize;
#if M_OSXFUSE_ENABLE_BIG_LOCK
        fuse_biglock_unlock(data->biglock);
#endif
        ubc_setsize(vp, (off_t)newsize);
#if M_OSXFUSE_ENABLE_BIG_LOCK
        fuse_biglock_lock(data->biglock);
#endif
    }

    if (err == 0) {
        FUSE_KNOTE(vp, NOTE_ATTRIB);
    }

    return err;
}

#if M_OSXFUSE_ENABLE_XATTR
/*
    struct vnop_setxattr_args {
        struct vnodeop_desc *a_desc;
        vnode_t              a_vp;
        char                *a_name;
        uio_t                a_uio;
        int                  a_options;
        vfs_context_t        a_context;
    };
*/
FUSE_VNOP_EXPORT
int
fuse_vnop_setxattr(struct vnop_setxattr_args *ap)
{
    vnode_t       vp      = ap->a_vp;
    const char   *name    = ap->a_name;
    uio_t         uio     = ap->a_uio;
    vfs_context_t context = ap->a_context;

    struct fuse_dispatcher  fdi;
    struct fuse_abi_data    fsxi;
    struct fuse_data       *data;

    user_addr_t a_baseaddr[FUSE_UIO_BACKUP_MAX];
    user_size_t a_length[FUSE_UIO_BACKUP_MAX];

    mount_t mp;

    uint64_t agen; /* KrakenFS (build 11) */
    int err = 0;
    int iov_err = 0;
    int i, iov_cnt;
    size_t namelen;
    size_t attrsize;
    off_t  saved_offset;
    void *next;

    fuse_trace_printf_vnop();

    if (fuse_isdeadfs(vp)) {
        return ENXIO;
    }

    CHECK_BLANKET_DENIAL(vp, context, ENOENT);

    if (name == NULL || name[0] == '\0') {
        return EINVAL;
    }

    mp = vnode_mount(vp);
    data = fuse_get_mpdata(mp);

    if (fuse_skip_apple_xattr_mp(mp, name)) {
        return EPERM;
    }

    if (data->dataflags & FSESS_AUTO_XATTR) {
        return ENOTSUP;
    }

    if (!fuse_implemented(data, FSESS_NOIMPLBIT(SETXATTR))) {
        return ENOTSUP;
    }

    attrsize = (size_t)uio_resid(uio);
    saved_offset = uio_offset(uio);

    iov_cnt = uio_iovcnt(uio);
    if (iov_cnt > FUSE_UIO_BACKUP_MAX) {
        /* no need to make it more complicated */
        iov_cnt = FUSE_UIO_BACKUP_MAX;
    }

    for (i = 0; i < iov_cnt; i++) {
        iov_err = uio_getiov(uio, i, &(a_baseaddr[i]), &(a_length[i]));
    }

    /*
     * Check attrsize for some sane maximum: otherwise, we can fail malloc()
     * in fdisp_make_vp().
     */
    if (attrsize > data->userkernel_bufsize) {
        return E2BIG;
    }

    namelen = strlen(name);

    fdata_wait_init(data);
    fdisp_init(&fdi, fuse_setxattr_in_sizeof(DATOI(data)) +
                     namelen + 1 + attrsize);
    err = fdisp_make_vp_canfail(&fdi, FUSE_SETXATTR, vp, ap->a_context);
    if (err) {
        IOLog("krakenfs: setxattr failed for too large attribute (%lu)\n",
              attrsize);
        return ERANGE;
    }

    fuse_abi_data_init(&fsxi, DATOI(data), fdi.indata);
    next = (char *)fdi.indata + fuse_setxattr_in_sizeof(DATOI(data));

    fuse_setxattr_in_set_size(&fsxi, (uint32_t)attrsize);
    fuse_setxattr_in_set_flags(&fsxi, ap->a_options);
    fuse_setxattr_in_set_position(&fsxi, (uint32_t)saved_offset);

    if (attrsize > FUSE_REASONABLE_XATTRSIZE) {
        fticket_set_kill(fdi.tick);
    }

    memcpy(next, name, namelen);
    ((char *)next)[namelen] = '\0';

#if M_OSXFUSE_ENABLE_BIG_LOCK
    fuse_biglock_unlock(data->biglock);
#endif
    err = uiomove((char *)next + namelen + 1, (int)attrsize, uio);
#if M_OSXFUSE_ENABLE_BIG_LOCK
    fuse_biglock_lock(data->biglock);
#endif
    if (err) {
        fuse_ticket_release(fdi.tick);
        return err;
    }
    /* KrakenFS: keep the com.apple.provenance and hot xattr caches current. */
    struct fuse_vnode_data *fvdat = VTOFUD(vp);
    bool prov = (strcmp(name, KFS_PROVENANCE_XATTR) == 0);
    uint16_t hot_bit = prov ? 0 : kfs_hot_xattr_bit(name);
    if (prov) {
        fvdat->prov_gen++;
        fvdat->prov_state = 0;
    } else if (hot_bit != 0) {
        fvdat->xattr_gen++;
        fvdat->absent_xattrs &= ~hot_bit;
    }
    agen = fuse_attr_gen_get(fvdat); /* KrakenFS (build 11) */
    err = fdisp_wait_answ(&fdi);

    if (!err) {
        if (prov && saved_offset == 0 && attrsize <= sizeof(fvdat->prov_val)) {
            memcpy(fvdat->prov_val, (char *)next + namelen + 1, attrsize);
            fvdat->prov_len = (UInt32)attrsize;
            fvdat->prov_state = 2;
        }
        /*
         * KrakenFS (build 8): the daemon sets ctime only (build 11: with
         * kfs_attr_reply the answer carries vp's attributes after the change).
         */
        if (!(fdi.iosize == fuse_attr_out_sizeof(DATOI(data)) &&
              fuse_attr_reply(vp, fdi.answ, agen, true))) {
            fuse_invalidate_attr_times(vp);
        }
        fuse_ticket_release(fdi.tick);
        FUSE_KNOTE(vp, NOTE_ATTRIB);
        VTOFUD(vp)->c_flag |= C_TOUCH_CHGTIME;
    } else {
        /* KrakenFS (build 11): a failed request may still have changed vp. */
        fuse_invalidate_attr_times(vp);
        if ((err == ENOSYS) || (err == ENOTSUP)) {

            int a_spacetype = UIO_USERSPACE;

            if (err == ENOSYS) {
                fuse_clear_implemented(data, FSESS_NOIMPLBIT(SETXATTR));
            }

            if (iov_err) {
                return EAGAIN;
            }

            if (!uio_isuserspace(uio)) {
                a_spacetype = UIO_SYSSPACE;
            }

            uio_reset(uio, saved_offset, a_spacetype, uio_rw(uio));
            for (i = 0; i < iov_cnt; i++) {
                uio_addiov(uio, CAST_USER_ADDR_T(a_baseaddr[i]), a_length[i]);
            }

            return ENOTSUP;
        }
    }

    return err;
}
#endif /* M_OSXFUSE_ENABLE_XATTR */

/*
    struct vnop_strategy_args {
        struct vnodeop_desc *a_desc;
        struct buf          *a_bp;
    };
*/
FUSE_VNOP_EXPORT
int
fuse_vnop_strategy(struct vnop_strategy_args *ap)
{
    buf_t   bp = ap->a_bp;
    vnode_t vp = buf_vnode(bp);

    fuse_trace_printf_vnop();

    if (!vp || fuse_isdeadfs(vp)) {
        /* KrakenFS: a write that can no longer reach the daemon is lost: remember it. */
        if (vp && !(buf_flags(bp) & B_READ)) {
            fuse_record_werror(VTOFUD(vp), EIO);
        }
        buf_seterror(bp, EIO);
        buf_biodone(bp);
        return ENXIO;
    }

    return fuse_internal_strategy_buf(ap);
}

/*
    struct vnop_symlink_args {
        struct vnodeop_desc  *a_desc;
        vnode_t               a_dvp;
        vnode_t              *a_vpp;
        struct componentname *a_cnp;
        struct vnode_attr    *a_vap;
        char                 *a_target;
        vfs_context_t         a_context;
    };
*/
FUSE_VNOP_EXPORT
int
fuse_vnop_symlink(struct vnop_symlink_args *ap)
{
    vnode_t               dvp     = ap->a_dvp;
    vnode_t              *vpp     = ap->a_vpp;
    struct componentname *cnp     = ap->a_cnp;
    char                 *target  = ap->a_target;
    vfs_context_t         context = ap->a_context;

    struct fuse_dispatcher fdi;

    int err;
    size_t len;

    fuse_trace_printf_vnop_novp();

    if (fuse_isdeadfs_fs(dvp)) {
        return ENXIO;
    }

    CHECK_BLANKET_DENIAL(dvp, context, EPERM);

    len = strlen(target) + 1;
    fdisp_init(&fdi, len + cnp->cn_namelen + 1);
    fdisp_make_vp(&fdi, FUSE_SYMLINK, dvp, context);

    memcpy(fdi.indata, cnp->cn_nameptr, cnp->cn_namelen);
    ((char *)fdi.indata)[cnp->cn_namelen] = '\0';
    memcpy((char *)fdi.indata + cnp->cn_namelen + 1, target, len);

    /* XXX: Need to take vap into account. */

    /* Note: fuse_internal_newentry_core releases fdi.tick */
    err = fuse_internal_newentry_core(dvp, vpp, cnp, VLNK, &fdi, context);

    if (err == 0) {
        /* dvp's attributes & new node xattr cache: see fuse_internal_newentry_core (build 8/11/12). */
        FUSE_KNOTE(dvp, NOTE_WRITE);
    }

    return err;
}

/*
    struct vnop_write_args {
        struct vnodeop_desc *a_desc;
        vnode_t              a_vp;
        struct uio          *a_uio;
        int                  a_ioflag;
        vfs_context_t        a_context;
    };
*/
FUSE_VNOP_EXPORT
int
fuse_vnop_write(struct vnop_write_args *ap)
{
    vnode_t       vp      = ap->a_vp;
    uio_t         uio     = ap->a_uio;
    int           ioflag  = ap->a_ioflag;
    vfs_context_t context = ap->a_context;

    int          error = 0;
    int          lflag;
    off_t        offset;
    off_t        zero_off;
    off_t        filesize;
    off_t        original_offset;
    off_t        original_size;
    user_ssize_t original_resid;

    struct fuse_vnode_data *fvdat;

    /*
     * XXX: Locking
     *
     * lock_shared(truncatelock)
     * lock(nodelock)
     * if (file is being extended) {
     *     unlock(nodelock)
     *     unlock(truncatelock)
     *     lock_exclusive(truncatelock)
     *     lock(nodelock)
     *     current_size = the file's current size
     * }
     * if (file is being extended) { // check again
     *     // do whatever needs to be done to allocate storage
     * }
     * // We are always block-aligned
     * unlock(nodelock)
     * call the cluster layer
     * adjust ubc
     * lock(nodelock)
     * do cleanup
     * unlock(nodelock)
     * unlock(truncatelock)
     */

    fuse_trace_printf_vnop();

    if (fuse_isdeadfs(vp)) {
        return ENXIO;
    }

    fvdat = VTOFUD(vp);

    switch (vnode_vtype(vp)) {
    case VREG:
        break;

    case VDIR:
        return EISDIR;

    default:
        return EPERM; /* or EINVAL? panic? */
    }

    original_resid = uio_resid(uio);
    original_offset = uio_offset(uio);
    offset = original_offset;

    if (original_resid == 0) {
        return 0;
    }

    if (original_offset < 0) {
        return EINVAL;
    }

    if (fuse_isdirectio(vp)) { /* direct_io */
        fufh_type_t             fufh_type = FUFH_WRONLY;
        struct fuse_data       *data;
        struct fuse_dispatcher  fdi;
        struct fuse_filehandle *fufh = NULL;
        struct fuse_abi_data    fwi;
        struct fuse_abi_data    fwo;

        size_t chunksize;
        off_t  diff;
        void *next;

        data = fuse_get_mpdata(vnode_mount(vp));

        fufh = &(fvdat->fufh[fufh_type]);

        if (!FUFH_IS_VALID(fufh)) {
            fufh_type = FUFH_RDWR;
            fufh = &(fvdat->fufh[fufh_type]);
            if (!FUFH_IS_VALID(fufh)) {
                fufh = NULL;
            } else {
                /* Write falling back to FUFH_RDWR. */
            }
        }

        if (!fufh) {
            /* Failing direct I/O because of no fufh. */
            return EIO;
        } else {
            /* Using existing fufh of type fufh_type. */
        }

        if (ioflag & IO_APPEND) {
            /* Arrange for append */
            uio_setoffset(uio, fvdat->filesize);
        }

        fdata_wait_init(data);
        fdisp_init(&fdi, 0);

        while (uio_resid(uio) > 0) {
            chunksize = FUSE_MIN((size_t)uio_resid(uio), VTOVA(vp)->va_iosize);
            /* KrakenFS: honour the daemon's max_write (see strategy). */
            if (data->max_write >= FUSE_MIN_MAX_WRITE) {
                chunksize = FUSE_MIN(chunksize, (size_t)data->max_write);
            }

            fdi.iosize = fuse_write_in_sizeof(DATOI(data)) +
                         chunksize;
            fdisp_make_vp(&fdi, FUSE_WRITE, vp, context);
            fuse_abi_data_init(&fwi, DATOI(data), fdi.indata);
            next = (char *)fdi.indata + fuse_write_in_sizeof(DATOI(data));

            fuse_write_in_set_fh(&fwi, fufh->fh_id);
            fuse_write_in_set_offset(&fwi, uio_offset(uio));
            fuse_write_in_set_size(&fwi, (uint32_t)chunksize);
            fuse_write_in_set_flags(&fwi, 0);

#if M_OSXFUSE_ENABLE_BIG_LOCK
            fuse_biglock_unlock(data->biglock);
#endif
            error = uiomove(next, (int)chunksize, uio);
#if M_OSXFUSE_ENABLE_BIG_LOCK
            fuse_biglock_lock(data->biglock);
#endif
            if (error) {
                break;
            }

            error = fdisp_wait_answ(&fdi);
            if (error) {
                return error;
            }

            fuse_abi_data_init(&fwo, DATOI(data), fdi.answ);
            diff = chunksize - fuse_write_out_get_size(&fwo);

            if (diff < 0) {
                error = EINVAL;
                break;

            } else if (diff > 0) {
                /*
                 * The write operation could not be fully executed.
                 *
                 * Note that merely resetting the residue and offset leaves the
                 * uio in an inconsistent state, since the iov-related fields
                 * are not correspondingly adjusted.
                 *
                 * Further uses of uiomove() in this state are illegal.
                 */
                uio_setresid(uio, uio_resid(uio) + diff);
                uio_setoffset(uio, uio_offset(uio) - diff);

                break;
            }

        } /* while */

        if (!error) {
            fuse_invalidate_attr_times(vp); /* KrakenFS (build 8): size/times only */
        }

        if (fdi.tick) {
            fuse_ticket_release(fdi.tick);
        }

        return error;

    } /* direct_io */

    /* !direct_io */

    /* Be wary of a size change here. */

    original_size = fvdat->filesize;

    if (ioflag & IO_APPEND) {
        /* Arrange for append */
        uio_setoffset(uio, fvdat->filesize);
        offset = fvdat->filesize;
    }

    /* KrakenFS (build 12): guard against negative values and signed off_t overflow. */
    if (offset < 0 || original_resid < 0 ||
        (off_t)original_resid > INT64_MAX - offset) {
        return EINVAL;
    }

#if M_OSXFUSE_EXPERIMENTAL_JUNK
    if (original_resid == 0) {
        return 0;
    }

    if (offset + original_resid > /* some maximum file size */) {
        return EFBIG;
    }
#endif

    if (offset + original_resid > original_size) {
        /* Need to extend the file. */
        filesize = offset + original_resid;
        fvdat->filesize = filesize;
    } else {
        /* Original size OK. */
        filesize = original_size;
    }

    lflag = (ioflag & (IO_SYNC | IO_NOCACHE));

    /*
     * KrakenFS (build 9): with asynchronous write-behind on this mount, a
     * write of an F_NOCACHE file -- copyfile(3), i.e. cp, Finder and
     * FileManager copies, writes page-aligned 1 MiB buffers of such a file --
     * would take cluster_write_direct: one synchronous 1 MiB WRITE per
     * write(2), ~3 GB/s (measured: 0 asynchronous WRITEs for a 1 GiB cp,
     * 120 for ditto at 6 GB/s). Through the cache the data leaves in
     * max_write-sized asynchronous write-behind WRITEs like any other; the
     * pages are clean once written back and reclaimed like any others.
     * F_NOCACHE is a caching hint: what reaches the daemon, and what fsync,
     * close and the write-back error reporting guarantee, are unchanged.
     * O_SYNC writers (IO_SYNC) keep the direct path.
     */
    if ((lflag & IO_NOCACHE) && !(lflag & IO_SYNC) && fuse_async_writes_on(vp)) {
        lflag &= ~IO_NOCACHE;
    }

    if (fuse_isnoubc(vp)) {
        lflag |= (IO_SYNC | IO_NOCACHE);
    } else if (vfs_issynchronous(vnode_mount(vp))) {
        lflag |= IO_SYNC;
    }

    if (offset > original_size) {
        zero_off = original_size;
        lflag |= IO_HEADZEROFILL;
        /* Zero-filling enabled. */
    } else {
        zero_off = 0;
    }

#if M_OSXFUSE_ENABLE_BIG_LOCK
    struct fuse_data *data = fuse_get_mpdata(vnode_mount(vp));
    fuse_biglock_unlock(data->biglock);
#endif
    error = cluster_write(vp, uio, (off_t)original_size, (off_t)filesize,
                          (off_t)zero_off, (off_t)0, lflag);
#if M_OSXFUSE_ENABLE_BIG_LOCK
    fuse_biglock_lock(data->biglock);
#endif

    if (error) {
        if (ioflag & IO_UNIT) {
            /*
             * e.g.: detrunc(dep, original_size, ioflag & IO_SYNC, context);
             */
            uio_setoffset(uio, original_offset);
            uio_setresid(uio, original_resid);
        } else {
            /*
             * e.g.: detrunc(dep, dep->de_FileSize, ioflag & IO_SYNC, context);
             */
            if (uio_resid(uio) != original_resid) {
                error = 0;
            }
        }
    } else if (ioflag & IO_SYNC) {
        /*
         * e.g.: error = deupdat(dep, 1, context);
         */
    }

    if (!error) {
        if (uio_offset(uio) > original_size) {
            /* Updating to new size. */
            fvdat->filesize = uio_offset(uio);
#if M_OSXFUSE_ENABLE_BIG_LOCK
            fuse_biglock_unlock(data->biglock);
#endif
            ubc_setsize(vp, (off_t)fvdat->filesize);
#if M_OSXFUSE_ENABLE_BIG_LOCK
            fuse_biglock_lock(data->biglock);
#endif
            FUSE_KNOTE(vp, NOTE_WRITE | NOTE_EXTEND);
        } else {
            fvdat->filesize = original_size;
            if (filesize > original_size) {
#if M_OSXFUSE_ENABLE_BIG_LOCK
                fuse_biglock_unlock(data->biglock);
#endif
                ubc_setsize(vp, (off_t)original_size);
#if M_OSXFUSE_ENABLE_BIG_LOCK
                fuse_biglock_lock(data->biglock);
#endif
            }
            FUSE_KNOTE(vp, NOTE_WRITE);
        }
        fuse_invalidate_attr_times(vp); /* KrakenFS (build 8): size/times only */
    } else {
        fvdat->filesize = original_size;
        if (filesize > original_size) {
#if M_OSXFUSE_ENABLE_BIG_LOCK
            fuse_biglock_unlock(data->biglock);
#endif
            ubc_setsize(vp, (off_t)original_size);
#if M_OSXFUSE_ENABLE_BIG_LOCK
            fuse_biglock_lock(data->biglock);
#endif
        }
    }

    /*
    if ((original_resid > uio_resid(uio)) &&
        !fuse_vfs_context_issuser(context)) {
        // clear setuid/setgid here
    }
     */

    return error;
}

#if M_OSXFUSE_ENABLE_FIFOFS

/* fifofs */

FUSE_VNOP_EXPORT
int
fuse_fifo_vnop_close(struct vnop_close_args *ap)
{
    if (vnode_isinuse(ap->a_vp, 1)) {
        /* XXX: TBD */
    }

    return fifo_close(ap);
}

FUSE_VNOP_EXPORT
int
fuse_fifo_vnop_read(struct vnop_read_args *ap)
{
    VTOFUD(ap->a_vp)->c_flag |= C_TOUCH_ACCTIME;

    return fifo_read(ap);
}

FUSE_VNOP_EXPORT
int
fuse_fifo_vnop_write(struct vnop_write_args *ap)
{
    VTOFUD(ap->a_vp)->c_flag |= (C_TOUCH_CHGTIME | C_TOUCH_MODTIME);

    return fifo_write(ap);
}

#endif /* M_OSXFUSE_ENABLE_FIFOFS */

#if M_OSXFUSE_ENABLE_SPECFS

/* specfs */

FUSE_VNOP_EXPORT
int
fuse_spec_vnop_close(struct vnop_close_args *ap)
{
    if (vnode_isinuse(ap->a_vp, 1)) {
        /* XXX: TBD */
    }

    return spec_close(ap);
}

FUSE_VNOP_EXPORT
int
fuse_spec_vnop_read(struct vnop_read_args *ap)
{
    VTOFUD(ap->a_vp)->c_flag |= C_TOUCH_ACCTIME;

    return spec_read(ap);
}

FUSE_VNOP_EXPORT
int
fuse_spec_vnop_write(struct vnop_write_args *ap)
{
    VTOFUD(ap->a_vp)->c_flag |= (C_TOUCH_CHGTIME | C_TOUCH_MODTIME);

    return spec_write(ap);
}

#endif /* M_OSXFUSE_ENABLE_SPECFS */

struct vnodeopv_entry_desc fuse_vnode_operation_entries[] = {
    { &vnop_access_desc,          (fuse_vnode_op_t)fuse_vnop_access          },
    { &vnop_advlock_desc,         (fuse_vnode_op_t)err_advlock               },
    { &vnop_allocate_desc,        (fuse_vnode_op_t)fuse_vnop_allocate        },
    { &vnop_blktooff_desc,        (fuse_vnode_op_t)fuse_vnop_blktooff        },
    { &vnop_blockmap_desc,        (fuse_vnode_op_t)fuse_vnop_blockmap        },
//  { &vnop_bwrite_desc,          (fuse_vnode_op_t)fuse_vnop_bwrite          },
    { &vnop_clonefile_desc,       (fuse_vnode_op_t)fuse_vnop_clonefile       }, /* KrakenFS (build 10) */
    { &vnop_close_desc,           (fuse_vnode_op_t)fuse_vnop_close           },
//  { &vnop_copyfile_desc,        (fuse_vnode_op_t)fuse_vnop_copyfile        },
    { &vnop_create_desc,          (fuse_vnode_op_t)fuse_vnop_create          },
    { &vnop_default_desc,         (fuse_vnode_op_t)(void (*)(void))vn_default_error },
    { &vnop_exchange_desc,        (fuse_vnode_op_t)fuse_vnop_exchange        },
    { &vnop_fsync_desc,           (fuse_vnode_op_t)fuse_vnop_fsync           },
    { &vnop_getattr_desc,         (fuse_vnode_op_t)fuse_vnop_getattr         },
#if VERSION_MAJOR >= 14
//  { &vnop_getattrlistbulk_desc, (fuse_vnode_op_t)fuse_vnop_getattrlistbulk },
#endif
#if M_OSXFUSE_ENABLE_XATTR
    { &vnop_getxattr_desc,        (fuse_vnode_op_t)fuse_vnop_getxattr        },
#endif /* M_OSXFUSE_ENABLE_XATTR */
    { &vnop_inactive_desc,        (fuse_vnode_op_t)fuse_vnop_inactive        },
    { &vnop_ioctl_desc,           (fuse_vnode_op_t)fuse_vnop_ioctl           },
    { &vnop_link_desc,            (fuse_vnode_op_t)fuse_vnop_link            },
#if M_OSXFUSE_ENABLE_XATTR
    { &vnop_listxattr_desc,       (fuse_vnode_op_t)fuse_vnop_listxattr       },
#endif /* M_OSXFUSE_ENABLE_XATTR */
#if M_OSXFUSE_ENABLE_KQUEUE
    { &vnop_kqfilt_add_desc,      (fuse_vnode_op_t)fuse_vnop_kqfilt_add      },
    { &vnop_kqfilt_remove_desc,   (fuse_vnode_op_t)fuse_vnop_kqfilt_remove   },
#endif /* M_OSXFUSE_ENABLE_KQUEUE */
    { &vnop_lookup_desc,          (fuse_vnode_op_t)fuse_vnop_lookup          },
    { &vnop_mkdir_desc,           (fuse_vnode_op_t)fuse_vnop_mkdir           },
    { &vnop_mknod_desc,           (fuse_vnode_op_t)fuse_vnop_mknod           },
    { &vnop_mmap_desc,            (fuse_vnode_op_t)fuse_vnop_mmap            },
    { &vnop_mnomap_desc,          (fuse_vnode_op_t)fuse_vnop_mnomap          },
    { &vnop_offtoblk_desc,        (fuse_vnode_op_t)fuse_vnop_offtoblk        },
    { &vnop_open_desc,            (fuse_vnode_op_t)fuse_vnop_open            },
    { &vnop_pagein_desc,          (fuse_vnode_op_t)fuse_vnop_pagein          },
    { &vnop_pageout_desc,         (fuse_vnode_op_t)fuse_vnop_pageout         },
    { &vnop_pathconf_desc,        (fuse_vnode_op_t)fuse_vnop_pathconf        },
    { &vnop_read_desc,            (fuse_vnode_op_t)fuse_vnop_read            },
    { &vnop_readdir_desc,         (fuse_vnode_op_t)fuse_vnop_readdir         },
//  { &vnop_readdirattr_desc,     (fuse_vnode_op_t)fuse_vnop_readdirattr     },
    { &vnop_readlink_desc,        (fuse_vnode_op_t)fuse_vnop_readlink        },
    { &vnop_reclaim_desc,         (fuse_vnode_op_t)fuse_vnop_reclaim         },
    { &vnop_remove_desc,          (fuse_vnode_op_t)fuse_vnop_remove          },
#if M_OSXFUSE_ENABLE_XATTR
    { &vnop_removexattr_desc,     (fuse_vnode_op_t)fuse_vnop_removexattr     },
#endif /* M_OSXFUSE_ENABLE_XATTR */
    { &vnop_rename_desc,          (fuse_vnode_op_t)fuse_vnop_rename          },
#if VERSION_MAJOR >= 16
    { &vnop_renamex_desc,         (fuse_vnode_op_t)fuse_vnop_renamex         }, /* KrakenFS (build 10) */
#endif
    { &vnop_revoke_desc,          (fuse_vnode_op_t)fuse_vnop_revoke          },
    { &vnop_rmdir_desc,           (fuse_vnode_op_t)fuse_vnop_rmdir           },
//  { &vnop_searchfs_desc,        (fuse_vnode_op_t)fuse_vnop_searchfs        },
    { &vnop_select_desc,          (fuse_vnode_op_t)fuse_vnop_select          },
    { &vnop_setattr_desc,         (fuse_vnode_op_t)fuse_vnop_setattr         },
#if M_OSXFUSE_ENABLE_XATTR
    { &vnop_setxattr_desc,        (fuse_vnode_op_t)fuse_vnop_setxattr        },
#endif /* M_OSXFUSE_ENABLE_XATTR */
    { &vnop_strategy_desc,        (fuse_vnode_op_t)fuse_vnop_strategy        },
    { &vnop_symlink_desc,         (fuse_vnode_op_t)fuse_vnop_symlink         },
//  { &vnop_whiteout_desc,        (fuse_vnode_op_t)fuse_vnop_whiteout        },
    { &vnop_write_desc,           (fuse_vnode_op_t)fuse_vnop_write           },
    { NULL, NULL }
};

#if M_OSXFUSE_ENABLE_FIFOFS

/* fifofs */

struct vnodeopv_entry_desc fuse_fifo_operation_entries[] = {
    { &vnop_advlock_desc,       (fuse_fifo_op_t)err_advlock             },
    { &vnop_blktooff_desc,      (fuse_fifo_op_t)err_blktooff            },
    { &vnop_blockmap_desc,      (fuse_fifo_op_t)err_blockmap            },
    { &vnop_bwrite_desc,        (fuse_fifo_op_t)fifo_bwrite             },
    { &vnop_close_desc,         (fuse_fifo_op_t)fuse_fifo_vnop_close    }, // c
    { &vnop_copyfile_desc,      (fuse_fifo_op_t)err_copyfile            },
    { &vnop_create_desc,        (fuse_fifo_op_t)fifo_create             },
    { &vnop_default_desc,       (fuse_fifo_op_t)vn_default_error        },
    { &vnop_fsync_desc,         (fuse_fifo_op_t)fuse_vnop_fsync         },
    { &vnop_getattr_desc,       (fuse_fifo_op_t)fuse_vnop_getattr       },
    { &vnop_inactive_desc,      (fuse_fifo_op_t)fuse_vnop_inactive      },
    { &vnop_ioctl_desc,         (fuse_fifo_op_t)fifo_ioctl              },
#if M_OSXFUSE_ENABLE_KQUEUE
    { &vnop_kqfilt_add_desc,    (fuse_fifo_op_t)fuse_vnop_kqfilt_add    },
    { &vnop_kqfilt_remove_desc, (fuse_fifo_op_t)fuse_vnop_kqfilt_remove },
#endif
    { &vnop_link_desc,          (fuse_fifo_op_t)fifo_link               },
    { &vnop_lookup_desc,        (fuse_fifo_op_t)fifo_lookup             },
    { &vnop_mkdir_desc,         (fuse_fifo_op_t)fifo_mkdir              },
    { &vnop_mknod_desc,         (fuse_fifo_op_t)fifo_mknod              },
    { &vnop_mmap_desc,          (fuse_fifo_op_t)fifo_mmap               },
    { &vnop_offtoblk_desc,      (fuse_fifo_op_t)err_offtoblk            },
    { &vnop_open_desc,          (fuse_fifo_op_t)fifo_open               },
    { &vnop_pagein_desc,        (fuse_fifo_op_t)fuse_vnop_pagein        }, // n
    { &vnop_pageout_desc,       (fuse_fifo_op_t)fuse_vnop_pageout       }, // n
    { &vnop_pathconf_desc,      (fuse_fifo_op_t)fifo_pathconf           },
    { &vnop_read_desc,          (fuse_fifo_op_t)fuse_fifo_vnop_read     }, // c
    { &vnop_readdir_desc,       (fuse_fifo_op_t)fifo_readdir            },
    { &vnop_readlink_desc,      (fuse_fifo_op_t)fifo_readlink           },
    { &vnop_reclaim_desc,       (fuse_fifo_op_t)fuse_vnop_reclaim       }, // n
    { &vnop_remove_desc,        (fuse_fifo_op_t)fifo_remove             },
    { &vnop_rename_desc,        (fuse_fifo_op_t)fifo_rename             },
    { &vnop_revoke_desc,        (fuse_fifo_op_t)fifo_revoke             },
    { &vnop_rmdir_desc,         (fuse_fifo_op_t)fifo_rmdir              },
    { &vnop_select_desc,        (fuse_fifo_op_t)fifo_select             },
    { &vnop_setattr_desc,       (fuse_fifo_op_t)fuse_vnop_setattr       }, // n
    { &vnop_strategy_desc,      (fuse_fifo_op_t)fifo_strategy           },
    { &vnop_symlink_desc,       (fuse_fifo_op_t)fifo_symlink            },
    { &vnop_write_desc,         (fuse_fifo_op_t)fuse_fifo_vnop_write    },
    { (struct vnodeop_desc*)NULL, (fuse_fifo_op_t)NULL                  }
};
#endif /* M_OSXFUSE_ENABLE_FIFOFS */

#if M_OSXFUSE_ENABLE_SPECFS

/* specfs */

struct vnodeopv_entry_desc fuse_spec_operation_entries[] = {
    { &vnop_advlock_desc,  (fuse_spec_op_t)err_advlock          },
    { &vnop_blktooff_desc, (fuse_spec_op_t)fuse_vnop_blktooff   }, // native
    { &vnop_close_desc,    (fuse_spec_op_t)fuse_spec_vnop_close }, // custom
    { &vnop_copyfile_desc, (fuse_spec_op_t)err_copyfile         },
    { &vnop_create_desc,   (fuse_spec_op_t)spec_create          },
    { &vnop_default_desc,  (fuse_spec_op_t)vn_default_error     },
    { &vnop_fsync_desc,    (fuse_spec_op_t)fuse_vnop_fsync      }, // native
    { &vnop_getattr_desc,  (fuse_spec_op_t)fuse_vnop_getattr    }, // native
    { &vnop_inactive_desc, (fuse_spec_op_t)fuse_vnop_inactive   }, // native
    { &vnop_ioctl_desc,    (fuse_spec_op_t)spec_ioctl           },
    { &vnop_link_desc,     (fuse_spec_op_t)spec_link            },
    { &vnop_lookup_desc,   (fuse_spec_op_t)spec_lookup          },
    { &vnop_mkdir_desc,    (fuse_spec_op_t)spec_mkdir           },
    { &vnop_mknod_desc,    (fuse_spec_op_t)spec_mknod           },
    { &vnop_mmap_desc,     (fuse_spec_op_t)spec_mmap            },
    { &vnop_offtoblk_desc, (fuse_spec_op_t)fuse_vnop_offtoblk   }, // native
    { &vnop_open_desc,     (fuse_spec_op_t)spec_open            },
    { &vnop_pagein_desc,   (fuse_spec_op_t)fuse_vnop_pagein     }, // native
    { &vnop_pageout_desc,  (fuse_spec_op_t)fuse_vnop_pageout    }, // native
    { &vnop_pathconf_desc, (fuse_spec_op_t)spec_pathconf        },
    { &vnop_read_desc,     (fuse_spec_op_t)fuse_spec_vnop_read  }, // custom
    { &vnop_readdir_desc,  (fuse_spec_op_t)spec_readdir         },
    { &vnop_readlink_desc, (fuse_spec_op_t)spec_readlink        },
    { &vnop_reclaim_desc,  (fuse_spec_op_t)fuse_vnop_reclaim    }, // native
    { &vnop_remove_desc,   (fuse_spec_op_t)spec_remove          },
    { &vnop_rename_desc,   (fuse_spec_op_t)spec_rename          },
    { &vnop_revoke_desc,   (fuse_spec_op_t)spec_revoke          },
    { &vnop_rmdir_desc,    (fuse_spec_op_t)spec_rmdir           },
    { &vnop_select_desc,   (fuse_spec_op_t)spec_select          },
    { &vnop_setattr_desc,  (fuse_spec_op_t)fuse_vnop_setattr    }, // native
    { &vnop_strategy_desc, (fuse_spec_op_t)spec_strategy        },
    { &vnop_symlink_desc,  (fuse_spec_op_t)spec_symlink         },
    { &vnop_write_desc,    (fuse_spec_op_t)fuse_spec_vnop_write }, // custom
    { (struct vnodeop_desc*)NULL, (fuse_spec_op_t)NULL          },
};
#endif /* M_OSXFUSE_ENABLE_SPECFS */
