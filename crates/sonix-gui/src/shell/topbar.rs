//! The status bar on the top layer (topbar.c): volume, jacks, playback,
//! Detect changes and the phone on the left, the radios and the battery on
//! the right, the clock where the settings put it. A downward drag on it
//! pulls the control centre in.

use super::gui::{self, GuiConfig, VOLUME_WARN_COLOR, VOLUME_WARN_PERCENT};
use super::icons::*;
use super::theme::{self, STYLE_ICON, STYLE_PANEL, STYLE_TEXT};
use super::{clocklabel, quickpanel};
use crate::lv::{self, font, prop, sys::*, Event, Obj, Style, Timer, Ui, OPA_40, OPA_COVER, OPA_TRANSP};
use crate::nowplaying::player;
use crate::standby;
use sonix_system::audio::{alsa_controls as alsa, player as audio, usbaudio, usbdac};
use sonix_system::bluetooth::{bluetooth, btreceiver};
use sonix_system::core::config;
use sonix_system::device::{clock, led, power, usb};
use sonix_system::log_info;
use sonix_system::net::{wifi, wifitransfer};
use sonix_system::playback::device_state;
use sonix_system::remote::{airplay, sonixlink};
use sonix_system::streaming::podcastcache;

/// The battery bitmaps are rendered from 24x24 SVGs at this size; the level is
/// a plain rectangle behind the shell, through its transparent middle.
const BATTERY_ICON_SIZE: i32 = 38;
/// The shell's cavity in the SVG's 24x24 coordinates.
const CAVITY: (i32, i32, i32, i32) = (3, 7, 14, 10);
const BATTERY_LOW_PERCENT: i32 = 15;
const VOLUME_LOW_PERCENT: i32 = 1;
const VOLUME_HIGH_PERCENT: i32 = 55;
/// A radio on but connected to nothing.
const RADIO_IDLE_OPA: lv_opa_t = OPA_40;
/// Five seconds is far too long to notice a network dropping.
const RADIO_POLL_MS: u32 = 2000;
/// Fast enough that the glyph changes while the plug is still going in.
const JACK_POLL_MS: u32 = 250;
/// Polls that have to agree before the charge state is acted on.
const CHARGE_SETTLE_POLLS: i32 = 3;
/// A press ending this far down with no drag begun counts as a flick.
const FLICK_OPEN_PX: i32 = 24;
const OVER_ART_BLUR_RADIUS: i32 = 24;
const OVER_ART_DIM_OPA: lv_opa_t = 148;
const LIBRARY_CHECKED_MS: u32 = 4000;

pub const CLOCK_LEFT: i64 = 0;
pub const CLOCK_CENTER: i64 = 1;
pub const CLOCK_RIGHT: i64 = 2;
pub const CLOCK_HIDDEN: i64 = 3;

#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub enum Library {
    Idle,
    Checking,
    Checked,
}

/// Every object of the bar, built once.
#[derive(Clone, Copy)]
struct Bar {
    bar: Obj,
    left: Obj,
    right: Obj,
    bat_fill: Obj,
    bat_shell: Obj,
    bat_bolt: Obj,
    bat_label: Obj,
    vol_label: Obj,
    vol_icon: Obj,
    hp_icon: Obj,
    play_icon: Obj,
    library_icon: Obj,
    sonixlink_icon: Obj,
    clock: Obj,
    bt_icon: Obj,
    wifi_icon: Obj,
    /// Cavity scaled to BATTERY_ICON_SIZE.
    cavity: (i32, i32, i32, i32),
}

