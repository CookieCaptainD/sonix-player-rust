//! `src/system/device/sysinfo.c`: the versions and the model, read from
//! `components/system-info.json` (written by whoever packs the firmware, so a
//! new build number needs no rebuild), the space on the card, and the serial.

use crate::core::respath::SONIX_RESOURCE_DIR;
use std::sync::{Mutex, OnceLock};

/// What differs between the players this binary knows how to be.
#[derive(Debug, PartialEq, Eq)]
pub struct Model {
    /// As written in system-info.json.
    pub name: &'static str,
    pub panel_width: i32,
    pub panel_height: i32,
    /// "<stem>.upt" is the update file this player accepts.
    pub update_stem: &'static str,
    /// What the number on the box starts with.
    pub serial_prefix: &'static str,
    /// Charged by the AXP2101 alone, no MP2731 (axpcharge).
    pub pmic_charger: bool,
    /// One CS43131, 3.5 mm only, no HBC3000 (alsa_controls).
    pub cs43131: bool,
    /// The touch controller can wake the screen.
    pub tap_wake: bool,
    /// Every button on the right flank.
    pub one_flank: bool,
    /// KEY_NEXTSONG is the upper skip key, not next.
    pub media_keys_swapped: bool,
}

pub static MODELS: [Model; 2] = [
    Model {
        name: "HiBy R3 Pro II",
        panel_width: 480,
        panel_height: 720,
        update_stem: "r3proii",
        serial_prefix: "R3PII",
        pmic_charger: false,
        cs43131: false,
        tap_wake: true,
        one_flank: false,
        media_keys_swapped: true,
    },
    Model {
        name: "HiBy R1",
        panel_width: 480,
        panel_height: 800,
        update_stem: "r1",
        serial_prefix: "R1",
        pmic_charger: true,
        cs43131: true,
        tap_wake: false,
        one_flank: true,
        media_keys_swapped: false,
    },
];

#[derive(Clone, Default, Debug, PartialEq, Eq)]
pub struct Versions {
    pub os_version: String,
    pub build_version: String,
    pub device_name: String,
    pub dac_info: String,
    /// "owner/name" of the repository the update from the internet looks in.
    pub ota_repo: String,
}

static INFO: Mutex<Versions> = Mutex::new(Versions {
    os_version: String::new(),
    build_version: String::new(),
    device_name: String::new(),
    dac_info: String::new(),
    ota_repo: String::new(),
});

fn info() -> std::sync::MutexGuard<'static, Versions> {
    INFO.lock().unwrap_or_else(|e| e.into_inner())
}

/// A miniature reader on purpose: "key" (any case -- the key is typed by
/// hand), a colon, a string. On anything unexpected the field stays empty.
fn string_field(text: &str, key: &str) -> String {
    let quoted = format!("\"{key}\"").to_ascii_lowercase();
    let lower = text.to_ascii_lowercase();
    let Some(at) = lower.find(&quoted) else { return String::new() };
    let rest = text[at + quoted.len()..].trim_start();
    let Some(rest) = rest.strip_prefix(':') else { return String::new() };
    let Some(rest) = rest.trim_start().strip_prefix('"') else { return String::new() };
    rest.find('"').map_or(String::new(), |end| rest[..end].to_string())
}

pub fn parse(text: &str) -> Versions {
    Versions {
        os_version: string_field(text, "OS_version"),
        build_version: string_field(text, "Build_version"),
        device_name: string_field(text, "device-name"),
        dac_info: string_field(text, "dac-info"),
        ota_repo: string_field(text, "ota-repo"),
    }
}

/// Rereads the file; called once at startup. A missing file is not an error.
pub fn load() {
    let path = format!("{SONIX_RESOURCE_DIR}/components/system-info.json");
    let Ok(mut bytes) = std::fs::read(&path) else {
        crate::log_info!("sysinfo: {path} missing, versions not available");
        *info() = Versions::default();
        return;
    };
    bytes.truncate(1023); // a handful of lines; anything longer is not the file
    let v = parse(&String::from_utf8_lossy(&bytes));
    *info() = v.clone();
    {
        crate::log_info!(
            "sysinfo: device '{}' ({}), system '{}', build '{}'",
            v.device_name,
            if model().is_some() { "known" } else { "NOT a model this build knows" },
            v.os_version,
            v.build_version
        );
    }
}

pub fn versions() -> Versions {
    info().clone()
}

/// Sets what load() would read, for a host without the file.
pub fn set_versions(v: Versions) {
    *info() = v;
}

/// The entry for the name in the file (any case: "Hiby R1" is "HiBy R1").
/// None when the file says nothing or names a player this binary does not
/// know -- not a failure to paper over.
pub fn model() -> Option<&'static Model> {
    model_named(&info().device_name)
}

pub fn model_named(name: &str) -> Option<&'static Model> {
    (!name.is_empty()).then(|| MODELS.iter().find(|m| m.name.eq_ignore_ascii_case(name))).flatten()
}

