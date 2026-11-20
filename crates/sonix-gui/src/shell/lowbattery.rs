//! The low battery notice and the shutdown countdown (lowbattery.c).

use super::confirm;
use super::gui::{self, GuiConfig};
use super::icons::ICON_BATTERY_WARNING;
use crate::lv::{self, Timer, Ui};
use sonix_system::core::lang::trf;
use sonix_system::device::system::battery;
use sonix_system::device::{power, usb};
use sonix_system::log_info;

const CHECK_MS: u32 = 5000;
const WARN_PERCENT: i32 = 5;
/// The notice comes back only after a charge: the gauge reads the voltage,
/// which climbs a few points whenever the load drops.
const WARN_AGAIN_PERCENT: i32 = 10;
const OFF_PERCENT: i32 = 1;
/// Readings in a row at OFF_PERCENT or under before the countdown: the gauge
/// dips under a burst of load, and the first reading after a wake can be stale.
const OFF_READINGS: i32 = 3;
/// A cell above this is not empty whatever the gauge says: a failed gauge
/// reading 0 must not switch the player off at every boot.
const OFF_MAX_MV: i32 = 3600;
const COUNTDOWN_S: i32 = 10;
const COLOR_EMPTY: crate::lv::sys::lv_color_t = lv::rgb(224, 27, 36);

static CHECK: Ui<Option<Timer>> = Ui::new(None);
static COUNTDOWN: Ui<Option<Timer>> = Ui::new(None);
static LEFT: Ui<i32> = Ui::new(0);
static LOW_READINGS: Ui<i32> = Ui::new(0);
static WARNED: Ui<bool> = Ui::new(false);

/// Percent, or None when the gauge gives none.
fn level() -> Option<i32> {
    battery::sync_from_sysfs();
    let t = battery::percent_text();
    let digits: String = t.chars().take_while(|c| c.is_ascii_digit()).collect();
    digits.parse().ok()
}

fn on_battery() -> bool {
    !usb::vbus_present() && !battery::charging()
}

fn countdown_show() {
    let text = trf("battery_empty_countdown", &[&LEFT.get()]);
    gui::modal_show(Some(&ICON_BATTERY_WARNING), COLOR_EMPTY, Some("battery_empty_title"), Some(&text));
}

fn countdown_stop() {
    if let Some(t) = COUNTDOWN.replace(None) {
        t.delete();
    }
    gui::modal_hide();
}

fn countdown_tick(t: Timer) {
    if !on_battery() {
        log_info!("power: charger plugged in, low battery shutdown called off");
        countdown_stop();
        LOW_READINGS.set(0);
        return;
    }
    LEFT.set(LEFT.get() - 1);
    if LEFT.get() > 0 {
        countdown_show();
        return;
    }
    t.delete();
    COUNTDOWN.set(None);
    log_info!("power: battery empty, shutting down");
    power::shutdown();
}

fn countdown_start(mv: i32) {
    log_info!("power: battery at {OFF_PERCENT}% or under ({mv} mV), shutting down in {COUNTDOWN_S} s");
    LEFT.set(COUNTDOWN_S);
    confirm::close(); // the 5 % notice, if it is still up
    if !power::screen_is_on() {
        power::screen_on();
    }
    countdown_show();
    COUNTDOWN.set(Some(Timer::new(1000, countdown_tick)));
}

fn check(_: Timer) {
    if COUNTDOWN.get().is_some() {
        return;
    }
    let percent = level();
    if percent.is_some_and(|p| p >= WARN_AGAIN_PERCENT) {
        WARNED.set(false);
    }
    let Some(percent) = percent.filter(|_| on_battery()) else {
        LOW_READINGS.set(0);
        return;
    };
    if percent <= OFF_PERCENT {
        let mv = battery::millivolts();
        if mv >= OFF_MAX_MV {
            LOW_READINGS.set(0);
            return;
        }
        LOW_READINGS.set(LOW_READINGS.get() + 1);
        if LOW_READINGS.get() >= OFF_READINGS {
            LOW_READINGS.set(0);
            countdown_start(mv);
        }
        return;
    }
    LOW_READINGS.set(0);
    // Only in the band above the shutdown: switched on at 1 % it goes
    // straight to the countdown.
    if !WARNED.get() && percent <= WARN_PERCENT {
        WARNED.set(true);
        log_info!("power: battery at {percent}%");
        let message = trf("battery_low_message", &[&percent]);
        confirm::notice("battery_low_title", Some(&message));
    }
}

pub fn init(_cfg: &GuiConfig) {
    if CHECK.get().is_some() {
        return;
    }
    // Not on power's standby list: it keeps its period with the screen dark,
    // which is when a battery left playing runs out.
    CHECK.set(Some(Timer::new(CHECK_MS, check)));
}
