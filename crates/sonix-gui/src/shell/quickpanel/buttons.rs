//! The round quick controls: a tap switches, a hold opens the page.

use super::*;
use crate::audio::peqpage;
use crate::lv::prop;
use crate::settings::musicsettings;
use crate::streaming::podcastpage;
use crate::wireless::wifitransfer as wifitransfer_page;
use sonix_system::audio::{alsa_controls as alsa, eq};
use sonix_system::bluetooth::bluetooth;
use sonix_system::net::wifi;
use sonix_system::playback::sleeptimer;
use sonix_system::remote::{airplay, dlna, sonixlink};

pub(super) static BUTTONS: Ui<[Option<Obj>; layout::COUNT]> = Ui::new([None; layout::COUNT]);

fn btn(b: Button) -> Option<Obj> {
    BUTTONS.get()[b as usize]
}

/// First in line for a circle's tap and hold: a press that has become a drag
/// of the sheet or the card ends there, or it would toggle or open a page.
fn guard(e: Event) {
    if PRESS_DRAGGED.get() {
        e.stop_processing();
    }
}

/// A circle in the neutral colour with the glyph centred on it. Presses
/// bubble on to the sheet, so a drag starting on one moves the sheet.
fn make_circle(parent: Obj, glyph: &'static Icon) -> Obj {
    let b = Obj::button(parent);
    b.event_bubble(true);
    b.on(LV_EVENT_CLICKED, guard);
    b.on(LV_EVENT_LONG_PRESSED, guard);
    b.size(CIRCLE_BUTTON_SIZE, CIRCLE_BUTTON_SIZE);
    b.style_radius(RADIUS_CIRCLE, 0);
    b.add_style(&STYLE_SWITCH, 0); // a neutral circle that follows the theme
    b.style_shadow_width(0, 0);
    b.style_border_width(0, 0);

    let icon = Obj::image(b);
    icon.src(&**glyph);
    icon.add_style(&STYLE_ICON, 0);
    icon.style_image_recolor_opa(OPA_COVER, 0);
    icon.center();
    b
}

/// The page a hold opens, looked up at the press: not every page exists when
/// the buttons are made. Gain and line out have none.
fn page(b: Button) -> Option<fn() -> Option<Obj>> {
    Some(match b {
        Button::Wifi => || screens::WIFISETTINGS.get(),
        Button::Bluetooth => || screens::BTSETTINGS.get(),
        Button::Airplay => || screens::AIRPLAY.get(),
        Button::Mseb => musicsettings::mseb_screen,
        Button::Eq => musicsettings::eq_screen,
        Button::Fade | Button::Gapless => musicsettings::fade_screen,
        Button::Sonixlink => || screens::SONIXLINK.get(),
        Button::Peq => peqpage::screen,
        Button::Dlna => || screens::DLNA.get(),
        // The page of each kind of listening, where its length is chosen.
        Button::SleepMusic => musicsettings::playback_screen,
        Button::SleepAudiobook => || screens::AUDIOBOOKSETTINGS.get(),
        Button::SleepPodcast => podcastpage::settings_screen,
        Button::WifiTransfer => || screens::WIFITRANSFER.get(),
        Button::Gain | Button::Lineout => return None,
    })
}

pub(super) fn create(row: Obj) {
    let mut all = [None; layout::COUNT];
    for b in Button::ALL {
        // Gapless draws its state; it starts as off until the first refresh.
        let glyph = if b == Button::Gapless { &ICON_GAPLESS_OFF_QUICK } else { b.icon() };
        let o = make_circle(row, glyph);
        o.on(LV_EVENT_CLICKED, move |_| clicked(b));
        if let Some(screen) = page(b) {
            o.on(LV_EVENT_LONG_PRESSED, move |_| open_page(screen()));
        }
        all[b as usize] = Some(o);
    }
    BUTTONS.set(all);
}

/// Accent fill with a white glyph while on, the neutral circle while off.
fn set_on(b: Button, on: bool) {
    let Some(o) = btn(b) else { return };
    let icon = o.child(0);
    if on {
        o.style_bg_color(theme::theme().accent, 0);
        o.style_bg_opa(OPA_COVER, 0);
        if let Some(i) = icon {
            i.style_image_recolor(lv::WHITE, 0);
        }
    } else {
        o.remove_local_prop(prop::BG_COLOR, 0);
        o.remove_local_prop(prop::BG_OPA, 0);
        if let Some(i) = icon {
            i.remove_local_prop(prop::IMAGE_RECOLOR, 0);
        }
    }
}

