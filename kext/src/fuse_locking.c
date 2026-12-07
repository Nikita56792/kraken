/*
 * Copyright (c) 2006-2008 Amit Singh/Google Inc.
 * Copyright (c) 2010 Tuxera Inc.
 * Copyright (c) 2017 Benjamin Fleischer
 * All rights reserved.
 */

/*
 * Portions Copyright (c) 1999-2003 Apple Computer, Inc. All Rights Reserved.
 *
 * This file contains Original Code and/or Modifications of Original Code as
 * defined in and that are subject to the Apple Public Source License Version
 * 2.0 (the 'License'). You may not use this file except in compliance with
 * the License. Please obtain a copy of the License at
 * http://www.opensource.apple.com/apsl/ and read it before using this file.
 *
 * The Original Code and all software distributed under the License are
 * distributed on an 'AS IS' basis, WITHOUT WARRANTY OF ANY KIND, EITHER
 * EXPRESS OR IMPLIED, AND APPLE HEREBY DISCLAIMS ALL SUCH WARRANTIES,
 * INCLUDING WITHOUT LIMITATION, ANY WARRANTIES OF MERCHANTABILITY, FITNESS
 * FOR A PARTICULAR PURPOSE, QUIET ENJOYMENT OR NON-INFRINGEMENT. Please see
 * the License for the specific language governing rights and limitations
 * under the License.
 */

#include "fuse_locking.h"

#include "fuse_ipc.h"
#include "fuse_kludges.h"
#include "fuse_node.h"

#if M_OSXFUSE_ENABLE_TSLOCKING
#  include <sys/ubc.h>
#endif

#include <stdbool.h>

lck_attr_t     *fuse_lock_attr    = NULL;
lck_grp_attr_t *fuse_group_attr   = NULL;
lck_grp_t      *fuse_lock_group   = NULL;
lck_mtx_t      *fuse_device_mutex = NULL;
lck_mtx_t      *fuse_async_wd_mutex = NULL;

#if M_OSXFUSE_ENABLE_TSLOCKING

/*
 * Largely identical to HFS+ locking. Much of the code is from hfs_cnode.c.
 */

/*
 * Lock a fusenode.
 */
__private_extern__
int
fusefs_lock(fusenode_t cp, enum fusefslocktype locktype)
{
    int err = 0;
    void *thread = current_thread();

restart:
    if (locktype == FUSEFS_SHARED_LOCK) {
        lck_rw_lock_shared(cp->nodelock);
        /*
         * KrakenFS (build 12): leave nodelockowner as NULL under shared lock
         * (exclusive unlock always resets it to NULL before dropping the lock).
         * That avoids concurrent stores/cache-line bouncing across shared
         * readers while keeping (nodelockowner == current_thread()) exact for
         * exclusive lock holders.
         */
    } else {
        lck_rw_lock_exclusive(cp->nodelock);
        cp->nodelockowner = thread;
    }

    /*
     * Skip nodes that no longer exist (were deleted).
     */
    if ((locktype != FUSEFS_FORCE_LOCK) && (cp->c_flag & C_NOEXISTS)) {
        fusefs_unlock(cp);
        err = ENOENT;
        goto out;
    }

    if (cp->flag & FN_GETATTR && cp->getattr_thread != thread) {
        /*
         * A kernel thread started by fuse_notify_inval_inode() is refreshing
         * the node's attributes. Wait for it to finish.
         *
         * KrakenFS: the original loop called msleep(PDROP) again after a
         * signal without re-acquiring getattr_lock (unlocking a mutex that
         * is not held -> panic) and spun while a signal was pending. Now:
         *
         * - every sleep has a timeout, so a lost wakeup cannot hang us;
         * - after a non-fatal signal we sleep without PCATCH (no spinning);
         * - a fatal signal makes us give up, unless the caller must get the
         *   lock (FUSEFS_FORCE_LOCK, used to re-acquire a node lock in the
         *   middle of a vnop).
         */
        struct timespec ts = { 0, 100 * 1000 * 1000 }; /* 100 ms */
        int pri = PCATCH;

        fuse_lck_mtx_lock(cp->getattr_lock);
        fusefs_unlock(cp);

        err = msleep(cp->getattr_thread, cp->getattr_lock, PDROP | pri,
                     "fuse_getattr", &ts);
        if (err == EINTR || err == ERESTART) {
            if (locktype != FUSEFS_FORCE_LOCK &&
                fuse_kludge_thread_should_abort()) {
                goto out;
            }
            /* Non-fatal signal: wait a moment without PCATCH, then retry. */
            fuse_lck_mtx_lock(cp->getattr_lock);
            (void)msleep(cp->getattr_thread, cp->getattr_lock, PDROP,
                         "fuse_getattr", &ts);
        }
        err = 0;
        goto restart;
    }

out:
    return err;
}

