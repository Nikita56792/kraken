/*
 * Copyright (c) 2006-2008 Amit Singh/Google Inc.
 * Copyright (c) 2010 Tuxera Inc.
 * Copyright (c) 2011-2012 Anatol Pomozov
 * Copyright (c) 2011-2017 Benjamin Fleischer
 * All rights reserved.
 */

#include "fuse_internal.h"

#include "fuse_ipc.h"
#include "fuse_kludges.h"
#include "fuse_locking.h"
#include "fuse_node.h"

#include <fuse_mount.h> /* KrakenFS (build 8): FUSE_MOPT_KFS_ASYNC_WRITES */

#if M_OSXFUSE_ENABLE_BIG_LOCK
#  include "fuse_biglock_vnops.h"
#endif

#include <stdbool.h>

#include <AvailabilityMacros.h>

/* msleep */

__private_extern__
int
fuse_internal_msleep(void *chan, lck_mtx_t *mtx, int pri, const char *wmesg,
                     struct timespec *ts, __unused struct fuse_data *data)
{
    int ret;
#if M_OSXFUSE_ENABLE_BIG_LOCK
    bool biglock_locked = false;

    if (data != NULL && fuse_biglock_have_lock(data->biglock)) {
        biglock_locked = true;
        fuse_biglock_unlock(data->biglock);
    }
#endif
    ret = msleep(chan, mtx, pri, wmesg, ts);
#if M_OSXFUSE_ENABLE_BIG_LOCK
    if (biglock_locked) {
        fuse_biglock_lock(data->biglock);
    }
#endif

    return ret;
}

/* access */

