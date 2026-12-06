//! The preferences dialog. Port of show_preferences and its group builders in
//! ui/window.py. Every switch writes the prefs.json both apps share and
//! applies the change live where Python did.

use std::cell::Cell;
use std::rc::Rc;
use std::time::{Duration, Instant};

use adw::prelude::*;
use gtk::{gdk, glib};
use serde_json::Value;

use crate::App;
use crate::discord::{STATUS_DISPLAY_DEFAULT, STATUS_DISPLAY_KEYS};
use crate::downloads::naming;
use crate::scrobbler::{SERVICES, Service};
use crate::ui::cover::load_texture;
use crate::ui::window::{AppearancePref, MainWindow};

// The labels in these tables are translated where a row shows them. Bare brand names stay as they are.
const RENDERERS: [(&str, &str); 5] = [("default", tr_noop!("Default (recommended)")), ("ngl", "NGL"), ("gl", tr_noop!("Legacy GL")), ("vulkan", "Vulkan"), ("cairo", tr_noop!("Cairo (Software)"))];

/// The renderers this platform's GTK has. Its macOS build has no Vulkan.
fn renderers() -> Vec<(&'static str, &'static str)> {
    RENDERERS.into_iter().filter(|(key, _)| !(cfg!(target_os = "macos") && *key == "vulkan")).collect()
}
const HISTORY_MODES: [(&str, &str); 3] = [("immediate", tr_noop!("Immediately")), ("after_30s", tr_noop!("After 30 seconds")), ("never", tr_noop!("Never"))];
const FORMAT_LABELS: [&str; 5] = [tr_noop!("Opus (smallest)"), tr_noop!("MP3 (universal)"), tr_noop!("M4A (Apple)"), tr_noop!("FLAC (lossless)"), tr_noop!("OGG (Vorbis)")];
const STRUCTURE_LABELS: [&str; 3] = [tr_noop!("Artist / Album / Song"), tr_noop!("Artist / Song"), tr_noop!("No folders")];
const DISPLAY_LABELS: [&str; 3] = [tr_noop!("App Name (Mixtapes)"), tr_noop!("Artist"), tr_noop!("Song Title")];
/// How long the Last.fm approval dialog waits for the browser.
const LASTFM_APPROVAL_WINDOW: Duration = Duration::from_secs(300);
const LASTFM_POLL: Duration = Duration::from_secs(2);

pub fn present(win: &Rc<MainWindow>, ctx: &Rc<App>) -> adw::PreferencesDialog {
    let dialog = adw::PreferencesDialog::new();

    let general = adw::PreferencesPage::builder().name("general").title(tr!("General")).icon_name("preferences-system-symbolic").build();
    general.add(&account_group(win, ctx, &dialog));
    general.add(&playback_group(win, ctx));
    general.add(&downloads_group(win, ctx));
    general.add(&updates_group(ctx));
    if let Some(group) = language_group(win, ctx) {
        general.add(&group);
    }
    dialog.add(&general);

    let appearance = adw::PreferencesPage::builder().name("appearance").title(tr!("Appearance")).icon_name("preferences-desktop-appearance-symbolic").build();
    appearance.add(&appearance_group(win, ctx));
    appearance.add(&layout_group(win, ctx));
    appearance.add(&visualizer_group(win, ctx));
    dialog.add(&appearance);

    let lyrics = crate::ui::preferences_lyrics::build_page(win, ctx);
    dialog.add(&lyrics);

    let services = adw::PreferencesPage::builder().name("services").title(tr!("Services")).icon_name("network-workgroup-symbolic").build();
    services.add(&discord_group(ctx));
    services.add(&scrobbler_group(win, ctx, &dialog));
    dialog.add(&services);

    let advanced = adw::PreferencesPage::builder().name("advanced").title(tr!("Advanced")).icon_name("applications-engineering-symbolic").build();
    advanced.add(&troubleshooting_group(win, ctx));
    // Last on the last page, away from everything a listener changes often.
    advanced.add(&reset_group(win, ctx));
    dialog.add(&advanced);

    fit_phone_width(&dialog, &[&general, &appearance, &lyrics, &services, &advanced]);
    dialog.present(Some(win.window()));
    dialog
}

/// On a phone a drop-down row beside a wrapped description cut its value to
/// a letter or two ("Im…"). Narrow, the description goes so the value fits,
/// and the download folder moves up into its group's description.
fn fit_phone_width(dialog: &adw::PreferencesDialog, pages: &[&adw::PreferencesPage]) {
    let condition = adw::BreakpointCondition::parse("max-width: 500sp").expect("valid breakpoint");
    let breakpoint = adw::Breakpoint::new(condition);
    let mut stack: Vec<gtk::Widget> = pages.iter().map(|p| (*p).clone().upcast()).collect();
    while let Some(widget) = stack.pop() {
        if let Some(row) = widget.downcast_ref::<adw::ComboRow>() {
            // A row that already shows its value as the subtitle is left as it is.
            if !row.uses_subtitle() && !row.subtitle().is_some_and(|s| s.is_empty()) {
                breakpoint.add_setter(row, "subtitle", Some(&"".to_value()));
            }
        }
        if let Some(group) = widget.downcast_ref::<adw::PreferencesGroup>() {
            if let Some(narrow) = unsafe { group.data::<String>(NARROW_DESCRIPTION) } {
                let narrow = unsafe { narrow.as_ref() }.clone();
                breakpoint.add_setter(group, "description", Some(&narrow.to_value()));
            }
        }
        let mut child = widget.first_child();
        while let Some(c) = child {
            child = c.next_sibling();
            stack.push(c);
        }
    }
    dialog.add_breakpoint(breakpoint);
    dialog.add_css_class("mx-preferences");
}

/// Group data key: the description a group takes on a phone.
const NARROW_DESCRIPTION: &str = "mx-narrow-description";

// -- small builders ---------------------------------------------------------

pub(crate) fn save(ctx: &App, key: &str, value: impl Into<Value>) {
    let value = value.into();
    ctx.paths.update_prefs(|p| {
        p.insert(key.to_owned(), value);
    });
}

pub(crate) fn pref_bool(ctx: &App, key: &str, default: bool) -> bool {
    ctx.paths.read_prefs().get(key).and_then(Value::as_bool).unwrap_or(default)
}

fn pref_str(ctx: &App, key: &str, default: &str) -> String {
    ctx.paths.read_prefs().get(key).and_then(Value::as_str).unwrap_or(default).to_owned()
}

pub(crate) fn switch_row(title: &str, subtitle: &str, active: bool) -> adw::SwitchRow {
    adw::SwitchRow::builder().title(title).subtitle(subtitle).active(active).build()
}

/// A combo row over fixed labels with `selected` already in place, so
/// connecting afterwards never fires for the initial value.
pub(super) fn combo_row(title: &str, subtitle: &str, labels: &[impl AsRef<str>], selected: usize) -> adw::ComboRow {
    let labels: Vec<&str> = labels.iter().map(AsRef::as_ref).collect();
    let row = adw::ComboRow::builder().title(title).subtitle(subtitle).model(&gtk::StringList::new(&labels)).build();
    row.set_selected(selected as u32);
    row
}

/// The labels of a const table in the listener's language, for `combo_row`.
pub(super) fn translated(labels: &[&str]) -> Vec<String> {
    labels.iter().map(|label| crate::i18n::gettext(label)).collect()
}

