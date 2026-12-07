//! The power-saving mode ([power] saver): economies for the dark screen that
//! cost nothing a user would notice, all of them off unless the switch on the
//! Power page is on.
//!
//! * a deep audio buffer: 30 s after the screen went dark and the last button
//!   or headset key, the card's queue fills to 2.5 s and the decoder works in
//!   bursts; any input takes it straight back to the usual depth;
//! * the card read ahead in large blocks (the block device's read-ahead), the
//!   playback position written every few minutes instead of every 10 s, the
//!   card supervisor and the remote scanner resting while the screen is dark;
//! * the charge-limit registers left alone while no charger is connected;
//! * the consumption statistics ([`super::powerstats`]).

use std::sync::atomic::{AtomicBool, Ordering::Relaxed};
use std::sync::{Condvar, Mutex};
use std::time::Duration;

/// Dark and without input this long before the queue goes deep.
pub const DEEP_AFTER_MS: u32 = 30_000;
/// How long the card supervisor, the remote scanner and the position writes
/// wait while the screen is dark.
pub const DARK_SUPERVISE_MS: u64 = 30_000;
pub const DARK_SCAN_MS: u64 = 30_000;
pub const DARK_REMEMBER_MS: u32 = 300_000;
/// The block device's read-ahead in the mode, in KiB: about 40 s of CD-quality
/// FLAC per card access instead of a fraction of a second.
const READ_AHEAD_KB: u32 = 4096;

static ON: AtomicBool = AtomicBool::new(false);
static DEEP: AtomicBool = AtomicBool::new(false);
static TRIM: AtomicBool = AtomicBool::new(false);

/// The switch.
pub fn enabled() -> bool {
    ON.load(Relaxed)
}

/// From the Power page and at startup.
pub fn set_enabled(on: bool) {
    if ON.swap(on, Relaxed) == on {
        return;
    }
    crate::log_info!("saver: power-saving mode {}", if on { "on" } else { "off" });
    set_read_ahead(on);
    if !on {
        interaction();
    }
    screen_lit(); // whatever rests while dark looks again under the new rule
}

/// The mode is on and the screen dark: what waits longer then.
pub fn dark() -> bool {
    #[cfg(target_os = "linux")]
    return enabled() && !super::power::screen_is_on();
    #[cfg(not(target_os = "linux"))]
    false
}

/// The deep queue is wanted now.
pub fn deep() -> bool {
    DEEP.load(Relaxed)
}

/// Whether the queue should be deep: dark for 30 s and no input for as long.
/// `dark_ms` is None while the screen is on.
pub fn deep_wanted(on: bool, dark_ms: Option<u64>, input_idle_ms: u32) -> bool {
    on && dark_ms.is_some_and(|d| d >= DEEP_AFTER_MS as u64) && input_idle_ms >= DEEP_AFTER_MS
}

static DARK_AT: Mutex<Option<std::time::Instant>> = Mutex::new(None);

/// From the power tick.
pub fn tick(screen_on: bool, input_idle_ms: u32) {
    let dark_ms = {
        let mut d = DARK_AT.lock().unwrap_or_else(|e| e.into_inner());
        if screen_on {
            *d = None;
            None
        } else {
            Some(d.get_or_insert_with(std::time::Instant::now).elapsed().as_millis() as u64)
        }
    };
    let want = deep_wanted(enabled(), dark_ms, input_idle_ms);
    if want && !DEEP.swap(true, Relaxed) {
        crate::log_info!("saver: deep audio buffer (dark and idle for {input_idle_ms} ms)");
    } else if !want {
        interaction();
    }
}

/// Any input, the screen lighting: back to the usual queue at once, the
/// excess taken back from the card so a volume step is heard straight away.
pub fn interaction() {
    if DEEP.swap(false, Relaxed) {
        TRIM.store(true, Relaxed);
        crate::log_info!("saver: back to the usual audio buffer");
        #[cfg(target_os = "linux")]
        crate::audio::playback::wake();
    }
}

/// Taken by the playback thread: the queue is to be cut back.
pub fn take_trim() -> bool {
    TRIM.swap(false, Relaxed)
}

// ---------------------------------------------------------------------------
// resting threads: they sleep on this and the screen wakes them
// ---------------------------------------------------------------------------

static LIT: Mutex<u32> = Mutex::new(0);
static LIT_CV: Condvar = Condvar::new();

/// The screen came on (or the mode changed): resting loops look now.
pub fn screen_lit() {
    *LIT.lock().unwrap_or_else(|e| e.into_inner()) += 1;
    LIT_CV.notify_all();
}

/// A loop's pause: `normal` while lit or with the mode off, `dark_ms` while
/// dark, cut short when the screen comes on.
pub fn rest(normal: Duration, dark_ms: u64) {
    if !dark() {
        std::thread::sleep(normal);
        return;
    }
    let g = LIT.lock().unwrap_or_else(|e| e.into_inner());
    let seen = *g;
    let _ = LIT_CV.wait_timeout_while(g, Duration::from_millis(dark_ms.max(normal.as_millis() as u64)), |n| *n == seen);
}

// ---------------------------------------------------------------------------
// read-ahead
// ---------------------------------------------------------------------------

/// The values found before the mode raised them, to put back.
static READ_AHEAD_SAVED: Mutex<Vec<(String, String)>> = Mutex::new(Vec::new());

fn set_read_ahead(on: bool) {
    let mut saved = READ_AHEAD_SAVED.lock().unwrap_or_else(|e| e.into_inner());
    if !on {
        for (path, v) in saved.drain(..) {
            let _ = std::fs::write(&path, &v);
        }
        return;
    }
    let Ok(dir) = std::fs::read_dir("/sys/block") else { return };
    for e in dir.flatten() {
        let name = e.file_name().to_string_lossy().into_owned();
        if !name.starts_with("mmcblk") || name.contains("boot") || name.contains("rpmb") {
            continue;
        }
        let path = format!("/sys/block/{name}/queue/read_ahead_kb");
        let Ok(old) = std::fs::read_to_string(&path) else { continue };
        let old = old.trim().to_string();
        if std::fs::write(&path, READ_AHEAD_KB.to_string()).is_ok() {
            crate::log_info!("saver: {name} read-ahead {old} -> {READ_AHEAD_KB} KiB");
            if !saved.iter().any(|(p, _)| p == &path) {
                saved.push((path, old));
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn deep_only_dark_idle_and_on() {
        let long = Some(60_000);
        assert!(!deep_wanted(false, long, 60_000));
        assert!(!deep_wanted(true, None, 60_000), "lit");
        assert!(!deep_wanted(true, Some(29_000), 60_000), "dark too briefly");
        assert!(!deep_wanted(true, long, DEEP_AFTER_MS - 1), "a key just now");
        assert!(deep_wanted(true, long, DEEP_AFTER_MS));
    }
}
