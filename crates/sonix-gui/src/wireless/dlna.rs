//! The DLNA receiver page (dlna.c).
//!
//! Like the AirPlay one: the switch is the feature and the page is only where
//! it lives. Switched on, the player appears in the device list of any app
//! that can send music over the network, and stays there after leaving.
//!
//! This module also holds the tick that carries out the commands arriving from
//! the phone: they come in on a network thread, but acting on them touches
//! playback, which belongs to the UI thread. That is why the tick does not
//! stop when the page is left.

use crate::lv::{self, font, prop, sys::*, Obj, Timer, Ui, OPA_40};
use crate::nowplaying::player;
use crate::screens;
use crate::shell::gui::{self, GuiConfig};
use crate::shell::icons::ICON_DLNA_PAGE;
use crate::shell::theme::{self, STYLE_ICON, STYLE_TEXT, STYLE_TEXT_DIM};
use crate::shell::{scrolltext, settingsrow, switcher, volume_overlay};
use sonix_system::audio::{alsa_controls as alsa, player as audio};
use sonix_system::core::lang::tr;
use sonix_system::device;
use sonix_system::net::wifi;
use sonix_system::playback::device_state;
use sonix_system::remote::dlna::{self, Command};

// The pump does not tick at the page's rate: commands arrive while the page
// is closed too, and that is exactly when they have to work.
const PUMP_MS: u32 = 120;
// How slowly the pump ticks while DLNA is off. It cannot stop (it is also
// what notices DLNA being switched on), but with the service down no command
// can arrive; touching the switch restores the fast period directly.
const PUMP_IDLE_MS: u32 = 2000;
const PAGE_POLL_MS: u32 = 400;

const UNAVAILABLE: &str = "dlna_unavailable";
const OFF_HELP: &str = "dlna_off_note";
const STARTING: &str = "turning_on";
const WAIT: &str = "dlna_waiting_for_a_device";
const RECEIVING: &str = "dlna_playing_from_dlna";
const FETCHING: &str = "dlna_downloading_the_track";
const NO_CARD: &str = "dlna_no_card_note";

static TOGGLE: Ui<Option<Obj>> = Ui::new(None);
static GLYPH: Ui<Option<Obj>> = Ui::new(None);
static TITLE: Ui<Option<Obj>> = Ui::new(None);
static ARTIST: Ui<Option<Obj>> = Ui::new(None);
static ALBUM: Ui<Option<Obj>> = Ui::new(None);
static STATUS: Ui<Option<Obj>> = Ui::new(None);
static WIFI_ROW: Ui<Option<Obj>> = Ui::new(None);
static PAGE_TIMER: Ui<Option<Timer>> = Ui::new(None);
static PUMP: Ui<Option<Timer>> = Ui::new(None);

