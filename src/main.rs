//! Mixtapes entry point.
//!
//! Boot order matters and mirrors src/main.py:
//! 1. process tunables (malloc arenas, fd limit) before any thread exists,
//! 2. logging and the GSK renderer preference before GTK loads,
//! 3. GStreamer init, the tokio runtime and the audio thread,
//! 4. the libadwaita application, which owns the GTK main loop.

// Release builds on Windows open no console window next to the app.
#![cfg_attr(all(windows, not(debug_assertions)), windows_subsystem = "windows")]

// First, so every module below sees tr! and its siblings.
#[macro_use]
mod i18n;

#[cfg(target_os = "android")]
mod android;
mod audio;
mod bootstrap;
mod demo;
mod discord;
mod downloads;
mod local_library;
mod lyrics;
#[cfg(target_os = "macos")]
mod macos;
mod model;
// MPRIS on Linux, Now Playing on macOS. Elsewhere the same two calls land in smtc.rs.
#[cfg_attr(target_os = "macos", path = "now_playing.rs")]
#[cfg_attr(not(any(target_os = "linux", target_os = "macos")), path = "smtc.rs")]
mod mpris;
#[cfg(target_os = "linux")]
mod ducking;
#[cfg(target_os = "linux")]
mod inhibit;
mod net;
mod paths;
mod player;
mod presence;
mod queue;
#[cfg(all(target_os = "linux", any(target_arch = "aarch64", target_arch = "x86_64")))]
mod sampler;
mod scrobbler;
mod session;
mod state;
mod tray;
mod ui;

use std::cell::RefCell;
use std::rc::Rc;
use std::sync::Arc;
use std::time::Duration;

use adw::prelude::*;
use gtk::{gdk, gio, glib};

use crate::mpris::Mpris;
use crate::paths::Paths;
use crate::player::Player;
use crate::ui::window::MainWindow;

const APP_ID: &str = "com.pocoguy.Muse";
const APP_NAME: &str = "Mixtapes";

/// Everything the UI layer receives. Cloned into signal handlers as `Rc`.
pub struct App {
    pub player: Rc<Player>,
    pub net: net::NetHandle,
    /// Offline downloads: the library on disk and the queue filling it.
    pub downloads: Arc<downloads::Downloads>,
    /// Handed to the window, which pumps it on the GTK thread.
    pub download_events: RefCell<Option<async_channel::Receiver<downloads::Event>>>,
    pub paths: Paths,
    pub demo: Option<demo::Demo>,
    pub window: RefCell<Option<Rc<MainWindow>>>,
    /// System media controls. None when the bus name could not be taken.
    pub mpris: RefCell<Option<Rc<Mpris>>>,
    /// Last.fm and ListenBrainz. Idle until a service is connected in Preferences.
    pub scrobbler: Arc<scrobbler::Scrobbler>,
    /// Lyrics providers, their cache and the display prefs.
    pub lyrics: lyrics::Lyrics,
    /// Discord Rich Presence. A no-op while Discord is not running.
    pub discord: discord::Discord,
    /// Playlists and likes kept on this device, for listeners without an account.
    pub local: Arc<local_library::LocalLibrary>,
}

