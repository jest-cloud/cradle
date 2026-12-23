#!/bin/bash
# Build Cradle.app, the packaged app, in build/release-<version>. The app is signed ad hoc, which is
# enough to run and test it on this Mac. Official releases use the same script, then add Apple's
# notarization.
#
#   tools/package-mac.sh
#
# BUILD defaults to 1 and VERSION to the VERSION file plus BUILD. SIGN names a Developer ID identity.
set -euo pipefail
cd "$(dirname "$0")/.."
root=$PWD
build=${BUILD:-1}
version=${VERSION:-$(tr -d '[:space:]' < VERSION).$build}
sign=${SIGN:--}
if [[ ! "$build" =~ ^[1-9][0-9]*$ || ! "$version" =~ ^[0-9]+\.[0-9]+\.[0-9]+$ ]]; then
  echo "Unexpected version $version, build $build." >&2
  exit 1
fi
flags=(--force --sign "$sign")
[[ "$sign" == - ]] || flags+=(--options runtime --timestamp)

export CARGO_TARGET_DIR="${CARGO_TARGET_DIR:-$root/target}"
if [[ -z "${CRADLE_SERIAL_PID:-}" ]]; then
  exec tools/serial tools/package-mac.sh "$@"
fi
CRADLE_VERSION=$version CRADLE_BUILD=$build tools/build-rust.sh --release

out="$root/build/release-$version"
app="$out/Cradle.app"
rm -rf "$out"
mkdir -p "$app/Contents/"{MacOS,Helpers,Resources}
install -m 755 "$CARGO_TARGET_DIR/release/cradle-build" "$app/Contents/MacOS/Cradle"
install -m 755 "$CARGO_TARGET_DIR/release/devstack-mcp" "$app/Contents/Helpers/devstack-mcp"
install -m 644 apps/cradle-build/macos/Cradle.icns LICENSE THIRD_PARTY_NOTICES.md "$app/Contents/Resources/"
plist="$app/Contents/Info.plist"
install -m 644 apps/cradle-build/macos/Info.plist "$plist"
for pair in CFBundleExecutable=Cradle CFBundleName=Cradle CFBundleDisplayName=Cradle \
  CFBundleIdentifier=io.jest.cradle CFBundleShortVersionString="$version" CFBundleVersion="$build"; do
  /usr/bin/plutil -replace "${pair%%=*}" -string "${pair#*=}" "$plist"
done
/usr/bin/strip -x "$app/Contents/MacOS/Cradle" "$app/Contents/Helpers/devstack-mcp"
codesign "${flags[@]}" --identifier io.jest.cradle.devstack "$app/Contents/Helpers/devstack-mcp"
codesign "${flags[@]}" "$app"
codesign --verify --strict --deep "$app"
echo "Built $app"