__private_extern__
int
fuse_internal_access(vnode_t                   vp,
                     int                       action,
                     vfs_context_t             context)
{
    int err = 0;
    int default_error = ENOTSUP;
    uint32_t mask = 0;
    mount_t mp;
    struct fuse_dispatcher  fdi;
    struct fuse_abi_data    fai;
    struct fuse_data       *data;

    fuse_trace_printf_func();

    mp = vnode_mount(vp);

    data = fuse_get_mpdata(mp);

    /* Allow for now; let checks be handled inline later. */
    if (fuse_isdeferpermissions_mp(mp)) {
        return 0;
    }

    /*
     * (action & KAUTH_VNODE_GENERIC_WRITE_BITS) on a read-only file system
     * would have been handled by higher layers.
     */

    if (!fuse_implemented(data, FSESS_NOIMPLBIT(ACCESS))) {
        return default_error;
    }

    if (vnode_isvroot(vp) || fuse_vfs_context_issuser(context)) {
        /*
         * Note: Starting with OS X 10.11 DesktopServicesHelper (which is
         * running as root) calls access(2) on behalf of Finder when trying to
         * delete a directory. Returning EPERM results in Finder aborting the
         * delete process. Therefore we are no longer blocking calls by root
         * even if allow_root and allow_other are not set.
         */
    } else {
        CHECK_BLANKET_DENIAL(vp, context, EPERM);
    }

    if (vnode_isdir(vp)) {
        if (action & (KAUTH_VNODE_LIST_DIRECTORY   |
                      KAUTH_VNODE_READ_EXTATTRIBUTES)) {
            mask |= R_OK;
        }
        if (action & (KAUTH_VNODE_ADD_FILE         |
                      KAUTH_VNODE_ADD_SUBDIRECTORY |
                      KAUTH_VNODE_DELETE_CHILD)) {
            mask |= W_OK;
        }
        if (action & KAUTH_VNODE_SEARCH) {
            mask |= X_OK;
        }
    } else {
        if (action & (KAUTH_VNODE_READ_DATA | KAUTH_VNODE_READ_EXTATTRIBUTES)) {
            mask |= R_OK;
        }
        if (action & (KAUTH_VNODE_WRITE_DATA | KAUTH_VNODE_APPEND_DATA)) {
            mask |= W_OK;
        }
        if (action & KAUTH_VNODE_EXECUTE) {
            mask |= X_OK;
        }
    }

    if (action & (KAUTH_VNODE_WRITE_ATTRIBUTES    |
                  KAUTH_VNODE_WRITE_EXTATTRIBUTES |
                  KAUTH_VNODE_WRITE_SECURITY)) {
        mask |= W_OK;
    }

    fdisp_init_abi(&fdi, fuse_access_in, data);
    fdisp_make_vp(&fdi, FUSE_ACCESS, vp, context);
    fuse_abi_data_init(&fai, DATOI(data), fdi.indata);

    fuse_access_in_set_mask(&fai, F_OK | mask);

    err = fdisp_wait_answ(&fdi);
    if (!err) {
        fuse_ticket_release(fdi.tick);
    }

    if (err == ENOSYS) {
        /*
         * Make sure we don't come in here again.
         */
        vfs_clearauthopaque(mp);
        fuse_clear_implemented(data, FSESS_NOIMPLBIT(ACCESS));
        err = default_error;
    }

    if (err == ENOENT) {

        const char *vname = NULL;

#if M_OSXFUSE_ENABLE_UNSUPPORTED
        vname = vnode_getname(vp);
#endif /* M_OSXFUSE_ENABLE_UNSUPPORTED */

        IOLog("krakenfs: disappearing vnode %p (name=%s type=%d action=%x)\n",
              vp, (vname) ? vname : "?", vnode_vtype(vp), action);

#if M_OSXFUSE_ENABLE_UNSUPPORTED
        if (vname) {
            vnode_putname(vname);
        }
#endif /* M_OSXFUSE_ENABLE_UNSUPPORTED */

        /*
         * On 10.4, I think I can get Finder to lock because of /.Trashes/<uid>
         * unless I use REVOKE_NONE here.
         */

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

#if M_OSXFUSE_ENABLE_EXCHANGE

/* exchange */

__private_extern__
int
fuse_internal_exchange(vnode_t       fvp,
                       const char   *fname,
                       size_t        flen,
                       vnode_t       tvp,
                       const char   *tname,
                       size_t        tlen,
                       int           options,
                       vfs_context_t context)
{
    struct fuse_data *data;
    struct fuse_dispatcher fdi;
    struct fuse_abi_data fei;
    struct fuse_vnode_data *ffud = VTOFUD(fvp);
    struct fuse_vnode_data *tfud = VTOFUD(tvp);
    vnode_t fdvp = ffud->parentvp;
    vnode_t tdvp = tfud->parentvp;
    void *next;
    int err = 0;

    data = fuse_get_mpdata(vnode_mount(fvp));

    /* KrakenFS: parentvp is NULL only for the root; never exchange that. */
    if (fdvp == NULLVP || tdvp == NULLVP) {
        return EINVAL;
    }

    fdata_wait_init(data);
    fdisp_init(&fdi, fuse_exchange_in_sizeof(DATOI(data)) + flen + tlen + 2);
    fdisp_make_vp(&fdi, FUSE_EXCHANGE, fvp, context);
    fuse_abi_data_init(&fei, DATOI(data), fdi.indata);

    fuse_exchange_in_set_olddir(&fei, VTOI(fdvp));
    fuse_exchange_in_set_newdir(&fei, VTOI(tdvp));
    fuse_exchange_in_set_options(&fei, (uint64_t)options);

    next = (char *)fdi.indata + fuse_exchange_in_sizeof(DATOI(data));

    memcpy(next, fname, flen);
    ((char *)next)[flen] = '\0';

    memcpy((char *)next + flen + 1, tname, tlen);
    ((char *)next)[flen + tlen + 1] = '\0';

#if M_OSXFUSE_ENABLE_BIG_LOCK
    fuse_biglock_unlock(data->biglock);
#endif
    ubc_msync(fvp, (off_t)0, (off_t)ffud->filesize, NULL,
              UBC_PUSHALL | UBC_INVALIDATE | UBC_SYNC);
    ubc_msync(tvp, (off_t)0, (off_t)tfud->filesize, NULL,
              UBC_PUSHALL | UBC_INVALIDATE | UBC_SYNC);
    /* KrakenFS (build 7): no write-behind WRITE may cross the exchange. */
    fuse_async_write_drain(fvp);
    fuse_async_write_drain(tvp);
#if M_OSXFUSE_ENABLE_BIG_LOCK
    fuse_biglock_lock(data->biglock);
#endif

    err = fdisp_wait_answ(&fdi);
    if (!err) {
        fuse_ticket_release(fdi.tick);

        if (fdvp) {
            fuse_invalidate_attr(fdvp);
        }
        if (tdvp && tdvp != fdvp) {
            fuse_invalidate_attr(tdvp);
        }

        fuse_invalidate_attr(fvp);
        fuse_invalidate_attr(tvp);

        fuse_vncache_purge(fvp);
        fuse_vncache_purge(tvp);

        /* Swap sizes */
        off_t tmpfilesize = ffud->filesize;
        ffud->filesize = tfud->filesize;
        tfud->filesize = tmpfilesize;

#if M_OSXFUSE_ENABLE_BIG_LOCK
        fuse_biglock_unlock(data->biglock);
#endif
        ubc_setsize(fvp, (off_t)ffud->filesize);
        ubc_setsize(tvp, (off_t)tfud->filesize);
#if M_OSXFUSE_ENABLE_BIG_LOCK
        fuse_biglock_lock(data->biglock);
#endif

        /*
         * KrakenFS: the original code swapped vp->v_name and vp->v_parent by
         * poking into struct vnode at hard-coded offsets. Use the
         * vnode_update_identity() KPI instead: fvp now carries the name and
         * parent of tvp and vice versa (the daemon swapped the directory
         * entries). vnode_update_identity() takes a usecount on the new
         * parent and drops the one on the old parent; we hold iocounts on
         * both parents meanwhile, so no parent can go inactive (and re-enter
         * the file system) inside those calls, and the biglock is released
         * because VNOP_INACTIVE may run when we drop the iocounts.
         */
        {
            uint64_t fparent_nodeid = ffud->parent_nodeid;
            uint64_t tparent_nodeid = tfud->parent_nodeid;
            bool have_f = false, have_t = false;

#if M_OSXFUSE_ENABLE_BIG_LOCK
            fuse_biglock_unlock(data->biglock);
#endif
            have_f = (vnode_get(fdvp) == 0);
            have_t = (vnode_get(tdvp) == 0);

            if (have_f && have_t) {
                vnode_update_identity(fvp, tdvp, tname, (int)tlen, 0,
                                      VNODE_UPDATE_PARENT | VNODE_UPDATE_NAME |
                                      VNODE_UPDATE_CACHE);
                vnode_update_identity(tvp, fdvp, fname, (int)flen, 0,
                                      VNODE_UPDATE_PARENT | VNODE_UPDATE_NAME |
                                      VNODE_UPDATE_CACHE);
            }

            if (have_t) {
                vnode_put(tdvp);
            }
            if (have_f) {
                vnode_put(fdvp);
            }
#if M_OSXFUSE_ENABLE_BIG_LOCK
            fuse_biglock_lock(data->biglock);
#endif

            if (have_f && have_t) {
                ffud->parentvp = tdvp;
                ffud->parent_nodeid = tparent_nodeid;
                tfud->parentvp = fdvp;
                tfud->parent_nodeid = fparent_nodeid;
            }
        }

        /*
         * Another approach (will need additional kernel support to work):
         *
         * vnode_t tmpvp = ffud->vp;
         * ffud->vp = tfud->vp;
         * tfud->vp = tmpvp;
         *
         * vnode_t tmpparentvp = ffud->parentvp;
         * ffud->parentvp = tfud->parentvp;
         * tfud->parentvp = tmpparentvp;
         *
         * off_t tmpfilesize = ffud->filesize;
         * ffud->filesize = tfud->filesize;
         * tfud->filesize = tmpfilesize;
         *
         * struct fuse_vnode_data tmpfud;
         * memcpy(&tmpfud, ffud, sizeof(struct fuse_vnode_data));
         * memcpy(ffud, tfud, sizeof(struct fuse_vnode_data));
         * memcpy(tfud, &tmpfud, sizeof(struct fuse_vnode_data));
         *
         * HNodeExchangeFromFSNode(ffud, tfud);
         */
    }

    return err;
}

#endif /* M_OSXFUSE_ENABLE_EXCHANGE */

/* fsync */

__private_extern__
int
fuse_internal_fsync_fh_callback(struct fuse_ticket *ftick, __unused uio_t uio)
{
    fuse_trace_printf_func();

    if (ftick->tk_aw_ohead.error == ENOSYS) {
        if (fticket_opcode(ftick) == FUSE_FSYNC) {
            fuse_clear_implemented(ftick->tk_data, FSESS_NOIMPLBIT(FSYNC));
        } else if (fticket_opcode(ftick) == FUSE_FSYNCDIR) {
            fuse_clear_implemented(ftick->tk_data, FSESS_NOIMPLBIT(FSYNCDIR));
        } else {
            IOLog("krakenfs: unexpected opcode in sync handling\n");
        }
    }

    return 0;
}

__private_extern__
int
fuse_internal_fsync_fh(vnode_t                 vp,
                       vfs_context_t           context,
                       struct fuse_filehandle *fufh,
                       fuse_op_waitfor_t       waitfor)
{
    return fuse_internal_fsync_fh_flags(vp, context, fufh, waitfor, 0);
}

/*
 * KrakenFS: `extra` is OR-ed into fsync_flags: KFS_FSYNC_FULL asks the daemon for F_FULLFSYNC
 * durability (the caller used fcntl(F_FULLFSYNC)); a plain fsync gets fsync(2) semantics, as on
 * APFS.
 */
__private_extern__
int
fuse_internal_fsync_fh_flags(vnode_t                 vp,
                             vfs_context_t           context,
                             struct fuse_filehandle *fufh,
                             fuse_op_waitfor_t       waitfor,
                             uint32_t                extra)
{
    int err = 0;
    int op = FUSE_FSYNC;
    struct fuse_abi_data ffsi;
    struct fuse_dispatcher fdi;
    struct fuse_data *data = fuse_get_mpdata(vnode_mount(vp));

    fuse_trace_printf_func();

    fdisp_init_abi(&fdi, fuse_fsync_in, data);
    if (vnode_isdir(vp)) {
        op = FUSE_FSYNCDIR;
    }

    fdisp_make_vp(&fdi, op, vp, context);
    fuse_abi_data_init(&ffsi, DATOI(data), fdi.indata);

    fuse_fsync_in_set_fh(&ffsi, fufh->fh_id);
    fuse_fsync_in_set_fsync_flags(&ffsi, 1 /* datasync */ | extra);

    if (waitfor == FUSE_OP_FOREGROUNDED) {
        err = fdisp_wait_answ(&fdi);
        if (err) {
            if (err == ENOSYS) {
                if (op == FUSE_FSYNC) {
                    fuse_clear_implemented(data, FSESS_NOIMPLBIT(FSYNC));
                } else if (op == FUSE_FSYNCDIR) {
                    fuse_clear_implemented(data, FSESS_NOIMPLBIT(FSYNCDIR));
                }
            }
            goto out;
        }
    } else {
        fuse_insert_callback(fdi.tick, &fuse_internal_fsync_fh_callback);
        fuse_insert_message(fdi.tick);
    }

    fuse_ticket_release(fdi.tick);

out:
    return err;
}

__private_extern__
int
fuse_internal_fsync_vp(vnode_t vp, vfs_context_t context)
{
    return fuse_internal_fsync_vp_flags(vp, context, 0);
}

__private_extern__
int
fuse_internal_fsync_vp_flags(vnode_t vp, vfs_context_t context, uint32_t extra)
{
    struct fuse_filehandle *fufh;
    struct fuse_vnode_data *fvdat = VTOFUD(vp);

    int type, err = 0, tmp_err = 0;

    mount_t mp = vnode_mount(vp);

#if M_OSXFUSE_ENABLE_BIG_LOCK
    struct fuse_data *data = fuse_get_mpdata(mp);
    fuse_biglock_unlock(data->biglock);
#endif
    /*
     * KrakenFS: IO_SYNC — fsync must not return before the dirty pages have
     * reached the daemon (cluster_push(vp, 0) only started the write-back).
     * After a failed write-back, every page still dirty is pushed again: the
     * pages stay dirty but are no longer tracked by the cluster layer, so a
     * retry (and a repeated error) comes only from ubc_msync. The error an
     * fsync reports is thus derived from the pages as they are now.
     */
    /*
     * KrakenFS (build 7): wait for the asynchronous write-behind WRITEs first
     * in our own drain (bounded: stall check + watchdog) rather than only in
     * cluster_push's vnode_waitforwrites(), which has no timeout. Lock-safe:
     * the node lock is held, the biglock is not, completions need neither.
     */
    fuse_async_write_drain(vp);
    cluster_push(vp, IO_SYNC);
    /*
     * KrakenFS (build 7): cluster_push(IO_SYNC) already waits for v_numoutput
     * to reach 0 (vnode_waitforwrites), which covers the asynchronous
     * write-behind WRITEs; wait for their bookkeeping as well, so that their
     * errors are recorded (and their pages retried below) before this fsync
     * reports.
     */
    fuse_async_write_drain(vp);
    fuse_retry_dirty_pages(vp, fvdat);
#if M_OSXFUSE_ENABLE_BIG_LOCK
    fuse_biglock_lock(data->biglock);
#endif

    /*
     * struct timeval tv;
     * int wait = (waitfor == MNT_WAIT)
     *
     * In another world, we could be doing something like:
     *
     * buf_flushdirtyblks(vp, wait, 0, (char *)"fuse_fsync");
     * microtime(&tv);
     * ...
     */

    /*
     * - UBC and vnode are in lock-step.
     * - Can call vnode_isinuse().
     * - Can call ubc_msync().
     */

    if (!fuse_implemented(fuse_get_mpdata(mp), (vnode_isdir(vp) ?
                FSESS_NOIMPLBIT(FSYNCDIR) : FSESS_NOIMPLBIT(FSYNC)))) {
        err = ENOSYS;
        goto out;
    }

    for (type = 0; type < FUFH_MAXTYPE; type++) {
        fufh = &(fvdat->fufh[type]);
        if (FUFH_IS_VALID(fufh)) {
            tmp_err = fuse_internal_fsync_fh_flags(vp, context, fufh,
                                                   FUSE_OP_FOREGROUNDED, extra);
            if (tmp_err) {
                err = tmp_err;
            }
        }
    }

out:
    if ((err == ENOSYS) && !fuse_isnosyncwrites_mp(mp)) {
        err = 0;
    }

    /*
     * KrakenFS: a write-back that failed after write() returned (the push
     * above, or an earlier page-out) is reported here, once.
     */
    {
        int werr = fuse_take_werror(fvdat);
        if (werr && !err) {
            err = werr;
        }
    }

    return err;
}

/* getattr sidekicks */
__private_extern__
int
fuse_internal_loadxtimes(vnode_t vp, struct vnode_attr *out_vap,
                         vfs_context_t context)
{
    struct vnode_attr *in_vap = VTOVA(vp);
    struct fuse_data *data = fuse_get_mpdata(vnode_mount(vp));
    struct fuse_dispatcher fdi;
    struct fuse_abi_data fgxo;
    int isvroot = vnode_isvroot(vp);
    struct timespec t = { 0, 0 };
    const struct timespec kZeroTime = { 0, 0 };
    int err = 0;

    if (!(data->dataflags & FSESS_XTIMES)) {
        /* We don't return anything. */
        goto out;
    }

    if (VTOFUD(vp)->c_flag & C_XTIMES_VALID) {
        VATTR_RETURN(out_vap, va_backup_time, in_vap->va_backup_time);
        VATTR_RETURN(out_vap, va_create_time, in_vap->va_create_time);
        goto out;
    }

    if (!fuse_implemented(data, FSESS_NOIMPLBIT(GETXTIMES))) {
        goto fake;
    }

    if (fuse_isdeadfs(vp) && isvroot) {
        goto fake;
    }

    if (!(data->dataflags & FSESS_INITED) && isvroot) {
        goto fake;
    }

    err = fdisp_simple_putget_vp(&fdi, FUSE_GETXTIMES, vp, context);
    if (err) {
        /*
         * KrakenFS: remember that the daemon does not implement GETXTIMES
         * (otherwise every getattrlist() asking for backup/creation times
         * costs a round trip).
         */
        if (err == ENOSYS) {
            fuse_clear_implemented(data, FSESS_NOIMPLBIT(GETXTIMES));
        }
        /* We don't ever treat this as a hard error. */
        err = 0;
        goto fake;
    }

    fuse_abi_data_init(&fgxo, DATOI(data), fdi.answ);

    t.tv_sec = (time_t)fuse_getxtimes_out_get_bkuptime(&fgxo); /* XXX: truncation */
    t.tv_nsec = fuse_getxtimes_out_get_bkuptimensec(&fgxo);
    VATTR_RETURN(in_vap, va_backup_time, t);
    VATTR_RETURN(out_vap, va_backup_time, t);

    t.tv_sec = (time_t)fuse_getxtimes_out_get_crtime(&fgxo); /* XXX: truncation */
    t.tv_nsec = fuse_getxtimes_out_get_crtimensec(&fgxo);
    VATTR_RETURN(in_vap, va_create_time, t);
    VATTR_RETURN(out_vap, va_create_time, t);

    fuse_ticket_release(fdi.tick);

    VTOFUD(vp)->c_flag |= C_XTIMES_VALID;

    goto out;

fake:
    VATTR_RETURN(out_vap, va_backup_time, kZeroTime);
    VATTR_RETURN(out_vap, va_create_time, kZeroTime);

out:
    return err;
}

/* setattr sidekicks */
__private_extern__
int
fuse_internal_attr_vat2fsai(mount_t               mp,
                            vnode_t               vp,
                            struct vnode_attr    *vap,
                            struct fuse_abi_data *fsai,
                            uint64_t             *newsize)
{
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

    struct fuse_filehandle *fufh = NULL;
    fufh_type_t fufh_type = FUFH_WRONLY;
    struct fuse_vnode_data *fvdat = VTOFUD(vp);

    int sizechanged = 0;
    uid_t nuid;
    gid_t ngid;
    uint32_t valid = 0;

    if (newsize) {
        *newsize = 0;
    }

    fufh = &(fvdat->fufh[fufh_type]);

    if (!FUFH_IS_VALID(fufh)) {
        fufh_type = FUFH_RDWR;
        fufh = &(fvdat->fufh[fufh_type]);
        if (!FUFH_IS_VALID(fufh)) {
            fufh = NULL;
        }
    }

    if (fufh) {
        fuse_setattr_in_set_fh(fsai, fufh->fh_id);
        valid |= FATTR_FH;
    }

    nuid = VATTR_IS_ACTIVE(vap, va_uid) ? vap->va_uid : (uid_t)VNOVAL;
    if (nuid != (uid_t)VNOVAL) {
        fuse_setattr_in_set_uid(fsai, nuid);
        valid |= FATTR_UID;
    }
    VATTR_SET_SUPPORTED(vap, va_uid);

    ngid = VATTR_IS_ACTIVE(vap, va_gid) ? vap->va_gid : (gid_t)VNOVAL;
    if (ngid != (gid_t)VNOVAL) {
        fuse_setattr_in_set_gid(fsai, ngid);
        valid |= FATTR_GID;
    }
    VATTR_SET_SUPPORTED(vap, va_gid);

    if (VATTR_IS_ACTIVE(vap, va_data_size)) {

        // Truncate to a new value.
        fuse_setattr_in_set_size(fsai, vap->va_data_size);
        sizechanged = 1;
        if (newsize) {
            *newsize = vap->va_data_size;
        }
        valid |= FATTR_SIZE;
    }
    VATTR_SET_SUPPORTED(vap, va_data_size);

    /*
     * Possible timestamps:
     *
     * macOS                                             Linux  FUSE API
     *
     * va_access_time    last access time                atime  atime
     * va_backup_time    last backup time                -      -
     * va_change_time    last metadata change time       ctime* -
     * va_create_time    creation time                   -      -
     * va_modify_time    last data modification time     mtime  mtime
     *
     */

    if (VATTR_IS_ACTIVE(vap, va_access_time)) {
        fuse_setattr_in_set_atime(fsai, vap->va_access_time.tv_sec);
        /* XXX: truncation */
        fuse_setattr_in_set_atimensec(fsai, (uint32_t)vap->va_access_time.tv_nsec);
        valid |=  FATTR_ATIME;
    }
    VATTR_SET_SUPPORTED(vap, va_access_time);

    if (VATTR_IS_ACTIVE(vap, va_modify_time)) {
        fuse_setattr_in_set_mtime(fsai, vap->va_modify_time.tv_sec);
        /* XXX: truncation */
        fuse_setattr_in_set_mtimensec(fsai, (uint32_t)vap->va_modify_time.tv_nsec);
        valid |=  FATTR_MTIME;
    }
    VATTR_SET_SUPPORTED(vap, va_modify_time);

    if (VATTR_IS_ACTIVE(vap, va_backup_time) && fuse_isxtimes_mp(mp)) {
        fuse_setattr_in_set_bkuptime(fsai, vap->va_backup_time.tv_sec);
        /* XXX: truncation */
        fuse_setattr_in_set_bkuptimensec(fsai, (uint32_t)vap->va_backup_time.tv_nsec);
        valid |= FATTR_BKUPTIME;
        VATTR_SET_SUPPORTED(vap, va_backup_time);
    }

    if (VATTR_IS_ACTIVE(vap, va_change_time)) {
        if (fuse_isxtimes_mp(mp)) {
            fuse_setattr_in_set_chgtime(fsai, vap->va_change_time.tv_sec);
            /* XXX: truncation */
            fuse_setattr_in_set_chgtimensec(fsai, (uint32_t)vap->va_change_time.tv_nsec);
            valid |=  FATTR_CHGTIME;
            VATTR_SET_SUPPORTED(vap, va_change_time);
        }
    }

    if (VATTR_IS_ACTIVE(vap, va_create_time) && fuse_isxtimes_mp(mp)) {
        fuse_setattr_in_set_crtime(fsai, vap->va_create_time.tv_sec);
        /* XXX: truncation */
        fuse_setattr_in_set_crtimensec(fsai, (uint32_t)vap->va_create_time.tv_nsec);
        valid |= FATTR_CRTIME;
        VATTR_SET_SUPPORTED(vap, va_create_time);
    }

    if (VATTR_IS_ACTIVE(vap, va_mode)) {
        fuse_setattr_in_set_mode(fsai, (vap->va_mode & ALLPERMS) | (VTTOIF(vnode_vtype(vp)) & S_IFMT));
        valid |= FATTR_MODE;
    }
    VATTR_SET_SUPPORTED(vap, va_mode);

    if (VATTR_IS_ACTIVE(vap, va_flags)) {
        fuse_setattr_in_set_flags(fsai, vap->va_flags);
        valid |= FATTR_FLAGS;
    }
    VATTR_SET_SUPPORTED(vap, va_flags);

    fuse_setattr_in_set_valid(fsai, valid);

    /*
     * We /are/ OK with va_acl, va_guuid, and va_uuuid passing through here.
     */

    return sizechanged;
}

/* ioctl */
__private_extern__
int
fuse_internal_ioctl_avfi(vnode_t vp, __unused vfs_context_t context,
                         struct fuse_avfi_ioctl *avfi)
{
    int err = 0;
    int ret = 0;
    uint32_t hint = 0;
#if M_OSXFUSE_ENABLE_BIG_LOCK
    struct fuse_data *data;
#endif

    if (!avfi) {
        return EINVAL;
    }

    if (avfi->cmd & FUSE_AVFI_MARKGONE) {

        /*
         * TBD
         */
        return EINVAL;
    }

#if M_OSXFUSE_ENABLE_BIG_LOCK
    data = fuse_get_mpdata(vnode_mount(vp));

    /*
     * We could have been called by fuse_vnop_ioctl (biglock locked) or
     * by fuse_device_ioctl (biglock unlocked), therefore make sure
     * biglock is locked before trying to unlock it.
     */
    bool biglock_locked = fuse_biglock_have_lock(data->biglock);
#endif

    /* The result of this /does/ alter our return value. */
    if (avfi->cmd & FUSE_AVFI_UBC) {
        int ubc_flags = avfi->ubc_flags & (UBC_PUSHDIRTY  | UBC_PUSHALL |
                                           UBC_INVALIDATE | UBC_SYNC);
#if M_OSXFUSE_ENABLE_BIG_LOCK
        if (biglock_locked) {
            fuse_biglock_unlock(data->biglock);
        }
#endif
        err = ubc_msync(vp, (off_t)0, ubc_getsize(vp), (off_t*)0, ubc_flags);
#if M_OSXFUSE_ENABLE_BIG_LOCK
        if (biglock_locked) {
            fuse_biglock_lock(data->biglock);
        }
#endif
        if (err) {
            ret = err;
        }
    }

    if (avfi->cmd & FUSE_AVFI_UBC_SETSIZE) {
        if (VTOFUD(vp)->filesize != avfi->size) {
            hint |= NOTE_WRITE;
            if (avfi->size > VTOFUD(vp)->filesize) {
                hint |= NOTE_EXTEND;
            }
            VTOFUD(vp)->filesize = avfi->size;
#if M_OSXFUSE_ENABLE_BIG_LOCK
            if (biglock_locked) {
                fuse_biglock_unlock(data->biglock);
            }
#endif /* M_OSXFUSE_ENABLE_BIG_LOCK */
            ubc_setsize(vp, avfi->size);
#if M_OSXFUSE_ENABLE_BIG_LOCK
            if (biglock_locked) {
                fuse_biglock_lock(data->biglock);
            }
#endif
        }
        (void)fuse_invalidate_attr(vp);
    }

    /* The result of this doesn't alter our return value. */
    if (avfi->cmd & FUSE_AVFI_PURGEATTRCACHE) {
        hint |= NOTE_ATTRIB;
        (void)fuse_invalidate_attr(vp);
    }

    /* The result of this doesn't alter our return value. */
    if (avfi->cmd & FUSE_AVFI_PURGEVNCACHE) {
        (void)fuse_vncache_purge(vp);
    }

    if (avfi->cmd & FUSE_AVFI_KNOTE) {
        hint |= avfi->note;
    }

    if (hint) {
        FUSE_KNOTE(vp, hint);
    }

    return ret;
}

/* readdir */

__private_extern__
int
fuse_internal_readdir(vnode_t                 vp,
                      uio_t                   uio,
                      int                     flags,
                      vfs_context_t           context,
                      struct fuse_filehandle *fufh,
                      struct fuse_iov        *cookediov,
                      int                    *numdirent)
{
    int err = 0;
    struct fuse_dispatcher  fdi;
    struct fuse_abi_data    fri;
    struct fuse_data       *data;
    uint32_t size = 0;

    if (uio_resid(uio) == 0) {
        return 0;
    }

    data = fuse_get_mpdata(vnode_mount(vp));

    fdata_wait_init(data);
    fdisp_init(&fdi, 0);

    /* Note that we DO NOT have a UIO_SYSSPACE here (so no need for p2p I/O). */

    while (uio_resid(uio) > 0) {
        data = fuse_get_mpdata(vnode_mount(vp));

        fdi.iosize = fuse_read_in_sizeof(DATOI(data));
        fdisp_make_vp(&fdi, FUSE_READDIR, vp, context);
        fuse_abi_data_init(&fri, DATOI(data), fdi.indata);

        size = (uint32_t)uio_resid(uio);
        if (flags & VNODE_READDIR_EXTENDED) {
            /*
             * Our user space buffer needs to be smaller since re-packing will
             * expand each struct fuse_dirent.
             *
             * The worse case (when the name length is 8) corresponds to a
             * struct direntry size of 40 bytes (8-byte aligned) and a struct
             * fuse_dirent size of 32 bytes (8-byte aligned). So having a buffer
             * that is 4/5 the size will prevent us from reading more than we
             * can pack.
             */
            size = 4 * size / 5;
        }
        size = (uint32_t)FUSE_MIN(size, data->iosize);

        fuse_read_in_set_fh(&fri, fufh->fh_id);
        fuse_read_in_set_offset(&fri, uio_offset(uio));
        fuse_read_in_set_size(&fri, size);
        fuse_read_in_set_read_flags(&fri, 0);
        fuse_read_in_set_lock_owner(&fri, 0);
        fuse_read_in_set_flags(&fri, 0);

        err = fdisp_wait_answ(&fdi);
        if (err) {
            goto out;
        }

        err = fuse_internal_readdir_processdata(vp, uio, flags, size,
                                                fdi.answ, fdi.iosize,
                                                cookediov, numdirent);
        if (err) {
            break;
        }
    }

/* done: */

    if (fdi.tick) {
        fuse_ticket_release(fdi.tick);
    }

out:
    return ((err == -1) ? 0 : err);
}

#define DIRENT32_LEN(namlen) \
    ((sizeof(struct dirent) - (FUSE_MAXNAMLEN + 1) + (namlen) + 1 + 3) & ~3)

#define DIRENT64_LEN(namlen) \
    ((sizeof(struct direntry) - MAXPATHLEN + (namlen) + 1 + 7) & ~7)

__private_extern__
int
fuse_internal_readdir_processdata(vnode_t          vp,
                                  uio_t            uio,
                                  int              flags,
                         __unused size_t           reqsize,
                                  void            *buf,
                                  size_t           bufsize,
                                  struct fuse_iov *cookediov,
                                  int             *numdirent)
{
    int err = 0;
    int cou = 0;
    int n = 0;
    size_t bytesavail = 0;
    size_t freclen = 0;

    struct fuse_dirent *fudge = NULL;
    struct dirent *de32 = NULL;
    struct direntry *de64 = NULL;
    char *de_name = NULL;

    if (bufsize < FUSE_NAME_OFFSET) {
        return -1;
    }

    /*
     * KrakenFS (build 12): drop biglock across uiomove() (and dirent packing
     * of caller-private cookediov/buf). If the destination buffer is backed by
     * an mmap of a file on this same mount, uiomove() page-faults into
     * VNOP_PAGEIN -> fuse_biglock_lock(), which would panic with "max-locked
     * recursive lock" while biglock is held.
     */
#if M_OSXFUSE_ENABLE_BIG_LOCK
    struct fuse_data *data = fuse_get_mpdata(vnode_mount(vp));
    bool biglock_locked = (data != NULL && fuse_biglock_have_lock(data->biglock));
    if (biglock_locked) {
        fuse_biglock_unlock(data->biglock);
    }
#endif

    for (;;) {

        if (bufsize < FUSE_NAME_OFFSET) {
            err = -1;
            break;
        }

        fudge = (struct fuse_dirent *)buf;
        freclen = FUSE_DIRENT_SIZE(fudge);

        cou++;

        if (bufsize < freclen) {
            err = ((cou == 1) ? -1 : 0);
            break;
        }

        /*
         * if (isbzero(buf, FUSE_NAME_OFFSET)) {
         *     // zero-pad incomplete buffer
         *     ...
         *     err = -1;
         *     break;
         * }
         */

        if (!fudge->namelen) {
            err = EINVAL;
            break;
        }

        if (fudge->namelen > FUSE_KFS_MAXNAMEBYTES) {
            err = EIO;
            break;
        }

        /*
         * KrakenFS (build 10): a name longer than a legacy struct dirent holds
         * (getdirentries(2); readdir(3) uses the extended entries) is left
         * out of that listing, as it cannot be represented.
         */
        if (!(flags & VNODE_READDIR_EXTENDED) && fudge->namelen > FUSE_MAXNAMLEN) {
            buf = (char *)buf + freclen;
            bufsize -= freclen;
            uio_setoffset(uio, fudge->off);
            continue;
        }

        if (flags & VNODE_READDIR_EXTENDED) {
            bytesavail = DIRENT64_LEN(fudge->namelen);
        } else {
            bytesavail = DIRENT32_LEN(fudge->namelen);
        }

        if (bytesavail > (size_t)uio_resid(uio)) {
            err = -1;
            break;
        }

        fiov_refresh(cookediov);
        fiov_adjust(cookediov, bytesavail);

        if (flags & VNODE_READDIR_EXTENDED) {
            /* namelen <= FUSE_KFS_MAXNAMEBYTES < MAXPATHLEN (d_name's size) */
            de64 = (struct direntry *)cookediov->base;
            de64->d_ino = fudge->ino;
            de64->d_seekoff = 0;
            de64->d_reclen = (uint16_t)bytesavail;
            de64->d_namlen = (uint16_t)fudge->namelen;
            de64->d_type = (uint8_t)fudge->type;
            de_name = de64->d_name;
        } else {
            de32 = (struct dirent *)cookediov->base;
            de32->d_ino = (ino_t)fudge->ino;
            de32->d_reclen = (uint16_t)bytesavail;
            de32->d_type = (uint8_t)fudge->type;
            de32->d_namlen = (uint8_t)fudge->namelen;
            de_name = de32->d_name;
        }

        // Filter out any ._* files if the mount is configured as such
        if (fuse_skip_apple_double_mp(vnode_mount(vp),
                                      fudge->name, fudge->namelen)) {
            if (flags & VNODE_READDIR_EXTENDED) {
                de64->d_ino = 0;
                de64->d_type = DT_WHT;
            } else {
                de32->d_ino = 0;
                de32->d_type = DT_WHT;
            }
        }

        memcpy(de_name, (char *)buf + FUSE_NAME_OFFSET, fudge->namelen);
        de_name[fudge->namelen] = '\0';

        err = uiomove(cookediov->base, (int)cookediov->len, uio);
        if (err) {
            break;
        }

        n++;

        buf = (char *)buf + freclen;
        bufsize -= freclen;
        uio_setoffset(uio, fudge->off);
    }

#if M_OSXFUSE_ENABLE_BIG_LOCK
    if (biglock_locked) {
        fuse_biglock_lock(data->biglock);
    }
#endif

    if (!err && numdirent) {
        *numdirent = n;
    }

    return err;
}

/* KrakenFS (build 11): attributes in answers (see fuse_internal.h) */

bool
fuse_attr_cache_reply(vnode_t vp, void *attr_out, uint64_t gen, bool changed)
{
    struct fuse_vnode_data *fvdat = VTOFUD(vp);
    struct fuse_data *data;
    struct fuse_abi_data fao;
    struct fuse_abi_data fa;
    bool current;

    if (fvdat == NULL || attr_out == NULL) {
        return false;
    }
    data = fuse_get_mpdata(vnode_mount(vp));
    fuse_abi_data_init(&fao, DATOI(data), attr_out);
    fuse_abi_data_init(&fa, fao.fad_version, fuse_attr_out_get_attr(&fao));

    /* Only the attributes of this very node, of the vnode's type. */
    if (fuse_attr_get_ino(&fa) != VTOI(vp) ||
        IFTOVT(fuse_attr_get_mode(&fa)) != vnode_vtype(vp)) {
        return false;
    }

    current = changed ? fuse_attr_gen_claim(fvdat, gen)
                      : (fuse_attr_gen_get(fvdat) == gen);
    if (!current) {
        return false;
    }

    /*
     * No biglock drop from here to the end: every writer of the cached
     * attributes of a vnode holds the biglock, so none interleaves. A
     * write-behind completion may still bump attr_gen concurrently (without
     * the biglock); attr_fill_gen then no longer matches and the cache is
     * simply not used.
     */
    cache_attrs(vp, fuse_attr_out, &fao);
    fvdat->attr_fill_gen = changed ? gen + 1 : gen;
    fvdat->flag |= FN_NO_AUTO_NOTIFY;
    fvdat->c_flag &= ~C_XTIMES_VALID;
    return true;
}

bool
fuse_attr_reply(vnode_t vp, void *attr_out, uint64_t gen, bool changed)
{
    struct fuse_data *data = fuse_get_mpdata(vnode_mount(vp));

    if (data == NULL || !fuse_attr_reply_mount(data) || !fuse_attr_reply_enabled) {
        return false;
    }
    if (!fuse_attr_cache_reply(vp, attr_out, gen, changed)) {
        return false;
    }
    FUSE_OSAddAtomic(1, (SInt32 *)&fuse_attr_replies);
    return true;
}

/* remove */

static int
fuse_internal_remove_callback(vnode_t vp, void *cargs)
{
    struct vnode_attr *vap;
    uint64_t target_nlink;
#if M_OSXFUSE_ENABLE_BIG_LOCK
    struct fuse_data *data = fuse_get_mpdata(vnode_mount(vp));
    bool biglock_locked = false;
#endif

    target_nlink = *(uint64_t *)cargs;

    if (!vnode_isreg(vp)) {
        return VNODE_RETURNED;
    }

#if M_OSXFUSE_ENABLE_BIG_LOCK
    if (data != NULL && !fuse_biglock_have_lock(data->biglock)) {
        fuse_biglock_lock(data->biglock);
        biglock_locked = true;
    }
#endif
    vap = VTOVA(vp);
    /* somewhat lame "heuristics", but you got better ideas? */
    if (vap->va_nlink == target_nlink) {
        fuse_invalidate_attr(vp);
    }
#if M_OSXFUSE_ENABLE_BIG_LOCK
    if (biglock_locked) {
        fuse_biglock_unlock(data->biglock);
    }
#endif

    return VNODE_RETURNED;
}

__private_extern__
int
fuse_internal_remove(vnode_t               dvp,
                     vnode_t               vp,
                     struct componentname *cnp,
                     enum fuse_opcode      op,
                     vfs_context_t         context)
{
    struct fuse_dispatcher fdi;

    struct vnode_attr *vap = VTOVA(vp);
    int need_invalidate = 0;
    uint64_t target_nlink = 0;
    uint64_t dgen;
    mount_t mp = vnode_mount(vp);
    struct fuse_data *data = fuse_get_mpdata(mp);

    int err = 0;

    fdata_wait_init(data);
    fdisp_init(&fdi, cnp->cn_namelen + 1);
    fdisp_make_vp(&fdi, op, dvp, context);

    memcpy(fdi.indata, cnp->cn_nameptr, cnp->cn_namelen);
    ((char *)fdi.indata)[cnp->cn_namelen] = '\0';

    if ((vap->va_nlink > 1) && vnode_isreg(vp)) {
        need_invalidate = 1;
        target_nlink = vap->va_nlink;
    }

    /* KrakenFS (build 11): dvp's change count when the request leaves. */
    dgen = fuse_attr_gen_get(VTOFUD(dvp));

    err = fdisp_wait_answ(&fdi);
    if (!err) {
        /*
         * KrakenFS (build 11): with kfs_attr_reply the answer may carry dvp's
         * attributes after the removal (one fuse_attr_out); otherwise
         * (KrakenFS build 8) only times/size/nlink of dvp changed.
         */
        if (!(fdi.iosize == fuse_attr_out_sizeof(DATOI(data)) &&
              fuse_attr_reply(dvp, fdi.answ, dgen, true))) {
            fuse_invalidate_attr_times(dvp);
        }
        fuse_ticket_release(fdi.tick);
        /*
         * KrakenFS (build 11): the daemon removed the entry cnp resolves to
         * (store unlink/rmdir: exact spelling or the one folding alike).
         */
        fuse_dir_removed(dvp, cnp->cn_nameptr, (size_t)cnp->cn_namelen);
    } else {
        fuse_invalidate_attr_times(dvp);
    }

    /* KrakenFS (build 8): times/nlink of vp only. */
    fuse_invalidate_attr_times(vp);

    /*
     * XXX: M_OSXFUSE_INVALIDATE_CACHED_VATTRS_UPON_UNLINK
     *
     * Consider the case where vap->va_nlink > 1 for the entity being
     * removed. In our world, other in-memory vnodes that share a link
     * count each with this one may not know right way that this one just
     * got deleted. We should let them know, say, through a vnode_iterate()
     * here and a callback that does fuse_invalidate_attr(vp) on each
     * relevant vnode.
     */
    if (need_invalidate && !err) {
        if (!vfs_busy(mp, LK_NOWAIT)) {
#if M_OSXFUSE_ENABLE_BIG_LOCK
            fuse_biglock_unlock(data->biglock);
#endif
            vnode_iterate(mp, 0, fuse_internal_remove_callback,
                          (void *)&target_nlink);
#if M_OSXFUSE_ENABLE_BIG_LOCK
            fuse_biglock_lock(data->biglock);
#endif
            vfs_unbusy(mp);
        } else {
            IOLog("krakenfs: skipping link count fixup upon remove\n");
        }
    }

    return err;
}

/* rename */

__private_extern__
int
fuse_internal_rename(vnode_t               fdvp,
                     vnode_t               fvp,
                     struct componentname *fcnp,
                     vnode_t               tdvp,
                     vnode_t               tvp,
                     struct componentname *tcnp,
                     uint32_t              flags,
                     vfs_context_t         context)
{
    struct fuse_data *data;
    struct fuse_dispatcher fdi;
    struct fuse_abi_data fri;
    void *next;
    int err = 0;
    uint64_t fdgen, tdgen, fgen; /* KrakenFS (build 11) */
    /*
     * KrakenFS (build 10): renamex_np flags (VFS_RENAME_SWAP / VFS_RENAME_EXCL)
     * travel in FUSE_RENAME2; a plain rename stays FUSE_RENAME.
     */
    size_t insize;

    data = fuse_get_mpdata(vnode_mount(fdvp));
    insize = flags ? sizeof(struct fuse_rename2_in) :
                     (size_t)fuse_rename_in_sizeof(DATOI(data));

    fdata_wait_init(data);
    fdisp_init(&fdi, insize + fcnp->cn_namelen + tcnp->cn_namelen + 2);
    fdisp_make_vp(&fdi, flags ? FUSE_RENAME2 : FUSE_RENAME, fdvp, context);
    next = (char *)fdi.indata + insize;

    if (flags) {
        struct fuse_rename2_in *r2 = (struct fuse_rename2_in *)fdi.indata;

        r2->newdir  = VTOI(tdvp);
        r2->flags   = flags;
        r2->padding = 0;
    } else {
        fuse_abi_data_init(&fri, DATOI(data), fdi.indata);
        fuse_rename_in_set_newdir(&fri, VTOI(tdvp));
    }

    memcpy(next, fcnp->cn_nameptr, fcnp->cn_namelen);
    ((char *)next)[fcnp->cn_namelen] = '\0';

    memcpy((char *)next + fcnp->cn_namelen + 1, tcnp->cn_nameptr,
           tcnp->cn_namelen);
    ((char *)next)[fcnp->cn_namelen + tcnp->cn_namelen + 1] = '\0';

    /*
     * KrakenFS (build 11): the change counts when the request leaves, and the
     * target name is counted in tdvp (complete directories) before the daemon
     * can create it.
     */
    fdgen = fuse_attr_gen_get(VTOFUD(fdvp));
    tdgen = fuse_attr_gen_get(VTOFUD(tdvp));
    fgen = fuse_attr_gen_get(VTOFUD(fvp));
    /*
     * KrakenFS (build 12): on VFS_RENAME_SWAP both names already exist and stay
     * present in their respective directories; do not inflate tdvp's count.
     */
    if (!(flags & VFS_RENAME_SWAP)) {
        fuse_dir_created(tdvp, tcnp->cn_nameptr, (size_t)tcnp->cn_namelen);
    }

    err = fdisp_wait_answ(&fdi);
    if (!err) {
        struct fuse_vnode_data *ffvdat;
        size_t ao = (size_t)fuse_attr_out_sizeof(DATOI(data));
        /*
         * KrakenFS (build 11): with kfs_attr_reply the daemon answers a rename
         * that moved an entry out of the source name with three fuse_attr_out:
         * fdvp, tdvp (fdvp again if the same) and the node now at the target
         * name, after the rename. It sends none when the source entry did not
         * leave (a rename between two names of one node, which POSIX makes a
         * no-op; a change of spelling only), and for RENAME_SWAP none either.
         */
        bool moved = (fdi.iosize == 3 * ao) && fuse_attr_reply_mount(data) &&
                     !(flags & VFS_RENAME_SWAP);
        char *a = (char *)fdi.answ;

        /*
         * KrakenFS (build 8): the daemon changes times/size of both
         * directories, the ctime of the moved node and nlink/ctime of a
         * replaced target (store rename): keep only their identity
         * attributes (build 11: or cache the answer's attributes). (Build 7
         * did not invalidate fvp/tvp at all, so their ctime/nlink could be
         * served stale.)
         */
        if (!(moved && fuse_attr_reply(fdvp, a, fdgen, true))) {
            fuse_invalidate_attr_times(fdvp);
        }
        if (tdvp != fdvp && !(moved && fuse_attr_reply(tdvp, a + ao, tdgen, true))) {
            fuse_invalidate_attr_times(tdvp);
        }
        if (!(moved && fuse_attr_reply(fvp, a + 2 * ao, fgen, true))) {
            fuse_invalidate_attr_times(fvp);
        }
        if (tvp != NULLVP && tvp != fvp) {
            fuse_invalidate_attr_times(tvp);
        }

        fuse_ticket_release(fdi.tick);

        /*
         * KrakenFS (build 11): the source entry left fdvp (the daemon said so
         * by sending the attributes, see above).
         */
        if (moved) {
            fuse_dir_removed(fdvp, fcnp->cn_nameptr, (size_t)fcnp->cn_namelen);
        }

        /*
         * Note: We need to update the vnode's parent and name now that the
         * rename has completed successfully.
         */

        ffvdat = VTOFUD(fvp);
        ffvdat->parentvp = tdvp;
        ffvdat->parent_nodeid = VTOI(tdvp);

        /* KrakenFS (build 10): a swap moved tvp to fvp's old place. */
        if ((flags & VFS_RENAME_SWAP) && tvp != NULLVP && tvp != fvp) {
            struct fuse_vnode_data *tfvdat = VTOFUD(tvp);

            tfvdat->parentvp = fdvp;
            tfvdat->parent_nodeid = VTOI(fdvp);
        }

        /*
         * KrakenFS: drop biglock around vnode_update_identity() because it
         * may drop the last reference on the old parent and trigger
         * VNOP_INACTIVE (which acquires biglock), matching
         * fuse_internal_exchange().
         */
#if M_OSXFUSE_ENABLE_BIG_LOCK
        fuse_biglock_unlock(data->biglock);
#endif
        vnode_update_identity(fvp, tdvp, tcnp->cn_nameptr, tcnp->cn_namelen,
                              tcnp->cn_hash,
                              VNODE_UPDATE_PARENT | VNODE_UPDATE_NAME);

        if ((flags & VFS_RENAME_SWAP) && tvp != NULLVP && tvp != fvp) {
            vnode_update_identity(tvp, fdvp, fcnp->cn_nameptr, fcnp->cn_namelen,
                                  fcnp->cn_hash,
                                  VNODE_UPDATE_PARENT | VNODE_UPDATE_NAME);
        }
#if M_OSXFUSE_ENABLE_BIG_LOCK
        fuse_biglock_lock(data->biglock);
#endif
    }

    if (err) {
        /* KrakenFS (build 11): whatever may have happened, nothing is kept. */
        fuse_invalidate_attr_times(fdvp);
        fuse_invalidate_attr_times(tdvp);
        fuse_invalidate_attr_times(fvp);
        if (tvp != NULLVP && tvp != fvp) {
            fuse_invalidate_attr_times(tvp);
        }
    }

    /*
     * KrakenFS (build 8): the target name exists after the rename (whatever
     * the answer said: a lost answer may hide a completed rename). The source
     * name is NOT entered as absent: in a directory holding case variants of
     * one key another spelling inherits it (see fuse_node.c).
     */
    fuse_negcache_created(data, VTOI(tdvp), tcnp->cn_nameptr,
                          (size_t)tcnp->cn_namelen);

    return err;
}

/* revoke */

__private_extern__
int
fuse_internal_revoke(vnode_t vp, int flags, vfs_context_t context, int how)
{
    int ret = 0;
    struct fuse_vnode_data *fvdat = VTOFUD(vp);
#if M_OSXFUSE_ENABLE_BIG_LOCK
    struct fuse_data *data = fuse_get_mpdata(vnode_mount(vp));
    bool need_biglock = (data != NULL && !fuse_biglock_have_lock(data->biglock));

    if (need_biglock) {
        fuse_biglock_lock(data->biglock);
    }
    fvdat->flag |= FN_REVOKED;
    if (need_biglock) {
        fuse_biglock_unlock(data->biglock);
    }
#else
    fvdat->flag |= FN_REVOKED;
#endif

    if (how == REVOKE_HARD) {
        ret = vn_revoke(vp, flags, context);
    }

    return ret;
}

/* strategy */

/*
 * KrakenFS: map a strategy buffer with only the access the transfer needs. On SPTM
 * systems (M4, macOS 15+) a page that some process maps executable is typed
 * XNU_USER_EXEC and may never be mapped writable, not even by the kernel: flushing the
 * dirty pages of a just-written binary after it ran (mnomap -> pageout -> strategy) with
 * buf_map()'s read-write mapping panicked with "[SPTM] VIOLATION_ILLEGAL_PERMS". A
 * page-out only reads the pages; a page-in fills fresh pages that are not typed yet.
 * Buffers without a UPL (data already mapped by buf_getblk) keep the classic calls.
 */
static errno_t
fuse_strategy_map(buf_t bp, caddr_t *addr, vm_prot_t prot, bool *ranged)
{
    if (buf_upl(bp) == NULL) {
        *ranged = false;
        return buf_map(bp, addr);
    }
    *ranged = true;
    return buf_map_range_with_prot(bp, addr, prot);
}

/*
 * KrakenFS (build 7): asynchronous write-behind
 * =============================================
 *
 * With nosyncwrites, write(2) only fills the page cache; the cluster layer
 * pushes a full write-behind cluster with cluster_io(CL_ASYNC) (cluster_push_now
 * uses CL_ASYNC unless IO_SYNC). Such a buffer carries B_ASYNC|B_CALL with
 * cluster_iodone() as its completion callout, and cluster_io() has already
 * counted it in the vnode's v_numoutput (vnode_startwrite) before calling
 * VNOP_STRATEGY. Until build 6 the strategy routine sent the FUSE_WRITE and
 * waited for the answer in the caller's thread, so a writer never had more
 * than one WRITE outstanding. Now an eligible buffer is only queued:
 *
 *   issue (fuse_internal_strategy_async, caller's thread, biglock held):
 *     reserve: fvdat->async_writes++ (under async_mtx, before the biglock can
 *       be dropped) and a per-mount slot (async_inflight < tunable; otherwise
 *       wait with the biglock released); build the WRITE (FT_M_UPL: the payload
 *       is NOT mapped here); put it on the answer list with the completion
 *       handler, then on the message queue; return. If the session is dead
 *       before or right after queueing, the issuer takes the ticket back from
 *       the answer list and completes it itself.
 *   copy (fuse_device_read, daemon thread): map the buffer's UPL range
 *     read-only, copy header + data to the daemon, unmap in the same thread.
 *   complete (fuse_internal_strategy_async_handler, exactly once): the thread
 *     that removes the ticket from the answer list, i.e. fuse_device_write()
 *     (the daemon's answer), fuse_reject_async_answers() (fdata_set_dead),
 *     fuse_reject_answers() (device close), fuse_device_read()'s error path, or
 *     the issuer (dead race). FT_ANSWERED under tk_mtx makes it exactly once.
 *     It sets resid/error like the synchronous path, records a write-back
 *     error (fuse_record_werror) and calls buf_biodone() -- which runs
 *     vnode_writedone() and cluster_iodone() (UPL commit, or abort on error,
 *     which leaves the pages dirty) and frees the buffer -- and only then
 *     drops async_writes/async_inflight under async_mtx and wakes waiters.
 *
 * Invariants:
 *  I1 A buffer is completed exactly once, only after FT_ANSWERED was set under
 *     tk_mtx; fuse_device_read() touches it only under tk_mtx with FT_ANSWERED
 *     clear, so it never maps a completed buffer.
 *  I2 The UPL mapping never outlives fuse_device_read(): buf_map_range_with_prot()
 *     takes a per-UPL lock owned by the mapping thread (another mapper of the
 *     same UPL sleeps until buf_unmap_range()), so it must not be held across
 *     threads or across a daemon round trip. The completion needs no unmap.
 *  I3 Buffers of one cluster transaction share a UPL. They are either all
 *     asynchronous or, if one is not (tunable changed, too large), that one
 *     first waits for the vnode's asynchronous WRITEs (fuse_async_write_drain)
 *     before it maps the UPL for its synchronous round trip; page-outs (B_PAGEIO)
 *     never share a UPL with write-behind and stay fully synchronous.
 *  I4 The completion touches the vnode data only before it drops
 *     fvdat->async_writes (under async_mtx, with the wakeup). reclaim, inactive,
 *     close, fsync, setattr and FUSE_RELEASE first wait for async_writes == 0
 *     (fuse_async_write_drain), so the node is never freed, the file handle
 *     never released and no fsync/close/utimes/truncate is answered while a
 *     WRITE issued before it is still in flight. Because buf_biodone() comes
 *     before that drop, v_numoutput is 0 as well when the drain returns
 *     (vnode_reclaim_internal panics on "clean vnode has pending I/O's").
 *  I5 The completion never takes the biglock or a node lock (it may run in a
 *     thread that holds them: a vnop calling fdata_set_dead(), or the issuer),
 *     only tk_mtx (its own ticket) and async_mtx (a leaf lock), and nothing
 *     that waits for the daemon. Waiters (slot, drain) sleep with the biglock
 *     released and re-take it only after dropping async_mtx
 *     (order biglock -> async_mtx).
 *  I6 A dead session completes every outstanding asynchronous WRITE with EIO:
 *     fdata_set_dead() and fuse_reject_answers() fail those on the answer
 *     list; one queued concurrently is caught by its issuer. A daemon that is
 *     alive but completes no WRITE for 2 x daemon_timeout is declared dead by
 *     the per-mount watchdog (fuse_ipc.c), whatever is waiting -- also xnu's
 *     own untimed vnode_waitforwrites() in cluster_io/cluster_push -- as a
 *     synchronous request would be after its timeout.
 */

#define FUSE_ASYNC_POLL_NSEC (100 * 1000 * 1000) /* 100 ms */

static uint64_t
fuse_async_uptime_ns(void)
{
    struct timespec ts;
    nanouptime(&ts);
    return (uint64_t)ts.tv_sec * NSEC_PER_SEC + (uint64_t)ts.tv_nsec;
}

/*
 * Called with async_mtx held. True if no asynchronous WRITE of the mount
 * completed for 2 x daemon_timeout (never without a daemon timeout).
 */
static bool
fuse_async_stalled(struct fuse_data *data, uint64_t *last_done, uint64_t *since)
{
    uint64_t now = fuse_async_uptime_ns();
    uint64_t limit;

    if (data->async_done != *last_done) {
        *last_done = data->async_done;
        *since = now;
        return false;
    }
    if (data->daemon_timeout_p == NULL) {
        return false;
    }
    limit = 2 * ((uint64_t)data->daemon_timeout.tv_sec * NSEC_PER_SEC +
                 (uint64_t)data->daemon_timeout.tv_nsec);
    return (now - *since) > limit;
}

/* Called without async_mtx; fails every outstanding asynchronous WRITE. */
static void
fuse_async_declare_dead(struct fuse_data *data)
{
    if (!fdata_dead_get(data)) {
        IOLog("krakenfs: write-behind made no progress for twice the daemon "
              "timeout; marking the file system dead\n");
        fdata_set_dead(data, false);
    }
}

/*
 * Wait until no asynchronous WRITE of this vnode is reserved or in flight.
 * May be called with or without the biglock (released while sleeping, re-taken
 * after async_mtx has been dropped) and with the node lock held (completions
 * never need it). Returns at once when there is nothing to wait for.
 * The sleep is deliberately uninterruptible (PINOD, 100 ms slices): callers
 * rely on it for the node's lifetime (reclaim) and for FUSE_RELEASE ordering.
 * It is bounded: the stall check below and the per-mount watchdog
 * (fuse_async_watchdog) declare the session dead after 2 x daemon_timeout
 * without a completion, which completes every outstanding WRITE.
 */
__private_extern__
void
fuse_async_write_drain(vnode_t vp)
{
    struct fuse_vnode_data *fvdat;
    struct fuse_data *data;
    uint64_t last_done;
    uint64_t since;
#if M_OSXFUSE_ENABLE_BIG_LOCK
    bool biglocked = false;
#endif

    if (vp == NULLVP || !vnode_isreg(vp)) {
        return;
    }
    fvdat = VTOFUD(vp);
    data = fuse_get_mpdata(vnode_mount(vp));
    if (fvdat == NULL || data == NULL || data->async_mtx == NULL) {
        return;
    }

    fuse_lck_mtx_lock(data->async_mtx);
    if (fvdat->async_writes == 0) {
        fuse_lck_mtx_unlock(data->async_mtx);
        return;
    }
    fuse_lck_mtx_unlock(data->async_mtx);

#if M_OSXFUSE_ENABLE_BIG_LOCK
    if (fuse_biglock_have_lock(data->biglock)) {
        biglocked = true;
        fuse_biglock_unlock(data->biglock);
    }
#endif

    fuse_lck_mtx_lock(data->async_mtx);
    last_done = data->async_done;
    since = fuse_async_uptime_ns();
    while (fvdat->async_writes > 0) {
        struct timespec slice = { 0, FUSE_ASYNC_POLL_NSEC };
        (void)msleep(&fvdat->async_writes, data->async_mtx, PINOD,
                     "kfs_awdrain", &slice);
        if (fvdat->async_writes > 0 &&
            fuse_async_stalled(data, &last_done, &since)) {
            fuse_lck_mtx_unlock(data->async_mtx);
            fuse_async_declare_dead(data);
            fuse_lck_mtx_lock(data->async_mtx);
            since = fuse_async_uptime_ns();
        }
    }
    fuse_lck_mtx_unlock(data->async_mtx);

#if M_OSXFUSE_ENABLE_BIG_LOCK
    if (biglocked) {
        fuse_biglock_lock(data->biglock);
    }
#endif
}

/* KrakenFS (build 9): see fuse_internal.h. */
bool
fuse_async_writes_on(vnode_t vp)
{
    struct fuse_data *data = fuse_get_mpdata(vnode_mount(vp));

    return fuse_async_writes_max > 0 && data != NULL && data->async_mtx != NULL &&
           (data->mountaltflags & FUSE_MOPT_KFS_ASYNC_WRITES) && !fdata_dead_get(data);
}

/*
 * Is this buffer written asynchronously? Returns the per-mount limit (> 0) if
 * so. Only write-behind buffers of the cluster layer: B_ASYNC and B_CLUSTER with
 * a UPL, not a page-out (B_PAGEIO), not direct I/O (B_PHYS), not raw; a regular
 * file; the whole buffer fits in one WRITE (max_write announced by the daemon).
 * Everything else takes the synchronous path, unchanged.
 */
static uint32_t
fuse_async_write_limit(struct fuse_data *data, vnode_t vp, buf_t bp,
                       int32_t bflags)
{
    uint32_t amax = fuse_async_writes_max;

    /* KrakenFS (build 8): only on mounts that asked for it (kfs_async_writes). */
    if (amax == 0 || !(data->mountaltflags & FUSE_MOPT_KFS_ASYNC_WRITES)) {
        return 0;
    }
    if (amax > FUSE_MAX_ASYNC_WRITES) {
        amax = FUSE_MAX_ASYNC_WRITES;
    }
    if (!vnode_isreg(vp)) {
        return 0;
    }
    if ((bflags & (B_READ | B_ASYNC | B_CLUSTER | B_PAGEIO | B_PHYS | B_RAW)) !=
        (B_ASYNC | B_CLUSTER)) {
        return 0;
    }
    if (buf_upl(bp) == NULL || buf_count(bp) == 0) {
        return 0;
    }
    if (data->max_write < FUSE_MIN_MAX_WRITE || buf_count(bp) > data->max_write) {
        return 0;
    }
    if (fdata_dead_get(data) || data->async_mtx == NULL) {
        return 0;
    }
    return amax;
}

/*
 * Called with the biglock held. Reserves one asynchronous WRITE for this vnode
 * (immediately, so that a drain started after this point waits for it) and a
 * per-mount slot, waiting (biglock released) while `amax` WRITEs are in flight.
 *
 * Fairness: a writer takes a free slot directly only when nobody is queued;
 * otherwise it queues (async_waiters), hands a free slot to the longest waiter
 * (wakeup_one; msleep wait queues are FIFO) and sleeps. Each completion wakes
 * one waiter. The sleep is uninterruptible (PINOD) in 100 ms slices, like a
 * disk's I/O queue; it ends when a slot is free, the session is dead (the
 * caller then fails the WRITE), no WRITE of the mount completed for
 * 2 x daemon_timeout (the mount is declared dead), or the thread has a fatal
 * signal pending: a dying writer takes a slot anyway (the limit is exceeded by
 * that one WRITE; its buffer is written normally) instead of staying asleep.
 */
static void
fuse_async_reserve(struct fuse_data *data, struct fuse_vnode_data *fvdat,
                   uint32_t amax)
{
    uint64_t last_done;
    uint64_t since;
    bool first = true;

    fuse_lck_mtx_lock(data->async_mtx);
    fvdat->async_writes++;
    if (fdata_dead_get(data) ||
        (data->async_waiters == 0 && data->async_inflight < amax)) {
        data->async_inflight++;
        fuse_async_watchdog_arm(data);
        fuse_lck_mtx_unlock(data->async_mtx);
        return;
    }
    data->async_waiters++;
    fuse_lck_mtx_unlock(data->async_mtx);

    FUSE_OSAddAtomic(1, (SInt32 *)&fuse_async_writes_waits);

#if M_OSXFUSE_ENABLE_BIG_LOCK
    fuse_biglock_unlock(data->biglock);
#endif
    fuse_lck_mtx_lock(data->async_mtx);
    last_done = data->async_done;
    since = fuse_async_uptime_ns();
    for (;;) {
        struct timespec slice = { 0, FUSE_ASYNC_POLL_NSEC };
        bool stalled;
        bool fatal;

        if (fdata_dead_get(data)) {
            break;
        }
        if (data->async_inflight < amax) {
            /*
             * Woken (or polled) with a free slot; on the first pass also when
             * this thread is the only one queued (async_waiters counts it) —
             * the completion's wakeup came before this thread slept.
             */
            if (!first || data->async_waiters == 1) {
                break;
            }
            /* A slot is free but others queued first: pass it on. */
            fuse_wakeup_one(&data->async_inflight);
        }
        first = false;

        (void)msleep(&data->async_inflight, data->async_mtx, PINOD,
                     "kfs_awslot", &slice);
        if (data->async_inflight < amax || fdata_dead_get(data)) {
            continue;
        }

        /* Still no slot: stall check and fatal signal, without async_mtx. */
        stalled = fuse_async_stalled(data, &last_done, &since);
        fuse_lck_mtx_unlock(data->async_mtx);
        if (stalled) {
            fuse_async_declare_dead(data);
        }
        fatal = fuse_kludge_thread_should_abort();
        fuse_lck_mtx_lock(data->async_mtx);
        if (fatal) {
            break;
        }
    }
    data->async_waiters--;
    data->async_inflight++;
    fuse_async_watchdog_arm(data);
    if (data->async_waiters > 0 && data->async_inflight < amax) {
        fuse_wakeup_one(&data->async_inflight); /* more room: next in line */
    }
    fuse_lck_mtx_unlock(data->async_mtx);
#if M_OSXFUSE_ENABLE_BIG_LOCK
    fuse_biglock_lock(data->biglock);
#endif
}

/*
 * Completes an asynchronous write-behind buffer; the caller has set
 * FT_ANSWERED (and holds a ticket reference). Same buffer semantics as the
 * synchronous path: error -> resid = count and buf_seterror(); short write ->
 * resid > 0 (cluster_iodone() turns that into EIO); both are recorded as the
 * vnode's write-back error before buf_biodone().
 */
static void
fuse_async_write_complete(struct fuse_ticket *ftick, int err, uint32_t written)
{
    struct fuse_data       *data  = ftick->tk_data;
    buf_t                   bp    = ftick->tk_async_bp;
    uint32_t                count = ftick->tk_async_count;
    vnode_t                 vp    = buf_vnode(bp);
    struct fuse_vnode_data *fvdat = VTOFUD(vp);
    uint32_t                resid;

    if (err < 0) {
        err = EIO; /* a daemon sent a positive error number */
    }
    if (!err && written > count) {
        err = EINVAL; /* as the synchronous path ("diff < 0") */
    }
    resid = err ? count : count - written;

    buf_setresid(bp, resid);
    if (err || resid > 0) {
        fuse_record_werror(fvdat, err);
    }
    if (err) {
        buf_seterror(bp, err);
    }

    /*
     * KrakenFS (build 11): the daemon may have changed size/mtime/ctime: any
     * attributes cached before are no longer current (fuse_node.h attr_gen).
     * An atomic increment: no lock is needed or taken; before buf_biodone, so
     * whoever sees the buffer complete also sees the change counted.
     */
    fuse_attr_gen_bump(fvdat);

    /*
     * vnode_writedone() + cluster_iodone() (commit, or abort leaving the pages
     * dirty); the buffer is freed by the callout. Neither takes a lock of this
     * file system. bp must not be used after this call.
     */
    buf_biodone(bp);

    /* Last access to fvdat (I4). */
    fuse_lck_mtx_lock(data->async_mtx);
    data->async_inflight--;
    data->async_done++;
    fvdat->async_writes--;
    if (fvdat->async_writes == 0) {
        fuse_wakeup(&fvdat->async_writes);
    }
    if (data->async_waiters > 0) {
        fuse_wakeup_one(&data->async_inflight); /* one slot freed: one waiter */
    }
    fuse_lck_mtx_unlock(data->async_mtx);

    FUSE_OSAddAtomic(-1, (SInt32 *)&fuse_async_writes_current);
}

/*
 * The answer handler of an asynchronous WRITE (fuse_handler_t). uio is the
 * daemon's answer, or NULL when no answer will come (dead session, device
 * close, the request could not be delivered): EIO. Runs in the thread that
 * removed the ticket from the answer list (see above); returns the error of
 * the answer itself (a malformed answer fails the daemon's write(2), as for
 * every other request).
 */
static int
fuse_internal_strategy_async_handler(struct fuse_ticket *ftick, uio_t uio)
{
    int err = 0;
    int werr = 0;
    uint32_t written = 0;

    fuse_lck_mtx_lock(ftick->tk_mtx);
    if (fticket_answered(ftick) || ftick->tk_async_bp == NULL) {
        /* Already completed through another path (I1). */
        fuse_lck_mtx_unlock(ftick->tk_mtx);
        return 0;
    }
    fticket_set_answered(ftick);

    if (uio == NULL) {
        werr = EIO;
    } else {
        err = fticket_pull(ftick, uio);
        ftick->tk_aw_errno = err;
        if (err) {
            werr = EIO;
        } else if (ftick->tk_aw_ohead.error) {
            werr = ftick->tk_aw_ohead.error;
        } else {
            struct fuse_abi_data fwo;
            fuse_abi_data_init(&fwo, DATOI(ftick->tk_data),
                               fticket_resp(ftick)->base);
            written = fuse_write_out_get_size(&fwo);
        }
    }
    fuse_lck_mtx_unlock(ftick->tk_mtx);

    fuse_async_write_complete(ftick, werr, written);

    return err;
}

/*
 * Issues an asynchronous write-behind WRITE for the whole buffer. Called from
 * fuse_internal_strategy() with the biglock held, after the file handle was
 * chosen (the reservation is taken before the biglock can be dropped, so a
 * FUSE_RELEASE of that handle waits for this WRITE). Never touches bp or the
 * vnode data after the WRITE has been queued. Always returns 0: the result is
 * delivered through the buffer.
 */
static int
fuse_internal_strategy_async(vnode_t vp, buf_t bp, struct fuse_data *data,
                             struct fuse_vnode_data *fvdat,
                             struct fuse_filehandle *fufh, uint32_t amax)
{
    struct fuse_dispatcher fdi;
    struct fuse_abi_data   fwi;
    struct fuse_ticket    *tick;
    uint32_t count  = buf_count(bp);
    off_t    offset = (off_t)buf_blkno(bp); /* byte offset, see the read path */
    uint64_t fh_id  = fufh->fh_id;

    fuse_async_reserve(data, fvdat, amax);

    FUSE_OSAddAtomic(1, (SInt32 *)&fuse_async_writes_total);
    FUSE_OSAddAtomic(1, (SInt32 *)&fuse_async_writes_current);

    buf_setresid(bp, count);

    fdata_wait_init(data);
    fdisp_init(&fdi, fuse_write_in_sizeof(DATOI(data)));
    fdisp_make_vp(&fdi, FUSE_WRITE, vp, NULL);
    fdi.finh->len += (typeof(fdi.finh->len))count;

    fuse_abi_data_init(&fwi, DATOI(data), fdi.indata);
    fuse_write_in_set_fh(&fwi, fh_id);
    fuse_write_in_set_offset(&fwi, offset);
    fuse_write_in_set_size(&fwi, count);
    fuse_write_in_set_write_flags(&fwi, 0);
    fuse_write_in_set_lock_owner(&fwi, 0);
    fuse_write_in_set_flags(&fwi, FUSE_WRITE_CACHE);

    tick = fdi.tick;
    tick->tk_ms_type     = FT_M_UPL;
    tick->tk_ms_bufdata  = NULL;
    tick->tk_ms_bufsize  = count;
    tick->tk_async_bp    = bp;
    tick->tk_async_count = count;

    if (!fuse_insert_callback_checked(tick, &fuse_internal_strategy_async_handler)) {
        /* Dead session: nobody else knows this ticket; complete it here. */
        tick->tk_aw_handler = &fuse_internal_strategy_async_handler;
        (void)fuse_internal_strategy_async_handler(tick, NULL);
    } else {
        fuse_insert_message(tick);
        /*
         * If the session died around the insertion, fdata_set_dead() may have
         * scanned the answer list before this ticket was on it, and no answer
         * will be accepted any more: take it back and fail it (whoever removes
         * it from the answer list completes it).
         */
        if (fdata_dead_get(data) && fuse_remove_callback_checked(tick)) {
            (void)fuse_internal_strategy_async_handler(tick, NULL);
        }
    }

    fuse_ticket_release(tick);

    return 0;
}

__private_extern__
int
fuse_internal_strategy(vnode_t vp, buf_t bp)
{
    size_t chunksize;
    size_t respsize;

    bool mapped = false;
    bool mapped_range = false;
    int mode;
    int op;
    int vtype = vnode_vtype(vp);

    int err = 0;

    caddr_t bufdat;
    off_t   left;
    off_t   offset;
    int32_t bflags = buf_flags(bp);

    fufh_type_t             fufh_type;
    struct fuse_dispatcher  fdi;
    struct fuse_data       *data;
    struct fuse_vnode_data *fvdat = VTOFUD(vp);
    struct fuse_filehandle *fufh = NULL;
    mount_t mp = vnode_mount(vp);

    data = fuse_get_mpdata(mp);

    if (!(vtype == VREG || vtype == VDIR)) {
        err = ENOTSUP;
        goto out;
    }

    if (bflags & B_READ) {
        mode = FREAD;
        fufh_type = FUFH_RDONLY; /* FUFH_RDWR will also do */
    } else {
        mode = FWRITE;
        fufh_type = FUFH_WRONLY; /* FUFH_RDWR will also do */
    }

    if (fvdat->flag & FN_CREATING) {
        fuse_lck_mtx_lock(fvdat->createlock);
        if (fvdat->flag & FN_CREATING) {
#if M_OSXFUSE_ENABLE_BIG_LOCK
            /*
             * We assume, that a call to fuse_vnop_create is always
             * followed by a call to fuse_vnop_open by the same thread.
             *
             * Release biglock and fusenode lock before going to sleep, to
             * allow the creator to enter fuse_vnop_open, clear the flag
             * FN_CREATING and wake us up.
             *
             * See fuse_vnop_open for more details.
             *
             * KrakenFS: VNOP_STRATEGY is entered with the biglock only; the
             * node lock is held only if this thread came through
             * vnop_read/vnop_write (cluster_read/cluster_write call us
             * synchronously). The original code unconditionally unlocked
             * (and re-locked) the node lock, which panics on the
             * pagein/pageout paths where it is not held. Also, re-locking
             * must not fail here (the caller unlocks it later), hence
             * FUSEFS_FORCE_LOCK, and we never return without biodone.
             */
            bool had_nodelock = (fvdat->nodelockowner == current_thread());

            fuse_biglock_unlock(data->biglock);
            if (had_nodelock) {
                fusefs_unlock(fvdat);
            }
#endif
            err = fuse_msleep(fvdat->creator, fvdat->createlock,
                              PDROP | PINOD | PCATCH, "fuse_internal_strategy",
                              NULL, data);
#if M_OSXFUSE_ENABLE_BIG_LOCK
            if (had_nodelock) {
                (void)fusefs_lock(fvdat, FUSEFS_FORCE_LOCK);
            }
            fuse_biglock_lock(data->biglock);
#endif
            if (err) {
                goto out;
            }
        } else {
            fuse_lck_mtx_unlock(fvdat->createlock);
        }
    }

    fufh = &(fvdat->fufh[fufh_type]);

    if (!FUFH_IS_VALID(fufh)) {
        fufh_type = FUFH_RDWR;
        fufh = &(fvdat->fufh[fufh_type]);
        if (!FUFH_IS_VALID(fufh)) {
            fufh = NULL;
        } else {
            /* We've successfully fallen back to FUFH_RDWR. */
        }
    }

    if (!fufh) {

        if (mode == FREAD) {
            fufh_type = FUFH_RDONLY;
        } else {
            fufh_type = FUFH_RDWR;
        }

        /*
         * Lets NOT do the filehandle preflight check here.
         */

        err = fuse_filehandle_get(vp, NULL, fufh_type, 0 /* mode */);

        if (!err) {
            fufh = &(fvdat->fufh[fufh_type]);
            FUFH_AUX_INC(fufh);
            /* We've created a NEW fufh of type fufh_type. open_count is 1. */
        }

    } else { /* good fufh */

        FUSE_OSAddAtomic(1, (SInt32 *)&fuse_fh_reuse_count);

        /* We're using an existing fufh of type fufh_type. */
    }

    if (err) {
        /* A more typical error case. */
        if ((err == ENOTCONN) || fuse_isdeadfs(vp)) {
            err = EIO;
            goto out;
        }

        IOLog("krakenfs: strategy failed to get fh "
              "(vtype=%d, fufh_type=%d, err=%d)\n", vtype, fufh_type, err);

        if (!vfs_issynchronous(mp)) {
            IOLog("krakenfs: asynchronous write failed!\n");
        }

        err = EIO;
        goto out;
    }

    if (!fufh) {
        /* KrakenFS: was a panic. */
        IOLog("krakenfs: strategy: no file handle\n");
        err = EIO;
        goto out;
    }

#define B_INVAL 0x00040000 /* Does not contain valid info. */
#define B_ERROR 0x00080000 /* I/O error occurred. */

    if (bflags & B_INVAL) {
        IOLog("krakenfs: buffer does not contain valid information\n");
    }

    if (bflags & B_ERROR) {
        IOLog("krakenfs: an I/O error has occured\n");
    }

    if (buf_count(bp) == 0) {
        goto out;
    }

    /*
     * KrakenFS (build 7): a write-behind buffer is queued and completed later
     * from the answer (see "asynchronous write-behind" above). The biglock has
     * been held since the file handle was chosen.
     */
    if (mode == FWRITE) {
        uint32_t amax = fuse_async_write_limit(data, vp, bp, bflags);
        if (amax != 0) {
            return fuse_internal_strategy_async(vp, bp, data, fvdat, fufh, amax);
        }
    }

    fdata_wait_init(data);
    fdisp_init(&fdi, 0);

    if (mode == FREAD) {

        struct fuse_abi_data fri;

        buf_setresid(bp, buf_count(bp));
        /*
         * KrakenFS: the "physical" block number of a FUSE buffer is its byte
         * offset in the file (see fuse_vnop_blockmap()). The original code
         * used blkno * blocksize, with blockmap returning
         * foffset / blocksize: for any I/O that does not start on a
         * blocksize boundary (every pagein with blocksize > PAGE_SIZE) the
         * offset was truncated, e.g. all pageins of a file smaller than
         * blocksize read offset 0.
         */
        offset = (off_t)buf_blkno(bp);

        if (offset >= fvdat->filesize) {
            /* Trying to read at/after EOF? */
            if (offset != fvdat->filesize) {
                /* Trying to read after EOF? */
                err = EINVAL;
            }
            goto out;
        }

        /* Note that we just made sure that offset < fvdat->filesize. */
        if ((offset + buf_count(bp)) > fvdat->filesize) {
            /* Trimming read */
            buf_setcount(bp, (uint32_t)(fvdat->filesize - offset));
        }

#if M_OSXFUSE_ENABLE_BIG_LOCK
        fuse_biglock_unlock(data->biglock);
#endif
        err = fuse_strategy_map(bp, &bufdat, VM_PROT_READ | VM_PROT_WRITE, &mapped_range);
#if M_OSXFUSE_ENABLE_BIG_LOCK
        fuse_biglock_lock(data->biglock);
#endif
        if (err) {
            IOLog("krakenfs: failed to map buffer in strategy\n");
            err = EFAULT;
            goto out;
        } else {
            mapped = true;
        }

        while (buf_resid(bp) > 0) {

            chunksize = FUSE_MIN((size_t)buf_resid(bp), VTOVA(vp)->va_iosize);

            fdi.iosize = fuse_read_in_sizeof(DATOI(data));

            op = FUSE_READ;
            if (vtype == VDIR) {
                op = FUSE_READDIR;
            }
            fdisp_make_vp(&fdi, op, vp, NULL);
            fuse_abi_data_init(&fri, DATOI(data), fdi.indata);

            fuse_read_in_set_fh(&fri, fufh->fh_id);

            /*
             * Historical note:
             *
             * fri->offset = ((off_t)(buf_blkno(bp))) * biosize;
             *
             * This wasn't being incremented!?
             */

            fuse_read_in_set_offset(&fri, offset);
            fuse_read_in_set_size(&fri, (uint32_t)chunksize);
            fuse_read_in_set_read_flags(&fri, 0);
            fuse_read_in_set_lock_owner(&fri, 0);
            fuse_read_in_set_flags(&fri, 0);

            fdi.tick->tk_aw_type = FT_A_BUF;
            fdi.tick->tk_aw_bufdata = bufdat;

            err = fdisp_wait_answ(&fdi);
            if (err) {
                /* There was a problem with reading. */
                goto out;
            }

            respsize = fdi.tick->tk_aw_bufsize;

            buf_setresid(bp, (uint32_t)(buf_resid(bp) - respsize));
            bufdat += respsize;
            offset += respsize;

            /* Did we hit EOF before being done? */
            if ((respsize == 0) && (buf_resid(bp) > 0)) {
                 /*
                  * Historical note:
                  * If we don't get enough data, just fill the rest with zeros.
                  * In NFS context, this would mean a hole in the file.
                  */

                 /* Zero-pad the incomplete buffer. */
                 bzero(bufdat, buf_resid(bp));
                 buf_setresid(bp, 0);
                 break;
            }
        } /* while (buf_resid(bp) > 0) */
    } else {
        /* write */
        struct fuse_abi_data fwi;
        struct fuse_abi_data fwo;
        uint32_t size;
        off_t diff;

        /*
         * KrakenFS (build 7, invariant I3): a B_ASYNC write-behind buffer that
         * is not written asynchronously (tunable changed meanwhile, larger than
         * max_write) may share its UPL with asynchronous buffers of the same
         * cluster transaction that a daemon thread has yet to map; the mapping
         * below lasts for the whole round trip. Let them complete first. A
         * no-op unless this vnode has asynchronous WRITEs outstanding; never
         * for page-outs or direct I/O (their UPLs are never shared with
         * write-behind), so those stay exactly as in build 6.
         */
        if ((bflags & (B_ASYNC | B_PAGEIO | B_PHYS)) == B_ASYNC) {
            fuse_async_write_drain(vp);
        }

#if M_OSXFUSE_ENABLE_BIG_LOCK
        fuse_biglock_unlock(data->biglock);
#endif
        err = fuse_strategy_map(bp, &bufdat, VM_PROT_READ, &mapped_range);
#if M_OSXFUSE_ENABLE_BIG_LOCK
        fuse_biglock_lock(data->biglock);
#endif
        if (err) {
            IOLog("krakenfs: failed to map buffer in strategy\n");
            err = EFAULT;
            goto out;
        } else {
            mapped = true;
        }

        /* Write begin */

        buf_setresid(bp, buf_count(bp));
        /* KrakenFS: byte offset, see the read case above. */
        offset = (off_t)buf_blkno(bp);

        /* XXX: TBD -- Check here for extension (writing past end) */

        left = buf_count(bp);

        while (left > 0) {

            chunksize = FUSE_MIN((size_t)left, VTOVA(vp)->va_iosize);
            /*
             * KrakenFS: honour the max_write the daemon announced in its
             * FUSE_INIT reply (osxfuse ignored it). A request larger than the
             * daemon's read buffer would fail with EIO in fuse_device_read().
             */
            if (data->max_write >= FUSE_MIN_MAX_WRITE) {
                chunksize = FUSE_MIN(chunksize, (size_t)data->max_write);
            }

            fdi.iosize = fuse_write_in_sizeof(DATOI(data));
            op = FUSE_WRITE;

            fdisp_make_vp(&fdi, op, vp, NULL);

            /* Take the size of the write buffer into account */
            fdi.finh->len += (typeof(fdi.finh->len))chunksize;

            fuse_abi_data_init(&fwi, DATOI(data), fdi.indata);

            fuse_write_in_set_fh(&fwi, fufh->fh_id);
            fuse_write_in_set_offset(&fwi, offset);
            fuse_write_in_set_size(&fwi, (uint32_t)chunksize);
            fuse_write_in_set_write_flags(&fwi, 0);
            fuse_write_in_set_lock_owner(&fwi, 0);
            fuse_write_in_set_flags(&fwi, FUSE_WRITE_CACHE);

            fdi.tick->tk_ms_type = FT_M_BUF;
            fdi.tick->tk_ms_bufdata = bufdat;
            fdi.tick->tk_ms_bufsize = chunksize;

            /* About to write <chunksize> at <offset> */

            err = fdisp_wait_answ(&fdi);
            if (err) {
                break;
            }

            fuse_abi_data_init(&fwo, DATOI(data), fdi.answ);
            size = fuse_write_out_get_size(&fwo);

            diff = chunksize - size;

            if (diff < 0) {
                err = EINVAL;
                break;
            }

            left -= size;
            bufdat += size;
            offset += size;
            buf_setresid(bp, (uint32_t)left);

            if (diff > 0) {
                /*
                 * The write operation could not be fully executed. In case of
                 * synchronous I/O the kernel will report an EIO error back to
                 * the process that issued the I/O.
                 */
                break;
            }
        }
    }

    if (fdi.tick) {
        fuse_ticket_release(fdi.tick);
    }

out:

    /*
     * KrakenFS: remember a failed or short write-back for fsync()/close()
     * (see fuse_vnode_data.werror); the first error wins until reported.
     */
    if (!(bflags & B_READ) && (err || buf_resid(bp) > 0)) {
        fuse_record_werror(fvdat, err);
    }

    /*
     * KrakenFS (build 11): a WRITE may have changed size/mtime/ctime in the
     * daemon: attributes cached before are no longer current (attr_gen).
     */
    if (!(bflags & B_READ)) {
        fuse_attr_gen_bump(fvdat);
    }

    if (err) {
        buf_seterror(bp, err);
    }

    if (mapped) {
        if (mapped_range) {
            buf_unmap_range(bp);
        } else {
            buf_unmap(bp);
        }
    }

    buf_biodone(bp);

    return err;
}

__private_extern__
errno_t
fuse_internal_strategy_buf(struct vnop_strategy_args *ap)
{
    int32_t   bflags;
    upl_t     bupl;
    daddr64_t blkno, lblkno;
    buf_t     bp    = ap->a_bp;
    vnode_t   vp    = buf_vnode(bp);
    int       vtype = vnode_vtype(vp);

    struct fuse_data *data;

    if (!vp || vtype == VCHR || vtype == VBLK) {
        panic("krakenfs: buf_strategy: b_vp == NULL || vtype == VCHR | VBLK\n");
    }

    bflags = buf_flags(bp);

    bupl = buf_upl(bp);
    blkno = buf_blkno(bp);
    lblkno = buf_lblkno(bp);

    if (!(bflags & B_CLUSTER)) {

        data = fuse_get_mpdata(vnode_mount(vp));

        if (bupl) {
            int retval;

#if M_OSXFUSE_ENABLE_BIG_LOCK
            fuse_biglock_unlock(data->biglock);
#endif
            retval = cluster_bp(bp);
#if M_OSXFUSE_ENABLE_BIG_LOCK
            fuse_biglock_lock(data->biglock);
#endif
            return retval;
        }

        if (blkno == lblkno) {
            off_t  f_offset;

            // Still think this is a kludge?
            f_offset = lblkno * data->blocksize;
            /*
             * KrakenFS: the physical block number is the byte offset (see
             * fuse_vnop_blockmap() and fuse_internal_strategy()).
             */
            blkno = f_offset;

            buf_setblkno(bp, blkno);

            if (blkno == -1) {
                buf_clear(bp);
            }

            /*
             * Our "device" is always /all contiguous/. We don't wanna be
             * doing things like:
             *
             * ...
             *     else if ((long)contig_bytes < buf_count(bp)) {
             *         ret = buf_strategy_fragmented(devvp, bp, f_offset,
             *                                       contig_bytes));
             *         return ret;
             *      }
             */
        }

        if (blkno == -1) {
            buf_biodone(bp);
            return 0;
        }
    }

    // Issue the I/O

    return fuse_internal_strategy(vp, bp);
}

/* entity creation */

__private_extern__
void
fuse_internal_newentry_makerequest(mount_t                 mp,
                                   uint64_t                dnid,
                                   struct componentname   *cnp,
                                   enum fuse_opcode        op,
                                   void                   *buf,
                                   size_t                  bufsize,
                                   struct fuse_dispatcher *fdip,
                                   vfs_context_t           context)
{
    fdip->iosize = bufsize + cnp->cn_namelen + 1;

    fdisp_make(fdip, op, mp, dnid, context);
    memcpy(fdip->indata, buf, bufsize);
    memcpy((char *)fdip->indata + bufsize, cnp->cn_nameptr, cnp->cn_namelen);
    ((char *)fdip->indata)[bufsize + cnp->cn_namelen] = '\0';
}

__private_extern__
int
fuse_internal_newentry_core(vnode_t                 dvp,
                            vnode_t                *vpp,
                            struct componentname   *cnp,
                            enum vtype              vtyp,
                            struct fuse_dispatcher *fdip,
                            vfs_context_t           context)
{
    int err = 0;
    struct fuse_abi_data feo;
    mount_t mp = vnode_mount(dvp);
    struct fuse_data *data = fuse_get_mpdata(mp);
    uint64_t dgen;
    size_t eo = (size_t)fuse_entry_out_sizeof(DATOI(data));

    /*
     * KrakenFS (build 11): dvp's change count when the request leaves; the new
     * name is counted in dvp (complete directories) before the daemon can
     * create it.
     */
    dgen = fuse_attr_gen_get(VTOFUD(dvp));
    fuse_dir_created(dvp, cnp->cn_nameptr, (size_t)cnp->cn_namelen);

    err = fdisp_wait_answ(fdip);

    /*
     * KrakenFS (build 8): MKDIR/MKNOD/SYMLINK/LINK of cnp in dvp was answered;
     * whatever the answer, a name folding like cnp may exist now: drop it from
     * the kext's negative name cache and (negative_vncache only) all XNU
     * negative entries of dvp. The positive entry for the new node is made by
     * fuse_vget_i() below, with the attributes of the reply.
     */
    fuse_negcache_created(data, VTOI(dvp), cnp->cn_nameptr,
                          (size_t)cnp->cn_namelen);
    fuse_vncache_purge_negatives(dvp);

    if (err) {
        fuse_invalidate_attr_times(dvp);
        return err;
    }

    /*
     * KrakenFS (build 11): with kfs_attr_reply the entry is followed by dvp's
     * attributes after the creation; otherwise only times/size/nlink of dvp
     * changed (build 8). Cached now, before anything below drops the biglock.
     */
    if (!(fdip->iosize == eo + fuse_attr_out_sizeof(DATOI(data)) &&
          fuse_attr_reply(dvp, (char *)fdip->answ + eo, dgen, true))) {
        fuse_invalidate_attr_times(dvp);
    }

    fuse_abi_data_init(&feo, DATOI(data), fdip->answ);

    err = fuse_internal_checkentry(&feo, vtyp);
    if (err) {
        goto out;
    }

    /*
     * KrakenFS (build 11/12): a directory made by FUSE_MKDIR starts complete,
     * and brand-new nodes (MKDIR/MKNOD/SYMLINK — not LINK or CLONEFILE) have
     * no xattrs. fuse_vget_i() initializes both before fuse_vncache_enter()
     * drops biglock and exposes the vnode.
     */
    {
        enum fuse_opcode op = fticket_opcode(fdip->tick);
        uint32_t vget_flags = 0;

        if (op == FUSE_MKDIR) {
            vget_flags |= FN_KFS_NEWDIR | FN_KFS_NEWNODE;
        } else if (op == FUSE_MKNOD || op == FUSE_SYMLINK) {
            vget_flags |= FN_KFS_NEWNODE;
        }

        err = fuse_vget_i(vpp, vget_flags, &feo, cnp, dvp, mp, context);
    }
    if (err) {
        uint64_t nodeid = fuse_entry_out_get_nodeid(&feo);
        fuse_internal_forget_send(mp, context, nodeid, 1, fdip);
        goto out;
    }

    cache_attrs(*vpp, fuse_entry_out, &feo);

out:
    fuse_ticket_release(fdip->tick);

    return err;
}

__private_extern__
int
fuse_internal_newentry(vnode_t               dvp,
                       vnode_t              *vpp,
                       struct componentname *cnp,
                       enum fuse_opcode      op,
                       void                 *buf,
                       size_t                bufsize,
                       enum vtype            vtype,
                       vfs_context_t         context)
{
    int err;
    struct fuse_dispatcher fdi;
    mount_t mp = vnode_mount(dvp);

    if (fuse_skip_apple_double_mp(mp, cnp->cn_nameptr, cnp->cn_namelen)) {
        return EACCES;
    }

    fdisp_init(&fdi, 0);
    fuse_internal_newentry_makerequest(mp, VTOI(dvp), cnp, op, buf, bufsize,
                                       &fdi, context);
    /*
     * Note: fuse_internal_newentry_core releases fdi.tick. It also caches or
     * invalidates dvp's attributes (KrakenFS build 8/11).
     */
    err = fuse_internal_newentry_core(dvp, vpp, cnp, vtype, &fdi, context);

    return err;
}

/* entity destruction */

__private_extern__
int
fuse_internal_forget_callback(struct fuse_ticket *ftick, __unused uio_t uio)
{
    struct fuse_dispatcher fdi;

    fdi.tick = ftick;

    fuse_internal_forget_send(ftick->tk_data->mp, NULL,
        ((struct fuse_in_header *)ftick->tk_ms_fiov.base)->nodeid, 1, &fdi);

    return 0;
}

__private_extern__
void
fuse_internal_forget_send(mount_t                 mp,
                          vfs_context_t           context,
                          uint64_t                nodeid,
                          uint64_t                nlookup,
                          struct fuse_dispatcher *fdip)
{
    struct fuse_data *data;
    struct fuse_abi_data ffi;

    /*
     * KASSERT(nlookup > 0, ("zero-times forget for vp #%llu",
     *         (long long unsigned) nodeid));
     */

    data = fuse_get_mpdata(mp);

    fdip->iosize = fuse_forget_in_sizeof(DATOI(data));
    fdisp_make(fdip, FUSE_FORGET, mp, nodeid, context);
    fuse_abi_data_init(&ffi, DATOI(data), fdip->indata);

    fuse_forget_in_set_nlookup(&ffi, nlookup);

    fuse_insert_message(fdip->tick);
}

static int
fuse_internal_interrupt_handler(struct fuse_ticket *ftick, __unused uio_t uio)
{
    fuse_lck_mtx_lock(ftick->tk_mtx);

    if (fticket_answered(ftick)) {
        goto out;
    }

    if (ftick->tk_aw_ohead.error == EAGAIN) {
        bzero(&ftick->tk_aw_ohead, sizeof(struct fuse_out_header));
        ftick->tk_flag &= ~FT_DIRTY;

        fuse_insert_callback(ftick, &fuse_internal_interrupt_handler);
        fuse_insert_message_head(ftick);
    }

out:
    fuse_lck_mtx_unlock(ftick->tk_mtx);

    return 0;
}

__private_extern__
void
fuse_internal_interrupt_send(struct fuse_ticket *ftick)
{
    struct fuse_data *data;
    struct fuse_dispatcher fdi;
    struct fuse_abi_data fii;

    data = ftick->tk_data;

    fdisp_init_abi(&fdi, fuse_interrupt_in, data);
    fdisp_make(&fdi, FUSE_INTERRUPT, data->mp, (uint64_t)0, NULL);
    fuse_abi_data_init(&fii, DATOI(data), fdi.indata);

    fuse_interrupt_in_set_unique(&fii, ftick->tk_unique);

    /*
     * To prevent the following race condition do not reuse the ticket of the
     * interrupt request.
     *
     * - We send an interrupt request to the FUSE server.
     * - The FUSE server responds to the interrupted request before processing
     *   our interupt request.
     * - We drop the interrupt request ticket and reuse it for a new request.
     * - The server answers our interrupt request.
     */
    fticket_set_kill(fdi.tick);

    ftick->tk_interrupt = fdi.tick;

    fuse_insert_callback(fdi.tick, &fuse_internal_interrupt_handler);
    fuse_insert_message_head(fdi.tick);

    /*
     * Note: The interrupt ticket is released in fuse_standard_handler when
     * processing the answer to the original ticket.
     */
}

__private_extern__
void
fuse_internal_interrupt_remove(struct fuse_ticket *interrupt)
{
    /*
     * Set interrupt ticket state to answered and remove the callback. Pending
     * requests, that are already marked as answered, will not be sent to user
     * space.
     *
     * Note: Simply removing the ticket from the message queue would break
     * fuse_device_select.
     */

    fuse_lck_mtx_lock(interrupt->tk_mtx);
    fticket_set_answered(interrupt);
    fuse_lck_mtx_unlock(interrupt->tk_mtx);

    fuse_remove_callback(interrupt);
}

__private_extern__
void
fuse_internal_vnode_disappear(vnode_t vp, vfs_context_t context, int how)
{
    int err = 0;

    fuse_vncache_purge(vp);

    if (how != REVOKE_NONE) {
        err = fuse_internal_revoke(vp, REVOKEALL, context, how);
        if (err) {
            IOLog("krakenfs: disappearing act: revoke failed (%d)\n", err);
        }

        /*
         * Checking whether the vnode is in the process of being recycled to avoid the
         * 'vnode reclaim in progress' kernel panic.
         *
         * Obviously this is a quick fix done without much understanding of the code
         * flow of a recycle operation, but it seems that we shouldn't call this again
         * if a recycle operation was the reason that we got here.
         */
        if (!vnode_isrecycled(vp)) {
            err = vnode_recycle(vp);
            if (err) {
                IOLog("krakenfs: disappearing act: recycle failed (%d)\n", err);
            }
        } else {
            IOLog("krakenfs: Avoided 'vnode reclaim in progress' kernel panic. What now?\n");
        }
    }
}

/* fuse start/stop */

#if M_OSXFUSE_ENABLE_UNSUPPORTED

static
void
fuse_internal_update_vfsstat(void *parameter, __unused wait_result_t wait_result)
{
    int err = 0;

    vnode_t rootvp = (vnode_t)parameter;
    uint32_t vid = vnode_vid(rootvp);

    /*
     * KrakenFS: take the iocount before dropping the usecount taken by
     * fuse_internal_init_handler(); the original dropped the usecount first
     * and then used the (possibly recycled) vnode.
     */
    err = vnode_getwithvid(rootvp, vid);
    vnode_rele(rootvp);
    if (err) {
        goto out;
    }

    vfs_context_t context = vfs_context_create(NULL);

    err = vfs_update_vfsstat(vnode_mount(rootvp), context, VFS_KERNEL_EVENT);
    if (err) {
        IOLog("krakenfs: failed to update vfsstat (err=%d)\n", err);
    }

    vfs_context_rele(context);

    (void)vnode_put(rootvp);

out:
    thread_terminate(current_thread());
}

#endif /* M_OSXFUSE_ENABLE_UNSUPPORTED */

static
int
fuse_internal_init_handler(struct fuse_ticket *ftick, __unused uio_t uio)
{
    int err = 0;

    struct fuse_data *data = ftick->tk_data;
    struct fuse_init_out *fio_raw;
    struct fuse_abi_data fio;

    vnode_t rootvp;

    fuse_lck_mtx_lock(ftick->tk_mtx);

    if (fticket_answered(ftick)) {
        fuse_lck_mtx_unlock(ftick->tk_mtx);
        goto out;
    }

    fticket_set_answered(ftick);

    err = fticket_pull(ftick, uio);
    ftick->tk_aw_errno = err;
    if (err) {
        fuse_lck_mtx_unlock(ftick->tk_mtx);
        goto out;
    }

    fuse_lck_mtx_unlock(ftick->tk_mtx);

#if M_OSXFUSE_ENABLE_BIG_LOCK
    fuse_biglock_lock(data->biglock);
#endif

    err = ftick->tk_aw_ohead.error;
    if (err) {
        IOLog("krakenfs: user space initialization failed (%d)\n", err);
        goto out_biglock;
    }

    fio_raw = (struct fuse_init_out *)fticket_resp(ftick)->base;
    DTOABI(data)->major = fio_raw->major;
    DTOABI(data)->minor = fio_raw->minor;

    if (ABITOI(DTOABI(data)) < FUSE_ABI_VERSION_MIN) {
        IOLog("krakenfs: ABI version of user space library too low\n");
        err = EPROTONOSUPPORT;
        goto out_biglock;
    }

    fuse_abi_data_init(&fio, DATOI(data), fticket_resp(ftick)->base);

    data->max_write = fuse_init_out_get_max_write(&fio);

    uint32_t flags = fuse_init_out_get_flags(&fio);

    if (ABITOI(DTOABI(data)) >= 719) {
        if (!(flags & FUSE_ALLOCATE)) {
            fuse_clear_implemented(data, FSESS_NOIMPLBIT(FALLOCATE));
        }
        if (!(flags & FUSE_EXCHANGE_DATA)) {
            fuse_clear_implemented(data, FSESS_NOIMPLBIT(EXCHANGE));
        }
    }

    if (flags & FUSE_CASE_INSENSITIVE) {
        data->dataflags |= FSESS_CASE_INSENSITIVE;
    }
    if (!(flags & FUSE_VOL_RENAME)) {
        fuse_clear_implemented(data, FSESS_NOIMPLBIT(SETVOLNAME));
    }
    if (flags & FUSE_XTIMES) {
        data->dataflags |= FSESS_XTIMES;
    } else {
        fuse_clear_implemented(data, FSESS_NOIMPLBIT(GETXTIMES));
    }
    if (flags & FUSE_ATOMIC_O_TRUNC) {
        data->dataflags |= FSESS_ATOMIC_O_TRUNC;
    }

    /*
     * Ignore the congestion_threshold field of struct fuse_init_out because
     * there is no equivalent to the Linux backing device info concept (struct
     * backing_dev_info) on macOS.
     */

    fuse_lck_mtx_lock(data->ticket_mtx);
    data->dataflags |= FSESS_INITED;
    fuse_wakeup(&data->ticketer);
    fuse_lck_mtx_unlock(data->ticket_mtx);

#if M_OSXFUSE_ENABLE_UNSUPPORTED
    rootvp = data->rootvp;
    if (rootvp != NULLVP) {
        kern_return_t kr;
        thread_t vfsstat_thread;

        err = vnode_ref(rootvp);
        if (err) {
            goto out_biglock;
        }

        kr = kernel_thread_start(fuse_internal_update_vfsstat, rootvp, &vfsstat_thread);
        if (kr == KERN_SUCCESS) {
            thread_deallocate(vfsstat_thread);
        } else {
            IOLog("krakenfs: could not start vfsstat update thread\n");
            vnode_rele(rootvp);
        }
    }
#endif /* M_OSXFUSE_ENABLE_UNSUPPORTED */

out_biglock:
#if M_OSXFUSE_ENABLE_BIG_LOCK
    fuse_biglock_unlock(data->biglock);
#endif

out:
    if (err) {
        fdata_set_dead(data, false);
    }

    return ftick->tk_aw_errno;
}

__private_extern__
void
fuse_internal_init(struct fuse_data *data, vfs_context_t context)
{
    struct fuse_init_in *fiii;
    struct fuse_dispatcher fdi;

    fdisp_init(&fdi, sizeof(*fiii));
    fdisp_make(&fdi, FUSE_INIT, data->mp, 0, context);
    fiii = fdi.indata;
    fiii->major = FUSE_KERNEL_VERSION;
    fiii->minor = FUSE_KERNEL_MINOR_VERSION;
    fiii->max_readahead = data->iosize * 16;
    fiii->flags = FUSE_ATOMIC_O_TRUNC | FUSE_ALLOCATE | FUSE_EXCHANGE_DATA | FUSE_CASE_INSENSITIVE | FUSE_VOL_RENAME | FUSE_XTIMES;

    fuse_insert_callback(fdi.tick, &fuse_internal_init_handler);
    fuse_insert_message(fdi.tick);

    fuse_ticket_release(fdi.tick);
}

/* other */

static int
fuse_internal_print_vnodes_callback(vnode_t vp, __unused void *cargs)
{
    const char *vname = NULL;
    struct fuse_vnode_data *fvdat = VTOFUD(vp);

#if M_OSXFUSE_ENABLE_UNSUPPORTED
    vname = vnode_getname(vp);
#endif /* M_OSXFUSE_ENABLE_UNSUPPORTED */

    if (vname) {
        IOLog("krakenfs: vp=%p ino=%lld parent=%lld inuse=%d %s\n",
              vp, fvdat->nodeid, fvdat->parent_nodeid,
              vnode_isinuse(vp, 0), vname);
    } else {
        if (fvdat->nodeid == FUSE_ROOT_ID) {
            IOLog("krakenfs: vp=%p ino=%lld parent=%lld inuse=%d /\n",
                  vp, fvdat->nodeid, fvdat->parent_nodeid,
                  vnode_isinuse(vp, 0));
        } else {
            IOLog("krakenfs: vp=%p ino=%lld parent=%lld inuse=%d\n",
                  vp, fvdat->nodeid, fvdat->parent_nodeid,
                  vnode_isinuse(vp, 0));
        }
    }

#if M_OSXFUSE_ENABLE_UNSUPPORTED
    if (vname) {
        vnode_putname(vname);
    }
#endif /* M_OSXFUSE_ENABLE_UNSUPPORTED */

    return VNODE_RETURNED;
}

__private_extern__
void
fuse_internal_print_vnodes(mount_t mp)
{
    vnode_iterate(mp, VNODE_ITERATE_ALL,
                  fuse_internal_print_vnodes_callback, NULL);
}

__private_extern__
void
fuse_preflight_log(vnode_t vp, fufh_type_t fufh_type, int err, char *message)
{
    const char *vname = NULL;

#if M_OSXFUSE_ENABLE_UNSUPPORTED
    vname = vnode_getname(vp);
#else
    (void)vname;
    (void)vp;
#endif /* M_OSXFUSE_ENABLE_UNSUPPORTED */

    if (vname) {
        IOLog("krakenfs: file handle preflight "
              "(caller=%s, type=%d, err=%d, name=%s)\n",
              message, fufh_type, err, vname);
    } else {
        IOLog("krakenfs: file handle preflight "
              "(caller=%s, type=%d, err=%d)\n", message, fufh_type, err);
    }

#if M_OSXFUSE_ENABLE_UNSUPPORTED
    if (vname) {
        vnode_putname(vname);
    }
#endif /* M_OSXFUSE_ENABLE_UNSUPPORTED */
}
