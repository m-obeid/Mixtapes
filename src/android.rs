//! Android entry point. pixiewood's C `main` calls `mixtapes_android_main`,
//! because GTK's Android runtime loads the app as a shared library.

use std::ffi::{c_char, c_int};

use gtk::prelude::*;

/// The app's package name, the first word of its command line.
fn package_name() -> Option<String> {
    let cmdline = std::fs::read("/proc/self/cmdline").ok()?;
    let package = String::from_utf8_lossy(cmdline.split(|b| *b == 0).next()?).into_owned();
    (!package.is_empty()).then_some(package)
}

/// Runs before GTK: the Android runtime leaves XDG_CACHE_HOME unset, so
/// fontconfig would rescan /system/fonts on every launch.
fn point_cache_at_app_dir(package: &str) {
    if std::env::var_os("XDG_CACHE_HOME").is_none() {
        // SAFETY: no other thread exists yet.
        unsafe { std::env::set_var("XDG_CACHE_HOME", format!("/data/user/0/{package}/cache")) };
    }
}

/// The APK ships no fonts.conf, so fontconfig only knew its built-in
/// defaults and Adwaita Sans, unpacked into files/share/fonts, was never
/// found. This config adds that folder and makes it the sans-serif and
/// monospace default, with the system fonts behind it.
fn configure_fonts(package: &str) {
    let Some(cache) = std::env::var_os("XDG_CACHE_HOME") else { return };
    let cache = std::path::PathBuf::from(cache);
    let config = format!(
        r#"<?xml version="1.0"?>
<!DOCTYPE fontconfig SYSTEM "urn:fontconfig:fonts.dtd">
<fontconfig>
  <dir>/data/user/0/{package}/files/share/fonts</dir>
  <dir>/system/fonts</dir>
  <dir>/product/fonts</dir>
  <cachedir>{cache}/fontconfig</cachedir>
  <alias><family>sans-serif</family><prefer><family>Adwaita Sans</family><family>Roboto</family></prefer></alias>
  <alias><family>monospace</family><prefer><family>Adwaita Mono</family><family>Droid Sans Mono</family></prefer></alias>
  <alias><family>Sans</family><prefer><family>Adwaita Sans</family></prefer></alias>
</fontconfig>
"#,
        cache = cache.display()
    );
    let path = cache.join("fonts.conf");
    if std::fs::write(&path, config).is_ok() {
        // SAFETY: no other thread exists yet.
        unsafe { std::env::set_var("FONTCONFIG_FILE", &path) };
    }
}

/// The directory holding libgstreamer-1.0.so, where the APK unpacks every library.
fn own_library_dir() -> Option<std::path::PathBuf> {
    let maps = std::fs::read_to_string("/proc/self/maps").ok()?;
    let path = maps.lines().filter_map(|l| l.split_whitespace().nth(5)).find(|p| p.ends_with("/libgstreamer-1.0.so"))?;
    std::path::Path::new(path).parent().map(Into::into)
}

/// GStreamer plugins sit next to the app's libraries and are loaded by hand,
/// since the registry scanner has no plugin directory to walk.
pub fn load_gst_plugins() {
    let Some(dir) = own_library_dir() else {
        tracing::warn!("libgstreamer-1.0.so not mapped, no plugins loaded");
        return;
    };
    let Ok(entries) = std::fs::read_dir(&dir) else { return };
    for entry in entries.flatten() {
        let name = entry.file_name().to_string_lossy().into_owned();
        if !name.starts_with("libgst") || !name.ends_with(".so") || name.contains("-1.0") {
            continue;
        }
        if let Err(err) = gst::Plugin::load_file(entry.path()) {
            tracing::warn!(%name, %err, "plugin failed to load");
        }
    }
}

/// The system CA store. The updatable APEX copy comes first (Android 14+),
/// then the one in /system. Each file holds one PEM certificate.
const CA_DIRS: [&str; 2] = ["/apex/com.android.conscrypt/cacerts", "/system/etc/security/cacerts"];

