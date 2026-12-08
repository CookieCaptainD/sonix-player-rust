//! Music settings (musicsettings.c): settings that belong to the music rather
//! than to the device, reached from the icon in the corner of the Music page.
//! The page and its sub-pages: scan options, library, now playing, playback,
//! crossfade, MSEB, soundfield, crossfeed, balance, volume limit, DAC filters
//! and DSD. The control centre's quick buttons switch some of these from
//! outside, so the setters keep the pages' own switches in step.

use super::{artistexceptions, lastfmsettings, musictiles};
use crate::library::libraryscan;
use crate::library::medialist::{
    self, MEDIALIST_ARTIST_ALBUMS, MEDIALIST_ARTIST_ALL, MEDIALIST_ARTIST_FAVOURITES, MEDIALIST_ARTIST_GENRES,
    MEDIALIST_ARTIST_PLAYLISTS, MEDIALIST_ARTIST_TRACKS,
};
use crate::lv::{self, font, sys::*, Event, Obj, Ui, OPA_30, OPA_40, OPA_COVER, OPA_TRANSP, RADIUS_CIRCLE};
use crate::nowplaying::{coverflow, player};
use crate::screens;
use crate::shell::gui::GuiConfig;
use crate::shell::icons::{Icon, ICON_MUSIC_SETTINGS, ICON_RESET};
use crate::shell::settingsrow::{self, Duration};
use crate::shell::theme::{self, STYLE_CARD, STYLE_ICON, STYLE_TEXT, STYLE_TEXT_DIM};
use crate::shell::{confirm, switcher, topbar};
use sonix_system::audio::alsa_controls::{self as alsa, VolumeOutput, DSD_GAIN_MAX_DB, VOLUME_LIMIT_MIN};
use sonix_system::audio::eq::{self, balance, crossfeed, mono, mseb, peq, soundfield, MSEB_BANDS, MSEB_BAND_NAME};
use sonix_system::audio::player as audio;
use sonix_system::audio::replaygain::{self, Mode as RgMode};
use sonix_system::core::config;
use sonix_system::core::lang::tr;
use sonix_system::library::library::{self as lib, scan};
use sonix_system::library::metadata;
use sonix_system::playback::{device_state, playlist, sleeptimer};

type Slot = Ui<Option<Obj>>;

fn cfg_int(section: &str, key: &str, fallback: i64) -> i64 {
    config::main().get_int(section, key, fallback)
}

fn cfg_bool(section: &str, key: &str, fallback: bool) -> bool {
    config::main().get_bool(section, key, fallback)
}

fn cfg_set_int(section: &str, key: &str, v: i64) {
    let mut c = config::main();
    c.set_int(section, key, v);
    c.save();
}

fn cfg_set_bool(section: &str, key: &str, v: bool) {
    let mut c = config::main();
    c.set_bool(section, key, v);
    c.save();
}

fn checked(sw: &Slot, on: bool) {
    if let Some(s) = sw.get() {
        s.set_state(LV_STATE_CHECKED, on);
    }
}

fn dragging() -> bool {
    player::sheet_drag_active() || switcher::back_drag_active()
}

/// A row opening a page that may not exist yet.
fn link(parent: Obj, name: &str, target: fn() -> Option<Obj>) -> Obj {
    settingsrow::add(parent, name, false, move |_| {
        if let Some(s) = target() {
            switcher::switch_screen(s);
        }
    })
    .0
}

/// The dim paragraph under a toggle that needs one.
fn option_note(parent: Obj, text: &str) -> Obj {
    let n = Obj::label(parent);
    n.long_mode(LV_LABEL_LONG_MODE_WRAP);
    n.width(lv::pct(100));
    n.add_style(&STYLE_TEXT_DIM, 0);
    n.style_text_font(font::ui22(), 0);
    n.text(&tr(text));
    n
}

/// A sub-page's screen and the column settingsrow::page builds on it.
fn sub_page(slot: &Slot, cfg: &GuiConfig, title: &str, wide_title: bool) -> (Obj, Obj) {
    let s = Obj::screen();
    slot.set(Some(s));
    let c = settingsrow::page(s, cfg, title);
    if wide_title {
        settingsrow::title_corner_slots(settingsrow::page_title(s), cfg, 0);
    }
    (s, c)
}

// ---------------------------------------------------------------------------
// The audio pages' screens and refresh, as the rows below reach them.
// ---------------------------------------------------------------------------

fn eqpage_screen() -> Option<Obj> {
    crate::audio::eqpage::screen()
}

fn eqpage_refresh() {
    crate::audio::eqpage::refresh();
}

fn peqpage_screen() -> Option<Obj> {
    crate::audio::peqpage::screen()
}

fn msebsettings_screen() -> Option<Obj> {
    crate::audio::msebsettings::screen()
}

// The crossfeed defaults (eq.h's CROSSFEED_*_DEFAULT), which sonix-system
// keeps private.
const CROSSFEED_LEVEL_DEFAULT: i32 = 60;
const CROSSFEED_CUTOFF_DEFAULT: i32 = 700;
const CROSSFEED_DELAY_DEFAULT: i32 = 300;

// ---------------------------------------------------------------------------
// Filters: the CS43198's four digital filters, the same set the stock player
// exposes (ALSA "Digital Filter" 0..3).
// ---------------------------------------------------------------------------

static DACFILTER_SCREEN: Slot = Ui::new(None);
static FILTER_CHECKS: Ui<[Option<Obj>; 4]> = Ui::new([None; 4]);

const FILTER_NAMES: [&str; 4] = [
    "musicsettings_fast_roll_off_low_latency",
    "musicsettings_fast_roll_off_phase_compensated",
    "musicsettings_slow_roll_off_low_latency",
    "musicsettings_slow_roll_off_phase_compensated",
];

fn refresh_filter_checks() {
    let active = cfg_int("audio", "dac_filter", 0);
    let accent = theme::theme().accent;
    for (i, c) in FILTER_CHECKS.get().into_iter().enumerate() {
        if let Some(c) = c {
            c.text(if i as i64 == active { "\u{2713}" } else { "" });
            c.style_text_color(accent, 0);
        }
    }
}

fn build_filter_page(cfg: &GuiConfig) {
    let (s, container) = sub_page(&DACFILTER_SCREEN, cfg, "musicsettings_filters", false);
    let mut checks = [None; 4];
    for (i, name) in FILTER_NAMES.iter().enumerate() {
        let (_, v) = settingsrow::add(container, name, true, move |_| {
            cfg_set_int("audio", "dac_filter", i as i64);
            alsa::set_dac_filter(i as i32);
            refresh_filter_checks();
        });
        if let Some(v) = v {
            v.style_text_font(font::ui26(), 0);
        }
        checks[i] = v;
    }
    FILTER_CHECKS.set(checks);
    // An explanatory note: DAC filters mean nothing to most listeners.
    option_note(
        container,
        if alsa::board_is_cs43131() { "musicsettings_filter_note_cs43131" } else { "musicsettings_filter_note" },
    );
    refresh_filter_checks();
    switcher::attach_back_gesture(Some(s));
}

// ---------------------------------------------------------------------------
// The DAC's switches, gapless and the gain step.
// ---------------------------------------------------------------------------

/// Gapless: local music only. A stream has no "next track" ready to hand.
/// The switch tells the audio engine how to behave at track boundaries.
static GAPLESS_SWITCH: Slot = Ui::new(None);
/// High gain: the 6 dB gain step, a shift of the whole volume scale on the
/// DAC's attenuation register, as the stock player does it.
static GAIN_SWITCH: Slot = Ui::new(None);

/// The getter answers with what the audio engine is doing, the one state
/// both this page and the control centre draw.
pub fn gapless_enabled() -> bool {
    audio::gapless()
}

pub fn set_gapless_enabled(on: bool) {
    cfg_set_int("audio", "gapless", on as i64);
    audio::set_gapless(on);
    checked(&GAPLESS_SWITCH, on);
}

pub fn high_gain() -> bool {
    cfg_int("audio", "high_gain", 0) != 0
}

pub fn set_high_gain(on: bool) {
    cfg_set_int("audio", "high_gain", on as i64);
    alsa::set_high_gain(on);
    checked(&GAIN_SWITCH, on);
}

// ---------------------------------------------------------------------------
// MSEB: the stock player's MageSound tuning (see eq for the engine and the
// mapping); character sliders around flat.
// ---------------------------------------------------------------------------

static MSEB_SCREEN: Slot = Ui::new(None);
static MSEB_ENABLE_SWITCH: Slot = Ui::new(None);
static MSEB_SLIDERS: Ui<[Option<Obj>; MSEB_BANDS]> = Ui::new([None; MSEB_BANDS]);
static MSEB_VALUES: Ui<[Option<Obj>; MSEB_BANDS]> = Ui::new([None; MSEB_BANDS]);
static MSEB_RESET_BTN: Slot = Ui::new(None);

/// A reset that would reset nothing is not offered: the button greys out with
/// the page's own switch.
fn reset_button_enabled(btn: Option<Obj>, on: bool) {
    let Some(b) = btn else { return };
    b.set_state(LV_STATE_DISABLED, !on);
    b.clickable(on);
    b.style_opa(if on { OPA_COVER } else { OPA_40 }, 0);
}

fn mseb_apply_sliders_enabled(on: bool) {
    for s in MSEB_SLIDERS.get().into_iter().flatten() {
        s.set_state(LV_STATE_DISABLED, !on);
    }
}

fn refresh_mseb_sliders() {
    let t = theme::theme();
    for s in MSEB_SLIDERS.get().into_iter().flatten() {
        theme::apply_slider_knob(Some(s));
        s.style_bg_color(t.accent, LV_PART_INDICATOR);
        s.style_bg_color(t.text_secondary, LV_PART_MAIN);
    }
}

/// Puts every MSEB slider where the engine's values are -- after a reset, a
/// preset, or a change of range (whose ends have just moved).
fn refresh_mseb_sliders_values() {
    let range = mseb::range();
    let values = MSEB_VALUES.get();
    for (i, s) in MSEB_SLIDERS.get().into_iter().enumerate() {
        let Some(s) = s else { continue };
        s.slider_range(-range, range);
        s.slider_value(mseb::value(i), false);
        if let Some(v) = values[i] {
            v.text(&format!("{:+}", mseb::value(i)));
        }
    }
}

