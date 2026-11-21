#!/bin/bash
#
# build.sh - build KrakenFS.kext (arm64e) and mount_krakenfs.
#
# Usage: ./build.sh [clean]
#
# Produces:
#   build/KrakenFS.kext          ad-hoc signed kernel extension (arm64e only)
#   build/mount_krakenfs         mount helper (arm64, ad-hoc signed)
#
# This script only builds. It never loads or installs anything.
#
set -euo pipefail

cd "$(dirname "$0")"
ROOT="$(pwd)"
BUILD="$ROOT/build"
OBJ="$BUILD/obj"

if [[ "${1:-}" == "clean" ]]; then
    rm -rf "$BUILD"
    echo "cleaned"
    exit 0
fi

# Prefer the full Xcode toolchain if present (identical clang to the CLT one).
if [[ -d /Applications/Xcode.app/Contents/Developer ]]; then
    export DEVELOPER_DIR=/Applications/Xcode.app/Contents/Developer
fi

SDK="$(xcrun --sdk macosx --show-sdk-path)"
CC="$(xcrun --sdk macosx -f clang)"
KFW="$SDK/System/Library/Frameworks/Kernel.framework"

BUNDLE_ID="com.kraken.filesystems.krakenfs"
EXEC_NAME="KrakenFS"
VERSION="1.0.0"
KPI_VERSION="25.0.0"     # >= OSBundleCompatibleVersion of every KPI, <= running kernel (same as macFUSE 5.4)
TIMESTAMP="$(date -u '+%Y-%m-%d %H:%M:%S UTC')"

if [[ ! -d "$KFW/Headers" ]]; then
    echo "error: Kernel.framework headers not found in $SDK" >&2
    exit 1
fi
if [[ ! -f "$SDK/usr/lib/libkmod.a" ]]; then
    echo "error: $SDK/usr/lib/libkmod.a not found" >&2
    exit 1
fi

rm -rf "$BUILD"
mkdir -p "$OBJ"

# ---------------------------------------------------------------------------
# Kernel extension
# ---------------------------------------------------------------------------

# Same code generation settings Xcode uses for the "Kernel Extension" product
# type (KernelExtension.xcspec): -mkernel, -fno-builtin, -fno-common,
# -nostdinc, KERNEL KERNEL_PRIVATE DRIVER_PRIVATE APPLE NeXT.
KCFLAGS=(
    -arch arm64e
    -target arm64e-apple-macos27.0
    -isysroot "$SDK"
    -mkernel
    -nostdinc
    -std=gnu11
    -fno-builtin
    -fno-common
    -fstrict-aliasing
    -fno-stack-protector
    -Os -g
    -DKERNEL -DKERNEL_PRIVATE -DDRIVER_PRIVATE -DAPPLE -DNeXT
    -DOSXFUSE_ENABLE_MACFUSE_MODE=0
    "-DKRAKENFS_BUILD_TIMESTAMP=\"$TIMESTAMP\""
    -I"$ROOT/src"
    -I"$ROOT/src/common"
    # Kernel.framework headers are system headers: -isystem keeps warnings
    # that originate inside the SDK (e.g. deprecated networking types
    # reachable from sys/systm.h at a macOS 27 deployment target) from being
    # reported, while uses of deprecated KPIs in our code are still flagged.
    -isystem "$KFW/PrivateHeaders"
    -isystem "$KFW/Headers"
    -Wall -Wextra -Werror
    # -mkernel turns on -Wsign-conversion in recent Apple clang. The osxfuse
    # code base relies on implicit signed/unsigned conversions in hundreds of
    # places (flags words, sizes that are range-checked elsewhere); rewriting
    # them all would be a large, risky change to mature code. Narrowing
    # conversions that can lose bits (-Wshorten-64-to-32,
    # -Wimplicit-int-conversion) stay enabled and are fixed.
    -Wno-sign-conversion
    -Wno-unused-parameter
    -Wno-missing-field-initializers
    -Wno-sign-compare
    -Wshorten-64-to-32
    -Wno-four-char-constants
)

