/*
 * Copyright (c) 2006-2008 Amit Singh/Google Inc.
 * Copyright (c) 2010 Tuxera Inc.
 * Copyright (c) 2013-2016 Benjamin Fleischer
 * All rights reserved.
 */

#include "fuse_ipc.h"

#include "fuse_internal.h"
#include "fuse_kludges.h"
#include "fuse_node.h"

#if M_OSXFUSE_ENABLE_INTERIM_FSNODE_LOCK
    #if M_OSXFUSE_ENABLE_BIG_LOCK
        #include "fuse_biglock_vnops.h"
    #endif
    #include "fuse_notify.h"
#endif

#include <kern/clock.h>
#include <sys/vm.h>

#if M_OSXFUSE_ENABLE_DSELECT
    #include <sys/select.h>
#endif

static struct fuse_ticket *fticket_alloc(struct fuse_data *data);
static void fticket_refresh(struct fuse_ticket *ftick);
static void fticket_destroy(struct fuse_ticket *ftick);
static int fticket_wait_answer(struct fuse_ticket *ftick);
FUSE_INLINE int fticket_aw_pull_uio(struct fuse_ticket *ftick,
                                               uio_t uio);
FUSE_INLINE void fuse_push_freeticks(struct fuse_ticket *ftick);

FUSE_INLINE struct fuse_ticket *fuse_pop_freeticks(struct fuse_data *data);

FUSE_INLINE void fuse_push_allticks(struct fuse_ticket *ftick);
FUSE_INLINE void fuse_remove_allticks(struct fuse_ticket *ftick);
static struct fuse_ticket *fuse_pop_allticks(struct fuse_data *data);

static int fuse_body_audit(struct fuse_ticket *ftick, size_t blen);
FUSE_INLINE void fuse_setup_ihead(struct fuse_in_header *ihead,
                                  struct fuse_ticket    *ftick,
                                  uint64_t               nid,
                                  enum fuse_opcode       op,
                                  size_t                 blen,
                                  vfs_context_t          context);

static fuse_handler_t fuse_standard_handler;

static void fuse_async_watchdog(thread_call_param_t p0, thread_call_param_t p1);

void
fiov_init(struct fuse_iov *fiov, size_t size)
{
    size_t msize = FU_AT_LEAST(size);

    fiov->len = 0;

    fiov->base = FUSE_OSMalloc(msize, fuse_malloc_tag);
    if (!fiov->base) {
        panic("krakenfs: OSMalloc failed in fiov_init");
    }

    FUSE_OSAddAtomic(1, (SInt32 *)&fuse_iov_current);

    bzero(fiov->base, msize);

    fiov->allocated_size = msize;
    fiov->credit = fuse_iov_credit;
}

void
fiov_teardown(struct fuse_iov *fiov)
{
    FUSE_OSFree(fiov->base, fiov->allocated_size, fuse_malloc_tag);
    fiov->allocated_size = 0;

    FUSE_OSAddAtomic(-1, (SInt32 *)&fuse_iov_current);
}

void
fiov_adjust(struct fuse_iov *fiov, size_t size)
{
    if (fiov->allocated_size < size ||
        (fiov->allocated_size - size > fuse_iov_permanent_bufsize &&
             --fiov->credit < 0)) {

        fiov->base = FUSE_OSRealloc_nocopy(fiov->base, fiov->allocated_size,
                                           FU_AT_LEAST(size));
        if (!fiov->base) {
            panic("krakenfs: realloc failed");
        }

        fiov->allocated_size = FU_AT_LEAST(size);
        fiov->credit = fuse_iov_credit;
    }

    fiov->len = size;
}

int
fiov_adjust_canfail(struct fuse_iov *fiov, size_t size)
{
    if (fiov->allocated_size < size ||
        (fiov->allocated_size - size > fuse_iov_permanent_bufsize &&
             --fiov->credit < 0)) {

        void *tmpbase = NULL;

        tmpbase = FUSE_OSRealloc_nocopy_canfail(fiov->base,
                                                fiov->allocated_size,
                                                FU_AT_LEAST(size));
        if (!tmpbase) {
            return ENOMEM;
        }

        fiov->base = tmpbase;
        fiov->allocated_size = FU_AT_LEAST(size);
        fiov->credit = fuse_iov_credit;
    }

    fiov->len = size;

    return 0;
}

void
fiov_refresh(struct fuse_iov *fiov)
{
    bzero(fiov->base, fiov->len);
    fiov_adjust(fiov, 0);
}

static struct fuse_ticket *
fticket_alloc(struct fuse_data *data)
{
    struct fuse_ticket *ftick;

    ftick = (struct fuse_ticket *)FUSE_OSMalloc(sizeof(struct fuse_ticket),
                                                fuse_malloc_tag);
    if (!ftick) {
        panic("krakenfs: OSMalloc failed in fticket_alloc");
    }

    FUSE_OSAddAtomic(1, (SInt32 *)&fuse_tickets_current);

    bzero(ftick, sizeof(struct fuse_ticket));

    ftick->tk_data = data;

    fiov_init(&ftick->tk_ms_fiov, sizeof(struct fuse_in_header));
    ftick->tk_ms_type = FT_M_FIOV;

    ftick->tk_mtx = lck_mtx_alloc_init(fuse_lock_group, fuse_lock_attr);
    fiov_init(&ftick->tk_aw_fiov, 0);
    ftick->tk_aw_type = FT_A_FIOV;

    return ftick;
}

FUSE_INLINE
void
fticket_refresh(struct fuse_ticket *ftick)
{
    fiov_refresh(&ftick->tk_ms_fiov);
    ftick->tk_ms_bufdata = NULL;
    ftick->tk_ms_bufsize = 0;
    ftick->tk_ms_type = FT_M_FIOV;
    ftick->tk_async_bp = NULL;
    ftick->tk_async_count = 0;

    bzero(&ftick->tk_aw_ohead, sizeof(struct fuse_out_header));

    fiov_refresh(&ftick->tk_aw_fiov);
    ftick->tk_aw_errno = 0;
    ftick->tk_aw_bufdata = NULL;
    ftick->tk_aw_bufsize = 0;
    ftick->tk_aw_type = FT_A_FIOV;

    ftick->tk_flag = 0;
#ifdef FUSE_TRACE_TICKET
    ftick->tk_age++;
#endif
    ftick->tk_interrupt = NULL;
}

static void
fticket_destroy(struct fuse_ticket *ftick)
{
    fiov_teardown(&ftick->tk_ms_fiov);

    lck_mtx_free(ftick->tk_mtx, fuse_lock_group);
    ftick->tk_mtx = NULL;
    fiov_teardown(&ftick->tk_aw_fiov);

    FUSE_OSFree(ftick, sizeof(struct fuse_ticket), fuse_malloc_tag);

    FUSE_OSAddAtomic(-1, (SInt32 *)&fuse_tickets_current);
}

/*
 * KrakenFS: how long a request that has been interrupted by a non-fatal
 * signal, but not yet been read by the daemon, sleeps before re-checking for a
 * fatal signal (see fticket_wait_answer()).
 */
#define FUSE_UNSENT_POLL_NSEC (100 * 1000 * 1000) /* 100 ms */