/// The round corner buttons on the MSEB and crossfeed pages, the same shape
/// the music page uses for its gear and its search.
fn corner_button(screen: Obj, cfg: &GuiConfig, slot: i32, glyph: &'static Icon, cb: fn()) -> Obj {
    let b = Obj::button(screen);
    b.size(56, 56);
    b.style_bg_opa(OPA_TRANSP, 0);
    b.style_border_width(0, 0);
    b.style_shadow_width(0, 0);
    b.style_pad_all(0, 0);
    b.align(LV_ALIGN_TOP_RIGHT, -cfg.padding - slot * (56 + 6), cfg.padding + cfg.top_bar_height);
    b.on(LV_EVENT_CLICKED, move |_| cb());
    let i = Obj::image(b);
    i.src(glyph);
    i.add_style(&STYLE_ICON, 0);
    i.center();
    b
}

fn build_mseb_page(cfg: &GuiConfig) {
    let (screen, container) = sub_page(&MSEB_SCREEN, cfg, "mseb", false);

    let (_, sw) = settingsrow::toggle(container, "on", |e| {
        let on = e.target().checked();
        mseb::set_enabled(on);
        mseb_apply_sliders_enabled(on);
        reset_button_enabled(MSEB_RESET_BTN.get(), on);
    });
    sw.set_state(LV_STATE_CHECKED, mseb::enabled());
    MSEB_ENABLE_SWITCH.set(Some(sw));

    let t = theme::theme();
    let mut sliders = [None; MSEB_BANDS];
    let mut values = [None; MSEB_BANDS];
    for i in 0..MSEB_BANDS {
        let card = Obj::new_obj(container);
        card.width(lv::pct(100));
        card.height(104);
        card.add_style(&STYLE_CARD, 0);
        card.style_radius(12, 0);
        card.style_border_width(0, 0);
        card.style_shadow_width(0, 0);
        card.style_pad_hor(20, 0);
        card.style_pad_ver(12, 0);
        card.scrollable(false);
        card.event_bubble(true);

        let name = Obj::label(card);
        name.text(&tr(MSEB_BAND_NAME[i]));
        name.add_style(&STYLE_TEXT, 0);
        name.style_text_font(font::ui22(), 0);
        name.align(LV_ALIGN_TOP_LEFT, 0, 0);

        let value = Obj::label(card);
        value.text(&format!("{:+}", mseb::value(i)));
        value.add_style(&STYLE_TEXT_DIM, 0);
        value.style_text_font(font::ui22(), 0);
        value.align(LV_ALIGN_TOP_RIGHT, 0, 0);

        let s = Obj::slider(card);
        s.width(lv::pct(100));
        s.height(10);
        s.align(LV_ALIGN_BOTTOM_MID, 0, -10);
        s.slider_range(-mseb::range(), mseb::range());
        // Bipolar: zero sits in the middle and the coloured bar grows from
        // there. Without symmetrical mode LVGL fills from the left, so "-3"
        // would read as "almost nothing" rather than "a step below".
        unsafe { lv_slider_set_mode(s.raw(), LV_SLIDER_MODE_SYMMETRICAL) };
        s.slider_value(mseb::value(i), false);
        s.style_radius(RADIUS_CIRCLE, LV_PART_MAIN);
        s.style_bg_color(t.text_secondary, LV_PART_MAIN);
        s.style_bg_opa(OPA_40, LV_PART_MAIN);
        s.style_radius(RADIUS_CIRCLE, LV_PART_INDICATOR);
        s.style_bg_color(t.accent, LV_PART_INDICATOR);
        s.style_radius(RADIUS_CIRCLE, LV_PART_KNOB);
        s.style_bg_color(lv::WHITE, LV_PART_KNOB);
        theme::apply_slider_knob(Some(s));
        s.style_pad_all(7, LV_PART_KNOB);
        s.style_shadow_width(6, LV_PART_KNOB);
        s.style_shadow_opa(OPA_30, LV_PART_KNOB);
        s.style_shadow_color(lv::BLACK, LV_PART_KNOB);
        // Drag the knob, do not tap the track: with ADV_HITTEST the slider
        // only answers a press that begins on the knob; anywhere else the
        // press goes to the card and scrolls the page.
        unsafe { lv_obj_set_adv_hittest(s.raw(), true) };
        // The knob is 24 px across; the extended area belongs to it alone.
        s.ext_click_area(18);
        s.on(LV_EVENT_VALUE_CHANGED, move |_| {
            let v = s.get_slider_value();
            mseb::set_value(i, v);
            value.text(&format!("{v:+}"));
        });
        // One config write when the finger lifts, not per pixel.
        s.on(LV_EVENT_RELEASED, |_| mseb::save());
        s.style_opa(OPA_40, LV_STATE_DISABLED);
        sliders[i] = Some(s);
        values[i] = Some(value);
    }
    MSEB_SLIDERS.set(sliders);
    MSEB_VALUES.set(values);
    mseb_apply_sliders_enabled(mseb::enabled());

    // The gear and the reset, in the corner: the same pair the music page
    // wears.
    corner_button(screen, cfg, 0, &ICON_MUSIC_SETTINGS, || {
        if let Some(s) = msebsettings_screen() {
            switcher::switch_screen(s);
        }
    });
    let reset = corner_button(screen, cfg, 1, &ICON_RESET, || {
        confirm::show(
            Some("musicsettings_reset_mseb"),
            Some("musicsettings_mseb_reset_confirm_note"),
            Some("reset"),
            Some(Box::new(|| {
                mseb::reset();
                refresh_mseb_sliders_values();
            })),
        );
    });
    MSEB_RESET_BTN.set(Some(reset));
    reset_button_enabled(Some(reset), mseb::enabled());

    switcher::attach_back_gesture(Some(screen));
    theme::register_refresh(refresh_mseb_sliders);
}

// ---------------------------------------------------------------------------
// Fade: the volume ramp at each end of a track, and gapless beside it.
// ---------------------------------------------------------------------------

static FADE_SCREEN: Slot = Ui::new(None);
static FADE_SWITCH: Slot = Ui::new(None);
static FADE_CARD: Slot = Ui::new(None);
static FADE_VALUE: Slot = Ui::new(None);
static FADE_SLIDER: Slot = Ui::new(None);

/// One second per step, one to ten.
const FADE_MIN_SECONDS: i32 = 1;
const FADE_MAX_SECONDS: i32 = 10;
const FADE_STEPS: i32 = FADE_MAX_SECONDS - FADE_MIN_SECONDS + 1;

fn fade_seconds_setting() -> i32 {
    (cfg_int("audio", "fade_seconds", 3) as i32).clamp(FADE_MIN_SECONDS, FADE_MAX_SECONDS)
}

fn fade_apply_setting() {
    audio::set_fade(cfg_bool("audio", "fade", false), fade_seconds_setting());
}

fn fade_refresh_labels() {
    if let Some(v) = FADE_VALUE.get() {
        v.text(&format!("{} s", fade_seconds_setting()));
    }
    let on = cfg_bool("audio", "fade", false);
    checked(&FADE_SWITCH, on);
    settingsrow::toggle_slider_expanded(FADE_CARD.get(), on);
}

pub fn fade_enabled() -> bool {
    cfg_bool("audio", "fade", false)
}

/// Also called by the control centre, which can sit open on top of this
/// page, so the chevrons are repainted from here.
pub fn set_fade_enabled(on: bool) {
    cfg_set_bool("audio", "fade", on);
    fade_apply_setting();
    if FADE_SWITCH.get().is_some() {
        fade_refresh_labels(); // the page's own switch and its slider follow
    }
    refresh_active_chevrons();
}

fn build_fade_page(cfg: &GuiConfig) {
    let (screen, container) = sub_page(&FADE_SCREEN, cfg, "musicsettings_crossfade_gapless", true);

    // No gaps between tracks. Underneath it is a PCM that stays open: it
    // works only for music on the card, and only between tracks of the same
    // format. The engine's state and not the file's.
    let (_, g) = settingsrow::toggle(container, "musicsettings_gapless_playback", |e| {
        set_gapless_enabled(e.target().checked());
    });
    g.set_state(LV_STATE_CHECKED, gapless_enabled());
    GAPLESS_SWITCH.set(Some(g));

    let (card, sw, value, slider) = settingsrow::toggle_slider(
        container,
        "fade",
        FADE_STEPS,
        |e| {
            cfg_set_bool("audio", "fade", e.target().checked());
            fade_apply_setting();
            fade_refresh_labels();
        },
        |e| {
            let seconds = FADE_MIN_SECONDS + e.target().get_slider_value();
            cfg_set_int("audio", "fade_seconds", seconds as i64);
            fade_apply_setting();
            if let Some(v) = FADE_VALUE.get() {
                v.text(&format!("{seconds} s"));
            }
        },
    );
    slider.slider_value(fade_seconds_setting() - FADE_MIN_SECONDS, false);
    FADE_CARD.set(Some(card));
    FADE_SWITCH.set(Some(sw));
    FADE_VALUE.set(Some(value));
    FADE_SLIDER.set(Some(slider));

    option_note(container, "musicsettings_fade_note");
    fade_refresh_labels();
    switcher::attach_back_gesture(Some(screen));
}

// ---------------------------------------------------------------------------
// Soundfield: the stock player's Sound Field module, a stereo width control.
// ---------------------------------------------------------------------------

static SOUNDFIELD_SCREEN: Slot = Ui::new(None);
static SOUNDFIELD_SWITCH: Slot = Ui::new(None);
static SOUNDFIELD_CARD: Slot = Ui::new(None);
static SOUNDFIELD_VALUE: Slot = Ui::new(None);

/// 0.00 to 2.00 in steps of 0.05: exactly the range the original's own plugin
/// declares for its "width" parameter.
const SOUNDFIELD_STEPS: i32 = (soundfield::WIDTH_MAX - soundfield::WIDTH_MIN) / soundfield::WIDTH_STEP + 1;

/// Hundredths as "1.05": the whole module is integer arithmetic.
fn hundredths_text(h: i32) -> String {
    format!("{}.{:02}", h / 100, h % 100)
}

fn soundfield_refresh() {
    let on = soundfield::enabled();
    if let Some(v) = SOUNDFIELD_VALUE.get() {
        v.text(&hundredths_text(soundfield::width()));
    }
    checked(&SOUNDFIELD_SWITCH, on);
    settingsrow::toggle_slider_expanded(SOUNDFIELD_CARD.get(), on);
}