/// Lit means it will actually stop the music: the switch and a length. The
/// switch on with the wheels at 00:00 arms nothing.
fn sleep_armed(k: sleeptimer::Kind) -> bool {
    sleeptimer::enabled(k) && sleeptimer::minutes(k) > 0
}

/// Repaints every circle from the state it switches, so the panel shows the
/// truth even when the setting was changed somewhere else.
pub(super) fn refresh() {
    set_on(Button::Eq, eq::enabled());
    set_on(Button::Mseb, eq::mseb::enabled());
    set_on(Button::Wifi, wifi::enabled());
    set_on(Button::Bluetooth, bluetooth::enabled());
    set_on(Button::Fade, musicsettings::fade_enabled());
    set_on(Button::Airplay, airplay::enabled());
    set_on(Button::Sonixlink, sonixlink::enabled());
    set_on(Button::Dlna, dlna::enabled());
    set_on(Button::Peq, eq::peq::enabled());
    set_on(Button::SleepMusic, sleep_armed(sleeptimer::Kind::Music));
    set_on(Button::SleepAudiobook, sleep_armed(sleeptimer::Kind::Audiobook));
    set_on(Button::SleepPodcast, sleep_armed(sleeptimer::Kind::Podcast));
    set_on(Button::WifiTransfer, wifitransfer::enabled());

    // Bit-perfect holds the effects off: their circles are greyed out and take
    // no touch, the hold that opens their page included.
    let pure = audio::bit_perfect();
    for b in [Button::Eq, Button::Mseb, Button::Peq, Button::Fade].into_iter().filter_map(btn) {
        b.set_state(LV_STATE_DISABLED, pure);
        b.style_opa(if pure { OPA_40 } else { OPA_COVER }, 0);
    }

    // Gain has two states rather than on and off: the glyph changes, and the
    // accent marks the loud one.
    let high = musicsettings::high_gain();
    if let Some(i) = btn(Button::Gain).and_then(|o| o.child(0)) {
        i.src(if high { &*ICON_HIGH_GAIN } else { &*ICON_LOW_GAIN });
    }
    set_on(Button::Gain, high);
    set_on(Button::Lineout, alsa::lineout_is_active());

    // Gapless: the two halves closed up while on, apart while off.
    let gapless = musicsettings::gapless_enabled();
    if let Some(i) = btn(Button::Gapless).and_then(|o| o.child(0)) {
        i.src(if gapless { &*ICON_GAPLESS_ON_QUICK } else { &*ICON_GAPLESS_OFF_QUICK });
    }
    set_on(Button::Gapless, gapless);
}

/// After a switch: the circles repaint, and the page under the sheet is told,
/// since it may be the page that setting lives on (pages carrying one answer
/// LV_EVENT_REFRESH by reading it again).
fn toggled() {
    refresh();
    lv::screen_active().send_event(LV_EVENT_REFRESH, std::ptr::null_mut());
}

/// Switching a network service on with no network says so and refuses.
/// Switching off is never gated.
fn network_needed(why: &str) -> bool {
    let s = wifi::status();
    if s.state == wifi::State::Connected && !s.ip.is_empty() {
        return false;
    }
    gui::notify_popup(why);
    true
}

/// Bit-perfect holds the effects off: a click that still reaches one says why.
fn held_by_bit_perfect() -> bool {
    if !audio::bit_perfect() {
        return false;
    }
    crate::shell::toast::plain("bit_perfect_holds_off");
    true
}

/// The level moves the instant line out switches, so the status bar's figure
/// moves with it rather than at its next poll.
fn lineout_applied() {
    refresh();
    topbar::refresh_volume(alsa::volume_percent());
}

