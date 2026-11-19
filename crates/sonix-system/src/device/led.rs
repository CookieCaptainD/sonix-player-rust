//! `src/system/device/led.c`: the status LED, driven the way the stock player
//! drives it. The R3 Pro II's SGM31324 takes preset pattern numbers; the R1
//! has a plain red LED (charging: "breathing" trigger) and a blue one (every
//! lit pattern). Priority: charging red > playback colour > modes > idle
//! aqua; the darken-in-standby option only ever reaches the idle aqua.
//! Everything is a no-op without the sysfs nodes.

use std::sync::Mutex;
use std::time::{SystemTime, UNIX_EPOCH};

const PATTERN_NODE: &str = "/sys/class/leds/sgm31324-leds/led_pattern";
const RED_TRIGGER_NODE: &str = "/sys/class/leds/red/trigger";
/// The R1's blue LED; its stock player writes 50 for every lit state.
const BLUE_BRIGHTNESS_NODE: &str = "/sys/class/leds/blue/brightness";
const BLUE_ON: &str = "50";

// From the stock binary's logical->pattern table; 12-14 were added by hand
// to the driver script.
pub const PATTERN_IDLE_AQUA: i32 = 1;
pub const PATTERN_PCM_48K: i32 = 2;
pub const PATTERN_PCM_192K: i32 = 3;
pub const PATTERN_PCM_HI: i32 = 4;
pub const PATTERN_OFF: i32 = 5;
pub const PATTERN_CHARGING_RED: i32 = 6;
pub const PATTERN_DSD_WHITE: i32 = 11;
pub const PATTERN_WIFI_TRANSFER: i32 = 12;
pub const PATTERN_PODCAST_PURPLE: i32 = 13;
pub const PATTERN_BT_RECEIVER: i32 = 14;

/// With "LED off in standby": this long without anything going on.
const IDLE_OFF_SECONDS: i64 = 20;

#[derive(Default)]
struct State {
    have_pattern: bool,
    have_red: bool,
    have_blue: bool,
    current_pattern: Option<i32>,
    red_trigger: Option<bool>,
    charging: bool,
    playing: bool,
    rate: i32,
    podcast: bool,
    dsd: bool,
    wifi_transfer: bool,
    bt_receiver: bool,
    dac_active: bool,
    dac_streaming: bool,
    dac_rate: i32,
    disabled: bool,
    idle_off: bool,
    standby: bool,
    standby_since: i64,
    last_playing: i64,
    on_charger: bool,
    charger_since: i64,
    /// What was written, for the tests (and nothing else).
    written: Vec<(&'static str, String)>,
    /// Recording instead of writing (tests).
    dry: bool,
}

static STATE: Mutex<Option<State>> = Mutex::new(None);

fn now() -> i64 {
    SystemTime::now().duration_since(UNIX_EPOCH).map_or(0, |d| d.as_secs() as i64)
}

fn with<R>(f: impl FnOnce(&mut State) -> R) -> R {
    let mut g = STATE.lock().unwrap_or_else(|e| e.into_inner());
    f(g.get_or_insert_with(State::default))
}

impl State {
    fn write(&mut self, path: &'static str, value: &str) {
        if self.dry {
            self.written.push((path, value.to_string()));
        } else {
            let _ = std::fs::write(path, value);
        }
    }

    /// On the R1 the pattern only decides whether the blue LED is lit.
    fn set_pattern(&mut self, pattern: i32) {
        if self.current_pattern == Some(pattern) {
            return;
        }
        if self.have_pattern {
            self.write(PATTERN_NODE, &pattern.to_string());
        } else if self.have_blue {
            let blue = pattern != PATTERN_OFF && pattern != PATTERN_CHARGING_RED;
            self.write(BLUE_BRIGHTNESS_NODE, if blue { BLUE_ON } else { "0" });
        } else {
            return;
        }
        self.current_pattern = Some(pattern);
    }

    /// The latest of the screen going dark, the last playback, the cable
    /// going in or out.
    fn idle_window_start(&self) -> i64 {
        self.standby_since.max(self.last_playing).max(self.charger_since)
    }

    fn resolve(&self, now: i64) -> i32 {
        let ch = self.charging;
        if self.disabled {
            // A device that looks dead on the charger is worse than a lit LED.
            return if ch { PATTERN_CHARGING_RED } else { PATTERN_OFF };
        }
        if self.playing && self.rate > 0 {
            if ch {
                PATTERN_CHARGING_RED
            } else if self.podcast {
                PATTERN_PODCAST_PURPLE
            } else if self.dsd {
                PATTERN_DSD_WHITE
            } else {
                rate_pattern(self.rate)
            }
        } else if self.dac_streaming && self.dac_rate > 0 {
            // DAC mode: nothing plays through audio, the host's rate colours it.
            if ch {
                PATTERN_CHARGING_RED
            } else {
                rate_pattern(self.dac_rate)
            }
        } else if ch {
            PATTERN_CHARGING_RED
        } else if self.wifi_transfer {
            PATTERN_WIFI_TRANSFER // the only sign the server runs, screen off
        } else if self.bt_receiver {
            PATTERN_BT_RECEIVER
        } else if self.dac_active {
            PATTERN_IDLE_AQUA
        } else if self.idle_off
            && !self.on_charger
            && self.standby
            && now - self.idle_window_start() >= IDLE_OFF_SECONDS
        {
            PATTERN_OFF
        } else {
            PATTERN_IDLE_AQUA
        }
    }

