#!/bin/sh
# Builds Mixtapes as libmixtapes.so for pixiewood's meson project. The bin
# crate is linked with -shared, and the C main calls mixtapes_android_main.
# Args: <meson build root> <output .so> <cargo target triple> <profile>
set -eu
build_root=$1 out=$2 triple=$3 profile=$4
src=$(cd "$(dirname "$0")/.." && pwd)
MIXTAPES_ANDROID_BUILD=$build_root
. "$src/android/env.sh"
flag=""
[ "$profile" = release ] && flag=--release
cargo rustc --manifest-path "$src/Cargo.toml" --bin mixtapes --target "$triple" $flag -- \
    -C link-arg=-shared -C link-arg=-Wl,-soname,libmixtapes.so -C link-arg=-Wno-unused-command-line-argument
cp "$CARGO_TARGET_DIR/$triple/$profile/mixtapes" "$out"
