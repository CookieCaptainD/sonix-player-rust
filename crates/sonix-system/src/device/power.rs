//! `src/system/device/power.c`: screen, idle, radios, standby, charge limit
//! and shutdown, mirroring the stock firmware's idle behaviour.
//!
//! - A short press of the power key toggles the screen; music keeps playing.
//! - After the idle timeout the screen goes dark on its own.
//! - A minute after the screen goes dark, a radio nobody uses goes off.
//! - Suspend-to-RAM after a real, awaited stop of the audio pipeline
//!   ([power] standby_mem, standby_mem_seconds).
//!
//! The state machine is [`tick`], run every [`TICK_MS`] on the UI thread by
//! the GUI (an lv_timer in C). What touches LVGL -- input devices, refresh
//! and animation timers, the wake repaint -- goes through [`Ui`], which the
//! GUI fills in.

use crate::audio::player;
use crate::bluetooth::{bluetooth, btreceiver};
use crate::core::config;
use crate::device::{adb, axpcharge, chargescreen, clock, led, ota, sysinfo, usb};
use crate::net::{wifi, wifitransfer};
use crate::remote::{airplay, dlna, sonixlink};
use crate::streaming::{podcastcache, podcastdl, qobuzcache, radio, tidalcache};
use std::sync::atomic::{AtomicBool, AtomicU32, Ordering::*};
use std::sync::{Mutex, MutexGuard, OnceLock};
use std::time::{Duration, Instant};

/// How often the GUI is to run [`tick`].
pub const TICK_MS: u32 = 250;
/// ...and with the panel dark: nothing it does there needs a quarter second
/// (the power key is posted straight to the UI thread, the timeouts it
/// watches are a minute and up), and every pass is a wake-up of the CPU.
pub const TICK_DARK_MS: u32 = 1000;

/// The period [`tick`] runs at right now.
fn tick_period(screen_on: bool) -> u32 {
    if screen_on {
        TICK_MS
    } else {
        TICK_DARK_MS
    }
}
/// The dimmest slider level; off is the blank node's job.
const BRIGHTNESS_MIN: i64 = 1;
const BRIGHTNESS_MAX_DEFAULT: i64 = 100;
const FB_BLANK_UNBLANK: i64 = 0;
const FB_BLANK_POWERDOWN: i64 = 4;
/// Never adopt a leftover dim level as "on".
const BRIGHTNESS_ON_FLOOR: i64 = 20;
/// The unblank re-inits the panel: a brightness write mid-way is swallowed.
const SCREEN_ON_SETTLE_US: u64 = 60000;
const FADE_STEP: i64 = 6;
const FADE_STEP_DELAY_US: u64 = 12000;
const WAKE_FADE_STEPS: i64 = 4;
const WAKE_FADE_STEP_DELAY_US: u64 = 8000;
const HEADSET_SETTLE_MS: u32 = 1500;
const RADIO_PARK_AFTER_MS_DEFAULT: u32 = 60 * 1000;
const STANDBY_MEM_MIN_SECONDS: u32 = 15;
const RTC_WAKEALARM_PATH: &str = "/sys/class/rtc/rtc0/wakealarm";
const BATTERY_CHECK_LOW_S: i64 = 20 * 60;
const BATTERY_CHECK_MID_S: i64 = 60 * 60;
const BATTERY_CHECK_HIGH_S: i64 = 4 * 60 * 60;
const BATTERY_CHECK_AWAKE_MS: u32 = 40000;
/// How long to stay awake after a cable check that found nothing.
const USB_WAKE_AWAKE_MS: u32 = 6000;
/// Clears CHG_CONFIG in the MP2731's REG04h: stops what goes into the cell
/// and leaves the input path carrying the system.
const STEP_CHARGING_NODE: &str = "/sys/class/power_supply/mp2731-charger/step_charging_enabled";
/// The open mp2731.ko keeps the limit itself.
const DRIVER_LIMIT_NODE: &str = "/sys/class/power_supply/mp2731-charger/charge_limit_percent";
const DRIVER_HELD_NODE: &str = "/sys/class/power_supply/mp2731-charger/charge_limit_held";
const GESTURE_WAKE_NODE: &str = "/sys/devices/i2c-1/1-0014/gesture_sw";

/// Paths; None disables the action (the host build must never write "mem").
#[derive(Clone, Debug, Default)]
pub struct Config {
    pub brightness_path: Option<String>,
    pub max_brightness_path: Option<String>,
    pub blank_path: Option<String>,
    pub power_state_path: Option<String>,
    /// Raw backlight units; <= 0 adopts the panel's current level.
    pub brightness: i64,
    pub screen_off_enabled: bool,
    pub screen_off_timeout_ms: u32,
}

/// What power.c does to LVGL, done by the GUI.
#[derive(Clone, Copy, Default)]
pub struct Ui {
    /// lv_display_get_inactive_time: ms since the last touch.
    pub inactive_ms: Option<fn() -> u32>,
    /// lv_display_trigger_activity.
    pub trigger_activity: Option<fn()>,
    /// Input devices and their read timers on or off; on the way back a
    /// finger already down is waited out (lv_indev_wait_release).
    pub input: Option<fn(bool)>,
    /// Drawing stopped (true) or resumed (false): the refresh timer, the
    /// registered standby timers, the animation timer (caught up on resume).
    pub rendering_paused: Option<fn(bool)>,
    /// lv_refr_now; with `true` the screen and top layer invalidated first.
    pub refresh_now: Option<fn(bool)>,
    /// display_wake_begin / display_wake_end around the wake repaint.
    pub wake_begin: Option<fn()>,
    pub wake_end: Option<fn()>,
    /// gui_post: run on the UI thread.
    pub post: Option<fn(fn())>,
}

static UI: Mutex<Ui> = Mutex::new(Ui {
    inactive_ms: None,
    trigger_activity: None,
    input: None,
    rendering_paused: None,
    refresh_now: None,
    wake_begin: None,
    wake_end: None,
    post: None,
});
/// Run on the UI thread at both ends of a screen-off (the screensaver);
/// true when it put something on screen.
static WAKE_HOOK: Mutex<Option<fn() -> bool>> = Mutex::new(None);

pub fn set_ui(u: Ui) {
    *UI.lock().unwrap_or_else(|e| e.into_inner()) = u;
}

pub fn set_wake_hook(cb: Option<fn() -> bool>) {
    *WAKE_HOOK.lock().unwrap_or_else(|e| e.into_inner()) = cb;
}