/// A numeric setting: title and subtitle on top, the slider across the full
/// row beneath, so a narrow window leaves the text room to breathe.
pub(super) fn scale_row(title: &str, subtitle: &str, (min, max, step): (f64, f64, f64), value: f64, digits: i32) -> (adw::PreferencesRow, gtk::Scale) {
    let row = adw::PreferencesRow::builder().title(title).activatable(false).build();
    let content = gtk::Box::builder().orientation(gtk::Orientation::Vertical).spacing(2).margin_top(8).margin_bottom(4).margin_start(12).margin_end(12).build();
    content.append(&gtk::Label::builder().label(title).xalign(0.0).wrap(true).css_classes(["title"]).build());
    if !subtitle.is_empty() {
        content.append(&gtk::Label::builder().label(subtitle).xalign(0.0).wrap(true).css_classes(["subtitle"]).build());
    }
    let scale = gtk::Scale::with_range(gtk::Orientation::Horizontal, min, max, step);
    scale.set_value(value);
    scale.set_draw_value(true);
    scale.set_value_pos(gtk::PositionType::Right);
    scale.set_digits(digits);
    scale.set_hexpand(true);
    content.append(&scale);
    row.set_child(Some(&content));
    row.add_css_class("scale-row");
    (row, scale)
}

// -- account ------------------------------------------------------------------

fn account_group(win: &Rc<MainWindow>, ctx: &Rc<App>, dialog: &adw::PreferencesDialog) -> adw::PreferencesGroup {
    let group = adw::PreferencesGroup::builder().title(tr!("Account")).build();
    let row = adw::ActionRow::new();
    let avatar = adw::Avatar::new(40, None, false);
    row.add_prefix(&avatar);

    let state = ctx.player.state();
    let authed = state.authenticated();
    let button = gtk::Button::builder().label(if authed { tr!("Sign Out") } else { tr!("Sign In") }).valign(gtk::Align::Center).build();
    button.add_css_class(if authed { "destructive-action" } else { "suggested-action" });
    {
        let dialog = dialog.downgrade();
        let win = Rc::downgrade(win);
        button.connect_clicked(move |_| {
            if let Some(dialog) = dialog.upgrade() {
                dialog.close();
            }
            let Some(win) = win.upgrade() else { return };
            if authed {
                // The auth watcher clears the library and offers the login dialog again.
                let _ = gtk::prelude::WidgetExt::activate_action(win.window(), "win.logout", None);
            } else {
                win.show_login();
            }
        });
    }
    row.add_suffix(&button);

    if !authed {
        row.set_title(&tr!("Not signed in"));
        row.set_subtitle(&tr!("Sign in to YouTube Music to access your library. Playlists and likes stay on this device until then."));
        group.add(&row);
        return group;
    }

    let name = state.account_name();
    let name = if name.is_empty() { tr!("Signed in") } else { name };
    let handle = state.account_handle();
    let handle = if handle.is_empty() { tr!("YouTube Music account") } else { handle };
    row.set_title(&glib::markup_escape_text(&name));
    row.set_subtitle(&glib::markup_escape_text(&handle));
    avatar.set_text(Some(&name));
    avatar.set_show_initials(true);
    let photo = state.account_photo_url();
    if !photo.is_empty() {
        let net = ctx.net.clone();
        let avatar = avatar.downgrade();
        glib::spawn_future_local(async move {
            let texture = load_texture(&net, &photo, None).await;
            if let (Some(avatar), Some(texture)) = (avatar.upgrade(), texture) {
                avatar.set_custom_image(Some(texture.upcast_ref::<gdk::Paintable>()));
            }
        });
    }
    group.add(&row);
    group.add(&channel_row(win, ctx, AccountRow { row: row.clone(), avatar: avatar.clone() }));
    group
}

/// The signed-in account's row, so a channel switch can redraw it.
#[derive(Clone)]
struct AccountRow {
    row: adw::ActionRow,
    avatar: adw::Avatar,
}

impl AccountRow {
    fn show(&self, ctx: &Rc<App>, info: &crate::net::ytmusic::AccountInfo) {
        let name = if info.name.is_empty() { tr!("Signed in") } else { info.name.clone() };
        self.row.set_title(&glib::markup_escape_text(&name));
        self.row.set_subtitle(&glib::markup_escape_text(&info.handle.clone().filter(|h| !h.is_empty()).unwrap_or_else(|| tr!("YouTube Music account"))));
        self.avatar.set_text(Some(&name));
        self.avatar.set_show_initials(true);
        self.avatar.set_custom_image(None::<&gdk::Paintable>);
        if let Some(photo) = info.photo_url.clone() {
            let (net, avatar) = (ctx.net.clone(), self.avatar.downgrade());
            glib::spawn_future_local(async move {
                if let (Some(avatar), Some(texture)) = (avatar.upgrade(), load_texture(&net, &photo, None).await) {
                    avatar.set_custom_image(Some(texture.upcast_ref::<gdk::Paintable>()));
                }
            });
        }
    }
}

/// Page id and check mark per channel row.
type ChannelChecks = Rc<std::cell::RefCell<Vec<(Option<String>, gtk::Image)>>>;

/// The channels of the signed-in account, for listeners whose library sits on
/// a brand account rather than the Google account itself.
fn channel_row(win: &Rc<MainWindow>, ctx: &Rc<App>, account_row: AccountRow) -> adw::ExpanderRow {
    let expander = adw::ExpanderRow::builder().title(tr!("Channel")).subtitle(tr!("Loading channels…")).build();
    let client = ctx.net.client().clone();
    let handle = ctx.net.spawn(async move { client.accounts().await });
    let (expander_w, win, ctx) = (expander.downgrade(), Rc::downgrade(win), ctx.clone());
    glib::spawn_future_local(async move {
        let outcome = handle.await;
        let Some(expander) = expander_w.upgrade() else { return };
        let accounts = match outcome {
            Ok(Ok(accounts)) if accounts.len() > 1 => accounts,
            Ok(Ok(_)) => {
                expander.set_subtitle(&tr!("This account has no other channels"));
                expander.set_enable_expansion(false);
                return;
            }
            other => {
                tracing::warn!(?other, "account list failed");
                expander.set_subtitle(&tr!("Could not load the channels"));
                expander.set_enable_expansion(false);
                return;
            }
        };
        let current = ctx.net.client().channel();
        let chosen = accounts.iter().find(|a| a.page_id == current).or_else(|| accounts.iter().find(|a| a.selected));
        expander.set_subtitle(&glib::markup_escape_text(&chosen.map(|a| a.name.clone()).unwrap_or_else(|| tr!("Google account"))));
        // The check marks, so a switch can move them.
        let checks: ChannelChecks = Rc::new(std::cell::RefCell::new(Vec::new()));
        for account in accounts {
            let subtitle = account.handle.clone().or(account.byline.clone()).unwrap_or_default();
            let row = adw::ActionRow::builder().title(glib::markup_escape_text(&account.name)).subtitle(glib::markup_escape_text(&subtitle)).activatable(true).build();
            let avatar = adw::Avatar::new(32, Some(&account.name), true);
            row.add_prefix(&avatar);
            if let Some(url) = account.photo_url.clone() {
                let (net, avatar) = (ctx.net.clone(), avatar.downgrade());
                glib::spawn_future_local(async move {
                    if let (Some(avatar), Some(texture)) = (avatar.upgrade(), load_texture(&net, &url, None).await) {
                        avatar.set_custom_image(Some(texture.upcast_ref::<gdk::Paintable>()));
                    }
                });
            }
            let check = gtk::Image::from_icon_name("object-select-symbolic");
            check.set_opacity(if account.page_id == current { 1.0 } else { 0.0 });
            row.add_suffix(&check);
            checks.borrow_mut().push((account.page_id.clone(), check));
            let (ctx, win, expander_w, page_id, name, checks, account_row) = (ctx.clone(), win.clone(), expander.downgrade(), account.page_id.clone(), account.name.clone(), checks.clone(), account_row.clone());
            row.connect_activated(move |_| {
                if ctx.net.client().channel() == page_id {
                    return;
                }
                let (checks, account_row, ctx_c) = (checks.clone(), account_row.clone(), ctx.clone());
                switch_channel(&ctx, win.clone(), expander_w.clone(), page_id.clone(), name.clone(), move |chosen, info| {
                    for (id, check) in checks.borrow().iter() {
                        check.set_opacity(if *id == chosen { 1.0 } else { 0.0 });
                    }
                    // The row above shows who the app acts as now.
                    account_row.show(&ctx_c, info);
                });
            });
            expander.add_row(&row);
        }
    });
    expander
}

