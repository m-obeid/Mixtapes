//! Widgets. Everything here runs on the GTK thread and drives playback only
//! through `Rc<Player>` and `PlayerState` bindings.

use std::cell::RefCell;
use std::rc::Rc;

pub mod appearance;
pub mod color_utils;
pub mod context;
pub mod context_menu;
pub mod cover;
pub mod cover_effects;
pub mod cover_view;
pub mod crop_dialog;
pub mod download_queue;
pub mod expanded_player;
pub mod like_button;
pub mod login;
pub mod marquee;
pub mod onboarding;
pub mod pages;
pub mod player_bar;
pub mod playlist_ops;
pub mod preferences;
pub mod preferences_lyrics;
pub mod queue_panel;
pub mod recent_searches;
pub mod release_notes;
pub mod upload_queue;
pub mod widgets;
pub mod window;

use gtk::{gdk, prelude::*};

/// Rules player_bar.py injected at runtime.
const PLAYER_BAR_CSS: &str = r#"
.player-bar {
  padding: 0px;
  background-color: var(--headerbar-bg-color);
  border-top: 1px solid @borders;
}
.link-btn {
  padding: 0px;
  margin: 0px;
  min-height: 0px;
  background: transparent;
  box-shadow: none;
}
.link-btn:hover {
  color: @accent_color;
}
.player-scale {
  margin-top: -1px;
  margin-bottom: 2px;
  min-height: 4px;
  padding: 0px;
}
.player-scale.compact {
  margin-top: -4px;
}
.player-bar.sheet-bar .player-scale.compact {
  margin-top: 0px;
}
.player-scale trough {
  min-height: 4px;
  margin-top: 0px;
  margin-bottom: 0px;
  padding: 0px;
}
.player-scale slider {
  min-height: 0px;
  min-width: 0px;
  margin: 0px;
  background-color: transparent;
}
.player-scale:hover slider {
  min-height: 12px;
  min-width: 12px;
  margin: -5px;
  background-color: white;
  box-shadow: 0 0 4px rgba(0,0,0,0.3);
}
.player-bar-cover {
  border-radius: 6px;
}
"#;

/// Rules desktop_cover_view.py injected at runtime.
const COVER_VIEW_CSS: &str = r#"
.progress-scale {
  padding-left: 0;
  padding-right: 0;
}
.progress-scale trough {
  min-height: 6px;
  border-radius: 4px;
  background-color: alpha(var(--window-fg-color), 0.2);
}
.progress-scale highlight {
  min-height: 4px;
  border-radius: 2px;
  background-color: @accent_color;
}
.progress-scale slider {
  border-radius: 50%;
  background-color: white;
  box-shadow: 0 1px 3px rgba(0, 0, 0, 0.4);
  opacity: 0;
  transition: opacity 150ms ease;
}
.progress-scale:hover slider {
  opacity: 1;
}
.cover-visualizer {
  transform: translateY(14px);
}
"#;

/// Playing indicator on song rows. song_row.py adds these classes but the
/// Python stylesheet never styled them, so the bars were invisible there.
/// The bars scale: a height change resized the row's whole list on every frame.
const SONG_ROW_CSS: &str = r#"
.playing-indicator {
  background-color: alpha(black, 0.35);
}
.playing-bar {
  min-width: 4px;
  min-height: 22px;
  border-radius: 2px;
  background-color: @accent_color;
  transform-origin: bottom;
  transform: scaleY(0.36);
  transition: transform 300ms ease;
}
.playing-bar.bar-up {
  transform: scaleY(1);
}
"#;

pub fn load_css() {
    let Some(display) = gdk::Display::default() else { return };
    // The stylesheet Python shipped as style.css, from the GResource bundle.
    let base = gtk::CssProvider::new();
    base.load_from_resource("/com/pocoguy/muse/style.css");
    gtk::style_context_add_provider_for_display(&display, &base, gtk::STYLE_PROVIDER_PRIORITY_APPLICATION);
    for css in [PLAYER_BAR_CSS, COVER_VIEW_CSS, SONG_ROW_CSS] {
        let provider = gtk::CssProvider::new();
        provider.load_from_string(css);
        gtk::style_context_add_provider_for_display(&display, &provider, gtk::STYLE_PROVIDER_PRIORITY_APPLICATION);
    }
    // GTK on macOS defaults to the system font at 72 dpi, about a fifth smaller
    // than GNOME's Adwaita Sans 11 at 96 dpi, which the layout is made for.
    #[cfg(target_os = "macos")]
    if let Some(settings) = gtk::Settings::default() {
        settings.set_gtk_font_name(Some("Adwaita Sans 11"));
        // 96 dpi, in 1024ths.
        settings.set_gtk_xft_dpi(96 * 1024);
    }
    // macOS draws the window frame: shadow, rounded corners and outline. libadwaita's
    // own outline and corner radius would draw a second frame inside it.
    #[cfg(target_os = "macos")]
    {
        let provider = gtk::CssProvider::new();
        provider.load_from_string("window { border-radius: 0; outline: none; box-shadow: none; }");
        gtk::style_context_add_provider_for_display(&display, &provider, gtk::STYLE_PROVIDER_PRIORITY_APPLICATION + 1);
    }
    // GTK on Windows defaults to Segoe UI 9 with full hinting. GNOME's 11pt,
    // slight hinting and grayscale antialiasing keep the layout the same size as on Linux.
    #[cfg(windows)]
    if let Some(settings) = gtk::Settings::default() {
        settings.set_gtk_font_name(Some("Adwaita Sans 11"));
        settings.set_gtk_xft_antialias(1);
        settings.set_gtk_xft_hinting(1);
        settings.set_gtk_xft_hintstyle(Some("hintslight"));
        settings.set_gtk_xft_rgba(Some("none"));
        // 96 dpi, in 1024ths.
        settings.set_gtk_xft_dpi(96 * 1024);
    }
}