fn ui() -> Ui {
    *UI.lock().unwrap_or_else(|e| e.into_inner())
}

fn wake_hook() -> bool {
    let h = *WAKE_HOOK.lock().unwrap_or_else(|e| e.into_inner());
    h.is_some_and(|f| f())
}

// ---------------------------------------------------------------------------
// clocks
// ---------------------------------------------------------------------------

/// lv_tick_get: ms since the process started, wrapping.
fn tick_now() -> u32 {
    static START: OnceLock<Instant> = OnceLock::new();
    START.get_or_init(Instant::now).elapsed().as_millis() as u32
}

/// How long ago `mark` was, clamped at zero (a mark can be a hair ahead).
fn since(mark: u32, now: u32) -> u32 {
    (now.wrapping_sub(mark) as i32).max(0) as u32
}

fn clock_ms(id: libc::clockid_t) -> u32 {
    let mut ts = libc::timespec { tv_sec: 0, tv_nsec: 0 };
    unsafe { libc::clock_gettime(id, &mut ts) };
    (ts.tv_sec as u32).wrapping_mul(1000).wrapping_add((ts.tv_nsec / 1_000_000) as u32)
}

/// CLOCK_BOOTTIME: counts suspended time, unlike the tick.
fn boottime_ms() -> u32 {
    clock_ms(libc::CLOCK_BOOTTIME)
}

fn monotonic_ms() -> u32 {
    clock_ms(libc::CLOCK_MONOTONIC)
}

fn read_long(path: &str) -> i64 {
    std::fs::read_to_string(path).ok().and_then(|t| t.split_whitespace().next().and_then(|w| w.parse().ok())).unwrap_or(-1)
}

/// No trailing newline, as Rockbox's sysfs writer.
fn write_long(path: &str, v: i64) {
    if let Err(e) = std::fs::write(path, v.to_string()) {
        crate::log_err!("power: open sysfs for write: {e}");
    }
}

fn writable(path: &str) -> bool {
    std::ffi::CString::new(path).is_ok_and(|c| unsafe { libc::access(c.as_ptr(), libc::W_OK) } == 0)
}

// ---------------------------------------------------------------------------
// state
// ---------------------------------------------------------------------------

struct Power {
    cfg: Config,
    max_brightness: i64,
    screen_on: bool,
    screen_off_at: u32,
    hw_brightness: i64,
    last_playing: u32,
    ignore_button_until: u32,
    last_active_boot: u32,
    bt_powered_down: bool,
    screen_hold: bool,
    view_hold: bool,
    // standby countdown: restarts at every activity
    mem_active: u32,
    usb_last: Option<bool>,
    // charge limit
    charge_searched: bool,
    charge_node: bool,
    driver_limit: bool,
    charge_limit: i32,
    charging_suspended: bool,
    charging_blocked: bool,
    charge_written: bool,
    driver_limit_written: i32,
    auto_off_enabled: bool,
    auto_off_ms: u32,
    double_tap_wake: bool,
    // radios
    radio_park_after: u32,
    wifi_parked: bool,
    bt_parked: bool,
    wifi_idle_since: u32,
    bt_idle_since: u32,
    // suspend
    mem_enabled: bool,
    mem_blocked_this_dark: bool,
    mem_after: u32,
    /// How often to wake from standby to look for a cable, in seconds.
    /// 0 disables the check. Only 0/15/30/60 are accepted.
    usb_wake_check_s: u32,
    mem_instant_wakes: i32,
    mem_instant_wakes_max: i32,
    mem_last_attempt: u32,
    mem_skip_logged: String,
    // RTC wake alarm
    rtc_armed: bool,
    rtc_auto_off_armed: bool,
    rtc_battery_armed: bool,
    rtc_usb_check_armed: bool,
    rtc_auto_off_at: u32,
    rtc_battery_at: u32,
}

static P: Mutex<Power> = Mutex::new(Power {
    cfg: Config { brightness_path: None, max_brightness_path: None, blank_path: None, power_state_path: None, brightness: 0, screen_off_enabled: false, screen_off_timeout_ms: 0 },
    max_brightness: -1,
    screen_on: true,
    screen_off_at: 0,
    hw_brightness: -1,
    last_playing: 0,
    ignore_button_until: 0,
    last_active_boot: 0,
    bt_powered_down: false,
    screen_hold: false,
    view_hold: false,
    mem_active: 0,
    usb_last: None,
    charge_searched: false,
    charge_node: false,
    driver_limit: false,
    charge_limit: 100,
    charging_suspended: false,
    charging_blocked: false,
    charge_written: false,
    driver_limit_written: -1,
    auto_off_enabled: false,
    auto_off_ms: 0,
    double_tap_wake: false,
    radio_park_after: RADIO_PARK_AFTER_MS_DEFAULT,
    wifi_parked: false,
    bt_parked: false,
    wifi_idle_since: 0,
    bt_idle_since: 0,
    mem_enabled: false,
    mem_blocked_this_dark: false,
    mem_after: 60000,
    usb_wake_check_s: 0,
    mem_instant_wakes: 0,
    mem_instant_wakes_max: 2,
    mem_last_attempt: 0,
    mem_skip_logged: String::new(),
    rtc_armed: false,
    rtc_auto_off_armed: false,
    rtc_battery_armed: false,
    rtc_usb_check_armed: false,
    rtc_auto_off_at: 0,
    rtc_battery_at: 0,
});

/// Written by input threads, read by the state machine.
static BUTTON_PENDING: AtomicBool = AtomicBool::new(false);
static LAST_BUTTON_ACTIVITY: AtomicU32 = AtomicU32::new(0);
static SCREEN_ON: AtomicBool = AtomicBool::new(true);
static HEADSET_SLEEPING: AtomicBool = AtomicBool::new(false);
static HEADSET_SETTLED_AT: AtomicU32 = AtomicU32::new(0);

fn p() -> MutexGuard<'static, Power> {
    P.lock().unwrap_or_else(|e| e.into_inner())
}

impl Power {
    fn brightness_max(&self) -> i64 {
        if self.max_brightness > 0 {
            self.max_brightness
        } else {
            BRIGHTNESS_MAX_DEFAULT
        }
    }

    /// Clamped to [MIN, max]; tracked even with no path (host).
    fn backlight_write(&mut self, v: i64) {
        let v = v.min(self.brightness_max()).max(BRIGHTNESS_MIN);
        self.hw_brightness = v;
        if let Some(path) = &self.cfg.brightness_path {
            write_long(path, v);
        }
    }