/*
 * KrakenFS (build 12): strict, immutable, globally transitive total order used
 * identically by fusefs_lockpair() and fusefs_lockfour().
 *
 * 1. Directories (vtype == VDIR) strictly before non-directories (!= VDIR).
 * 2. Tie-break by pointer address ((uintptr_t)a < (uintptr_t)b).
 *
 * Both vtype and the fusenode pointer address are immutable for the entire
 * lifetime of the node, and parent_nodeid is never read without locks, making
 * this order 100% transitive for any subset of 2..4 vnodes and immune to
 * concurrent rename/exchange.
 */
static bool
fusefs_node_before(fusenode_t a, fusenode_t b)
{
    bool a_dir = (a->vtype == VDIR);
    bool b_dir = (b->vtype == VDIR);

    if (a_dir != b_dir) {
        return a_dir; /* directories strictly before non-directories */
    }
    return ((uintptr_t)a < (uintptr_t)b);
}

/*
 * Lock a pair of fusenodes.
 */
__private_extern__
int
fusefs_lockpair(fusenode_t cp1, fusenode_t cp2, enum fusefslocktype locktype)
{
    fusenode_t first, last;
    int error;

    /*
     * If either cnode is NULL or both match, handle without pair ordering.
     */
    if (cp1 == NULL && cp2 == NULL) {
        return 0;
    }
    if (cp1 == NULL) {
        return fusefs_lock(cp2, locktype);
    }
    if (cp2 == NULL || cp1 == cp2) {
        return fusefs_lock(cp1, locktype);
    }

    /*
     * Lock in the global total order fusefs_node_before().
     * Matches fusefs_lockfour() 100% to prevent ABBA deadlocks.
     */
    if (fusefs_node_before(cp1, cp2)) {
        first = cp1;
        last = cp2;
    } else {
        first = cp2;
        last = cp1;
    }

    if ((error = fusefs_lock(first, locktype))) {
        return error;
    }

    if ((error = fusefs_lock(last, locktype))) {
        fusefs_unlock(first);
        return error;
    }

    return 0;
}

/*
 * Acquire up to 4 fusenode locks.
 *   - KrakenFS (build 12): deduplicate NULLs/duplicates and sort by the
 *     immutable global total order fusefs_node_before() (matching
 *     fusefs_lockpair() 100% to prevent ABBA deadlocks).
 *   - all or none of the locks are taken
 *   - only one lock taken per fusenode (dup fusenodes are skipped)
 *   - some of the fusenode pointers may be null
 */
__private_extern__
int
fusefs_lockfour(fusenode_t cp1, fusenode_t cp2, fusenode_t cp3, fusenode_t cp4,
                enum fusefslocktype locktype)
{
    fusenode_t raw[4] = { cp1, cp2, cp3, cp4 };
    fusenode_t list[4];
    int n = 0;
    int i, j;
    int error;

    /* Collect unique non-NULL nodes. */
    for (i = 0; i < 4; ++i) {
        if (raw[i] == NULL) {
            continue;
        }
        bool dup = false;
        for (j = 0; j < n; ++j) {
            if (list[j] == raw[i]) {
                dup = true;
                break;
            }
        }
        if (!dup) {
            list[n++] = raw[i];
        }
    }