static int
fticket_wait_answer(struct fuse_ticket *ftick)
{
    int err = 0;
    int err_interrupt = 0;
    struct fuse_data *data;
    int pri;
    bool remove_callback = true;
    bool polling = false;
    bool set_dead = false;
    struct timespec deadline = { 0, 0 };

    fuse_lck_mtx_lock(ftick->tk_mtx);

    if (fticket_answered(ftick)) {
        goto out;
    }

    data = ftick->tk_data;
    pri = PCATCH;

restart:
    if (fdata_dead_get(data)) {
        fticket_set_answered(ftick);
        err = ENOTCONN;
        goto out;
    }

    /*
     * KrakenFS: once a request has been interrupted we never sleep with
     * PCATCH again, because the signal stays pending until the system call
     * returns and msleep(PCATCH) would return immediately (the original code
     * spun in that case). If the request has not been read by the daemon yet
     * we sleep in short slices, so that a fatal signal (SIGKILL, process exit)
     * can still abandon it; otherwise it behaves like Linux FUSE: the
     * request is sent, followed by FUSE_INTERRUPT, and we wait for the answer.
     */
    polling = (!(pri & PCATCH) && !fticket_sent(ftick));

    if (polling) {
        struct timespec slice = { 0, FUSE_UNSENT_POLL_NSEC };
        err = fuse_msleep(ftick, ftick->tk_mtx, pri, "fu_ans", &slice, data);
    } else {
        err = fuse_msleep(ftick, ftick->tk_mtx, pri, "fu_ans",
                          data->daemon_timeout_p, data);
    }

    if (err && fticket_answered(ftick)) {
        /*
         * msleep() has been interrupted or timed out after having received an
         * answer to this request, but before the handler had a chance to call
         * wakeup().
         */
        err = 0;
    }

    if (!err) {
        if (fticket_interrupted(ftick) && fticket_answered(ftick)
            && ftick->tk_aw_ohead.error == EINTR) {
            /*
             * The request has been interrupted in user space. It will not be
             * restarted automatically unless SA_RESTART is set and we return
             * ERESTART instead of EINTR. Therefore we need to restore the
             * original msleep error code.
             */
            ftick->tk_aw_ohead.error = err_interrupt;
        }
        goto out;
    }

    if (polling) {
        /* One slice elapsed and the request is still unanswered. */
        if (fticket_sent(ftick)) {
            /*
             * The daemon has read the request in the meantime;
             * fuse_device_read() queued the FUSE_INTERRUPT. Wait for the
             * answer (with the regular daemon timeout).
             */
            goto restart;
        }
        if (fuse_kludge_thread_should_abort()) {
            /* Not sent yet and the thread is being killed: abandon it. */
            fticket_set_answered(ftick);
            err = err_interrupt ? err_interrupt : EINTR;
            goto out;
        }
        if (data->daemon_timeout_p) {
            struct timespec now;
            nanouptime(&now);
            if (fuse_timespec_cmp(&now, &deadline, >=)) {
                /* The daemon did not even read the request in time. */
                fticket_set_answered(ftick);
                set_dead = true;
                err = ENOTCONN;
                goto out;
            }
        }
        goto restart;
    }

    if (err == EWOULDBLOCK /* same as EAGAIN */) {
        if (fticket_interrupted(ftick)) {
            /*
             * We did not receive an answer within the timeout interval. At this
             * point the file system is considered dead.
             *
             * KrakenFS: fdata_set_dead() takes the device mutex; it is called
             * after tk_mtx has been dropped (see "out") to respect the lock
             * order device mutex -> aw_mtx -> tk_mtx used by
             * fuse_device_close()/fuse_reject_answers().
             */
            fticket_set_answered(ftick);
            set_dead = true;

            err = ENOTCONN;
            goto out;

        } else {
            /*
             * Send an interrupt request to give the file system daemon a chance
             * to handle the timeout. If the daemon does not respond in time the
             * file system will be marked dead.
             */
            err = EINTR;
        }
    }

    if (err == EINTR || err == ERESTART) {
        if (!fticket_sent(ftick) && fuse_kludge_thread_should_abort()) {
            fticket_set_answered(ftick);
            remove_callback = true;
            goto out;
        }

        if (!fticket_interrupted(ftick)) {
            fticket_set_interrupted(ftick);
            err_interrupt = err;

            if (fticket_sent(ftick)) {
                fuse_internal_interrupt_send(ftick);
            } else {
                /*
                 * The interrupt request will be queued in fuse_device_read()
                 * after the original request has been read by the daemon.
                 */
                if (data->daemon_timeout_p) {
                    nanouptime(&deadline);
                    fuse_timespec_add(&deadline, data->daemon_timeout_p);
                }
            }
        }

        pri &= ~PCATCH;
        goto restart;
    }

out:
    if (!fticket_answered(ftick)) {
        /*
         * We are no longer interested in an answer, therefore mark the ticket
         * as answered and remove its callback.
         */
        fticket_set_answered(ftick);
        remove_callback = true;

        if (!err) {
            IOLog("krakenfs: requester was woken up but still no answer");
            err = ENXIO;
        }
    }

    fuse_lck_mtx_unlock(ftick->tk_mtx);

    if (remove_callback) {
        fuse_remove_callback(ftick);
    }

    if (set_dead) {
        fdata_set_dead(ftick->tk_data, false);
    }

    return err;
}

FUSE_INLINE
int
fticket_aw_pull_uio(struct fuse_ticket *ftick, uio_t uio)
{
    int err = 0;
    size_t len = (size_t)uio_resid(uio);

    /* uiomove() takes an int; device writes are limited to INT_MAX anyway. */
    if (uio_resid(uio) < 0 || uio_resid(uio) > INT32_MAX) {
        fticket_set_kill(ftick);
        return EINVAL;
    }

    if (len) {
        switch (ftick->tk_aw_type) {
        case FT_A_FIOV:
            err = fiov_adjust_canfail(fticket_resp(ftick), len);
            if (err) {
                fticket_set_kill(ftick);
                IOLog("krakenfs: failed to pull uio (error=%d)\n", err);
                break;
            }
            err = uiomove(fticket_resp(ftick)->base, (int)len, uio);
            if (err) {
                IOLog("krakenfs: FT_A_FIOV error is %d (%p, %ld, %p)\n",
                      err, fticket_resp(ftick)->base, len, uio);
            }
            break;

        case FT_A_BUF:
            /*
             * The reply is copied straight into the caller's buffer, whose
             * size is the requested size (fuse_body_audit() checked
             * len <= requested size for FUSE_READ).
             */
            ftick->tk_aw_bufsize = len;
            err = uiomove(ftick->tk_aw_bufdata, (int)len, uio);
            if (err) {
                IOLog("krakenfs: FT_A_BUF error is %d (%p, %ld, %p)\n",
                      err, ftick->tk_aw_bufdata, len, uio);
            }
            break;

        default:
            panic("krakenfs: unknown answer type for ticket %p", ftick);
        }
    }

    return err;
}

int
fticket_pull(struct fuse_ticket *ftick, uio_t uio)
{
    int err = 0;

    if (ftick->tk_aw_ohead.error) {
        return 0;
    }

    err = fuse_body_audit(ftick, (size_t)uio_resid(uio));
    if (!err) {
        err = fticket_aw_pull_uio(ftick, uio);
    }

    return err;
}

