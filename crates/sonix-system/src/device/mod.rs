//! `src/system/device`. What still reaches into modules that are not ported
//! (net, gui, bluetooth...) comes in through hooks.

pub mod adb;
pub mod axpcharge;
pub mod bootlogo;
pub mod chargescreen;
pub mod clock;
pub mod factoryreset;
pub mod firmware;
pub mod led;
#[cfg(target_os = "linux")]
pub mod linuxio;
pub mod ota;
#[cfg(target_os = "linux")]
pub mod power;
pub mod powerstats;
pub mod saver;
pub mod screensaverpics;
pub mod screenshot;
pub mod sysinfo;
pub mod sysserver;
#[cfg(target_os = "linux")]
pub mod system;
pub mod tzrules;
pub mod usb;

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

    // ADB and the card reader share the one USB controller.
    let mut a = adb::hooks();
    a.usb_yield = Some(usb::gadget_yield_to_adb);
    a.usb_reclaim = Some(usb::gadget_reclaim_from_adb);
    adb::set_hooks(a);

    let mut u = crate::audio::usbaudio::hooks();
    u.vbus_present = Some(usb::vbus_present);
    crate::audio::usbaudio::set_hooks(u);

    #[cfg(target_os = "linux")]
    {
        let mut d = crate::audio::usbdac::hooks();
        d.usb_set_dac_mode = Some(usb::set_dac_mode);
        d.usb_product = Some(usb::product);
        d.set_charging_allowed = Some(power::set_charging_allowed);
        d.suppress_charging = Some(system::suppress_charging);
        crate::audio::usbdac::set_hooks(d);
    }
}
