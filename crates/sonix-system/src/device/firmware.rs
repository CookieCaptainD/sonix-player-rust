//! `src/system/device/firmware.c`: the update from the card, the stock
//! player's two steps -- find this model's .upt, tell U-Boot to come up in
//! recovery (bootmode.sh), reboot. Only the model's own name is accepted,
//! never "update.upt": the recovery kernel writes whatever it is given.

use super::sysinfo;
use crate::core::config;
use std::sync::Mutex;

/// What firmware.c calls in modules not ported yet.
#[derive(Clone, Copy, Default)]
pub struct Hooks {
    /// storage_sd_root: the card's mount point, None without a card.
    pub sd_root: Option<fn() -> Option<String>>,
    /// Before recovery is armed: the screen out, the streaming caches and
    /// DLNA cleared, the card released for shutdown.
    pub before_update: Option<fn()>,
}

static HOOKS: Mutex<Hooks> = Mutex::new(Hooks { sd_root: None, before_update: None });

pub fn set_hooks(h: Hooks) {
    *HOOKS.lock().unwrap_or_else(|e| e.into_inner()) = h;
}

/// This model's update file without ".upt": [firmware] name when set, else
/// the model table's stem. None for a player this build does not know -- a
/// fallback would hand an R1 the R3 Pro II's image.
pub fn update_stem() -> Option<String> {
    let name = config::main().get_or("firmware", "name", "").to_string();
    if !name.is_empty() {
        return Some(name);
    }
    match sysinfo::model() {
        Some(m) => Some(m.update_stem.to_string()),
        None => {
            crate::log_err!(
                "firmware: device-name in system-info.json names no player this build knows ('{}'); no update file will be looked for",
                sysinfo::versions().device_name
            );
            None
        }
    }
}

/// "<stem>.upt" in `root`, any case (exFAT and ext4 are case-sensitive, and
/// Windows writes UPDATE.UPT): one readdir.
pub fn find_in_dir(root: &str, stem: &str) -> Option<String> {
    let wanted = format!("{stem}.upt");
    std::fs::read_dir(root).ok()?.flatten().find_map(|e| {
        let name = e.file_name().to_string_lossy().into_owned();
        let path = format!("{root}/{name}");
        (name.eq_ignore_ascii_case(&wanted) && std::fs::metadata(&path).is_ok_and(|m| m.is_file())).then_some(path)
    })
}

/// The update file on the card, its full path.
pub fn update_file_find() -> Option<String> {
    let root = HOOKS.lock().unwrap_or_else(|e| e.into_inner()).sd_root?()?;
    if root.is_empty() {
        return None;
    }
    find_in_dir(&root, &update_stem()?)
}

/// Arms recovery and reboots into it; does not return on the device. Only
/// logs elsewhere: writing /dev/mtd5 on a developer's machine is not a
/// mistake worth being able to make.
pub fn update_start() {
    if cfg!(not(target_arch = "mips")) {
        crate::log_info!("firmware: (host build) would arm recovery and reboot");
        return;
    }
    crate::log_info!("firmware: arming recovery");
    if let Some(f) = HOOKS.lock().unwrap_or_else(|e| e.into_inner()).before_update {
        f();
    }
    // The decoder still has the card open.
    crate::audio::player::stop();
    // Recovery reboots a second time: the clock into the RTC first.
    super::clock::shutdown();
    let sync = || {
        #[cfg(unix)]
        unsafe {
            libc::sync()
        };
        std::thread::sleep(std::time::Duration::from_secs(1));
    };
    sync();
    // Erase the first block of /dev/mtd5 and write "ota:kernel2": U-Boot's
    // boot selector. Nothing else on the flash is touched.
    let sh = |c: &str| std::process::Command::new("/bin/sh").args(["-c", c]).status().map_or(-1, |s| s.code().unwrap_or(-1));
    let rc = sh("/usr/bin/bootmode.sh Recovery");
    if rc != 0 {
        crate::log_info!("firmware: bootmode.sh Recovery failed (rc={rc})");
    }
    sync();
    sh("reboot");
    // With recovery armed there is nothing sensible left to go back to.
    std::thread::sleep(std::time::Duration::from_secs(10));
    #[cfg(target_os = "linux")]
    unsafe {
        libc::reboot(libc::RB_AUTOBOOT);
    }
    loop {
        std::thread::sleep(std::time::Duration::from_secs(1));
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn finds_any_case_only_own_name() {
        let dir = std::env::temp_dir().join(format!("sonix-fw-{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        std::fs::write(dir.join("UPDATE.UPT"), b"x").unwrap();
        let root = dir.to_str().unwrap();
        assert_eq!(find_in_dir(root, "r1"), None);
        std::fs::write(dir.join("R1.Upt"), b"x").unwrap();
        assert!(find_in_dir(root, "r1").unwrap().ends_with("R1.Upt"));
        std::fs::remove_dir_all(&dir).ok();
    }
}
