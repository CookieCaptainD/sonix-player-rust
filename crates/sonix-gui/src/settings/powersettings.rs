//! Settings > Power (powersettings.c): how the device spends its battery --
//! standby, how full to charge, the LED, the key lock, and whether to switch
//! itself off when left alone.

use crate::lv::{self, font, sys::*, Obj, Timer, Ui, OPA_40, OPA_COVER, OPA_TRANSP};
use crate::screens;
use crate::shell::gui::GuiConfig;
use crate::shell::icons::ICON_CLOSE;
use super::autosleep;
use crate::shell::theme::{STYLE_CARD, STYLE_ICON, STYLE_SCREEN, STYLE_TEXT, STYLE_TEXT_DIM};
use crate::shell::keyboard::{self, Accept, Keyboard};
use crate::shell::{pagetimer, settingsrow, switcher};
use sonix_system::core::config;
use sonix_system::core::lang::tr;
use sonix_system::device::system::current::{self, Average, Source};
use sonix_system::device::system::set_key_lock;
use sonix_system::device::powerstats::{self, Bucket, Format};
use sonix_system::device::{axpcharge, led, power, saver};
use std::sync::Mutex;
use std::time::Instant;

/// How often the current readout is refreshed, only while the page is on
/// screen and the display lit: a couple of sysfs reads, nothing more.
const CURRENT_POLL_MS: u32 = 2000;

/// 80 to 100 in fives. Stopping short of full is what keeps a lithium cell
/// healthy if the device mostly lives on the charger.
const CHARGE_LIMIT_MIN: i32 = 80;
const CHARGE_LIMIT_STEP: i32 = 5;
const CHARGE_LIMIT_COUNT: i32 = 5;

const AUTO_OFF: [(i32, &str); 6] = [
    (15, "power_15_minutes"),
    (30, "power_30_minutes"),
    (60, "power_1_hour"),
    (120, "power_2_hours"),
    (180, "power_3_hours"),
    (360, "power_6_hours"),
];

/// How long standby waits after the last activity. Saved in seconds under
/// [power] standby_mem_seconds, which power reads at startup. Up to 12 hours:
/// in standby a headphone remote cannot wake the device, so a long pause made
/// with it needs the device awake to be resumed with it.
const STANDBY_MIN_MINUTES: i32 = 1;
const STANDBY_MAX_MINUTES: i32 = 720;
const STANDBY_DEFAULT_MINUTES: i32 = 1;

/// Preset standby waits on the slider (minutes); Custom allows any value 1-720.
const STANDBY_AFTER_MINUTES: &[i32] = &[
    1, 2, 3, 4, 5, 10, 15, 20, 25, 30, 45, 60, 75, 90, 105, 120, 180, 240, 360, 480, 720,
];

/// The standby card while standby is off: as low as a toggle with pills under
/// it when they are folded away, the switch and the card's padding and
/// nothing else.
const STANDBY_CLOSED_H: i32 = 76;

#[derive(Clone, Copy, Default)]
struct W {
    charge_value: Option<Obj>,
    auto_off_switch: Option<Obj>,
    auto_off_value: Option<Obj>,
    auto_off_card: Option<Obj>,
    led_on_switch: Option<Obj>,
    led_off_switch: Option<Obj>,
    led_off_card: Option<Obj>,
    key_lock_switch: Option<Obj>,
    standby_switch: Option<Obj>,
    standby_value: Option<Obj>,
    standby_card: Option<Obj>,
    standby_slider: Option<Obj>,
    /// The R1's two, instead of the slider.
    axp_limit_switch: Option<Obj>,
    axp_current_switch: Option<Obj>,
    current_value: Option<Obj>,
    current_note: Option<Obj>,
    saver_switch: Option<Obj>,
    stats_row: Option<Obj>,
    stats_value: Option<Obj>,
    stats_note: Option<Obj>,
}

/// The running average and when it was last fed.
static AVG: Mutex<(Average, Option<Instant>)> = Mutex::new((Average::NEW, None));

#[derive(Clone, Copy)]
struct StandbyInput {
    layer: Obj,
    field: Obj,
    keyboard: Keyboard,
}

