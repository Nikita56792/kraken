/*
 * Copyright (c) 2006-2008 Amit Singh/Google Inc.
 * Copyright (c) 2016-2018 Benjamin Fleischer
 * All rights reserved.
 */

#include "fuse_file.h"

#include "fuse_internal.h"

#if M_OSXFUSE_ENABLE_BIG_LOCK
#  include "fuse_biglock_vnops.h"
#endif

/*
 * KrakenFS (build 12): completion callback for fire-and-forget FUSE_RELEASE /
 * FUSE_RELEASEDIR requests. Keeping the ticket on aw_head until the daemon
 * replies prevents fuse_device_read() from recycling tk_unique while the
 * daemon is still answering (which would otherwise let a delayed reply hijack
 * an unrelated request reusing the same tk_unique). Also drains any reply body
 * (such as kfs_attr_reply) so write(2) on /dev/krakenfsN completes cleanly.
 */
static int
fuse_filehandle_release_noop_callback(struct fuse_ticket *ftick, uio_t uio)
{
    int err = 0;

    fuse_lck_mtx_lock(ftick->tk_mtx);
    if (!fticket_answered(ftick)) {
        fticket_set_answered(ftick);
        if (uio != NULL && uio_resid(uio) > 0) {
            err = fticket_pull(ftick, uio);
        }
    }
    fuse_lck_mtx_unlock(ftick->tk_mtx);

    return err;
}

/*
 * Because of the vagaries of how a filehandle can be used, we try not to
 * be too smart in here (we try to be smart elsewhere). It is required that
 * you come in here only if you really do not have the said filehandle--else
 * we panic.
 */
int
fuse_filehandle_get(vnode_t       vp,
                    vfs_context_t context,
                    fufh_type_t   fufh_type,
                    int           mode)
{
    struct fuse_dispatcher  fdi;
    struct fuse_abi_data    foi;
    struct fuse_abi_data    foo;
    struct fuse_filehandle *fufh;
    struct fuse_vnode_data *fvdat = VTOFUD(vp);

    struct fuse_data        *data = fuse_get_mpdata(vnode_mount(vp));

    int err    = 0;
    int oflags = 0;
    int op     = FUSE_OPEN;

    fuse_trace_printf("fuse_filehandle_get(vp=%p, fufh_type=%d, mode=%x)\n",
                      vp, fufh_type, mode);

    /*
     * KrakenFS (build 12): normalize directory opens to FUFH_RDONLY before
     * indexing fvdat->fufh[] and translating oflags (previously fufh and
     * oflags were computed from the unnormalized fufh_type).
     */
    if (vnode_isdir(vp)) {
        op = FUSE_OPENDIR;
        if (fufh_type != FUFH_RDONLY) {
            IOLog("krakenfs: non-rdonly fufh requested for directory\n");
            fufh_type = FUFH_RDONLY;
        }
    }

    fufh = &(fvdat->fufh[fufh_type]);

    if (FUFH_IS_VALID(fufh)) {
        /* KrakenFS: was a panic (callers check validity first). */
        IOLog("krakenfs: filehandle_get called despite valid fufh (type=%d)\n",
              fufh_type);
        return EBUSY;
    }

    /*
     * Note that this means we are effectively FILTERING OUT open() flags.
     */
    (void)mode;
    oflags = fuse_filehandle_xlate_to_oflags(fufh_type);

    if (vnode_islnk(vp) && (mode & O_SYMLINK)) {
        oflags |= O_SYMLINK;
    }

    if ((mode & O_TRUNC) && (data->dataflags & FSESS_ATOMIC_O_TRUNC)) {
        oflags |= O_TRUNC;
    }

    fdisp_init_abi(&fdi, fuse_open_in, data);
    fdisp_make_vp(&fdi, op, vp, context);
    fuse_abi_data_init(&foi, DATOI(data), fdi.indata);

    fuse_open_in_set_flags(&foi, oflags);

    FUSE_OSAddAtomic(1, (SInt32 *)&fuse_fh_upcall_count);
    err = fdisp_wait_answ(&fdi);
    if (err) {
#if M_OSXFUSE_ENABLE_UNSUPPORTED
        const char *vname = vnode_getname(vp);
#endif /* M_OSXFUSE_ENABLE_UNSUPPORTED */
        if (err == ENOENT) {
            /*
             * See comment in fuse_vnop_reclaim().
             */
            fuse_vncache_purge(vp);
        }
#if M_OSXFUSE_ENABLE_UNSUPPORTED
        IOLog("krakenfs: filehandle_get: failed for %s "
              "(type=%d, err=%d, caller=%p)\n",
              (vname) ? vname : "?", fufh_type, err,
               __builtin_return_address(0));
        if (vname) {
            vnode_putname(vname);
        }
#endif /* M_OSXFUSE_ENABLE_UNSUPPORTED */
        if (err == ENOENT) {
#if M_OSXFUSE_ENABLE_BIG_LOCK
            fuse_biglock_unlock(data->biglock);
#endif
            fuse_internal_vnode_disappear(vp, context, REVOKE_SOFT);
#if M_OSXFUSE_ENABLE_BIG_LOCK
            fuse_biglock_lock(data->biglock);
#endif
        }
        return err;
    }

    fuse_abi_data_init(&foo, DATOI(data), fdi.answ);
    uint64_t new_fh_id = fuse_open_out_get_fh(&foo);
    uint32_t new_open_flags = fuse_open_out_get_open_flags(&foo);

    fuse_ticket_release(fdi.tick);

    /*
     * KrakenFS (build 12): biglock was dropped across fdisp_wait_answ().
     * In callers that do not hold an exclusive nodelock (concurrent
     * VNOP_STRATEGY or shared-locked VNOP_READDIR), another thread may have
     * raced and installed a valid handle in this exact slot meanwhile. Reuse
     * the existing handle (incrementing its open_count) and release our
     * redundant fh_id instead of overwriting and leaking the winner.
     */
    if (FUFH_IS_VALID(fufh)) {
        FUFH_USE_INC(fufh);
        FUSE_OSAddAtomic(1, (SInt32 *)&fuse_fh_reuse_count);

        if (!fuse_isdeadfs_mp(vnode_mount(vp))) {
            struct fuse_dispatcher rfdi;
            struct fuse_abi_data   rfri;
            int rel_op = vnode_isdir(vp) ? FUSE_RELEASEDIR : FUSE_RELEASE;

            fdisp_init_abi(&rfdi, fuse_release_in, data);
            fdisp_make_vp(&rfdi, rel_op, vp, context);
            fuse_abi_data_init(&rfri, DATOI(data), rfdi.indata);
            fuse_release_in_set_fh(&rfri, new_fh_id);
            fuse_release_in_set_flags(&rfri, (uint32_t)oflags);
            fuse_insert_callback(rfdi.tick,
                                 &fuse_filehandle_release_noop_callback);
            fuse_insert_message(rfdi.tick);
            fuse_ticket_release(rfdi.tick);
        }

        return 0;
    }

    FUSE_OSAddAtomic(1, (SInt32 *)&fuse_fh_current);

    fufh->fh_id = new_fh_id;
    fufh->open_count = 1;
    fufh->open_flags = oflags;
    fufh->fuse_open_flags = new_open_flags;
    fufh->aux_count = 0;

    return 0;
}

