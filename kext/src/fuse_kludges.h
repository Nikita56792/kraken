/*
 * Copyright (c) 2006-2008 Amit Singh/Google Inc.
 * Copyright (c) 2012 Tuxera Inc.
 * Copyright (c) 2012-2018 Benjamin Fleischer
 * All rights reserved.
 *
 * KrakenFS port (2026): the original "shop of horrors" accessed private
 * kernel structures (struct vnode, struct thread) at hard-coded offsets.
 * All of that has been removed; only public KPIs are used now.
 * See CHANGES.md for details.
 */

#ifndef _FUSE_KLUDGES_H_
#define _FUSE_KLUDGES_H_

#include "fuse.h"

#include <stdbool.h>

#if M_OSXFUSE_ENABLE_DSELECT

/*
 * struct selinfo is KERNEL_PRIVATE, so kernel extensions have to provide
 * opaque storage for it. selrecord()/selwakeup()/selthreadclear() are public
 * KPIs that operate on it.
 *
 *     sizeof(struct selinfo)
 *
 *     10.11                            64
 *     xnu-12377 (macOS 26), arm64     <= 64 (WQ_OPAQUE_SIZE + klist + flags)
 *
 * The original code used a 64 byte, 1-byte-aligned buffer. The embedded
 * waitq contains a lock that is manipulated with atomic instructions, which
 * fault on misaligned addresses on arm64. We therefore use a generously sized
 * (256 byte), 16-byte-aligned, zero-initialised buffer. Over-sizing is
 * harmless: the kernel never touches more than sizeof(struct selinfo) bytes.
 */
struct fuse_kludge_selinfo {
    uint64_t dummy[32];
} __attribute__((aligned(16)));

#endif /* M_OSXFUSE_ENABLE_DSELECT */

/*
 * Returns true if the current thread is being torn down (the process is
 * exiting or has a pending SIGKILL). Implemented with the public KPIs
 * proc_exiting() and proc_issignal() instead of reading thread_t->sched_flags
 * at a hard-coded offset.
 */
bool fuse_kludge_thread_should_abort(void);

#endif /* _FUSE_KLUDGES_H_ */