static BAR: Ui<Option<Bar>> = Ui::new(None);
static LIBRARY_TIMER: Ui<Option<Timer>> = Ui::new(None);
static BATTERY_TIMER: Ui<Option<Timer>> = Ui::new(None);
static JACK_TIMER: Ui<Option<Timer>> = Ui::new(None);
static RADIO_TIMER: Ui<Option<Timer>> = Ui::new(None);
/// The last reading painted, thrown away on a theme switch: new colours are
/// not a new reading.
static LAST_PERCENT: Ui<i32> = Ui::new(-2);
static LAST_CHARGING: Ui<i32> = Ui::new(-1);
// A page in a colour of its own has the bar in it too, with the glyphs and
// type in the ink worked out for it, while that page is shown. Two styles
// after the theme's, empty until a tint is in force, so a glyph whose colour
// means something (the gold jack, the codec) keeps its own.
static TINT_SCREEN: Ui<Option<Obj>> = Ui::new(None);
static TINT_PAGE: Ui<Option<Obj>> = Ui::new(None);
static TINT_BG: Ui<lv_color_t> = Ui::new(lv::BLACK);
static TINT_INK: Ui<lv_color_t> = Ui::new(lv::WHITE);
static TINT_ACTIVE: Ui<bool> = Ui::new(false);
static TINT_HELD: Ui<bool> = Ui::new(false);
static TINT_TEXT: Style = Style::new();
static TINT_ICON: Style = Style::new();
/// Over the player's artwork: white on the picture.
static OVER_ART: Ui<bool> = Ui::new(false);
// Jack and charge history across polls.
static LAST_JACK: Ui<i32> = Ui::new(-1);
static LAST_USB: Ui<i32> = Ui::new(-1);
static SETTLED: Ui<i32> = Ui::new(-1);
static CANDIDATE: Ui<i32> = Ui::new(-1);
static CANDIDATE_POLLS: Ui<i32> = Ui::new(0);

fn bar() -> Option<Bar> {
    BAR.get()
}

/// The shell's colour: the ink or the theme's, quieter when the level is not
/// known.
fn shell_color(known: bool) -> lv_color_t {
    if OVER_ART.get() {
        return if known { lv::WHITE } else { lv::rgb(200, 200, 200) };
    }
    if TINT_ACTIVE.get() {
        return if known { TINT_INK.get() } else { unsafe { lv_color_mix(TINT_INK.get(), TINT_BG.get(), 140) } };
    }
    let t = theme::theme();
    if known {
        t.text_primary
    } else {
        t.text_secondary
    }
}

/// The sysfs capacity, -1 when it is no number (the host reads "!!").
fn parse_percent(text: &str) -> i32 {
    let d: String = text.chars().take_while(|c| c.is_ascii_digit()).collect();
    d.parse::<i32>().map_or(-1, |v| v.clamp(0, 100))
}

/// The level as the width of the bar in the shell, the bolt over it while
/// charging (the charging shell's notches would let a fill leak through).
fn update_battery(b: &Bar, percent: i32, charging: bool) {
    b.bat_shell.src(if charging { &*ICON_BATTERY_CHARGING_BODY } else { &*ICON_BATTERY });
    b.bat_bolt.hidden(!charging);
    if percent < 0 {
        b.bat_fill.hidden(true);
        b.bat_shell.style_image_recolor(shell_color(false), 0);
        b.bat_label.text("--%");
        return;
    }
    b.bat_label.text(&format!("{percent}%"));
    b.bat_shell.style_image_recolor(shell_color(true), 0);
    if charging {
        b.bat_fill.hidden(true);
        return;
    }
    b.bat_fill.hidden(false);
    let (cx, cy, cw, ch) = b.cavity;
    // A nearly flat battery still reads as a red sliver.
    let w = if percent > 0 { (cw * percent / 100).max(3) } else { 0 };
    b.bat_fill.pos(cx, cy);
    b.bat_fill.size(w, ch);
    let c = if percent <= BATTERY_LOW_PERCENT { lv::rgb(220, 60, 50) } else { lv::rgb(60, 190, 90) };
    b.bat_fill.style_bg_color(c, 0);
}

/// Blank before the time has been set, rather than 1970.
pub fn refresh_clock() {
    clocklabel::refresh(bar().map(|b| b.clock));
}

/// The volume as a number with the glyph of its level; red past the warning.
pub fn refresh_volume(percent: i32) {
    let Some(b) = bar() else { return };
    let p = percent.clamp(0, 100);
    b.vol_label.text(&p.to_string());
    if p > VOLUME_WARN_PERCENT {
        b.vol_label.style_text_color(VOLUME_WARN_COLOR, 0);
    } else {
        b.vol_label.remove_local_prop(prop::TEXT_COLOR, 0);
    }
    let icon = if p < VOLUME_LOW_PERCENT {
        &ICON_VOLUME_MUTE
    } else if p < VOLUME_HIGH_PERCENT {
        &ICON_VOLUME_LOW
    } else {
        &ICON_VOLUME_HIGH
    };
    b.vol_icon.src(&**icon);
}

