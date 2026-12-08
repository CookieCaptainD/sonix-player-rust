//! The Settings page (settings.c) and the three small pages only it opens:
//! Screen, Keys and Keyboard.

use super::{appearance, ccsettings, devoptions, kblayoutpage, language, powersettings, remap, syncsettings, systempage, timeset};
use crate::lv::{self, font, sys::*, Event, Obj, Ui, OPA_30, OPA_40, RADIUS_CIRCLE, SIZE_CONTENT};
use crate::nowplaying::player;
use crate::screens;
use crate::shell::gui::{self, GuiConfig};
use crate::shell::theme::{self, STYLE_CARD, STYLE_TEXT, STYLE_TEXT_DIM};
use crate::shell::{confirm, keyboard, settingsrow, switcher};
use sonix_system::audio::headset;
use sonix_system::core::config;
use sonix_system::core::lang::tr;
use sonix_system::device::system::{set_volume_step, VOLUME_STEP_MAX, VOLUME_STEP_MIN};
use sonix_system::device::{power, screenshot};

fn cfg_int(section: &str, key: &str, fallback: i64) -> i64 {
    config::main().get_int(section, key, fallback)
}

fn cfg_set_int(section: &str, key: &str, v: i64) {
    let mut c = config::main();
    c.set_int(section, key, v);
    c.save();
}

/// A row opening a page that may not exist yet (another part of the port).
fn link(parent: Obj, name: &str, target: fn() -> Option<Obj>) -> Obj {
    settingsrow::add(parent, name, false, move |_| {
        if let Some(s) = target() {
            switcher::switch_screen(s);
        }
    })
    .0
}

// ---------------------------------------------------------------------------
// What this page asks of the screensaver, the system page and the clock.
// ---------------------------------------------------------------------------

use crate::settings::screensaver::{self as saver, Source as SaverSource};

fn screensaver_enabled() -> bool {
    saver::get_enabled()
}

fn screensaver_set_enabled(on: bool) {
    saver::set_enabled(on);
}

fn screensaver_source() -> SaverSource {
    saver::source()
}

fn screensaver_set_source(s: SaverSource) {
    saver::set_source(s);
}

fn screensaver_has_images() -> bool {
    saver::has_images()
}

fn devoptions_unlocked() -> bool {
    crate::settings::systempage::devoptions_unlocked()
}

/// The clock is a panel on the top layer, not a page.
fn timeset_show() {
    timeset::show();
}

fn display_rotation_supported() -> bool {
    crate::shell::display::rotation_supported()
}

fn display_set_rotated(on: bool) {
    crate::shell::display::set_rotated(on);
}

// ---------------------------------------------------------------------------
// Screen: the panel brightness, a continuous slider written straight to the
// backlight, like the stock player's brightness bar. The chosen level is saved
// and handed to power on the next boot.
// ---------------------------------------------------------------------------

static SCREEN_SIZE: Ui<(i32, i32)> = Ui::new((480, 720));
static SCREENSETTINGS: Ui<Option<Obj>> = Ui::new(None);
static OTHERSETTINGS: Ui<Option<Obj>> = Ui::new(None);
static KEYBOARD: Ui<Option<Obj>> = Ui::new(None);
static BRIGHTNESS_SLIDER: Ui<Option<Obj>> = Ui::new(None);
static BRIGHTNESS_VALUE: Ui<Option<Obj>> = Ui::new(None);
static SCREENSAVER_SWITCH: Ui<Option<Obj>> = Ui::new(None);
static SCREENSAVER_PILLS: Ui<Option<Obj>> = Ui::new(None);
static SCREENSAVER_ALBUM_PILL: Ui<Option<Obj>> = Ui::new(None);
static SCREENSAVER_IMAGES_PILL: Ui<Option<Obj>> = Ui::new(None);
static SCREENSAVER_SHOW_DATE_ROW: Ui<Option<Obj>> = Ui::new(None);
static SCREENSAVER_SHOW_DATE_SWITCH: Ui<Option<Obj>> = Ui::new(None);

