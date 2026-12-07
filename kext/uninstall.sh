#!/bin/bash
#
# uninstall.sh - remove KrakenFS.   RUN AS ROOT:
#
#     sudo ./uninstall.sh
#
# Unmounts nothing by itself: unmount all krakenfs volumes and stop the daemon
# first. Idempotent: safe to run when (parts of) KrakenFS are not installed.
#
set -eu

FSBUNDLE="/Library/Filesystems/krakenfs.fs"
DST_KEXT="$FSBUNDLE/Contents/Extensions/KrakenFS.kext"
PLIST="/Library/LaunchDaemons/com.kraken.krakenfs.load.plist"
BUNDLE_ID="com.kraken.filesystems.krakenfs"

say()  { printf '==> %s\n' "$*"; }
fail() { printf 'error: %s\n' "$*" >&2; exit 1; }

[ "$(id -u)" -eq 0 ] || fail "must be run as root: sudo $0"

if /sbin/mount | grep -q '(krakenfs'; then
    /sbin/mount | grep '(krakenfs' >&2
    fail "krakenfs volumes are mounted; unmount them (and stop the daemon) first"
fi

if /usr/bin/kmutil showloaded --bundle-identifier "$BUNDLE_ID" 2>/dev/null \
        | grep -q "$BUNDLE_ID"; then
    say "unloading $BUNDLE_ID"
    if ! /usr/bin/kmutil unload -b "$BUNDLE_ID"; then
        say "could not unload (a /dev/krakenfsN device is probably still open);"
        say "the kext stays loaded until the next restart"
    fi
else
    say "$BUNDLE_ID is not loaded"
fi

/bin/launchctl bootout system/com.kraken.krakenfs.load 2>/dev/null || true

if [ -e "$PLIST" ]; then
    say "removing $PLIST"
    /bin/rm -f "$PLIST"
else
    say "$PLIST not present"
fi

if [ -e "$FSBUNDLE" ]; then
    say "removing $FSBUNDLE"
    /bin/rm -rf "$FSBUNDLE"
else
    say "$FSBUNDLE not present"
fi

cat <<EOF

KrakenFS files removed.

The kext may still be part of the Auxiliary Kernel Collection until the
collection is rebuilt without it. To do that now (then restart the Mac):
    sudo kmutil clear-staging
    sudo kmutil rebuild
EOF