fn clear_recolor(o: Obj) {
    o.remove_local_prop(prop::IMAGE_RECOLOR, 0);
    o.remove_local_prop(prop::IMAGE_RECOLOR_OPA, 0);
}

/// The headphone glyph to match the jacks, four times a second; the same poll
/// tells line out its jack has gone and looks at the USB-C port.
fn refresh_headphone_icon() {
    let state = alsa::headphone_jack_state();
    alsa::lineout_check_jack();
    usbaudio::poll();
    let usb = usbaudio::active() as i32;
    let (last_state, last_usb) = (LAST_JACK.get(), LAST_USB.get());
    if state == last_state && usb == last_usb {
        return;
    }
    // Something left a socket: pause here, the only code that remembers what
    // was plugged in a moment ago. Only the output carrying the music counts.
    if last_usb == 1 && usb == 0 {
        player::output_unplugged("the USB-C DAC");
    } else if last_state > alsa::JACK_NONE && state == alsa::JACK_NONE && usb == 0 {
        let dev = audio::output_device();
        if dev.is_empty() || dev == "default" {
            player::output_unplugged(if last_state == alsa::JACK_BALANCED { "the 4.4 mm jack" } else { "the 3.5 mm jack" });
        }
    }
    LAST_JACK.set(state);
    LAST_USB.set(usb);
    let Some(b) = bar() else { return };
    let hp = b.hp_icon;
    // With a DAC on the port the sockets are not where the sound comes out.
    if usb != 0 {
        hp.src(&*ICON_USBAUDIOOUT);
        clear_recolor(hp);
        hp.hidden(false);
        return;
    }
    hp.src(&*ICON_HEADPHONES);
    if state == alsa::JACK_NONE {
        hp.hidden(true);
        return;
    }
    hp.hidden(false);
    if state == alsa::JACK_BALANCED {
        hp.tint(lv::rgb(212, 175, 55)); // gold marks the balanced output
    } else {
        clear_recolor(hp);
    }
}

/// The codec the Bluetooth link carries, either direction; empty when none.
fn bt_current_codec() -> String {
    if bluetooth::audio_active() {
        return bluetooth::codecs().1;
    }
    bluetooth::receiver_stream().map(|s| s.codec).unwrap_or_default()
}

/// The codec family's Adwaita colour: orange SBC, green AAC, purple aptX, blue
/// LDAC; by family, on letters and digits only, nothing for an unknown one.
fn bt_codec_color(codec: &str) -> Option<lv_color_t> {
    let key: String = codec.chars().filter(|c| c.is_ascii_alphanumeric()).map(|c| c.to_ascii_lowercase()).collect();
    let dark = theme::is_dark();
    let pick = |d: u32, l: u32| Some(lv::hex(if dark { d } else { l }));
    if key.starts_with("ldac") {
        pick(0x62A0EA, 0x1A5FB4)
    } else if key.starts_with("aptx") {
        pick(0xDC8ADD, 0x813D9C)
    } else if key.starts_with("aac") {
        pick(0x57E389, 0x26A269)
    } else if key.starts_with("sbc") {
        pick(0xFFA348, 0xC64600)
    } else {
        None
    }
}

/// The two radios left of the charge percentage, Bluetooth first: hidden while
/// off (the switch decides, so a toggle shows at once), faded while up with
/// nothing on the other end.
pub fn refresh_radios() {
    let Some(b) = bar() else { return };
    if !wifi::enabled() {
        b.wifi_icon.hidden(true);
    } else {
        b.wifi_icon.hidden(false);
        let st = wifi::status();
        if st.state == wifi::State::Connected {
            let g = match st.bars {
                i32::MIN..=0 => &ICON_WIFI_ZERO,
                1 => &ICON_WIFI_LOW,
                2 => &ICON_WIFI_HIGH,
                _ => &ICON_WIFI_MAX,
            };
            b.wifi_icon.src(&**g);
            b.wifi_icon.style_image_opa(OPA_COVER, 0);
        } else {
            // The empty glyph is a speck at this size: the full arc, faded.
            b.wifi_icon.src(&*ICON_WIFI_MAX);
            b.wifi_icon.style_image_opa(RADIO_IDLE_OPA, 0);
        }
    }
    if !bluetooth::enabled() {
        b.bt_icon.hidden(true);
    } else {
        b.bt_icon.hidden(false);
        let connected = bluetooth::state() == bluetooth::State::Connected;
        b.bt_icon.style_image_opa(if connected { OPA_COVER } else { RADIO_IDLE_OPA }, 0);
        match Some(bt_current_codec()).filter(|c| !c.is_empty()).and_then(|c| bt_codec_color(&c)) {
            Some(c) => b.bt_icon.tint(c),
            None => clear_recolor(b.bt_icon),
        }
    }
    // The phone rides the same poll: there while it asked for something lately.
    b.sonixlink_icon.hidden(!sonixlink::is_connected());
}