static STANDBY_INPUT: Ui<Option<StandbyInput>> = Ui::new(None);

static W: Ui<W> = Ui::new(W {
    current_value: None,
    current_note: None,
    charge_value: None,
    auto_off_switch: None,
    auto_off_value: None,
    auto_off_card: None,
    led_on_switch: None,
    led_off_switch: None,
    led_off_card: None,
    key_lock_switch: None,
    standby_switch: None,
    standby_value: None,
    standby_card: None,
    standby_slider: None,
    axp_limit_switch: None,
    axp_current_switch: None,
    saver_switch: None,
    stats_row: None,
    stats_value: None,
    stats_note: None,
});

fn get_int(key: &str, fallback: i64) -> i64 {
    config::main().get_int("power", key, fallback)
}

fn get_bool(key: &str, fallback: bool) -> bool {
    config::main().get_bool("power", key, fallback)
}

fn set_int(key: &str, v: i64) {
    let mut c = config::main();
    c.set_int("power", key, v);
    c.save();
}

fn set_bool(key: &str, v: bool) {
    let mut c = config::main();
    c.set_bool("power", key, v);
    c.save();
}

// --- reading the saved values ---

fn charge_index_of(percent: i64) -> i32 {
    ((percent as i32 - CHARGE_LIMIT_MIN) / CHARGE_LIMIT_STEP).clamp(0, CHARGE_LIMIT_COUNT - 1)
}

fn charge_index() -> i32 {
    charge_index_of(get_int("charge_limit", 100))
}

fn auto_off_index_of(minutes: i64) -> usize {
    AUTO_OFF.iter().position(|a| a.0 as i64 == minutes).unwrap_or(1)
}

fn auto_off_index() -> usize {
    auto_off_index_of(get_int("auto_off_minutes", 30))
}

fn standby_minutes_clamped(minutes: i32) -> i32 {
    minutes.clamp(STANDBY_MIN_MINUTES, STANDBY_MAX_MINUTES)
}

fn standby_minutes() -> i32 {
    let seconds = get_int("standby_mem_seconds", (STANDBY_DEFAULT_MINUTES * 60) as i64) as i32;
    let minutes = ((seconds.max(0) + 30) / 60).max(1);
    standby_minutes_clamped(minutes)
}

/// A saved value that is not a preset lands on the nearest preset below it
/// (or the first), so the slider still points somewhere sensible.
fn standby_after_index_of_minutes(minutes: i32) -> usize {
    let mut best = 0usize;
    for (i, &m) in STANDBY_AFTER_MINUTES.iter().enumerate() {
        if m == minutes {
            return i;
        }
        if m < minutes {
            best = i;
        }
    }
    best
}

fn standby_after_index() -> usize {
    standby_after_index_of_minutes(standby_minutes())
}

// --- applying them ---

/// Pushes the saved values into the power manager. Called at startup so the
/// settings apply without the page having been opened.
pub fn apply() {
    if axpcharge::applies() {
        // The R1 has no percentage slider: a percentage limit saved on it
        // becomes the 80 % switch.
        if get_int("charge_limit", 100) < 100 {
            let mut c = config::main();
            c.set_int("power", "charge_limit", 100);
            c.set_bool("power", "charge_limit_80", true);
            c.save();
        }
        power::set_charge_limit(100);
        axpcharge::set(get_bool("charge_limit_80", false), get_bool("charge_500ma", false));
    } else {
        power::set_charge_limit(CHARGE_LIMIT_MIN + charge_index() * CHARGE_LIMIT_STEP);
    }

    power::set_auto_off(get_bool("auto_off", false), AUTO_OFF[auto_off_index()].0 as u32);

    // Suspend-to-RAM standby, on by default: saves battery by suspending the
    // player shortly after the screen goes off.
    power::set_standby_enabled(get_bool("standby_mem", true));
    power::set_standby_after((standby_minutes() * 60) as u32);

    // The LED master switch comes first: with it off there is nothing for the
    // standby option to turn off, and led keeps the charge indicator alive on
    // its own regardless.
    led::set_enabled(get_bool("led_on", true));
    led::set_idle_off(get_bool("led_off_standby", true));

    set_key_lock(get_bool("lock_keys_screen_off", false));

    saver::set_enabled(get_bool("saver", false));
}