fn switch_channel(ctx: &Rc<App>, win: std::rc::Weak<MainWindow>, expander: glib::WeakRef<adw::ExpanderRow>, page_id: Option<String>, name: String, mark: impl Fn(Option<String>, &crate::net::ytmusic::AccountInfo) + 'static) {
    save(ctx, crate::net::ytmusic::CHANNEL_PREF, page_id.clone().unwrap_or_default());
    let client = ctx.net.client().clone();
    let chosen = page_id.clone();
    let handle = ctx.net.spawn(async move { client.set_channel(page_id).await });
    let ctx = ctx.clone();
    glib::spawn_future_local(async move {
        let outcome = handle.await;
        let Some(win) = win.upgrade() else { return };
        match outcome {
            Ok(Ok(crate::net::ytmusic::AuthState::Authenticated(info))) => {
                tracing::info!(channel = %name, "switched channel");
                if let Some(expander) = expander.upgrade() {
                    expander.set_subtitle(&glib::markup_escape_text(&name));
                    expander.set_expanded(false);
                }
                mark(chosen, &info);
                ctx.net.caches().clear_library_ids();
                win.add_toast(&tr!("Now using {name}", name));
                win.library_page().clear();
                win.library_page().load_library(false);
            }
            other => {
                tracing::warn!(?other, "channel switch failed");
                win.add_toast(&tr!("Could not switch the channel"));
            }
        }
    });
}

// -- playback ------------------------------------------------------------------

fn playback_group(win: &Rc<MainWindow>, ctx: &Rc<App>) -> adw::PreferencesGroup {
    let group = adw::PreferencesGroup::builder().title(tr!("Playback")).build();

    let background_row = switch_row(&tr!("Background Playback"), &tr!("Allow music to keep playing when the window is closed"), pref_bool(ctx, "background_play", true));
    {
        let ctx = ctx.clone();
        background_row.connect_active_notify(move |row| save(&ctx, "background_play", row.is_active()));
    }
    group.add(&background_row);

    let restore = pref_bool(ctx, "restore_queue", true);
    let restore_row = adw::ExpanderRow::builder()
        .title(tr!("Restore Queue on Startup"))
        .subtitle(tr!("Come back to the queue, song and position you left"))
        .show_enable_switch(true)
        .enable_expansion(restore)
        .expanded(restore)
        .build();
    let autoplay_row = switch_row(&tr!("Play on Startup"), &tr!("Start the restored song as soon as the app opens"), pref_bool(ctx, "autoplay_on_start", false));
    {
        let ctx = ctx.clone();
        restore_row.connect_enable_expansion_notify(move |row| {
            let on = row.enables_expansion();
            row.set_expanded(on);
            save(&ctx, "restore_queue", on);
            ctx.player.set_keep_session(on);
        });
    }
    {
        let ctx = ctx.clone();
        autoplay_row.connect_active_notify(move |row| save(&ctx, "autoplay_on_start", row.is_active()));
    }
    group.add(&restore_row);
    restore_row.add_row(&autoplay_row);

    let queue_row = switch_row(&tr!("Open Queue When Playback Starts"), &tr!("Show the queue sidebar when you start a song, an album or a playlist"), pref_bool(ctx, "auto_open_queue", false));
    {
        let ctx = ctx.clone();
        queue_row.connect_active_notify(move |row| save(&ctx, "auto_open_queue", row.is_active()));
    }
    group.add(&queue_row);

    let songs_row = switch_row(&tr!("Prefer Song Versions"), &tr!("Play, queue and download the song in place of its music video when one is found by title and artist"), pref_bool(ctx, crate::net::twins::PREF, true));
    {
        let ctx = ctx.clone();
        songs_row.connect_active_notify(move |row| {
            save(&ctx, crate::net::twins::PREF, row.is_active());
            crate::net::twins::set_enabled(row.is_active());
        });
    }
    group.add(&songs_row);

    let current = pref_str(ctx, "history_mode", "immediate");
    let labels: Vec<String> = HISTORY_MODES.iter().map(|(_, label)| crate::i18n::gettext(label)).collect();
    let selected = HISTORY_MODES.iter().position(|(key, _)| *key == current).unwrap_or(0);
    let radio_row = switch_row(&tr!("Start a Radio from Songs"), &tr!("A song played from search or Home continues with similar songs, not the rest of the list"), pref_bool(ctx, crate::ui::pages::RADIO_PREF, false));
    {
        let ctx = ctx.clone();
        radio_row.connect_active_notify(move |row| save(&ctx, crate::ui::pages::RADIO_PREF, row.is_active()));
    }
    group.add(&radio_row);

    #[cfg(target_os = "linux")]
    {
        let duck_row = switch_row(&tr!("Lower Volume for Other Players"), &tr!("Turn the music down while another app plays media, like a voice message in a browser"), pref_bool(ctx, crate::ducking::PREF, false));
        let ctx = ctx.clone();
        duck_row.connect_active_notify(move |row| save(&ctx, crate::ducking::PREF, row.is_active()));
        group.add(&duck_row);
    }

    let normalize_row = switch_row(&tr!("Normalize Volume"), &tr!("Turn loud songs down to match the rest, using YouTube's loudness measurements"), pref_bool(ctx, crate::net::loudness::PREF, true));
    {
        let ctx = ctx.clone();
        normalize_row.connect_active_notify(move |row| {
            save(&ctx, crate::net::loudness::PREF, row.is_active());
            ctx.player.set_normalize_volume(row.is_active());
        });
    }
    group.add(&normalize_row);

    let history_row = combo_row(&tr!("Record Plays to History"), &tr!("When a song counts as played, for YouTube Music or, signed out, for Home on this device"), &labels, selected);
    {
        let ctx = ctx.clone();
        history_row.connect_selected_notify(move |row| {
            if let Some((key, _)) = HISTORY_MODES.get(row.selected() as usize) {
                save(&ctx, "history_mode", *key);
                // The next track respects the new mode without a restart.
                ctx.player.set_history_mode(key);
            }
        });
    }
    group.add(&history_row);

    let offline_row = switch_row(&tr!("Force Offline Mode"), &tr!("Disable all network requests and use only downloaded content"), pref_bool(ctx, "force_offline", false));
    {
        let ctx = ctx.clone();
        let win = Rc::downgrade(win);
        offline_row.connect_active_notify(move |row| {
            save(&ctx, "force_offline", row.is_active());
            crate::net::offline::set_sealed(row.is_active());
            if let Some(win) = win.upgrade() {
                win.force_offline_changed();
            }
        });
    }
    group.add(&offline_row);
    group
}