fn build_soundfield_page(cfg: &GuiConfig) {
    let (screen, container) = sub_page(&SOUNDFIELD_SCREEN, cfg, "musicsettings_soundfield", false);
    let (card, sw, value, slider) = settingsrow::toggle_slider(
        container,
        "musicsettings_soundfield",
        SOUNDFIELD_STEPS,
        |e| {
            soundfield::set_enabled(e.target().checked());
            soundfield_refresh();
        },
        |e| {
            soundfield::set_width(soundfield::WIDTH_MIN + e.target().get_slider_value() * soundfield::WIDTH_STEP);
            if let Some(v) = SOUNDFIELD_VALUE.get() {
                v.text(&hundredths_text(soundfield::width()));
            }
        },
    );
    slider.slider_value((soundfield::width() - soundfield::WIDTH_MIN) / soundfield::WIDTH_STEP, false);
    SOUNDFIELD_CARD.set(Some(card));
    SOUNDFIELD_SWITCH.set(Some(sw));
    SOUNDFIELD_VALUE.set(Some(value));
    option_note(container, "musicsettings_soundstage_note");
    soundfield_refresh();
    switcher::attach_back_gesture(Some(screen));
}

// ---------------------------------------------------------------------------
// Crossfeed: three numbers and a switch. The switch and the amount share the
// expanding card, the other two sit in two cards below: turning crossfeed on
// without touching anything else already gives a sensible tuning.
// ---------------------------------------------------------------------------

static CROSSFEED_SCREEN: Slot = Ui::new(None);
static CROSSFEED_SWITCH: Slot = Ui::new(None);
static CROSSFEED_CARD: Slot = Ui::new(None);
static CROSSFEED_VALUE: Slot = Ui::new(None);
static CROSSFEED_SLIDER: Slot = Ui::new(None);
static CROSSFEED_CUT_VALUE: Slot = Ui::new(None);
static CROSSFEED_CUT_SLIDER: Slot = Ui::new(None);
static CROSSFEED_DELAY_VALUE: Slot = Ui::new(None);
static CROSSFEED_DELAY_SLIDER: Slot = Ui::new(None);
static CROSSFEED_DETAIL_CARD: Slot = Ui::new(None);
static CROSSFEED_DELAY_CARD: Slot = Ui::new(None);

const CROSSFEED_LEVEL_STEPS: i32 = (crossfeed::LEVEL_MAX - crossfeed::LEVEL_MIN) / crossfeed::LEVEL_STEP + 1;
const CROSSFEED_CUTOFF_STEPS: i32 = (crossfeed::CUTOFF_MAX - crossfeed::CUTOFF_MIN) / crossfeed::CUTOFF_STEP + 1;
const CROSSFEED_DELAY_STEPS: i32 = (crossfeed::DELAY_MAX - crossfeed::DELAY_MIN) / crossfeed::DELAY_STEP + 1;

fn set_text(slot: &Slot, text: &str) {
    if let Some(l) = slot.get() {
        l.text(text);
    }
}

fn crossfeed_refresh() {
    let on = crossfeed::enabled();
    set_text(&CROSSFEED_VALUE, &format!("{}%", crossfeed::level()));
    set_text(&CROSSFEED_CUT_VALUE, &format!("{} Hz", crossfeed::cutoff()));
    set_text(&CROSSFEED_DELAY_VALUE, &format!("{} \u{b5}s", crossfeed::delay()));
    checked(&CROSSFEED_SWITCH, on);
    settingsrow::toggle_slider_expanded(CROSSFEED_CARD.get(), on);
    // The two detail cards disappear while crossfeed is off: they are numbers
    // that affect nothing, and leaving them there to be dragged is worse than
    // hiding them.
    for c in [CROSSFEED_DETAIL_CARD.get(), CROSSFEED_DELAY_CARD.get()].into_iter().flatten() {
        c.hidden(!on);
    }
}

fn crossfeed_reset() {
    crossfeed::set_level(CROSSFEED_LEVEL_DEFAULT);
    crossfeed::set_cutoff(CROSSFEED_CUTOFF_DEFAULT);
    crossfeed::set_delay(CROSSFEED_DELAY_DEFAULT);
    let pairs = [
        (&CROSSFEED_SLIDER, (CROSSFEED_LEVEL_DEFAULT - crossfeed::LEVEL_MIN) / crossfeed::LEVEL_STEP),
        (&CROSSFEED_CUT_SLIDER, (CROSSFEED_CUTOFF_DEFAULT - crossfeed::CUTOFF_MIN) / crossfeed::CUTOFF_STEP),
        (&CROSSFEED_DELAY_SLIDER, (CROSSFEED_DELAY_DEFAULT - crossfeed::DELAY_MIN) / crossfeed::DELAY_STEP),
    ];
    for (slot, v) in pairs {
        if let Some(s) = slot.get() {
            s.slider_value(v, true);
        }
    }
    crossfeed_refresh();
}

fn build_crossfeed_page(cfg: &GuiConfig) {
    let (screen, container) = sub_page(&CROSSFEED_SCREEN, cfg, "musicsettings_crossfeed", false);
    settingsrow::title_corner_slots(settingsrow::page_title(screen), cfg, 1);
    corner_button(screen, cfg, 0, &ICON_RESET, crossfeed_reset);

    let (card, sw, value, slider) = settingsrow::toggle_slider(
        container,
        "musicsettings_amount",
        CROSSFEED_LEVEL_STEPS,
        |e| {
            crossfeed::set_enabled(e.target().checked());
            crossfeed_refresh();
        },
        |e| {
            crossfeed::set_level(crossfeed::LEVEL_MIN + e.target().get_slider_value() * crossfeed::LEVEL_STEP);
            set_text(&CROSSFEED_VALUE, &format!("{}%", crossfeed::level()));
        },
    );
    slider.slider_value((crossfeed::level() - crossfeed::LEVEL_MIN) / crossfeed::LEVEL_STEP, false);
    CROSSFEED_CARD.set(Some(card));
    CROSSFEED_SWITCH.set(Some(sw));
    CROSSFEED_VALUE.set(Some(value));
    CROSSFEED_SLIDER.set(Some(slider));

    let (card, value, slider) =
        settingsrow::slider(container, "musicsettings_cutoff_frequency", CROSSFEED_CUTOFF_STEPS, |e| {
            crossfeed::set_cutoff(crossfeed::CUTOFF_MIN + e.target().get_slider_value() * crossfeed::CUTOFF_STEP);
            set_text(&CROSSFEED_CUT_VALUE, &format!("{} Hz", crossfeed::cutoff()));
        });
    slider.slider_value((crossfeed::cutoff() - crossfeed::CUTOFF_MIN) / crossfeed::CUTOFF_STEP, false);
    CROSSFEED_DETAIL_CARD.set(Some(card));
    CROSSFEED_CUT_VALUE.set(Some(value));
    CROSSFEED_CUT_SLIDER.set(Some(slider));

    let (card, value, slider) = settingsrow::slider(container, "musicsettings_delay", CROSSFEED_DELAY_STEPS, |e| {
        crossfeed::set_delay(crossfeed::DELAY_MIN + e.target().get_slider_value() * crossfeed::DELAY_STEP);
        set_text(&CROSSFEED_DELAY_VALUE, &format!("{} \u{b5}s", crossfeed::delay()));
    });
    slider.slider_value((crossfeed::delay() - crossfeed::DELAY_MIN) / crossfeed::DELAY_STEP, false);
    CROSSFEED_DELAY_CARD.set(Some(card));
    CROSSFEED_DELAY_VALUE.set(Some(value));
    CROSSFEED_DELAY_SLIDER.set(Some(slider));

    crossfeed_refresh();
    switcher::attach_back_gesture(Some(screen));
}

// ---------------------------------------------------------------------------
// Channel balance: the stock player's own module and its own numbers, -20 to
// +20 dB in half-decibel steps with an Enable beside it. Mono with it.
// ---------------------------------------------------------------------------

static BALANCE_SCREEN: Slot = Ui::new(None);
static BALANCE_SWITCH: Slot = Ui::new(None);
static BALANCE_CARD: Slot = Ui::new(None);
static BALANCE_VALUE: Slot = Ui::new(None);
static MONO_ROW: Slot = Ui::new(None);
static MONO_SWITCH: Slot = Ui::new(None);

const BALANCE_STEPS: i32 = (balance::MAX - balance::MIN) / balance::STEP + 1;

/// Tenths of a dB as "left 1.5 dB"; integers all the way down.
fn balance_text(tenths: i32) -> String {
    if tenths == 0 {
        return tr("centre");
    }
    let side = tr(if tenths < 0 { "left" } else { "right" });
    let m = tenths.abs();
    format!("{side} {}.{} dB", m / 10, m % 10)
}

fn balance_refresh() {
    let on = balance::enabled();
    set_text(&BALANCE_VALUE, &balance_text(balance::value()));
    checked(&BALANCE_SWITCH, on);
    settingsrow::toggle_slider_expanded(BALANCE_CARD.get(), on);
}

fn build_balance_page(cfg: &GuiConfig) {
    let (screen, container) = sub_page(&BALANCE_SCREEN, cfg, "musicsettings_balance_mono", true);
    let (card, sw, value, slider) = settingsrow::toggle_slider(
        container,
        "musicsettings_balance",
        BALANCE_STEPS,
        |e| {
            balance::set_enabled(e.target().checked());
            balance_refresh();
        },
        |e| {
            balance::set_value(balance::MIN + e.target().get_slider_value() * balance::STEP);
            set_text(&BALANCE_VALUE, &balance_text(balance::value()));
        },
    );
    slider.slider_value((balance::value() - balance::MIN) / balance::STEP, false);
    BALANCE_CARD.set(Some(card));
    BALANCE_SWITCH.set(Some(sw));
    BALANCE_VALUE.set(Some(value));
    option_note(container, "musicsettings_balance_note");

    // Both channels as one, for a single earbud or one ear.
    let (row, m) = settingsrow::toggle(container, "musicsettings_mono_audio", |e| {
        mono::set_enabled(e.target().checked());
    });
    m.set_state(LV_STATE_CHECKED, mono::enabled());
    MONO_ROW.set(Some(row));
    MONO_SWITCH.set(Some(m));

    balance_refresh();
    switcher::attach_back_gesture(Some(screen));
}

