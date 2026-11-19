//! `src/system/device/factoryreset.c`: the factory reset the stock firmware's
//! way -- leave the note /data/recovery_all and reboot; S39_recovery runs
//! recovery_all.sh at the next boot, before the card is mounted under /data
//! (an `rm -rf /data/*` with the card mounted would erase the music). This
//! player unmounts the card first all the same. And on the first start over
//! the stock firmware: its leftovers in /usr/data are cleared.

use super::sysserver;
use crate::core::config;
use std::sync::Mutex;

const RECOVERY_FLAG: &str = "/data/recovery_all";
const RECOVERY_FLAG_ALT: &str = "/usr/data/recovery_all";
const RECOVERY_SCRIPT: &str = "/usr/bin/recovery_all.sh";
const RECOVERY_INIT: &str = "/etc/init.d/S39_recovery.recovery";
const CONFIG_FILE: &str = "/usr/data/device_config.ini";
const EBOOK_CONFIG_FILE: &str = "/usr/data/ebook_config.ini";

/// What factoryreset.c calls in modules not ported yet.
#[derive(Clone, Copy, Default)]
pub struct Hooks {
    /// Everything with a file open on the card down (library, audiobook db,
    /// btlog) and the streaming caches and DLNA cleared, before the unmount.
    pub release_card: Option<fn()>,
}

static HOOKS: Mutex<Hooks> = Mutex::new(Hooks { release_card: None });

pub fn set_hooks(h: Hooks) {
    *HOOKS.lock().unwrap_or_else(|e| e.into_inner()) = h;
}

/// The firmware has both pieces of the real procedure.
pub fn supported() -> bool {
    std::path::Path::new(RECOVERY_SCRIPT).exists() && std::path::Path::new(RECOVERY_INIT).exists()
}

fn sh(cmd: &str) -> i32 {
    std::process::Command::new("/bin/sh").args(["-c", cmd]).status().map_or(-1, |s| s.code().unwrap_or(-1))
}

/// The daemon's unmount, busybox's when it is not there; failing only means
/// a file is still open, and the reboot handles that.
fn unmount_card() {
    let Some(root) = super::sd_root() else { return };
    if sysserver::available() && sysserver::umount(&root) {
        crate::log_info!("factoryreset: card unmounted");
        return;
    }
    let rc = sh(&format!("umount {root}"));
    crate::log_info!("factoryreset: umount {root} -> {rc}");
}

/// The note, exactly "recovery_all" (the script compares with cat).
fn write_flag() -> bool {
    for p in [RECOVERY_FLAG, RECOVERY_FLAG_ALT] {
        if std::fs::write(p, "recovery_all").is_ok() {
            crate::log_info!("factoryreset: {p} written");
            return true;
        }
    }
    false
}

/// Does not return on the device.
pub fn run() {
    if cfg!(not(target_arch = "mips")) {
        crate::log_info!(
            "factoryreset: (build host) would delete {CONFIG_FILE} and {EBOOK_CONFIG_FILE}, write the note and reboot"
        );
        return;
    }
    crate::log_info!("factoryreset: starting the reset");
    if !supported() {
        // The configuration still goes; pairings and networks survive then.
        crate::log_info!(
            "factoryreset: warning, {RECOVERY_SCRIPT} or {RECOVERY_INIT} are missing: only the configuration will be restored"
        );
    }
    crate::audio::player::stop();
    crate::core::logging::suspend_for_usb();
    if let Some(f) = HOOKS.lock().unwrap_or_else(|e| e.into_inner()).release_card {
        f();
    }
    super::clock::shutdown();
    // The card down before the note: this is what keeps the music safe.
    unmount_card();
    for p in [CONFIG_FILE, EBOOK_CONFIG_FILE] {
        if std::fs::remove_file(p).is_ok() {
            crate::log_info!("factoryreset: {p} deleted");
        }
    }
    if !write_flag() {
        crate::log_info!("factoryreset: cannot write the note for the reboot");
    }
    #[cfg(unix)]
    unsafe {
        libc::sync()
    };
    std::thread::sleep(std::time::Duration::from_secs(1));
    sh("reboot");
    std::thread::sleep(std::time::Duration::from_secs(10));
    #[cfg(target_os = "linux")]
    unsafe {
        libc::reboot(libc::RB_AUTOBOOT);
    }
    loop {
        std::thread::sleep(std::time::Duration::from_secs(1));
    }
}