static CA_BUNDLE: std::sync::OnceLock<Vec<u8>> = std::sync::OnceLock::new();

/// Every system root as one PEM bundle, for OpenSSL.
fn ca_bundle() -> &'static [u8] {
    CA_BUNDLE.get_or_init(|| {
        let Some(dir) = CA_DIRS.iter().map(std::path::Path::new).find(|d| d.is_dir()) else {
            return Vec::new();
        };
        let mut bundle = Vec::new();
        for entry in std::fs::read_dir(dir).into_iter().flatten().flatten() {
            if let Ok(pem) = std::fs::read(entry.path()) {
                bundle.extend_from_slice(&pem);
                bundle.push(b'\n');
            }
        }
        bundle
    })
}

/// reqwest 0.12 under ytmusicapi verifies through OpenSSL, which finds
/// nothing at its build-time paths. SSL_CERT_FILE points it at the bundle.
fn point_openssl_at_bundle() {
    let Some(cache) = std::env::var_os("XDG_CACHE_HOME") else { return };
    let path = std::path::Path::new(&cache).join("cacerts.pem");
    if std::fs::write(&path, ca_bundle()).is_ok() {
        // SAFETY: no other thread exists yet.
        unsafe { std::env::set_var("SSL_CERT_FILE", &path) };
    }
}

#[link(name = "nativehelper")]
unsafe extern "system" {
    fn JNI_GetCreatedJavaVMs(vms: *mut *mut jni::sys::JavaVM, len: jni::sys::jsize, count: *mut jni::sys::jsize) -> jni::sys::jint;
}

/// reqwest verifies certificates through Android's own trust manager, via
/// rustls-platform-verifier. It needs the JVM and the app's Context, which
/// GTK's runtime holds but does not hand out, so both are looked up here.
fn init_tls_verifier() {
    use jni::{jni_sig, jni_str};
    let Some(vm) = java_vm() else {
        eprintln!("no Java VM; HTTPS will fail");
        return;
    };
    let result = vm.attach_current_thread(|env| -> Result<(), jni::errors::Error> {
        let app = env
            .call_static_method(jni_str!("android/app/ActivityThread"), jni_str!("currentApplication"), jni_sig!("()Landroid/app/Application;"), &[])?
            .l()?;
        rustls_platform_verifier::android::init_with_env(env, app)
    });
    if let Err(err) = result {
        eprintln!("TLS verifier setup failed: {err}");
    }
}

/// The JVM GTK runs in. One per process.
fn java_vm() -> Option<jni::JavaVM> {
    let mut raw = std::ptr::null_mut();
    let mut count = 0;
    // SAFETY: one slot, one count.
    if unsafe { JNI_GetCreatedJavaVMs(&mut raw, 1, &mut count) } != 0 || count < 1 {
        return None;
    }
    // SAFETY: a live VM pointer from the runtime.
    Some(unsafe { jni::JavaVM::from_raw(raw) })
}

#[link(name = "gtk-4")]
unsafe extern "C" {
    fn gdk_android_toplevel_get_activity(toplevel: *mut gtk::gdk::ffi::GdkSurface) -> jni::sys::jobject;
}