// ---------------------------------------------------------------------------
// Volume limit: a switch, and while it is on one ceiling per output -- the two
// sockets and USB-C are three different things to listen through. The R1 has
// no 4.4 mm socket, and so no slider for it.
// ---------------------------------------------------------------------------

static VLIMIT_SCREEN: Slot = Ui::new(None);
static VLIMIT_SWITCH: Slot = Ui::new(None);
static VLIMIT_CARDS: Ui<[Option<Obj>; 3]> = Ui::new([None; 3]);
static VLIMIT_VALUES: Ui<[Option<Obj>; 3]> = Ui::new([None; 3]);
static VLIMIT_SLIDERS: Ui<[Option<Obj>; 3]> = Ui::new([None; 3]);
const VLIMIT_OUTPUTS: [VolumeOutput; 3] = [VolumeOutput::Phones, VolumeOutput::Balanced, VolumeOutput::Usb];
const VLIMIT_STEPS: i32 = 100 - VOLUME_LIMIT_MIN + 1;

/// Asked of the audio board rather than the model: the board can be told by
/// its chip even when the model is unknown.
fn vlimit_has_balanced() -> bool {
    !alsa::board_is_cs43131()
}

fn vlimit_refresh() {
    let on = alsa::volume_limit_enabled();
    checked(&VLIMIT_SWITCH, on);
    let (cards, values, sliders) = (VLIMIT_CARDS.get(), VLIMIT_VALUES.get(), VLIMIT_SLIDERS.get());
    for (i, out) in VLIMIT_OUTPUTS.iter().enumerate() {
        let limit = alsa::volume_limit(*out);
        if let Some(v) = values[i] {
            v.text(&limit.to_string());
        }
        if let Some(s) = sliders[i] {
            s.slider_value(limit - VOLUME_LIMIT_MIN, false);
        }
        let absent = *out == VolumeOutput::Balanced && !vlimit_has_balanced();
        if let Some(c) = cards[i] {
            c.hidden(!on || absent);
        }
    }
}

/// The level may just have come down under a new ceiling, and the number in
/// the status bar is the one place on screen that says what it is.
fn vlimit_level_moved() {
    topbar::refresh_volume(alsa::volume_percent());
}

fn build_volume_limit_page(cfg: &GuiConfig) {
    let (screen, container) = sub_page(&VLIMIT_SCREEN, cfg, "musicsettings_volume_limit", false);
    let (_, sw) = settingsrow::toggle(container, "on", |e| {
        alsa::set_volume_limit_enabled(e.target().checked());
        vlimit_refresh();
        vlimit_level_moved();
        refresh_active_chevrons();
    });
    VLIMIT_SWITCH.set(Some(sw));

    const NAMES: [&str; 3] = [
        "musicsettings_volume_limit_phones",
        "musicsettings_volume_limit_balanced",
        "musicsettings_volume_limit_usb",
    ];
    let (mut cards, mut values, mut sliders) = ([None; 3], [None; 3], [None; 3]);
    for i in 0..3 {
        let (card, value, slider) = settingsrow::slider(container, NAMES[i], VLIMIT_STEPS, move |e| {
            let out = VLIMIT_OUTPUTS[i];
            alsa::set_volume_limit(out, VOLUME_LIMIT_MIN + e.target().get_slider_value());
            if let Some(v) = VLIMIT_VALUES.get()[i] {
                v.text(&alsa::volume_limit(out).to_string());
            }
            vlimit_level_moved();
        });
        slider.on(LV_EVENT_RELEASED, |_| {
            config::main().save();
        });
        (cards[i], values[i], sliders[i]) = (Some(card), Some(value), Some(slider));
    }
    VLIMIT_CARDS.set(cards);
    VLIMIT_VALUES.set(values);
    VLIMIT_SLIDERS.set(sliders);

    option_note(container, "musicsettings_volume_limit_note");
    vlimit_refresh();
    screen.on(LV_EVENT_SCREEN_LOADED, |_| vlimit_refresh());
    switcher::attach_back_gesture(Some(screen));
}

// ---------------------------------------------------------------------------
// Replay gain: off, per track, per album, or per track when shuffled.
// ---------------------------------------------------------------------------

static RG_SWITCH: Slot = Ui::new(None);
static RG_CARD: Slot = Ui::new(None);
static RG_PILLS: Slot = Ui::new(None);
static RG_TRACK_PILL: Slot = Ui::new(None);
static RG_ALBUM_PILL: Slot = Ui::new(None);
static RG_SHUFFLED_PILL: Slot = Ui::new(None);

fn rg_mode_of(v: i64) -> RgMode {
    match v {
        1 => RgMode::Track,
        2 => RgMode::Album,
        3 => RgMode::TrackWhenShuffled,
        _ => RgMode::Off,
    }
}

fn rg_refresh() {
    let (Some(sw), Some(pills)) = (RG_SWITCH.get(), RG_PILLS.get()) else { return };
    let mode = replaygain::mode();
    let on = mode != RgMode::Off;
    sw.set_state(LV_STATE_CHECKED, on);
    pills.hidden(!on);
    settingsrow::pill_active(RG_TRACK_PILL.get(), mode == RgMode::Track);
    settingsrow::pill_active(RG_ALBUM_PILL.get(), mode == RgMode::Album);
    settingsrow::pill_active(RG_SHUFFLED_PILL.get(), mode == RgMode::TrackWhenShuffled);
}

/// Whatever the setting becomes, the track already loaded has to be measured
/// again against it -- otherwise switching this on does nothing until the
/// next song.
fn rg_apply_to_loaded_track() {
    let (m, _) = device_state::loaded_metadata();
    replaygain::load(Some(&replaygain::Tags {
        track: m.has_track_gain.then_some((m.track_gain_db as f64, m.track_peak as f64)),
        album: m.has_album_gain.then_some((m.album_gain_db as f64, m.album_peak as f64)),
    }));
}

fn rg_pick_cb(_: Event, mode: i32) {
    if dragging() {
        return;
    }
    let mode = rg_mode_of(mode as i64);
    replaygain::set_mode(mode);
    cfg_set_int("audio", "replaygain_last", mode as i64);
    rg_apply_to_loaded_track();
    rg_refresh();
}

// ---------------------------------------------------------------------------
// DSD gain compensation: one switch and the six compensations. Off is 0 dB,
// so there is no 0 dB pill -- it would be a second way to say what the switch
// already says. Pill i carries index i + 1.
// ---------------------------------------------------------------------------

static DSD_SCREEN: Slot = Ui::new(None);
static DSD_GAIN_SWITCH: Slot = Ui::new(None);
static DSD_GAIN_PILLS: Slot = Ui::new(None);
static DSD_GAIN_PILL: Ui<[Option<Obj>; DSD_GAIN_MAX_DB as usize]> = Ui::new([None; DSD_GAIN_MAX_DB as usize]);

fn dsd_gain_refresh() {
    let (Some(sw), Some(pills)) = (DSD_GAIN_SWITCH.get(), DSD_GAIN_PILLS.get()) else { return };
    let index = alsa::dsd_gain_index();
    let on = index > 0;
    sw.set_state(LV_STATE_CHECKED, on);
    pills.hidden(!on);
    for (i, p) in DSD_GAIN_PILL.get().into_iter().enumerate() {
        settingsrow::pill_active(p, i as i32 + 1 == index);
    }
}

fn dsd_gain_store(index: i32) {
    alsa::set_dsd_gain_index(index);
    {
        let mut c = config::main();
        c.set_int("audio", "dsd_gain", index as i64);
        if index > 0 {
            c.set_int("audio", "dsd_gain_last", index as i64);
        }
        c.save();
    }
    dsd_gain_refresh();
}

fn dsd_gain_pick_cb(_: Event, index: i32) {
    if dragging() {
        return;
    }
    dsd_gain_store(index);
}

fn build_dsd_page(cfg: &GuiConfig) {
    let (screen, container) = sub_page(&DSD_SCREEN, cfg, "musicsettings_dsd", false);
    // The DAC is the only thing that plays DSD here, so this is the only place
    // its level can be touched at all. Loaded before the row: the row paints
    // itself from what the audio side holds.
    alsa::set_dsd_gain_index(cfg_int("audio", "dsd_gain", 0) as i32);
    let (_, sw, pills) = settingsrow::toggle_pills(
        container,
        "musicsettings_dsd_gain",
        Some(Box::new(|e: Event| {
            // Switching it on goes back to the last compensation chosen. The
            // first time, that is the whole 6 dB: this exists because DSD
            // comes out quieter than the stock player.
            let on = e.target().checked();
            dsd_gain_store(if on { cfg_int("audio", "dsd_gain_last", DSD_GAIN_MAX_DB as i64) as i32 } else { 0 });
        })),
    );
    DSD_GAIN_SWITCH.set(Some(sw));
    DSD_GAIN_PILLS.set(Some(pills));
    let mut all = [None; DSD_GAIN_MAX_DB as usize];
    for (i, slot) in all.iter_mut().enumerate() {
        let db = i as i32 + 1;
        *slot = Some(settingsrow::pill_text(pills, &format!("+{db} dB"), db, dsd_gain_pick_cb));
    }
    DSD_GAIN_PILL.set(all);
    dsd_gain_refresh();
    switcher::attach_back_gesture(Some(screen));
}

// ---------------------------------------------------------------------------
// What the control centre's quick buttons reach in here.
// ---------------------------------------------------------------------------

pub fn eq_screen() -> Option<Obj> {
    eqpage_screen()
}

pub fn mseb_screen() -> Option<Obj> {
    MSEB_SCREEN.get()
}

pub fn fade_screen() -> Option<Obj> {
    FADE_SCREEN.get()
}

/// The playback options page, which holds the music sleep timer.
pub fn playback_screen() -> Option<Obj> {
    PLAYBACK_SCREEN.get()
}

/// Which of the two shuffles "Play in random order" starts: with this on it
/// is the one that comes round again instead of stopping at the end.
pub fn endless_shuffle() -> bool {
    cfg_bool("player", "endless_shuffle", false)
}

pub fn set_eq_enabled(on: bool) {
    eq::set_enabled(on);
    eqpage_refresh();
    refresh_active_chevrons();
}

pub fn set_mseb_enabled(on: bool) {
    mseb::set_enabled(on);
    checked(&MSEB_ENABLE_SWITCH, on);
    mseb_apply_sliders_enabled(on);
    reset_button_enabled(MSEB_RESET_BTN.get(), on);
    refresh_active_chevrons();
}

