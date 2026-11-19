//! `src/system/device`. What still reaches into modules that are not ported
//! (net, gui, bluetooth...) comes in through hooks.

pub mod adb;
pub mod axpcharge;
pub mod clock;
pub mod firmware;
pub mod led;
pub mod sysinfo;
pub mod sysserver;
pub mod tzrules;

/// Registers what the device ports answer for other modules: the board
/// question of alsa_controls (sysinfo's model table).
pub fn register_hooks() {
    use crate::audio::alsa_controls;
    let mut h = alsa_controls::hooks();
    h.board_is_cs43131 = Some(|| sysinfo::model().map(|m| m.cs43131));
    alsa_controls::set_hooks(h);
}
