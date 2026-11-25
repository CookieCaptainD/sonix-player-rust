//! "Transfer" (wifitransfer.c): the page that puts the microSD on the network
//! so a browser on the same Wi-Fi can drop music onto it.
//!
//! The page itself is the switch, as in the stock player: the server comes up
//! when switched on here and goes down when the page is left. Hence the
//! warning it prints -- "keep this page open; closing it closes the
//! connection" -- which is literal, not advice.

use crate::lv::{self, font, sys::*, Obj, Timer, Ui};
use crate::nowplaying::player;
use crate::screens;
use crate::shell::gui::{self, GuiConfig};
use crate::shell::theme::{self, STYLE_TEXT, STYLE_TEXT_DIM};
use crate::shell::{confirm, settingsrow, switcher};
use sonix_system::audio::player as audio;
use sonix_system::core::lang::{tr, trf};
use sonix_system::device::{self, led, system::storage};
use sonix_system::library::library::scan;
use sonix_system::net::{wifi, wifitransfer};
use sonix_system::streaming::{radio, streamturn};

// Half a second: "turning on" lingering after the server is listening reads
// as a slow player.
const POLL_MS: u32 = 500;
// The stock player puts its server back every fifteen seconds if it died.
const WATCHDOG_TICKS: i32 = 30;
// How long the link has to be gone before the page believes it. One sample is
// not enough: `wpa_cli status` says SCANNING during a background scan of a
// good link, or nothing when a read races a busy supplicant, and either would
// tear the server down with an upload in flight. Three seconds running.
const LINK_GRACE_TICKS: i32 = 6;

// Keys from the stock firmware's own strings for this page.
const HELP: &str = "wifitransfer_address_note";
const WARN1: &str = "wifitransfer_same_network_note";
const WARN2: &str = "wifitransfer_keep_open_note";
const STOP_PLAY: &str = "wifitransfer_stops_playback";

static TOGGLE: Ui<Option<Obj>> = Ui::new(None);
static STATUS: Ui<Option<Obj>> = Ui::new(None);
static URL: Ui<Option<Obj>> = Ui::new(None);
static ADDR: Ui<Option<Obj>> = Ui::new(None);
static WARN1_L: Ui<Option<Obj>> = Ui::new(None);
static WARN2_L: Ui<Option<Obj>> = Ui::new(None);
static WIFI_ROW: Ui<Option<Obj>> = Ui::new(None);
static POLL: Ui<Option<Timer>> = Ui::new(None);
static WATCHDOG: Ui<i32> = Ui::new(0);
static LINK_MISSING: Ui<i32> = Ui::new(0);
/// From the confirmation accepted until the page is gone, so the back guard
/// does not ask a second time on the way out.
static LEAVING: Ui<bool> = Ui::new(false);
/// Set by page_open_started(): the next arrival turns the switch on.
static START_ON_LOAD: Ui<bool> = Ui::new(false);

/// The page's screen, once built.
pub fn screen() -> Option<Obj> {
    screens::WIFITRANSFER.get()
}

/// The kernel's answer (an ioctl, no fork, no flap). It does not say whether
/// the radio is on: a switched-off interface keeps its address here.
fn wifi_has_address() -> bool {
    wifi::interface_address().is_some()
}

/// What AirPlay, DLNA and SonixLink decide by.
fn wifi_is_connected() -> bool {
    let s = wifi::status();
    s.state == wifi::State::Connected && !s.ip.is_empty()
}

/// Not a poll's opinion: the player writes it the moment Wi-Fi is switched off.
fn wifi_is_off() -> bool {
    wifi::status().state == wifi::State::Off
}

/// One poll's evidence folded into the missing-link counter: off is believed
/// at once, a network or an address clears it, anything else counts up.
fn link_step(missing: i32, off: bool, present: bool) -> i32 {
    if off {
        LINK_GRACE_TICKS
    } else if present {
        0
    } else {
        (missing + 1).min(LINK_GRACE_TICKS)
    }
}