/// Edge-to-edge drawing: the window fills the screen behind the status and
/// navigation bars, and widgets marked edge-top or edge-bottom get padding
/// for the bars, so header and player bar backgrounds run under them.
/// Needs the setEdgeToEdge/getSafeInsets patch to GTK's ToplevelActivity.
pub fn edge_to_edge(window: &gtk::Window) {
    let provider = gtk::CssProvider::new();
    // The last rule drops blurred shadows: the phone's GPU drew Home's cards, lists and the bars at 25 fps with them, 60 without.
    gtk::style_context_add_provider_for_display(&WidgetExt::display(window), &provider, gtk::STYLE_PROVIDER_PRIORITY_APPLICATION + 2);
    window.connect_realize(move |window| {
        let Some(surface) = window.surface() else { return };
        let activity: std::rc::Rc<std::cell::RefCell<Option<jni::refs::Global<jni::objects::JObject<'static>>>>> = Default::default();
        let applied = std::cell::Cell::new([-1; 4]);
        let provider = provider.clone();
        let weak_surface = surface.downgrade();
        let update = std::rc::Rc::new(move || {
            let Some(surface) = weak_surface.upgrade() else { return };
            let surface = &surface;
            let Some(vm) = java_vm() else { return };
            let insets = vm.attach_current_thread(|env| -> Result<Option<[i32; 4]>, jni::errors::Error> {
                use jni::{jni_sig, jni_str};
                if activity.borrow().is_none() {
                    // SAFETY: the surface is a GdkAndroidToplevel; the result is a local ref or NULL.
                    let raw = unsafe { gdk_android_toplevel_get_activity(surface.as_ptr()) };
                    if raw.is_null() {
                        return Ok(None);
                    }
                    // SAFETY: a live local reference on this thread.
                    let local = unsafe { jni::objects::JObject::from_raw(env, raw) };
                    let global = env.new_global_ref(&local)?;
                    env.delete_local_ref(local);
                    env.call_method(&global, jni_str!("setEdgeToEdge"), jni_sig!("(Z)V"), &[jni::JValue::Bool(true)])?;
                    activity.replace(Some(global));
                }
                let activity = activity.borrow();
                let Some(activity) = activity.as_ref() else { return Ok(None) };
                let array = env.call_method(activity, jni_str!("getSafeInsets"), jni_sig!("()[I"), &[])?.l()?;
                let array = env.cast_local::<jni::objects::JIntArray>(array)?;
                let mut insets = [0; 4];
                array.get_region(env, 0, &mut insets)?;
                Ok(Some(insets))
            });
            let insets = match insets {
                Ok(Some(insets)) => insets,
                Ok(None) => return,
                Err(err) => {
                    tracing::warn!(%err, "edge-to-edge setup failed");
                    return;
                }
            };
            if applied.replace(insets) == insets {
                return;
            }
            // Physical pixels to GTK's logical ones.
            let scale = surface.scale().max(1.0);
            let [left, top, right, bottom] = insets.map(|px| (px as f64 / scale).round() as i32);
            tracing::debug!(left, top, right, bottom, "system bar insets");
            provider.load_from_string(&format!(
                "headerbar.edge-top, toolbarview.edge-top > .top-bar {{ padding-top: {top}px; }}\n\
                 .edge-bottom:not(toolbarview), toolbarview.edge-bottom > .bottom-bar {{ padding-bottom: {bottom}px; }}\n\
                 dialog.bottom-sheet bottom-sheet > sheet {{ padding-bottom: {bottom}px; }}\n\
                 .sheet-bottom-bar.edge-bottom, toolbarview.edge-bottom > .bottom-bar {{ background-color: var(--headerbar-bg-color); }}\n\
                 window.cover-bg-active .sheet-bottom-bar.edge-bottom, window.cover-bg-active toolbarview.edge-bottom > .bottom-bar {{ background-color: transparent; }}\n\
                 toastoverlay {{ padding-left: {left}px; padding-right: {right}px; }}\n\
                 .card, headerbar, .top-bar, .bottom-bar, list.boxed-list, list.boxed-list-separate > row, list.content {{ box-shadow: none; }}\n"
            ));
        });
        // Android can deliver new insets after the layout they belong to, on
        // rotation for one, so look again once things have settled.
        surface.connect_layout(move |_, _, _| {
            update();
            let update = update.clone();
            glib::timeout_add_local_once(std::time::Duration::from_millis(300), move || update());
        });
    });
}

