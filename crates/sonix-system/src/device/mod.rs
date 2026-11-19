//! `src/system/device`. What still reaches into modules that are not ported
//! (net, gui, bluetooth...) comes in through hooks.

pub mod adb;
pub mod axpcharge;
pub mod bootlogo;
pub mod clock;
pub mod firmware;
pub mod led;
pub mod ota;
pub mod screensaverpics;
pub mod screenshot;
pub mod sysinfo;
pub mod sysserver;
pub mod tzrules;

/// `storage_sd_root` (system.c): where the card is mounted, None without one.
static SD_ROOT: std::sync::Mutex<Option<fn() -> Option<String>>> = std::sync::Mutex::new(None);

pub fn set_sd_root_query(q: Option<fn() -> Option<String>>) {
    *SD_ROOT.lock().unwrap_or_else(|e| e.into_inner()) = q;
}

pub fn sd_root() -> Option<String> {
    let q = *SD_ROOT.lock().unwrap_or_else(|e| e.into_inner());
    q.and_then(|f| f()).filter(|r| !r.is_empty())
}

/// Registers what the device ports answer for other modules: the board
/// question of alsa_controls (sysinfo's model table).
pub fn register_hooks() {
    use crate::audio::alsa_controls;
    let mut h = alsa_controls::hooks();
    h.board_is_cs43131 = Some(|| sysinfo::model().map(|m| m.cs43131));
    alsa_controls::set_hooks(h);
}
