#!/usr/bin/env bash
# Cross-build the Cascadia TUI for the iPad (Alpine armhf, musl, dynamic) on
# the host, as tools/desktop/cascadia-panel/build.sh does (its sysroot,
# build/kiosk-sysroot, made there).  Output:
#   target/armv7-unknown-linux-musleabihf/release/cascadia-tui
set -euo pipefail
HERE="$(cd "$(dirname "${BASH_SOURCE[0]}")" && pwd)"
A5="$(cd "$HERE/../../.." && pwd)"
S="$A5/build/kiosk-sysroot"
T=armv7-unknown-linux-musleabihf
CT=armv6-alpine-linux-musleabihf
[ -e "$S/usr/lib/libgbm.so" ] || { echo "no sysroot: tools/desktop/cascadia-panel/build.sh makes it" >&2; exit 1; }
rustup target list --installed | grep -qx "$T" || rustup target add "$T"
export CC_armv7_unknown_linux_musleabihf=clang CFLAGS_armv7_unknown_linux_musleabihf="--target=$CT --sysroot=$S"
export CARGO_TARGET_ARMV7_UNKNOWN_LINUX_MUSLEABIHF_LINKER=clang
export CARGO_TARGET_ARMV7_UNKNOWN_LINUX_MUSLEABIHF_RUSTFLAGS="-C target-feature=-crt-static -C link-self-contained=no -C link-arg=--target=$CT -C link-arg=--sysroot=$S -C link-arg=-fuse-ld=lld"
export PKG_CONFIG_ALLOW_CROSS=1 PKG_CONFIG_SYSROOT_DIR="$S"
export PKG_CONFIG_LIBDIR="$S/usr/lib/pkgconfig:$S/usr/share/pkgconfig"
cd "$HERE"
cargo build --release --target "$T"