/// "m:ss" for the timings label, "h:mm:ss" from an hour up.
pub fn format_time(seconds: f64) -> String {
    if seconds.is_nan() || seconds <= 0.0 {
        return "0:00".to_owned();
    }
    let total = seconds as u64;
    if total >= 3600 {
        return format!("{}:{:02}:{:02}", total / 3600, (total % 3600) / 60, total % 60);
    }
    format!("{}:{:02}", total / 60, total % 60)
}

// Compiled once. These ran on every cover load, on the GTK thread, and building
// a regex costs about a millisecond: 7% of main-thread time in a sysprof capture.
static SIGNATURE_PARAMS: std::sync::LazyLock<regex::Regex> = std::sync::LazyLock::new(|| regex::Regex::new(r"([?&])(sqp|rs)=[^&]*&?").expect("static regex"));
static WIDTH_HEIGHT: std::sync::LazyLock<regex::Regex> = std::sync::LazyLock::new(|| regex::Regex::new(r"([=-])w\d+-h\d+").expect("static regex"));
static SQUARE_SIZE: std::sync::LazyLock<regex::Regex> = std::sync::LazyLock::new(|| regex::Regex::new(r"([=-])s\d+(-|$)").expect("static regex"));

/// Port of ui.utils.get_high_res_url: ask YouTube's image hosts for a sharper size.
pub fn high_res_url(url: &str, target_size: Option<u32>) -> String {
    if url.is_empty() {
        return String::new();
    }
    let clean = if url.contains("vi_locker") || url.contains("/pl_c/") {
        url.to_owned()
    } else {
        SIGNATURE_PARAMS.replace_all(url, "$1").replace("?&", "?").trim_end_matches(['?', '&']).to_owned()
    };
    if clean.contains("i.ytimg.com") {
        for quality in ["maxresdefault", "sddefault", "hqdefault", "mqdefault", "default"] {
            if clean.contains(quality) {
                return clean.replace(quality, "maxresdefault");
            }
        }
        return clean;
    }
    let dim = target_size.map(|s| s * 2).unwrap_or(544);
    if clean.contains("googleusercontent.com") || clean.contains("ggpht.com") {
        if WIDTH_HEIGHT.is_match(&clean) {
            return WIDTH_HEIGHT.replace_all(&clean, format!("${{1}}w{dim}-h{dim}")).into_owned();
        }
        return SQUARE_SIZE.replace_all(&clean, format!("${{1}}s{dim}$2")).into_owned();
    }
    clean
}

/// Port of suppress_hover_while_scrolling: while the content scrolls, stop
/// pointer hit-testing on it so GTK does no per-frame hover restyle of the
/// row sliding under a stationary pointer, and restore it once motion settles.
///
/// No class goes on the scrolled window for this. A class on an ancestor restyles
/// every widget below it, twice per scroll, and on the history page's few hundred
/// rows each restyle outlasted the settle timer: 5 frames a second while scrolling.
pub fn suppress_hover_while_scrolling(scrolled: &gtk::ScrolledWindow) {
    // A touch screen has no hover to suppress. Toggling the target cleared the hover and press state of every
    // container under the finger, and on the home feed that restyled thousands of widgets as each swipe began and ended.
    if cfg!(target_os = "android") {
        return;
    }
    const SETTLE: std::time::Duration = std::time::Duration::from_millis(110);
    let pending: Rc<RefCell<Option<glib::SourceId>>> = Rc::new(RefCell::new(None));
    let weak = scrolled.downgrade();
    let on_scroll = move |_: &gtk::Adjustment| {
        let Some(scrolled) = weak.upgrade() else { return };
        let previous = pending.borrow_mut().take();
        match previous {
            Some(id) => id.remove(),
            None => {
                if let Some(child) = scrolled.child() {
                    child.set_can_target(false);
                }
            }
        }
        let weak = weak.clone();
        let slot = pending.clone();
        let id = glib::timeout_add_local_once(SETTLE, move || {
            slot.borrow_mut().take();
            if let Some(scrolled) = weak.upgrade() {
                if let Some(child) = scrolled.child() {
                    child.set_can_target(true);
                }
            }
        });
        pending.replace(Some(id));
    };
    // Both axes: card strips and pill rows scroll sideways under the pointer too.
    scrolled.hadjustment().connect_value_changed(on_scroll.clone());
    scrolled.vadjustment().connect_value_changed(on_scroll);
}