/// The two pills under the switch, and which of them is lit. Hidden with the
/// screensaver off: "album or pictures" and "show date" mean nothing when
/// there is no screensaver to show either.
fn screensaver_refresh() {
    let (Some(sw), Some(pills)) = (SCREENSAVER_SWITCH.get(), SCREENSAVER_PILLS.get()) else { return };
    let on = screensaver_enabled();
    sw.set_state(LV_STATE_CHECKED, on);
    pills.hidden(!on);
    if let Some(row) = SCREENSAVER_SHOW_DATE_ROW.get() {
        row.hidden(!on);
    }
    let source = screensaver_source();
    settingsrow::pill_active(SCREENSAVER_ALBUM_PILL.get(), source == SaverSource::Album);
    settingsrow::pill_active(SCREENSAVER_IMAGES_PILL.get(), source == SaverSource::Images);
    if let Some(sw) = SCREENSAVER_SHOW_DATE_SWITCH.get() {
        sw.set_state(LV_STATE_CHECKED, saver::get_show_date());
    }
}

fn screensaver_source_cb(_: Event, value: i32) {
    if player::sheet_drag_active() || switcher::back_drag_active() {
        return;
    }
    let chosen = if value == SaverSource::Images as i32 { SaverSource::Images } else { SaverSource::Album };
    // Pictures is refused rather than accepted-and-blank: the folder is judged
    // now, while the user is looking at the answer, instead of at a wake hours
    // later with nothing to show and no way to tell why.
    if chosen == SaverSource::Images && !screensaver_has_images() {
        confirm::notice("settings_no_pictures_to_show", Some("screensaver_empty_note"));
        screensaver_set_source(SaverSource::Album);
        screensaver_refresh();
        return;
    }
    screensaver_set_source(chosen);
    screensaver_refresh();
}

/// Blanking this panel powers its touch controller down with it, so the only
/// way back is the power key. Thirty seconds is the default; "never" is there
/// for anyone who would rather not be caught out by it. Written under [power],
/// where it has always lived: moving the key would lose everybody's choice.
const SCREEN_OFF: [(i32, &str); 6] = [
    (0, "power_never"),
    (15, "power_15_seconds"),
    (30, "power_30_seconds"),
    (60, "power_1_minute"),
    (120, "power_2_minutes"),
    (300, "power_5_minutes"),
];
const SCREEN_OFF_DEFAULT: i64 = 30;

fn screen_off_index_of(seconds: i64) -> usize {
    SCREEN_OFF.iter().position(|s| s.0 as i64 == seconds).unwrap_or(2) // the 30 second default
}

fn screen_off_index() -> usize {
    screen_off_index_of(cfg_int("power", "screen_off_seconds", SCREEN_OFF_DEFAULT))
}

/// Hands power the screen timeout as it was last left. Called once at
/// startup, after power is up; the Screen page calls it again whenever the
/// slider moves.
pub fn apply_screen_off() {
    let seconds = SCREEN_OFF[screen_off_index()].0;
    power::set_screen_off_timeout(seconds as u32 * 1000);
    power::set_screen_off_enabled(seconds > 0);
}

/// The dimmest backlight level on the slider: 0 would put the backlight out.
const BRIGHTNESS_FLOOR: i64 = 1;

fn brightness_percent(value: i64, max: i64) -> i64 {
    if max <= 0 {
        return 0;
    }
    (value * 100 + max / 2) / max
}

fn brightness_show_value(value: i64, max: i64) {
    if let Some(v) = BRIGHTNESS_VALUE.get() {
        v.text(&format!("{}%", brightness_percent(value, max)));
    }
}

/// The panel's real range is only known after power has started, which is
/// after the interface is built -- so the slider syncs itself every time the
/// page comes up.
fn screensettings_loaded() {
    let Some(s) = BRIGHTNESS_SLIDER.get() else { return };
    let mut max = power::max_brightness();
    if max <= 0 {
        max = 100;
    }
    s.slider_range(BRIGHTNESS_FLOOR as i32, max as i32);
    let mut value = power::brightness();
    if value < BRIGHTNESS_FLOOR {
        value = max;
    }
    s.slider_value(value as i32, false);
    brightness_show_value(value, max);
}

/// The slider's fill re-reads the palette after a theme/accent change.
fn refresh_brightness_slider() {
    let s = BRIGHTNESS_SLIDER.get();
    theme::apply_slider_knob(s);
    if let Some(s) = s {
        let t = theme::theme();
        s.style_bg_color(t.accent, LV_PART_INDICATOR);
        s.style_bg_color(t.text_secondary, LV_PART_MAIN);
    }
}