// The rows whose chevron says whether what lies behind it is on. Every row
// that can be switched off, not a selection of them: a green chevron on MSEB
// and a grey one on an enabled fade is not a nuance, it is a lie.
static EQ_ROW: Slot = Ui::new(None);
static PEQ_ROW: Slot = Ui::new(None);
static MSEB_ROW: Slot = Ui::new(None);
static SOUNDFIELD_ROW: Slot = Ui::new(None);
static CROSSFEED_ROW: Slot = Ui::new(None);
static FADE_ROW: Slot = Ui::new(None);
static BALANCE_ROW: Slot = Ui::new(None);
static VLIMIT_ROW: Slot = Ui::new(None);

fn refresh_active_chevrons() {
    settingsrow::chevron_active(EQ_ROW.get(), eq::enabled());
    settingsrow::chevron_active(PEQ_ROW.get(), peq::enabled());
    settingsrow::chevron_active(MSEB_ROW.get(), mseb::enabled());
    settingsrow::chevron_active(SOUNDFIELD_ROW.get(), soundfield::enabled());
    settingsrow::chevron_active(CROSSFEED_ROW.get(), crossfeed::enabled());
    settingsrow::chevron_active(FADE_ROW.get(), fade_enabled());
    settingsrow::chevron_active(BALANCE_ROW.get(), balance::enabled());
    settingsrow::chevron_active(VLIMIT_ROW.get(), alsa::volume_limit_enabled());
}

// ---------------------------------------------------------------------------
// Scan options: the scan itself, and the settings that only mean anything to
// a scan -- how a name is filed. A page of its own because the answer to "why
// did nothing change?" lives here.
// ---------------------------------------------------------------------------

static SCAN_SCREEN: Slot = Ui::new(None);
static DETECT_CHANGES_SWITCH: Slot = Ui::new(None);
/// The retag check is part of Detect changes, and shown only while that is on.
static RETAGGED_ROW: Slot = Ui::new(None);
static RETAGGED_NOTE: Slot = Ui::new(None);

/// How tracks are filed: artists and genres split, albums joined. The index
/// is filed again once, when the page is left, however many of these were
/// touched on the way (scan::reorganize).
static ORGANIZE_CHANGED: Ui<bool> = Ui::new(false);

/// A filing setting changed; the artist exceptions page says so too.
pub fn organize_touched() {
    ORGANIZE_CHANGED.set(true);
}

static SPLIT_ARTISTS_SWITCH: Slot = Ui::new(None);
static SPLIT_ARTISTS_PILLS: Slot = Ui::new(None);
static SPLIT_GENRES_SWITCH: Slot = Ui::new(None);
static SPLIT_GENRES_PILLS: Slot = Ui::new(None);
static UNSPLIT_ROW: Slot = Ui::new(None);
static SPLIT_ALBUM_ARTISTS_ROW: Slot = Ui::new(None);
static SPLIT_ALBUM_ARTISTS_SWITCH: Slot = Ui::new(None);
static JOIN_ALBUMS_SWITCH: Slot = Ui::new(None);

const SPLIT_ARTIST_PILLS: [(&str, u32); 10] = [
    (";", scan::SPLIT_SEMICOLON),
    ("/", scan::SPLIT_SLASH),
    ("&", scan::SPLIT_AMPERSAND),
    (",", scan::SPLIT_COMMA),
    ("feat.", scan::SPLIT_FEAT),
    ("vs.", scan::SPLIT_VS),
    ("x", scan::SPLIT_X),
    ("+", scan::SPLIT_PLUS),
    ("with", scan::SPLIT_WITH),
    ("and", scan::SPLIT_AND),
];
const SPLIT_GENRE_PILLS: [(&str, u32); 3] =
    [(";", scan::SPLIT_SEMICOLON), ("/", scan::SPLIT_SLASH), (",", scan::SPLIT_COMMA)];
static SPLIT_ARTIST_PILL: Ui<[Option<Obj>; 10]> = Ui::new([None; 10]);
static SPLIT_GENRE_PILL: Ui<[Option<Obj>; 3]> = Ui::new([None; 3]);

fn retagged_show() {
    let on = scan::detect_changes();
    for s in [&RETAGGED_ROW, &RETAGGED_NOTE] {
        if let Some(o) = s.get() {
            o.hidden(!on);
        }
    }
}

fn organize_refresh() {
    let artists = scan::split_artists();
    let genres = scan::split_genres();
    let a = scan::artist_separators();
    let g = scan::genre_separators();
    checked(&SPLIT_ARTISTS_SWITCH, artists);
    for s in [&SPLIT_ARTISTS_PILLS, &UNSPLIT_ROW, &SPLIT_ALBUM_ARTISTS_ROW] {
        if let Some(o) = s.get() {
            o.hidden(!artists);
        }
    }
    checked(&SPLIT_ALBUM_ARTISTS_SWITCH, scan::split_album_artists());
    for (i, p) in SPLIT_ARTIST_PILL.get().into_iter().enumerate() {
        settingsrow::pill_active(p, a & SPLIT_ARTIST_PILLS[i].1 != 0);
    }
    checked(&SPLIT_GENRES_SWITCH, genres);
    if let Some(o) = SPLIT_GENRES_PILLS.get() {
        o.hidden(!genres);
    }
    for (i, p) in SPLIT_GENRE_PILL.get().into_iter().enumerate() {
        settingsrow::pill_active(p, g & SPLIT_GENRE_PILLS[i].1 != 0);
    }
    checked(&JOIN_ALBUMS_SWITCH, scan::join_albums());
}

/// The pills are switches of their own: any number of separators at once.
fn split_artist_pill_cb(_: Event, bit: i32) {
    if dragging() {
        return;
    }
    scan::set_artist_separators(scan::artist_separators() ^ bit as u32);
    organize_touched();
    organize_refresh();
}

fn genre_pill_cb(_: Event, bit: i32) {
    if dragging() {
        return;
    }
    scan::set_genre_separators(scan::genre_separators() ^ bit as u32);
    organize_touched();
    organize_refresh();
}

/// Leaving for anywhere but the exceptions page, which is part of this one.
fn organize_leave() {
    let next = lv::screen_active();
    if !ORGANIZE_CHANGED.get() || SCAN_SCREEN.get() == Some(next) || artistexceptions::screen() == Some(next) {
        return;
    }
    ORGANIZE_CHANGED.set(false);
    scan::reorganize();
}

fn build_scan_page(cfg: &GuiConfig) {
    let (screen, container) = sub_page(&SCAN_SCREEN, cfg, "musicsettings_scan_options", true);

    // The row asks which folders first; the scan page opens only from there,
    // which is why it carries no chevron.
    settingsrow::action(container, "musicsettings_scan_music_library", |_| libraryscan::choose_folders());

    let (_, sw) = settingsrow::toggle(container, "musicsettings_do_not_ignore_articles", |e| {
        let keep = e.target().checked();
        cfg_set_int("player", "skip_articles", if keep { 0 } else { 1 });
        // Straight away, so a scan started from the row above it uses the
        // answer the switch is showing.
        lib::set_skip_articles(!keep);
    });
    sw.set_state(LV_STATE_CHECKED, !lib::skip_articles());

    // What happens when the card comes back from somewhere else: its new
    // files go into the index without a scan.
    let (_, sw) = settingsrow::toggle(container, "musicsettings_detect_changes", |e| {
        scan::set_detect_changes(e.target().checked());
        retagged_show();
    });
    option_note(container, "musicsettings_detect_changes_note");
    sw.set_state(LV_STATE_CHECKED, scan::detect_changes());
    DETECT_CHANGES_SWITCH.set(Some(sw));

    let (row, sw) = settingsrow::toggle(container, "musicsettings_detect_retagged", |e| {
        scan::set_detect_retagged(e.target().checked());
    });
    RETAGGED_ROW.set(Some(row));
    RETAGGED_NOTE.set(Some(option_note(container, "musicsettings_detect_retagged_note")));
    sw.set_state(LV_STATE_CHECKED, scan::detect_retagged());
    retagged_show();

    let (_, sw, pills) = settingsrow::toggle_pills(
        container,
        "musicsettings_split_artists",
        Some(Box::new(|e: Event| {
            scan::set_split_artists(e.target().checked());
            organize_touched();
            organize_refresh();
        })),
    );
    SPLIT_ARTISTS_SWITCH.set(Some(sw));
    SPLIT_ARTISTS_PILLS.set(Some(pills));
    let mut ap = [None; 10];
    for (i, (text, bit)) in SPLIT_ARTIST_PILLS.iter().enumerate() {
        ap[i] = Some(settingsrow::pill_text(pills, text, *bit as i32, split_artist_pill_cb));
    }
    SPLIT_ARTIST_PILL.set(ap);
    let (row, sw) = settingsrow::toggle(container, "musicsettings_split_album_artists", |e| {
        scan::set_split_album_artists(e.target().checked());
        organize_touched();
    });
    SPLIT_ALBUM_ARTISTS_ROW.set(Some(row));
    SPLIT_ALBUM_ARTISTS_SWITCH.set(Some(sw));
    UNSPLIT_ROW.set(Some(link(container, "musicsettings_unsplit_artists", artistexceptions::screen)));

    let (_, sw, pills) = settingsrow::toggle_pills(
        container,
        "musicsettings_split_genres",
        Some(Box::new(|e: Event| {
            scan::set_split_genres(e.target().checked());
            organize_touched();
            organize_refresh();
        })),
    );
    SPLIT_GENRES_SWITCH.set(Some(sw));
    SPLIT_GENRES_PILLS.set(Some(pills));
    let mut gp = [None; 3];
    for (i, (text, bit)) in SPLIT_GENRE_PILLS.iter().enumerate() {
        gp[i] = Some(settingsrow::pill_text(pills, text, *bit as i32, genre_pill_cb));
    }
    SPLIT_GENRE_PILL.set(gp);
    option_note(container, "musicsettings_split_note");

    let (_, sw) = settingsrow::toggle(container, "musicsettings_join_albums", |e| {
        scan::set_join_albums(e.target().checked());
        organize_touched();
    });
    JOIN_ALBUMS_SWITCH.set(Some(sw));
    option_note(container, "musicsettings_join_albums_note");

    organize_refresh();
    // Detect changes can be turned on behind the page's back, by the first
    // scan, so the switch is read again each time the page comes up.
    screen.on(LV_EVENT_SCREEN_LOAD_START, |_| {
        checked(&DETECT_CHANGES_SWITCH, scan::detect_changes());
        retagged_show();
    });
    screen.on(LV_EVENT_SCREEN_UNLOADED, |_| organize_leave());
    if let Some(ex) = artistexceptions::screen() {
        ex.on(LV_EVENT_SCREEN_UNLOADED, |_| organize_leave());
    }
    switcher::attach_back_gesture(Some(screen));
}