struct fuse_data *
fdata_alloc(struct proc *p)
{
    struct fuse_data *data;

    data = (struct fuse_data *)FUSE_OSMalloc(sizeof(struct fuse_data),
                                             fuse_malloc_tag);
    if (!data) {
        panic("krakenfs: OSMalloc failed in fdata_alloc");
    }

    bzero(data, sizeof(struct fuse_data));

    data->mp            = NULL;
    data->rootvp        = NULLVP;
    data->mount_state   = FM_NOTMOUNTED;
    data->daemoncred    = kauth_cred_proc_ref(p);
    data->dataflags     = 0;
    data->mountaltflags = 0ULL;
    data->noimplflags   = 0ULL;

    data->rwlock        = lck_rw_alloc_init(fuse_lock_group, fuse_lock_attr);
    data->ms_mtx        = lck_mtx_alloc_init(fuse_lock_group, fuse_lock_attr);
    data->aw_mtx        = lck_mtx_alloc_init(fuse_lock_group, fuse_lock_attr);
    data->ticket_mtx    = lck_mtx_alloc_init(fuse_lock_group, fuse_lock_attr);
    data->async_mtx     = lck_mtx_alloc_init(fuse_lock_group, fuse_lock_attr);
    data->sfc_mtx       = lck_mtx_alloc_init(fuse_lock_group, fuse_lock_attr);
    data->sfc_inflight  = false;
    data->negcache      = fuse_negcache_alloc(); /* KrakenFS (build 8); may be NULL */
    /*
     * KrakenFS (build 7): the write-behind watchdog. THREAD_CALL_OPTIONS_ONCE:
     * the callout re-arms itself, and a ONCE call never runs concurrently
     * with itself, so one flag (async_wd_armed) describes it completely.
     */
    data->async_wd = thread_call_allocate_with_options(fuse_async_watchdog, data,
                                                       THREAD_CALL_PRIORITY_KERNEL,
                                                       THREAD_CALL_OPTIONS_ONCE);

    STAILQ_INIT(&data->ms_head);
    TAILQ_INIT(&data->aw_head);
    STAILQ_INIT(&data->freetickets_head);
    TAILQ_INIT(&data->alltickets_head);

    data->freeticket_counter = 0;
    data->deadticket_counter = 0;
    data->ticketer           = 1;

#if M_OSXFUSE_EXCPLICIT_RENAME_LOCK
    data->rename_lock = lck_rw_alloc_init(fuse_lock_group, fuse_lock_attr);
#endif

    data->abi_version.major = FUSE_KERNEL_VERSION;
    data->abi_version.minor = FUSE_KERNEL_MINOR_VERSION;

#if M_OSXFUSE_ENABLE_INTERIM_FSNODE_LOCK
#if M_OSXFUSE_ENABLE_BIG_LOCK
    data->biglock        = fuse_biglock_alloc();
#endif /* M_OSXFUSE_ENABLE_BIG_LOCK */
#endif /* M_OSXFUSE_ENABLE_INTERIM_FSNODE_LOCK */

    return data;
}

void
fdata_destroy(struct fuse_data *data)
{
    struct fuse_ticket *ftick;

    /*
     * KrakenFS (build 7): stop and free the write-behind watchdog first. It is
     * idle here: it is only armed while asynchronous WRITEs are in flight,
     * i.e. on a mounted volume, and fuse_vfsop_unmount() stops it (without
     * the device mutex) before the data of a mounted volume can be destroyed;
     * so the stop below (the device mutex may be held) returns at once. Even
     * if it were armed, the session is dead in both destroy paths, so the
     * callout would only disarm and never want the device mutex.
     * thread_call_free() defers the release if the callout is still returning.
     */
    if (data->async_wd != NULL) {
        fuse_async_watchdog_stop(data);
        /*
         * thread_call_free() refuses (FALSE, nothing freed) while the call is
         * still queued or flagged to re-run; after the stop nothing re-arms,
         * so that cannot happen — but a callout running on freed session data
         * would be a panic: cancel and retry until it is freed (a hang here is
         * recoverable, a callout on freed memory is not).
         */
        for (int tries = 0; !thread_call_free(data->async_wd); tries++) {
            (void)thread_call_cancel(data->async_wd);
            if (tries == 0) {
                IOLog("krakenfs: async watchdog still queued at destroy; cancelling\n");
            }
            IOSleep(10);
        }
        data->async_wd = NULL;
    }

#if M_OSXFUSE_ENABLE_DSELECT
    /*
     * KrakenFS: make sure no select set still links to the waitq embedded
     * in d_rsel before the memory is freed (idempotent; normally
     * fuse_device_close() already called selwakeup()).
     */
    selthreadclear((struct selinfo *)&data->d_rsel);
#endif /* M_OSXFUSE_ENABLE_DSELECT */

    lck_mtx_free(data->ms_mtx, fuse_lock_group);
    data->ms_mtx = NULL;

    lck_mtx_free(data->aw_mtx, fuse_lock_group);
    data->aw_mtx = NULL;

    lck_mtx_free(data->ticket_mtx, fuse_lock_group);
    data->ticket_mtx = NULL;

    /*
     * KrakenFS (build 7): no asynchronous WRITE can be outstanding here: every
     * one is completed by its answer, by fdata_set_dead()/fuse_reject_answers()
     * or by its issuer, and the vnodes (whose reclaim waits for them) are gone
     * before the session data is destroyed.
     */
    lck_mtx_free(data->async_mtx, fuse_lock_group);
    data->async_mtx = NULL;

    if (data->sfc_mtx != NULL) {
        lck_mtx_free(data->sfc_mtx, fuse_lock_group);
        data->sfc_mtx = NULL;
    }

    fuse_negcache_free(data->negcache);
    data->negcache = NULL;

#if M_OSXFUSE_EXPLICIT_RENAME_LOCK
    lck_rw_free(data->rename_lock, fuse_lock_group);
    data->rename_lock = NULL;
#endif

#if M_OSXFUSE_ENABLE_INTERIM_FSNODE_LOCK
#if M_OSXFUSE_ENABLE_BIG_LOCK
    fuse_biglock_free(data->biglock);
    data->biglock = NULL;
#endif /* M_OSXFUSE_ENABLE_BIG_LOCK */
#endif /* M_OSXFUSE_ENABLE_INTERIM_FSNODE_LOCK */

    while ((ftick = fuse_pop_allticks(data))) {
        fticket_destroy(ftick);
    }

    kauth_cred_unref(&(data->daemoncred));

    lck_rw_free(data->rwlock, fuse_lock_group);

    FUSE_OSFree(data, sizeof(struct fuse_data), fuse_malloc_tag);
}

bool
fdata_dead_get(struct fuse_data *data)
{
    return (data->dataflags & FSESS_DEAD);
}

bool
fdata_set_dead(struct fuse_data *data, bool fdev_locked)
{
    fuse_lck_mtx_lock(data->ms_mtx);
    if (fdata_dead_get(data)) {
        fuse_lck_mtx_unlock(data->ms_mtx);
        return false;
    }

    data->dataflags |= FSESS_DEAD;
    fuse_wakeup((caddr_t)data);
#if M_OSXFUSE_ENABLE_DSELECT
    selwakeup((struct selinfo*)&data->d_rsel);
#endif /* M_OSXFUSE_ENABLE_DSELECT */
    fuse_lck_mtx_unlock(data->ms_mtx);

    fuse_lck_mtx_lock(data->ticket_mtx);
    fuse_wakeup(&data->ticketer);
    fuse_lck_mtx_unlock(data->ticket_mtx);

    if (!fdev_locked) {
        fuse_device_lock(data->fdev);
    }
    if (data->mount_state == FM_MOUNTED) {
        /*
         * We might be called before the volume is mounted. In this case f_fsid
         * is not set and signaling VD_DEAD causes a page fault kernel panic on
         * OS X 10.8.
         */
        vfs_event_signal(&vfs_statfs(data->mp)->f_fsid, VQ_DEAD, 0);
    }
    if (!fdev_locked) {
        fuse_device_unlock(data->fdev);
    }

    /*
     * KrakenFS (build 7): a dead session accepts no answer any more
     * (fuse_device_write() returns ENOTCONN), so an asynchronous write-behind
     * WRITE still waiting for one would never complete; fail them now (EIO,
     * recorded as a write-back error). Nobody waits in a thread for these
     * tickets, so, unlike synchronous requests, they are not woken by
     * fticket_wait_answer()'s dead check. Called without tk_mtx/aw_mtx/ms_mtx
     * (all callers), possibly with the device mutex (fdev_locked).
     */
    fuse_reject_async_answers(data);

    return true;
}

