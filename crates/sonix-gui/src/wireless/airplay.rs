//! The AirPlay receiver's page (airplay.c).
//!
//! The page only hosts the switch: turning AirPlay on here leaves it on, and a
//! phone can carry on playing while the player is used for something else.
//! That is how the stock firmware behaves, and how a receiver has to work --
//! its job is to stay findable.

use crate::lv::{self, font, prop, sys::*, Obj, Timer, Ui, OPA_40};
use crate::screens;
use crate::shell::gui::{self, GuiConfig};
use crate::shell::icons::ICON_AIRPLAY_PAGE;
use crate::shell::theme::{self, STYLE_ICON, STYLE_TEXT, STYLE_TEXT_DIM};
use crate::shell::{scrolltext, settingsrow, switcher};
use sonix_system::core::lang::tr;
use sonix_system::net::wifi;
use sonix_system::remote::airplay;

const POLL_MS: u32 = 400;

// The waiting text is HiBy's own (their wifi.ini): their wording for this
// exact screen beats inventing a new one.
const WAIT: &str = "airplay_waiting";
const CONNECTED: &str = "connected";
const UNAVAILABLE: &str = "airplay_unavailable";
const OFF_HELP: &str = "airplay_off_note";
const STARTING: &str = "turning_on";

static TOGGLE: Ui<Option<Obj>> = Ui::new(None);
static GLYPH: Ui<Option<Obj>> = Ui::new(None);
static TITLE: Ui<Option<Obj>> = Ui::new(None);
static ARTIST: Ui<Option<Obj>> = Ui::new(None);
static ALBUM: Ui<Option<Obj>> = Ui::new(None);
static STATUS: Ui<Option<Obj>> = Ui::new(None);
static WIFI_ROW: Ui<Option<Obj>> = Ui::new(None);
static POLL: Ui<Option<Timer>> = Ui::new(None);

/// The page's screen, once built.
pub fn screen() -> Option<Obj> {
    screens::AIRPLAY.get()
}

fn hide(o: &Ui<Option<Obj>>, h: bool) {
    if let Some(o) = o.get() {
        o.hidden(h);
    }
}

fn switch_is_on() -> bool {
    TOGGLE.get().is_some_and(|t| t.has_state(LV_STATE_CHECKED))
}

fn set_switch(on: bool) {
    if let Some(t) = TOGGLE.get() {
        t.set_state(LV_STATE_CHECKED, on);
    }
}

fn set_disabled(d: bool) {
    if let Some(t) = TOGGLE.get() {
        t.set_state(LV_STATE_DISABLED, d);
    }
}

fn status_text(s: &str) {
    if let Some(l) = STATUS.get() {
        l.text(s);
    }
}

fn wifi_is_connected() -> bool {
    let s = wifi::status();
    s.state == wifi::State::Connected && !s.ip.is_empty()
}

/// A metadata line: shown with its text, or taken out of the layout.
fn set_line(label: &Ui<Option<Obj>>, text: &str) {
    if text.is_empty() {
        hide(label, true);
        return;
    }
    scrolltext::set(label.get(), text);
    hide(label, false);
}

/// Everything under the switch belongs to a running receiver; with the
/// switch off there is nothing for it to say.
fn hide_receiver() {
    for o in [&GLYPH, &TITLE, &ARTIST, &ALBUM] {
        hide(o, true);
    }
}

fn refresh() {
    if !airplay::available() {
        status_text(&tr(UNAVAILABLE));
        set_disabled(true);
        hide_receiver();
        hide(&WIFI_ROW, true);
        return;
    }
    if !wifi_is_connected() {
        // The same wording as every other network-dependent page, in the
        // normal text colour: an instruction, not a footnote.
        status_text(&tr("enable_wi_fi_first"));
        if let Some(l) = STATUS.get() {
            l.style_text_color(theme::theme().text_primary, 0);
        }
        set_disabled(true);
        hide_receiver();
        hide(&WIFI_ROW, false);
        return;
    }
    if let Some(l) = STATUS.get() {
        l.remove_local_prop(prop::TEXT_COLOR, 0);
    }
    set_disabled(false);
    hide(&WIFI_ROW, true);

    if !switch_is_on() {
        status_text(&tr(OFF_HELP));
        hide_receiver();
        return;
    }
    // On, but shairport takes a moment: sys_server queues the request and
    // looks at its queue once a second. Until the receiver is really up there
    // is nothing to look for on the phone.
    if !airplay::running() {
        status_text(&tr(STARTING));
        hide_receiver();
        return;
    }
    let s = airplay::state();
    hide(&GLYPH, false);
    set_line(&TITLE, &s.title);
    set_line(&ARTIST, &s.artist);
    set_line(&ALBUM, &s.album);
    if s.connected {
        status_text(&tr(CONNECTED));
        return;
    }
    // Nothing has claimed the receiver yet: say what to look for on the phone
    // -- the stock screen just says "wait", not much help the first time.
    status_text(&format!("{}\n\u{ab}{}\u{bb}", tr(WAIT), airplay::name()));
}