fn main() -> glib::ExitCode {
    bootstrap::cap_malloc_arenas();
    bootstrap::raise_fd_limit();
    bootstrap::prefer_bundled_programs();
    bootstrap::use_bundled_runtime();
    bootstrap::use_bundled_fonts();
    bootstrap::enable_gpu_rendering();
    bootstrap::set_app_user_model_id();
    bootstrap::register_link_scheme();

    let paths = Paths::discover();
    bootstrap::init_logging(&paths);
    #[cfg(target_os = "macos")]
    {
        macos::use_keychain_roots(&paths.cache_dir);
        macos::listen_for_links();
    }
    bootstrap::apply_gsk_renderer_pref(&paths);
    i18n::init(&paths);

    // The stylesheet and icons, compiled in by build.rs.
    if let Err(err) = gio::resources_register_include!("mixtapes.gresource") {
        eprintln!("resource bundle failed to load: {err}");
        return glib::ExitCode::FAILURE;
    }
    glib::set_application_name(APP_NAME);
    if let Err(err) = gst::init() {
        eprintln!("GStreamer init failed: {err}");
        return glib::ExitCode::FAILURE;
    }
    #[cfg(target_os = "android")]
    {
        android::load_gst_plugins();
        android::register_gst_plugins();
    }

    // Network runtime. Worker threads only run reqwest, yt-dlp subprocesses and file IO.
    let runtime = match tokio::runtime::Builder::new_multi_thread()
        .worker_threads(4)
        .thread_name("mixtapes-net")
        .enable_all()
        .build()
    {
        Ok(rt) => rt,
        Err(err) => {
            eprintln!("tokio runtime failed: {err}");
            return glib::ExitCode::FAILURE;
        }
    };

    net::offline::init(&paths);
    let mut net = match net::NetHandle::new(runtime.handle().clone(), &paths) {
        Ok(net) => net,
        Err(err) => {
            eprintln!("network client failed: {err:#}");
            return glib::ExitCode::FAILURE;
        }
    };
    let demo = demo::from_env();
    if let Some(demo) = &demo {
        let inner = net.resolver().clone();
        net = net.with_resolver(Arc::new(net::stream::DemoResolver::new(inner, demo.uris.clone())));
    }

    let (audio, audio_events) = match audio::spawn() {
        Ok(pair) => pair,
        Err(err) => {
            eprintln!("audio engine failed: {err:#}");
            return glib::ExitCode::FAILURE;
        }
    };

    net::twins::init(&paths);
    net::loudness::init(&paths);
    let lyrics = lyrics::Lyrics::new(&paths, net.client().http().clone(), net.client().clone());
    let (downloads, download_events) = downloads::Downloads::new(paths.clone(), net.clone(), lyrics.clone());
    // A demo run plays scratch tracks. MIXTAPES_DEMO_PRESENCE=1 lets them through on purpose.
    let publish = demo.is_none() || std::env::var_os("MIXTAPES_DEMO_PRESENCE").is_some();
    let scrobbler = scrobbler::Scrobbler::start(&paths, runtime.handle());
    scrobbler.set_muted(!publish);
    let local = local_library::LocalLibrary::open(&paths);
    let app_ctx = Rc::new(App {
        player: Player::new(net.clone(), downloads.clone(), local.clone(), audio, audio_events, &paths),
        local,
        net,
        downloads,
        download_events: RefCell::new(Some(download_events)),
        scrobbler,
        lyrics,
        discord: discord::Discord::new(publish && discord::enabled_pref(&paths.read_prefs())),
        paths,
        demo,
        window: RefCell::new(None),
        mpris: RefCell::new(None),
    });

    let app = adw::Application::builder()
        .application_id(APP_ID)
        // A demo run is its own instance. As a unique application it handed off to
        // whatever Mixtapes was already open and exited, so testing meant closing
        // the instance the listener was using.
        // HANDLES_OPEN: `mixtapes <link>` hands the link to the running window.
        .flags(if app_ctx.demo.is_some() { gio::ApplicationFlags::NON_UNIQUE } else { gio::ApplicationFlags::FLAGS_NONE } | gio::ApplicationFlags::HANDLES_OPEN)
        .build();

    app.connect_startup(glib::clone!(
        #[strong]
        app_ctx,
        move |_app| {
            #[cfg(target_os = "macos")]
            {
                macos::install(_app);
                macos::install_menu(_app, &app_ctx.player);
            }
            on_startup(&app_ctx);
            #[cfg(target_os = "linux")]
            inhibit::start(_app, &app_ctx);
        }
    ));
    app.connect_activate(glib::clone!(
        #[strong]
        app_ctx,
        move |app| on_activate(app, &app_ctx)
    ));
    app.connect_open(glib::clone!(
        #[strong]
        app_ctx,
        move |app, files, _| {
            on_activate(app, &app_ctx);
            let Some(window) = app_ctx.window.borrow().clone() else { return };
            for file in files {
                let uri = file.uri();
                if !window.open_link(&uri) {
                    tracing::warn!(%uri, "not a YouTube link");
                }
            }
        }
    ));
    app.connect_shutdown(glib::clone!(
        #[strong]
        app_ctx,
        move |_| {
            tracing::info!("shutting down");
            if let Some(mpris) = app_ctx.mpris.borrow_mut().take() {
                mpris.shutdown();
            }
            tray::stop();
            app_ctx.scrobbler.stop();
            app_ctx.discord.stop();
            app_ctx.player.shutdown();
        }
    ));

    let code = app.run();
    runtime.shutdown_timeout(Duration::from_secs(2));
    code
}

fn on_startup(ctx: &Rc<App>) {
    if let Some(display) = gdk::Display::default() {
        let theme = gtk::IconTheme::for_display(&display);
        // GTK looks under <path>/scalable/actions and so on, so the path names the theme folder.
        theme.add_resource_path("/com/pocoguy/muse/icons/hicolor");
    }
    gtk::Window::set_default_icon_name(APP_ID);
    ui::load_css();
    ui::cover::init_disk_cache(&ctx.paths.cache_dir);
    let (downloaded, cached, extract) = (ctx.downloads.clone(), ctx.downloads.clone(), ctx.downloads.clone());
    ui::cover::set_track_art_lookup(move |id| downloaded.is_downloaded(id), move |id| cached.cached_cover(id), move |id| extract.extract_cover(id));

    // Event pumps must attach to the running GTK main context.
    ctx.player.start();
    let prefs = ctx.paths.read_prefs();
    if !prefs.get("force_offline").and_then(|v| v.as_bool()).unwrap_or(false) {
        ctx.player.fill_liked_stubs();
    }
    ctx.player.restore_session(prefs.get("autoplay_on_start").and_then(|v| v.as_bool()).unwrap_or(false));
    ctx.mpris.replace(Some(Mpris::start(ctx)));
    tray::start(ctx);
    presence::wire(ctx);
    #[cfg(target_os = "linux")]
    ducking::start(ctx);
    tracing::info!(auth = ?ctx.net.client().auth_state(), "core started");
}

fn on_activate(app: &adw::Application, ctx: &Rc<App>) {
    if let Some(window) = app.active_window() {
        window.present();
        return;
    }
    let window = MainWindow::new(app, ctx);
    ctx.window.replace(Some(window.clone()));
    if let Some(demo) = &ctx.demo {
        demo::install(demo, ctx, &window);
    }
    window.present();
    tracing::info!("main window presented");
    if ctx.demo.is_none() {
        let (window, ctx) = (Rc::downgrade(&window), ctx.clone());
        glib::timeout_add_local_once(Duration::from_millis(700), move || {
            if let Some(window) = window.upgrade() {
                window.welcome_or_release_notes(&ctx);
            }
        });
    }
}