// -- updates -------------------------------------------------------------------

fn updates_group(ctx: &Rc<App>) -> adw::PreferencesGroup {
    let group = adw::PreferencesGroup::builder().title(tr!("Updates")).build();

    let notes_row = switch_row(&tr!("Release Notes After Updates"), &tr!("Open what's new once for each new version"), pref_bool(ctx, crate::ui::release_notes::SHOW_PREF, true));
    {
        let ctx = ctx.clone();
        notes_row.connect_active_notify(move |row| save(&ctx, crate::ui::release_notes::SHOW_PREF, row.is_active()));
    }
    group.add(&notes_row);

    let donate_row = switch_row(&tr!("Donation Prompts"), &tr!("Show the Ko-fi and GitHub Sponsors banner under the release notes"), pref_bool(ctx, crate::ui::release_notes::DONATION_PREF, true));
    {
        let ctx = ctx.clone();
        donate_row.connect_active_notify(move |row| save(&ctx, crate::ui::release_notes::DONATION_PREF, row.is_active()));
    }
    group.add(&donate_row);
    group
}

// -- language ------------------------------------------------------------------

/// The language choice. None while no translation is compiled in.
fn language_group(win: &Rc<MainWindow>, ctx: &Rc<App>) -> Option<adw::PreferencesGroup> {
    let languages = crate::i18n::languages();
    if languages.is_empty() {
        return None;
    }
    let current = pref_str(ctx, crate::i18n::LANGUAGE_PREF, "");
    let mut labels = vec![tr!("System Default")];
    labels.extend(languages.iter().map(|(_, name)| name.clone()));
    // Row 0 is System Default, so a language sits one past its place in the list.
    let selected = languages.iter().position(|(code, _)| *code == current).map_or(0, |at| at + 1);
    let language_row = combo_row(&tr!("Language"), &tr!("Applies on next launch."), &labels, selected);
    {
        let (win, ctx) = (win.clone(), ctx.clone());
        language_row.connect_selected_notify(move |row| {
            // An empty code follows the system.
            let code = (row.selected() as usize).checked_sub(1).and_then(|at| languages.get(at)).map(|(code, _)| *code).unwrap_or("");
            save(&ctx, crate::i18n::LANGUAGE_PREF, code);
            // The catalog is picked once, at startup, so the choice shows after a restart.
            let dialog = adw::AlertDialog::builder().heading(tr!("Restart Mixtapes?")).body(tr!("The language changes after a restart. Playback stops.")).build();
            dialog.add_responses(&[("later", &tr!("Later")), ("restart", &tr!("Restart Now"))]);
            dialog.set_response_appearance("restart", adw::ResponseAppearance::Suggested);
            dialog.set_default_response(Some("restart"));
            dialog.set_close_response("later");
            let win = win.clone();
            dialog.connect_response(Some("restart"), move |_, _| {
                if !relaunch(&win) {
                    win.add_toast(&tr!("Could not restart. Start Mixtapes again to apply the language."));
                }
            });
            dialog.present(Some(row));
        });
    }
    let group = adw::PreferencesGroup::new();
    group.add(&language_row);
    Some(group)
}

// -- advanced ------------------------------------------------------------------

fn troubleshooting_group(win: &Rc<MainWindow>, ctx: &Rc<App>) -> adw::PreferencesGroup {
    let group = adw::PreferencesGroup::builder().title(tr!("Troubleshooting")).build();

    // Some GPU and driver pairs crash inside the default renderer. Read at the next launch.
    let current = pref_str(ctx, "gsk_renderer", "default");
    let renderers = renderers();
    let labels: Vec<String> = renderers.iter().map(|(_, label)| crate::i18n::gettext(label)).collect();
    let selected = renderers.iter().position(|(key, _)| *key == current).unwrap_or(0);
    let renderer_row = combo_row(&tr!("Renderer"), &tr!("Switch if you hit GPU-related crashes. Applies on next launch."), &labels, selected);
    {
        let ctx = ctx.clone();
        renderer_row.connect_selected_notify(move |row| {
            if let Some((key, _)) = renderers.get(row.selected() as usize) {
                save(&ctx, "gsk_renderer", *key);
            }
        });
    }
    group.add(&renderer_row);

    let debug_row = switch_row(&tr!("Enable Debug Logs"), &tr!("Print diagnostic information to the terminal"), crate::bootstrap::debug_logs(&ctx.paths));
    {
        let ctx = ctx.clone();
        debug_row.connect_active_notify(move |row| crate::bootstrap::set_debug_logs(&ctx.paths, row.is_active()));
    }
    group.add(&debug_row);

    let stream_row = adw::ActionRow::builder().title(tr!("Stream Info (Debug)")).subtitle(tr!("Show format, protocol and seek range of the current stream")).activatable(true).build();
    stream_row.add_suffix(&gtk::Image::from_icon_name("go-next-symbolic"));
    {
        let win = Rc::downgrade(win);
        stream_row.connect_activated(move |_| {
            if let Some(win) = win.upgrade() {
                win.show_stream_info();
            }
        });
    }
    group.add(&stream_row);
    group
}

fn reset_group(win: &Rc<MainWindow>, ctx: &Rc<App>) -> adw::PreferencesGroup {
    let group = adw::PreferencesGroup::builder()
        .description(tr!("Sign out, clear settings and caches, and run the setup again. Downloads and playlists kept on this device stay."))
        .build();
    let reset_row = adw::ButtonRow::builder().title(tr!("Reset Mixtapes")).end_icon_name("go-next-symbolic").build();
    // The builder would replace the button class the row styles itself with.
    reset_row.add_css_class("destructive-action");
    {
        let (win, ctx) = (Rc::downgrade(win), ctx.clone());
        reset_row.connect_activated(move |row| {
            if let Some(win) = win.upgrade() {
                confirm_reset(row.upcast_ref(), &win, &ctx);
            }
        });
    }
    group.add(&reset_row);
    group
}

/// Ask, then wipe the profile and relaunch into the setup wizard.
fn confirm_reset(anchor: &gtk::Widget, win: &Rc<MainWindow>, ctx: &Rc<App>) {
    let dialog = adw::AlertDialog::builder()
        .heading(tr!("Reset Mixtapes?"))
        .body(tr!("This signs you out, clears your settings and every cache, and restarts into the setup. Downloaded songs and the playlists and likes kept on this device stay."))
        .build();
    dialog.add_response("cancel", &tr!("Cancel"));
    dialog.add_response("reset", &tr!("Reset and Restart"));
    dialog.set_response_appearance("reset", adw::ResponseAppearance::Destructive);
    dialog.set_default_response(Some("cancel"));
    dialog.set_close_response("cancel");
    let (win, ctx) = (win.clone(), ctx.clone());
    dialog.connect_response(Some("reset"), move |_, _| reset_and_restart(&win, &ctx));
    dialog.present(Some(anchor));
}

