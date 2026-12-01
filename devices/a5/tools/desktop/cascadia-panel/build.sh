#!/usr/bin/env bash
# Cross-build the Cascadia panel for the iPad (Alpine armhf, musl, dynamic) on
# the host -- no ARM emulation.  The sysroot is Alpine's armhf -dev packages,
# installed by an x86 apk into build/kiosk-sysroot.  Output:
#   target/armv7-unknown-linux-musleabihf/release/cascadia-panel
#
#   tools/desktop/slint-kiosk/build.sh
set -euo pipefail
HERE="$(cd "$(dirname "${BASH_SOURCE[0]}")" && pwd)"
A5="$(cd "$HERE/../../.." && pwd)"
S="$A5/build/kiosk-sysroot"
T=armv7-unknown-linux-musleabihf
CT=armv6-alpine-linux-musleabihf     # the triple of the sysroot's gcc dir (crtbegin, libgcc)

if [ ! -e "$S/usr/lib/libgbm.so" ]; then
    mkdir -p "$S"
    docker run --rm -v "$S:/sysroot" alpine:3.24 sh -c "
        apk --arch armhf --root /sysroot --initdb --no-scripts -U --allow-untrusted -q add \
            musl-dev libinput-dev eudev-dev libxkbcommon-dev libdrm-dev mesa-dev fontconfig-dev freetype-dev gcc
        chown -R $(id -u):$(id -g) /sysroot"
fi
rustup target list --installed | grep -qx "$T" || rustup target add "$T"

CFLAGS="--target=$CT --sysroot=$S"
export CC_armv7_unknown_linux_musleabihf=clang CFLAGS_armv7_unknown_linux_musleabihf="$CFLAGS"
export CARGO_TARGET_ARMV7_UNKNOWN_LINUX_MUSLEABIHF_LINKER=clang
export CARGO_TARGET_ARMV7_UNKNOWN_LINUX_MUSLEABIHF_RUSTFLAGS="-C target-feature=-crt-static -C link-self-contained=no -C link-arg=--target=$CT -C link-arg=--sysroot=$S -C link-arg=-fuse-ld=lld"
export PKG_CONFIG_ALLOW_CROSS=1 PKG_CONFIG_SYSROOT_DIR="$S"
export PKG_CONFIG_LIBDIR="$S/usr/lib/pkgconfig:$S/usr/share/pkgconfig"
cd "$HERE"
cargo build --release --target "$T"
