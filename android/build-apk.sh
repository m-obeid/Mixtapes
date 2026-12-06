#!/bin/sh
# Builds the experimental Android APK: GTK, libadwaita and GStreamer through pixiewood, the app as a Rust
# library, then Gradle. The APK lands in android/build/.pixiewood/android/app/build/outputs/apk/debug/.
#
# Needs: pixiewood (PIXIEWOOD, its Perl modules on PERL5LIB), the Android SDK with an NDK (ANDROID_HOME),
# a JDK 17 or newer (JAVA_HOME), rustup with the aarch64-linux-android target, meson 1.9+, ninja, sassc,
# glslc, rsvg-convert and python3 with Pillow.
set -eu
src=$(cd "$(dirname "$0")/.." && pwd)
cd "$src/android/build"
export ANDROID_HOME="${ANDROID_HOME:-$HOME/Android/Sdk}"
export JAVA_HOME="${JAVA_HOME:-/opt/android-studio/jbr}"
PIXIEWOOD="${PIXIEWOOD:-$HOME/.cache/mixtapes-android/pixiewood/pixiewood}"
export PERL5LIB="${PERL5LIB:-$HOME/.cache/mixtapes-android/perl5}"
pixiewood() { "$PIXIEWOOD" "$@"; }

if [ ! -f .pixiewood/pixiewood.ini ]; then
    # Release C code: the whole stack at -O0 was laggy on the phone.
    pixiewood prepare --release -s "$ANDROID_HOME" pixiewood.xml
    meson configure .pixiewood/bin-aarch64 -Db_ndebug=true
fi

# Fixes and Android glue the upstream code lacks, each patch named after the subproject it changes.
for patch in "$src"/android/patches/*.patch; do
    name=$(basename "$patch")
    case $name in
        gtk-*) dir=gtk ;;
        libadwaita-*) dir=libadwaita ;;
        gdk-pixbuf-*) dir=gdk-pixbuf ;;
        gst-plugins-bad-*) dir=gst-plugins-bad-1.26.11 ;;
        *) echo "no subproject for $name" >&2; exit 1 ;;
    esac
    if patch -d "subprojects/$dir" -p1 -R -f -s --dry-run < "$patch" >/dev/null 2>&1; then
        continue
    fi
    echo "Applying $name"
    patch -d "subprojects/$dir" -p1 -N -s < "$patch"
done

pixiewood build --skip-gradle
# The manifest follows the metainfo the build just copied, permissions included.
pixiewood generate
# `pixiewood generate` rewrites build.gradle. Extract native libraries to disk again so GStreamer can load its
# plugins by path.
gradle=.pixiewood/android/app/build.gradle
grep -q useLegacyPackaging "$gradle" || sed -i 's|^    buildTypes {|    packaging {\n        jniLibs {\n            useLegacyPackaging = true\n        }\n    }\n\n    buildTypes {|' "$gradle"
# A new version code per build. Launchers cache icons by version, and with a fixed 1 they kept showing an old
# launcher icon after an install.
sed -i "s/^        versionCode .*/        versionCode $(( $(date +%s) / 60 ))/" "$gradle"
# rustls-platform-verifier's Kotlin half. Its version must match the rustls-platform-verifier-android crate in
# Cargo.lock.
python3 - "$src/Cargo.lock" <<'PY'
import sys, re
lock = open(sys.argv[1]).read()
version = re.search(r'name = "rustls-platform-verifier-android"\nversion = "([^"]+)"', lock).group(1)
repo = 'https://raw.githubusercontent.com/rustls/rustls-platform-verifier/maven-archive/android-release-support/maven/'
p = '.pixiewood/android/settings.gradle'
s = open(p).read()
s = re.sub(r'\n *maven \{[^\n]*// rustls-platform-verifier', '', s)
head, tail = s.split('dependencyResolutionManagement', 1)
tail = tail.replace('mavenCentral()', 'mavenCentral()\n        maven { url = uri("%s"); content { includeGroup("org.rustls") } } // rustls-platform-verifier' % repo, 1)
open(p, 'w').write(head + 'dependencyResolutionManagement' + tail)
p = '.pixiewood/android/app/build.gradle'
s = open(p).read()
s = re.sub(r'    implementation "(rustls:rustls-platform-verifier|org.rustls:rustls-platform-verifier|org.jetbrains.kotlin:kotlin-stdlib):[^"]*"\n', '', s)
# Its pom lists no dependencies, but the Kotlin classes need the Kotlin stdlib.
s = re.sub(r'(dependencies \{\n)', r'\1    implementation "org.rustls:rustls-platform-verifier:%s"\n    implementation "org.jetbrains.kotlin:kotlin-stdlib:2.1.0"\n' % version, s, count=1)
open(p, 'w').write(s)
PY
# The playback service, sign-in and storage glue.
mkdir -p .pixiewood/android/app/src/main/java
cp -r "$src/android/java/." .pixiewood/android/app/src/main/java/
# The notification icon: the app's symbolic icon as a vector drawable.
python3 - "$src/assets/icons/hicolor/symbolic/apps/com.pocoguy.Muse-symbolic.svg" <<'PY'
import os, re, sys
svg = open(sys.argv[1]).read()
path = re.search(r'<path[^>]* d="([^"]+)"', svg).group(1)
os.makedirs('.pixiewood/android/app/src/main/res/drawable', exist_ok=True)
open('.pixiewood/android/app/src/main/res/drawable/ic_stat_mixtapes.xml', 'w').write(
    '<vector xmlns:android="http://schemas.android.com/apk/res/android" android:width="24dp" android:height="24dp" '
    'android:viewportWidth="16" android:viewportHeight="16">\n'
    '  <path android:fillColor="#FFFFFFFF" android:pathData="%s"/>\n</vector>\n' % path)