    /// The ~200 ms dim-to-off ramp.
    fn fade_to(&mut self, target: i64) {
        if self.hw_brightness < 0 {
            return self.backlight_write(target);
        }
        let dir = if target > self.hw_brightness { 1 } else { -1 };
        while self.hw_brightness != target {
            let mut next = self.hw_brightness + dir * FADE_STEP;
            if (dir > 0 && next > target) || (dir < 0 && next < target) {
                next = target;
            }
            let before = self.hw_brightness;
            self.backlight_write(next);
            if self.hw_brightness == before {
                break; // clamped: the target is out of range
            }
            if self.hw_brightness != target {
                std::thread::sleep(Duration::from_micros(FADE_STEP_DELAY_US));
            }
        }
    }

    fn fade_up_quickly(&mut self, target: i64) {
        let from = if self.hw_brightness < 0 { BRIGHTNESS_MIN } else { self.hw_brightness };
        for i in 1..=WAKE_FADE_STEPS {
            self.backlight_write(from + (target - from) * i / WAKE_FADE_STEPS);
            if i < WAKE_FADE_STEPS {
                std::thread::sleep(Duration::from_micros(WAKE_FADE_STEP_DELAY_US));
            }
        }
    }

    /// POWERDOWN, not NORMAL: the touch driver acts only on POWERDOWN.
    fn screen_power(&self, on: bool) {
        if let Some(path) = &self.cfg.blank_path {
            write_long(path, if on { FB_BLANK_UNBLANK } else { FB_BLANK_POWERDOWN });
        }
    }

    // --- charge limit ---

    fn find_charge_node(&mut self) {
        if std::mem::replace(&mut self.charge_searched, true) {
            return;
        }
        if !writable(STEP_CHARGING_NODE) {
            crate::log_info!("power: {STEP_CHARGING_NODE} is not writable; the charge limit cannot be enforced");
            return;
        }
        self.charge_node = true;
        self.driver_limit = writable(DRIVER_LIMIT_NODE);
        if self.driver_limit {
            crate::log_info!("power: charge limit kept by the driver through {DRIVER_LIMIT_NODE}");
        } else {
            crate::log_info!("power: charge limit will use {STEP_CHARGING_NODE}");
        }
    }

    fn charger_run(&self, run: bool) {
        if self.charge_node {
            write_long(STEP_CHARGING_NODE, run as i64);
        }
    }

    /// Decided from scratch each time; written only when the answer changes.
    fn apply_charge_limit(&mut self) {
        self.find_charge_node();
        if !self.charge_node {
            return;
        }
        let cable = usb::vbus_present();
        let allow = if self.driver_limit {
            !cable || !self.charging_blocked
        } else if !cable {
            // The bit survives the unplug: never leave it off.
            true
        } else if self.charging_blocked {
            false
        } else if self.charge_limit >= 100 {
            true
        } else {
            let Some(percent) = battery_percent() else { return };
            // Three percent of hysteresis.
            if self.charging_suspended {
                percent <= self.charge_limit - 3
            } else {
                percent < self.charge_limit
            }
        };
        if self.charge_written && !allow == self.charging_suspended {
            return;
        }
        self.charge_written = true;
        self.charger_run(allow);
        self.charging_suspended = !allow;
        crate::log_info!("power: charging {}", if allow { "on" } else if self.driver_limit { "off" } else { "held off at the limit" });
    }

    // --- suspend bookkeeping ---

    fn mem_skip(&mut self, why: &str) {
        if self.mem_skip_logged != why {
            self.mem_skip_logged = why.to_string();
            crate::log_info!("power: mem deferred: {why}");
        }
        self.mem_last_attempt = tick_now();
    }

    fn rtc_disarm(&mut self) {
        if !std::mem::replace(&mut self.rtc_armed, false) {
            return;
        }
        self.rtc_auto_off_armed = false;
        self.rtc_battery_armed = false;
        self.rtc_usb_check_armed = false;
        rtc_write("0");
        crate::log_info!("power: RTC wake alarm disarmed");
    }

    /// The automatic shutdown's deadline, a battery look, or a cable check,
    /// whichever is first, programmed into the RTC across the sleep.
    fn rtc_arm(&mut self) {
        self.rtc_armed = false;
        self.rtc_auto_off_armed = false;
        self.rtc_battery_armed = false;
        self.rtc_usb_check_armed = false;
        let mut auto_off_s = 0i64;
        if self.auto_off_enabled && self.auto_off_ms > 0 {
            let idle = boottime_ms().wrapping_sub(self.last_active_boot);
            if idle < self.auto_off_ms {
                auto_off_s = ((self.auto_off_ms - idle) / 1000) as i64 + 5;
            }
        }
        let battery_s = battery_check_after_s();
        // A cable check is only useful while asleep with no cable present.
        let usb_s = if self.mem_enabled && !usb::vbus_present() { self.usb_wake_check_s as i64 } else { 0 };
        // Cleared on every path: a stale alarm wakes the device for nothing.
        if !rtc_write("0") || (auto_off_s == 0 && battery_s == 0 && usb_s == 0) {
            return;
        }
        let mut remaining = 0i64;
        let mut reason = "for the automatic shutdown";
        if auto_off_s > 0 {
            remaining = auto_off_s;
        }
        if battery_s > 0 && (remaining == 0 || battery_s < remaining) {
            remaining = battery_s;
            reason = "to look at the battery";
        }
        if usb_s > 0 && (remaining == 0 || usb_s < remaining) {
            remaining = usb_s;
            reason = "to check for a cable";
        }
        let at = unsafe { libc::time(std::ptr::null_mut()) } as i64 + remaining;
        if !rtc_write(&at.to_string()) {
            return;
        }
        let now = boottime_ms();
        self.rtc_armed = true;
        self.rtc_auto_off_armed = auto_off_s > 0;
        self.rtc_battery_armed = battery_s > 0 && reason == "to look at the battery";
        self.rtc_usb_check_armed = usb_s > 0 && reason == "to check for a cable";
        self.rtc_auto_off_at = now.wrapping_add(auto_off_s as u32 * 1000);
        self.rtc_battery_at = now.wrapping_add(battery_s as u32 * 1000);
        crate::log_info!("power: mem: RTC wake in {remaining} s {reason}");
    }
}

