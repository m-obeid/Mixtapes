#!/bin/sh
# Moves GStreamer plugins from <libdir>/gstreamer-1.0 into <libdir>, where the APK packages them.
set -eu
dir="${MESON_INSTALL_DESTDIR_PREFIX}/$1"
[ -d "$dir/gstreamer-1.0" ] || exit 0
mv "$dir"/gstreamer-1.0/*.so "$dir"/
rmdir "$dir/gstreamer-1.0" 2>/dev/null || true