/// Detect changes: the search glyph while it runs, the check for a moment
/// once it is over.
pub fn set_library_check(state: Library) {
    let Some(b) = bar() else { return };
    if let Some(t) = LIBRARY_TIMER.replace(None) {
        t.delete();
    }
    match state {
        Library::Idle => b.library_icon.hidden(true),
        Library::Checking => {
            b.library_icon.src(&*ICON_LIBRARY_CHECKING);
            b.library_icon.hidden(false);
        }
        Library::Checked => {
            b.library_icon.src(&*ICON_LIBRARY_CHECKED);
            b.library_icon.hidden(false);
            let t = Timer::new(LIBRARY_CHECKED_MS, |_| {
                LIBRARY_TIMER.set(None); // one-shot, deleted by LVGL after this
                if let Some(b) = bar() {
                    b.library_icon.hidden(true);
                }
            });
            t.set_repeat_count(1);
            LIBRARY_TIMER.set(Some(t));
        }
    }
}

/// Play while a track runs, pause while one is loaded, nothing without one.
pub fn refresh_playback() {
    refresh_play_icon(&device_state::get());
}

fn refresh_play_icon(state: &device_state::State) {
    let Some(b) = bar() else { return };
    let icon = b.play_icon;
    // AirPlay replaces play/pause while audio is arriving: one thing comes out
    // of the DAC, and the local track is stopped meanwhile.
    if airplay::state().playing {
        icon.src(&*ICON_AIRPLAY_STATUS);
        icon.remove_local_prop(prop::IMAGE_RECOLOR, 0);
        icon.hidden(false);
        return;
    }
    let playing = state.status == audio::Status::Playing;
    if playing {
        icon.src(&*ICON_PLAY_STATUS);
    } else if !state.current_file.is_empty() {
        icon.src(&*ICON_PAUSE_STATUS);
    } else {
        icon.hidden(true);
        return;
    }
    // Bluetooth blue (wireless, not active) while the sound leaves over it.
    if playing && bluetooth::audio_active() {
        icon.style_image_recolor(lv::rgb(0, 122, 255), 0);
    } else {
        icon.remove_local_prop(prop::IMAGE_RECOLOR, 0);
    }
    icon.hidden(false);
}

/// The jacks, the port and the charger, on their fast beat.
fn jack_tick(_: Timer) {
    refresh_headphone_icon();
    device_state::refresh_battery();
    let state = device_state::get();
    let percent = parse_percent(&state.battery_percent);
    // A cable still supplying after the battery stopped taking anything is no
    // charge in progress: full, or held off at the configured limit.
    let done = state.battery_charging && percent >= 0 && (percent >= 100 || power::charging_held());
    let charge = if !state.battery_charging {
        0
    } else if done {
        1
    } else {
        2
    };
    // A new answer has to come back CHARGE_SETTLE_POLLS times: the supplies
    // do not read straight for a few seconds after the panel comes back, and
    // a rewritten LED pattern restarts its ramp.
    if charge != CANDIDATE.get() {
        CANDIDATE.set(charge);
        CANDIDATE_POLLS.set(1);
        if SETTLED.get() >= 0 && charge != SETTLED.get() {
            let names = ["no cable", "cable, not charging", "charging"];
            log_info!("battery: the charge reading says {}; waiting for it to settle", names[charge as usize]);
        }
    } else if CANDIDATE_POLLS.get() < CHARGE_SETTLE_POLLS {
        CANDIDATE_POLLS.set(CANDIDATE_POLLS.get() + 1);
    }
    if SETTLED.get() < 0 || CANDIDATE_POLLS.get() >= CHARGE_SETTLE_POLLS {
        SETTLED.set(CANDIDATE.get());
    }
    let settled = SETTLED.get();
    if percent == LAST_PERCENT.get() && settled == LAST_CHARGING.get() {
        return;
    }
    LAST_PERCENT.set(percent);
    LAST_CHARGING.set(settled);
    if let Some(b) = bar() {
        update_battery(&b, percent, settled == 2);
    }
    led::set_charging(settled == 2);
    led::set_on_charger(settled != 0);
}