fn reset_and_restart(win: &Rc<MainWindow>, ctx: &Rc<App>) {
    let client = ctx.net.client().clone();
    let handle = ctx.net.spawn(async move { client.logout().await });
    let (win, ctx) = (win.clone(), ctx.clone());
    glib::spawn_future_local(async move {
        let _ = handle.await;
        ctx.player.stop();
        let paths = &ctx.paths;
        let _ = std::fs::remove_file(&paths.prefs_file);
        for name in ["library_cache.json", "cache.db", "scrobbler.json", "scrobble_queue.json", "album_track_counts.json", "noseek_vids.json"] {
            let _ = std::fs::remove_file(paths.data_dir.join(name));
        }
        let _ = std::fs::remove_dir_all(paths.data_dir.join("playlist_cache"));
        let _ = std::fs::remove_dir_all(&paths.cache_dir);
        tracing::info!("profile reset, relaunching");
        // The new process starts as a fresh install and opens the wizard.
        if !relaunch(&win) {
            win.add_toast(&tr!("Reset done. Start Mixtapes again to run the setup."));
        }
    });
}

/// Start a second copy of the app and quit this one, the way the menu quits. False when the copy did not start.
fn relaunch(win: &Rc<MainWindow>) -> bool {
    match std::env::current_exe().and_then(|exe| std::process::Command::new(exe).spawn()) {
        Ok(_) => {
            if let Some(app) = win.window().application() {
                app.quit();
            }
            true
        }
        Err(err) => {
            tracing::warn!(%err, "relaunch failed");
            false
        }
    }
}

// -- appearance -------------------------------------------------------------------

fn appearance_group(win: &Rc<MainWindow>, ctx: &Rc<App>) -> adw::PreferencesGroup {
    let group = adw::PreferencesGroup::builder().title(tr!("Theme")).build();

    let blur_row = switch_row(&tr!("Blurred Cover Background"), &tr!("Use the current track's cover as a blurred window background"), pref_bool(ctx, "blurred_background", false));
    {
        let ctx = ctx.clone();
        let win = Rc::downgrade(win);
        blur_row.connect_active_notify(move |row| {
            save(&ctx, "blurred_background", row.is_active());
            if let Some(win) = win.upgrade() {
                win.appearance_pref_changed(AppearancePref::BlurredBackground);
            }
        });
    }
    group.add(&blur_row);

    let dynamic = pref_bool(ctx, "dynamic_accent", false);
    let accent_row = adw::ExpanderRow::builder()
        .title(tr!("Dynamic Cover Color"))
        .subtitle(tr!("Match the app accent color to the current track's cover"))
        .show_enable_switch(true)
        .enable_expansion(dynamic)
        .expanded(dynamic)
        .build();
    let tinted_row = switch_row(&tr!("Tinted Background"), &tr!("Tint the app background with accent color"), pref_bool(ctx, "tinted_background", false));
    {
        let ctx = ctx.clone();
        let win = Rc::downgrade(win);
        accent_row.connect_enable_expansion_notify(move |row| {
            let on = row.enables_expansion();
            row.set_expanded(on);
            save(&ctx, "dynamic_accent", on);
            if let Some(win) = win.upgrade() {
                win.appearance_pref_changed(AppearancePref::DynamicAccent);
            }
        });
    }
    {
        let ctx = ctx.clone();
        let win = Rc::downgrade(win);
        tinted_row.connect_active_notify(move |row| {
            save(&ctx, "tinted_background", row.is_active());
            if let Some(win) = win.upgrade() {
                win.appearance_pref_changed(AppearancePref::TintedBackground);
            }
        });
    }
    group.add(&accent_row);
    accent_row.add_row(&tinted_row);
    group
}

fn layout_group(win: &Rc<MainWindow>, ctx: &Rc<App>) -> adw::PreferencesGroup {
    let group = adw::PreferencesGroup::builder().title(tr!("Layout")).build();

    let sidebar_row = switch_row(&tr!("Queue on the Right"), &tr!("Place the queue sidebar on the right edge of the window"), pref_str(ctx, "sidebar_position", "left") == "right");
    {
        let ctx = ctx.clone();
        let win = Rc::downgrade(win);
        sidebar_row.connect_active_notify(move |row| {
            save(&ctx, "sidebar_position", if row.is_active() { "right" } else { "left" });
            if let Some(win) = win.upgrade() {
                win.set_sidebar_on_right(row.is_active());
            }
        });
    }
    group.add(&sidebar_row);
    group
}

// -- visualizer ---------------------------------------------------------------------

fn visualizer_group(win: &Rc<MainWindow>, ctx: &Rc<App>) -> adw::PreferencesGroup {
    let group = adw::PreferencesGroup::builder().title(tr!("Visualizer")).description(tr!("Bar visualizer beneath the cover art in the expanded player")).build();
    let prefs = ctx.paths.read_prefs();
    let enabled = prefs.get("visualizer_enabled").and_then(Value::as_bool).unwrap_or(true);
    let bars = prefs.get("visualizer_bars").and_then(Value::as_f64).unwrap_or(56.0).clamp(8.0, 100.0);
    let smoothing = prefs.get("visualizer_smoothing").and_then(Value::as_f64).unwrap_or(1.5).clamp(1.05, 3.0);

    let enabled_row = switch_row(&tr!("Enable Visualizer"), &tr!("Show audio bars beneath the cover art"), enabled);
    let (bars_row, bars_scale) = scale_row(&tr!("Bar Count"), &tr!("Number of bars in the visualizer (more = finer)"), (16.0, 100.0, 4.0), bars, 0);
    let (smooth_row, smooth_scale) = scale_row(&tr!("Smoothing"), &tr!("Higher = tighter spikes, lower = peaks bleed into neighbors"), (1.1, 3.0, 0.05), smoothing, 2);
    bars_row.set_sensitive(enabled);
    smooth_row.set_sensitive(enabled);

    {
        let ctx = ctx.clone();
        let win = Rc::downgrade(win);
        let (bars_row, smooth_row) = (bars_row.clone(), smooth_row.clone());
        enabled_row.connect_active_notify(move |row| {
            let on = row.is_active();
            save(&ctx, "visualizer_enabled", on);
            if let Some(win) = win.upgrade() {
                for viz in win.visualizers() {
                    viz.widget().set_visible(on);
                }
            }
            bars_row.set_sensitive(on);
            smooth_row.set_sensitive(on);
        });
    }
    {
        let ctx = ctx.clone();
        let win = Rc::downgrade(win);
        bars_scale.connect_value_changed(move |scale| {
            let n = scale.value() as u64;
            save(&ctx, "visualizer_bars", n);
            if let Some(win) = win.upgrade() {
                for viz in win.visualizers() {
                    viz.set_bar_count(n as usize);
                }
            }
        });
    }
    {
        let ctx = ctx.clone();
        let win = Rc::downgrade(win);
        smooth_scale.connect_value_changed(move |scale| {
            let v = scale.value();
            save(&ctx, "visualizer_smoothing", v);
            if let Some(win) = win.upgrade() {
                for viz in win.visualizers() {
                    viz.set_smoothing(v);
                }
            }
        });
    }
    group.add(&enabled_row);
    group.add(&bars_row);
    group.add(&smooth_row);
    group
}

// -- Discord ------------------------------------------------------------------------

