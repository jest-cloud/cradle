#!/bin/bash
# Compile the app and bridge, including the Linux test service. Used by
# build-mac.sh and package-mac.sh, which choose CARGO_TARGET_DIR and any version.
set -euo pipefail
cd "$(dirname "$0")/.."
if [[ -z "${CRADLE_SERIAL_PID:-}" ]]; then
  exec tools/serial tools/build-rust.sh "$@"
fi
case "${1:-dev}" in
  dev) profile=dev; export CARGO_BUILD_JOBS="${CARGO_BUILD_JOBS:-2}" ;;
  --release) profile=release ;;
  *) echo 'Usage: tools/build-rust.sh [--release]' >&2; exit 2 ;;
esac
if ! command -v cargo >/dev/null; then
  export PATH="$HOME/.rustup/toolchains/stable-aarch64-apple-darwin/bin:$PATH"
fi
export CARGO_TARGET_DIR="${CARGO_TARGET_DIR:-$PWD/target}"
export MACOSX_DEPLOYMENT_TARGET=15.0 CRADLE_REQUIRE_GUEST=1
target=aarch64-unknown-linux-musl
sysroot=$(rustc --print sysroot)
if [[ -z "${CRADLE_GUEST_SYSROOT:-}" && ! -d "$sysroot/lib/rustlib/$target/lib" ]]; then
  # The original lab host had Rust 1.100 installed without a rustup executable.
  # Stage a matching, checksum-verified standard library under target only.
  if [[ "$(rustc -V)" != "rustc 1.100.0 "* ]]; then
    printf '%s\n' "Install the matching Rust standard library with rustup target add $target." >&2
    exit 1
  fi
  export CRADLE_GUEST_SYSROOT="$CARGO_TARGET_DIR/guest-1.100.0"
  if [[ ! -d "$CRADLE_GUEST_SYSROOT/lib/rustlib/$target/lib" ]]; then
    mkdir -p "$CARGO_TARGET_DIR"
    stage=$(mktemp -d "$CARGO_TARGET_DIR/guest.XXXXXXXX")
    trap 'rm -rf "$stage"' EXIT
    (
      cd "$stage"
      /usr/bin/curl -q -fsSL --proto '=https' --proto-redir '=https' --max-time 120 \
        "https://static.rust-lang.org/dist/2026-11-12/rust-std-1.100.0-$target.tar.xz" -o rust.tar.xz
      echo "30eceb11cecdb0f4374c6c6e9b193a195949e7ae2687840ffdd3daa637c06db2  rust.tar.xz" | /usr/bin/shasum -a 256 -c -
      mkdir guest
      /usr/bin/tar xf rust.tar.xz -C guest --strip-components=2
      mv guest "$CRADLE_GUEST_SYSROOT"
    )
  fi
fi
cargo build --locked --profile "$profile" -p cradle-build -p devstack-mcp --bins