// ---------------------------------------------------------------------------
// Library: everything about finding the music -- the Music page's tiles and
// Cover Flow, what an artist opens on, how an album's page and a list's rows
// are drawn, where a list opens, and whether tracks can be deleted from it.
// ---------------------------------------------------------------------------

static LIBRARY_SCREEN: Slot = Ui::new(None);

/// "Show artist": a switch, and under it one pill per list it can be shown
/// on. Each pill is on or off rather than one of five, and at least one stays
/// on: a switch that is on and shows nothing anywhere is one nobody can read.
static ARTIST_SWITCH: Slot = Ui::new(None);
static ARTIST_PILLS: Slot = Ui::new(None);
static ARTIST_PILL: Ui<[Option<Obj>; 5]> = Ui::new([None; 5]);
const ARTIST_PILL_BITS: [i32; 5] = [
    MEDIALIST_ARTIST_TRACKS,
    MEDIALIST_ARTIST_ALBUMS,
    MEDIALIST_ARTIST_GENRES,
    MEDIALIST_ARTIST_FAVOURITES,
    MEDIALIST_ARTIST_PLAYLISTS,
];

fn artist_refresh() {
    let (Some(sw), Some(pills)) = (ARTIST_SWITCH.get(), ARTIST_PILLS.get()) else { return };
    let on = medialist::show_artist();
    let lists = medialist::artist_lists();
    sw.set_state(LV_STATE_CHECKED, on);
    pills.hidden(!on);
    for (i, p) in ARTIST_PILL.get().into_iter().enumerate() {
        settingsrow::pill_active(p, lists & ARTIST_PILL_BITS[i] != 0);
    }
}

/// The lists after flipping `bit`, None when that would leave none: the last
/// one stays on.
fn artist_lists_after(lists: i32, bit: i32) -> Option<i32> {
    let l = lists ^ bit;
    (l & MEDIALIST_ARTIST_ALL != 0).then_some(l)
}

fn artist_pick_cb(_: Event, bit: i32) {
    if dragging() {
        return;
    }
    let Some(lists) = artist_lists_after(medialist::artist_lists(), bit) else { return };
    medialist::set_show_artist(medialist::show_artist(), lists);
    artist_refresh();
}

/// A switch row that reads and writes a setting of its own.
fn simple_toggle(parent: Obj, name: &str, on: bool, set: fn(bool)) {
    let (_, sw) = settingsrow::toggle(parent, name, move |e| set(e.target().checked()));
    sw.set_state(LV_STATE_CHECKED, on);
}

// ---------------------------------------------------------------------------
// Scroll long names in library lists.
// ---------------------------------------------------------------------------

static SCROLL_SWITCH: Slot = Ui::new(None);
static SCROLL_PILLS: Slot = Ui::new(None);
static SCROLL_PILL: Ui<[Option<Obj>; 3]> = Ui::new([None; 3]);
const SCROLL_SPEEDS: [i64; 3] = [
    crate::shell::scrolltext::SPEED_SLOW,
    crate::shell::scrolltext::SPEED_NORMAL,
    crate::shell::scrolltext::SPEED_FAST,
];

fn scroll_refresh() {
    let (Some(sw), Some(pills)) = (SCROLL_SWITCH.get(), SCROLL_PILLS.get()) else { return };
    let on = crate::shell::scrolltext::auto_enabled();
    sw.set_state(LV_STATE_CHECKED, on);
    pills.hidden(false);
    let speed = crate::shell::scrolltext::speed_px_s();
    let mut best = 0usize;
    let mut best_gap = (speed - SCROLL_SPEEDS[0]).abs();
    for i in 1..SCROLL_SPEEDS.len() {
        let gap = (speed - SCROLL_SPEEDS[i]).abs();
        if gap < best_gap {
            best_gap = gap;
            best = i;
        }
    }
    for (i, p) in SCROLL_PILL.get().into_iter().enumerate() {
        settingsrow::pill_active(p, i == best);
    }
}

fn scroll_toggle_cb(e: Event) {
    cfg_set_bool("ui", "scroll_names", e.target().checked());
    crate::shell::scrolltext::settings_changed();
    scroll_refresh();
}

fn scroll_pick_cb(_: Event, v: i32) {
    if dragging() {
        return;
    }
    cfg_set_int("ui", "scroll_speed", v as i64);
    crate::shell::scrolltext::settings_changed();
    scroll_refresh();
}

fn build_library_page(cfg: &GuiConfig) {
    let (screen, container) = sub_page(&LIBRARY_SCREEN, cfg, "musicsettings_library", true);

    // Which tiles the Music page shows, and in what order.
    musictiles::init(cfg);
    link(container, "musicsettings_rearrange_main_page", musictiles::screen);

    // The album carousel. Off by default: it is a second way into the records,
    // not a replacement for the list, and its covers are decoded at a size the
    // lists never ask for.
    simple_toggle(container, "cover_flow", coverflow::enabled(), coverflow::set_enabled);
    option_note(container, "cover_flow_note");

    // On: an artist, a genre or a year is a list of its records. Off: a flat
    // list of its tracks.
    simple_toggle(container, "musicsettings_album_view", medialist::album_view(), medialist::set_album_view);
    option_note(container, "musicsettings_artist_opens_albums_note");

    // How an album's own page is laid out: the plain list, or the cover and
    // what the record is at the top with the tracks under it.
    simple_toggle(container, "musicsettings_album_head", medialist::album_head(), medialist::set_album_head);
    option_note(container, "musicsettings_album_head_note");

    // Who a row is by, under its title, on the lists picked here.
    let (_, sw, pills) = settingsrow::toggle_pills(
        container,
        "musicsettings_show_artist",
        Some(Box::new(|e: Event| {
            medialist::set_show_artist(e.target().checked(), medialist::artist_lists());
            artist_refresh();
        })),
    );
    ARTIST_SWITCH.set(Some(sw));
    ARTIST_PILLS.set(Some(pills));
    let names = ["music_all_tracks", "albums", "music_genres", "favourites", "playlists"];
    let mut ps = [None; 5];
    for i in 0..5 {
        ps[i] = Some(settingsrow::pill(pills, names[i], ARTIST_PILL_BITS[i], artist_pick_cb));
    }
    ARTIST_PILL.set(ps);
    option_note(container, "musicsettings_show_artist_note");
    artist_refresh();
    theme::register_refresh(artist_refresh);

    // Long names in lists scroll instead of ending in dots. The speed is also
    // used by the player and the other labels that scroll.
    let (_, sw, pills) = settingsrow::toggle_pills(
        container,
        "musicsettings_scroll_names",
        Some(Box::new(scroll_toggle_cb)),
    );
    SCROLL_SWITCH.set(Some(sw));
    SCROLL_PILLS.set(Some(pills));
    let mut ps = [None; 3];
    let names = ["musicsettings_scroll_slow", "musicsettings_scroll_normal", "musicsettings_scroll_fast"];
    for i in 0..3 {
        ps[i] = Some(settingsrow::pill(pills, names[i], SCROLL_SPEEDS[i] as i32, scroll_pick_cb));
    }
    SCROLL_PILL.set(ps);
    option_note(container, "musicsettings_scroll_names_note");
    scroll_refresh();
    theme::register_refresh(scroll_refresh);

    // A small mark under a track's title saying what the file is. It comes
    // from what the scan wrote down, so an older index wears no badges until
    // it is scanned again.
    simple_toggle(container, "audio_quality", medialist::quality_badges(), medialist::set_quality_badges);
    option_note(container, "musicsettings_shows_the_tracks_audio_quality_wi");

    // The library lists open on what is playing.
    simple_toggle(container, "musicsettings_go_to_current", medialist::go_to_current(), medialist::set_go_to_current);
    option_note(container, "musicsettings_go_to_current_note");

    // The bin among the selection's buttons, which deletes the chosen tracks
    // from the card. Off by default: the one button here that cannot be undone.
    simple_toggle(container, "musicsettings_allow_delete", medialist::allow_delete(), medialist::set_allow_delete);
    option_note(container, "musicsettings_allow_delete_note");

    switcher::attach_back_gesture(Some(screen));
}

// ---------------------------------------------------------------------------
// Now Playing: how the page of the playing track is arranged, the colour it
// wears, whose name it shows, and whether the player starts on it. Here and
// not under Appearance: it applies to the music on the card and nothing else.
// ---------------------------------------------------------------------------

static NOWPLAYING_SCREEN: Slot = Ui::new(None);
static LAYOUT_PILLS: Ui<[Option<Obj>; 3]> = Ui::new([None; 3]);
const LAYOUTS: [player::Layout; 3] =
    [player::Layout::Standard, player::Layout::Alternative, player::Layout::Studio];

fn layout_refresh() {
    let chosen = player::layout_get();
    for (i, p) in LAYOUT_PILLS.get().into_iter().enumerate() {
        settingsrow::pill_active(p, LAYOUTS[i] == chosen);
    }
}

/// The page owns the setting; this stores it and asks the page to decide
/// again.
fn layout_pick_cb(_: Event, i: i32) {
    if dragging() {
        return;
    }
    if let Some(l) = LAYOUTS.get(i as usize) {
        player::layout_set(*l);
    }
    layout_refresh();
}

fn set_nowplaying_at_boot(on: bool) {
    cfg_set_bool("music", "nowplaying_at_boot", on);
}

fn set_track_artist(on: bool) {
    metadata::set_track_artist(on);
    player::refresh_artist();
}