/// Runs `f` with the app's Application object on an attached thread.
fn with_app<R>(f: impl FnOnce(&mut jni::Env, &jni::objects::JObject) -> Result<R, jni::errors::Error>) -> Option<R> {
    use jni::{jni_sig, jni_str};
    let vm = java_vm()?;
    let result = vm.attach_current_thread(|env| -> Result<R, jni::errors::Error> {
        let app = env
            .call_static_method(jni_str!("android/app/ActivityThread"), jni_str!("currentApplication"), jni_sig!("()Landroid/app/Application;"), &[])?
            .l()?;
        f(env, &app)
    });
    result.inspect_err(|err| tracing::warn!(%err, "JNI call failed")).ok()
}

/// The wallpaper accent Android 12+ derives, as 0xRRGGBB. Appearance treats
/// it like a cover color for when nothing plays.
pub fn material_you_accent() -> Option<u32> {
    use jni::{jni_sig, jni_str};
    with_app(|env, app| {
        let resources = env.call_method(app, jni_str!("getResources"), jni_sig!("()Landroid/content/res/Resources;"), &[])?.l()?;
        let null = jni::objects::JObject::null();
        let id = env.get_static_field(jni_str!("android/R$color"), jni_str!("system_accent1_500"), jni_sig!("I"))?.i()?;
        let argb = env
            .call_method(&resources, jni_str!("getColor"), jni_sig!("(ILandroid/content/res/Resources$Theme;)I"), &[jni::JValue::Int(id), jni::JValue::Object(&null)])?
            .i()?;
        Ok(argb as u32 & 0xff_ffff)
    })
}

/// Runs `f` with one of the app's own Java classes, such as
/// "dev.mixtapes.PlaybackService". It comes from the app's class loader,
/// which a native thread's FindClass does not search.
fn with_class<R>(name: &str, f: impl FnOnce(&mut jni::Env, &jni::objects::JObject, &jni::objects::JClass) -> Result<R, jni::errors::Error>) -> Option<R> {
    use jni::{jni_sig, jni_str};
    with_app(|env, app| {
        let loader = env.call_method(app, jni_str!("getClassLoader"), jni_sig!("()Ljava/lang/ClassLoader;"), &[])?.l()?;
        let name = env.new_string(name)?;
        let class = env.call_method(&loader, jni_str!("loadClass"), jni_sig!("(Ljava/lang/String;)Ljava/lang/Class;"), &[jni::JValue::Object(&name)])?.l()?;
        let class = env.cast_local::<jni::objects::JClass>(class)?;
        f(env, app, &class)
    })
}

fn with_service_class(f: impl FnOnce(&mut jni::Env, &jni::objects::JObject, &jni::objects::JClass) -> Result<(), jni::errors::Error>) {
    with_class("dev.mixtapes.PlaybackService", f);
}

/// PlaybackService.start or .stop.
fn playback_service(method: &'static jni::strings::JNIStr) {
    use jni::jni_sig;
    with_service_class(|env, app, class| {
        env.call_static_method(class, method, jni_sig!("(Landroid/content/Context;)V"), &[jni::JValue::Object(app)])?;
        Ok(())
    });
}

/// Let the activity draw once `window` has painted a frame. Until then Android keeps the splash screen up,
/// where an empty grey window showed for most of a second before.
pub fn reveal_after_first_frame(window: &gtk::Window) {
    use jni::{jni_sig, jni_str};
    let frames = std::cell::Cell::new(0);
    // A tick comes before each paint, so the second one follows the first painted frame.
    window.add_tick_callback(move |_, _| {
        frames.set(frames.get() + 1);
        if frames.get() < 2 {
            return glib::ControlFlow::Continue;
        }
        with_class("org.gtk.android.ToplevelActivity", |env, _, class| {
            env.call_static_method(class, jni_str!("markContentReady"), jni_sig!("()V"), &[])?;
            Ok(())
        });
        glib::ControlFlow::Break
    });
}