    fn apply(&mut self) {
        // The R1's separate red: breathing while a charge goes in.
        if self.have_red && self.red_trigger != Some(self.charging) {
            self.red_trigger = Some(self.charging);
            self.write(RED_TRIGGER_NODE, if self.charging { "breathing" } else { "none" });
        }
        let p = self.resolve(now());
        self.set_pattern(p);
    }
}

/// The stock rate thresholds; a DSD bit rate is white.
pub fn rate_pattern(rate: i32) -> i32 {
    if rate >= 2_822_400 {
        PATTERN_DSD_WHITE
    } else if rate > 192_000 {
        PATTERN_PCM_HI
    } else if rate > 48_000 {
        PATTERN_PCM_192K
    } else {
        PATTERN_PCM_48K
    }
}

fn writable(path: &str) -> bool {
    std::fs::OpenOptions::new().write(true).open(path).is_ok()
}

/// Probes the nodes and replays the stock startup: red released, aqua.
pub fn init() {
    let have_pattern = writable(PATTERN_NODE);
    let have_red = writable(RED_TRIGGER_NODE);
    let have_blue = !have_pattern && writable(BLUE_BRIGHTNESS_NODE);
    init_with(have_pattern, have_red, have_blue, false);
}

fn init_with(have_pattern: bool, have_red: bool, have_blue: bool, dry: bool) {
    with(|s| {
        *s = State { have_pattern, have_red, have_blue, dry, ..State::default() };
        if !have_pattern && !have_red && !have_blue {
            return; // host build, or firmware without the module
        }
        crate::log_err!(
            "led: pattern node {}, red trigger {}, blue {}",
            if have_pattern { "ok" } else { "missing" },
            if have_red { "ok" } else { "missing" },
            if have_blue { "ok" } else { "missing" }
        );
        s.last_playing = now(); // the power-on colour holds a first idle window
        if have_red {
            s.write(RED_TRIGGER_NODE, "none");
            s.red_trigger = Some(false);
        }
        s.set_pattern(PATTERN_IDLE_AQUA);
    });
}

/// A charge is actually going in (not merely a cable): the caller hands a
/// settled answer, since rewriting the pattern restarts its ramp.
pub fn set_charging(charging: bool) {
    with(|s| {
        s.charging = charging;
        s.apply();
    });
}

/// A cable supplies at all: keeps the standby option off the LED.
pub fn set_on_charger(present: bool) {
    with(|s| {
        if present != s.on_charger {
            s.on_charger = present;
            s.charger_since = now(); // restarts the idle window
            s.apply();
        }
    });
}

pub fn update_playback(playing: bool, sample_rate: i32, podcast: bool, dsd: bool) {
    with(|s| {
        s.playing = playing && sample_rate > 0;
        s.rate = sample_rate;
        s.podcast = podcast;
        s.dsd = dsd;
        if s.playing {
            s.last_playing = now();
        }
        s.apply();
    });
}

pub fn set_dac(active: bool, streaming: bool, sample_rate: i32) {
    with(|s| {
        if (active, streaming, sample_rate) != (s.dac_active, s.dac_streaming, s.dac_rate) {
            (s.dac_active, s.dac_streaming, s.dac_rate) = (active, streaming, sample_rate);
            s.apply();
        }
    });
}

pub fn set_wifi_transfer(active: bool) {
    with(|s| {
        if active != s.wifi_transfer {
            s.wifi_transfer = active;
            s.apply();
        }
    });
}

pub fn set_bt_receiver(active: bool) {
    with(|s| {
        if active != s.bt_receiver {
            s.bt_receiver = active;
            s.apply();
        }
    });
}

/// The master switch.
pub fn set_enabled(enabled: bool) {
    with(|s| {
        s.disabled = !enabled;
        s.apply();
    });
}

pub fn set_idle_off(enabled: bool) {
    with(|s| {
        s.idle_off = enabled;
        s.apply();
    });
}

/// Screen state, from power: waking restarts the idle window.
pub fn set_standby(standby: bool) {
    with(|s| {
        let t = now();
        if standby && !s.standby {
            s.standby_since = t;
        }
        s.standby = standby;
        if !standby {
            s.last_playing = t;
            s.standby_since = t;
        }
        s.apply();
    });
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn r1_and_priorities() {
        init_with(false, true, true, true);
        let taken = || with(|s| std::mem::take(&mut s.written));
        assert_eq!(taken(), [(RED_TRIGGER_NODE, "none".into()), (BLUE_BRIGHTNESS_NODE, "50".into())]);
        set_charging(true);
        assert_eq!(taken(), [(RED_TRIGGER_NODE, "breathing".into()), (BLUE_BRIGHTNESS_NODE, "0".into())]);
        update_playback(true, 96000, false, false);
        assert!(taken().is_empty()); // charging red still wins
        set_charging(false);
        assert_eq!(with(|s| s.current_pattern), Some(PATTERN_PCM_192K));
        update_playback(false, 0, false, false);
        set_idle_off(true);
        set_standby(true);
        // The window has not run out yet.
        assert_eq!(with(|s| s.resolve(now())), PATTERN_IDLE_AQUA);
        assert_eq!(with(|s| s.resolve(now() + 21)), PATTERN_OFF);
        set_on_charger(true);
        assert_eq!(with(|s| s.resolve(now() + 100)), PATTERN_IDLE_AQUA);
        set_enabled(false);
        assert_eq!(with(|s| s.current_pattern), Some(PATTERN_OFF));
        assert_eq!(rate_pattern(2_822_400), PATTERN_DSD_WHITE);
        assert_eq!(rate_pattern(48_000), PATTERN_PCM_48K);
    }
}