/// Keep `content` out of window-wide restyles while `host` is off screen.
///
/// A new stylesheet or window class restyles every visible widget, mapped or
/// not. The appearance code does that on each track change, and with the home
/// feed under a pushed page, the other tabs and two queue lists that was about
/// 9,500 widgets and 500 ms per restyle on a Pixel 3a. Invisible widgets are
/// skipped and catch up once, when they are shown again.
pub fn style_only_while_shown(host: &impl IsA<gtk::Widget>, content: &impl IsA<gtk::Widget>) {
    // A page built off screen, such as a tab never opened, gets no unmap to start from.
    if !host.is_mapped() {
        content.set_visible(false);
    }
    let content = content.upcast_ref::<gtk::Widget>().downgrade();
    let shown = content.clone();
    host.connect_map(move |_| {
        if let Some(content) = shown.upgrade() {
            content.set_visible(true);
        }
    });
    host.connect_unmap(move |host| {
        // Not inside unmap: hiding a child while GTK walks the tree is not allowed.
        let (host, content) = (host.downgrade(), content.clone());
        glib::idle_add_local_once(move || {
            if let (Some(host), Some(content)) = (host.upgrade(), content.upgrade()) {
                if !host.is_mapped() {
                    content.set_visible(false);
                }
            }
        });
    });
}

/// Call `on_click` for a click that lands on nothing of its own: the
/// background, a cover, a label. A button, a slider, a text field, a list row
/// and whatever scrolls keep their clicks, and a drag is not a click.
pub fn on_background_click(root: &impl IsA<gtk::Widget>, on_click: impl Fn() + 'static) {
    let click = gtk::GestureClick::builder().button(gdk::BUTTON_PRIMARY).propagation_phase(gtk::PropagationPhase::Bubble).build();
    let root_w = root.upcast_ref::<gtk::Widget>().downgrade();
    click.connect_released(move |gesture, presses, x, y| {
        let Some(root) = root_w.upgrade() else { return };
        if presses != 1 {
            return;
        }
        // A click inside an open menu belongs to the menu, wherever under it the pointer is.
        let focus = root.root().and_then(|window| window.focus());
        if focus.is_some_and(|f| f.ancestor(gtk::Popover::static_type()).is_some()) {
            return;
        }
        let mut at = root.pick(x, y, gtk::PickFlags::DEFAULT);
        while let Some(widget) = at.filter(|w| *w != root) {
            let taken = widget.is::<gtk::Button>()
                || widget.is::<gtk::MenuButton>()
                || widget.is::<gtk::Range>()
                || widget.is::<gtk::Editable>()
                || widget.is::<gtk::Switch>()
                || widget.is::<gtk::ListBoxRow>()
                || widget.is::<gtk::ScrolledWindow>()
                || widget.is::<gtk::Popover>();
            if taken {
                return;
            }
            at = widget.parent();
        }
        gesture.set_state(gtk::EventSequenceState::Claimed);
        on_click();
    });
    root.add_controller(click);
}

pub fn copy_to_clipboard(text: &str) {
    if let Some(display) = gdk::Display::default() {
        display.clipboard().set_text(text);
    }
}

/// Toast through the nearest ToastOverlay above `widget`. Popovers count as descendants of their parent.
pub fn toast(widget: &impl IsA<gtk::Widget>, message: &str) {
    if let Some(overlay) = widget.ancestor(adw::ToastOverlay::static_type()).and_downcast::<adw::ToastOverlay>() {
        // Plain text: a title with an ampersand is not valid markup, and the toast came up blank.
        overlay.add_toast(adw::Toast::builder().title(message).use_markup(false).build());
    } else {
        tracing::info!(message, "toast without overlay");
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_time_past_the_hour_shows_hours() {
        assert_eq!(format_time(59.9), "0:59");
        assert_eq!(format_time(3599.0), "59:59");
        assert_eq!(format_time(7477.0), "2:04:37");
    }

    #[test]
    fn a_cover_address_is_resized_and_loses_its_signature() {
        assert_eq!(high_res_url("https://lh3.googleusercontent.com/abc=w120-h120-l90-rj", Some(56)), "https://lh3.googleusercontent.com/abc=w112-h112-l90-rj");
        assert_eq!(high_res_url("https://lh3.googleusercontent.com/abc=s88", None), "https://lh3.googleusercontent.com/abc=s544");
        // The second parameter survives, as it does in Python: once the first is
        // gone nothing precedes it for the pattern to anchor on. ytimg ignores it.
        assert_eq!(high_res_url("https://i.ytimg.com/vi/x/hqdefault.jpg?sqp=a&rs=b", Some(56)), "https://i.ytimg.com/vi/x/maxresdefault.jpg?rs=b");
        // A playlist cover 404s without its signature, so it is left as it came.
        let signed = "https://i.ytimg.com/pl_c/PL1/studio_square_thumbnail.jpg?sqp=a&rs=b";
        assert_eq!(high_res_url(signed, Some(150)), signed);
        assert_eq!(high_res_url("", None), "");
    }
}
