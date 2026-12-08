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
    let path = find_in_dir(&super::sd_root()?, &update_stem()?)?;
    if let Err(reason) = check_bad_block_reserve(&path) {
        crate::log_err!("firmware: refusing {path}: {reason}");
        return None;
    }
    Some(path)
}

const ROOTFS_PARTITION: u64 = 0x2d00000;
const KERNEL_PARTITION: u64 = 0x500000;
const ERASE_BLOCK: u64 = 0x20000;
const ROOTFS_RESERVE_PEB: u64 = 8;
const KERNEL_RESERVE_PEB: u64 = 4;

fn max_payload_bytes(partition: u64, reserve_peb: u64) -> u64 {
    partition.saturating_sub(reserve_peb.saturating_mul(ERASE_BLOCK))
}

/// Refuse an image that leaves no room for NAND bad blocks. The OTA updater
/// erases the partition before it writes, so a rootfs that only just fits
/// bricks the device on the first bad block.
fn check_bad_block_reserve(path: &str) -> Result<(), String> {
    let (kernel, rootfs) = parse_ota_sizes(path)
        .ok_or_else(|| "cannot read image sizes from ota_update.in".to_string())?;
    let rootfs_max = max_payload_bytes(ROOTFS_PARTITION, ROOTFS_RESERVE_PEB);
    if rootfs > rootfs_max {
        return Err(format!(
            "rootfs ({rootfs} bytes) exceeds budget ({rootfs_max} bytes, {ROOTFS_RESERVE_PEB} reserve blocks)"
        ));
    }
    let kernel_max = max_payload_bytes(KERNEL_PARTITION, KERNEL_RESERVE_PEB);
    if kernel > kernel_max {
        return Err(format!(
            "kernel ({kernel} bytes) exceeds budget ({kernel_max} bytes, {KERNEL_RESERVE_PEB} reserve blocks)"
        ));
    }
    Ok(())
}

/// The rootfs/kernel sizes declared in ota_update.in inside the .upt ISO.
/// Scans the file bytes; the text is stored as plain ISO9660 file content.
fn parse_ota_sizes(path: &str) -> Option<(u64, u64)> {
    use std::io::Read;
    let mut f = std::fs::File::open(path).ok()?;
    let mut buf = [0u8; 65536];
    let mut over: Vec<u8> = Vec::new();
    let mut kernel: Option<u64> = None;
    let mut rootfs: Option<u64> = None;
    let mut cur_type: Option<u8> = None; // 1=kernel, 2=rootfs
    loop {
        let n = f.read(&mut buf).ok()?;
        let mut data = Vec::with_capacity(over.len() + n + 1);
        data.extend_from_slice(&over);
        data.extend_from_slice(&buf[..n]);
        if n == 0 {
            if data.is_empty() {
                break;
            }
            data.push(b'\n'); // terminate a final token at EOF
        }
        let (k, r, ct) = scan_ota_sizes_chunk(&data, kernel, rootfs, cur_type);
        kernel = k;
        rootfs = r;
        cur_type = ct;
        if kernel.is_some() && rootfs.is_some() {
            return Some((kernel.unwrap(), rootfs.unwrap()));
        }
        if n == 0 {
            break;
        }
        let keep = 128.min(data.len());
        over = data[data.len() - keep..].to_vec();
    }
    match (kernel, rootfs) {
        (Some(k), Some(r)) => Some((k, r)),
        _ => None,
    }
}