fn rtc_write(v: &str) -> bool {
    std::fs::write(RTC_WAKEALARM_PATH, v).is_ok()
}

fn battery_percent() -> Option<i32> {
    let t = super::system::read_battery_percent();
    t.as_bytes().first().is_some_and(u8::is_ascii_digit).then(|| t.parse().unwrap_or(0))
}

/// Seconds of sleep before the battery is looked at; 0 on the charger.
fn battery_check_after_s() -> i64 {
    if usb::vbus_present() {
        return 0;
    }
    match battery_percent() {
        None => 0,
        Some(l) if l <= 5 => BATTERY_CHECK_LOW_S,
        Some(l) if l <= 15 => BATTERY_CHECK_MID_S,
        Some(_) => BATTERY_CHECK_HIGH_S,
    }
}

// ---------------------------------------------------------------------------
// public: charge
// ---------------------------------------------------------------------------

pub fn charge_limit_supported() -> bool {
    let mut s = p();
    s.find_charge_node();
    s.charge_node
}

pub fn charge_limit() -> i32 {
    p().charge_limit
}

/// The charger held off: at the limit, forbidden, or the R1's lowered voltage.
pub fn charging_held() -> bool {
    let (driver, suspended) = {
        let s = p();
        (s.driver_limit, s.charging_suspended)
    };
    (if driver { read_long(DRIVER_HELD_NODE) == 1 } else { suspended }) || axpcharge::holding()
}

/// The charger back on before the player ends: the bit outlives a shutdown.
pub fn charging_release() {
    let mut s = p();
    s.find_charge_node();
    if s.charge_node {
        s.charger_run(true);
        s.charging_suspended = false;
    }
}

/// 80..100; 100 means no limit.
pub fn set_charge_limit(percent: i32) {
    let percent = percent.clamp(80, 100);
    let mut s = p();
    s.charge_limit = percent;
    s.find_charge_node();
    if s.driver_limit && percent != s.driver_limit_written {
        write_long(DRIVER_LIMIT_NODE, percent as i64);
        s.driver_limit_written = percent;
    }
}

/// DAC mode: the user's choice outranks the percentage limit.
pub fn set_charging_allowed(allowed: bool) {
    let mut s = p();
    s.find_charge_node();
    s.charging_blocked = !allowed;
    if !s.charge_node {
        crate::log_info!("power: charging cannot be controlled on this firmware");
        return;
    }
    crate::log_info!("power: charging {}", if allowed { "allowed again" } else { "forbidden" });
    s.apply_charge_limit();
}

pub fn set_auto_off(enabled: bool, minutes: u32) {
    let mut s = p();
    s.auto_off_enabled = enabled;
    s.auto_off_ms = minutes.saturating_mul(60_000);
}

// ---------------------------------------------------------------------------
// the headphone remote across a suspend: a volume press with no release
// ---------------------------------------------------------------------------

/// True from just before the suspend until a moment after the wake.
pub fn headset_keys_settling() -> bool {
    if HEADSET_SLEEPING.load(Acquire) {
        return true;
    }
    let at = HEADSET_SETTLED_AT.load(Acquire);
    at != 0 && (at.wrapping_sub(monotonic_ms()) as i32) > 0
}

fn headset_keys_wake() {
    let at = monotonic_ms().wrapping_add(HEADSET_SETTLE_MS);
    HEADSET_SETTLED_AT.store(at.max(1), Release);
    HEADSET_SLEEPING.store(false, Release);
}

// ---------------------------------------------------------------------------
// radios
// ---------------------------------------------------------------------------

/// What is playing comes off the network: who owns the file decides.
fn streaming_playback_active() -> bool {
    if radio::is_playing() {
        return true;
    }
    if player::status() == player::Status::Stopped {
        return false;
    }
    let path = player::current_file();
    !path.is_empty() && (qobuzcache::owns(&path) || tidalcache::owns(&path) || podcastcache::owns(&path))
}

fn wifi_in_use() -> bool {
    wifi::busy()
        || wifi::scan_running()
        || streaming_playback_active()
        || airplay::enabled()
        || dlna::enabled()
        || sonixlink::enabled()
        || wifitransfer::enabled()
        || qobuzcache::downloading_id() > 0
        || qobuzcache::network_wanted()
        || tidalcache::downloading_id() > 0
        || tidalcache::network_wanted()
        || podcastcache::downloading_id() > 0
        || podcastcache::network_wanted()
        || podcastdl::busy()
        || crate::lastfm::network_wanted()
        || ota::busy()
        || crate::sync::busy()
}

fn bluetooth_in_use() -> bool {
    bluetooth::audio_active() || bluetooth::connected_device().is_some() || bluetooth::scan_running() || bluetooth::busy() || sonixlink::enabled()
}

/// The two radios share a chip: Wi-Fi waits for a live Bluetooth link too.
fn wifi_wanted() -> bool {
    wifi_in_use() || bluetooth::busy() || bluetooth::audio_active() || bluetooth::connected_device().is_some()
}

/// What holds the shutdown timer at zero: what the player is DOING.
fn player_is_busy(playing: bool, input_idle: u32, period: u32) -> bool {
    playing
        || input_idle < period * 4
        || crate::audio::usbdac::is_active()
        || usb::storage_active()
        || crate::gearboy::running()
        || crate::library::library::scan::running()
        || crate::library::audiobookdb::scan_running()
        || wifitransfer::running()
        || dlna::running()
        || airplay::running()
        || sonixlink::is_connected()
        || qobuzcache::downloading_id() > 0
        || tidalcache::downloading_id() > 0
        || podcastcache::downloading_id() > 0
        || ota::busy()
        // A media sync holds the CPU and the Wi-Fi up (no mem, no auto-off).
        || crate::sync::busy()
}

/// Off now, and the suspend pushed out: never `mem` mid-teardown.
fn park_wifi_now(s: &mut Power) {
    if s.wifi_parked || !wifi::enabled() {
        return;
    }
    s.wifi_parked = true;
    crate::log_info!("power: Wi-Fi off");
    wifi::set_enabled_transient(false);
    s.mem_last_attempt = tick_now();
}

fn park_bluetooth_now(s: &mut Power) {
    if s.bt_parked || !bluetooth::enabled() {
        return;
    }
    s.bt_parked = true;
    crate::log_info!("power: Bluetooth off");
    bluetooth::set_enabled_transient(false);
    s.mem_last_attempt = tick_now();
}

