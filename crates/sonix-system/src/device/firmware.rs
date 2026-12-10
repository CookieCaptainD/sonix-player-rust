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
    /// Before recovery is armed: the screen out, the streaming caches and
    /// DLNA cleared, the card released for shutdown.
    pub before_update: Option<fn()>,
}

static HOOKS: Mutex<Hooks> = Mutex::new(Hooks { before_update: None });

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
    find_in_dir(&super::sd_root()?, &update_stem()?)
}

/// The part of the model name that survives every image build: "HiBy R1" and
/// "HiBy R3", from "HiBy R1" and "HiBy R3 Pro II". The stock R3 image spells
/// it "HiBy R3PROII", so the full name would miss a stock image and refuse a
/// legitimate rollback.
fn model_marker(name: &str) -> String {
    let mut parts = name.splitn(3, ' ');
    let first = parts.next().unwrap_or(name);
    let Some(second) = parts.next() else { return name.to_string() };
    format!("{first} {second}")
}

/// Case-insensitive search across chunk boundaries. An image is tens of
/// megabytes, so it is read a piece at a time; the last needle.len()-1 bytes
/// stay in the buffer to catch a name split between two reads.
fn file_contains(path: &str, needle: &str) -> bool {
    use std::io::Read;
    let needle = needle.as_bytes();
    if needle.is_empty() {
        return false;
    }
    let Ok(mut f) = std::fs::File::open(path) else { return false };
    let mut buf = [0u8; 8192];
    let mut have = 0usize;
    loop {
        let n = match f.read(&mut buf[have..]) {
            Ok(0) | Err(_) => break,
            Ok(n) => n,
        };
        have += n;
        let mut i = 0usize;
        while i + needle.len() <= have {
            if buf[i..i + needle.len()]
                .iter()
                .zip(needle.iter())
                .all(|(a, b)| a.to_ascii_lowercase() == b.to_ascii_lowercase())
            {
                return true;
            }
            i += 1;
        }
        if have < needle.len() - 1 {
            break;
        }
        let keep = needle.len() - 1;
        buf.copy_within(have - keep..have, 0);
        have = keep;
    }
    false
}

/// Checks an image before recovery is armed. The file name must be this
/// model's, and the image must carry this model's name in its payload: the
/// recovery kernel flashes whatever it is handed, so a wrong image renamed to
/// the right file name would otherwise brick the player.
pub fn update_model_check(path: &str) -> super::ota::Outcome {
    use super::ota::Outcome;
    if path.is_empty() {
        return Outcome::ModelMismatch;
    }
    let Some(stem) = update_stem() else { return Outcome::NoModel };
    let base = std::path::Path::new(path)
        .file_name()
        .and_then(|n| n.to_str())
        .unwrap_or(path);
    let wanted = format!("{stem}.upt");
    if !base.eq_ignore_ascii_case(&wanted) {
        return Outcome::ModelMismatch;
    }
    let Some(model) = sysinfo::model() else { return Outcome::NoModel };
    if model.name.is_empty() {
        return Outcome::NoModel;
    }
    let marker = model_marker(model.name);
    if file_contains(path, &marker) { Outcome::Ok } else { Outcome::ModelMismatch }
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

    #[test]
    fn model_marker_keeps_first_two_words() {
        assert_eq!(model_marker("HiBy R1"), "HiBy R1");
        assert_eq!(model_marker("HiBy R3 Pro II"), "HiBy R3");
        assert_eq!(model_marker("Single"), "Single");
    }

    #[test]
    fn file_contains_finds_marker_across_chunk_boundary() {
        let dir = std::env::temp_dir().join(format!("sonix-fw-marker-{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        let path = dir.join("img.upt");
        let mut bytes = vec![b'x'; 8190];
        bytes.extend_from_slice(b"HiBy R3PROII");
        bytes.extend_from_slice(&[b'y'; 32]);
        std::fs::write(&path, &bytes).unwrap();
        let p = path.to_str().unwrap();
        assert!(file_contains(p, "HiBy R3"));
        assert!(file_contains(p, "hiby r3proii"));
        assert!(!file_contains(p, "HiBy R1"));
        std::fs::remove_dir_all(&dir).ok();
    }
}