/// The slow poll: the volume levels written down (one config write per long
/// press instead of fifty), the playback glyph, the LED's patterns.
fn slow_tick(_: Timer) {
    alsa::volume_profile_persist();
    let state = device_state::get();
    refresh_volume(state.volume as i32);
    refresh_play_icon(&state);
    let playing = state.status == audio::Status::Playing;
    led::update_playback(
        playing,
        state.stream_sample_rate,
        !state.live && podcastcache::is_episode(&state.current_file),
        !state.live && audio::stream_info().dsd_multiple > 0,
    );
    led::set_wifi_transfer(wifitransfer::enabled());
    led::set_bt_receiver(btreceiver::is_active());
    // DAC mode only while the cable is really there.
    let dac = usbdac::state();
    let live = dac.active && usb::vbus_present();
    led::set_dac(live, live && dac.streaming, dac.sample_rate as i32);
}

/// Centred on its own, first on the left or last on the right.
pub fn set_clock_position(pos: i64) {
    let Some(b) = bar() else { return };
    let c = b.clock;
    if pos == CLOCK_HIDDEN {
        c.hidden(true);
        return;
    }
    c.hidden(false);
    if pos == CLOCK_LEFT {
        c.set_parent(b.left);
        c.move_to_index(0);
        c.set_align(LV_ALIGN_DEFAULT);
    } else if pos == CLOCK_RIGHT {
        c.set_parent(b.right);
        c.set_align(LV_ALIGN_DEFAULT);
    } else {
        c.set_parent(b.bar);
        c.align(LV_ALIGN_CENTER, 0, 0);
    }
}

/// The battery and the codec colour are hand-set: repaint on a theme switch.
fn refresh_theme() {
    LAST_PERCENT.set(-2);
    LAST_CHARGING.set(-1);
    for t in [JACK_TIMER.get(), RADIO_TIMER.get()].into_iter().flatten() {
        t.ready();
    }
}

static DRAG_START: Ui<lv_point_t> = Ui::new(lv_point_t { x: 0, y: 0 });
static TRACKING: Ui<bool> = Ui::new(false);
static ENGAGED: Ui<bool> = Ui::new(false);

/// The control centre follows the finger the whole way down; a short drag
/// falls back out. This is the path that honours the block.
fn drag(e: Event) {
    let indev = unsafe { lv_indev_active() };
    if indev.is_null() {
        return;
    }
    let mut p = lv_point_t::default();
    unsafe { lv_indev_get_point(indev, &mut p) };
    let code = e.code();
    if code == LV_EVENT_PRESSED {
        DRAG_START.set(p);
        TRACKING.set(!quickpanel::is_open() && !quickpanel::blocked());
        ENGAGED.set(false);
        return;
    }
    if !TRACKING.get() {
        return;
    }
    let dy = p.y - DRAG_START.get().y;
    if code == LV_EVENT_PRESSING {
        if !ENGAGED.get() {
            if dy < 8 {
                return; // still a press, not a pull
            }
            ENGAGED.set(true);
            quickpanel::drag_begin();
        }
        quickpanel::drag_update(dy);
    } else if code == LV_EVENT_RELEASED || code == LV_EVENT_PRESS_LOST {
        TRACKING.set(false);
        if ENGAGED.replace(false) {
            quickpanel::drag_end();
        } else if dy >= FLICK_OPEN_PX {
            // A flick over between two touch reads: no PRESSING came.
            quickpanel::open();
        }
    }
}

/// Nothing inside the bar takes a press, the bar does: one clickable child
/// is one dead patch for the gesture.
fn clear_child_presses(o: Obj) {
    for c in o.children() {
        c.clickable(false);
        clear_child_presses(c);
    }
}