/// A minute after a radio stops being wanted, it goes off; one per pass.
fn park_radios_if_idle(s: &mut Power, now: u32) {
    if s.screen_on || bluetooth_in_use() {
        s.bt_idle_since = now;
    }
    if s.screen_on || wifi_wanted() {
        s.wifi_idle_since = now;
    }
    if s.screen_on {
        return;
    }
    if !s.bt_parked && bluetooth::enabled() && since(s.bt_idle_since, now) >= s.radio_park_after {
        crate::log_err!("power: parking Bluetooth after {} ms unused", since(s.bt_idle_since, now));
        return park_bluetooth_now(s);
    }
    if s.wifi_parked || !wifi::enabled() || since(s.wifi_idle_since, now) < s.radio_park_after {
        return;
    }
    crate::log_err!("power: parking Wi-Fi after {} ms unused", since(s.wifi_idle_since, now));
    park_wifi_now(s);
}

fn unpark_radios(s: &mut Power) {
    if std::mem::replace(&mut s.wifi_parked, false) {
        crate::log_info!("power: Wi-Fi back on");
        wifi::set_enabled_transient(true);
    }
    if std::mem::replace(&mut s.bt_parked, false) {
        crate::log_info!("power: Bluetooth back on");
        bluetooth::set_enabled_transient(true);
    }
}

/// Whether this module has a radio off for idleness.
pub fn radios_parked() -> bool {
    let s = p();
    s.wifi_parked || s.bt_parked
}

/// Once at startup, with the Bluetooth switch off: the init script left the
/// whole stack running.
pub fn bluetooth_off() {
    if std::mem::replace(&mut p().bt_powered_down, true) {
        return;
    }
    crate::log_err!("power: switching off the Bluetooth the init script left running");
    bluetooth::power_down_stack();
}

// ---------------------------------------------------------------------------
// standby
// ---------------------------------------------------------------------------

pub fn set_standby_enabled(enabled: bool) {
    let mut s = p();
    s.mem_enabled = enabled && s.cfg.power_state_path.is_some();
    s.mem_blocked_this_dark = false;
    s.mem_instant_wakes = 0;
}

/// Never less than 15 seconds.
pub fn set_standby_after(seconds: u32) {
    p().mem_after = seconds.max(STANDBY_MEM_MIN_SECONDS) * 1000;
}

fn usb_wake_check_valid(seconds: u32) -> bool {
    matches!(seconds, 0 | 15 | 30 | 60)
}

/// How often to wake from standby to check for a freshly plugged cable, in
/// seconds ([power] usb_wake_check_seconds). Only 0/15/30/60 are accepted;
/// anything else is clamped to 0. The check shares the single RTC alarm.
pub fn set_usb_wake_check(seconds: u32) {
    p().usb_wake_check_s = if usb_wake_check_valid(seconds) { seconds } else { 0 };
}

/// The kernel's account of the last suspend, from debugfs.
fn log_suspend_stats() {
    for path in ["/sys/kernel/debug/suspend_stats", "/d/suspend_stats"] {
        if let Ok(t) = std::fs::read_to_string(path) {
            crate::log_info!("power: mem: {path}:");
            for line in t.lines() {
                crate::log_info!("power: mem:   {line}");
            }
            return;
        }
    }
    crate::log_info!("power: mem: suspend_stats not readable (debugfs not mounted?)");
}

/// The stock sequence: a real stop, the output parked, the remote off, the
/// clock written, sync, the RTC alarm, then `mem`. Called with the lock
/// released: the write blocks until the wake.
fn suspend_to_ram(path: &str) {
    crate::log_info!("power: mem: starting the sequence (screen off for {} s)", since(p().screen_off_at, tick_now()) / 1000);
    if !player::suspend_freeze(3000) {
        p().mem_skip("the audio context did not stop");
        return;
    }
    crate::audio::playback::park_output_before_suspend();
    crate::audio::headset::suspend_prepare();
    clock::remember();
    unsafe { libc::sync() };
    p().rtc_arm();

    let before = boottime_ms();
    crate::log_info!("power: mem: writing '{path}'");
    HEADSET_SLEEPING.store(true, Release);
    let rc = std::fs::write(path, "mem");
    crate::audio::headset::suspend_finish();
    headset_keys_wake();
    if let Err(e) = &rc {
        if e.kind() == std::io::ErrorKind::NotFound || e.kind() == std::io::ErrorKind::PermissionDenied {
            crate::log_info!("power: mem: {path} will not open ({e}) -- prototype off for this session");
            let mut s = p();
            s.mem_enabled = false;
            s.rtc_disarm();
            drop(s);
            crate::audio::playback::start_output_reinit_after_resume();
            return;
        }
    }
    let slept_s = boottime_ms().wrapping_sub(before) / 1000;
    crate::log_info!("power: mem: awake after {slept_s} s ({})", if rc.is_ok() { "ok" } else { "failed" });

    // The route written again before the first play opens a PCM.
    crate::audio::playback::start_output_reinit_after_resume();
    let mut s = p();
    if rc.is_ok() && !s.bt_parked {
        bluetooth::notify_resume();
    }
    match &rc {
        Err(e) => {
            crate::log_info!("power: mem: the suspend FAILED ({e}) -- no further attempts while the screen stays off");
            log_suspend_stats();
            s.mem_blocked_this_dark = true;
            s.rtc_disarm();
        }
        Ok(()) if slept_s < 2 => {
            s.mem_instant_wakes += 1;
            crate::log_info!("power: mem: instant wake ({} of {} tolerated)", s.mem_instant_wakes, s.mem_instant_wakes_max);
            if s.mem_instant_wakes >= s.mem_instant_wakes_max {
                crate::log_info!("power: mem: too many instant wakes -- no further attempts while the screen stays off");
                log_suspend_stats();
                s.mem_blocked_this_dark = true;
            }
        }
        Ok(()) => s.mem_instant_wakes = 0,
    }
    drop(s);
    // The system clock did not count the sleep; the RTC did.
    clock::resync();

    // The RTC woke it with no user: the deadline arrived.
    let user = BUTTON_PENDING.load(SeqCst);
    let (auto_off_due, battery_wake, usb_check_wake) = {
        let mut s = p();
        let rtc_woke = rc.is_ok() && s.rtc_armed && !user;
        let auto_off_due = rtc_woke && s.rtc_auto_off_armed && boottime_ms().wrapping_sub(s.rtc_auto_off_at) as i32 >= 0;
        let usb_check_wake = rtc_woke && s.rtc_usb_check_armed;
        let battery_wake = rtc_woke && s.rtc_battery_armed && !usb_check_wake && boottime_ms().wrapping_sub(s.rtc_battery_at) as i32 >= -5000;
        if rtc_woke {
            s.rtc_disarm();
        }
        (auto_off_due, battery_wake, usb_check_wake)
    };
    if auto_off_due {
        auto_off_now("RTC wake after mem: the idle time has run out");
    }
    if battery_wake {
        crate::log_info!("power: mem: RTC wake to look at the battery");
    }
    let mut cable_found = false;
    if usb_check_wake {
        if usb::vbus_present() {
            crate::log_info!("power: mem: RTC check for a cable -- cable found");
            cable_found = true;
        } else {
            crate::log_info!("power: mem: RTC check for a cable -- none found");
        }
    }
    if cable_found {
        // A cable is a user-visible insert: bring the screen back.
        screen_on();
    }
    if !screen_is_on() {
        let mut s = p();
        let now = tick_now();
        s.mem_active = now;
        s.screen_off_at = now;
        // A real cable check slept and woke on its alarm, so the old reattempt
        // marker stands; otherwise stamp now so a failed suspend backs off.
        if !(usb_check_wake && !cable_found) {
            s.mem_last_attempt = now;
        }
        s.mem_skip_logged.clear();
        // After a look at the battery, back to sleep sooner.
        if battery_wake && s.mem_after > BATTERY_CHECK_AWAKE_MS {
            s.mem_active = s.mem_active.wrapping_sub(s.mem_after - BATTERY_CHECK_AWAKE_MS);
        }
        // A cable check with no cable: short awake window, then back to sleep.
        if usb_check_wake && !cable_found && s.mem_after > USB_WAKE_AWAKE_MS {
            s.mem_active = s.mem_active.wrapping_sub(s.mem_after - USB_WAKE_AWAKE_MS);
        }
    }
}

