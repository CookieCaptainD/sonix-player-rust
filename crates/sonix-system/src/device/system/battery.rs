//! The battery, read the way the stock player does: walk
//! /sys/class/power_supply and sort the entries by `type`. Battery -> capacity
//! (and status), anything else -> online, i.e. a charger is plugged in.

use std::sync::atomic::{AtomicBool, Ordering::Relaxed};
use std::sync::Mutex;

const POWER_SUPPLY_DIR: &str = "/sys/class/power_supply";

/// Override files: let the status bar be worked on without a device.
#[derive(Clone, Debug, Default)]
pub struct Config {
    pub capacity_file: Option<String>,
    /// "Charging", "Discharging", "Full", "Not charging".
    pub status_file: Option<String>,
}

struct Cache {
    cfg: Option<Config>,
    percent: String,
    charging: bool,
    /// Which supply the level came from.
    source: String,
    logged: bool,
    source_logged: bool,
}

static C: Mutex<Cache> = Mutex::new(Cache { cfg: None, percent: String::new(), charging: false, source: String::new(), logged: false, source_logged: false });
static SUPPRESSED: AtomicBool = AtomicBool::new(false);

fn c() -> std::sync::MutexGuard<'static, Cache> {
    C.lock().unwrap_or_else(|e| e.into_inner())
}

pub fn set_config(cfg: Config) {
    c().cfg = Some(cfg);
}

fn line(path: &str) -> Option<String> {
    std::fs::read_to_string(path).ok().map(|t| t.split(['\r', '\n']).next().unwrap_or("").to_string())
}

fn node(name: &str, n: &str) -> Option<String> {
    line(&format!("{POWER_SUPPLY_DIR}/{name}/{n}"))
}

fn atoi(s: &str) -> i64 {
    let t = s.trim_start();
    let end = t.char_indices().find(|&(i, ch)| !(ch.is_ascii_digit() || (i == 0 && ch == '-'))).map_or(t.len(), |x| x.0);
    t[..end].parse().unwrap_or(0)
}

/// `capacity`, or POWER_SUPPLY_CAPACITY= in `uevent`; -1 with neither.
fn read_capacity(name: &str) -> i32 {
    if let Some(t) = node(name, "capacity").filter(|t| t.as_bytes().first().is_some_and(u8::is_ascii_digit)) {
        return atoi(&t).clamp(0, 100) as i32;
    }
    let Ok(ue) = std::fs::read_to_string(format!("{POWER_SUPPLY_DIR}/{name}/uevent")) else { return -1 };
    ue.find("POWER_SUPPLY_CAPACITY=").map_or(-1, |at| atoi(&ue[at + 22..]).clamp(0, 100) as i32)
}

fn supplies() -> Vec<String> {
    std::fs::read_dir(POWER_SUPPLY_DIR).map(|d| d.flatten().map(|e| e.file_name().to_string_lossy().into_owned()).filter(|n| !n.starts_with('.')).collect()).unwrap_or_default()
}

fn log_power_supplies() {
    if std::fs::read_dir(POWER_SUPPLY_DIR).is_err() {
        crate::log_err!("battery: {POWER_SUPPLY_DIR} does not exist");
        return;
    }
    for s in supplies() {
        let g = |n: &str, d: &str| node(&s, n).unwrap_or_else(|| d.into());
        crate::log_info!("battery: {s:<20} type={:<10} capacity={:<4} status={:<12} online={}", g("type", "?"), g("capacity", "-"), g("status", "-"), g("online", "-"));
    }
}

/// (percent or -1, charging, source). A second battery node that answers
/// every read with zero must not win over a real level.
fn scan() -> (i32, bool, String) {
    let (mut percent, mut charging, mut source) = (-1, false, String::new());
    for s in supplies() {
        let Some(ty) = node(&s, "type") else { continue };
        if ty == "Battery" {
            let v = read_capacity(&s);
            if (v > 0 && percent <= 0) || (v == 0 && percent < 0) {
                percent = v;
                source = s.clone();
            }
            if node(&s, "status").is_some_and(|st| st == "Charging" || st == "Full") {
                charging = true;
            }
        } else if node(&s, "online").is_some_and(|o| o.starts_with('1')) {
            charging = true;
        }
    }
    (percent, charging, source)
}

/// Re-reads the level and charging state into the cache.
pub fn sync_from_sysfs() {
    let cfg = c().cfg.clone().unwrap_or_default();
    if let Some(cap) = &cfg.capacity_file {
        // "Full" is NOT charging here: the icon and LED would stay red.
        let charging = cfg.status_file.as_deref().and_then(line).is_some_and(|s| s == "Charging");
        let percent = line(cap).unwrap_or_else(|| "!!".into());
        let mut k = c();
        k.charging = charging;
        k.percent = percent;
        return;
    }
    if !std::mem::replace(&mut c().logged, true) {
        log_power_supplies();
    }
    let (percent, charging, source) = scan();
    let mut k = c();
    if percent >= 0 {
        k.source = source;
        if !std::mem::replace(&mut k.source_logged, true) {
            crate::log_info!("battery: reading level from '{}'", k.source);
        }
    }
    k.charging = charging;
    k.percent = if percent < 0 { "!!".into() } else { percent.to_string() };
}

/// The level as text, "!!" when unknown.
pub fn percent_text() -> String {
    let k = c();
    if k.percent.is_empty() {
        "!!".into()
    } else {
        k.percent.clone()
    }
}

/// The charger plugged in, unless something deliberately stopped it.
pub fn charging() -> bool {
    c().charging && !SUPPRESSED.load(Relaxed)
}

/// DAC mode with charging off: what the user is told follows the choice.
pub fn suppress_charging(suppressed: bool) {
    SUPPRESSED.store(suppressed, Relaxed);
}

/// The cell's voltage in millivolts, -1 when the supply does not say.
pub fn millivolts() -> i32 {
    let k = c();
    if k.cfg.as_ref().is_some_and(|c| c.capacity_file.is_some()) || k.source.is_empty() {
        return -1;
    }
    let source = k.source.clone();
    drop(k);
    match node(&source, "voltage_now").filter(|t| t.as_bytes().first().is_some_and(u8::is_ascii_digit)) {
        Some(t) if atoi(&t) > 0 => (atoi(&t) / 1000) as i32,
        _ => -1,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn override_files() {
        let dir = std::env::temp_dir().join(format!("sonix-batt-{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        let cap = dir.join("cap");
        let st = dir.join("status");
        std::fs::write(&cap, "57\n").unwrap();
        std::fs::write(&st, "Full\n").unwrap();
        set_config(Config { capacity_file: Some(cap.to_string_lossy().into()), status_file: Some(st.to_string_lossy().into()) });
        sync_from_sysfs();
        assert_eq!(percent_text(), "57");
        assert!(!charging());
        std::fs::write(&st, "Charging").unwrap();
        sync_from_sysfs();
        assert!(charging());
        suppress_charging(true);
        assert!(!charging());
        suppress_charging(false);
        assert_eq!(millivolts(), -1);
        let _ = std::fs::remove_dir_all(dir);
    }
}