fn link_note() {
    let off = wifi_is_off();
    let present = !off && (wifi_is_connected() || wifi_has_address());
    LINK_MISSING.set(link_step(LINK_MISSING.get(), off, present));
}

/// The debounced answer, the only one anything acts on.
fn wifi_link_is_up() -> bool {
    LINK_MISSING.get() < LINK_GRACE_TICKS
}

fn switch_is_on() -> bool {
    TOGGLE.get().is_some_and(|t| t.has_state(LV_STATE_CHECKED))
}

fn set_switch(on: bool) {
    if let Some(t) = TOGGLE.get() {
        t.set_state(LV_STATE_CHECKED, on);
    }
}

fn hide(o: &Ui<Option<Obj>>, h: bool) {
    if let Some(o) = o.get() {
        o.hidden(h);
    }
}

/// Setting a label's text redraws it even when unchanged; five labels twice a
/// second, the address at 32 px included, would redraw the page for nothing.
fn set_text(o: &Ui<Option<Obj>>, text: &str) {
    if let Some(l) = o.get() {
        if l.get_text() != text {
            l.text(text);
        }
    }
}

fn hide_details() {
    for o in [&URL, &ADDR, &WARN1_L, &WARN2_L] {
        hide(o, true);
    }
}

fn set_disabled(d: bool) {
    if let Some(t) = TOGGLE.get() {
        t.set_state(LV_STATE_DISABLED, d);
    }
}

/// Everything below the switch, from the state the page is in.
fn refresh() {
    if !wifitransfer::available() {
        set_text(&STATUS, &tr("wifitransfer_unavailable"));
        set_disabled(true);
        hide_details();
        hide(&WIFI_ROW, true);
        return;
    }
    if !wifi_link_is_up() {
        // The stock player says this in a modal; saying what is missing and
        // offering the way there does the same without a dialog to dismiss.
        set_text(&STATUS, &tr("enable_wi_fi_first"));
        set_disabled(true);
        hide_details();
        hide(&WIFI_ROW, false);
        return;
    }
    set_disabled(false);
    hide(&WIFI_ROW, true);
    if !switch_is_on() {
        set_text(&STATUS, &tr("wifitransfer_off_note"));
        hide_details();
        return;
    }
    // The first start also copies the web page into the writable partition:
    // until the server listens there is no address worth printing.
    if !wifitransfer::running() {
        set_text(&STATUS, &tr("turning_on"));
        hide_details();
        return;
    }
    // The name first, the address under it: the name is the one worth typing,
    // the address the one an Android browser (no .local) can use.
    let name = wifitransfer::url();
    let address = wifitransfer::address();
    set_text(&STATUS, &tr(HELP));
    if !name.is_empty() {
        set_text(&URL, &name);
        if !address.is_empty() {
            set_text(&ADDR, &trf("wifitransfer_or", &[&address]));
        }
        hide(&ADDR, address.is_empty());
    } else {
        set_text(&URL, if address.is_empty() { "--" } else { &address });
        hide(&ADDR, true);
    }
    set_text(&WARN1_L, &tr(WARN1));
    set_text(&WARN2_L, &tr(WARN2));
    for o in [&URL, &WARN1_L, &WARN2_L] {
        hide(o, false);
    }
}

/// The browser can delete or overwrite the playing file, so playback pauses
/// (keeping the track loaded for a one-tap resume). A station is stopped: a
/// live stream has no position to come back to.
fn stop_playback_and_warn() {
    if radio::is_active() {
        if !radio::is_playing() {
            return;
        }
        radio::stop();
        player::refresh_now_playing();
    } else if audio::status() == audio::Status::Playing {
        player::key_play_pause(); // through the player, so the sheet and bar follow
    } else {
        return;
    }
    gui::notify_popup(STOP_PLAY);
}