fn poll() {
    refresh();
    if !switch_is_on() {
        return;
    }
    // The network went away under a running receiver: nothing is left for a
    // sender to reach the player on.
    if !wifi_is_connected() {
        set_switch(false);
        set_receiver(false);
    }
}

/// Switching the receiver on does not stop the music: on means
/// "discoverable", not "playing". The pause lives in the audio receive thread,
/// which stops local playback once the first bytes from a phone arrive.
fn set_receiver(on: bool) {
    airplay::set_enabled(on);
    refresh();
}

fn toggle_changed() {
    let on = switch_is_on();
    if on && !airplay::available() {
        set_switch(false);
        gui::notify_popup(UNAVAILABLE);
        return;
    }
    if on && !wifi_is_connected() {
        set_switch(false);
        gui::notify_popup("enable_wi_fi_first");
        return;
    }
    set_receiver(on);
}

/// The switch says what the receiver is doing, not what it was doing last
/// time the page was open.
fn sync_switch() {
    set_switch(airplay::enabled() && airplay::available());
}

fn screen_loaded() {
    set_line(&TITLE, "");
    set_line(&ARTIST, "");
    set_line(&ALBUM, "");
    sync_switch();
    refresh();
    if let Some(t) = POLL.get() {
        t.resume();
        t.ready();
    }
}

fn dim_label(parent: Obj, f: lv::Font) -> Obj {
    let l = Obj::label(parent);
    l.width(lv::pct(100));
    l.add_style(&STYLE_TEXT_DIM, 0);
    l.style_text_font(f, 0);
    l.style_text_align(LV_TEXT_ALIGN_CENTER, 0);
    l
}

pub fn init(cfg: &GuiConfig) {
    let Some(screen) = screen() else { return };
    let c = settingsrow::page(screen, cfg, "airplay");
    let (_, toggle) = settingsrow::toggle(c, "airplay", |_| toggle_changed());
    TOGGLE.set(Some(toggle));

    // No artwork: the receiver has one job and a picture of the last track is
    // not part of it. What is left is the section's own glyph, quiet enough to
    // read as a mark rather than a control.
    let glyph = Obj::image(c);
    glyph.src(&ICON_AIRPLAY_PAGE);
    glyph.add_style(&STYLE_ICON, 0);
    glyph.style_image_opa(OPA_40, 0);
    glyph.style_margin_top(40, 0);
    glyph.style_margin_bottom(28, 0);
    unsafe { lv_obj_set_style_align(glyph.raw(), LV_ALIGN_CENTER as _, 0) };
    GLYPH.set(Some(glyph));

    let title = Obj::label(c);
    title.width(lv::pct(100));
    title.add_style(&STYLE_TEXT, 0);
    title.style_text_font(font::ui26(), 0);
    title.style_text_align(LV_TEXT_ALIGN_CENTER, 0);
    scrolltext::apply(Some(title));
    TITLE.set(Some(title));

    let artist = dim_label(c, font::ui22());
    artist.style_pad_top(6, 0);
    scrolltext::apply(Some(artist));
    ARTIST.set(Some(artist));

    let album = dim_label(c, font::ui20());
    scrolltext::apply(Some(album));
    ALBUM.set(Some(album));

    let status = dim_label(c, font::ui20());
    status.long_mode(LV_LABEL_LONG_MODE_WRAP);
    status.style_pad_hor(4, 0);
    status.style_pad_top(14, 0);
    STATUS.set(Some(status));

    // As on the Wi-Fi transfer page: the notice says what is missing, the
    // Wi-Fi settings row leads to where it gets fixed.
    let (row, _) = settingsrow::add(c, "wi_fi_settings", false, |_| switcher::switch_screen(screens::WIFISETTINGS.obj()));
    row.style_margin_top(16, 0);
    row.hidden(true);
    WIFI_ROW.set(Some(row));

    let t = Timer::new(POLL_MS, |_| poll());
    t.pause();
    POLL.set(Some(t));

    screen.on(LV_EVENT_SCREEN_LOADED, |_| screen_loaded());
    // The control centre switched the service with the page open under it:
    // the switch and the lines under it follow, nothing else is touched.
    screen.on(LV_EVENT_REFRESH, |_| {
        sync_switch();
        refresh();
    });
    // Deliberately does not stop the receiver: like the stock firmware's, it
    // keeps running when the page is left. Only the polling stops.
    screen.on(LV_EVENT_SCREEN_UNLOADED, |_| {
        if let Some(t) = POLL.get() {
            t.pause();
        }
    });
    refresh();
}