fn clicked(b: Button) {
    // The long press that opened the page must not also toggle.
    if LONG_PRESS_CONSUMED.replace(false) {
        return;
    }
    match b {
        Button::Wifi => {
            if !wifi::available() {
                return; // no radio to switch; the settings page explains why
            }
            wifi::set_enabled(!wifi::enabled());
            toggled();
            topbar::refresh_radios();
        }
        Button::Bluetooth => {
            if !bluetooth::available() {
                return;
            }
            bluetooth::set_enabled(!bluetooth::enabled());
            toggled();
            topbar::refresh_radios();
        }
        // The receiver only becomes discoverable: local music stops when a
        // phone actually starts sending, not at this tap.
        Button::Airplay => {
            let want = !airplay::enabled();
            if want {
                if !airplay::available() {
                    gui::notify_popup("airplay_unavailable");
                    return;
                }
                if network_needed("quickpanel_airplay_only_works_over_wi_fi") {
                    return;
                }
            }
            airplay::set_enabled(want);
            toggled();
        }
        Button::Mseb => {
            if !held_by_bit_perfect() {
                musicsettings::set_mseb_enabled(!eq::mseb::enabled());
                toggled();
            }
        }
        Button::Eq => {
            if !held_by_bit_perfect() {
                musicsettings::set_eq_enabled(!eq::enabled());
                toggled();
            }
        }
        Button::Fade => {
            if !held_by_bit_perfect() {
                musicsettings::set_fade_enabled(!musicsettings::fade_enabled());
                toggled();
            }
        }
        Button::Peq => {
            if !held_by_bit_perfect() {
                eq::peq::set_enabled(!eq::peq::enabled());
                toggled();
            }
        }
        Button::Gain => {
            musicsettings::set_high_gain(!musicsettings::high_gain());
            toggled();
        }
        Button::Gapless => {
            musicsettings::set_gapless_enabled(!musicsettings::gapless_enabled());
            toggled();
        }
        Button::Lineout => lineout_clicked(),
        // Bluetooth carries SonixLink too, for a paired phone: Wi-Fi is needed
        // only when Bluetooth is off.
        Button::Sonixlink => {
            let want = !sonixlink::enabled();
            if want && !bluetooth::enabled() && network_needed("sonixlink_needs_wifi_or_bluetooth") {
                return;
            }
            sonixlink::set_enabled(want);
            toggled();
        }
        Button::Dlna => {
            let want = !dlna::enabled();
            if want {
                if !dlna::available() {
                    gui::notify_popup("dlna_unavailable");
                    return;
                }
                if network_needed("quickpanel_dlna_only_works_over_wi_fi") {
                    return;
                }
            }
            dlna::set_enabled(want);
            toggled();
        }
        Button::SleepMusic => sleep_clicked(sleeptimer::Kind::Music),
        Button::SleepAudiobook => sleep_clicked(sleeptimer::Kind::Audiobook),
        Button::SleepPodcast => sleep_clicked(sleeptimer::Kind::Podcast),
        Button::WifiTransfer => wifi_transfer_clicked(),
    }
}

/// Line out drives the jack at full scale for an amplifier: switching it on is
/// worth a word first, switching it off needs none.
fn lineout_clicked() {
    if alsa::lineout_is_active() {
        alsa::lineout_set(false);
        lineout_applied();
        return;
    }
    // Nothing to drive: an empty socket, or sound going out over the air.
    if bluetooth::audio_active() || alsa::headphone_jack_state() == alsa::JACK_NONE {
        gui::notify_popup("quickpanel_line_out_needs_the_jack");
        return;
    }
    close(); // the dialog belongs to the page, not under the sheet
    crate::shell::confirm::show(
        Some("quickpanel_line_out"),
        Some("quickpanel_the_volume_will_go_to_100"),
        Some("quickpanel_activate"),
        Some(Box::new(|| {
            alsa::lineout_set(true);
            lineout_applied();
        })),
    );
}

/// Pressing a timer with no length chosen says so rather than lighting up
/// and doing nothing.
fn sleep_clicked(k: sleeptimer::Kind) {
    if sleeptimer::enabled(k) {
        sleeptimer::set_enabled(k, false);
    } else if sleeptimer::minutes(k) > 0 {
        sleeptimer::set_enabled(k, true);
    } else {
        gui::notify_popup("quickpanel_sleep_no_length");
        return;
    }
    toggled();
}

/// The server lives only as long as its page is open: switching it on opens
/// the page with the server starting, switching it off stops it where it is.
fn wifi_transfer_clicked() {
    if wifitransfer::enabled() {
        wifitransfer_page::page_stop();
        toggled();
        return;
    }
    if !wifitransfer::available() {
        gui::notify_popup("wifitransfer_unavailable");
        return;
    }
    if network_needed("quickpanel_wifitransfer_only_works_over_wi_fi") {
        return;
    }
    close();
    let from_player = player::sheet_is_open();
    if from_player {
        player::sheet_close(false);
    }
    wifitransfer_page::page_open_started();
    if from_player {
        switcher::set_player_return(screens::WIFITRANSFER.get());
    }
}