fn build_nowplaying_page(cfg: &GuiConfig) {
    let (screen, container) = sub_page(&NOWPLAYING_SCREEN, cfg, "musicsettings_now_playing", true);

    let (_, pills) = settingsrow::pills(container, "musicsettings_player_layout");
    let names = ["musicsettings_layout_standard", "musicsettings_layout_alternative", "musicsettings_layout_studio"];
    let mut ps = [None; 3];
    for i in 0..3 {
        ps[i] = Some(settingsrow::pill(pills, names[i], i as i32, layout_pick_cb));
    }
    LAYOUT_PILLS.set(ps);
    layout_refresh();
    theme::register_refresh(layout_refresh);
    // Said here rather than left to be discovered: the Waveform arrangement
    // is built out of a file on the card, so a radio station, a stream from a
    // phone and an audiobook all get the standard one whatever this says.
    option_note(container, "musicsettings_local_only_note");

    // The sleeve's colour as the accent of the other two arrangements too.
    simple_toggle(container, "musicsettings_cover_accent", player::cover_accent(), player::cover_accent_set);
    option_note(container, "musicsettings_cover_accent_note");

    // Whose name goes under the title: the album's artist, as the record is
    // filed, or the track's own. Off by default.
    simple_toggle(container, "musicsettings_track_artist", metadata::track_artist(), set_track_artist);
    option_note(container, "musicsettings_track_artist_note");

    // Whether a start with a remembered track lands on the now-playing page
    // rather than on the home screen. Read once, at startup.
    simple_toggle(
        container,
        "musicsettings_nowplaying_at_boot",
        cfg_bool("music", "nowplaying_at_boot", false),
        set_nowplaying_at_boot,
    );
    option_note(container, "musicsettings_nowplaying_at_boot_note");

    switcher::attach_back_gesture(Some(screen));
}

// ---------------------------------------------------------------------------
// Playback options: what playback does around a track rather than to it --
// which track comes next when the queue runs out, what survives the power
// switch. A page of its own: nothing here touches the sound.
// ---------------------------------------------------------------------------

static PLAYBACK_SCREEN: Slot = Ui::new(None);
static SLEEP_ROW: Ui<Duration> =
    Ui::new(Duration { card: None, toggle: None, wheels: None, hours: None, minutes: None });
static QUEUE_NEXT_PILL: Slot = Ui::new(None);
static QUEUE_END_PILL: Slot = Ui::new(None);

/// The sleep timer for music, which is the card, Tidal and Qobuz: one
/// transport, one timer.
fn sleep_refresh() {
    let d = SLEEP_ROW.get();
    settingsrow::duration_expanded(&d, sleeptimer::enabled(sleeptimer::Kind::Music));
    settingsrow::duration_repaint(&d);
}

/// The control centre switches the same timer from outside this page, so the
/// switch and the wheels are read again every time the page comes up.
fn playback_loaded() {
    settingsrow::duration_set_minutes(&SLEEP_ROW.get(), sleeptimer::minutes(sleeptimer::Kind::Music));
    sleep_refresh();
}

/// Where "add to queue" puts a track: right after the one playing, or at the
/// end. playlist keeps the setting; this page only shows it.
fn queue_add_refresh() {
    let at_end = playlist::enqueue_at_end();
    settingsrow::pill_active(QUEUE_NEXT_PILL.get(), !at_end);
    settingsrow::pill_active(QUEUE_END_PILL.get(), at_end);
}

fn queue_add_pick_cb(_: Event, at_end: i32) {
    if dragging() {
        return;
    }
    playlist::set_enqueue_at_end(at_end != 0);
    queue_add_refresh();
}

fn sleep_wheel_cb(_: Event) {
    sleeptimer::set_minutes(sleeptimer::Kind::Music, settingsrow::duration_minutes(&SLEEP_ROW.get()));
}

fn set_endless_shuffle(on: bool) {
    cfg_set_bool("player", "endless_shuffle", on);
}

fn set_remember_track(on: bool) {
    cfg_set_int("player", "remember_track", on as i64);
}

fn set_remember_volume(on: bool) {
    let mut c = config::main();
    c.set_int("player", "remember_volume", on as i64);
    drop(c);
    if on {
        // Every output's own level, each into its own slot: what is
        // remembered is where each socket was left, not the one number the
        // player happens to be at.
        alsa::volume_profile_persist_now();
    }
    config::main().save();
}

fn build_playback_page(cfg: &GuiConfig) {
    // No corner buttons on this page, so the heading can have the width the
    // default reserves for one.
    let (screen, container) = sub_page(&PLAYBACK_SCREEN, cfg, "musicsettings_playback_queue", true);

    // "Add to queue" in the library, the search and the browser: next, as it
    // always was, or at the end.
    let (_, pills) = settingsrow::pills(container, "add_to_queue");
    QUEUE_NEXT_PILL.set(Some(settingsrow::pill(pills, "queue_add_next", 0, queue_add_pick_cb)));
    QUEUE_END_PILL.set(Some(settingsrow::pill(pills, "queue_add_end", 1, queue_add_pick_cb)));
    queue_add_refresh();
    theme::register_refresh(queue_add_refresh);

    // Which of the two shuffles "Play in random order" starts. Off by
    // default: once through the list and stop.
    simple_toggle(container, "musicsettings_continuous_shuffle", endless_shuffle(), set_endless_shuffle);
    option_note(container, "musicsettings_shuffle_note");

    // The sleep timer, its two wheels revealed by the switch.
    let d = settingsrow::toggle_duration(
        container,
        "sleep_timer",
        Some(Box::new(|e: Event| {
            sleeptimer::set_enabled(sleeptimer::Kind::Music, e.target().checked());
            sleep_refresh();
        })),
        Some(sleep_wheel_cb),
    );
    SLEEP_ROW.set(d);
    settingsrow::duration_set_minutes(&d, sleeptimer::minutes(sleeptimer::Kind::Music));
    sleep_refresh();
    theme::register_refresh(sleep_refresh);
    screen.on(LV_EVENT_SCREEN_LOADED, |_| playback_loaded());
    // And again whenever the control centre switches something while the
    // page is the one under it.
    screen.on(LV_EVENT_REFRESH, |_| playback_loaded());

    // One record into the next, instead of the queue simply running out. The
    // next record is the next in the album list.
    simple_toggle(
        container,
        "musicsettings_play_albums_back_to_back",
        device_state::album_chaining(),
        device_state::set_album_chaining,
    );
    option_note(container, "musicsettings_album_chaining_note");

    // The same for a folder started from the browser.
    simple_toggle(
        container,
        "musicsettings_play_by_folder",
        device_state::folder_chaining(),
        device_state::set_folder_chaining,
    );
    option_note(container, "musicsettings_folder_chaining_note");

    // What survives the power switch: the loaded track and the volume level.
    simple_toggle(
        container,
        "musicsettings_remember_track",
        cfg_int("player", "remember_track", 0) != 0,
        set_remember_track,
    );
    simple_toggle(
        container,
        "musicsettings_remember_volume",
        cfg_int("player", "remember_volume", 0) != 0,
        set_remember_volume,
    );

    switcher::attach_back_gesture(Some(screen));
}

// ---------------------------------------------------------------------------
// Bit-perfect: the samples reach the DAC as the decoder made them, every
// effect passed over. The settings that touch the sound are switched off for
// as long as it is on, and put back as they were when it goes off; their rows
// and the control centre's buttons are greyed out meanwhile. What was on is
// written down in [bit_perfect_hold] the moment it comes on; `held` while the
// settings are switched off.
// ---------------------------------------------------------------------------

const BP_SECTION: &str = "bit_perfect_hold";

fn bp_saved(key: &str) -> bool {
    cfg_int(BP_SECTION, key, 0) != 0
}

/// Greyed out and deaf to touch, or back as it was.
fn bp_dim(obj: Option<Obj>, off: bool) {
    let Some(o) = obj else { return };
    o.set_state(LV_STATE_DISABLED, off);
    o.style_opa(if off { OPA_40 } else { OPA_COVER }, 0);
    // The default theme greys a disabled button over: the page rows would
    // turn a different grey from the cards beside them. The fade alone says it.
    unsafe { lv_obj_set_style_recolor_opa(o.raw(), OPA_TRANSP, LV_STATE_DISABLED) };
}

fn bp_disable(obj: Option<Obj>, off: bool) {
    if let Some(o) = obj {
        o.set_state(LV_STATE_DISABLED, off);
    }
}

fn bit_perfect_paint() {
    let on = audio::bit_perfect();
    for r in [&EQ_ROW, &PEQ_ROW, &MSEB_ROW, &SOUNDFIELD_ROW, &CROSSFEED_ROW, &BALANCE_ROW, &FADE_CARD, &RG_CARD, &MONO_ROW]
    {
        bp_dim(r.get(), on);
    }
    for s in [&FADE_SWITCH, &FADE_SLIDER, &RG_SWITCH, &MONO_SWITCH] {
        bp_disable(s.get(), on);
    }
}

/// Holds the settings off (`on`) or puts them back, when they are not already
/// that way.
fn bit_perfect_hold(on: bool) {
    if on == bp_saved("held") {
        return;
    }
    if on {
        // Written down before anything is switched off.
        let notes = [
            ("replaygain", replaygain::mode() as i64),
            ("eq", eq::enabled() as i64),
            ("peq", peq::enabled() as i64),
            ("mseb", mseb::enabled() as i64),
            ("soundfield", soundfield::enabled() as i64),
            ("crossfeed", crossfeed::enabled() as i64),
            ("balance", balance::enabled() as i64),
            ("mono", mono::enabled() as i64),
            ("fade", fade_enabled() as i64),
            ("held", 1),
        ];
        let mut c = config::main();
        for (k, v) in notes {
            c.set_int(BP_SECTION, k, v);
        }
        c.save();
    }

    replaygain::set_mode(if on { RgMode::Off } else { rg_mode_of(cfg_int(BP_SECTION, "replaygain", 0)) });
    rg_apply_to_loaded_track();
    rg_refresh();
    set_eq_enabled(!on && bp_saved("eq"));
    peq::set_enabled(!on && bp_saved("peq"));
    set_mseb_enabled(!on && bp_saved("mseb"));
    soundfield::set_enabled(!on && bp_saved("soundfield"));
    if SOUNDFIELD_SWITCH.get().is_some() {
        soundfield_refresh();
    }
    crossfeed::set_enabled(!on && bp_saved("crossfeed"));
    if CROSSFEED_SWITCH.get().is_some() {
        crossfeed_refresh();
    }
    balance::set_enabled(!on && bp_saved("balance"));
    if BALANCE_SWITCH.get().is_some() {
        balance_refresh();
    }
    mono::set_enabled(!on && bp_saved("mono"));
    checked(&MONO_SWITCH, mono::enabled());
    set_fade_enabled(!on && bp_saved("fade"));

    cfg_set_int(BP_SECTION, "held", on as i64);
    refresh_active_chevrons();
}