FUSE_INLINE
int
fdata_wait_init_locked(struct fuse_data *data)
{
    if (!fdata_dead_get(data) && !(data->dataflags & FSESS_INITED)) {
        /*
         * KrakenFS: bounded by the daemon timeout (the original slept without
         * a timeout, so a daemon that never answered FUSE_INIT left every
         * process touching the volume hung for good). On EWOULDBLOCK the
         * caller (fuse_ticket_fetch) marks the file system dead.
         */
        int err = fuse_msleep(&data->ticketer, data->ticket_mtx, PDROP,
                              "fu_ini", data->daemon_timeout_p, data);
        if (err == EWOULDBLOCK && (data->dataflags & FSESS_INITED)) {
            err = 0;
        }
        return err;
    } else {
        fuse_lck_mtx_unlock(data->ticket_mtx);
        return 0;
    }
}

int
fdata_wait_init(struct fuse_data *data)
{
    int err = 0;

    fuse_lck_mtx_lock(data->ticket_mtx);
    err = fdata_wait_init_locked(data);

    /*
     * Note: fdata_wait_init_locked() drops ticket_mtx
     */

    return err;
}

FUSE_INLINE
void
fuse_push_freeticks(struct fuse_ticket *ftick)
{
    STAILQ_INSERT_TAIL(&ftick->tk_data->freetickets_head, ftick,
                       tk_freetickets_link);
    ftick->tk_data->freeticket_counter++;
}

FUSE_INLINE
struct fuse_ticket *
fuse_pop_freeticks(struct fuse_data *data)
{
    struct fuse_ticket *ftick;

    if ((ftick = STAILQ_FIRST(&data->freetickets_head))) {
        STAILQ_REMOVE_HEAD(&data->freetickets_head, tk_freetickets_link);
        data->freeticket_counter--;
    }

    if (STAILQ_EMPTY(&data->freetickets_head) &&
        (data->freeticket_counter != 0)) {
        panic("krakenfs: ticket count mismatch!");
    }

    return ftick;
}

FUSE_INLINE
void
fuse_push_allticks(struct fuse_ticket *ftick)
{
    TAILQ_INSERT_TAIL(&ftick->tk_data->alltickets_head, ftick,
                      tk_alltickets_link);
}

FUSE_INLINE
void
fuse_remove_allticks(struct fuse_ticket *ftick)
{
    ftick->tk_data->deadticket_counter++;
    TAILQ_REMOVE(&ftick->tk_data->alltickets_head, ftick, tk_alltickets_link);
}

static struct fuse_ticket *
fuse_pop_allticks(struct fuse_data *data)
{
    struct fuse_ticket *ftick;

    if ((ftick = TAILQ_FIRST(&data->alltickets_head))) {
        fuse_remove_allticks(ftick);
    }

    return ftick;
}

struct fuse_ticket *
fuse_ticket_fetch(struct fuse_data *data)
{
    int err = 0;
    struct fuse_ticket *ftick;

    fuse_lck_mtx_lock(data->ticket_mtx);

    if (data->freeticket_counter == 0) {
        fuse_lck_mtx_unlock(data->ticket_mtx);
        ftick = fticket_alloc(data);
        if (!ftick) {
            panic("krakenfs: ticket allocation failed");
        }
        fuse_lck_mtx_lock(data->ticket_mtx);
        data->ticketer++;
        if (data->ticketer == 0) {
            /* Unique 0 is reserved for notifications. */
            data->ticketer = 1;
        }
        ftick->tk_unique = data->ticketer;
        fuse_push_allticks(ftick);
    } else {
        /* locked here */
        ftick = fuse_pop_freeticks(data);
        if (!ftick) {
            panic("krakenfs: no free ticket despite the counter's value");
        }
    }
    ftick->tk_ref_count = 1;

    if (data->ticketer > 2) {
        err = fdata_wait_init_locked(data);
    } else {
        if ((fuse_max_tickets != 0) &&
            ((data->ticketer - data->deadticket_counter) > fuse_max_tickets)) {
            err = 1;
        }
        fuse_lck_mtx_unlock(data->ticket_mtx);
    }

    if (err) {
        fdata_set_dead(data, false);
    }

    return ftick;
}

void
fuse_ticket_drop(struct fuse_ticket *ftick)
{
    bool die = false;

    fuse_lck_mtx_lock(ftick->tk_data->ticket_mtx);

    if (fuse_max_freetickets <= ftick->tk_data->freeticket_counter ||
        (ftick->tk_flag & FT_KILL)) {
        die = true;
    } else {
        fuse_lck_mtx_unlock(ftick->tk_data->ticket_mtx);
        fticket_refresh(ftick);
        fuse_lck_mtx_lock(ftick->tk_data->ticket_mtx);
    }

    /* locked here */

    if (die) {
        fuse_remove_allticks(ftick);
        fuse_lck_mtx_unlock(ftick->tk_data->ticket_mtx);
        fticket_destroy(ftick);
    } else {
        fuse_push_freeticks(ftick);
        fuse_lck_mtx_unlock(ftick->tk_data->ticket_mtx);
    }
}

void
fuse_ticket_kill(struct fuse_ticket *ftick)
{
    fuse_lck_mtx_lock(ftick->tk_data->ticket_mtx);
    fuse_remove_allticks(ftick);
    fuse_lck_mtx_unlock(ftick->tk_data->ticket_mtx);
    fticket_destroy(ftick);
}

void
fuse_insert_callback(struct fuse_ticket *ftick, fuse_handler_t *handler)
{
    if (fdata_dead_get(ftick->tk_data)) {
        return;
    }

    fuse_ticket_retain(ftick);
    ftick->tk_aw_handler = handler;

    fuse_lck_mtx_lock(ftick->tk_data->aw_mtx);
    fuse_aw_push(ftick);
    fuse_lck_mtx_unlock(ftick->tk_data->aw_mtx);
}

void
fuse_remove_callback(struct fuse_ticket *ftick)
{
    struct fuse_data *data = ftick->tk_data;
    struct fuse_ticket *curr;

    fuse_lck_mtx_lock(data->aw_mtx);
    TAILQ_FOREACH(curr, &data->aw_head, tk_aw_link) {
        if (curr == ftick) {
            fuse_aw_remove(curr);
            fuse_ticket_release(curr);
            break;
        }
    }
    fuse_lck_mtx_unlock(data->aw_mtx);
}

/*
 * KrakenFS (build 7): like fuse_insert_callback(), but returns whether the
 * ticket was put on the answer list (false: the session is dead and the
 * caller still owns the completion).
 */
bool
fuse_insert_callback_checked(struct fuse_ticket *ftick, fuse_handler_t *handler)
{
    if (fdata_dead_get(ftick->tk_data)) {
        return false;
    }

    fuse_ticket_retain(ftick);
    ftick->tk_aw_handler = handler;

    fuse_lck_mtx_lock(ftick->tk_data->aw_mtx);
    fuse_aw_push(ftick);
    fuse_lck_mtx_unlock(ftick->tk_data->aw_mtx);

    return true;
}