/// Every condition in one place, each logged. Returns the path to write
/// `mem` to when the suspend is to go ahead now.
fn suspend_if_idle(s: &mut Power, now: u32, playing: bool) -> Option<String> {
    let path = s.cfg.power_state_path.clone()?;
    if !s.mem_enabled || s.mem_blocked_this_dark || s.screen_on {
        return None;
    }
    if since(s.mem_active, now) < s.mem_after || since(s.mem_last_attempt, now) < 30 * 1000 {
        return None;
    }
    if playing {
        s.mem_skip("music is playing");
        return None;
    }
    if wifi_in_use() {
        s.mem_skip("something is using the network");
        return None;
    }
    if bluetooth::busy() {
        s.mem_skip("Bluetooth is still shutting down");
        return None;
    }
    if bluetooth_in_use() {
        s.mem_skip("something is using Bluetooth");
        return None;
    }
    if bluetooth::enabled() {
        park_bluetooth_now(s);
        s.mem_skip("Bluetooth just switched off: mem starts on the next round");
        return None;
    }
    // Asleep on the charger the limit is not enforced: awake while it is in.
    if usb::vbus_present() {
        s.mem_skip("the charger is plugged in");
        return None;
    }
    if usb::storage_active() || crate::audio::usbdac::is_active() {
        s.mem_skip("the USB cable is transferring something");
        return None;
    }
    if usb::vbus_present() && adb::is_running() {
        s.mem_skip("ADB is on with the cable plugged in");
        return None;
    }
    if wifi::enabled() {
        park_wifi_now(s);
        s.mem_skip("Wi-Fi just switched off: mem starts on the next round");
        return None;
    }
    Some(path)
}

// ---------------------------------------------------------------------------
// shutdown
// ---------------------------------------------------------------------------

/// Switches the device off the whole way; does not return. With the cable
/// in, off is the charging screen.
pub fn shutdown() -> ! {
    crate::playback::device_state::remember_flush();
    super::powerstats::save();
    clock::shutdown();
    radio::store_close();
    // Transient tracks must not survive a power cycle.
    qobuzcache::clear_on_exit();
    tidalcache::clear_on_exit();
    podcastcache::clear_on_exit();
    dlna::clear_on_exit();
    screen_off();
    // The driver keeps the bit across a shutdown.
    charging_release();
    super::system::storage_release_for_shutdown();
    unsafe { libc::sync() };
    let to_charge = usb::vbus_present() && chargescreen::mark(chargescreen::MARK_REQUESTED);
    if !to_charge {
        chargescreen::mark(chargescreen::MARK_NONE);
    }
    crate::log_info!("power: {}", if to_charge { "restarting into the charging screen" } else { "powering off" });
    let _ = std::process::Command::new("sh").args(["-c", if to_charge { "reboot" } else { "poweroff" }]).status();
    std::thread::sleep(Duration::from_secs(8));
    unsafe { libc::reboot(if to_charge { libc::RB_AUTOBOOT } else { libc::RB_POWER_OFF }) };
    loop {
        std::thread::sleep(Duration::from_secs(1));
    }
}

fn auto_off_now(why: &str) {
    crate::log_info!("power: automatic shutdown: {why}");
    shutdown();
}

// ---------------------------------------------------------------------------
// the screen
// ---------------------------------------------------------------------------

pub fn screen_off() {
    crate::audio::waveform::set_screen_on(false);
    let mut s = p();
    if !s.screen_on {
        return;
    }
    s.screen_on = false;
    SCREEN_ON.store(false, SeqCst);
    let now = tick_now();
    s.screen_off_at = now;
    s.mem_active = now;
    let dtw = s.double_tap_wake;
    drop(s);
    // Written right before the blank: the touch driver reads it then.
    set_double_tap_wake(dtw);
    let u = ui();
    if let Some(f) = u.input {
        f(false);
    }
    let mut s = p();
    s.fade_to(BRIGHTNESS_MIN);
    s.screen_power(false);
    drop(s);
    // What the next wake should open on, drawn while dark.
    if wake_hook() {
        if let Some(f) = u.refresh_now {
            f(true);
        }
    }
    if let Some(f) = u.rendering_paused {
        f(true);
    }
    led::set_standby(true);
    clock::remember();
    crate::log_err!("power: screen off");
}