fn plain_row(parent: Obj, w: i32, h: i32, main: lv_flex_align_t) -> Obj {
    let c = Obj::new_obj(parent);
    c.size(w, h);
    c.style_bg_opa(0, 0);
    c.style_border_width(0, 0);
    c.style_radius(0, 0);
    c.style_pad_all(0, 0);
    c.style_pad_gap(8, 0);
    c.scrollable(false);
    c.clickable(false);
    c.flex_flow(LV_FLEX_FLOW_ROW);
    c.flex_align(main, LV_FLEX_ALIGN_CENTER, LV_FLEX_ALIGN_CENTER);
    c
}

fn icon(parent: Obj, src: &'static Icon, hidden: bool) -> Obj {
    let i = Obj::image(parent);
    i.src(src);
    i.add_style(&STYLE_ICON, 0);
    i.hidden(hidden);
    i
}

pub fn init(cfg: &GuiConfig) {
    if BAR.get().is_some() {
        return;
    }
    let top = Obj::new_obj(lv::layer_top());
    top.size(cfg.screen_width, cfg.top_bar_height);
    top.align(LV_ALIGN_TOP_MID, 0, 0);
    top.add_style(&STYLE_PANEL, 0);
    top.style_border_width(0, 0);
    top.style_radius(0, 0);
    top.scrollable(false);
    top.clickable(true);
    for code in [LV_EVENT_PRESSED, LV_EVENT_PRESSING, LV_EVENT_RELEASED, LV_EVENT_PRESS_LOST] {
        top.on(code, drag);
    }
    top.style_pad_all(0, 0);

    let left = plain_row(top, cfg.screen_width / 2, cfg.top_bar_height, LV_FLEX_ALIGN_START);
    left.align(LV_ALIGN_LEFT_MID, cfg.padding, 0);
    // Glyph first: it says what the number means.
    let vol_icon = icon(left, &ICON_VOLUME_HIGH, false);
    let vol_label = Obj::label(left);
    vol_label.text("--");
    vol_label.add_style(&STYLE_TEXT, 0);
    vol_label.style_text_font(font::ui24(), 0);
    let hp_icon = icon(left, &ICON_HEADPHONES, true);
    let play_icon = icon(left, &ICON_PLAY_STATUS, true);
    let library_icon = icon(left, &ICON_LIBRARY_CHECKING, true);
    // Beside play/pause, not in its place: the phone drives, it does not take
    // the sound away.
    let sonixlink_icon = icon(left, &ICON_SONIXLINK_STATUS, true);

    let right = plain_row(top, cfg.screen_width, cfg.top_bar_height, LV_FLEX_ALIGN_END);
    right.align(LV_ALIGN_RIGHT_MID, -cfg.padding, 0);
    let bt_icon = icon(right, &ICON_BLUETOOTH_STATUS, true);
    let wifi_icon = icon(right, &ICON_WIFI_MAX, true);
    let bat_label = Obj::label(right);
    bat_label.text("--%");
    bat_label.add_style(&STYLE_TEXT, 0);
    bat_label.style_text_font(font::ui24(), 0);

    // Fill, shell over it, bolt over both. Both edges scaled and differenced,
    // or the fill comes out a pixel short of the shell's bottom.
    let (x, y, w, h) = CAVITY;
    let s = BATTERY_ICON_SIZE;
    let cx = x * s / 24;
    let cy = y * s / 24;
    let cavity = (cx, cy, ((x + w) * s + 23) / 24 - cx, ((y + h) * s + 23) / 24 - cy);
    let widget = Obj::new_obj(right);
    widget.size(s, s);
    widget.style_bg_opa(0, 0);
    widget.style_border_width(0, 0);
    widget.style_pad_all(0, 0);
    widget.scrollable(false);
    let fill = Obj::new_obj(widget);
    fill.pos(cavity.0, cavity.1);
    fill.size(cavity.2, cavity.3);
    fill.style_bg_color(lv::rgb(60, 190, 90), 0);
    fill.style_bg_opa(OPA_COVER, 0);
    fill.style_border_width(0, 0);
    fill.style_radius(1, 0);
    fill.style_pad_all(0, 0);
    fill.scrollable(false);
    let shell = Obj::image(widget);
    shell.src(&*ICON_BATTERY);
    shell.tint(theme::theme().text_primary);
    shell.pos(0, 0);
    let bolt = Obj::image(widget);
    bolt.src(&*ICON_BATTERY_CHARGING_BOLT);
    bolt.tint(lv::rgb(245, 205, 60));
    bolt.pos(0, 0);
    bolt.hidden(true);

    let clock = clocklabel::create(top, font::ui24(), 24, font::ui14(), 14);
    clock.add_style(&STYLE_TEXT, 0);
    clock.align(LV_ALIGN_CENTER, 0, 0);

    BAR.set(Some(Bar {
        bar: top,
        left,
        right,
        bat_fill: fill,
        bat_shell: shell,
        bat_bolt: bolt,
        bat_label,
        vol_label,
        vol_icon,
        hp_icon,
        play_icon,
        library_icon,
        sonixlink_icon,
        clock,
        bt_icon,
        wifi_icon,
        cavity,
    }));
    let (percent, clock_pos) = {
        let c = config::main();
        (c.get_int("screen", "battery_percent", 1) != 0, c.get_int("screen", "clock_pos", CLOCK_CENTER))
    };
    set_battery_percent(percent);
    refresh_clock();
    set_clock_position(clock_pos);

    // The tint's styles, after the theme's so that they win.
    TINT_TEXT.init();
    TINT_ICON.init();
    for i in [vol_icon, hp_icon, play_icon, library_icon, sonixlink_icon, bt_icon, wifi_icon] {
        i.add_style(&TINT_ICON, 0);
    }
    for l in [vol_label, bat_label, clock] {
        l.add_style(&TINT_TEXT, 0);
    }

    // Ten seconds keeps the minute from looking stale; a zone the network
    // just located goes in first.
    let ct = Timer::new(10000, |_| {
        clock::poll();
        refresh_clock();
    });
    clock::set_change_hook(Some(|| {
        gui::post(|| {
            clock::poll();
            refresh_clock();
        });
    }));
    standby::pause_in_standby(ct);
    // The time written down and checked against the RTC every five minutes,
    // while somebody holds the device (power writes it at screen off).
    let rt = Timer::new(300_000, |_| {
        if clock::resync() {
            refresh_clock();
        }
        clock::remember();
    });
    standby::pause_in_standby(rt);
    let bt = Timer::new(5000, slow_tick);
    bt.ready();
    let jt = Timer::new(JACK_POLL_MS, jack_tick);
    jt.ready();
    // Slowed, not stopped: a jack pulled in the dark still takes line out
    // down, and the LED still follows the charger.
    standby::slow_in_standby(jt, 2000);
    standby::slow_in_standby(bt, 5000);
    let rdt = Timer::new(RADIO_POLL_MS, |_| refresh_radios());
    rdt.ready();
    standby::pause_in_standby(rdt);
    BATTERY_TIMER.set(Some(bt));
    JACK_TIMER.set(Some(jt));
    RADIO_TIMER.set(Some(rdt));
    clear_child_presses(top);
    theme::register_refresh(refresh_theme);
}