/// The page's screen, once built.
pub fn screen() -> Option<Obj> {
    screens::DLNA.get()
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

fn sd_root() -> Option<String> {
    device::sd_root().filter(|r| !r.is_empty())
}

fn set_line(label: &Ui<Option<Obj>>, text: &str) {
    if text.is_empty() {
        hide(label, true);
        return;
    }
    scrolltext::set(label.get(), text);
    hide(label, false);
}

fn hide_receiver() {
    for o in [&GLYPH, &TITLE, &ARTIST, &ALBUM] {
        hide(o, true);
    }
}

// --- the pump: the phone's commands, carried out here ----------------------
// The system side collects them on a network thread and queues them; this is
// the only place playback is touched from.

fn apply_command(cmd: Command) {
    match cmd {
        Command::Play { path, position } => {
            // Pause local playback before DLNA takes over the output.
            if !dlna::owns_playback() && audio::status() == audio::Status::Playing {
                audio::pause();
            }
            // A queue of exactly one track: the real queue lives on the phone,
            // which sends the next track when this one ends. With one entry,
            // auto-advance stops instead of picking something from the library.
            device_state::play_list(std::slice::from_ref(&path), 0);
            if position > 0.5 {
                device_state::seek(position);
            }
            dlna::report_playing(&path);
            player::refresh_now_playing();
            // The track was not asked for here: showing the player is the only
            // way to signal that something is happening.
            if !player::sheet_is_open() {
                player::sheet_open(true);
            }
        }
        Command::Pause => {
            if audio::status() == audio::Status::Playing {
                player::key_play_pause();
            }
        }
        Command::Resume => {
            if audio::status() != audio::Status::Playing {
                player::key_play_pause();
            }
        }
        Command::Stop => {
            device_state::stop();
            dlna::report_stopped();
            player::refresh_now_playing();
        }
        Command::Seek(p) => device_state::seek(p),
        Command::Volume(v) => {
            alsa::set_volume_percent(v);
            volume_overlay::show(alsa::volume_percent());
        }
        #[allow(unreachable_patterns)]
        _ => {}
    }
}

fn pump_period() -> u32 {
    if dlna::enabled() {
        PUMP_MS
    } else {
        PUMP_IDLE_MS
    }
}

/// Puts the pump back at the rate the current state calls for.
fn pump_pace() {
    if let Some(t) = PUMP.get() {
        t.set_period(pump_period());
    }
}

fn pump(t: Timer) {
    // Eight wakeups a second for a service that is off is a cost paid all
    // night in standby.
    t.set_period(pump_period());
    if !dlna::enabled() {
        return;
    }
    while let Some(cmd) = dlna::take_command() {
        apply_command(cmd);
    }
    if !dlna::owns_playback() {
        return;
    }
    // Something else has taken the player (a local track, the radio): DLNA
    // has nothing left to report, and the phone learns it on its next request.
    if !dlna::owns_path(&audio::current_file()) {
        dlna::report_stopped();
        return;
    }
    let (pos, dur) = audio::progress();
    dlna::report_progress(pos as i32, dur as i32, alsa::volume_percent());
}

// --- the page ---------------------------------------------------------------

fn refresh() {
    if !dlna::available() {
        status_text(&tr(UNAVAILABLE));
        set_disabled(true);
        hide_receiver();
        hide(&WIFI_ROW, true);
        return;
    }
    if !wifi_is_connected() {
        // The line every network-backed page uses, in the normal text colour:
        // an instruction, not a footnote.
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
        status_text(&tr(if sd_root().is_some() { OFF_HELP } else { NO_CARD }));
        hide_receiver();
        return;
    }
    let s = dlna::state();
    // The error before "starting": when startup fails, running() stays false
    // forever, and the page would say "starting" indefinitely.
    if !s.error.is_empty() {
        status_text(&tr(&s.error));
        hide_receiver();
        return;
    }
    // On, but dmrd takes a moment to report that it has started.
    if !dlna::running() {
        status_text(&tr(STARTING));
        hide_receiver();
        return;
    }
    hide(&GLYPH, false);
    set_line(&TITLE, &s.title);
    set_line(&ARTIST, &s.artist);
    set_line(&ALBUM, &s.album);
    if s.fetching {
        status_text(&tr(FETCHING));
        return;
    }
    if dlna::owns_playback() {
        status_text(&tr(RECEIVING));
        return;
    }
    // Nothing has claimed the renderer yet: show the name to look for, since
    // a music app's device list never says which name is this player.
    status_text(&format!("{}\n\u{ab}{}\u{bb}", tr(WAIT), dlna::name()));
}

fn page_poll() {
    refresh();
    if !switch_is_on() {
        return;
    }
    // The network went away under a running receiver.
    if !wifi_is_connected() {
        set_switch(false);
        dlna::set_enabled(false);
        refresh();
    }
}

fn toggle_changed() {
    let on = switch_is_on();
    if on && !dlna::available() {
        set_switch(false);
        gui::notify_popup(UNAVAILABLE);
        return;
    }
    if on && !wifi_is_connected() {
        set_switch(false);
        gui::notify_popup("enable_wi_fi_first");
        return;
    }
    if on {
        // The card may have been inserted after boot. Only when one is really
        // there: main has already set a fallback root, and clearing it would
        // leave DLNA nowhere to write.
        match sd_root() {
            Some(root) => dlna::set_root(&root),
            None => gui::notify_popup(NO_CARD),
        }
    }
    dlna::set_enabled(on);
    pump_pace(); // no wait between the switch and the first command served
    refresh();
}

/// The switch reflects what the receiver is doing now.
fn sync_switch() {
    set_switch(dlna::enabled() && dlna::available());
}

fn screen_loaded() {
    set_line(&TITLE, "");
    set_line(&ARTIST, "");
    set_line(&ALBUM, "");
    sync_switch();
    refresh();
    if let Some(t) = PAGE_TIMER.get() {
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
    let c = settingsrow::page(screen, cfg, "dlna");
    let (_, toggle) = settingsrow::toggle(c, "dlna", |_| toggle_changed());
    TOGGLE.set(Some(toggle));

    let glyph = Obj::image(c);
    glyph.src(&ICON_DLNA_PAGE);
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

    // The notice says what is missing, the Wi-Fi settings row leads to where
    // it is fixed.
    let (row, _) = settingsrow::add(c, "wi_fi_settings", false, |_| switcher::switch_screen(screens::WIFISETTINGS.obj()));
    row.style_margin_top(16, 0);
    row.hidden(true);
    WIFI_ROW.set(Some(row));

    let t = Timer::new(PAGE_POLL_MS, |_| page_poll());
    t.pause();
    PAGE_TIMER.set(Some(t));

    // Never stops, not even with the screen off: the bridge between the
    // network thread and playback. It only slows down while DLNA is off.
    PUMP.set(Some(Timer::new(PUMP_IDLE_MS, pump)));
    pump_pace();

    screen.on(LV_EVENT_SCREEN_LOADED, |_| screen_loaded());
    // The control centre switched the service with the page open under it.
    screen.on(LV_EVENT_REFRESH, |_| {
        sync_switch();
        refresh();
    });
    // Leaving the page does not stop the receiver; only the redraw stops.
    screen.on(LV_EVENT_SCREEN_UNLOADED, |_| {
        if let Some(t) = PAGE_TIMER.get() {
            t.pause();
        }
    });
    // No set_root here: main has already called it with the real card or the
    // fallback root, and repeating it now (no card: nothing) would undo it.
    refresh();
}