fn build_screen_page(cfg: &GuiConfig) {
    let screen = Obj::screen();
    SCREENSETTINGS.set(Some(screen));
    let container = settingsrow::page(screen, cfg, "settings_screen");

    // The brightness card: name up top, the current percent on the right, a
    // full-width slider underneath.
    let card = Obj::new_obj(container);
    card.width(lv::pct(100));
    card.height(140);
    card.add_style(&STYLE_CARD, 0);
    card.style_radius(12, 0);
    card.style_border_width(0, 0);
    card.style_shadow_width(0, 0);
    card.style_pad_hor(20, 0);
    card.style_pad_ver(14, 0);
    card.scrollable(false);

    let label = Obj::label(card);
    label.text(&tr("brightness"));
    label.add_style(&STYLE_TEXT, 0);
    label.style_text_font(font::ui24(), 0);
    label.align(LV_ALIGN_TOP_LEFT, 0, 0);

    let value = Obj::label(card);
    value.add_style(&STYLE_TEXT_DIM, 0);
    value.style_text_font(font::ui24(), 0);
    value.align(LV_ALIGN_TOP_RIGHT, 0, 0);
    value.text("");
    BRIGHTNESS_VALUE.set(Some(value));

    // The Adwaita slider: thin round trough, accent fill, white knob.
    let s = Obj::slider(card);
    s.width(lv::pct(100));
    s.height(10);
    s.align(LV_ALIGN_BOTTOM_MID, 0, -14);
    s.slider_range(BRIGHTNESS_FLOOR as i32, 100);
    let t = theme::theme();
    s.style_radius(RADIUS_CIRCLE, LV_PART_MAIN);
    s.style_bg_color(t.text_secondary, LV_PART_MAIN);
    s.style_bg_opa(OPA_40, LV_PART_MAIN);
    s.style_radius(RADIUS_CIRCLE, LV_PART_INDICATOR);
    s.style_bg_color(t.accent, LV_PART_INDICATOR);
    s.style_radius(RADIUS_CIRCLE, LV_PART_KNOB);
    s.style_bg_color(lv::WHITE, LV_PART_KNOB);
    theme::apply_slider_knob(Some(s));
    s.style_pad_all(8, LV_PART_KNOB);
    s.style_shadow_width(8, LV_PART_KNOB);
    s.style_shadow_opa(OPA_30, LV_PART_KNOB);
    s.style_shadow_color(lv::BLACK, LV_PART_KNOB);
    s.style_shadow_offset_y(1, LV_PART_KNOB);
    // A slim trough is a hard touch target; let the finger land anywhere in
    // the card's lower half.
    s.ext_click_area(24);
    // Live while dragging: the panel follows the finger.
    s.on(LV_EVENT_VALUE_CHANGED, move |_| {
        let v = s.get_slider_value() as i64;
        power::set_brightness(v);
        brightness_show_value(v, unsafe { lv_slider_get_max_value(s.raw()) } as i64);
    });
    // Persisted once, when the finger lifts -- not on every pixel of the drag.
    s.on(LV_EVENT_RELEASED, move |_| cfg_set_int("screen", "brightness", s.get_slider_value() as i64));
    BRIGHTNESS_SLIDER.set(Some(s));

    // How long the panel waits before it goes dark. Straight under the
    // brightness: both are about the panel.
    let (_, off_value, off_slider) =
        settingsrow::slider(container, "power_screen_off", SCREEN_OFF.len() as i32, |e| {
            let i = (e.target().get_slider_value().max(0) as usize).min(SCREEN_OFF.len() - 1);
            cfg_set_int("power", "screen_off_seconds", SCREEN_OFF[i].0 as i64);
            apply_screen_off();
            if let Some(v) = e.target().parent().and_then(|c| c.child(1)) {
                v.text(&tr(SCREEN_OFF[i].1));
            }
        });
    off_slider.slider_value(screen_off_index() as i32, false);
    off_value.text(&tr(SCREEN_OFF[screen_off_index()].1));

    // Double-tap to wake: the touch controller's gesture mode. Not on the R1,
    // whose touch controller sleeps with the panel.
    if power::double_tap_wake_supported() {
        let (_, sw) = settingsrow::toggle(container, "settings_double_tap_to_wake", |e| {
            let on = e.target().checked();
            cfg_set_int("screen", "double_tap_wake", on as i64);
            power::set_double_tap_wake(on);
        });
        sw.set_state(LV_STATE_CHECKED, cfg_int("screen", "double_tap_wake", 0) != 0);
    }

    // The screensaver: a picture, the track and the time over everything else
    // the moment the panel lights back up. The pills say where the picture
    // comes from -- the record being played, or the card's Screensaver folder.
    let (_, sw, pills) = settingsrow::toggle_pills(
        container,
        "screensaver",
        Some(Box::new(|e: Event| {
            // Just the setting: the screensaver belongs to the next wake, not
            // to the moment the switch is flipped.
            screensaver_set_enabled(e.target().checked());
            screensaver_refresh();
        })),
    );
    SCREENSAVER_SWITCH.set(Some(sw));
    SCREENSAVER_PILLS.set(Some(pills));
    SCREENSAVER_ALBUM_PILL.set(Some(settingsrow::pill(
        pills,
        "screensaver_source_album",
        SaverSource::Album as i32,
        screensaver_source_cb,
    )));
    SCREENSAVER_IMAGES_PILL.set(Some(settingsrow::pill(
        pills,
        "screensaver_source_images",
        SaverSource::Images as i32,
        screensaver_source_cb,
    )));

    let show_date_row = Obj::new_obj(card);
    show_date_row.size(lv::pct(100), SIZE_CONTENT);
    show_date_row.style_bg_opa(0, 0);
    show_date_row.style_border_width(0, 0);
    show_date_row.style_shadow_width(0, 0);
    show_date_row.style_pad_all(0, 0);
    show_date_row.scrollable(false);
    show_date_row.event_bubble(true);
    show_date_row.flex_flow(LV_FLEX_FLOW_ROW);
    show_date_row.flex_align(LV_FLEX_ALIGN_SPACE_BETWEEN, LV_FLEX_ALIGN_CENTER, LV_FLEX_ALIGN_CENTER);
    show_date_row.style_pad_gap(12, 0);

    let date_name = Obj::label(show_date_row);
    date_name.text(&tr("screensaver_show_date"));
    date_name.add_style(&STYLE_TEXT, 0);
    date_name.style_text_font(font::ui24(), 0);
    date_name.long_mode(LV_LABEL_LONG_MODE_WRAP);
    date_name.flex_grow(1);

    let show_date_sw = settingsrow::switch(
        show_date_row,
        Some(Box::new(|e: Event| {
            saver::set_show_date(e.target().checked());
        })),
    );
    show_date_sw.set_state(LV_STATE_CHECKED, saver::get_show_date());
    SCREENSAVER_SHOW_DATE_ROW.set(Some(show_date_row));
    SCREENSAVER_SHOW_DATE_SWITCH.set(Some(show_date_sw));

    screensaver_refresh();

    // Upside down, for holding the player the other way up. The skip keys do
    // not turn: the button remap page is where they are swapped.
    let (_, rot) = settingsrow::toggle(container, "settings_rotate_screen", |e| {
        let on = e.target().checked();
        display_set_rotated(on);
        cfg_set_int("screen", "rotate_180", on as i64);
        if on && !display_rotation_supported() {
            gui::notify_popup("settings_rotation_unavailable");
        }
    });
    rot.set_state(LV_STATE_CHECKED, cfg_int("screen", "rotate_180", 0) != 0);

    screen.on(LV_EVENT_SCREEN_LOADED, |_| screensettings_loaded());
    switcher::attach_back_gesture(Some(screen));
    theme::register_refresh(refresh_brightness_slider);
    // The pills carry hand-set colours, so a theme change has to repaint them.
    theme::register_refresh(screensaver_refresh);
}