pub fn screen_on() {
    crate::audio::waveform::set_screen_on(true);
    let mut s = p();
    if s.screen_on {
        return;
    }
    s.screen_on = true;
    SCREEN_ON.store(true, SeqCst);
    // There is a user: the shutdown timer back to zero.
    s.rtc_disarm();
    s.last_active_boot = boottime_ms();
    s.mem_blocked_this_dark = false;
    s.mem_instant_wakes = 0;
    unpark_radios(&mut s);
    drop(s);
    super::saver::interaction();
    super::saver::screen_lit();
    clock::resync();
    let u = ui();
    // Whatever owns the first frame of the wake, raised while still blank.
    wake_hook();
    if let Some(f) = u.refresh_now {
        f(false);
    }
    p().screen_power(true);
    std::thread::sleep(Duration::from_micros(SCREEN_ON_SETTLE_US));
    if let Some(f) = u.input {
        f(true);
    }
    if let Some(f) = u.rendering_paused {
        f(false);
    }
    if let Some(f) = u.wake_begin {
        f();
    }
    if let Some(f) = u.refresh_now {
        f(true);
    }
    if let Some(f) = u.wake_end {
        f();
    }
    let mut s = p();
    // Every ramp step written after the unblank and settle.
    s.hw_brightness = BRIGHTNESS_MIN;
    let b = s.cfg.brightness;
    s.fade_up_quickly(b);
    drop(s);
    if let Some(f) = u.trigger_activity {
        f();
    }
    led::set_standby(false);
    crate::log_err!("power: screen on (brightness={b})");
}

pub fn toggle_screen() {
    if screen_is_on() {
        screen_off();
    } else {
        screen_on();
    }
}

/// A host on the USB cable while the screen is dark: wake so storage comes up.
pub fn wake_for_usb_host() {
    if screen_is_on() {
        return;
    }
    crate::log_info!("power: host attached while the screen is off; waking");
    notify_activity();
    if let Some(post) = ui().post {
        post(screen_on);
    } else {
        screen_on();
    }
}

/// Any thread.
pub fn screen_is_on() -> bool {
    SCREEN_ON.load(SeqCst)
}

// ---------------------------------------------------------------------------
// the tick
// ---------------------------------------------------------------------------

fn input_idle_ms(now: u32) -> u32 {
    let touch = ui().inactive_ms.map_or(u32::MAX, |f| f());
    touch.min(now.wrapping_sub(LAST_BUTTON_ACTIVITY.load(SeqCst)))
}

/// The state machine; every [`TICK_MS`] on the UI thread.
pub fn tick() {
    let mut now = tick_now();
    if BUTTON_PENDING.swap(false, SeqCst) {
        let ignore_until = p().ignore_button_until;
        if now.wrapping_sub(ignore_until) as i32 >= 0 {
            toggle_screen();
        }
        notify_activity();
        if let Some(f) = ui().trigger_activity {
            f();
        }
        now = tick_now();
    }
    // A stream, the Bluetooth receiver and the metronome are music too.
    let playing = player::status() == player::Status::Playing || radio::is_playing() || btreceiver::is_streaming() || crate::audio::metronome::running();
    let input_idle = input_idle_ms(now);
    let usb_now = usb::vbus_present();
    // An input counts while it is younger than two passes, at whichever
    // period the timer runs now: none falls between two passes.
    let period = tick_period(p().screen_on);
    let player_busy = player_is_busy(playing, input_idle, period);

    let mut s = p();
    if playing {
        s.last_playing = now;
    }
    let usb_changed = s.usb_last.is_some_and(|l| l != usb_now);
    if playing || input_idle < period * 2 || usb_changed {
        s.mem_active = now;
    }
    s.usb_last = Some(usb_now);
    // A shutdown timer: held at zero while the screen is on or work goes on.
    if s.screen_on || player_busy {
        s.last_active_boot = boottime_ms();
    }
    let off_idle = boottime_ms().wrapping_sub(s.last_active_boot);
    let blank = s.screen_on && s.cfg.screen_off_enabled && !s.screen_hold && !s.view_hold && input_idle >= s.cfg.screen_off_timeout_ms;
    let timeout = s.cfg.screen_off_timeout_ms;
    drop(s);
    if blank {
        crate::log_info!("power: screen off after {input_idle} ms without input (timeout {timeout} ms)");
        screen_off();
    }
    // Before the suspend: a deadline already past would carry no alarm.
    let (auto_off, minutes) = {
        let s = p();
        (s.auto_off_enabled && s.auto_off_ms > 0 && off_idle >= s.auto_off_ms, s.auto_off_ms / 60000)
    };
    if auto_off {
        auto_off_now(&format!("{minutes} minutes idle"));
    }
    let mem_path = {
        let mut s = p();
        park_radios_if_idle(&mut s, now);
        suspend_if_idle(&mut s, now, playing)
    };
    if let Some(path) = mem_path {
        suspend_to_ram(&path);
    }
    p().apply_charge_limit();
    axpcharge::tick(usb_now);
    let screen_on = p().screen_on;
    super::saver::tick(screen_on, input_idle);
    super::powerstats::tick(screen_on, playing);
}

/// How long since the last input of any kind: touch, the case buttons, a
/// headset or USB remote. Any thread.
pub fn input_idle() -> u32 {
    input_idle_ms(tick_now())
}

/// A physical button or explicit activity; any thread.
pub fn notify_activity() {
    LAST_BUTTON_ACTIVITY.store(tick_now(), SeqCst);
    super::saver::interaction();
}

/// A power-key short press: taken on the UI thread now, not at the next tick.
pub fn notify_power_button() {
    BUTTON_PENDING.store(true, SeqCst);
    if let Some(post) = ui().post {
        post(tick);
    }
}

// ---------------------------------------------------------------------------
// runtime configuration
// ---------------------------------------------------------------------------

pub fn set_brightness(value: i64) {
    let mut s = p();
    let v = value.min(s.brightness_max()).max(BRIGHTNESS_MIN);
    s.cfg.brightness = v;
    if s.screen_on {
        s.backlight_write(v); // instant for a live adjustment
    }
}

pub fn brightness() -> i64 {
    p().cfg.brightness
}

pub fn max_brightness() -> i64 {
    p().brightness_max()
}

fn released_hold() {
    notify_activity();
    if let Some(f) = ui().trigger_activity {
        f();
    }
}

/// While held, the idle timer never blanks the screen.
pub fn hold_screen_on(hold: bool) {
    p().screen_hold = hold;
    if !hold {
        released_hold();
    }
}