fn checked(sw: Option<Obj>, on: bool) {
    if let Some(s) = sw {
        s.set_state(LV_STATE_CHECKED, on);
    }
}

fn standby_input_hide() {
    let Some(i) = STANDBY_INPUT.get() else { return };
    i.layer.add_flag(LV_OBJ_FLAG_HIDDEN);
    i.field.remove_state(LV_STATE_FOCUSED);
    keyboard::show_caret(i.field, false);
}

fn standby_input_accept() {
    let Some(i) = STANDBY_INPUT.get() else { return };
    let text = i.field.ta_get_text();
    let Ok(minutes) = text.trim().parse::<i32>() else { return };
    if !(STANDBY_MIN_MINUTES..=STANDBY_MAX_MINUTES).contains(&minutes) {
        return;
    }
    set_int("standby_mem_seconds", (minutes * 60) as i64);
    if let Some(slider) = W.get().standby_slider {
        slider.slider_value(standby_after_index_of_minutes(minutes) as i32, false);
    }
    changed();
    standby_input_hide();
}

fn standby_input_show() {
    let Some(i) = STANDBY_INPUT.get() else { return };
    i.field.ta_text(&standby_minutes().to_string());
    i.layer.remove_flag(LV_OBJ_FLAG_HIDDEN);
    i.layer.move_foreground();
    keyboard::set_field(i.keyboard, i.field);
    i.field.add_state(LV_STATE_FOCUSED);
    keyboard::show_caret(i.field, true);
}

fn refresh_labels() {
    let w = W.get();
    if let Some(v) = w.charge_value {
        v.text(&format!("{}%", CHARGE_LIMIT_MIN + charge_index() * CHARGE_LIMIT_STEP));
    }
    if w.axp_limit_switch.is_some() {
        checked(w.axp_limit_switch, get_bool("charge_limit_80", false));
        checked(w.axp_current_switch, get_bool("charge_500ma", false));
    }
    if let Some(v) = w.auto_off_value {
        v.text(&tr(AUTO_OFF[auto_off_index()].1));
    }

    // The LED master switch, and the standby option that hangs off it: with
    // the LED switched off entirely there is nothing left for the standby
    // option to do, so it greys out.
    let led_on = get_bool("led_on", true);
    checked(w.led_on_switch, led_on);
    checked(w.led_off_switch, get_bool("led_off_standby", true));
    if let Some(s) = w.led_off_switch {
        s.set_state(LV_STATE_DISABLED, !led_on);
    }
    if let Some(c) = w.led_off_card {
        c.style_opa(if led_on { OPA_COVER } else { OPA_40 }, 0);
    }

    checked(w.key_lock_switch, get_bool("lock_keys_screen_off", false));

    // The statistics belong to the power-saving mode: there only with it.
    let saving = get_bool("saver", false);
    checked(w.saver_switch, saving);
    for o in [w.stats_row, w.stats_note].into_iter().flatten() {
        if saving {
            o.remove_flag(LV_OBJ_FLAG_HIDDEN);
        } else {
            o.add_flag(LV_OBJ_FLAG_HIDDEN);
        }
    }

    // Standby and its wait, on one card like the automatic power-off below.
    let standby = get_bool("standby_mem", true);
    checked(w.standby_switch, standby);
    if let Some(v) = w.standby_value {
        v.text(&format!("{} min", standby_minutes()));
    }
    settingsrow::toggle_slider_expanded(w.standby_card, standby);
    if let (false, Some(c)) = (standby, w.standby_card) {
        c.height(STANDBY_CLOSED_H);
    }

    // One card: the slider is only on it while the toggle is on.
    let auto_off = get_bool("auto_off", false);
    checked(w.auto_off_switch, auto_off);
    settingsrow::toggle_slider_expanded(w.auto_off_card, auto_off);
}

fn changed() {
    apply();
    refresh_labels();
}