    /* Insertion sort by the global total order fusefs_node_before(). */
    for (i = 1; i < n; ++i) {
        fusenode_t key = list[i];
        j = i - 1;
        while (j >= 0 && fusefs_node_before(key, list[j])) {
            list[j + 1] = list[j];
            --j;
        }
        list[j + 1] = key;
    }

    /* Acquire locks in sorted order; unwind on failure. */
    for (i = 0; i < n; ++i) {
        if ((error = fusefs_lock(list[i], locktype))) {
            while (--i >= 0) {
                fusefs_unlock(list[i]);
            }
            return error;
        }
    }

    return 0;
}

/*
 * Unlock a fusenode.
 */
__private_extern__
void
fusefs_unlock(fusenode_t cp)
{
    u_int32_t c_flag = 0;
    vnode_t vp = NULLVP;
#if M_OSXFUSE_RSRC_FORK
    vnode_t rvp = NULLVP;
#endif

    /*
     * KrakenFS (build 12): only an exclusive lock holder may clear deferred
     * c_flag bits or nodelockowner. Shared readers must not write to cp->c_flag
     * or cp->nodelockowner (which could race with another shared reader inside
     * the biglock).
     */
    if (cp->nodelockowner == current_thread()) {
        c_flag = cp->c_flag;
        if (c_flag & (C_NEED_DVNODE_PUT | C_NEED_DATA_SETSIZE
#if M_OSXFUSE_RSRC_FORK
                      | C_NEED_RVNODE_PUT | C_NEED_RSRC_SETSIZE
#endif
            )) {
            cp->c_flag &= ~(C_NEED_DVNODE_PUT | C_NEED_DATA_SETSIZE);
#if M_OSXFUSE_RSRC_FORK
            cp->c_flag &= ~(C_NEED_RVNODE_PUT | C_NEED_RSRC_SETSIZE);
#endif
            if (c_flag & (C_NEED_DVNODE_PUT | C_NEED_DATA_SETSIZE)) {
                vp = cp->vp;
            }
#if M_OSXFUSE_RSRC_FORK
            if (c_flag & (C_NEED_RVNODE_PUT | C_NEED_RSRC_SETSIZE)) {
                rvp = cp->c_rsrc_vp;
            }
#endif
        }
        cp->nodelockowner = NULL;
    }

    fusefs_lck_rw_done(cp->nodelock);

    /* Perform any vnode post processing after fusenode lock is dropped. */
    if (vp) {
        if (c_flag & C_NEED_DATA_SETSIZE) {
            ubc_setsize(vp, 0);
        }
        if (c_flag & C_NEED_DVNODE_PUT) {
            vnode_put(vp);
        }
    }

#if M_OSXFUSE_RSRC_FORK
    if (rvp) {
        if (c_flag & C_NEED_RSRC_SETSIZE) {
            ubc_setsize(rvp, 0);
        }
        if (c_flag & C_NEED_RVNODE_PUT) {
            vnode_put(rvp);
        }
    }
#endif
}

/*
 * Unlock a pair of fusenodes (reverse of fusefs_lockpair() order).
 */
__private_extern__
void
fusefs_unlockpair(fusenode_t cp1, fusenode_t cp2)
{
    if (cp1 == NULL && cp2 == NULL) {
        return;
    }
    if (cp1 == NULL) {
        fusefs_unlock(cp2);
        return;
    }
    if (cp2 == NULL || cp1 == cp2) {
        fusefs_unlock(cp1);
        return;
    }
    if (fusefs_node_before(cp1, cp2)) {
        fusefs_unlock(cp2);
        fusefs_unlock(cp1);
    } else {
        fusefs_unlock(cp1);
        fusefs_unlock(cp2);
    }
}

/*
 * Unlock a group of fusenodes (reverse of fusefs_lockfour() order).
 */