/// A predictive back gesture step: 0 started, 1 progressed, 2 cancelled, 3 invoked, and how far it went.
pub type BackEvent = (i32, f32);

static BACK_EVENTS: std::sync::OnceLock<(async_channel::Sender<BackEvent>, async_channel::Receiver<BackEvent>)> = std::sync::OnceLock::new();

/// ToplevelActivity's back callback. Runs on Android's main thread.
extern "system" fn native_back(_env: *mut jni::sys::JNIEnv, _class: jni::sys::jclass, phase: jni::sys::jint, progress: jni::sys::jfloat) {
    if let Some((tx, _)) = BACK_EVENTS.get() {
        let _ = tx.try_send((phase, progress));
    }
}

/// Take over the back gesture: its steps arrive on the returned channel, in order, back press included.
pub fn back_events() -> async_channel::Receiver<BackEvent> {
    use jni::jni_str;
    let (_, rx) = BACK_EVENTS.get_or_init(async_channel::unbounded);
    with_class("org.gtk.android.ToplevelActivity", |env, _, class| {
        // SAFETY: native_back takes (JNIEnv*, jclass, jint, jfloat) and returns void, as "(IF)V" says.
        let method = unsafe { jni::NativeMethod::from_raw_parts(jni_str!("nativeBack"), jni_str!("(IF)V"), native_back as *mut std::ffi::c_void) };
        // SAFETY: the method table above is valid.
        unsafe { env.register_native_methods(class, &[method]) }
    });
    rx.clone()
}

unsafe extern "C" {
    /// From android/patches/libadwaita-navigation-view-drive-back-gesture.patch.
    fn adw_navigation_view_drive_back_gesture(view: *mut adw::ffi::AdwNavigationView, phase: std::ffi::c_int, progress: f64) -> glib::ffi::gboolean;
    fn adw_bottom_sheet_drive_back_gesture(sheet: *mut adw::ffi::AdwBottomSheet, phase: std::ffi::c_int, progress: f64) -> glib::ffi::gboolean;
}

/// What a back gesture moves: a page that pops, or a sheet that lowers and closes.
#[derive(Clone)]
pub enum BackTarget {
    Page(adw::NavigationView),
    Sheet(adw::BottomSheet),
}

impl BackTarget {
    /// Play a step of the gesture: 0 begin, 1 update, 2 cancel, 3 commit. For 0, whether it began.
    pub fn drive(&self, phase: i32, progress: f64) -> bool {
        use glib::translate::ToGlibPtr;
        // SAFETY: the widgets are alive, and the functions only read and animate them.
        unsafe {
            match self {
                Self::Page(view) => adw_navigation_view_drive_back_gesture(view.to_glib_none().0, phase, progress) != 0,
                Self::Sheet(sheet) => adw_bottom_sheet_drive_back_gesture(sheet.to_glib_none().0, phase, progress) != 0,
            }
        }
    }
}

/// The bottom sheet a dialog shows itself in on a narrow window, if it does.
pub fn dialog_sheet(dialog: &adw::Dialog) -> Option<adw::BottomSheet> {
    use gtk::prelude::*;
    fn find(widget: &gtk::Widget) -> Option<adw::BottomSheet> {
        if let Some(sheet) = widget.downcast_ref::<adw::BottomSheet>() {
            return Some(sheet.clone());
        }
        let mut child = widget.first_child();
        while let Some(c) = child {
            if let Some(found) = find(&c) {
                return Some(found);
            }
            child = c.next_sibling();
        }
        None
    }
    // The sheet holds the dialog, or the dialog holds the sheet, depending on the libadwaita version.
    find(dialog.upcast_ref()).or_else(|| dialog.ancestor(adw::BottomSheet::static_type()).and_downcast())
}

/// Whether the app takes the back gesture itself. Without it Android plays its predictive back-to-home animation.
pub fn set_back_handled(handled: bool) {
    use jni::{jni_sig, jni_str};
    with_class("org.gtk.android.ToplevelActivity", |env, _, class| {
        env.call_static_method(class, jni_str!("setBackHandled"), jni_sig!("(Z)V"), &[jni::JValue::Bool(handled)])?;
        Ok(())
    });
}