/// The value ("123 mA", charging marked) and the note under it.
/// `charging` for no reading: an estimate from the run time has none then.
fn current_texts(r: Option<current::Reading>, avg: Option<i32>, charging: bool) -> (String, String) {
    let Some(r) = r else {
        return if charging { (format!("– ({})", tr("power_current_charging")), String::new()) } else { ("–".into(), tr("power_current_none")) };
    };
    let value = if r.ma < 0 { format!("{} mA ({})", -r.ma, tr("power_current_charging")) } else { format!("{} mA", r.ma) };
    let mut note = avg.map_or_else(String::new, |a| format!("{} {} mA", tr("power_current_avg"), a.abs()));
    if r.source == Source::Estimate {
        note.push('\n');
        note.push_str(&tr("power_current_estimate"));
    }
    (value, note)
}

fn current_refresh() {
    // A lit page only: with the display off nobody reads it.
    if !power::screen_is_on() {
        return;
    }
    let r = current::read();
    let avg = r.map(|r| {
        let mut g = AVG.lock().unwrap_or_else(|e| e.into_inner());
        let now = Instant::now();
        let dt = g.1.map_or(0.0, |t| now.duration_since(t).as_secs_f32());
        g.1 = Some(now);
        g.0.add(r.ma, dt)
    });
    let (value, note) = current_texts(r, avg, sonix_system::device::system::read_battery_charging());
    let w = W.get();
    if let Some(v) = w.current_value {
        v.text(&value);
    }
    if let Some(n) = w.current_note {
        n.text(&note);
    }
    stats_refresh();
}

/// "Display off · playing CD · deep buffer"
fn situation_text(b: &Bucket) -> String {
    let s = b.situation;
    let mut parts = vec![tr(if s.screen { "power_sit_screen_on" } else { "power_sit_screen_off" })];
    if s.playing {
        let f = match s.format {
            Format::Cd => " CD",
            Format::HiRes => " Hi-Res",
            Format::Dsd => " DSD",
            Format::None => "",
        };
        parts.push(format!("{}{f}", tr("power_sit_playing")));
    } else {
        parts.push(tr("power_sit_idle"));
    }
    if s.deep {
        parts.push(tr("power_sit_deep"));
    }
    if s.wifi {
        parts.push(tr("power_sit_wifi"));
    }
    if s.bluetooth {
        parts.push("Bluetooth".into());
    }
    parts.join(" · ")
}

fn duration_text(seconds: u64) -> String {
    let m = seconds / 60;
    if m >= 60 {
        format!("{} h {} min", m / 60, m % 60)
    } else {
        format!("{m} min")
    }
}

/// The value (time covered) and one line per situation, highest mean first.
fn stats_texts(v: &[Bucket]) -> (String, String) {
    if v.is_empty() {
        return ("–".into(), tr("power_stats_note"));
    }
    let total: u64 = v.iter().map(|b| b.seconds).sum();
    let lines: Vec<String> = v
        .iter()
        .map(|b| format!("{}: Ø {} mA ({}–{}), {}", situation_text(b), b.mean_ma(), b.min_ma, b.max_ma, duration_text(b.seconds)))
        .collect();
    (duration_text(total), format!("{}\n{}", lines.join("\n"), tr("power_stats_note")))
}

fn stats_refresh() {
    if !saver::enabled() {
        return;
    }
    let (value, note) = stats_texts(&powerstats::snapshot());
    let w = W.get();
    if let Some(v) = w.stats_value {
        v.text(&value);
    }
    if let Some(n) = w.stats_note {
        n.text(&note);
    }
}

fn current_reset() {
    let mut g = AVG.lock().unwrap_or_else(|e| e.into_inner());
    g.0.reset();
    g.1 = None;
}

fn note(parent: Obj, text: &str) -> Obj {
    let n = Obj::label(parent);
    n.long_mode(LV_LABEL_LONG_MODE_WRAP);
    n.width(lv::pct(100));
    n.add_style(&STYLE_TEXT_DIM, 0);
    n.style_text_font(font::ui22(), 0);
    n.text(text);
    n
}

/// The page's screen, once built.
pub fn screen() -> Option<Obj> {
    screens::POWERSETTINGS.get()
}