/// The worker's status word ("Connected", "Disconnected", "Disabled") in the listener's language.
fn discord_status(ctx: &App) -> String {
    crate::i18n::gettext(&ctx.discord.status())
}

fn discord_group(ctx: &Rc<App>) -> adw::PreferencesGroup {
    let group = adw::PreferencesGroup::builder().title(tr!("Discord Rich Presence")).build();

    let status_row = adw::ActionRow::builder().title(tr!("Connection Status")).build();
    let status_label = gtk::Label::builder().label(discord_status(ctx)).valign(gtk::Align::Center).css_classes(["dim-label"]).build();
    status_row.add_suffix(&status_label);
    group.add(&status_row);

    let enabled = pref_bool(ctx, "discord_rpc_enabled", true);
    let enabled_row = switch_row(&tr!("Enable Discord RPC"), &tr!("Show what you're listening to on Discord"), enabled);
    let current = pref_str(ctx, "discord_rpc_status_display", STATUS_DISPLAY_DEFAULT);
    let selected = STATUS_DISPLAY_KEYS.iter().position(|key| *key == current).unwrap_or(1);
    let display_row = combo_row(&tr!("Status Display"), &tr!("What appears in the status line under your name"), &translated(&DISPLAY_LABELS), selected);
    let hide_pause_row = switch_row(&tr!("Hide on Pause"), &tr!("Hide Discord RPC when music is paused"), pref_bool(ctx, "discord_rpc_hide_pause_enabled", false));
    let small_icon_row = switch_row(&tr!("Show Play/Pause Icon"), &tr!("Display a small play or pause indicator on the album art"), pref_bool(ctx, "discord_rpc_small_icon_enabled", true));
    for row in [display_row.upcast_ref::<gtk::Widget>(), hide_pause_row.upcast_ref(), small_icon_row.upcast_ref()] {
        row.set_sensitive(enabled);
    }

    {
        let ctx = ctx.clone();
        let status_label = status_label.clone();
        let (display_row, small_icon_row) = (display_row.clone(), small_icon_row.clone());
        enabled_row.connect_active_notify(move |row| {
            let on = row.is_active();
            save(&ctx, "discord_rpc_enabled", on);
            display_row.set_sensitive(on);
            small_icon_row.set_sensitive(on);
            ctx.discord.set_enabled(on);
            if on {
                crate::presence::update_discord(&ctx);
            }
            status_label.set_label(&discord_status(&ctx));
        });
    }
    {
        let ctx = ctx.clone();
        display_row.connect_selected_notify(move |row| {
            if let Some(key) = STATUS_DISPLAY_KEYS.get(row.selected() as usize) {
                save(&ctx, "discord_rpc_status_display", *key);
                crate::presence::update_discord(&ctx);
            }
        });
    }
    for (row, key) in [(&hide_pause_row, "discord_rpc_hide_pause_enabled"), (&small_icon_row, "discord_rpc_small_icon_enabled")] {
        let ctx = ctx.clone();
        row.connect_active_notify(move |row| {
            save(&ctx, key, row.is_active());
            crate::presence::update_discord(&ctx);
        });
    }
    // The worker connects in the background, so keep the label honest while the dialog is open.
    {
        let ctx = Rc::downgrade(ctx);
        let label = status_label.downgrade();
        glib::timeout_add_seconds_local(1, move || match (ctx.upgrade(), label.upgrade()) {
            (Some(ctx), Some(label)) if label.root().is_some() => {
                label.set_label(&discord_status(&ctx));
                glib::ControlFlow::Continue
            }
            _ => glib::ControlFlow::Break,
        });
    }

    group.add(&enabled_row);
    group.add(&display_row);
    group.add(&hide_pause_row);
    group.add(&small_icon_row);
    group
}

// -- scrobbling -----------------------------------------------------------------------

struct ScrobblerRows {
    ctx: Rc<App>,
    win: std::rc::Weak<MainWindow>,
    dialog: glib::WeakRef<adw::PreferencesDialog>,
    rows: Vec<(Service, adw::ActionRow, gtk::Button)>,
    pending_row: adw::ActionRow,
}

impl ScrobblerRows {
    fn toast(&self, message: &str) {
        if let Some(dialog) = self.dialog.upgrade() {
            dialog.add_toast(adw::Toast::new(message));
        }
    }

    fn refresh(&self) {
        let scrobbler = &self.ctx.scrobbler;
        for (service, row, button) in &self.rows {
            if *service == Service::LastFm && !scrobbler.lastfm_configured() {
                row.set_subtitle(&tr!("This build ships without Last.fm API credentials"));
                button.set_label(&tr!("Connect"));
                button.set_sensitive(false);
                continue;
            }
            button.set_sensitive(true);
            if scrobbler.is_connected(*service) {
                let name = scrobbler.username(*service);
                let subtitle = if name.is_empty() { tr!("Connected") } else { tr!("Connected as {name}", name) };
                row.set_subtitle(&glib::markup_escape_text(&subtitle));
                button.set_label(&tr!("Disconnect"));
                button.remove_css_class("suggested-action");
                button.add_css_class("destructive-action");
            } else {
                let error = scrobbler.last_error();
                let subtitle = if error.starts_with(service.label()) { error } else { tr!("Not connected") };
                row.set_subtitle(&glib::markup_escape_text(&subtitle));
                button.set_label(&tr!("Connect"));
                button.remove_css_class("destructive-action");
                button.add_css_class("suggested-action");
            }
        }
        let waiting = scrobbler.pending_count();
        self.pending_row.set_visible(waiting > 0);
        self.pending_row.set_subtitle(&trn!("{n} play saved while offline, retried automatically", "{n} plays saved while offline, retried automatically", waiting));
    }

    fn open_uri(self: &Rc<Self>, uri: &str) {
        let Some(win) = self.win.upgrade() else { return };
        let this = Rc::downgrade(self);
        let uri = uri.to_owned();
        gtk::UriLauncher::new(&uri).launch(Some(win.window()), gtk::gio::Cancellable::NONE, move |result| {
            if let Err(err) = result {
                tracing::warn!(%uri, %err, "could not open the browser");
                if let Some(this) = this.upgrade() {
                    this.toast(&tr!("Could not open your browser"));
                }
            }
        });
    }

    fn clicked(self: &Rc<Self>, service: Service) {
        if self.ctx.scrobbler.is_connected(service) {
            self.ctx.scrobbler.disconnect(service);
            self.refresh();
            // Translators: {service} is Last.fm or ListenBrainz.
            self.toast(&tr!("Disconnected from {service}", service = service.label()));
            return;
        }
        match service {
            Service::LastFm => self.lastfm_connect(),
            Service::ListenBrainz => self.listenbrainz_connect(),
        }
    }

    fn lastfm_connect(self: &Rc<Self>) {
        if let Some((_, _, button)) = self.rows.iter().find(|(s, _, _)| *s == Service::LastFm) {
            button.set_sensitive(false);
        }
        let this = self.clone();
        glib::spawn_future_local(async move {
            let scrobbler = this.ctx.scrobbler.clone();
            let asked = this.ctx.net.spawn(async move { scrobbler.lastfm_request_token().await }).await;
            this.refresh();
            match asked {
                Ok(Ok((token, url))) => this.await_lastfm_approval(token, url).await,
                Ok(Err(err)) => this.toast(&format!("Last.fm: {err}")),
                Err(err) => this.toast(&format!("Last.fm: {err}")),
            }
        });
    }