/*
 * KrakenFS (build 7): like fuse_remove_callback(), but returns whether this
 * call removed the ticket from the answer list (and dropped the list's
 * reference). Whoever removes a ticket from the answer list owns its answer:
 * fuse_device_write() (the answer), fuse_reject_answers() (device close),
 * fuse_reject_async_answers() (dead session) or the issuer (this function).
 */
bool
fuse_remove_callback_checked(struct fuse_ticket *ftick)
{
    struct fuse_data *data = ftick->tk_data;
    struct fuse_ticket *curr;
    bool found = false;

    fuse_lck_mtx_lock(data->aw_mtx);
    TAILQ_FOREACH(curr, &data->aw_head, tk_aw_link) {
        if (curr == ftick) {
            fuse_aw_remove(curr);
            found = true;
            break;
        }
    }
    fuse_lck_mtx_unlock(data->aw_mtx);

    if (found) {
        /* The caller holds its own reference; this is never the last one. */
        fuse_ticket_release(ftick);
    }

    return found;
}

/*
 * KrakenFS (build 7): fail every asynchronous write-behind WRITE that still
 * waits for an answer (the session is dead). The tickets are moved to a
 * private list under aw_mtx and completed without it (lock order
 * aw_mtx -> tk_mtx is never used: the handler takes tk_mtx on its own).
 * The handler is called with uio == NULL, which completes the buffer with EIO
 * exactly once (FT_ANSWERED under tk_mtx), then the list's reference is
 * dropped.
 */
void
fuse_reject_async_answers(struct fuse_data *data)
{
    struct fuse_ticket *ftick;
    struct fuse_ticket *x_ftick;
    TAILQ_HEAD(, fuse_ticket) rejected;

    TAILQ_INIT(&rejected);

    fuse_lck_mtx_lock(data->aw_mtx);
    TAILQ_FOREACH_SAFE(ftick, &data->aw_head, tk_aw_link, x_ftick) {
        if (ftick->tk_async_bp != NULL) {
            fuse_aw_remove(ftick);
            TAILQ_INSERT_TAIL(&rejected, ftick, tk_aw_link);
        }
    }
    fuse_lck_mtx_unlock(data->aw_mtx);

    while ((ftick = TAILQ_FIRST(&rejected))) {
        TAILQ_REMOVE(&rejected, ftick, tk_aw_link);
        if (ftick->tk_aw_handler) {
            (void)ftick->tk_aw_handler(ftick, NULL);
        }
        fuse_ticket_release(ftick);
    }
}

/*
 * KrakenFS (build 7): the write-behind watchdog.
 *
 * With asynchronous write-behind, a file's pending-write count drops only
 * when the daemon answers. xnu waits on it without a timeout
 * (vnode_waitforwrites(): cluster_io's write throttle, cluster_push(IO_SYNC)
 * in fsync/close/vclean), so a live daemon that stops answering would leave
 * writers, fsync, close, the syncer and unmount asleep for good, where build 6
 * declared the volume dead after the request timeout (2 x daemon_timeout).
 * The watchdog restores that bound: while WRITEs are in flight it runs every
 * daemon_timeout/2; if no WRITE of the mount completed for 2 x daemon_timeout
 * it marks the session dead, which fails every outstanding asynchronous WRITE
 * (fuse_reject_async_answers) and so wakes every such wait. No daemon timeout
 * configured: no watchdog (a synchronous request then waits forever too).
 *
 * Lifetime (the callout must never touch freed session data):
 *  - The thread call is a THREAD_CALL_OPTIONS_ONCE call (never runs
 *    concurrently with itself), allocated in fdata_alloc(), freed in
 *    fdata_destroy().
 *  - async_wd_armed is true from the moment an invocation is scheduled until
 *    that invocation (or a re-armed successor) has finished its last access to
 *    the data; it is set and cleared only under the global
 *    fuse_async_wd_mutex, which lives as long as the kext, so the callout's
 *    final unlock touches no session memory.
 *  - fuse_async_watchdog_stop() sets async_wd_stop (no invocation is
 *    scheduled any more after that), cancels a pending invocation
 *    (thread_call_cancel; cancel_wait is private KPI) and otherwise sleeps
 *    until async_wd_armed is false. Unmount calls it after its final vflush
 *    (no vnode, hence no WRITE, left), without the device mutex or the
 *    biglock (a running callout may be in fdata_set_dead(), which takes the
 *    device mutex), before FUSE_DESTROY and before the data can be freed.
 */

static uint64_t
fuse_async_wd_uptime_ns(void)
{
    struct timespec ts;
    nanouptime(&ts);
    return (uint64_t)ts.tv_sec * NSEC_PER_SEC + (uint64_t)ts.tv_nsec;
}

/* The daemon timeout in ms (capped at 1 h), 0 if none. */
static uint32_t
fuse_async_wd_timeout_ms(struct fuse_data *data)
{
    uint64_t ms;

    if (data->daemon_timeout_p == NULL) {
        return 0;
    }
    ms = (uint64_t)data->daemon_timeout.tv_sec * 1000 +
         (uint64_t)data->daemon_timeout.tv_nsec / 1000000;
    if (ms > 3600 * 1000) {
        ms = 3600 * 1000;
    }
    return (uint32_t)ms;
}

/* fuse_async_wd_mutex held. */
static void
fuse_async_wd_schedule_locked(struct fuse_data *data, uint32_t timeout_ms)
{
    uint64_t deadline;
    uint32_t period = timeout_ms / 2;

    if (period < 1000) {
        period = 1000;
    }
    clock_interval_to_deadline(period, NSEC_PER_MSEC, &deadline);
    data->async_wd_armed = true;
    (void)thread_call_enter_delayed(data->async_wd, deadline);
}

/*
 * Called whenever a WRITE takes a slot (async_mtx may be held: lock order
 * async_mtx -> fuse_async_wd_mutex; the watchdog never takes async_mtx).
 */
void
fuse_async_watchdog_arm(struct fuse_data *data)
{
    uint32_t timeout_ms;

    if (data->async_wd == NULL) {
        return;
    }
    timeout_ms = fuse_async_wd_timeout_ms(data);
    if (timeout_ms == 0) {
        return;
    }
    fuse_lck_mtx_lock(fuse_async_wd_mutex);
    if (!data->async_wd_armed && !data->async_wd_stop) {
        data->async_wd_done = data->async_done;
        data->async_wd_since = fuse_async_wd_uptime_ns();
        fuse_async_wd_schedule_locked(data, timeout_ms);
    }
    fuse_lck_mtx_unlock(fuse_async_wd_mutex);
}

/*
 * The callout (a thread-call thread; holds no lock of this kext on entry).
 * async_wd_armed is true while it runs; it reads the in-flight/completion
 * counters without async_mtx (aligned word loads; a heuristic).
 */