SOURCES=(
    fuse_biglock_vnops.c
    fuse_device.c
    fuse_file.c
    fuse_internal.c
    fuse_ipc.c
    fuse_kludges.c
    fuse_knote.c
    fuse_locking.c
    fuse_main.c
    fuse_node.c
    fuse_nodehash.c
    fuse_notify.c
    fuse_sysctl.c
    fuse_vfsops.c
    fuse_vnops.c
)

OBJS=()
for src in "${SOURCES[@]}"; do
    o="$OBJ/${src%.c}.o"
    echo "CC   $src"
    "$CC" "${KCFLAGS[@]}" -c "$ROOT/src/$src" -o "$o"
    OBJS+=("$o")
done

# kmod_info (what Xcode generates as <product>_info.c)
cat > "$OBJ/${EXEC_NAME}_info.c" <<EOF
#include <mach/mach_types.h>

extern kern_return_t _start(kmod_info_t *ki, void *data);
extern kern_return_t _stop(kmod_info_t *ki, void *data);
__private_extern__ kern_return_t fuse_start(kmod_info_t *ki, void *data);
__private_extern__ kern_return_t fuse_stop(kmod_info_t *ki, void *data);

__attribute__((visibility("default"))) KMOD_EXPLICIT_DECL($BUNDLE_ID, "$VERSION", _start, _stop)
__private_extern__ kmod_start_func_t *_realmain = fuse_start;
__private_extern__ kmod_stop_func_t *_antimain = fuse_stop;
__private_extern__ int _kext_apple_cc = __APPLE_CC__ ;
EOF
echo "CC   ${EXEC_NAME}_info.c"
"$CC" "${KCFLAGS[@]}" -Wno-missing-variable-declarations -c "$OBJ/${EXEC_NAME}_info.c" -o "$OBJ/${EXEC_NAME}_info.o"

KEXT="$BUILD/$EXEC_NAME.kext"
mkdir -p "$KEXT/Contents/MacOS"

echo "LD   $EXEC_NAME"
"$CC" -arch arm64e -target arm64e-apple-macos27.0 -isysroot "$SDK" \
    -mkernel -nostdlib \
    -L"$SDK/usr/lib" \
    -Xlinker -kext \
    -Xlinker -export_dynamic \
    -Xlinker -no_deduplicate \
    -Xlinker -exported_symbol -Xlinker _kmod_info \
    "${OBJS[@]}" "$OBJ/${EXEC_NAME}_info.o" \
    -lkmod -lcc_kext \
    -o "$KEXT/Contents/MacOS/$EXEC_NAME"

# Info.plist
sed -e "s/@BUNDLE_ID@/$BUNDLE_ID/g" \
    -e "s/@EXEC_NAME@/$EXEC_NAME/g" \
    -e "s/@VERSION@/$VERSION/g" \
    -e "s/@KPI_VERSION@/$KPI_VERSION/g" \
    "$ROOT/src/Info.plist.in" > "$KEXT/Contents/Info.plist"
plutil -lint "$KEXT/Contents/Info.plist" >/dev/null

# Keep the unstripped binary for symbolication; the kext itself keeps its
# symbol table as well (kmutil needs it to link).
cp "$KEXT/Contents/MacOS/$EXEC_NAME" "$BUILD/$EXEC_NAME.unstripped"

echo "SIGN $EXEC_NAME.kext (ad-hoc)"
codesign --force --sign - --timestamp=none "$KEXT"

# ---------------------------------------------------------------------------
# Mount helper
# ---------------------------------------------------------------------------

echo "CC   mount_krakenfs"
"$CC" -arch arm64 -isysroot "$SDK" -mmacosx-version-min=13.0 \
    -std=gnu11 -Os -g \
    -Wall -Wextra -Werror -Wshorten-64-to-32 -Wno-missing-field-initializers \
    -I"$ROOT/src/common" \
    "$ROOT/mount/mount_krakenfs.c" \
    -Wl,-no_adhoc_codesign \
    -o "$BUILD/mount_krakenfs"
codesign --force --sign - --timestamp=none "$BUILD/mount_krakenfs"

echo
echo "Built:"
echo "  $KEXT"
echo "  $BUILD/mount_krakenfs"
lipo -info "$KEXT/Contents/MacOS/$EXEC_NAME"