    /// Show the waiting dialog, open the browser, and poll until Last.fm confirms.
    async fn await_lastfm_approval(self: &Rc<Self>, token: String, url: String) {
        let Some(win) = self.win.upgrade() else { return };
        let dialog = adw::AlertDialog::builder()
            .heading(tr!("Authorize Mixtapes"))
            .body(tr!("Approve access in the browser tab that just opened. This closes on its own once Last.fm confirms."))
            .close_response("cancel")
            .build();
        dialog.add_response("cancel", &tr!("Cancel"));
        let spinner = adw::Spinner::builder().width_request(32).height_request(32).margin_top(6).build();
        dialog.set_extra_child(Some(&spinner));
        let done = Rc::new(Cell::new(false));
        {
            let done = done.clone();
            dialog.connect_response(None, move |_, _| done.set(true));
        }
        dialog.present(Some(win.window()));
        self.open_uri(&url);

        let deadline = Instant::now() + LASTFM_APPROVAL_WINDOW;
        while !done.get() && Instant::now() < deadline {
            glib::timeout_future(LASTFM_POLL).await;
            if done.get() {
                return;
            }
            let scrobbler = self.ctx.scrobbler.clone();
            let token = token.clone();
            // An error here means the user has not pressed Allow yet.
            let Ok(Ok(name)) = self.ctx.net.spawn(async move { scrobbler.lastfm_finish_auth(&token).await }).await else { continue };
            done.set(true);
            dialog.close();
            self.refresh();
            self.toast(&if name.is_empty() { tr!("Connected to Last.fm") } else { tr!("Scrobbling to Last.fm as {name}", name) });
            return;
        }
        if !done.replace(true) {
            dialog.close();
            self.toast(&tr!("Last.fm authorization timed out"));
        }
    }

    fn listenbrainz_connect(self: &Rc<Self>) {
        let Some(win) = self.win.upgrade() else { return };
        let dialog = adw::AlertDialog::builder()
            .heading(tr!("Connect ListenBrainz"))
            .body(tr!("Paste the user token from your ListenBrainz settings."))
            .default_response("connect")
            .close_response("cancel")
            .build();
        let entry = adw::PasswordEntryRow::builder().title(tr!("User Token")).build();
        let listbox = gtk::ListBox::builder().selection_mode(gtk::SelectionMode::None).css_classes(["boxed-list", "songs-list"]).build();
        listbox.append(&entry);
        let link = gtk::Button::builder().label(tr!("Get Your Token")).halign(gtk::Align::Center).build();
        link.add_css_class("flat");
        {
            let this = Rc::downgrade(self);
            link.connect_clicked(move |_| {
                if let Some(this) = this.upgrade() {
                    this.open_uri("https://listenbrainz.org/settings/");
                }
            });
        }
        let content = gtk::Box::builder().orientation(gtk::Orientation::Vertical).spacing(8).margin_top(6).build();
        content.append(&listbox);
        content.append(&link);
        dialog.set_extra_child(Some(&content));
        dialog.add_response("cancel", &tr!("Cancel"));
        dialog.add_response("connect", &tr!("Connect"));
        dialog.set_response_appearance("connect", adw::ResponseAppearance::Suggested);

        let this = self.clone();
        dialog.connect_response(None, move |_, response| {
            if response != "connect" {
                return;
            }
            let token = entry.text().trim().to_owned();
            let this = this.clone();
            glib::spawn_future_local(async move {
                let scrobbler = this.ctx.scrobbler.clone();
                match this.ctx.net.spawn(async move { scrobbler.listenbrainz_connect(&token).await }).await {
                    Ok(Ok(name)) => {
                        this.refresh();
                        this.toast(&if name.is_empty() { tr!("Connected to ListenBrainz") } else { tr!("Scrobbling to ListenBrainz as {name}", name) });
                    }
                    Ok(Err(err)) => this.toast(&format!("ListenBrainz: {err}")),
                    Err(err) => this.toast(&format!("ListenBrainz: {err}")),
                }
            });
        });
        dialog.present(Some(win.window()));
    }
}

fn scrobbler_group(win: &Rc<MainWindow>, ctx: &Rc<App>, dialog: &adw::PreferencesDialog) -> adw::PreferencesGroup {
    let group = adw::PreferencesGroup::builder().title(tr!("Scrobbling")).description(tr!("Submit the tracks you play to Last.fm and ListenBrainz")).build();

    let enabled_row = switch_row(&tr!("Enable Scrobbling"), &tr!("Submit a play once you've heard half a track, or four minutes"), ctx.scrobbler.enabled());
    {
        let ctx = ctx.clone();
        enabled_row.connect_active_notify(move |row| {
            save(&ctx, "scrobble_enabled", row.is_active());
            ctx.scrobbler.set_enabled(row.is_active());
        });
    }
    group.add(&enabled_row);

    let now_playing_row = switch_row(&tr!("Send \"Now Playing\""), &tr!("Show the current track on your profile while it plays"), pref_bool(ctx, "scrobble_now_playing", true));
    {
        let ctx = ctx.clone();
        now_playing_row.connect_active_notify(move |row| {
            save(&ctx, "scrobble_now_playing", row.is_active());
            ctx.scrobbler.set_now_playing_enabled(row.is_active());
        });
    }
    group.add(&now_playing_row);

    let mut rows = Vec::new();
    for service in SERVICES {
        let row = adw::ActionRow::builder().title(service.label()).build();
        let button = gtk::Button::builder().valign(gtk::Align::Center).build();
        row.add_suffix(&button);
        group.add(&row);
        rows.push((service, row, button));
    }
    let pending_row = adw::ActionRow::builder().title(tr!("Queued Listens")).build();
    group.add(&pending_row);

    let state = Rc::new(ScrobblerRows { ctx: ctx.clone(), win: Rc::downgrade(win), dialog: dialog.downgrade(), rows, pending_row });
    for (service, _, button) in &state.rows {
        let state = state.clone();
        let service = *service;
        button.connect_clicked(move |_| state.clicked(service));
    }
    state.refresh();
    group
}

// -- downloads ------------------------------------------------------------------------

/// Move existing downloads into the layout just chosen, and say how it went.
/// `deferred` is the whole toast for when downloads are still running.
fn choose_download_folder(win: &Rc<MainWindow>, ctx: &Rc<App>) {
    // Android keeps shared storage closed to apps without "All files access".
    #[cfg(target_os = "android")]
    if !crate::android::all_files_access() {
        win.add_toast(&tr!("Allow access to all files, then choose the folder again"));
        return;
    }
    let dialog = gtk::FileDialog::builder().title(tr!("Choose Download Folder")).build();
    #[cfg(target_os = "android")]
    dialog.set_initial_folder(Some(&gtk::gio::File::for_path("/storage/emulated/0")));
    let (win_c, ctx) = (win.clone(), ctx.clone());
    dialog.select_folder(Some(win.window()), None::<&gtk::gio::Cancellable>, move |picked| {
        let Ok(file) = picked else { return };
        #[cfg(target_os = "android")]
        let Some(folder) = crate::android::picked_folder(&file) else {
            win_c.add_toast(&tr!("Choose a folder on the phone's storage or SD card"));
            return;
        };
        #[cfg(not(target_os = "android"))]
        let Some(folder) = file.path() else { return };
        tracing::info!(?folder, uri = %file.uri(), "download folder picked");
        if folder != ctx.paths.music_dir() {
            ask_moving_downloads(&win_c, &ctx, folder);
        }
    });
}

