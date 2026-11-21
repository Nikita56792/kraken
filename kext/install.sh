#!/bin/bash
#
# install.sh - install KrakenFS.kext and mount_krakenfs.   RUN AS ROOT:
#
#     sudo ./install.sh
#
# Layout (the one osxfuse 3.x used, see README.md for the rationale):
#
#   /Library/Filesystems/krakenfs.fs/
#       Contents/Extensions/KrakenFS.kext            kernel extension
#       Contents/Resources/mount_krakenfs            mount helper, setuid root
#   /Library/LaunchDaemons/com.kraken.krakenfs.load.plist
#       loads the kext at boot ("kmutil load -p ..."), effective after reboot
#       (skip with: sudo KRAKENFS_NO_BOOT_LOAD=1 ./install.sh)
#
# The first "kmutil load" of a new (or rebuilt) kext does not load it: macOS
# asks for approval in System Settings -> Privacy & Security and rebuilds the
# Auxiliary Kernel Collection; the kext becomes available after a restart.
#
# Idempotent: running it again replaces the installed files.
#
set -eu

HERE="$(cd "$(dirname "$0")" && pwd)"
SRC_KEXT="$HERE/build/KrakenFS.kext"
SRC_HELPER="$HERE/build/mount_krakenfs"

FSBUNDLE="/Library/Filesystems/krakenfs.fs"
DST_KEXT="$FSBUNDLE/Contents/Extensions/KrakenFS.kext"
DST_HELPER="$FSBUNDLE/Contents/Resources/mount_krakenfs"
PLIST="/Library/LaunchDaemons/com.kraken.krakenfs.load.plist"
BUNDLE_ID="com.kraken.filesystems.krakenfs"

say()  { printf '==> %s\n' "$*"; }
fail() { printf 'error: %s\n' "$*" >&2; exit 1; }

[ "$(id -u)" -eq 0 ] || fail "must be run as root: sudo $0"
[ -d "$SRC_KEXT" ]   || fail "$SRC_KEXT not found - run ./build.sh first"
[ -f "$SRC_HELPER" ] || fail "$SRC_HELPER not found - run ./build.sh first"

# Refuse to replace a kext that is in use.
if /usr/bin/kmutil showloaded --bundle-identifier "$BUNDLE_ID" 2>/dev/null \
        | grep -q "$BUNDLE_ID"; then
    if /sbin/mount | grep -q '(krakenfs'; then
        fail "a krakenfs volume is mounted; unmount it (and stop the daemon) first"
    fi
    say "an older KrakenFS kext is loaded; it keeps running until it is unloaded or the Mac restarts"
fi

say "verifying the build"
/usr/bin/codesign --verify --strict "$SRC_KEXT" || fail "kext signature is invalid"
/usr/bin/plutil -lint "$SRC_KEXT/Contents/Info.plist" >/dev/null
# file(1), not lipo: /usr/bin/lipo is a developer-tools shim that fails under the Installer.
/usr/bin/file -b "$SRC_KEXT/Contents/MacOS/KrakenFS" | /usr/bin/grep -q 'arm64e' \
    || fail "kext is not arm64e ($(/usr/bin/file -b "$SRC_KEXT/Contents/MacOS/KrakenFS"))"

say "installing $FSBUNDLE"
/bin/mkdir -p "$FSBUNDLE/Contents/Extensions" "$FSBUNDLE/Contents/Resources"
/bin/rm -rf "$DST_KEXT"
/usr/bin/ditto --noextattr --noqtn "$SRC_KEXT" "$DST_KEXT"   # no quarantine/provenance xattrs
/usr/bin/install -m 0755 "$SRC_HELPER" "$DST_HELPER"

cat > "$FSBUNDLE/Contents/Info.plist" <<'EOF'
<?xml version="1.0" encoding="UTF-8"?>
<!DOCTYPE plist PUBLIC "-//Apple//DTD PLIST 1.0//EN" "http://www.apple.com/DTDs/PropertyList-1.0.dtd">
<plist version="1.0">
<dict>
	<key>CFBundleIdentifier</key>
	<string>com.kraken.filesystems.krakenfs.fs</string>
	<key>CFBundleName</key>
	<string>KrakenFS</string>
	<key>CFBundlePackageType</key>
	<string>fs  </string>
	<key>CFBundleVersion</key>
	<string>1.0.0</string>
</dict>
</plist>
EOF

# Ownership and permissions: kexts must be root:wheel, not group/world
# writable; the helper is setuid root like mount_osxfuse.
/usr/sbin/chown -R root:wheel "$FSBUNDLE"
/bin/chmod -R go-w "$FSBUNDLE"
/bin/chmod 4755 "$DST_HELPER"

if [ "${KRAKENFS_NO_BOOT_LOAD:-0}" = "1" ]; then
    say "KRAKENFS_NO_BOOT_LOAD=1: not installing $PLIST"
    /bin/rm -f "$PLIST"
else
say "installing $PLIST (loads the kext at boot)"
cat > "$PLIST" <<EOF
<?xml version="1.0" encoding="UTF-8"?>
<!DOCTYPE plist PUBLIC "-//Apple//DTD PLIST 1.0//EN" "http://www.apple.com/DTDs/PropertyList-1.0.dtd">
<plist version="1.0">
<dict>
	<key>Label</key>
	<string>com.kraken.krakenfs.load</string>
	<key>ProgramArguments</key>
	<array>
		<string>/usr/bin/kmutil</string>
		<string>load</string>
		<string>-p</string>
		<string>$DST_KEXT</string>
	</array>
	<key>RunAtLoad</key>
	<true/>
	<key>LaunchOnlyOnce</key>
	<true/>
</dict>
</plist>
EOF
/usr/sbin/chown root:wheel "$PLIST"
/bin/chmod 0644 "$PLIST"
fi

say "requesting kext load: kmutil load -p $DST_KEXT"
set +e
/usr/bin/kmutil load -p "$DST_KEXT"
rc=$?
set -e

cat <<EOF

KrakenFS installed.

kmutil exit status: $rc
(a non-zero status is expected on the first install: the kext has to be
approved and the Auxiliary Kernel Collection rebuilt first)

Next steps:
  1. Open System Settings -> Privacy & Security. Near the bottom, allow the
     system software from "KrakenFS" / "$BUNDLE_ID" (ad-hoc signed, allowed
     because kext signing is disabled in your SIP configuration).
     If macOS asks to rebuild/restart, confirm.
  2. Restart the Mac.
  3. After the restart, verify:
       kmutil showloaded --collection aux | grep krakenfs
       ls /dev/krakenfs*
       sysctl vfs.generic.krakenfs
     If it is in the collection but not loaded yet:
       sudo kmutil load -b $BUNDLE_ID
  4. If the Mac does not boot (kernel panic): see README.md, "Recovery".
EOF