fn scan_ota_sizes_chunk(
    data: &[u8],
    mut kernel: Option<u64>,
    mut rootfs: Option<u64>,
    mut cur_type: Option<u8>,
) -> (Option<u64>, Option<u64>, Option<u8>) {
    let mut pos = 0usize;
    while pos < data.len() {
        if data[pos..].starts_with(b"img_type=") {
            let start = pos + 9;
            let Some(val) = read_token(&data[start..]) else {
                break;
            };
            cur_type = match val {
                b"kernel" => Some(1),
                b"rootfs" => Some(2),
                _ => None,
            };
            pos = start + val.len();
        } else if data[pos..].starts_with(b"img_size=") {
            let start = pos + 9;
            let Some(val) = read_token(&data[start..]) else {
                break;
            };
            if !val.is_empty() {
                if let Some(size) = parse_u64_ascii(val) {
                    match cur_type {
                        Some(1) => kernel = Some(size),
                        Some(2) => rootfs = Some(size),
                        _ => {}
                    }
                }
            }
            pos = start + val.len();
        } else {
            pos += 1;
        }
        if kernel.is_some() && rootfs.is_some() {
            return (kernel, rootfs, cur_type);
        }
    }
    (kernel, rootfs, cur_type)
}

fn read_token(data: &[u8]) -> Option<&[u8]> {
    data.iter()
        .position(|&b| b == b'\n' || b == b'\r' || b == 0 || b == b' ')
        .map(|end| &data[..end])
}

fn parse_u64_ascii(data: &[u8]) -> Option<u64> {
    if data.is_empty() || data.len() > 20 {
        return None;
    }
    let mut v: u64 = 0;
    for &b in data {
        if !b.is_ascii_digit() {
            return None;
        }
        v = v.checked_mul(10)?.checked_add((b - b'0') as u64)?;
    }
    Some(v)
}

/// Arms recovery and reboots into it; does not return on the device. Only
/// logs elsewhere: writing /dev/mtd5 on a developer's machine is not a
/// mistake worth being able to make.
pub fn update_start() {
    if cfg!(not(target_arch = "mips")) {
        crate::log_info!("firmware: (host build) would arm recovery and reboot");
        return;
    }
    // Refuse images without room for NAND bad blocks before arming recovery.
    if let (Some(root), Some(stem)) = (super::sd_root(), update_stem()) {
        if let Some(path) = find_in_dir(&root, &stem) {
            if let Err(reason) = check_bad_block_reserve(&path) {
                crate::log_err!("firmware: refusing update {path}: {reason}");
                return;
            }
        }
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
    fn refuses_rootfs_without_bad_block_reserve() {
        let dir = std::env::temp_dir().join(format!("sonix-fw-res-{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        // 1 block free: fits nominal partition but leaves no reserve (issue-147 case).
        let rootfs = ROOTFS_PARTITION - ERASE_BLOCK;
        let kernel = KERNEL_PARTITION - 10 * ERASE_BLOCK;
        let fake = format!(
            "img_type=kernel\nimg_name=xImage\nimg_size={kernel}\nimg_md5=x\nimg_type=rootfs\nimg_name=rootfs.squashfs\nimg_size={rootfs}\nimg_md5=y\n"
        );
        let path = dir.join("r1.upt");
        std::fs::write(&path, fake).unwrap();
        let err = check_bad_block_reserve(path.to_str().unwrap()).unwrap_err();
        assert!(err.contains("rootfs"));
        assert!(err.contains("reserve"));
        std::fs::remove_dir_all(&dir).ok();
    }

    #[test]
    fn accepts_image_with_bad_block_reserve() {
        let dir = std::env::temp_dir().join(format!("sonix-fw-ok-{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        // 19 free blocks, like the 1.3.0 image in the PR.
        let rootfs = ROOTFS_PARTITION - 19 * ERASE_BLOCK;
        let kernel = KERNEL_PARTITION - 10 * ERASE_BLOCK;
        let fake = format!("img_type=kernel\nimg_size={kernel}\nimg_type=rootfs\nimg_size={rootfs}\n");
        let path = dir.join("r1.upt");
        std::fs::write(&path, fake).unwrap();
        assert!(check_bad_block_reserve(path.to_str().unwrap()).is_ok());
        std::fs::remove_dir_all(&dir).ok();
    }
}