// ---------------------------------------------------------------------------
// The page
// ---------------------------------------------------------------------------

/// The page's screen, once built.
pub fn screen() -> Option<Obj> {
    screens::MUSICSETTINGS.get()
}

fn screen_loaded() {
    refresh_filter_checks();
    // Back from either page: the chevron follows what was left switched on.
    refresh_active_chevrons();
}

pub fn init(cfg: &GuiConfig) {
    // The MSEB sliders follow a preset or range change made on its page.
    crate::audio::msebsettings::set_reload_cb(refresh_mseb_sliders_values);
    let screen = screens::MUSICSETTINGS.get().unwrap_or_else(|| {
        let s = Obj::screen();
        screens::MUSICSETTINGS.set(Some(s));
        s
    });
    let container = settingsrow::page(screen, cfg, "music");

    // In groups: the library, what playback does around a track, the sound
    // from the engine's gains to the effects, the volume, and the DAC's own
    // switches at the end.
    settingsrow::heading(container, "musicsettings_section_library");
    artistexceptions::init(cfg);
    build_scan_page(cfg);
    link(container, "musicsettings_scan_options", || SCAN_SCREEN.get());

    build_library_page(cfg);
    link(container, "musicsettings_library", || LIBRARY_SCREEN.get());

    build_nowplaying_page(cfg);
    link(container, "musicsettings_now_playing", || NOWPLAYING_SCREEN.get());

    lastfmsettings::init(cfg);
    link(container, "lastfm", lastfmsettings::screen);

    settingsrow::heading(container, "musicsettings_section_playback");
    build_playback_page(cfg);
    link(container, "musicsettings_playback_queue", playback_screen);

    build_fade_page(cfg);
    FADE_ROW.set(Some(link(container, "musicsettings_crossfade_gapless", fade_screen)));

    settingsrow::heading(container, "musicsettings_section_sound");
    // First: while it is on, nothing under it acts on the sound.
    let bit_perfect_on = cfg_int("audio", "bit_perfect", 0) != 0;
    let (_, bp) = settingsrow::toggle(container, "musicsettings_bit_perfect", |e| {
        let on = e.target().checked();
        cfg_set_int("audio", "bit_perfect", on as i64);
        audio::set_bit_perfect(on);
        bit_perfect_hold(on);
        bit_perfect_paint();
    });
    bp.set_state(LV_STATE_CHECKED, bit_perfect_on);
    audio::set_bit_perfect(bit_perfect_on);

    // ReplayGain: off, per track, per album or per track when shuffled.
    let (card, sw, pills) = settingsrow::toggle_pills(
        container,
        "musicsettings_replay_gain",
        Some(Box::new(|e: Event| {
            // Switching it back on returns to whichever mode was last chosen,
            // rather than always to track gain.
            let on = e.target().checked();
            let last = cfg_int("audio", "replaygain_last", RgMode::Track as i64);
            replaygain::set_mode(if on { rg_mode_of(last) } else { RgMode::Off });
            rg_apply_to_loaded_track();
            rg_refresh();
        })),
    );
    RG_CARD.set(Some(card));
    RG_SWITCH.set(Some(sw));
    RG_PILLS.set(Some(pills));
    RG_TRACK_PILL.set(Some(settingsrow::pill(pills, "track", RgMode::Track as i32, rg_pick_cb)));
    RG_ALBUM_PILL.set(Some(settingsrow::pill(pills, "albums", RgMode::Album as i32, rg_pick_cb)));
    RG_SHUFFLED_PILL.set(Some(settingsrow::pill(
        pills,
        "track_when_shuffled",
        RgMode::TrackWhenShuffled as i32,
        rg_pick_cb,
    )));
    rg_refresh();

    crate::audio::eqpage::init(cfg);
    EQ_ROW.set(Some(link(container, "equaliser", eq_screen)));
    // PEQ right below: the same thing said more precisely.
    crate::audio::peqpage::init(cfg);
    PEQ_ROW.set(Some(link(container, "peq", peqpage_screen)));

    build_mseb_page(cfg);
    MSEB_ROW.set(Some(link(container, "mseb", mseb_screen)));

    settingsrow::heading(container, "musicsettings_section_effects");
    build_soundfield_page(cfg);
    SOUNDFIELD_ROW.set(Some(link(container, "musicsettings_soundfield", || SOUNDFIELD_SCREEN.get())));
    // Crossfeed next to soundfield: one widens the stereo image, the other
    // pulls it back inside the head.
    build_crossfeed_page(cfg);
    CROSSFEED_ROW.set(Some(link(container, "musicsettings_crossfeed", || CROSSFEED_SCREEN.get())));
    build_balance_page(cfg);
    BALANCE_ROW.set(Some(link(container, "musicsettings_balance_mono", || BALANCE_SCREEN.get())));

    settingsrow::heading(container, "musicsettings_section_volume");
    build_volume_limit_page(cfg);
    VLIMIT_ROW.set(Some(link(container, "musicsettings_volume_limit", || VLIMIT_SCREEN.get())));

    settingsrow::heading(container, "musicsettings_section_dac");
    // The gain step: off = low gain (the stock default), on = +6 dB.
    let (_, g) = settingsrow::toggle(container, "musicsettings_high_gain", |e| {
        let on = e.target().checked();
        cfg_set_int("audio", "high_gain", on as i64);
        alsa::set_high_gain(on);
    });
    g.set_state(LV_STATE_CHECKED, high_gain());
    GAIN_SWITCH.set(Some(g));

    build_filter_page(cfg);
    link(container, "musicsettings_filters", || DACFILTER_SCREEN.get());

    // Non-oversampling off and dynamic-range enhancement on by default, like
    // the stock player. The R1's CS43131 has no DRE: no row there.
    let (_, nos) = settingsrow::toggle(container, "musicsettings_nos", |e| {
        let on = e.target().checked();
        cfg_set_int("audio", "dac_nos", on as i64);
        alsa::set_dac_nos(on);
    });
    nos.set_state(LV_STATE_CHECKED, cfg_int("audio", "dac_nos", 0) != 0);
    if !alsa::board_is_cs43131() {
        let (_, dre) = settingsrow::toggle(container, "musicsettings_dac_dre", |e| {
            let on = e.target().checked();
            cfg_set_int("audio", "dac_dre", on as i64);
            alsa::set_dac_dre(on);
        });
        dre.set_state(LV_STATE_CHECKED, cfg_int("audio", "dac_dre", 1) != 0);
    }

    build_dsd_page(cfg);
    link(container, "musicsettings_dsd", || DSD_SCREEN.get());

    theme::register_refresh(rg_refresh);
    theme::register_refresh(dsd_gain_refresh);
    screen.on(LV_EVENT_SCREEN_LOADED, |_| rg_refresh());

    // What was chosen last time becomes effective at boot. The volume is
    // already written by now, so the gain is applied again to match.
    fade_apply_setting();
    alsa::set_dac_filter(cfg_int("audio", "dac_filter", 0) as i32);
    alsa::set_dac_dre(cfg_int("audio", "dac_dre", 1) != 0);
    alsa::set_dac_nos(cfg_int("audio", "dac_nos", 0) != 0);
    alsa::set_high_gain(high_gain());

    screen.on(LV_EVENT_SCREEN_LOADED, |_| screen_loaded());
    // The parametric equaliser's chevron, which no setter on this page
    // repaints, follows the control centre's button while the page is under it.
    screen.on(LV_EVENT_REFRESH, |_| screen_loaded());

    // The hold made to match the switch where the two disagree: a run cut
    // short between switching and writing it down.
    bit_perfect_hold(bit_perfect_on);
    bit_perfect_paint();
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::testutil::{with_lvgl, H, W};

    #[test]
    fn value_texts() {
        assert_eq!(hundredths_text(105), "1.05");
        assert_eq!(hundredths_text(0), "0.00");
        assert_eq!(hundredths_text(200), "2.00");
        assert!(balance_text(-15).ends_with(" 1.5 dB"));
        assert!(balance_text(20).ends_with(" 2.0 dB"));
        assert_eq!(rg_mode_of(3), RgMode::TrackWhenShuffled);
        assert_eq!(rg_mode_of(9), RgMode::Off);
    }

    #[test]
    fn the_last_artist_list_stays() {
        assert_eq!(artist_lists_after(MEDIALIST_ARTIST_TRACKS, MEDIALIST_ARTIST_TRACKS), None);
        assert_eq!(
            artist_lists_after(MEDIALIST_ARTIST_TRACKS, MEDIALIST_ARTIST_ALBUMS),
            Some(MEDIALIST_ARTIST_TRACKS | MEDIALIST_ARTIST_ALBUMS)
        );
    }

    /// Every page of this part builds and takes its SCREEN_LOADED.
    #[test]
    fn pages_build_and_load() {
        with_lvgl(|| {
            let cfg = GuiConfig { screen_width: W, screen_height: H, padding: 12, top_bar_height: 48, sd_root_path: "/tmp".into() };
            screens::create_all();
            super::super::settings::init(&cfg);
            super::super::appearance::init(&cfg);
            super::super::powersettings::init(&cfg);
            super::super::language::init(&cfg);
            super::super::ccsettings::init(&cfg);
            super::super::bootlogopage::init(&cfg);
            init(&cfg);
            let pages = [
                screen(),
                super::super::settings::screen(),
                super::super::appearance::screen(),
                super::super::powersettings::screen(),
                super::super::language::screen(),
                super::super::ccsettings::screen(),
                super::super::bootlogopage::screen(),
                musictiles::screen(),
                mseb_screen(),
                fade_screen(),
                playback_screen(),
                SCAN_SCREEN.get(),
                LIBRARY_SCREEN.get(),
                NOWPLAYING_SCREEN.get(),
                SOUNDFIELD_SCREEN.get(),
                CROSSFEED_SCREEN.get(),
                BALANCE_SCREEN.get(),
                VLIMIT_SCREEN.get(),
                DACFILTER_SCREEN.get(),
                DSD_SCREEN.get(),
            ];
            for p in pages {
                let p = p.expect("page built");
                p.send_event(LV_EVENT_SCREEN_LOADED, std::ptr::null_mut());
            }
            crate::lv::timer_handler();
            // The setters the control centre calls, with the pages built.
            set_fade_enabled(fade_enabled());
            set_mseb_enabled(mseb::enabled());
        });
    }
}
