/*
 * Copyright (c) 2006-2008 Amit Singh/Google Inc.
 * Copyright (c) 2012 Tuxera Inc.
 * Copyright (c) 2015-2018 Benjamin Fleischer
 * All rights reserved.
 *
 * KrakenFS port (2026): rewritten to use public KPIs only.
 */

#include "fuse_kludges.h"

#include <sys/proc.h>
#include <sys/signal.h>
#include <sys/vnode.h>

__private_extern__
bool
fuse_kludge_thread_should_abort(void)
{
    /* vfs_context_current()/vfs_context_proc() are public BSD KPIs. */
    proc_t p = vfs_context_proc(vfs_context_current());

    if (p == NULL) {
        return false;
    }

    if (proc_exiting(p)) {
        return true;
    }

    return proc_issignal(proc_pid(p), sigmask(SIGKILL)) != 0;
}
