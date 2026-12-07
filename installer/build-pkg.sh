#!/bin/sh
# Builds dist/Kraken-<version>.pkg: a standard macOS installer (Installer.app, double-click) that
# puts Kraken.app (with kraken + kraken-nfs inside) into /Applications and runs
# installer/scripts/postinstall, which creates or updates Kraken Disk for the logged-in user.
#
#   installer/build-pkg.sh             # release builds of core, nfs and the app, then the package
#   installer/build-pkg.sh --no-build  # package the binaries already in core/ and nfs/target/release
#
# Needs only the Command Line Tools (cargo, swiftc, pkgbuild, productbuild). The package is not
# signed with a Developer ID: it installs by double-click on the Mac that built it; copied to
# another Mac it has to be opened with right-click → Open.
set -eu
ROOT=$(cd "$(dirname "$0")/.." && pwd)
HERE="$ROOT/installer"
OUT="$ROOT/dist"
# Stage on local APFS temp storage rather than under $OUT: when the repo itself lives on a
# KrakenFS/FUSE volume, pkgbuild's .TemporaryItems BOM creation fails on that volume.
WORK="$(mktemp -d "${TMPDIR:-/tmp}/kraken-pkg-work.XXXXXX")"
trap 'rm -rf "$WORK"' EXIT
BUILD=1
for a in "$@"; do
    case "$a" in
        --no-build) BUILD=0 ;;
        *) echo "unknown flag: $a" >&2; exit 2 ;;
    esac
done

VERSION=$(sed -n 's/^version = "\(.*\)"/\1/p' "$ROOT/core/Cargo.toml" | head -1)
PKG_VERSION="$VERSION.$(date +%Y%m%d%H%M)"

if [ $BUILD = 1 ]; then
    echo "== building kraken and kraken-nfs (release)"
    (cd "$ROOT/core" && cargo build --release)
    (cd "$ROOT/nfs" && cargo build --release)
    echo "== building the KrakenFS kernel extension"
    "$ROOT/kext/build.sh" >/dev/null
    echo "== building Kraken.app"
    "$ROOT/app/build.sh" --bundle-cli
else
    for f in "$ROOT/core/target/release/kraken" "$ROOT/nfs/target/release/kraken-nfs" \
             "$ROOT/kext/build/KrakenFS.kext/Contents/MacOS/KrakenFS" "$ROOT/kext/build/mount_krakenfs" \
             "$ROOT/app/Kraken.app/Contents/MacOS/Kraken"; do
        [ -e "$f" ] || { echo "missing prebuilt artifact (--no-build): $f" >&2; exit 1; }
    done
fi

echo "== staging"
rm -rf "$WORK"
mkdir -p "$WORK/root" "$WORK/scripts"
ditto "$ROOT/app/Kraken.app" "$WORK/root/Kraken.app"
if [ $BUILD = 0 ]; then
    cp "$ROOT/core/target/release/kraken" "$ROOT/nfs/target/release/kraken-nfs" "$WORK/root/Kraken.app/Contents/Resources/"
fi
install -m 755 "$HERE/uninstall.sh" "$WORK/root/Kraken.app/Contents/Resources/uninstall.sh"
# KrakenFS (kernel mode): the kext, its setuid mount helper and install/uninstall scripts, in the
# layout kext/install.sh expects; postinstall runs it when the Mac allows ad-hoc kexts.
KFS="$WORK/root/Kraken.app/Contents/Resources/krakenfs"
mkdir -p "$KFS/build"
ditto --noextattr --noqtn "$ROOT/kext/build/KrakenFS.kext" "$KFS/build/KrakenFS.kext"
install -m 755 "$ROOT/kext/build/mount_krakenfs" "$KFS/build/mount_krakenfs"
install -m 755 "$ROOT/kext/install.sh" "$ROOT/kext/uninstall.sh" "$KFS/"
# Resources changed after app/build.sh signed the bundle: seal it again (ad-hoc).
codesign --force --sign - --timestamp=none "$WORK/root/Kraken.app"
codesign --verify --strict "$WORK/root/Kraken.app"
install -m 755 "$HERE/scripts/preinstall" "$HERE/scripts/postinstall" "$WORK/scripts/"
for s in "$WORK/scripts/preinstall" "$WORK/scripts/postinstall" "$WORK/root/Kraken.app/Contents/Resources/uninstall.sh" "$KFS/install.sh" "$KFS/uninstall.sh"; do
    sh -n "$s"
done

# Always install to /Applications: a relocatable bundle would make Installer "update" any other
# copy with the same bundle id (e.g. the development build in app/) instead.
pkgbuild --analyze --root "$WORK/root" "$WORK/component.plist" >/dev/null
plutil -replace 0.BundleIsRelocatable -bool NO "$WORK/component.plist"
plutil -replace 0.BundleIsVersionChecked -bool YES "$WORK/component.plist"
plutil -replace 0.BundleOverwriteAction -string upgrade "$WORK/component.plist"

echo "== pkgbuild $PKG_VERSION"
# pkgbuild prints "write: Permission denied" for the system-protected com.apple.provenance xattr it
# cannot copy into its scratch area; the payload is complete (checked: expands with a valid
# signature), so that line alone is filtered out.
if ! pkgbuild --root "$WORK/root" \
    --component-plist "$WORK/component.plist" \
    --scripts "$WORK/scripts" \
    --identifier com.kraken.pkg \
    --version "$PKG_VERSION" \
    --install-location /Applications \
    "$WORK/Kraken-component.pkg" > "$WORK/pkgbuild.log" 2>&1; then
    cat "$WORK/pkgbuild.log" >&2; exit 1
fi
grep -v -e '^write: Permission denied$' -e '^pkgbuild: ' "$WORK/pkgbuild.log" >&2 || true

sed "s/__VERSION__/$PKG_VERSION/" "$HERE/distribution.xml" > "$WORK/distribution.xml"
PKG="$OUT/Kraken-$VERSION.pkg"
PKG_TMP="$WORK/Kraken-$VERSION.pkg"
echo "== productbuild"
productbuild --distribution "$WORK/distribution.xml" \
    --resources "$HERE/resources" \
    --package-path "$WORK" \
    "$PKG_TMP" >/dev/null

# The app as Installer will lay it down must still carry a valid signature.
rm -rf "$WORK/expanded"
pkgutil --expand-full "$PKG_TMP" "$WORK/expanded" >/dev/null
codesign --verify --strict --deep "$WORK/expanded/Kraken-component.pkg/Payload/Kraken.app"
rm -rf "$WORK/expanded"

mkdir -p "$OUT"
cp "$PKG_TMP" "$PKG"

# Staging copies must not stay registered with LaunchServices: each would offer the app's Finder
# service ("Kraken: Create Link") a second time. Same for the dev build in app/.
LSREGISTER=/System/Library/Frameworks/CoreServices.framework/Frameworks/LaunchServices.framework/Support/lsregister
for a in "$WORK/root/Kraken.app" "$ROOT/app/Kraken.app"; do "$LSREGISTER" -u "$a" >/dev/null 2>&1 || true; done
rm -rf "$WORK" "$OUT/work"

echo "built $PKG ($(du -h "$PKG" | cut -f1 | tr -d ' '), version $PKG_VERSION)"
echo "install: open \"$PKG\""