int
fuse_filehandle_put(vnode_t vp, vfs_context_t context, fufh_type_t fufh_type,
                    fuse_op_waitfor_t waitfor)
{
    struct fuse_data       *data;
    struct fuse_dispatcher  fdi;
    struct fuse_abi_data    fri;
    struct fuse_vnode_data *fvdat = VTOFUD(vp);
    struct fuse_filehandle *fufh  = NULL;

    int err   = 0;
    int op    = FUSE_RELEASE;
    uint64_t fh_id;
    uint32_t open_flags;
    uint64_t agen;
    bool cached = false; /* KrakenFS (build 11) */

    fuse_trace_printf("fuse_filehandle_put(vp=%p, fufh_type=%d)\n",
                      vp, fufh_type);

    fufh = &(fvdat->fufh[fufh_type]);

    if (FUFH_IS_VALID(fufh)) {
        /* KrakenFS: was a panic (callers reset the use count first). */
        IOLog("krakenfs: filehandle_put called on a valid fufh (type=%d)\n",
              fufh_type);
        return EBUSY;
    }

    if (fuse_isdeadfs_mp(vnode_mount(vp))) {
        goto out;
    }

    /*
     * KrakenFS (build 7): the daemon must not see FUSE_RELEASE of a handle
     * before the asynchronous write-behind WRITEs that use it (write-back uses
     * the WRONLY or RDWR handle). Remember the handle first: while we wait (the
     * biglock is released) the strategy routine may open a new handle in this
     * now invalid slot, which is not ours to release.
     */
    fh_id = fufh->fh_id;
    open_flags = (uint32_t)fufh->open_flags;
    if (fufh_type != FUFH_RDONLY) {
        fuse_async_write_drain(vp);
    }

    data = fuse_get_mpdata(vnode_mount(vp));

    if (vnode_isdir(vp)) {
        op = FUSE_RELEASEDIR;
    }

    fdisp_init_abi(&fdi, fuse_release_in, data);
    fdisp_make_vp(&fdi, op, vp, context);
    fuse_abi_data_init(&fri, DATOI(data), fdi.indata);

    fuse_release_in_set_fh(&fri, fh_id);
    fuse_release_in_set_flags(&fri, open_flags);

    agen = fuse_attr_gen_get(fvdat); /* KrakenFS (build 11) */

    if (waitfor == FUSE_OP_FOREGROUNDED) {
        err = fdisp_wait_answ(&fdi);
        if (err) {
            goto out;
        }
        /*
         * KrakenFS (build 11): with kfs_attr_reply the answer carries vp's
         * attributes as the daemon has them now -- after every WRITE of this
         * handle (drained above) -- which is what a GETATTR would fetch. The
         * release itself changes nothing, so they are kept only if no change
         * completed since the request was sent.
         */
        cached = (fdi.iosize == fuse_attr_out_sizeof(DATOI(data)) &&
                  fuse_attr_reply(vp, fdi.answ, agen, false));
    } else {
        fuse_insert_callback(fdi.tick, &fuse_filehandle_release_noop_callback);
        fuse_insert_message(fdi.tick);
    }

    fuse_ticket_release(fdi.tick);

out:
    FUSE_OSAddAtomic(-1, (SInt32 *)&fuse_fh_current);
    /* KrakenFS (build 8): a release may change size/times, never identity. */
    if (!cached) {
        fuse_invalidate_attr_times(vp);
    }

    return err;
}