// ---------------------------------------------------------------------------
// The stock firmware's data, on the first start
// ---------------------------------------------------------------------------

/// /data is a link to /usr/data on the device; both walked in case not.
const USER_DATA: [&str; 2] = ["/usr/data", "/data"];
/// The stock player's settings: nothing here writes it.
const STOCK_SETTINGS: &str = "menu_cfg";
/// The mount point, the radios' addresses, and this player's own files.
const KEEP: [&str; 9] = [
    "mnt",
    "macaddr.txt",
    "bt_macaddr.txt",
    "device_config.ini",
    "device_config.ini.tmp",
    "ebook_config.ini",
    "ebook_config.ini.tmp",
    "tidal_session.ini",
    "lastfm.session",
];

#[cfg(unix)]
fn dev_ino(m: &std::fs::Metadata) -> (u64, u64) {
    use std::os::unix::fs::MetadataExt;
    (m.dev(), m.ino())
}

#[cfg(not(unix))]
fn dev_ino(_: &std::fs::Metadata) -> (u64, u64) {
    (0, 0)
}

/// Depth first; files, links and folders only (sockets and FIFOs belong to
/// running daemons); never into another filesystem mounted below.
fn remove_tree(path: &std::path::Path, dev: u64, removed: &mut usize) {
    let Ok(m) = std::fs::symlink_metadata(path) else { return };
    let ft = m.file_type();
    if ft.is_dir() {
        if cfg!(unix) && dev_ino(&m).0 != dev {
            return;
        }
        if let Ok(d) = std::fs::read_dir(path) {
            for e in d.flatten() {
                remove_tree(&e.path(), dev, removed);
            }
        }
        if std::fs::remove_dir(path).is_ok() {
            *removed += 1;
        }
    } else if (ft.is_file() || ft.is_symlink()) && std::fs::remove_file(path).is_ok() {
        *removed += 1;
    }
}

/// Clears `folder` except KEEP; the number of entries removed.
pub fn clear_folder(folder: &str) -> usize {
    let mut removed = 0;
    let Ok(m) = std::fs::metadata(folder) else { return 0 };
    let dev = dev_ino(&m).0;
    if let Ok(d) = std::fs::read_dir(folder) {
        for e in d.flatten() {
            if !KEEP.contains(&e.file_name().to_string_lossy().as_ref()) {
                remove_tree(&e.path(), dev, &mut removed);
            }
        }
    }
    removed
}

/// On the first start only, and only when the stock player's settings are
/// there.
pub fn clear_stock_data(first_start: bool) {
    if !first_start {
        return;
    }
    let mut seen = Vec::new();
    let mut walk = Vec::new();
    let mut stock = false;
    for f in USER_DATA {
        let Some(m) = std::fs::metadata(f).ok().filter(|m| m.is_dir()) else { continue };
        let id = dev_ino(&m);
        if cfg!(unix) && seen.contains(&id) {
            continue; // the same folder by another name
        }
        seen.push(id);
        walk.push(f);
        stock |= std::path::Path::new(&format!("{f}/{STOCK_SETTINGS}")).exists();
    }
    if !stock {
        return;
    }
    let removed: usize = walk.iter().map(|f| clear_folder(f)).sum();
    #[cfg(unix)]
    unsafe {
        libc::sync()
    };
    crate::log_info!("factoryreset: first start over the stock firmware's data: {removed} entries removed");
    let mut c = config::main();
    c.set_bool("system", "stock_data_cleared", true);
    c.save();
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn clears_all_but_kept() {
        let dir = std::env::temp_dir().join(format!("sonix-fr-{}", std::process::id()));
        std::fs::create_dir_all(dir.join("menu_cfg/sub")).unwrap();
        std::fs::create_dir_all(dir.join("mnt/sd_0")).unwrap();
        std::fs::write(dir.join("menu_cfg/sub/x"), b"1").unwrap();
        std::fs::write(dir.join("macaddr.txt"), b"1").unwrap();
        std::fs::write(dir.join("old.db"), b"1").unwrap();
        let n = clear_folder(dir.to_str().unwrap());
        assert_eq!(n, 4); // x, sub, menu_cfg, old.db
        assert!(dir.join("mnt/sd_0").exists() && dir.join("macaddr.txt").exists());
        assert!(!dir.join("menu_cfg").exists() && !dir.join("old.db").exists());
        std::fs::remove_dir_all(&dir).ok();
    }
}