/// Leave for the home screen and keep the window, as back does in other music apps.
pub fn move_to_back() {
    use jni::{jni_sig, jni_str};
    with_class("org.gtk.android.ToplevelActivity", |env, _, class| {
        env.call_static_method(class, jni_str!("moveCurrentToBack"), jni_sig!("()V"), &[])?;
        Ok(())
    });
}

/// The real folder behind one picked in Android's folder picker. The picker hands back a content URI, and its
/// path part, like /tree/primary:Music, names no folder on disk.
pub fn picked_folder(file: &gtk::gio::File) -> Option<std::path::PathBuf> {
    use gtk::prelude::FileExt;
    let path = file.path()?;
    let text = path.to_string_lossy();
    let Some(tree) = text.strip_prefix("/tree/") else { return Some(path) };
    let id = tree.rsplit_once("/document/").map_or(tree, |(_, id)| id);
    if let Some(raw) = id.strip_prefix("raw:") {
        return Some(raw.into());
    }
    if !file.uri().starts_with("content://com.android.externalstorage.documents/") {
        return None;
    }
    let (volume, rest) = id.split_once(':')?;
    let root = if volume == "primary" { "/storage/emulated/0".to_owned() } else { format!("/storage/{volume}") };
    Some(std::path::Path::new(&root).join(rest))
}

/// Whether the app may write anywhere on shared storage. Without it, opens the settings page to allow it.
pub fn all_files_access() -> bool {
    use jni::{jni_sig, jni_str};
    with_class("dev.mixtapes.Storage", |env, app, class| {
        env.call_static_method(class, jni_str!("allFilesAccess"), jni_sig!("(Landroid/content/Context;)Z"), &[jni::JValue::Object(app)])?.z()
    })
    .unwrap_or(false)
}

/// A button the media session passed on. Runs on Android's main thread.
extern "system" fn native_command(_env: *mut jni::sys::JNIEnv, _class: jni::sys::jclass, command: jni::sys::jint, arg: jni::sys::jlong) {
    crate::mpris::android_command(command, arg);
}

/// Hook PlaybackService.nativeCommand up to native_command.
pub fn register_media_commands() {
    use jni::jni_str;
    with_service_class(|env, _, class| {
        // SAFETY: native_command takes (JNIEnv*, jclass, jint, jlong) and returns void, as "(IJ)V" says.
        let method = unsafe { jni::NativeMethod::from_raw_parts(jni_str!("nativeCommand"), jni_str!("(IJ)V"), native_command as *mut std::ffi::c_void) };
        // SAFETY: the method table above is valid.
        unsafe { env.register_native_methods(class, &[method]) }
    });
}

/// LoginActivity's events, numbered as in LoginActivity.java, for the GTK thread.
static LOGIN_EVENTS: std::sync::OnceLock<(async_channel::Sender<i32>, async_channel::Receiver<i32>)> = std::sync::OnceLock::new();

fn login_channel() -> &'static (async_channel::Sender<i32>, async_channel::Receiver<i32>) {
    LOGIN_EVENTS.get_or_init(async_channel::unbounded)
}

/// The sign-in page reached YouTube Music, or closed. Runs on Android's main thread.
extern "system" fn native_login_event(_env: *mut jni::sys::JNIEnv, _class: jni::sys::jclass, event: jni::sys::jint) {
    let _ = login_channel().0.try_send(event);
}