/// The browser may have changed the card: looked at the same way as a card
/// back from a computer.
fn transfer_finished() {
    storage::card_files_recheck();
    scan::card_returned(&device::sd_root().unwrap_or_default());
}

fn set_transfer(on: bool) {
    if on {
        // The page is written out when the server starts; the accent may have
        // changed since the last time.
        let a = theme::theme().accent;
        wifitransfer::set_accent((u32::from(a.red) << 16) | (u32::from(a.green) << 8) | u32::from(a.blue));
    }
    wifitransfer::set_enabled(on);
    WATCHDOG.set(0);
    if !on {
        transfer_finished();
    }
    // The light follows at once; the status bar's poll would lag up to 5 s.
    led::set_wifi_transfer(on);
    // While the server is up every status poll is a fork of the whole player.
    wifi::set_status_poll_slow(on);
    if on {
        stop_playback_and_warn();
        // A streaming track stopped only because its file has not arrived
        // would start the moment it lands: drop what is in flight.
        streamturn::abandon_all();
    }
    refresh();
}

fn toggle_changed() {
    let on = switch_is_on();
    if on && !wifitransfer::available() {
        set_switch(false);
        gui::notify_popup("wifitransfer_unavailable");
        return;
    }
    if on && !wifi_is_connected() {
        set_switch(false);
        gui::notify_popup("enable_wi_fi_first");
        return;
    }
    set_transfer(on);
}

/// The chevron while the server is up: leaving takes the server (and any
/// upload) with it, so ask first.
fn back_guard() -> bool {
    if LEAVING.get() || !switch_is_on() {
        return false;
    }
    confirm::show(
        Some("wifitransfer_leave_transfer"),
        Some("wifitransfer_off_confirm_note"),
        Some("wifitransfer_turn_off"),
        Some(Box::new(|| {
            LEAVING.set(true);
            set_switch(false);
            set_transfer(false);
            // A turn later: going back inside the dialog's own handler is
            // undone as the dialog finishes closing.
            lv::async_call(|| {
                switcher::back(); // the guard lets it through now
                LEAVING.set(false);
            });
        })),
    );
    true
}

fn poll() {
    let was_up = wifi_link_is_up();
    link_note();
    refresh();
    if !switch_is_on() {
        return;
    }
    // The network went away under a running server: hand the port back.
    if !wifi_link_is_up() {
        if was_up {
            let why = if wifi_is_off() { "the radio has been switched off" } else { "wlan0 has had no network for three seconds" };
            println!("wifitransfer: {why}; switching the server off");
        }
        set_switch(false);
        set_transfer(false);
        return;
    }
    let w = WATCHDOG.get() + 1;
    WATCHDOG.set(if w >= WATCHDOG_TICKS { 0 } else { w });
    if w >= WATCHDOG_TICKS {
        wifitransfer::watchdog();
    }
}

fn screen_loaded() {
    LEAVING.set(false);
    WATCHDOG.set(0);
    // Answered at once on arrival: the grace period protects a running server
    // from one bad sample, and nothing is running yet.
    LINK_MISSING.set(if wifi_is_connected() || wifi_has_address() { 0 } else { LINK_GRACE_TICKS });
    // What the server is doing, not what it did last time the page was open.
    set_switch(wifitransfer::enabled() && wifitransfer::available());
    if START_ON_LOAD.replace(false) && !switch_is_on() && wifitransfer::available() && wifi_is_connected() {
        set_switch(true);
        set_transfer(true);
    }
    refresh();
    if let Some(t) = POLL.get() {
        t.resume();
        t.ready();
    }
}

/// Whatever route was taken off the page, the server does not outlive it: an
/// unauthenticated file server running as root is not left behind by accident.
fn screen_unloaded() {
    if let Some(t) = POLL.get() {
        t.pause();
    }
    if wifitransfer::enabled() {
        wifitransfer::set_enabled(false);
        led::set_wifi_transfer(false);
        transfer_finished();
    }
    wifi::set_status_poll_slow(false);
}