/// The entry whose panel is exactly width x height, for sizing the interface
/// when the file names no model.
pub fn model_by_panel(width: i32, height: i32) -> Option<&'static Model> {
    MODELS.iter().find(|m| m.panel_width == width && m.panel_height == height)
}

#[derive(Clone, Copy, Default, Debug, PartialEq, Eq)]
pub struct Storage {
    pub total: u64,
    pub used: u64,
    /// Available to this process, reserved blocks not counted.
    pub free: u64,
    /// 0..100, rounded.
    pub used_percent: i32,
}

/// The card mounted at `root`; None without one.
#[cfg(unix)]
pub fn sd_usage(root: &str) -> Option<Storage> {
    let c = std::ffi::CString::new(root).ok()?;
    let mut st: libc::statvfs = unsafe { std::mem::zeroed() };
    if unsafe { libc::statvfs(c.as_ptr(), &mut st) } != 0 {
        return None;
    }
    // f_frsize is the unit f_blocks counts in; some leave it at zero.
    let unit = if st.f_frsize != 0 { st.f_frsize as u64 } else { st.f_bsize as u64 };
    storage_from(st.f_blocks as u64, st.f_bfree as u64, st.f_bavail as u64, unit)
}

#[cfg(not(unix))]
pub fn sd_usage(_root: &str) -> Option<Storage> {
    None
}

#[cfg_attr(not(unix), allow(dead_code))]
/// "Free" is f_bavail, what can really be used; "used" against f_bfree, or
/// the figures would not add up to the total.
fn storage_from(blocks: u64, bfree: u64, bavail: u64, unit: u64) -> Option<Storage> {
    if unit == 0 || blocks == 0 {
        return None;
    }
    let total = blocks * unit;
    let used = total.saturating_sub(bfree * unit).min(total);
    Some(Storage { total, used, free: bavail * unit, used_percent: ((used * 100 + total / 2) / total).min(100) as i32 })
}

/// "12.3 GB", "512 MB", "48 KB": the same string in every language.
pub fn format_size(bytes: u64) -> String {
    const KB: u64 = 1024;
    const MB: u64 = KB * 1024;
    const GB: u64 = MB * 1024;
    if bytes >= GB {
        format!("{}.{} GB", bytes / GB, (bytes % GB) * 10 / GB)
    } else if bytes >= MB {
        format!("{} MB", (bytes + MB / 2) / MB)
    } else {
        format!("{} KB", (bytes + KB / 2) / KB)
    }
}

/// The model's prefix plus the first eight hex digits of a "CHIP_ID: ..."
/// line, upper case: exactly the number on the box.
pub fn serial_from_chip_id(prefix: &str, line: &str) -> Option<String> {
    let hex = line.split_once(':').map_or(line, |(_, h)| h).trim_start_matches([' ', '\t']);
    let id: String = hex.chars().take_while(char::is_ascii_hexdigit).take(8).collect();
    (id.len() == 8).then(|| format!("{prefix}{}", id.to_ascii_uppercase()))
}

/// The serial number, "" on the host or for an unknown model. Read once:
/// efuses are burned at the factory.
pub fn serial_number() -> &'static str {
    static SERIAL: OnceLock<String> = OnceLock::new();
    SERIAL.get_or_init(|| {
        let Some(m) = model() else { return String::new() };
        std::fs::read_to_string("/proc/jz/efuse/efuse_chip_id")
            .ok()
            .and_then(|s| serial_from_chip_id(m.serial_prefix, s.lines().next().unwrap_or("")))
            .unwrap_or_default()
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn file_and_models() {
        let v = parse(
            "{\n \"device-name\" : \"Hiby R1\",\n \"os_version\": \"1.0\",\n \"Build_version\": \"182\",\n \"dac-info\": 5 }",
        );
        assert_eq!(v.device_name, "Hiby R1");
        assert_eq!(v.os_version, "1.0");
        assert_eq!(v.build_version, "182");
        assert_eq!(v.dac_info, "");
        assert_eq!(model_named(&v.device_name).unwrap().update_stem, "r1");
        assert!(model_named("HiBy R4").is_none());
        assert_eq!(model_by_panel(480, 720).unwrap().serial_prefix, "R3PII");
    }

    #[test]
    fn sizes_and_serial() {
        assert_eq!(format_size(48 * 1024), "48 KB");
        assert_eq!(format_size(512 * 1024 * 1024), "512 MB");
        assert_eq!(format_size(63_251_000_000), "58.9 GB");
        let s = storage_from(1000, 400, 350, 4096).unwrap();
        assert_eq!((s.used, s.free, s.used_percent), (600 * 4096, 350 * 4096, 60));
        assert_eq!(
            serial_from_chip_id("R3PII", "CHIP_ID: 90a70a428496c4012f146c0404000001").as_deref(),
            Some("R3PII90A70A42")
        );
        assert_eq!(serial_from_chip_id("R1", "CHIP_ID: 90a7"), None);
    }
}