// The developer options row appears and disappears: always in the list, but
// only visible once unlocked.
static DEVOPTIONS_ROW: Ui<Option<Obj>> = Ui::new(None);

/// Shows or hides the developer options entry according to whether it has
/// been unlocked. The page is built once at startup, so it has to be told when
/// the five taps on the build number unlock it.
pub fn refresh_devoptions() {
    if let Some(r) = DEVOPTIONS_ROW.get() {
        r.hidden(!devoptions_unlocked());
    }
}

// ---------------------------------------------------------------------------
// Keys and Keyboard: the in-line remote, the remapping of the side buttons,
// the volume steps and the keyboard -- touched rarely enough not to earn rows
// on the main settings page.
// ---------------------------------------------------------------------------

/// QWERTY and T9: the setting applies to every keyboard in the player.
static KBTYPE: Ui<[Option<Obj>; 2]> = Ui::new([None; 2]);

fn refresh_kbtype_buttons() {
    let active = (cfg_int("other", "keyboard_t9", 0) != 0) as usize;
    let t = theme::theme();
    for (i, b) in KBTYPE.get().into_iter().enumerate() {
        let Some(b) = b else { continue };
        let on = i == active;
        b.style_bg_color(if on { t.accent } else { t.surface_pressed }, 0);
        if let Some(l) = b.child(0) {
            l.style_text_color(if on { lv::WHITE } else { t.text_primary }, 0);
        }
    }
}