pub fn is_hidden() -> bool {
    bar().is_some_and(|b| b.bar.is_hidden())
}

/// The percentage beside the shell (config "screen"/"battery_percent").
pub fn set_battery_percent(shown: bool) {
    if let Some(b) = bar() {
        b.bat_label.hidden(!shown);
    }
}

fn report(s: &Style) {
    unsafe { lv_obj_report_style_change(s.raw()) };
}

/// The bar in the tint or back in the theme, for the page now shown.
fn tint_apply() {
    let Some(b) = bar() else { return };
    if OVER_ART.get() {
        return; // the artwork's look holds while the player is up
    }
    let active = TINT_SCREEN.get().is_some() && TINT_PAGE.get() == TINT_SCREEN.get() && !TINT_HELD.get();
    if active == TINT_ACTIVE.get() && !active {
        return;
    }
    TINT_ACTIVE.set(active);
    if active {
        b.bar.style_bg_color(TINT_BG.get(), 0);
        TINT_TEXT.text_color(TINT_INK.get());
        TINT_ICON.image_recolor(TINT_INK.get());
        TINT_ICON.image_recolor_opa(OPA_COVER);
    } else {
        b.bar.remove_local_prop(prop::BG_COLOR, 0);
        unsafe {
            lv_style_remove_prop(TINT_TEXT.raw(), prop::TEXT_COLOR);
            lv_style_remove_prop(TINT_ICON.raw(), prop::IMAGE_RECOLOR);
            lv_style_remove_prop(TINT_ICON.raw(), prop::IMAGE_RECOLOR_OPA);
        }
    }
    report(&TINT_TEXT);
    report(&TINT_ICON);
    b.bat_shell.style_image_recolor(shell_color(LAST_PERCENT.get() >= 0), 0);
    LAST_PERCENT.set(-2);
}

