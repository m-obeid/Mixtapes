project('mixtapes-android', 'c', version: '0.1.0', meson_version: '>= 1.9')

# The Mixtapes checkout this project sits in.
mixtapes_src = meson.project_source_root() / '..' / '..'

gtk_dep = dependency('gtk4')
adw_dep = dependency('libadwaita-1')

# GStreamer builds against the same GLib as GTK. Android's prebuilt GStreamer bundles its own.
# Meson ignores auto_features per subproject, so plugins with dependencies are turned off by name.
gst_common = ['auto_features=disabled', 'tests=disabled', 'examples=disabled', 'doc=disabled', 'nls=disabled', 'introspection=disabled']
gst_core = subproject('gstreamer', default_options: gst_common + ['tools=disabled', 'benchmarks=disabled', 'coretracers=disabled', 'check=enabled', 'registry=true'])
# Mixtapes streams Opus in WebM, or AAC in MP4, and draws a spectrum.
gst_base = subproject('gst-plugins-base', default_options: gst_common + ['tools=disabled', 'app=enabled', 'audioconvert=enabled', 'audioresample=enabled', 'audiotestsrc=enabled', 'playback=enabled', 'typefind=enabled', 'volume=enabled', 'ogg=enabled', 'opus=enabled', 'gl=disabled', 'pango=disabled', 'videotestsrc=disabled', 'compositor=disabled'])
gst_bad = subproject('gst-plugins-bad', default_options: gst_common + ['opensles=enabled', 'gpl=disabled', 'vulkan=disabled', 'sctp=disabled', 'androidmedia=disabled', 'hls=disabled', 'dash=disabled', 'smoothstreaming=disabled', 'closedcaption=disabled', 'analyticsoverlay=disabled', 'dvb=disabled', 'fbdev=disabled', 'rtmp2=disabled', 'rist=disabled', 'mse=disabled', 'ttml=disabled', 'webrtc=disabled', 'transcode=disabled', 'tensordecoders=disabled', 'nvcodec-cuda-precompile=disabled'])
# bz2 is not in the NDK.
gst_good = subproject('gst-plugins-good', default_options: ['auto_features=disabled', 'tests=disabled', 'examples=disabled', 'doc=disabled', 'nls=disabled', 'autodetect=enabled', 'matroska=enabled', 'isomp4=enabled', 'spectrum=enabled', 'audioparsers=enabled', 'equalizer=enabled', 'bz2=disabled', 'soup=disabled', 'adaptivedemux2=disabled', 'v4l2=disabled', 'qt5=disabled', 'qt6=disabled', 'gtk3=disabled', 'cairo=disabled', 'gdk-pixbuf=disabled', 'jpeg=disabled', 'png=disabled', 'pulse=disabled', 'oss=disabled', 'oss4=disabled', 'ximagesrc=disabled', 'rpicamsrc=disabled'])
gst_dep = dependency('gstreamer-1.0')

triple = {'aarch64': 'aarch64-linux-android', 'x86_64': 'x86_64-linux-android'}[host_machine.cpu_family()]
profile = get_option('buildtype') == 'release' ? 'release' : 'debug'

# Mixtapes is a bin crate, linked with -shared into its own library.
rust_lib = custom_target('mixtapes-rust',
  output: 'libmixtapes.so',
  command: [mixtapes_src / 'android/build-so.sh', meson.project_build_root(), '@OUTPUT@', triple, profile],
  build_always_stale: true,
  console: true,
  install: true,
  install_dir: get_option('libdir'),
  install_tag: 'runtime',
)

# style.css asks for Adwaita Sans. The app's fonts.conf adds share/fonts.
install_data(
  files(mixtapes_src / 'fonts/AdwaitaSans-Regular.ttf', mixtapes_src / 'fonts/AdwaitaSans-Italic.ttf',
        mixtapes_src / 'fonts/AdwaitaMono-Regular.ttf', mixtapes_src / 'fonts/AdwaitaMono-Bold.ttf',
        mixtapes_src / 'fonts/AdwaitaMono-Italic.ttf', mixtapes_src / 'fonts/AdwaitaMono-BoldItalic.ttf'),
  install_dir: get_option('datadir') / 'fonts',
  install_tag: 'runtime',
)

# pixiewood needs a C main. It calls into the Rust library.
executable('mixtapes-main', 'main.c',
  link_with: rust_lib,
  c_args: ['-DENTRY=mixtapes_android_main'],
  dependencies: [gtk_dep, adw_dep, gst_dep],
  link_args: ['-llog', '-ldl', '-lm'],
  android_exe_type: 'application',
  install: true,
)

# Android packages only libraries directly in lib/<abi>, so plugins move up out of gstreamer-1.0/.
meson.add_install_script('flatten-plugins.sh', get_option('libdir'), install_tag: 'runtime')

# The app's newest release names the Android version.
release = run_command('python3', '-c', '''
import re, sys
m = re.search(r'<release version="([^"]+)" date="([^"]+)"', open(sys.argv[1]).read())
print(m.group(1), m.group(2))
''', mixtapes_src / 'com.pocoguy.Muse.metainfo.xml', check: true).stdout().strip().split(' ')
metainfo = configure_file(input: 'com.pocoguy.Mixtapes.metainfo.xml.in', output: 'com.pocoguy.Mixtapes.metainfo.xml',
  configuration: {'VERSION': release[0], 'DATE': release[1]})
install_data(metainfo, install_dir: get_option('datadir') / 'metainfo')
