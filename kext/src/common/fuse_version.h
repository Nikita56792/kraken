/*
 * Copyright (c) 2006-2008 Amit Singh/Google Inc.
 * Copyright (c) 2010 Tuxera Inc.
 * Copyright (c) 2011-2018 Benjamin Fleischer
 * All rights reserved.
 */

#ifndef _FUSE_VERSION_H_
#define _FUSE_VERSION_H_

#include "fuse_preprocessor.h"

/* File system name */

/*
 * KrakenFS: renamed so that it can coexist with macFUSE / osxfuse.
 *   file system type name   krakenfs
 *   device nodes            /dev/krakenfs0 ... /dev/krakenfs63
 *   sysctl subtree          vfs.generic.krakenfs.*
 *   bundle identifier       com.kraken.filesystems.krakenfs
 */
#define OSXFUSE_NAME_LITERAL                krakenfs
#define OSXFUSE_DISPLAY_NAME_LITERAL        KrakenFS

#define OSXFUSE_NAME                        FUSE_PP_STRINGIFY(OSXFUSE_NAME_LITERAL)
#define OSXFUSE_DISPLAY_NAME                FUSE_PP_STRINGIFY(OSXFUSE_DISPLAY_NAME_LITERAL)

/* Identifier */

#define OSXFUSE_IDENTIFIER_LITERAL          com.kraken
#define OSXFUSE_BUNDLE_IDENTIFIER_LITERAL   OSXFUSE_IDENTIFIER_LITERAL.filesystems.OSXFUSE_NAME_LITERAL

#define OSXFUSE_IDENTIFIER                  FUSE_PP_STRINGIFY(OSXFUSE_IDENTIFIER_LITERAL)
#define OSXFUSE_BUNDLE_IDENTIFIER           FUSE_PP_STRINGIFY(OSXFUSE_BUNDLE_IDENTIFIER_LITERAL)

/* Version */

/* 1.0.0 = osxfuse 3.8.3 kernel extension ported to arm64e / macOS 27 (KrakenFS build 12) */
#define OSXFUSE_VERSION_LITERAL             1.0.0
#ifdef KRAKENFS_BUILD_TIMESTAMP
    #define OSXFUSE_TIMESTAMP               KRAKENFS_BUILD_TIMESTAMP
#else
    #define OSXFUSE_TIMESTAMP               "unknown build time"
#endif

#define OSXFUSE_VERSION                     FUSE_PP_STRINGIFY(OSXFUSE_VERSION_LITERAL)

/* File system type */

#define OSXFUSE_TYPE_NAME_PREFIX            OSXFUSE_NAME "_"

/* Volume name */

#define OSXFUSE_VOLNAME_FORMAT              OSXFUSE_DISPLAY_NAME " Volume %d"
#define OSXFUSE_VOLNAME_DAEMON_FORMAT       OSXFUSE_DISPLAY_NAME " Volume %d (%s)"

#endif /* _FUSE_VERSION_H_ */