/// The blur and dimming behind the bar, or neither.
fn over_art_backdrop(top: Obj, blur: bool) {
    if blur {
        top.style_bg_color(lv::BLACK, 0);
        top.style_bg_opa(OVER_ART_DIM_OPA, 0);
        unsafe {
            lv_obj_set_style_blur_radius(top.raw(), OVER_ART_BLUR_RADIUS, 0);
            lv_obj_set_style_blur_backdrop(top.raw(), true, 0);
            lv_obj_set_style_blur_quality(top.raw(), LV_BLUR_QUALITY_SPEED, 0);
        }
    } else {
        top.style_bg_opa(OPA_TRANSP, 0);
        top.remove_local_prop(prop::BLUR_RADIUS, 0);
        top.remove_local_prop(prop::BLUR_BACKDROP, 0);
        top.remove_local_prop(prop::BLUR_QUALITY, 0);
    }
}

/// Laid over the player's artwork, white; `blur` blurs and darkens what is
/// drawn under it, live. Off gives back the page's colours.
pub fn set_over_artwork(on: bool, blur: bool) {
    let Some(b) = bar() else { return };
    if on {
        OVER_ART.set(true);
        over_art_backdrop(b.bar, blur);
        TINT_TEXT.text_color(lv::WHITE);
        TINT_ICON.image_recolor(lv::WHITE);
        TINT_ICON.image_recolor_opa(OPA_COVER);
        report(&TINT_TEXT);
        report(&TINT_ICON);
    } else if OVER_ART.get() {
        OVER_ART.set(false);
        over_art_backdrop(b.bar, false);
        b.bar.remove_local_prop(prop::BG_OPA, 0);
        // From scratch: the styles hold the artwork's white until this.
        TINT_ACTIVE.set(true);
        tint_apply();
    } else {
        return;
    }
    b.bat_shell.style_image_recolor(shell_color(LAST_PERCENT.get() >= 0), 0);
    LAST_PERCENT.set(-2);
}

/// The bar in `bg` with `ink` while `screen` is shown; false with the same
/// screen gives back the theme.
pub fn tint_on_screen(screen: Obj, on: bool, bg: lv_color_t, ink: lv_color_t) {
    if on {
        TINT_SCREEN.set(Some(screen));
        TINT_BG.set(bg);
        TINT_INK.set(ink);
        TINT_ACTIVE.set(false); // apply again: the colours are new
    } else if TINT_SCREEN.get() == Some(screen) {
        TINT_SCREEN.set(None);
    }
    if TINT_PAGE.get().is_none() {
        TINT_PAGE.set(Some(lv::screen_active()));
    }
    tint_apply();
}

pub fn page_shown(screen: Obj) {
    TINT_PAGE.set(Some(screen));
    tint_apply();
}

/// The control centre over the page: the bar is part of its sheet and wears
/// the theme while it is out.
pub fn tint_hold(held: bool) {
    if TINT_HELD.replace(held) != held {
        tint_apply();
    }
}

pub fn bring_to_front() {
    if let Some(b) = bar() {
        b.bar.move_foreground();
    }
}

pub fn set_hidden(hidden: bool) {
    if let Some(b) = bar() {
        b.bar.hidden(hidden);
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn percent_and_codec_families() {
        assert_eq!(parse_percent("87\n"), 87);
        assert_eq!(parse_percent("!!"), -1);
        assert_eq!(parse_percent("120"), 100);
        assert!(bt_codec_color("aptX-HD").is_some());
        assert!(bt_codec_color("SBC-XQ").is_some());
        assert!(bt_codec_color("opus").is_none());
    }
}
