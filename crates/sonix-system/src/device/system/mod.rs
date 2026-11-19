//! `src/system/device/system.c`, split by subject: the battery, the card
//! (storage), and the key threads (input). [`start_services`] brings them up.
//! What lives in modules not ported yet (library, device_state, the GUI)
//! comes in through [`Hooks`].

pub mod battery;
pub mod input;
pub mod storage;

pub use battery::{charging as read_battery_charging, millivolts as read_battery_millivolts, suppress_charging, sync_from_sysfs};
pub use input::{set_key_lock, set_volume_step, VOLUME_STEP_MAX, VOLUME_STEP_MIN};
pub use storage::{card_attached, card_files_recheck, recheck_card, release_for_shutdown as storage_release_for_shutdown, sd_device, sd_root, sd_writable};

use std::sync::Mutex;

/// gui_notify_key's keys.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Key {
    PlayPause,
    Next,
    Prev,
    /// The cable remote's centre button held: a step back...
    StepBack,
    /// ...and its release.
    StepBackEnd,
}

#[derive(Clone, Copy, Default)]
pub struct Hooks {
    /// Before playback stops at a card removal: device_state_note_storage_gone.
    pub card_detach_before_stop: Option<fn()>,
    /// library_close, audiobookdb_close.
    pub card_detach: Option<fn()>,
    /// library_open/audiobookdb_open on <root>/.local, library_card_returned,
    /// playlists_init, screensaver_set_card_root, cover_set_cache_dir,
    /// gbdb_set_root.
    pub card_attach: Option<fn(&str)>,
    /// library/audiobookdb/cover reopen_if_replaced.
    pub card_files_recheck: Option<fn()>,
    /// cover_set_cache_dir(NULL) for the power-off.
    pub cover_cache_to_tmp: Option<fn()>,
    /// The notification callback: "sd_card_inserted", "sd_card_removed".
    pub notify: Option<fn(&str)>,
    /// gui_notify_key.
    pub key: Option<fn(Key)>,
    /// device_state_change_volume_percent + gui_notify_volume.
    pub volume_step: Option<fn(i32)>,
    /// gui_notify_power_menu.
    pub power_menu: Option<fn()>,
    /// Whether the track has a position to move along (not live, a length).
    pub can_seek: Option<fn() -> bool>,
    /// device_state_scrub_by / scrub_commit.
    pub scrub_by: Option<fn(f64)>,
    pub scrub_commit: Option<fn()>,
    /// panel_touch_device: the touch node main.c found.
    pub touch_device: Option<fn() -> Option<String>>,
}

static HOOKS: Mutex<Hooks> = Mutex::new(Hooks {
    card_detach_before_stop: None,
    card_detach: None,
    card_attach: None,
    card_files_recheck: None,
    cover_cache_to_tmp: None,
    notify: None,
    key: None,
    volume_step: None,
    power_menu: None,
    can_seek: None,
    scrub_by: None,
    scrub_commit: None,
    touch_device: None,
});

pub fn set_hooks(h: Hooks) {
    *HOOKS.lock().unwrap_or_else(|e| e.into_inner()) = h;
}

fn hooks() -> Hooks {
    *HOOKS.lock().unwrap_or_else(|e| e.into_inner())
}

/// The battery level as text, "!!" when unknown (read_battery_percent).
pub fn read_battery_percent() -> String {
    battery::percent_text()
}

pub struct Config {
    pub storage: storage::Config,
    pub battery: battery::Config,
}

/// The card mounted and watched, the key threads, the audio thread. Once.
pub fn start_services(cfg: Config) {
    static STARTED: std::sync::atomic::AtomicBool = std::sync::atomic::AtomicBool::new(false);
    if STARTED.swap(true, std::sync::atomic::Ordering::SeqCst) {
        return;
    }
    battery::set_config(cfg.battery);
    // Matched on the device name; every mmcblk node without one.
    let device_name = cfg.storage.device.as_deref().map_or("mmcblk".to_string(), |d| d.rsplit('/').next().unwrap_or(d).to_string());
    storage::start(cfg.storage);
    crate::device::set_sd_root_query(Some(sd_root));
    if std::thread::Builder::new().name("card supervisor".into()).spawn(storage::supervisor_thread).is_ok() {
        crate::log_info!("storage: card supervisor watching {}", sd_root().unwrap_or_default());
    }
    match std::thread::Builder::new().name("sd hotplug".into()).spawn(move || storage::hotplug_thread(device_name)) {
        Ok(_) => crate::log_info!("Started SD hotplug thread :)"),
        Err(_) => crate::log_err!("Failed to start SD hotplug thread :("),
    }
    input::start();
    crate::audio::playback::init();
}
