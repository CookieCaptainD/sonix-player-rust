//! `src/system/audio/headset.c`: the buttons on the headphone cable.
//!
//! A dedicated module, sa_earpods_adc.ko, samples SAR ADC channel 2 every
//! 10 ms and turns three voltage windows into hook, volume up and volume down,
//! counting clicks on the centre button like the Apple remote (one =
//! PLAYPAUSE, two = NEXTSONG, three = PREVIOUSSONG). The module starts OFF
//! until "on" is written to its sysfs attribute, which the stock firmware does
//! from its "In-line remote" setting; the search here walks the directory
//! instead of shelling out to `find`. With an empty jack the module does not
//! read the ADC at all.

use crate::core::config;
use std::path::{Path, PathBuf};
use std::sync::Mutex;

/// The root the kernel module registers under, and the attribute the stock
/// binary looks for too.
const EARPODS_ROOT: &str = "/sys/devices/platform/earpods_adc";
const EARPODS_SWITCH: &str = "earpods_adc_sw";
/// On kernel 4.4 the file sits two or three levels down; sysfs is full of
/// symlinks leading elsewhere, so the walk is bounded and follows none.
const MAX_DEPTH: u32 = 4;

struct State {
    switch: Option<Option<PathBuf>>, // searched once and kept
    suspended_off: bool,             // set while off for a suspend
}

static STATE: Mutex<State> = Mutex::new(State { switch: None, suspended_off: false });

fn find_switch(dir: &Path, depth: u32) -> Option<PathBuf> {
    for e in std::fs::read_dir(dir).ok()?.flatten() {
        let path = e.path();
        if e.file_name() == EARPODS_SWITCH {
            return Some(path);
        }
        // symlink_metadata: sysfs links must not be followed.
        if depth < MAX_DEPTH && std::fs::symlink_metadata(&path).is_ok_and(|m| m.is_dir()) {
            if let Some(p) = find_switch(&path, depth + 1) {
                return Some(p);
            }
        }
    }
    None
}

fn switch_file() -> Option<PathBuf> {
    let mut s = STATE.lock().unwrap_or_else(|e| e.into_inner());
    s.switch
        .get_or_insert_with(|| {
            let found = find_switch(Path::new(EARPODS_ROOT), 0);
            match &found {
                Some(p) => crate::log_info!("headset: inline-remote switch at {}", p.display()),
                None => crate::log_info!("headset: no {EARPODS_SWITCH} under {EARPODS_ROOT}, the inline buttons are not there"),
            }
            found
        })
        .clone()
}

/// True when the module's sysfs file exists (not on a device without the
/// module, nor on the desktop).
pub fn supported() -> bool {
    switch_file().is_some()
}

/// The module compares against "on" and treats anything else as off; "off"
/// is written for clarity.
fn apply(enabled: bool) {
    let Some(path) = switch_file() else { return };
    match std::fs::write(&path, if enabled { "on" } else { "off" }) {
        Ok(()) => crate::log_info!("headset: inline controls {}", if enabled { "on" } else { "off" }),
        Err(e) => crate::log_err!("headset: writing to {} failed: {e}", path.display()),
    }
}

pub fn controls_enabled() -> bool {
    config::main().get_bool("system", "headset_controls", false)
}

/// Saves and applies at once.
pub fn set_controls_enabled(enabled: bool) {
    {
        let mut c = config::main();
        c.set_bool("system", "headset_controls", enabled);
        c.save();
    }
    apply(enabled);
}

/// Applies the setting at startup, even when off: the module keeps what was
/// last written until it is reloaded, so a restart of the binary alone would
/// leave the controls on from before.
pub fn init() {
    apply(controls_enabled());
}

/// Before suspend-to-RAM: the microphone ring carries the module's bias, and
/// the step when `mem` cuts it can reach the drivers through the shared
/// ground. Off when the controls are on and [system] headset_off_in_standby
/// is not 0, with time for the bias to fall.
pub fn suspend_prepare() {
    STATE.lock().unwrap_or_else(|e| e.into_inner()).suspended_off = false;
    let off_in_standby = config::main().get_int("system", "headset_off_in_standby", 1) != 0;
    if !controls_enabled() || !off_in_standby || switch_file().is_none() {
        return;
    }
    apply(false);
    STATE.lock().unwrap_or_else(|e| e.into_inner()).suspended_off = true;
    std::thread::sleep(std::time::Duration::from_millis(150));
}

/// After the wake: back on only if the suspend switched it off.
pub fn suspend_finish() {
    let was = std::mem::take(&mut STATE.lock().unwrap_or_else(|e| e.into_inner()).suspended_off);
    if was {
        apply(controls_enabled());
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn finds_the_switch_below_the_root() {
        let root = std::env::temp_dir().join(format!("sonix-earpods-{}", std::process::id()));
        let deep = root.join("earpods_adc").join("driver");
        std::fs::create_dir_all(&deep).unwrap();
        std::fs::write(deep.join(EARPODS_SWITCH), b"").unwrap();
        assert_eq!(find_switch(&root, 0), Some(deep.join(EARPODS_SWITCH)));
        assert_eq!(find_switch(&root, MAX_DEPTH), None);
        std::fs::remove_dir_all(&root).unwrap();
    }
}