/// Open LoginActivity. Its events arrive on the returned channel: 0 signed in, 1 closed.
pub fn open_login() -> async_channel::Receiver<i32> {
    use jni::{jni_sig, jni_str};
    let events = login_channel().1.clone();
    // Events from an earlier sign-in that nobody read.
    while events.try_recv().is_ok() {}
    with_class("dev.mixtapes.LoginActivity", |env, app, class| {
        // SAFETY: native_login_event takes (JNIEnv*, jclass, jint) and returns void, as "(I)V" says.
        let method = unsafe { jni::NativeMethod::from_raw_parts(jni_str!("nativeLoginEvent"), jni_str!("(I)V"), native_login_event as *mut std::ffi::c_void) };
        // SAFETY: the method table above is valid.
        unsafe { env.register_native_methods(class, &[method])? };
        env.call_static_method(class, jni_str!("open"), jni_sig!("(Landroid/content/Context;)V"), &[jni::JValue::Object(app)])?;
        Ok(())
    });
    events
}

/// The cookies and user agent the sign-in page ended with.
pub fn take_login_session() -> Option<(String, String)> {
    use jni::{jni_sig, jni_str};
    with_class("dev.mixtapes.LoginActivity", |env, _, class| {
        let array = env.call_static_method(class, jni_str!("takeSession"), jni_sig!("()[Ljava/lang/String;"), &[])?.l()?;
        let array = env.cast_local::<jni::objects::JObjectArray>(array)?;
        let mut read = |index| -> Result<String, jni::errors::Error> {
            let item = array.get_element(env, index)?;
            let item = env.cast_local::<jni::objects::JString>(item)?;
            item.try_to_string(env)
        };
        Ok((read(0)?, read(1)?))
    })
}

/// What the media session shows.
pub struct MediaState<'a> {
    pub title: &'a str,
    pub artist: &'a str,
    pub album: &'a str,
    /// A local file, or empty.
    pub art: &'a str,
    pub duration_ms: i64,
    /// 0 stopped, 1 playing, 2 paused, 3 loading.
    pub status: i32,
    pub position_ms: i64,
    pub can_previous: bool,
    pub can_next: bool,
}

pub fn media_update(media: &MediaState) {
    use jni::{jni_sig, jni_str};
    with_service_class(|env, app, class| {
        let title = env.new_string(media.title)?;
        let artist = env.new_string(media.artist)?;
        let album = env.new_string(media.album)?;
        let art = env.new_string(media.art)?;
        env.call_static_method(
            class,
            jni_str!("update"),
            jni_sig!("(Landroid/content/Context;Ljava/lang/String;Ljava/lang/String;Ljava/lang/String;Ljava/lang/String;JIJZZ)V"),
            &[
                jni::JValue::Object(app),
                jni::JValue::Object(&title),
                jni::JValue::Object(&artist),
                jni::JValue::Object(&album),
                jni::JValue::Object(&art),
                jni::JValue::Long(media.duration_ms),
                jni::JValue::Int(media.status),
                jni::JValue::Long(media.position_ms),
                jni::JValue::Bool(media.can_previous),
                jni::JValue::Bool(media.can_next),
            ],
        )?;
        Ok(())
    });
}

/// Android cuts the network of a background app and freezes it soon after
/// the screen locks. A foreground service holds the app in the foreground
/// state while it plays, and for a while after a pause.
pub fn keep_alive_while_playing(state: &crate::state::PlayerState) {
    use crate::model::PlaybackStatus;
    use jni::jni_str;
    use std::{cell::{Cell, RefCell}, rc::Rc};
    let running = Rc::new(Cell::new(false));
    // A restored queue gets the notification once, so its controls show before the first play.
    let restored = Rc::new(Cell::new(false));
    let stop_timer: Rc<RefCell<Option<glib::SourceId>>> = Default::default();
    let schedule_stop = {
        let (running, stop_timer) = (running.clone(), stop_timer.clone());
        move |delay: u32| {
            if !running.get() || stop_timer.borrow().is_some() {
                return;
            }
            let (running, timer) = (running.clone(), stop_timer.clone());
            let id = glib::timeout_add_seconds_local_once(delay, move || {
                timer.take();
                running.set(false);
                playback_service(jni_str!("stop"));
            });
            stop_timer.replace(Some(id));
        }
    };
    let refresh = move |state: &crate::state::PlayerState| match state.status() {
        PlaybackStatus::Playing | PlaybackStatus::Loading => {
            restored.set(true);
            if let Some(id) = stop_timer.take() {
                id.remove();
            }
            if !running.replace(true) {
                playback_service(jni_str!("start"));
            }
        }
        status => {
            if !restored.get() && !running.get() && !state.video_id().is_empty() {
                restored.set(true);
                running.set(true);
                playback_service(jni_str!("start"));
                schedule_stop(600);
                return;
            }
            schedule_stop(if status == PlaybackStatus::Paused { 600 } else { 30 });
        }
    };
    let refresh = Rc::new(refresh);
    refresh(state);
    for name in ["status", "video-id"] {
        let refresh = refresh.clone();
        state.connect_notify_local(Some(name), move |state, _| refresh(state));
    }
}