__private_extern__
void
fusefs_unlockfour(fusenode_t cp1, fusenode_t cp2,
                  fusenode_t cp3, fusenode_t cp4)
{
    fusenode_t raw[4] = { cp1, cp2, cp3, cp4 };
    fusenode_t list[4];
    int n = 0;
    int i, j;

    for (i = 0; i < 4; ++i) {
        if (raw[i] == NULL) {
            continue;
        }
        bool dup = false;
        for (j = 0; j < n; ++j) {
            if (list[j] == raw[i]) {
                dup = true;
                break;
            }
        }
        if (!dup) {
            list[n++] = raw[i];
        }
    }

    for (i = 1; i < n; ++i) {
        fusenode_t key = list[i];
        j = i - 1;
        while (j >= 0 && fusefs_node_before(key, list[j])) {
            list[j + 1] = list[j];
            --j;
        }
        list[j + 1] = key;
    }

    for (i = n - 1; i >= 0; --i) {
        fusefs_unlock(list[i]);
    }
}

/*
 * Protect a fusenode against truncation.
 *
 * Used mainly by read/write since they don't hold the fusenode lock across
 * calls to the cluster layer.
 *
 * The process doing a truncation must take the lock exclusive. The read/write
 * processes can take it non-exclusive.
 */
__private_extern__
void
fusefs_lock_truncate(fusenode_t cp, lck_rw_type_t lck_rw_type)
{
    if (cp->nodelockowner == current_thread()) {
        panic("krakenfs: fusefs_lock_truncate: cnode %p locked!", cp);
    }

    lck_rw_lock(cp->truncatelock, lck_rw_type);
}

__private_extern__
void
fusefs_unlock_truncate(fusenode_t cp)
{
    fusefs_lck_rw_done(cp->truncatelock);
}

#endif

#include <IOKit/IOLocks.h>

__private_extern__
void
fusefs_lck_rw_done(lck_rw_t *lock)
{
    IORWLockUnlock((IORWLock *)lock);
}

#if M_OSXFUSE_ENABLE_INTERIM_FSNODE_LOCK

/* Recursive lock used to lock the vfs functions awaiting more fine-grained
 * locking. Code was taken from IOLocks.cpp to imitate how an IORecursiveLock
 * behaves. */

struct _fusefs_recursive_lock {
    lck_mtx_t *mutex;
    lck_grp_t *group;
    thread_t thread;
    UInt32 count;
    UInt32 maxcount;
};

static fusefs_recursive_lock* fusefs_recursive_lock_alloc_internal(
        lck_grp_t *lock_group, UInt32 maxcount)
{
    struct _fusefs_recursive_lock *lock;

    if (lock_group == NULL)
        return 0;

    lock = (struct _fusefs_recursive_lock*) FUSE_OSMalloc(
        sizeof(struct _fusefs_recursive_lock), fuse_malloc_tag);
    if (!lock)
        return NULL;

    lock->mutex = lck_mtx_alloc_init(lock_group, LCK_ATTR_NULL);
    if (lock->mutex) {
        lock->group = lock_group;
        lock->thread = 0;
        lock->count = 0;
        lock->maxcount = maxcount;
    } else {
        FUSE_OSFree(lock, sizeof(struct _fusefs_recursive_lock),
            fuse_malloc_tag);
        lock = 0;
    }

    return (fusefs_recursive_lock*) lock;
}


fusefs_recursive_lock* fusefs_recursive_lock_alloc(void)
{
    return fusefs_recursive_lock_alloc_internal(fuse_lock_group, 0);
}

fusefs_recursive_lock* fusefs_recursive_lock_alloc_with_maxcount(UInt32 maxcount)
{
    return fusefs_recursive_lock_alloc_internal(fuse_lock_group, maxcount);
}

void fusefs_recursive_lock_free(fusefs_recursive_lock *lock)
{
    lck_mtx_free(lock->mutex, lock->group);
    FUSE_OSFree(lock, sizeof(fusefs_recursive_lock), fuse_malloc_tag);
}

/* Currently not exported in header as we don't use it anywhere. */
#if 0
lck_mtx_t* fusefs_recursive_lock_get_mach_lock(fusefs_recursive_lock *lock)
{
    return lock->mutex;
}
#endif