pub fn init(cfg: &GuiConfig) {
    let screen = screens::POWERSETTINGS.get().unwrap_or_else(|| {
        let s = Obj::screen();
        screens::POWERSETTINGS.set(Some(s));
        s
    });
    let container = settingsrow::page(screen, cfg, "power");
    let mut w = W::default();

    // What the battery delivers right now, and its average: read only while
    // this page is on screen (pagetimer) and lit. A tap starts the average
    // over, for measuring one setting against another.
    let (_, value) = settingsrow::add(container, "power_current", true, |_| {
        current_reset();
        current_refresh();
    });
    w.current_value = value;
    w.current_note = Some(note(container, ""));

    // The power-saving mode, and the statistics it keeps (a tap clears them).
    let (_, s) = settingsrow::toggle(container, "power_saver", |e| {
        set_bool("saver", e.target().checked());
        changed();
        stats_refresh();
    });
    w.saver_switch = Some(s);
    note(container, &tr("power_saver_note"));
    let (row, value) = settingsrow::add(container, "power_stats", true, |_| {
        powerstats::reset();
        stats_refresh();
    });
    (w.stats_row, w.stats_value) = (Some(row), value);
    w.stats_note = Some(note(container, ""));

    // Suspend-to-RAM standby: suspends the player a while after the screen
    // goes off to save battery, and playback resumes on wake. On by default.
    // What it waits for is the screen going dark, and that timeout lives on
    // the Screen page, beside the brightness it belongs with; how long it then
    // waits is the slider on this card, there only while standby is on.
    let (card, sw, value, slider) = settingsrow::toggle_slider(
        container,
        "power_standby_mem",
        STANDBY_AFTER_MINUTES.len() as i32,
        |e| {
            set_bool("standby_mem", e.target().checked());
            changed();
        },
        |e| {
            let i = (e.target().get_slider_value().max(0) as usize).min(STANDBY_AFTER_MINUTES.len() - 1);
            set_int("standby_mem_seconds", (STANDBY_AFTER_MINUTES[i] * 60) as i64);
            changed();
        },
    );
    slider.slider_value(standby_after_index() as i32, false);
    // Tap the value to type any minute in 1-720 (custom standby time).
    value.clickable(true);
    value.on(LV_EVENT_CLICKED, |_| standby_input_show());
    (w.standby_card, w.standby_switch, w.standby_value, w.standby_slider) =
        (Some(card), Some(sw), Some(value), Some(slider));
    note(container, &tr("power_standby_mem_note"));

    // The R1 charges through its PMIC, which takes a lower target voltage and
    // a lower current rather than a percentage: two switches there, the
    // slider everywhere else.
    let pmic = axpcharge::applies();
    if pmic {
        let (_, s) = settingsrow::toggle(container, "power_charge_limit_80", |e| {
            set_bool("charge_limit_80", e.target().checked());
            changed();
        });
        w.axp_limit_switch = Some(s);
        note(container, &tr("power_charge_limit_80_note"));
        let (_, s) = settingsrow::toggle(container, "power_charge_500ma", |e| {
            set_bool("charge_500ma", e.target().checked());
            changed();
        });
        w.axp_current_switch = Some(s);
    } else {
        let (_, value, slider) = settingsrow::slider(container, "power_charge_limit", CHARGE_LIMIT_COUNT, |e| {
            let i = e.target().get_slider_value();
            set_int("charge_limit", (CHARGE_LIMIT_MIN + i * CHARGE_LIMIT_STEP) as i64);
            changed();
        });
        slider.slider_value(charge_index(), false);
        w.charge_value = Some(value);
    }

    // The LED master switch, and the standby option that depends on it.
    // The master switch: the charger still lights the LED regardless, so a
    // charge in progress is never invisible.
    let (_, s) = settingsrow::toggle(container, "power_led_on", |e| {
        set_bool("led_on", e.target().checked());
        changed();
    });
    w.led_on_switch = Some(s);
    let (card, s) = settingsrow::toggle(container, "power_led_off_in_standby", |e| {
        set_bool("led_off_standby", e.target().checked());
        changed();
    });
    (w.led_off_card, w.led_off_switch) = (Some(card), Some(s));
    // No "turn Wi-Fi off in standby" entry: parking the radio is automatic,
    // and power knows on its own when not to turn it off.

    // The lock gesture for the buttons on the case.
    let (_, s) = settingsrow::toggle(container, "power_lock_keys_screen_off", |e| {
        set_bool("lock_keys_screen_off", e.target().checked());
        changed();
    });
    w.key_lock_switch = Some(s);
    note(container, &tr("power_lock_keys_screen_off_note"));

    // Toggle and "after how long" on one card: the slider is only there while
    // the option is on.
    let (card, sw, value, slider) = settingsrow::toggle_slider(
        container,
        "power_auto_power_off",
        AUTO_OFF.len() as i32,
        |e| {
            set_bool("auto_off", e.target().checked());
            changed();
        },
        |e| {
            let i = (e.target().get_slider_value().max(0) as usize).min(AUTO_OFF.len() - 1);
            set_int("auto_off_minutes", AUTO_OFF[i].0 as i64);
            changed();
        },
    );
    slider.slider_value(auto_off_index() as i32, false);
    (w.auto_off_card, w.auto_off_switch, w.auto_off_value) = (Some(card), Some(sw), Some(value));

    // If the charger driver has no control node there is nothing to enforce
    // the limit with, and saying so is better than a setting that silently
    // does nothing.
    note(
        container,
        &tr(if pmic || power::charge_limit_supported() { "power_auto_off_note" } else { "power_charge_limit_unavailable" }),
    );

    // The night window that stops playback by itself: a page of its own.
    autosleep::init(cfg);
    settingsrow::add(container, "auto_sleep", false, |_| {
        if let Some(s) = autosleep::screen() {
            switcher::switch_screen(s);
        }
    });

    W.set(w);

    // Custom standby input overlay: tap the value to type minutes directly.
    let layer = Obj::new_obj(screen);
    layer.size(cfg.screen_width, cfg.screen_height);
    layer.align(LV_ALIGN_TOP_LEFT, 0, 0);
    layer.add_style(&STYLE_SCREEN, 0);
    layer.style_bg_opa(OPA_COVER, 0);
    layer.style_border_width(0, 0);
    layer.style_radius(0, 0);
    layer.style_pad_all(0, 0);
    layer.scrollable(false);
    layer.add_flag(LV_OBJ_FLAG_HIDDEN);

    let title = Obj::label(layer);
    title.text(&tr("power_standby_mem"));
    title.add_style(&STYLE_TEXT, 0);
    title.style_text_font(font::ui24(), 0);
    title.align(LV_ALIGN_TOP_LEFT, cfg.padding + 56 + 14, cfg.padding + cfg.top_bar_height + 10);

    let hint = Obj::label(layer);
    hint.text("1-720 min");
    hint.add_style(&STYLE_TEXT_DIM, 0);
    hint.style_text_font(font::ui22(), 0);
    hint.align(LV_ALIGN_TOP_LEFT, cfg.padding + 56 + 14, cfg.padding + cfg.top_bar_height + 42);

    let cancel = Obj::button(layer);
    cancel.size(56, 56);
    cancel.align(LV_ALIGN_TOP_RIGHT, -cfg.padding, cfg.padding + cfg.top_bar_height);
    cancel.style_bg_opa(OPA_TRANSP, 0);
    cancel.style_pad_all(0, 0);
    cancel.style_border_width(0, 0);
    cancel.style_shadow_width(0, 0);
    cancel.on(LV_EVENT_CLICKED, |_| standby_input_hide());
    let cancel_icon = Obj::image(cancel);
    cancel_icon.src(&ICON_CLOSE);
    cancel_icon.add_style(&STYLE_ICON, 0);
    cancel_icon.center();

    let field = Obj::textarea(layer);
    field.ta_one_line(true);
    field.ta_max_length(3);
    lv::with_cstr("0123456789", |s| unsafe {
        lv_textarea_set_accepted_chars(field.raw(), s);
    });
    field.ta_placeholder("1-720");
    field.size(cfg.screen_width - 2 * cfg.padding, 62);
    field.scrollbar_mode(LV_SCROLLBAR_MODE_OFF);
    field.align(LV_ALIGN_TOP_LEFT, cfg.padding, cfg.padding + cfg.top_bar_height + 92);
    field.add_style(&STYLE_CARD, 0);
    field.style_radius(12, 0);
    field.style_border_width(0, 0);
    field.style_shadow_width(0, 0);
    field.style_pad_all(14, 0);
    field.style_text_font(font::ui24(), 0);
    keyboard::style_caret(field);
    field.on(LV_EVENT_CLICKED, |_| {
        if let Some(i) = STANDBY_INPUT.get() {
            keyboard::set_field(i.keyboard, i.field);
            i.field.add_state(LV_STATE_FOCUSED);
            keyboard::show_caret(i.field, true);
        }
    });

    let kb = keyboard::create(
        layer,
        cfg.screen_width,
        316,
        field,
        Accept::Text("ok"),
        standby_input_accept,
    );
    STANDBY_INPUT.set(Some(StandbyInput { layer, field, keyboard: kb }));

    screen.on(LV_EVENT_SCREEN_LOAD_START, |_| standby_input_hide());
    screen.on(LV_EVENT_SCREEN_UNLOADED, |_| standby_input_hide());

    // Everything saved becomes effective now, at startup -- including the LED
    // standby option.
    apply();
    refresh_labels();

    let t = Timer::new(CURRENT_POLL_MS, |_| current_refresh());
    pagetimer::bind(t, screen, None);
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn saved_values_land_on_a_stop() {
        assert_eq!(charge_index_of(100), 4);
        assert_eq!(charge_index_of(80), 0);
        assert_eq!(charge_index_of(50), 0);
        assert_eq!(charge_index_of(87), 1);
        assert_eq!(auto_off_index_of(60), 2);
        assert_eq!(auto_off_index_of(7), 1);
        assert_eq!(standby_after_index_of_minutes(1), 0);
        assert_eq!(standby_after_index_of_minutes(3), 2);
        assert_eq!(standby_after_index_of_minutes(5), 4);
        // A custom value lands on the nearest preset below it.
        assert_eq!(standby_after_index_of_minutes(7), 4);
        assert_eq!(standby_after_index_of_minutes(59), 10);
        assert_eq!(standby_after_index_of_minutes(720), STANDBY_AFTER_MINUTES.len() - 1);
        assert_eq!(standby_after_index_of_minutes(999), STANDBY_AFTER_MINUTES.len() - 1);
        assert_eq!(standby_minutes_clamped(0), 1);
        assert_eq!(standby_minutes_clamped(721), 720);
    }

    #[test]
    fn current_readout() {
        use current::Reading;
        let (v, n) = current_texts(Some(Reading { ma: 123, source: Source::CurrentNow }), Some(118), false);
        assert_eq!(v, "123 mA");
        assert!(n.ends_with("118 mA"), "{n}");
        let (v, n) = current_texts(Some(Reading { ma: -450, source: Source::Estimate }), Some(-440), true);
        assert!(v.starts_with("450 mA ("), "{v}");
        assert!(n.contains("440 mA\n"), "{n}");
        assert_eq!(current_texts(None, None, false).0, "–");
        assert!(current_texts(None, None, true).0.starts_with("– ("));
    }

    #[test]
    fn stats_readout() {
        use powerstats::Situation;
        let b = Bucket {
            situation: Situation { screen: false, playing: true, format: Format::HiRes, wifi: false, bluetooth: false, deep: true },
            samples: 4,
            min_ma: 50,
            max_ma: 90,
            sum_ma: 280,
            seconds: 3900,
        };
        let (v, n) = stats_texts(&[b]);
        assert_eq!(v, "1 h 5 min");
        assert!(n.contains("Hi-Res"), "{n}");
        assert!(n.contains(": Ø 70 mA (50–90), 1 h 5 min"), "{n}");
        assert_eq!(stats_texts(&[]).0, "–");
        assert_eq!(duration_text(59), "0 min");
    }
}