static void
fuse_async_watchdog(thread_call_param_t p0, __unused thread_call_param_t p1)
{
    struct fuse_data *data = (struct fuse_data *)p0;
    uint32_t timeout_ms;
    uint64_t done;
    uint64_t now;

    fuse_lck_mtx_lock(fuse_async_wd_mutex);
    timeout_ms = fuse_async_wd_timeout_ms(data);
    if (data->async_wd_stop || timeout_ms == 0 || data->async_inflight == 0 ||
        fdata_dead_get(data)) {
        goto disarm;
    }
    now = fuse_async_wd_uptime_ns();
    done = data->async_done;
    if (done != data->async_wd_done ||
        now - data->async_wd_since <= 2 * (uint64_t)timeout_ms * NSEC_PER_MSEC) {
        if (done != data->async_wd_done) {
            data->async_wd_done = done;
            data->async_wd_since = now;
        }
        fuse_async_wd_schedule_locked(data, timeout_ms); /* stays armed */
        fuse_lck_mtx_unlock(fuse_async_wd_mutex);
        return;
    }

    /*
     * No WRITE completed for 2 x daemon_timeout. Stay armed while we work so
     * that fuse_async_watchdog_stop() waits for us; no lock of this kext is
     * held across fdata_set_dead().
     */
    fuse_lck_mtx_unlock(fuse_async_wd_mutex);
    IOLog("krakenfs: no write-behind WRITE was answered for twice the "
          "daemon timeout; marking the file system dead\n");
    (void)fdata_set_dead(data, false);
    fuse_lck_mtx_lock(fuse_async_wd_mutex);

disarm:
    /* Last access to the session data (under the kext-lifetime mutex). */
    data->async_wd_armed = false;
    fuse_wakeup(&data->async_wd_armed);
    fuse_lck_mtx_unlock(fuse_async_wd_mutex);
}

/*
 * Stop the watchdog for good. Called without the device mutex, the biglock or
 * async_mtx (from unmount), or from fdata_destroy() where it is already
 * stopped or was never armed.
 */
void
fuse_async_watchdog_stop(struct fuse_data *data)
{
    if (data->async_wd == NULL) {
        return;
    }
    fuse_lck_mtx_lock(fuse_async_wd_mutex);
    data->async_wd_stop = true;
    if (data->async_wd_armed && thread_call_cancel(data->async_wd)) {
        /* The pending invocation will not run. */
        data->async_wd_armed = false;
    }
    while (data->async_wd_armed) {
        /* Running (or about to run): it sees async_wd_stop and disarms. */
        (void)msleep(&data->async_wd_armed, fuse_async_wd_mutex, PINOD,
                     "kfs_wdstop", NULL);
    }
    fuse_lck_mtx_unlock(fuse_async_wd_mutex);
}

void
fuse_insert_message(struct fuse_ticket *ftick)
{
    if (ftick->tk_flag & FT_DIRTY) {
        panic("krakenfs: ticket reused without being refreshed");
    }

    if (fdata_dead_get(ftick->tk_data)) {
        return;
    }

    fuse_ticket_retain(ftick);
    ftick->tk_flag |= FT_DIRTY;

    fuse_lck_mtx_lock(ftick->tk_data->ms_mtx);
    fuse_ms_push(ftick);
    fuse_wakeup_one((caddr_t)ftick->tk_data);
#if M_OSXFUSE_ENABLE_DSELECT
    selwakeup((struct selinfo*)&ftick->tk_data->d_rsel);
#endif /* M_OSXFUSE_ENABLE_DSELECT */
    fuse_lck_mtx_unlock(ftick->tk_data->ms_mtx);
}

void
fuse_insert_message_head(struct fuse_ticket *ftick)
{
    if (ftick->tk_flag & FT_DIRTY) {
        panic("krakenfs: ticket reused without being refreshed");
    }

    if (fdata_dead_get(ftick->tk_data)) {
        return;
    }

    fuse_ticket_retain(ftick);
    ftick->tk_flag |= FT_DIRTY;

    fuse_lck_mtx_lock(ftick->tk_data->ms_mtx);
    fuse_ms_push_head(ftick);
    fuse_wakeup_one((caddr_t)ftick->tk_data);
#if M_OSXFUSE_ENABLE_DSELECT
    selwakeup((struct selinfo*)&ftick->tk_data->d_rsel);
#endif /* M_OSXFUSE_ENABLE_DSELECT */
    fuse_lck_mtx_unlock(ftick->tk_data->ms_mtx);
}

