#!/bin/sh
# Builds app/Kraken.app with swiftc only — no Xcode project, Command Line Tools are enough.
#
#   app/build.sh              release build, ad-hoc signed  ->  app/Kraken.app
#   app/build.sh --debug      -Onone with debug info
#   app/build.sh --bundle-cli also copies core/target/release/kraken and nfs/target/release/kraken-nfs
#                             into Contents/Resources so the app works when moved out of the project tree
#   app/build.sh --clean      remove build artefacts
#
# Requirements: Swift 6.x toolchain (`xcrun swiftc`), macOS 14+ SDK. Tested with swift 6.4 from
# the CLT on macOS 27. Toolchain selection (`xcode-select`) is left alone.
set -eu
APP_DIR="$(cd "$(dirname "$0")" && pwd)"
ROOT="$(cd "$APP_DIR/.." && pwd)"
OUT="$APP_DIR/Kraken.app"
OPT="-O"
BUNDLE_CLI=0
for a in "$@"; do
  case "$a" in
    --debug) OPT="-Onone -g" ;;
    --bundle-cli) BUNDLE_CLI=1 ;;
    --clean) rm -rf "$OUT"; echo "cleaned"; exit 0 ;;
    *) echo "unknown flag: $a" >&2; exit 2 ;;
  esac
done

SDK="$(xcrun --sdk macosx --show-sdk-path)"
BUILD_NO="$(date +%Y%m%d.%H%M)"
mkdir -p "$OUT/Contents/MacOS" "$OUT/Contents/Resources"

echo "swiftc: $(xcrun swiftc --version 2>&1 | head -1)"
echo "sdk:    $SDK"

# One module, whole-module optimisation: the app is small enough that this is fast (seconds).
# shellcheck disable=SC2086
xcrun swiftc $OPT \
  -swift-version 6 \
  -target arm64-apple-macos14.0 \
  -sdk "$SDK" \
  -module-name Kraken \
  -wmo \
  -framework AppKit \
  -o "$OUT/Contents/MacOS/Kraken" \
  "$APP_DIR"/Sources/*.swift

sed "s/__BUILD__/$BUILD_NO/" "$APP_DIR/Resources/Info.plist" > "$OUT/Contents/Info.plist"
printf 'APPL????' > "$OUT/Contents/PkgInfo"

# No app icon yet (the status item uses the SF Symbol "archivebox"); drop a Kraken.icns into
# Resources/ and add CFBundleIconFile to Info.plist when there is one.

if [ "$BUNDLE_CLI" = 1 ]; then
  for f in "$ROOT/core/target/release/kraken" "$ROOT/nfs/target/release/kraken-nfs"; do
    [ -x "$f" ] || { echo "missing: $f (build it first)" >&2; exit 1; }
    cp "$f" "$OUT/Contents/Resources/"
  done
  echo "bundled kraken + kraken-nfs into Contents/Resources"
fi

# Ad-hoc signature: enough for a personal app to launch on this Mac (no developer program).
codesign --force --sign - --timestamp=none "$OUT" >/dev/null
codesign --verify --verbose=1 "$OUT" 2>&1 | sed 's/^/codesign: /'
echo "built $OUT (build $BUILD_NO)"
echo "run:   open \"$OUT\""