for name in ('ic_launcher', 'ic_launcher_round'):
    p = '.pixiewood/android/app/src/main/res/mipmap-anydpi/%s.xml' % name
    icon = open(p).read()
    if '<monochrome' not in icon:
        icon = icon.replace('</adaptive-icon>', '  <monochrome android:drawable="@drawable/ic_launcher_monochrome"/>\n</adaptive-icon>')
        open(p, 'w').write(icon)
PY
# The launcher icon's monochrome layer, which Android 13+ tints with the wallpaper colors when themed icons are on.
# A flat glyph, centered and a little smaller than the foreground (46% of the layer against 55%), so a round mask
# does not clip the back tape's corners.
rm -f .pixiewood/android/app/src/main/res/drawable/ic_launcher_monochrome.xml
mkdir -p .pixiewood/android/app/src/main/res/drawable-xxxhdpi
rsvg-convert -w 200 -h 200 "$src/android/icons/launcher-monochrome.svg" -o .pixiewood/icon-mono-200.png
python3 - <<'PY'
from PIL import Image
glyph = Image.open('.pixiewood/icon-mono-200.png').convert('RGBA').split()[3]
layer = Image.new('LA', (432, 432), (255, 0))
layer.paste(Image.merge('LA', (Image.new('L', glyph.size, 255), glyph)), ((432 - 200) // 2, (432 - 200) // 2))
layer.save('.pixiewood/android/app/src/main/res/drawable-xxxhdpi/ic_launcher_monochrome.png')
PY
python3 - <<'PY'
p = '.pixiewood/android/app/src/main/AndroidManifest.xml'
s = open(p).read()
perms = ['FOREGROUND_SERVICE', 'FOREGROUND_SERVICE_MEDIA_PLAYBACK', 'WAKE_LOCK', 'POST_NOTIFICATIONS', 'MANAGE_EXTERNAL_STORAGE']
for perm in perms:
    tag = '<uses-permission android:name="android.permission.%s"/>' % perm
    if tag not in s:
        s = s.replace('<application ', tag + '\n  <application ', 1)
service = '<service android:name="dev.mixtapes.PlaybackService" android:foregroundServiceType="mediaPlayback" android:exported="false"/>'
if service not in s:
    s = s.replace('</application>', '  ' + service + '\n  </application>', 1)
login = '<activity android:name="dev.mixtapes.LoginActivity" android:exported="false" android:configChanges="density|orientation|screenLayout|screenSize|keyboardHidden|uiMode" android:theme="@android:style/Theme.DeviceDefault.DayNight"/>'
if login not in s:
    s = s.replace('</application>', '  ' + login + '\n  </application>', 1)
open(p, 'w').write(s)
PY
# The splash screen: the color icon without the launcher's white disc, its reels turning, on the wallpaper's
# Material You neutral color, which also fills the window until GTK draws.
python3 "$src/android/icons/splash.py" "$src/assets/icons/hicolor/scalable/apps/com.pocoguy.Muse.svg" .pixiewood/android/app/src/main/res
python3 - <<'SPLASH'
import re
res = '.pixiewood/android/app/src/main/res/'
for folder, color in (('values', 'system_neutral2_50'), ('values-night', 'system_neutral2_900')):
    p = res + folder + '/colors.xml'
    s = re.sub(r'\n *<color name="splash_bg">[^<]*</color>', '', open(p).read())
    s = s.replace('</resources>', '  <color name="splash_bg">@android:color/%s</color>\n</resources>' % color)
    open(p, 'w').write(s)
p = res + 'values/themes.xml'
s = open(p).read()
s = re.sub(r'\n *<item name="android:(windowBackground|windowSplashScreenAnimationDuration)">[^<]*</item>', '', s)
s = re.sub(r'<item name="android:windowSplashScreenBackground">[^<]*</item>', '<item name="android:windowSplashScreenBackground">@color/splash_bg</item>', s)
s = re.sub(r'<item name="android:windowSplashScreenAnimatedIcon">[^<]*</item>', '<item name="android:windowSplashScreenAnimatedIcon">@drawable/splash_animated</item>\n        <item name="android:windowSplashScreenAnimationDuration">1000</item>\n        <item name="android:windowBackground">@color/splash_bg</item>', s)
open(p, 'w').write(s)
SPLASH
# Maven Central answers 429 Too Many Requests now and then. A minute later it serves again.
for attempt in 1 2 3; do
    (cd .pixiewood/android && ./gradlew --no-daemon -q assembleDebug) && break
    [ "$attempt" = 3 ] && exit 1
    echo "Gradle failed, trying again in a minute"
    sleep 60
done
ls -la .pixiewood/android/app/build/outputs/apk/debug/app-arm64-v8a-debug.apk