static int
fuse_body_audit(struct fuse_ticket *ftick, size_t blen)
{
#define FB_AUDIT_CASE_SIZE(OPCODE, CMP, SIZE) \
    case OPCODE:                              \
        err = (blen CMP (SIZE)) ? 0 : EINVAL; \
        break;

#define FB_AUDIT_CASE_OUT(OPCODE, NAME) \
    FB_AUDIT_CASE_SIZE(OPCODE, ==, NAME ## _sizeof(DATOI(data)))

#define FB_AUDIT_CASE_NO_OUT(OPCODE) FB_AUDIT_CASE_SIZE(OPCODE, ==, 0)

#define FB_AUDIT_CASE_ATTRS(OPCODE, BASE, N)                                   \
    case OPCODE:                                                              \
        err = (blen == (size_t)(BASE) ||                                      \
               ((data->mountaltflags & FUSE_MOPT_KFS_ATTR_REPLY) &&           \
                blen == (size_t)(BASE) +                                      \
                        (size_t)(N) * (size_t)fuse_attr_out_sizeof(DATOI(data)))) \
              ? 0 : EINVAL;                                                   \
        break;

    int err = 0;
    struct fuse_data *data;
    enum fuse_opcode opcode;

    data = ftick->tk_data;
    opcode = fticket_opcode(ftick);

    switch (opcode) {
        FB_AUDIT_CASE_OUT(FUSE_LOOKUP, fuse_entry_out)

        case FUSE_FORGET:
            /* KrakenFS: was a panic. FORGET never has a reply handler. */
            IOLog("krakenfs: a handler has been installed for FUSE_FORGET\n");
            err = EINVAL;
            break;

        FB_AUDIT_CASE_OUT(FUSE_GETATTR, fuse_attr_out)

        FB_AUDIT_CASE_OUT(FUSE_SETATTR, fuse_attr_out)

        FB_AUDIT_CASE_SIZE(FUSE_READLINK, <=, PAGE_SIZE)

        /*
         * KrakenFS (build 11): on kfs_attr_reply mounts a mutation's answer
         * may end with attributes (fuse_attr_out each): FB_AUDIT_CASE_ATTRS
         * accepts the build-10 size, or that size plus `n` of them.
         */
        FB_AUDIT_CASE_ATTRS(FUSE_SYMLINK, fuse_entry_out_sizeof(DATOI(data)), 1)

        FB_AUDIT_CASE_ATTRS(FUSE_MKNOD, fuse_entry_out_sizeof(DATOI(data)), 1)

        FB_AUDIT_CASE_ATTRS(FUSE_MKDIR, fuse_entry_out_sizeof(DATOI(data)), 1)

        FB_AUDIT_CASE_ATTRS(FUSE_UNLINK, 0, 1)

        FB_AUDIT_CASE_ATTRS(FUSE_RMDIR, 0, 1)

        FB_AUDIT_CASE_ATTRS(FUSE_RENAME, 0, 3)

        FB_AUDIT_CASE_ATTRS(FUSE_LINK, fuse_entry_out_sizeof(DATOI(data)), 1)

        FB_AUDIT_CASE_OUT(FUSE_OPEN, fuse_open_out)

        FB_AUDIT_CASE_SIZE(FUSE_READ, <=,
            ((struct fuse_read_in *)((char *)ftick->tk_ms_fiov.base +
                                     sizeof(struct fuse_in_header)))->size)

        FB_AUDIT_CASE_OUT(FUSE_WRITE, fuse_write_out)

        FB_AUDIT_CASE_OUT(FUSE_STATFS, fuse_statfs_out)

        FB_AUDIT_CASE_ATTRS(FUSE_RELEASE, 0, 1)

        FB_AUDIT_CASE_NO_OUT(FUSE_FSYNC)

        /*
         * KrakenFS: the xattr replies were not audited at all ("TBD"), which
         * let the daemon make the kernel allocate arbitrarily large reply
         * buffers. Same rules as Linux FUSE: a size query (size == 0) is
         * answered with struct fuse_getxattr_out, otherwise the reply carries
         * at most the requested number of bytes.
         */
        FB_AUDIT_CASE_ATTRS(FUSE_SETXATTR, 0, 1)

        case FUSE_GETXATTR:
        case FUSE_LISTXATTR:
        {
            struct fuse_abi_data fgxi;
            fuse_abi_data_init(&fgxi, DATOI(data),
                               (char *)ftick->tk_ms_fiov.base +
                               sizeof(struct fuse_in_header));
            uint32_t reqsize = fuse_getxattr_in_get_size(&fgxi);
            if (reqsize == 0) {
                err = (blen == fuse_getxattr_out_sizeof(DATOI(data))) ?
                      0 : EINVAL;
            } else {
                err = (blen <= reqsize) ? 0 : EINVAL;
            }
            break;
        }

        FB_AUDIT_CASE_ATTRS(FUSE_REMOVEXATTR, 0, 1)

        FB_AUDIT_CASE_NO_OUT(FUSE_FLUSH)

        case FUSE_INIT:
            err = (blen >= 8 && blen <= 4096) ? 0 : EINVAL;
            break;

        FB_AUDIT_CASE_OUT(FUSE_OPENDIR, fuse_open_out)

        FB_AUDIT_CASE_SIZE(FUSE_READDIR, <=,
            ((struct fuse_read_in *)((char *)ftick->tk_ms_fiov.base +
                                     sizeof(struct fuse_in_header)))->size)

        FB_AUDIT_CASE_ATTRS(FUSE_RELEASEDIR, 0, 1)

        FB_AUDIT_CASE_NO_OUT(FUSE_FSYNCDIR)

        /* KrakenFS: these were panics; the kernel never sends them. */
        case FUSE_GETLK:
        case FUSE_SETLK:
        case FUSE_SETLKW:
            err = EINVAL;
            break;

        FB_AUDIT_CASE_NO_OUT(FUSE_ACCESS)

        FB_AUDIT_CASE_ATTRS(FUSE_CREATE, fuse_entry_out_sizeof(DATOI(data)) +
                                         fuse_open_out_sizeof(DATOI(data)), 1)

        case FUSE_INTERRUPT:
            /* TBD */
            break;

        case FUSE_BMAP:
            /* TBD */
            break;

        FB_AUDIT_CASE_NO_OUT(FUSE_DESTROY)

        case FUSE_IOCTL:
            err = (blen >= (size_t)fuse_ioctl_out_sizeof(DATOI(data)) &&
                   blen <= (size_t)FUSE_MAX_IOSIZE) ? 0 : EINVAL;
            break;

        case FUSE_POLL:
            /* TBD */
            break;

        case FUSE_NOTIFY_REPLY:
            /* TBD */
            break;

        case FUSE_BATCH_FORGET:
            /* TBD */
            break;

        FB_AUDIT_CASE_NO_OUT(FUSE_FALLOCATE)

        FB_AUDIT_CASE_NO_OUT(FUSE_SETVOLNAME)

        FB_AUDIT_CASE_OUT(FUSE_GETXTIMES, fuse_getxtimes_out)

        FB_AUDIT_CASE_NO_OUT(FUSE_EXCHANGE);

        /* KrakenFS (build 10; build 11: + attributes as above) */
        FB_AUDIT_CASE_ATTRS(FUSE_RENAME2, 0, 3)

        FB_AUDIT_CASE_ATTRS(FUSE_KFS_CLONEFILE, fuse_entry_out_sizeof(DATOI(data)), 1)

        default:
            /* KrakenFS: was a panic. */
            IOLog("krakenfs: opcodes out of sync (%d)\n", opcode);
            err = EINVAL;
            break;
    }

    return err;

#undef FB_AUDIT_CASE_SIZE
#undef FB_AUDIT_CASE_OUT
#undef FB_AUDIT_CASE_NO_OUT
#undef FB_AUDIT_CASE_ATTRS
}

static void
fuse_setup_ihead(struct fuse_in_header *ihead,
                 struct fuse_ticket    *ftick,
                 uint64_t               nid,
                 enum fuse_opcode       op,
                 size_t                 blen,
                 vfs_context_t          context)
{
    ihead->len = (uint32_t)(sizeof(*ihead) + blen);
    ihead->unique = ftick->tk_unique;
    ihead->nodeid = nid;
    ihead->opcode = op;

    if (context) {
        ihead->pid = vfs_context_pid(context);
        ihead->uid = kauth_cred_getuid(vfs_context_ucred(context));
        ihead->gid = kauth_cred_getgid(vfs_context_ucred(context));
    } else {
        /* XXX: could use more thought */
        ihead->pid = proc_selfpid();
        ihead->uid = kauth_getuid();
        ihead->gid = kauth_getgid();
    }
}

static int
fuse_standard_handler(struct fuse_ticket *ftick, uio_t uio)
{
    int err = 0;

    fuse_lck_mtx_lock(ftick->tk_mtx);

    if (ftick->tk_interrupt) {
        struct fuse_ticket *interrupt = ftick->tk_interrupt;

        fuse_internal_interrupt_remove(interrupt);

        /* Release interrupt ticket retained in fuse_internal_interrupt_send */
        ftick->tk_interrupt = NULL;
        fuse_ticket_release(interrupt);
    }

    if (!fticket_answered(ftick)) {
        fticket_set_answered(ftick);

        err = fticket_pull(ftick, uio);
        ftick->tk_aw_errno = err;

        fuse_wakeup(ftick);
    }

    fuse_lck_mtx_unlock(ftick->tk_mtx);

    return err;
}

void
fdisp_make(struct fuse_dispatcher *fdip,
           enum fuse_opcode        op,
           mount_t                 mp,
           uint64_t                nid,
           vfs_context_t           context)
{
    struct fuse_data *data = fuse_get_mpdata(mp);

    if (fdip->tick) {
        fticket_refresh(fdip->tick);
    } else {
        fdip->tick = fuse_ticket_fetch(data);
    }

#ifdef FUSE_TRACE_TICKET
    if (fdip->tick->tk_age == 1) {
        int aw_count = 0;
        int ms_count = 0;

        struct fuse_ticket    *ftick;
        struct fuse_ticket    *x_ftick;

        fuse_lck_mtx_lock(data->ms_mtx);
        STAILQ_FOREACH_SAFE(ftick, &data->ms_head, tk_ms_link, x_ftick) {
            ms_count++;
        }
        fuse_lck_mtx_unlock(data->ms_mtx);

        fuse_lck_mtx_lock(data->aw_mtx);
        TAILQ_FOREACH_SAFE(ftick, &data->aw_head, tk_aw_link, x_ftick) {
            aw_count++;
        }
        fuse_lck_mtx_unlock(data->aw_mtx);

        IOLog("krakenfs: new ticket created op=%d ms_count=%d aw_count=%d\n",
              op, ms_count, aw_count);
    }
#endif

    FUSE_DIMALLOC(&fdip->tick->tk_ms_fiov, fdip->finh,
                  fdip->indata, fdip->iosize);

    fuse_setup_ihead(fdip->finh, fdip->tick, nid, op, fdip->iosize, context);
}

int
fdisp_make_canfail(struct fuse_dispatcher *fdip,
                   enum fuse_opcode        op,
                   mount_t                 mp,
                   uint64_t                nid,
                   vfs_context_t           context)
{
    int failed = 0;
    struct fuse_iov *fiov = NULL;

    struct fuse_data *data = fuse_get_mpdata(mp);

    if (fdip->tick) {
        fticket_refresh(fdip->tick);
    } else {
        fdip->tick = fuse_ticket_fetch(data);
    }

    fiov = &fdip->tick->tk_ms_fiov;

    failed = fiov_adjust_canfail(fiov,
                                 sizeof(struct fuse_in_header) + fdip->iosize);

    if (failed) {
        fticket_set_kill(fdip->tick);
        fuse_ticket_release(fdip->tick);
        fdip->tick = NULL;
        return failed;
    }

    fdip->finh = fiov->base;
    fdip->indata = (char *)(fiov->base) + sizeof(struct fuse_in_header);

    fuse_setup_ihead(fdip->finh, fdip->tick, nid, op, fdip->iosize, context);

    return 0;
}

void
fdisp_make_vp(struct fuse_dispatcher *fdip,
              enum fuse_opcode        op,
              vnode_t                 vp,
              vfs_context_t           context)
{
    return fdisp_make(fdip, op, vnode_mount(vp), VTOI(vp), context);
}

int
fdisp_make_vp_canfail(struct fuse_dispatcher *fdip,
                      enum fuse_opcode        op,
                      vnode_t                 vp,
                      vfs_context_t           context)
{
    return fdisp_make_canfail(fdip, op, vnode_mount(vp), VTOI(vp), context);
}

/* The function returns 0 in case of success and errorcode in case of error */
int
fdisp_wait_answ(struct fuse_dispatcher *fdip)
{
    int err = 0;

    fdip->answ_stat = 0;
    fuse_insert_callback(fdip->tick, &fuse_standard_handler);
    fuse_insert_message(fdip->tick);

    err = fticket_wait_answer(fdip->tick);
    if (err) {
        goto out;
    }

    if (fdip->tick->tk_aw_errno) {
        /* Explicitly EIO-ing */

        err = EIO;
        goto out;
    }

    err = fdip->tick->tk_aw_ohead.error;
    if (err) {
        /* Explicitly setting status */

        fdip->answ_stat = err;
        goto out;
    }

    fdip->answ = fticket_resp(fdip->tick)->base;
    fdip->iosize = fticket_resp(fdip->tick)->len;

    return 0;

out:
    fuse_ticket_release(fdip->tick);

    /* We must not reuse this ticket. */
    fdip->tick = NULL;

    return err;
}

#if M_OSXFUSE_ENABLE_INTERIM_FSNODE_LOCK

static int
fuse_ipc_notify_audit(struct fuse_data *data, int notify, size_t notify_len) {
#define FN_AUDIT_CASE_SIZE(OPCODE, CMP, SIZE)       \
    case OPCODE:                                    \
        err = (notify_len CMP (SIZE)) ? 0 : EINVAL; \
        break;

#define FN_AUDIT_CASE_OUT(OPCODE, NAME) \
    FN_AUDIT_CASE_SIZE(OPCODE, ==, NAME ## _sizeof(DATOI(data)))

#define FN_AUDIT_CASE_NO_OUT(OPCODE) FN_AUDIT_CASE_SIZE(OPCODE, ==, 0)

    int err = 0;

    if (!fuse_abi_is_notify_supported(DTOABI(data), notify)) {
        return EINVAL;
    }

    /*
     * KrakenFS: bound the size of a notification; the payload is copied into
     * a kernel buffer of that size.
     */
    if (notify_len > FUSE_MAX_NOTIFY_SIZE) {
        return EINVAL;
    }

    switch (notify) {
        FN_AUDIT_CASE_OUT(FUSE_NOTIFY_POLL, fuse_notify_poll_wakeup_out)

        FN_AUDIT_CASE_OUT(FUSE_NOTIFY_INVAL_INODE, fuse_notify_inval_inode_out)

        FN_AUDIT_CASE_SIZE(FUSE_NOTIFY_INVAL_ENTRY, >=,
                           fuse_notify_inval_entry_out_sizeof(DATOI(data)))

        FN_AUDIT_CASE_OUT(FUSE_NOTIFY_STORE, fuse_notify_store_out)

        FN_AUDIT_CASE_OUT(FUSE_NOTIFY_RETRIEVE, fuse_notify_retrieve_out)

        FN_AUDIT_CASE_SIZE(FUSE_NOTIFY_DELETE, >=,
                           fuse_notify_delete_out_sizeof(DATOI(data)))

        default:
            /*
             * KrakenFS: was a panic. Reachable with notify == 0 (a message
             * with unique == 0 and error == 0).
             */
            err = EINVAL;
            break;
    }

    return err;

#undef FN_AUDIT_CASE_SIZE
#undef FN_AUDIT_CASE_OUT
#undef FN_AUDIT_CASE_NO_OUT
}

#endif /* M_OSXFUSE_ENABLE_INTERIM_FSNODE_LOCK */

int
fuse_ipc_notify_handler(struct fuse_data *data, int notify, uio_t uio) {
#if M_OSXFUSE_ENABLE_INTERIM_FSNODE_LOCK
    int err = 0;

    struct fuse_iov iov;

    if (fdata_dead_get(data)) {
        /* Ignore notification */
        return 0;
    }

    /*
     * KrakenFS: notifications only make sense for a mounted and initialised
     * file system. Before the mount has completed data->mp is NULL (and
     * fuse_notify_inval_inode() dereferenced it).
     */
    if (!(data->dataflags & FSESS_INITED) ||
        data->mount_state != FM_MOUNTED || data->mp == NULL) {
        return 0;
    }

    if (uio_resid(uio) < 0) {
        return EINVAL;
    }

    err = fuse_ipc_notify_audit(data, notify, (size_t)uio_resid(uio));
    if (err) {
        return err;
    }

    size_t notify_len = (size_t)uio_resid(uio);

    fiov_init(&iov, notify_len);
    /*
     * KrakenFS: fiov_init() leaves iov.len at 0, but the notification
     * handlers bound the embedded name by iov->len; with len == 0 that check
     * underflowed and the name was copied from beyond the payload.
     */
    iov.len = notify_len;
    err = uiomove(iov.base, (int)notify_len, uio);
    if (err) {
        goto out;
    }

    /*
     * KrakenFS (build 11): the daemon changed something by itself; no
     * directory of this mount is known to be complete any more (the lookup
     * path then asks the daemon; the tables die with their vnodes).
     */
    if (notify == FUSE_NOTIFY_INVAL_ENTRY || notify == FUSE_NOTIFY_INVAL_INODE ||
        notify == FUSE_NOTIFY_DELETE) {
        __atomic_store_n(&data->dirs_off, 1, __ATOMIC_SEQ_CST);
    }

    switch (notify) {
        case FUSE_NOTIFY_POLL:
            /* Not implemented */
            break;

        case FUSE_NOTIFY_INVAL_ENTRY:
            err = fuse_notify_inval_entry(data, &iov);
            break;

        case FUSE_NOTIFY_INVAL_INODE:
            err = fuse_notify_inval_inode(data, &iov);
            break;

        case FUSE_NOTIFY_DELETE:
            err = fuse_notify_delete(data, &iov);
            break;

        case FUSE_NOTIFY_STORE:
        case FUSE_NOTIFY_RETRIEVE:
            /* Not implemented */
            break;
    }

out:
    fiov_teardown(&iov);
    return err;
#else /* !M_OSXFUSE_ENABLE_INTERIM_FSNODE_LOCK */
    /*
     * Unsolicited notifications require node locks. Because notifications are
     * sent through the osxfuse device there is no kernel provided node locking
     * mechanism to use as a fallback. Ignore notification.
     */
    (void)data;
    (void)notify;
    (void)uio;
    return 0;
#endif /* M_OSXFUSE_ENABLE_INTERIM_FSNODE_LOCK */
}