fn make_kbtype_pill(parent: Obj, text: &str, t9: i64) -> Obj {
    let b = Obj::button(parent);
    b.size(SIZE_CONTENT, 64);
    b.style_pad_hor(22, 0);
    b.style_radius(RADIUS_CIRCLE, 0); // the Adwaita pill
    b.style_shadow_width(0, 0);
    b.style_border_width(0, 0);
    b.on(LV_EVENT_CLICKED, move |_| {
        cfg_set_int("other", "keyboard_t9", t9);
        keyboard::refresh_type();
        refresh_kbtype_buttons();
    });
    let l = Obj::label(b);
    l.text(text);
    l.style_text_font(font::ui22(), 0);
    l.center();
    b
}

/// Volume steps: how far one press of a volume key moves the volume.
fn volume_step_setting() -> i32 {
    (cfg_int("other", "volume_step", VOLUME_STEP_MIN as i64) as i32).clamp(VOLUME_STEP_MIN, VOLUME_STEP_MAX)
}

/// Screenshots: the option carries the key combination as a fixed subtitle.
/// Without it the switch would enable something without saying how to use it.
fn build_screenshot_card(container: Obj) {
    let (card, sw) = settingsrow::toggle(container, "devoptions_enable_screenshots", |e| {
        screenshot::set_enabled(e.target().checked());
    });
    let name = card.child(0);
    let hint = Obj::label(card);
    hint.text(&tr("devoptions_screenshot_keys"));
    hint.width(lv::pct(100));
    if let Some(n) = name {
        hint.style_pad_right(unsafe { lv_obj_get_style_pad_right(n.raw(), LV_PART_MAIN) }, 0);
    }
    hint.add_style(&STYLE_TEXT_DIM, 0);
    hint.style_text_font(font::ui18(), 0);

    // Name on top, keys at the bottom, in a column the card grows around: the
    // keys take two lines in a long language or with large text, and a row of
    // fixed height would draw them over the name. The row's own height stays
    // the least it is, and the switch keeps to the middle of it.
    let row_height = card.get_style_height(LV_PART_MAIN);
    card.height(SIZE_CONTENT);
    card.style_min_height(row_height, 0);
    card.flex_flow(LV_FLEX_FLOW_COLUMN);
    card.flex_align(LV_FLEX_ALIGN_SPACE_BETWEEN, LV_FLEX_ALIGN_START, LV_FLEX_ALIGN_START);
    card.style_pad_row(2, 0);
    sw.ignore_layout(true);
    sw.set_state(LV_STATE_CHECKED, screenshot::enabled());
}

fn build_other_page(cfg: &GuiConfig) {
    let screen = Obj::screen();
    OTHERSETTINGS.set(Some(screen));
    let container = settingsrow::page(screen, cfg, "settings_keys");

    // In-line remote keys on the headphone cable: play/pause and the skips.
    let (_, hs) = settingsrow::toggle(container, "settings_in_line_remote", |e| {
        headset::set_controls_enabled(e.target().checked());
    });
    hs.set_state(LV_STATE_CHECKED, headset::controls_enabled());

    link(container, "remap_buttons", remap::screen);

    let (_, value, slider) = settingsrow::slider(
        container,
        "settings_volume_steps",
        VOLUME_STEP_MAX - VOLUME_STEP_MIN + 1,
        |e| {
            let step = VOLUME_STEP_MIN + e.target().get_slider_value();
            if step == volume_step_setting() {
                return;
            }
            cfg_set_int("other", "volume_step", step as i64);
            set_volume_step(step);
            if let Some(v) = e.target().parent().and_then(|c| c.child(1)) {
                v.text(&step.to_string());
            }
        },
    );
    let step = volume_step_setting();
    slider.slider_value(step - VOLUME_STEP_MIN, false);
    value.text(&step.to_string());
    set_volume_step(step);

    build_screenshot_card(container);
    switcher::attach_back_gesture(Some(screen));
}