void fusefs_recursive_lock_lock(fusefs_recursive_lock *lock)
{
    if (lock->thread == current_thread()) {
        if (lock->maxcount > 0 && lock->count >= lock->maxcount) {
            panic("krakenfs: Attempted to lock max-locked recursive lock.");
        }
        lock->count++;
    } else {
        lck_mtx_lock(lock->mutex);
        assert(lock->thread == 0);
        assert(lock->count == 0);
        lock->thread = current_thread();
        lock->count = 1;
    }
}

/* Currently not exported in header as we don't use it anywhere. */
/* Can't find lck_mtx_try_lock in headers, so this function can't compile. */
#if 0
bool fusefs_recursive_lock_try_lock(fusefs_recursive_lock *lock)
{
    if (lock->thread == current_thread()) {
        if (lock->maxcount > 0 && lock->count >= lock->maxcount) {
            return false;
        }
        lock->count++;
        return true;
    } else {
        if (lck_mtx_try_lock(lock->mutex)) {
            assert(lock->thread == 0);
            assert(lock->count == 0);
            lock->thread = current_thread();
            lock->count = 1;
            return true;
	    }
    }
    return false;
}
#endif

void fusefs_recursive_lock_unlock(fusefs_recursive_lock *lock)
{
    assert(lock->thread == current_thread());

    if(lock->count == 0)
        panic("krakenfs: Attempted to unlock non-locked recursive lock.");

    if (0 == (--lock->count)) {
        lock->thread = 0;
        lck_mtx_unlock(lock->mutex);
    }
}

bool fusefs_recursive_lock_have_lock(fusefs_recursive_lock *lock)
{
    return lock->thread == current_thread();
}

/* Currently not exported in header as we don't use it anywhere. */
#if 0
int fusefs_recursive_lock_sleep(fusefs_recursive_lock *lock,
        void *event, UInt32 interType)
{
    UInt32 count = lock->count;
    int res;

    assert(lock->thread == current_thread());

    lock->count = 0;
    lock->thread = 0;
    res = lck_mtx_sleep(lock->mutex, LCK_SLEEP_DEFAULT, (event_t) event,
        (wait_interrupt_t) interType);

    // Must re-establish the recursive lock no matter why we woke up
    // otherwise we would potentially leave the return path corrupted.
    assert(lock->thread == 0);
    assert(lock->count == 0);
    lock->thread = current_thread();
    lock->count = count;
    return res;
}
#endif

/* Currently not exported in header as we don't use it anywhere. */
/* __OSAbsoluteTime is KERNEL_PRIVATE, so this function can't compile. */
#if 0
int fusefs_recursive_lock_sleep_deadline(fusefs_recursive_lock *lock,
        void *event, AbsoluteTime deadline, UInt32 interType)
{
    UInt32 count = lock->count;
    int res;

    assert(lock->thread == current_thread());

    lock->count = 0;
    lock->thread = 0;
    res = lck_mtx_sleep_deadline(lock->mutex, LCK_SLEEP_DEFAULT,
        (event_t) event, (wait_interrupt_t) interType,
        __OSAbsoluteTime(deadline));

    // Must re-establish the recursive lock no matter why we woke up
    // otherwise we would potentially leave the return path corrupted.
    assert(lock->thread == 0);
    assert(lock->count == 0);
    lock->thread = current_thread();
    lock->count = count;
    return res;
}
#endif

/* Currently not exported in header as we don't use it anywhere. */
#if 0
void fusefs_recursive_lock_wakeup(__unused fusefs_recursive_lock *lock,
        void *event, bool oneThread)
{
    thread_wakeup_prim((event_t) event, oneThread, THREAD_AWAKENED);
}
#endif

#if M_OSXFUSE_ENABLE_LOCK_LOGGING
lck_mtx_t *fuse_log_lock = NULL;
#endif /* M_OSXFUSE_ENABLE_LOCK_LOGGING */

#if M_OSXFUSE_ENABLE_HUGE_LOCK
fusefs_recursive_lock *fuse_huge_lock = NULL;
#endif /* M_OSXFUSE_ENABLE_HUGE_LOCK */

#endif /* M_OSXFUSE_ENABLE_INTERIM_FSNODE_LOCK */
