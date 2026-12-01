//! Settings > Power (powersettings.c): how the device spends its battery --
//! standby, how full to charge, the LED, the key lock, and whether to switch
//! itself off when left alone.

use crate::lv::{self, font, sys::*, Obj, Ui, OPA_40, OPA_COVER};
use crate::screens;
use crate::shell::gui::GuiConfig;
use crate::shell::settingsrow;
use crate::shell::theme::STYLE_TEXT_DIM;
use sonix_system::core::config;
use sonix_system::core::lang::tr;
use sonix_system::device::system::set_key_lock;
use sonix_system::audio::headset;
use sonix_system::device::{axpcharge, led, power};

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

/// How long the screen stays dark before standby. Saved in seconds under
/// [power] standby_mem_seconds, which power reads at startup.
const STANDBY_AFTER: [(i32, &str); 4] =
    [(60, "power_1_minute"), (180, "power_3_minutes"), (300, "power_5_minutes"), (600, "power_10_minutes")];

/// How long standby waits with headphones and their cable remote plugged in,
/// so a pause made on the remote can be resumed on it ([power]
/// headset_grace_minutes; headset_grace switches it off).
const HEADSET_GRACE: [(i32, &str); 4] =
    [(5, "power_5_minutes"), (15, "power_15_minutes"), (30, "power_30_minutes"), (60, "power_1_hour")];
const HEADSET_GRACE_DEFAULT_MINUTES: i64 = 30;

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
    grace_switch: Option<Obj>,
    grace_value: Option<Obj>,
    grace_card: Option<Obj>,
    /// The R1's two, instead of the slider.
    axp_limit_switch: Option<Obj>,
    axp_current_switch: Option<Obj>,
}

static W: Ui<W> = Ui::new(W {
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
    grace_switch: None,
    grace_value: None,
    grace_card: None,
    axp_limit_switch: None,
    axp_current_switch: None,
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

/// A wait saved by hand that is not one of the four lands on the next one up,
/// or on the longest.
fn standby_after_index_of(seconds: i64) -> usize {
    STANDBY_AFTER.iter().position(|s| seconds <= s.0 as i64).unwrap_or(STANDBY_AFTER.len() - 1)
}

fn standby_after_index() -> usize {
    standby_after_index_of(get_int("standby_mem_seconds", STANDBY_AFTER[0].0 as i64))
}

/// Like the standby wait: a value saved by hand lands on the next stop up.
fn headset_grace_index_of(minutes: i64) -> usize {
    HEADSET_GRACE.iter().position(|g| minutes <= g.0 as i64).unwrap_or(HEADSET_GRACE.len() - 1)
}

fn headset_grace_index() -> usize {
    headset_grace_index_of(get_int("headset_grace_minutes", HEADSET_GRACE_DEFAULT_MINUTES))
}

/// The minutes power is given: 0 while the option is off.
fn headset_grace_minutes() -> u32 {
    if get_bool("headset_grace", true) {
        HEADSET_GRACE[headset_grace_index()].0 as u32
    } else {
        0
    }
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
    power::set_standby_after(STANDBY_AFTER[standby_after_index()].0 as u32);
    power::set_headset_standby_grace(headset_grace_minutes());

    // The LED master switch comes first: with it off there is nothing for the
    // standby option to turn off, and led keeps the charge indicator alive on
    // its own regardless.
    led::set_enabled(get_bool("led_on", true));
    led::set_idle_off(get_bool("led_off_standby", true));

    set_key_lock(get_bool("lock_keys_screen_off", false));
}

fn checked(sw: Option<Obj>, on: bool) {
    if let Some(s) = sw {
        s.set_state(LV_STATE_CHECKED, on);
    }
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

    // Standby and its wait, on one card like the automatic power-off below.
    let standby = get_bool("standby_mem", true);
    checked(w.standby_switch, standby);
    if let Some(v) = w.standby_value {
        v.text(&tr(STANDBY_AFTER[standby_after_index()].1));
    }
    settingsrow::toggle_slider_expanded(w.standby_card, standby);
    if let (false, Some(c)) = (standby, w.standby_card) {
        c.height(STANDBY_CLOSED_H);
    }

    // The headset grace: only means something while standby is on.
    let grace = get_bool("headset_grace", true);
    checked(w.grace_switch, grace);
    if let Some(v) = w.grace_value {
        v.text(&tr(HEADSET_GRACE[headset_grace_index()].1));
    }
    settingsrow::toggle_slider_expanded(w.grace_card, grace);
    if let Some(c) = w.grace_card {
        if !grace {
            c.height(STANDBY_CLOSED_H);
        }
        c.style_opa(if standby { OPA_COVER } else { OPA_40 }, 0);
    }
    if let Some(s) = w.grace_switch {
        s.set_state(LV_STATE_DISABLED, !standby);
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

    // Suspend-to-RAM standby: suspends the player a while after the screen
    // goes off to save battery, and playback resumes on wake. On by default.
    // What it waits for is the screen going dark, and that timeout lives on
    // the Screen page, beside the brightness it belongs with; how long it then
    // waits is the slider on this card, there only while standby is on.
    let (card, sw, value, slider) = settingsrow::toggle_slider(
        container,
        "power_standby_mem",
        STANDBY_AFTER.len() as i32,
        |e| {
            set_bool("standby_mem", e.target().checked());
            changed();
        },
        |e| {
            let i = (e.target().get_slider_value().max(0) as usize).min(STANDBY_AFTER.len() - 1);
            set_int("standby_mem_seconds", STANDBY_AFTER[i].0 as i64);
            changed();
        },
    );
    slider.slider_value(standby_after_index() as i32, false);
    (w.standby_card, w.standby_switch, w.standby_value) = (Some(card), Some(sw), Some(value));
    note(container, &tr("power_standby_mem_note"));

    // Standby held back while the headphones' cable remote could resume what
    // it paused: in standby its buttons cannot wake the device. Only where
    // the remote's module exists.
    if headset::supported() {
        let (card, sw, value, slider) = settingsrow::toggle_slider(
            container,
            "power_headset_grace",
            HEADSET_GRACE.len() as i32,
            |e| {
                set_bool("headset_grace", e.target().checked());
                changed();
            },
            |e| {
                let i = (e.target().get_slider_value().max(0) as usize).min(HEADSET_GRACE.len() - 1);
                set_int("headset_grace_minutes", HEADSET_GRACE[i].0 as i64);
                changed();
            },
        );
        slider.slider_value(headset_grace_index() as i32, false);
        (w.grace_card, w.grace_switch, w.grace_value) = (Some(card), Some(sw), Some(value));
        note(container, &tr("power_headset_grace_note"));
    }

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

    W.set(w);
    // Everything saved becomes effective now, at startup -- including the LED
    // standby option.
    apply();
    refresh_labels();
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
        assert_eq!(standby_after_index_of(60), 0);
        assert_eq!(standby_after_index_of(200), 2);
        assert_eq!(standby_after_index_of(9999), 3);
        assert_eq!(headset_grace_index_of(30), 2);
        assert_eq!(headset_grace_index_of(10), 1);
        assert_eq!(headset_grace_index_of(1), 0);
        assert_eq!(headset_grace_index_of(500), 3);
    }
}