fn build_keyboard_page(cfg: &GuiConfig) {
    let screen = Obj::screen();
    KEYBOARD.set(Some(screen));
    let container = settingsrow::page(screen, cfg, "settings_keyboard");

    // Which alphabets the keyboard can be laid out in, above the shape of the
    // keys: the letters matter more than how they are arranged.
    link(container, "keyboard_layout", kblayoutpage::screen);

    // Keyboard type: the two pills on a card, like the MSEB radius control.
    let card = Obj::new_obj(container);
    card.width(lv::pct(100));
    card.height(SIZE_CONTENT);
    card.add_style(&STYLE_CARD, 0);
    card.style_radius(12, 0);
    card.style_border_width(0, 0);
    card.style_shadow_width(0, 0);
    card.style_pad_all(16, 0);
    card.style_pad_row(12, 0);
    card.scrollable(false);
    card.flex_flow(LV_FLEX_FLOW_COLUMN);
    card.flex_align(LV_FLEX_ALIGN_START, LV_FLEX_ALIGN_START, LV_FLEX_ALIGN_START);

    let title = Obj::label(card);
    title.text(&tr("settings_keyboard_type"));
    title.add_style(&STYLE_TEXT, 0);
    title.style_text_font(font::ui24(), 0);

    let pills = Obj::new_obj(card);
    pills.width(lv::pct(100));
    pills.height(SIZE_CONTENT);
    pills.style_bg_opa(0, 0);
    pills.style_border_width(0, 0);
    pills.style_pad_all(0, 0);
    pills.style_pad_column(8, 0);
    pills.scrollable(false);
    pills.flex_flow(LV_FLEX_FLOW_ROW);
    pills.flex_align(LV_FLEX_ALIGN_START, LV_FLEX_ALIGN_CENTER, LV_FLEX_ALIGN_CENTER);

    KBTYPE.set([Some(make_kbtype_pill(pills, "QWERTY", 0)), Some(make_kbtype_pill(pills, "T9", 1))]);
    refresh_kbtype_buttons();
    theme::register_refresh(refresh_kbtype_buttons);
    switcher::attach_back_gesture(Some(screen));
}

/// The page's screen, once built.
pub fn screen() -> Option<Obj> {
    screens::SETTINGS.get()
}

pub fn init(cfg: &GuiConfig) {
    SCREEN_SIZE.set((cfg.screen_width, cfg.screen_height));
    let screen = screens::SETTINGS.get().unwrap_or_else(|| {
        let s = Obj::screen();
        screens::SETTINGS.set(Some(s));
        s
    });
    let container = settingsrow::page(screen, cfg, "settings");

    build_screen_page(cfg);
    build_other_page(cfg);
    build_keyboard_page(cfg);

    // In groups, like Music: how it looks, how it is driven, the device.
    settingsrow::heading(container, "settings_section_personal");
    link(container, "appearance", appearance::screen);
    link(container, "settings_screen", || SCREENSETTINGS.get());
    language::bind_menu_row(Some(link(container, "language", language::screen)));

    settingsrow::heading(container, "settings_section_controls");
    link(container, "settings_keys", || OTHERSETTINGS.get());
    link(container, "control_centre", ccsettings::screen);
    link(container, "settings_keyboard", || KEYBOARD.get());

    settingsrow::heading(container, "settings_section_device");
    settingsrow::add(container, "date_and_time", false, |_| timeset_show());
    link(container, "power", powersettings::screen);
    // The simple-media-proxy client: a page of its own.
    syncsettings::init(cfg);
    link(container, "sync_title", syncsettings::screen);
    link(container, "system", systempage::screen);
    // Hidden until the build number in System > Info is tapped five times.
    // Built regardless, so unlocking is a visibility change rather than a
    // rebuild of the page.
    DEVOPTIONS_ROW.set(Some(link(container, "developer_options", devoptions::screen)));
    refresh_devoptions();
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn screen_off_and_brightness() {
        assert_eq!(screen_off_index_of(0), 0);
        assert_eq!(screen_off_index_of(300), 5);
        assert_eq!(screen_off_index_of(42), 2);
        assert_eq!(brightness_percent(255, 255), 100);
        assert_eq!(brightness_percent(1, 255), 0);
        assert_eq!(brightness_percent(128, 255), 50);
    }
}
