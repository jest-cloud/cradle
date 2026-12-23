#!/bin/bash
# Build the complete local app, including the Linux test service.
set -euo pipefail
cd "$(dirname "$0")/.."
root=$PWD
if [[ -f "$root/.git" ]]; then
  # A linked checkout must never install another checkout's build.
  if [[ -L "$root/target" || -L "$root/dist" || -L "$root/dist/Cradle Build.app" || -L "$root/dist/state" ]]; then
    echo "Use private target and dist directories in this worktree." >&2
    exit 1
  fi
  export CARGO_TARGET_DIR="$root/target"
else
  export CARGO_TARGET_DIR="${CARGO_TARGET_DIR:-$root/target}"
fi
if [[ -z "${CRADLE_SERIAL_PID:-}" ]]; then
  exec tools/serial tools/build-mac.sh "$@"
fi
case "${1:-dev}" in
  dev) output=debug ;;
  --release) output=release ;;
  *) echo 'Usage: tools/build-mac.sh [--release]' >&2; exit 2 ;;
esac
tools/build-rust.sh "$@"
app="$root/dist/Cradle Build.app"
mkdir -p "$app/Contents/MacOS" "$app/Contents/Resources"
# Keep the MCP launch path stable across app updates, even while clients run.
bridge=$(mktemp "$root/dist/devstack.XXXXXXXX")
install -m 755 "$CARGO_TARGET_DIR/$output/devstack-mcp" "$bridge"
/usr/bin/codesign --force --sign - "$bridge"
/usr/bin/codesign --verify --strict "$bridge"
mv "$bridge" "$root/dist/devstack-mcp"
install -m 755 "$CARGO_TARGET_DIR/$output/cradle-build" "$app/Contents/MacOS/cradle-build"
install -m 644 apps/cradle-build/macos/Info.plist "$app/Contents/"
if [[ -f "$root/.git" ]]; then
  # Launch Services, the Dock and WebKit identify apps by bundle ID.
  id=$(printf %s "$root" | /usr/bin/shasum -a 256 | cut -c1-16)
  name="Cradle · ${root##*/}"
  plist="$app/Contents/Info.plist"
  /usr/bin/plutil -replace CFBundleIdentifier -string "local.cradle.build.dev.$id" "$plist"
  /usr/bin/plutil -replace CFBundleDisplayName -string "$name" "$plist"
  /usr/bin/plutil -replace CFBundleName -string "$name" "$plist"
fi
install -m 644 apps/cradle-build/macos/Cradle.icns "$app/Contents/Resources/"
/usr/bin/strip -x "$app/Contents/MacOS/cradle-build"
/usr/bin/codesign --force --sign - "$app"
/usr/bin/codesign --verify --strict --deep "$app"
if [[ -f "$root/.git" ]]; then
  printf '%s\n' "$root" > "$root/dist/.cradle-worktree"
fi
printf 'Built %s\n' "$app"