/// The same, held by what is on screen (the lyrics).
pub fn hold_screen_for_view(hold: bool) {
    if std::mem::replace(&mut p().view_hold, hold) == hold {
        return;
    }
    if !hold {
        released_hold();
    }
}

pub fn double_tap_wake_enabled() -> bool {
    p().double_tap_wake
}

/// False on the R1 (deep sleep with the interrupt off at the blank).
pub fn double_tap_wake_supported() -> bool {
    static ANSWER: OnceLock<bool> = OnceLock::new();
    *ANSWER.get_or_init(|| sysinfo::model().map_or_else(|| std::path::Path::new(GESTURE_WAKE_NODE).exists(), |m| m.tap_wake))
}

pub fn set_double_tap_wake(enabled: bool) {
    if !double_tap_wake_supported() {
        p().double_tap_wake = false;
        return;
    }
    p().double_tap_wake = enabled;
    if std::fs::write(GESTURE_WAKE_NODE, if enabled { "on" } else { "off" }).is_err() {
        crate::log_info!("power: gesture node {GESTURE_WAKE_NODE} not writable");
        return;
    }
    crate::log_info!("power: double-tap wake {}", if enabled { "on" } else { "off" });
}

pub fn set_screen_off_enabled(enabled: bool) {
    p().cfg.screen_off_enabled = enabled;
}

pub fn set_screen_off_timeout(ms: u32) {
    p().cfg.screen_off_timeout_ms = ms;
}

pub fn config() -> Config {
    p().cfg.clone()
}

/// Once, after the GUI is up; the GUI then runs [`tick`] every [`TICK_MS`].
pub fn init(cfg: Config) {
    let now = tick_now();
    let (max, b, mem_enabled, mem_secs) = {
        let mut s = p();
        s.cfg = cfg;
        s.screen_on = true;
        SCREEN_ON.store(true, SeqCst);
        s.max_brightness = s.cfg.max_brightness_path.as_deref().map_or(-1, read_long);
        // Never adopt a too-dim level: a prior run may have exited dark.
        if s.cfg.brightness < BRIGHTNESS_MIN {
            let cur = s.cfg.brightness_path.as_deref().map_or(-1, read_long);
            s.cfg.brightness = if cur >= BRIGHTNESS_ON_FLOOR { cur } else { s.brightness_max() };
        }
        s.screen_power(true);
        let b = s.cfg.brightness;
        s.backlight_write(b);
        s.last_playing = now;
        s.ignore_button_until = now;
        s.last_active_boot = boottime_ms();
        let c = config::main();
        s.mem_enabled = s.cfg.power_state_path.is_some() && c.get_int("power", "standby_mem", 1) != 0;
        let mem_secs = c.get_int("power", "standby_mem_seconds", 60);
        s.mem_instant_wakes_max = (c.get_int("power", "standby_mem_max_instant", 2) as i32).max(1);
        let park = c.get_int("power", "radio_park_seconds", (RADIO_PARK_AFTER_MS_DEFAULT / 1000) as i64).max(15);
        let usb_wake_s = c.get_int("power", "usb_wake_check_seconds", if axpcharge::applies() { 30 } else { 0 });
        drop(c);
        s.radio_park_after = park as u32 * 1000;
        let usb_wake_s = usb_wake_s.max(0) as u32;
        s.usb_wake_check_s = if usb_wake_check_valid(usb_wake_s) { usb_wake_s } else { 0 };
        (s.max_brightness, b, s.mem_enabled, mem_secs)
    };
    LAST_BUTTON_ACTIVITY.store(now, SeqCst);
    set_standby_after(mem_secs.max(0) as u32);
    let c = config();
    crate::log_info!(
        "power: initialized (max_brightness={max}, on={b}, screen_off={}/{}ms, mem={}/{mem_secs}s)",
        if c.screen_off_enabled { "on" } else { "off" },
        c.screen_off_timeout_ms,
        if mem_enabled { "TEST" } else { "no" }
    );
}

/// Registers what power answers for modules ported before it.
pub fn register_hooks() {
    wifi::set_screen_on_query(Some(screen_is_on));
    usb::set_screen_on_query(screen_is_on);
    bluetooth::set_screen_on_query(screen_is_on);
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn since_clamps_and_wraps() {
        assert_eq!(since(100, 350), 250);
        assert_eq!(since(351, 350), 0);
        assert_eq!(since(u32::MAX - 9, 10), 20);
    }

    #[test]
    fn fade_reaches_target_and_clamps() {
        let mut s = Power { hw_brightness: 50, max_brightness: 100, ..fresh() };
        s.fade_to(1);
        assert_eq!(s.hw_brightness, 1);
        s.fade_up_quickly(80);
        assert_eq!(s.hw_brightness, 80);
        s.fade_to(500);
        assert_eq!(s.hw_brightness, 100);
    }

    fn fresh() -> Power {
        Power {
            cfg: Config::default(),
            max_brightness: -1,
            screen_on: true,
            screen_off_at: 0,
            hw_brightness: -1,
            last_playing: 0,
            ignore_button_until: 0,
            last_active_boot: 0,
            bt_powered_down: false,
            screen_hold: false,
            view_hold: false,
            mem_active: 0,
            usb_last: None,
            charge_searched: true,
            charge_node: false,
            driver_limit: false,
            charge_limit: 100,
            charging_suspended: false,
            charging_blocked: false,
            charge_written: false,
            driver_limit_written: -1,
            auto_off_enabled: false,
            auto_off_ms: 0,
            double_tap_wake: false,
            radio_park_after: RADIO_PARK_AFTER_MS_DEFAULT,
            wifi_parked: false,
            bt_parked: false,
            wifi_idle_since: 0,
            bt_idle_since: 0,
            mem_enabled: false,
            mem_blocked_this_dark: false,
            mem_after: 60000,
            usb_wake_check_s: 0,
            mem_instant_wakes: 0,
            mem_instant_wakes_max: 2,
            mem_last_attempt: 0,
            mem_skip_logged: String::new(),
            rtc_armed: false,
            rtc_auto_off_armed: false,
            rtc_battery_armed: false,
            rtc_usb_check_armed: false,
            rtc_auto_off_at: 0,
            rtc_battery_at: 0,
        }
    }

    #[test]
    fn charge_limit_clamps() {
        set_charge_limit(50);
        assert_eq!(charge_limit(), 80);
        set_charge_limit(100);
        assert_eq!(charge_limit(), 100);
    }
}