/// playbin finds reqwesthttpsrc for https URIs once it is registered.
pub fn register_gst_plugins() {
    if let Err(err) = gstreqwest::plugin_register_static() {
        tracing::warn!(%err, "reqwesthttpsrc not registered");
    }
}

#[link(name = "log")]
unsafe extern "C" {
    fn __android_log_write(prio: c_int, tag: *const c_char, text: *const c_char) -> c_int;
}

/// Android sends stdout and stderr to /dev/null. Both go through a pipe into
/// logcat instead, so tracing output, eprintln and panics show up there.
fn send_output_to_logcat() {
    use std::io::BufRead;
    use std::os::fd::FromRawFd;
    let mut fds = [0; 2];
    // SAFETY: plain pipe and dup2 on fds this function owns.
    unsafe {
        if libc::pipe(fds.as_mut_ptr()) != 0 {
            return;
        }
        libc::dup2(fds[1], 1);
        libc::dup2(fds[1], 2);
        libc::close(fds[1]);
    }
    // SAFETY: fds[0] is the pipe's read end and nothing else owns it.
    let reader = std::io::BufReader::new(unsafe { std::fs::File::from_raw_fd(fds[0]) });
    let _ = std::thread::Builder::new().name("logcat".into()).spawn(move || {
        const ANDROID_LOG_INFO: c_int = 4;
        for line in reader.lines().map_while(Result::ok) {
            let text = std::ffi::CString::new(line.replace('\0', "")).unwrap_or_default();
            // SAFETY: both strings are NUL-terminated and outlive the call.
            unsafe { __android_log_write(ANDROID_LOG_INFO, c"Mixtapes".as_ptr(), text.as_ptr()) };
        }
    });
}

#[unsafe(no_mangle)]
pub extern "C" fn mixtapes_android_main(_argc: c_int, _argv: *mut *mut c_char) -> c_int {
    // SAFETY: no other thread exists yet. Logcat shows escape codes as text.
    unsafe { std::env::set_var("NO_COLOR", "1") };
    if cfg!(debug_assertions) && std::env::var_os("RUST_LOG").is_none() {
        // SAFETY: as above.
        unsafe { std::env::set_var("RUST_LOG", "mixtapes=debug,rustls_platform_verifier=debug") };
    }
    if cfg!(debug_assertions) && std::env::var_os("GST_DEBUG").is_none() {
        // SAFETY: as above. Requests, seeks and demuxer seeks, for the #89 port.
        unsafe {
            std::env::set_var("GST_DEBUG", "reqwesthttpsrc:5,matroskademux:4,basesrc:4,playsink:4,openslessink:4");
            std::env::set_var("GST_DEBUG_NO_COLOR", "1");
        }
    }
    if let Some(package) = package_name() {
        point_cache_at_app_dir(&package);
        configure_fonts(&package);
    }
    point_openssl_at_bundle();
    send_output_to_logcat();
    init_tls_verifier();
    crate::main().get().into()
}
