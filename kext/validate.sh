#!/bin/bash
#
# validate.sh - offline checks of build/KrakenFS.kext (nothing is loaded,
# installed or changed on the system; only read-only kmutil subcommands).
#
# Results are written to build/validation/.
#
set -euo pipefail

cd "$(dirname "$0")"
KEXT="build/KrakenFS.kext"
BIN="$KEXT/Contents/MacOS/KrakenFS"
OUT="build/validation"
ID="com.kraken.filesystems.krakenfs"

[ -d "$KEXT" ] || { echo "run ./build.sh first" >&2; exit 1; }
mkdir -p "$OUT"
fail=0
ok()  { printf '  ok    %s\n' "$*"; }
bad() { printf '  FAIL  %s\n' "$*"; fail=1; }

echo "== code signature / architecture"
codesign -dv "$KEXT" > "$OUT/codesign.txt" 2>&1 || true
codesign --verify --strict "$KEXT" 2>>"$OUT/codesign.txt" \
    && ok "codesign --verify --strict" || bad "codesign --verify"
grep -q 'Signature=adhoc' "$OUT/codesign.txt" && ok "ad-hoc signature" || bad "not ad-hoc signed"
grep -q "Identifier=$ID" "$OUT/codesign.txt" && ok "identifier $ID" || bad "identifier"
[ "$(lipo -archs "$BIN")" = "arm64e" ] && ok "arm64e only" || bad "architectures: $(lipo -archs "$BIN")"
otool -hv "$BIN" | tail -1 | grep -q 'KEXTBUNDLE' && ok "MH_KEXT_BUNDLE" || bad "not a kext bundle Mach-O"
plutil -lint "$KEXT/Contents/Info.plist" >/dev/null && ok "Info.plist lint" || bad "Info.plist"

echo "== exported / undefined symbols"
nm -gU "$BIN" > "$OUT/exported-symbols.txt"
[ "$(awk '{print $3}' "$OUT/exported-symbols.txt")" = "_kmod_info" ] \
    && ok "only _kmod_info exported" || bad "unexpected exports: $(tr '\n' ' ' < "$OUT/exported-symbols.txt")"
nm -u "$BIN" > "$OUT/undefined-symbols.txt"
nundef=$(wc -l < "$OUT/undefined-symbols.txt" | tr -d ' ')
ok "$nundef undefined symbols to resolve"

echo "== kmutil libraries --undef-symbols (running kernel's KPI sets)"
kmutil libraries -p "$KEXT" --undef-symbols > "$OUT/kmutil-undef-symbols.txt" 2>&1 \
    || bad "kmutil libraries exited non-zero"
nresolved=$(grep -cE '^[[:space:]]+_[A-Za-z0-9_]+ in ' "$OUT/kmutil-undef-symbols.txt" || true)
nmulti=$(grep -cE '^[[:space:]]+_[A-Za-z0-9_]+ in multiple:' "$OUT/kmutil-undef-symbols.txt" || true)
[ "$nresolved" -eq "$nundef" ] && ok "all $nundef symbols resolved ($nmulti found in more than one KPI)" \
    || bad "resolved $nresolved of $nundef symbols"
awk -F': ' '/kernelcache: /{print $NF}' "$OUT/kmutil-undef-symbols.txt" | sort | uniq -c \
    > "$OUT/kmutil-kpi-summary.txt"
sed 's/^/        /' "$OUT/kmutil-kpi-summary.txt"
# every single-KPI resolution must come from a declared OSBundleLibraries entry
if grep -E '^[[:space:]]+_[A-Za-z0-9_]+ in /' "$OUT/kmutil-undef-symbols.txt" \
        | grep -vE 'com\.apple\.kpi\.(bsd|libkern|mach|iokit|unsupported) ' >/dev/null; then
    bad "symbols resolved from undeclared libraries"
else
    ok "all single-owner symbols come from declared KPIs"
fi

echo "== kmutil print-diagnostics"
kmutil print-diagnostics -p "$KEXT" > "$OUT/kmutil-print-diagnostics.txt" 2>&1 || true
kmutil print-diagnostics -z -p "$KEXT" > "$OUT/kmutil-print-diagnostics-noauth.txt" 2>&1 || true
grep -q 'Dependencies: OK' "$OUT/kmutil-print-diagnostics.txt" && ok "dependencies OK" || bad "dependencies"
other=$(grep -E 'error|Error|failed' "$OUT/kmutil-print-diagnostics-noauth.txt" \
        | grep -vE 'Invalid ownership|^Error: *$' || true)
[ -z "$other" ] && ok "no diagnostics besides ownership (fixed by install.sh) with -z" \
    || bad "diagnostics: $other"
if grep -q 'Bad code signature' "$OUT/kmutil-print-diagnostics.txt"; then
    printf '  note  without -z kmutil reports "Bad code signature" for ad-hoc signed kexts;\n'
    printf '        loading them relies on "Kext Signing: disabled" (Reduced Security).\n'
fi

echo "== mount helper"
[ "$(lipo -archs build/mount_krakenfs)" = "arm64" ] && ok "mount_krakenfs arm64" || bad "helper arch"
tmpd="$(mktemp -d)"
if build/mount_krakenfs -n -o "volname=Kraken Disk,fsname=kraken,iosize=8388608,local,default_permissions,nosyncwrites,daemon_timeout=600,native_xattr,kfs_neg_cache,kfs_attr_identity,kfs_async_writes,kfs_clone,kfs_renamex,kfs_attr_reply,kfs_complete_dirs" "$tmpd" \
        > "$OUT/mount-helper-dryrun.txt" 2>&1; then
    ok "dry run with the daemon's option set (+ kfs_neg_cache,kfs_attr_identity,kfs_async_writes,kfs_clone,kfs_renamex,kfs_attr_reply,kfs_complete_dirs)"
else
    bad "dry run: $(cat "$OUT/mount-helper-dryrun.txt")"
fi
rmdir "$tmpd"

echo
[ "$fail" -eq 0 ] && echo "ALL CHECKS PASSED (details in $OUT/)" || { echo "SOME CHECKS FAILED"; exit 1; }
