//! The timers that stop or slow down while the panel is dark (the LVGL half
//! of power.c's standby list; power itself never touches LVGL). A timer that
//! only paints is paused; one that also carries state the device needs in
//! standby -- the battery poll drives the status LED -- is merely slowed.

use crate::lv::{Timer, UiRef};
use sonix_system::log_err;

const MAX: usize = 16;

struct Entry {
    timer: Timer,
    /// 0: paused outright; else kept running at this period.
    slow_ms: u32,
    normal_ms: u32,
    was_running: bool,
}

static TIMERS: UiRef<Vec<Entry>> = UiRef::new(Vec::new());

fn register(timer: Timer, slow_ms: u32) {
    TIMERS.with(|v| {
        if let Some(e) = v.iter_mut().find(|e| e.timer == timer) {
            e.slow_ms = slow_ms; // last word wins
        } else if v.len() >= MAX {
            log_err!("power: no room to register another standby timer");
        } else {
            v.push(Entry { timer, slow_ms, normal_ms: 0, was_running: false });
        }
    });
}

pub fn pause_in_standby(timer: Timer) {
    register(timer, 0)
}

pub fn slow_in_standby(timer: Timer, standby_period_ms: u32) {
    register(timer, standby_period_ms.max(1))
}

/// Into standby (true) or back (false). On the way back each runs once at
/// once, so the first frame has the right time and battery on it.
pub fn set_paused(paused: bool) {
    TIMERS.with(|v| {
        for e in v.iter_mut() {
            let t = e.timer;
            if e.slow_ms != 0 {
                if paused {
                    e.normal_ms = unsafe { (*t.as_ptr()).period };
                    t.set_period(e.slow_ms);
                } else if e.normal_ms != 0 {
                    t.set_period(e.normal_ms);
                    t.ready();
                }
                continue;
            }
            if paused {
                e.was_running = !t.paused();
                if e.was_running {
                    t.pause();
                }
            } else if e.was_running {
                t.resume();
                t.ready();
            }
        }
    });
}