/// Opens the page with the server starting, as if its switch had been turned
/// on there (the control centre's button; the caller has checked
/// availability and Wi-Fi).
pub fn page_open_started() {
    let Some(s) = screen() else { return };
    START_ON_LOAD.set(true);
    if lv::screen_active() == s {
        s.send_event(LV_EVENT_SCREEN_LOADED, std::ptr::null_mut());
    } else {
        switcher::switch_screen(s);
    }
}

/// Stops the server and turns the switch off, wherever the page is.
pub fn page_stop() {
    set_switch(false);
    if wifitransfer::enabled() {
        set_transfer(false);
    }
}

/// The address is painted in the accent once; follow later accent changes.
fn refresh_accent() {
    if let Some(l) = URL.get() {
        l.style_text_color(theme::theme().accent, 0);
    }
}

fn wrap_label(parent: Obj, dim: bool, f: lv::Font) -> Obj {
    let l = Obj::label(parent);
    l.width(lv::pct(100));
    l.long_mode(LV_LABEL_LONG_MODE_WRAP);
    l.add_style(if dim { &STYLE_TEXT_DIM } else { &STYLE_TEXT }, 0);
    l.style_text_font(f, 0);
    l.style_text_align(LV_TEXT_ALIGN_CENTER, 0);
    l
}

pub fn init(cfg: &GuiConfig) {
    let Some(screen) = screen() else { return };
    let c = settingsrow::page(screen, cfg, "transfer");
    let (_, toggle) = settingsrow::toggle(c, "wifitransfer_title", |_| toggle_changed());
    TOGGLE.set(Some(toggle));

    let status = wrap_label(c, false, font::ui22());
    status.style_pad_hor(4, 0);
    status.style_pad_top(14, 0);
    STATUS.set(Some(status));

    // The address, the whole point of the page: big, centred, in the accent,
    // the way the stock page prints it in blue.
    let url = wrap_label(c, false, font::ui32());
    url.style_text_color(theme::theme().accent, 0);
    url.style_pad_ver(16, 0);
    URL.set(Some(url));

    // The numeric address, quieter: a fallback, not a second offer.
    let addr = wrap_label(c, true, font::ui20());
    addr.style_pad_bottom(14, 0);
    addr.hidden(true);
    ADDR.set(Some(addr));

    let w1 = wrap_label(c, true, font::ui20());
    w1.style_pad_hor(4, 0);
    WARN1_L.set(Some(w1));
    let w2 = wrap_label(c, true, font::ui20());
    w2.style_pad_hor(4, 0);
    w2.style_pad_top(8, 0);
    WARN2_L.set(Some(w2));

    // The way out of "no Wi-Fi", the only other thing this page offers.
    let (row, _) = settingsrow::add(c, "wi_fi_settings", false, |_| switcher::switch_screen(screens::WIFISETTINGS.obj()));
    row.style_margin_top(16, 0);
    row.hidden(true);
    WIFI_ROW.set(Some(row));

    let t = Timer::new(POLL_MS, |_| poll());
    t.pause();
    POLL.set(Some(t));

    screen.on(LV_EVENT_SCREEN_LOADED, |_| screen_loaded());
    screen.on(LV_EVENT_SCREEN_UNLOADED, |_| screen_unloaded());
    // The chevron is the way out, and it asks first.
    switcher::set_back_guard(Some(screen), back_guard);
    theme::register_refresh(refresh_accent);
    refresh();
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn link_debounce() {
        let mut m = 0;
        for _ in 0..LINK_GRACE_TICKS - 1 {
            m = link_step(m, false, false);
        }
        assert!(m < LINK_GRACE_TICKS);
        m = link_step(m, false, false);
        assert_eq!(m, LINK_GRACE_TICKS);
        assert_eq!(link_step(m, false, false), LINK_GRACE_TICKS);
        assert_eq!(link_step(m, false, true), 0);
        assert_eq!(link_step(0, true, false), LINK_GRACE_TICKS);
    }
}
