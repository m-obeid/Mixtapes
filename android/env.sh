# Source this to build Mixtapes for Android against the GTK and GStreamer that
# pixiewood builds. Source it from the checkout root. MIXTAPES_ANDROID_BUILD is that meson build directory.
: "${MIXTAPES_ANDROID_BUILD:=$PWD/android/build/.pixiewood/bin-aarch64}"
ndk=$(command ls -d "${ANDROID_HOME:-$HOME/Android/Sdk}"/ndk/* | sort -V | tail -1)
bin="$ndk/toolchains/llvm/prebuilt/linux-x86_64/bin"
export PATH="$HOME/.cargo/bin:$PATH"
export PKG_CONFIG_PATH="$MIXTAPES_ANDROID_BUILD/meson-uninstalled"
export PKG_CONFIG_LIBDIR="$PKG_CONFIG_PATH"
export PKG_CONFIG_ALLOW_CROSS=1
export CC_aarch64_linux_android="$bin/aarch64-linux-android31-clang"
export CXX_aarch64_linux_android="$bin/aarch64-linux-android31-clang++"
export AR_aarch64_linux_android="$bin/llvm-ar"
# Vendored OpenSSL asks for aarch64-linux-android-ranlib, which the NDK names llvm-ranlib.
export RANLIB_aarch64_linux_android="$bin/llvm-ranlib"
export CARGO_TARGET_AARCH64_LINUX_ANDROID_LINKER="$CC_aarch64_linux_android"
export CARGO_TARGET_DIR="${CARGO_TARGET_DIR:-$HOME/.cache/mixtapes-android/target}"