/// A new folder takes effect at the next start. What is downloaded can come along or stay where it is.
fn ask_moving_downloads(win: &Rc<MainWindow>, ctx: &Rc<App>, folder: std::path::PathBuf) {
    if ctx.downloads.is_busy() {
        win.add_toast(&tr!("Wait for downloads to finish first"));
        return;
    }
    let count = ctx.downloads.downloaded_count();
    let dialog = adw::AlertDialog::builder().heading(tr!("Move Your Downloads?")).body(trn!("Mixtapes restarts to use the new folder, and playback stops. {n} downloaded song can move there, or stay where it is and no longer show in the app.", "Mixtapes restarts to use the new folder, and playback stops. {n} downloaded songs can move there, or stay where they are and no longer show in the app.", count)).build();
    dialog.add_responses(&[("cancel", &tr!("Cancel")), ("keep", &tr!("Leave Them")), ("move", &tr!("Move Them"))]);
    dialog.set_response_appearance("move", adw::ResponseAppearance::Suggested);
    dialog.set_default_response(Some("move"));
    dialog.set_close_response("cancel");
    let (win_c, ctx_c) = (win.clone(), ctx.clone());
    dialog.connect_response(None, move |_, response| match response {
        "move" => move_downloads(&win_c, &ctx_c, folder.clone()),
        "keep" => use_download_folder(&win_c, &ctx_c, &folder),
        _ => {}
    });
    dialog.present(Some(win.window()));
}

fn move_downloads(win: &Rc<MainWindow>, ctx: &Rc<App>, folder: std::path::PathBuf) {
    win.add_toast(&tr!("Moving downloads..."));
    let (downloads, target) = (ctx.downloads.clone(), folder.clone());
    let handle = ctx.net.spawn(async move { tokio::task::spawn_blocking(move || downloads.move_folder(&target)).await });
    let (win, ctx) = (win.clone(), ctx.clone());
    glib::spawn_future_local(async move {
        match handle.await {
            Ok(Ok(Ok(_))) => use_download_folder(&win, &ctx, &folder),
            failed => {
                tracing::warn!(?failed, "moving the download folder failed");
                win.add_toast(&tr!("Could not move your downloads. Nothing was changed."));
            }
        }
    });
}

fn use_download_folder(win: &Rc<MainWindow>, ctx: &Rc<App>, folder: &std::path::Path) {
    save(ctx, crate::paths::MUSIC_FOLDER_PREF, folder.to_string_lossy().as_ref());
    if !relaunch(win) {
        win.add_toast(&tr!("The new folder is used after a restart"));
    }
}

fn reorganize(win: &Rc<MainWindow>, ctx: &Rc<App>, deferred: &str) {
    if ctx.downloads.progress().is_some() {
        win.add_toast(deferred);
        return;
    }
    win.add_toast(&tr!("Reorganizing downloads..."));
    let downloads = ctx.downloads.clone();
    let handle = ctx.net.spawn(async move { tokio::task::spawn_blocking(move || downloads.migrate_layout()).await });
    let win = Rc::downgrade(win);
    glib::spawn_future_local(async move {
        let Ok(Ok((moved, errors))) = handle.await else { return };
        let message = match (moved, errors) {
            (0, 0) => tr!("Downloads already organized"),
            (_, 0) => trn!("Reorganized {n} file(s)", "Reorganized {n} file(s)", moved),
            // Translators: {n} files were moved, {errors} is how many were left where they are.
            _ => trn!("Reorganized {n} file(s); {errors} skipped", "Reorganized {n} file(s); {errors} skipped", moved, errors),
        };
        if let Some(win) = win.upgrade() {
            win.add_toast(&message);
        }
    });
}

fn downloads_group(win: &Rc<MainWindow>, ctx: &Rc<App>) -> adw::PreferencesGroup {
    let group = adw::PreferencesGroup::builder().title(tr!("Downloads")).build();

    let current = naming::preferred_format(&ctx.paths);
    let selected = naming::FORMATS.iter().position(|(name, _)| *name == current).unwrap_or(0);
    let subtitle = tr!("Songs are saved to {folder}", folder = ctx.paths.music_dir().display());
    let format_row = combo_row(&tr!("Audio Format"), &glib::markup_escape_text(&subtitle), &translated(&FORMAT_LABELS), selected);
    {
        let ctx = ctx.clone();
        format_row.connect_selected_notify(move |row| {
            if let Some((name, _)) = naming::FORMATS.get(row.selected() as usize) {
                save(&ctx, "download_format", *name);
            }
        });
    }
    group.add(&format_row);
    // Narrow, the format row shows its value in the subtitle, so the folder is named here.
    unsafe { group.set_data(NARROW_DESCRIPTION, glib::markup_escape_text(&subtitle).to_string()) };

    let current = naming::folder_structure(&ctx.paths);
    let selected = naming::FOLDER_STRUCTURES.iter().position(|name| *name == current).unwrap_or(0);
    let structure_row = combo_row(&tr!("Folder Structure"), &tr!("How new downloads are organized on disk"), &translated(&STRUCTURE_LABELS), selected);
    {
        let ctx = ctx.clone();
        let win = Rc::downgrade(win);
        structure_row.connect_selected_notify(move |row| {
            let Some(name) = naming::FOLDER_STRUCTURES.get(row.selected() as usize) else { return };
            if naming::folder_structure(&ctx.paths) == *name {
                return;
            }
            save(&ctx, "download_folder_structure", *name);
            if let Some(win) = win.upgrade() {
                reorganize(&win, &ctx, &tr!("Structure saved. Existing files will be reorganized after downloads finish."));
            }
        });
    }
    group.add(&structure_row);

    let folder_row = adw::ActionRow::builder().title(tr!("Download Folder")).subtitle(glib::markup_escape_text(&ctx.paths.music_dir().display().to_string())).build();
    let change = gtk::Button::builder().label(tr!("Change…")).valign(gtk::Align::Center).build();
    folder_row.add_suffix(&change);
    {
        let (ctx, win) = (ctx.clone(), Rc::downgrade(win));
        change.connect_clicked(move |_| {
            let Some(win) = win.upgrade() else { return };
            choose_download_folder(&win, &ctx);
        });
    }
    group.add(&folder_row);

    let subdir_row = switch_row(&tr!("Use Songs Subfolder"), &tr!("Place downloads inside a Songs/ subfolder within the music directory"), naming::use_songs_subdir(&ctx.paths));
    {
        let ctx = ctx.clone();
        let win = Rc::downgrade(win);
        subdir_row.connect_active_notify(move |row| {
            save(&ctx, "use_songs_subdir", row.is_active());
            if let Some(win) = win.upgrade() {
                reorganize(&win, &ctx, &tr!("Subfolder setting saved. Existing files will be reorganized after downloads finish."));
            }
        });
    }
    group.add(&subdir_row);

    let liked_row = switch_row(&tr!("Download Liked Songs"), &tr!("Download a song when you like it"), pref_bool(ctx, "download_liked", false));
    {
        let ctx = ctx.clone();
        liked_row.connect_active_notify(move |row| {
            save(&ctx, "download_liked", row.is_active());
            ctx.player.set_download_liked(row.is_active());
        });
    }
    group.add(&liked_row);
    group
}
