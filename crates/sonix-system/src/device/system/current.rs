//! The battery current, for the Power page's live readout.
//!
//! What the kernel offers differs per player, so the supplies under
//! /sys/class/power_supply are asked in order of trust:
//!
//! 1. `current_now` (ABI: µA). A driver that reports mA (some vendor ones
//!    do) is recognised by the magnitude: a player never draws less than
//!    10 mA, so anything under 5000 is taken as mA.
//! 2. `power_now` (µW) divided by `voltage_now` (µV).
//! 3. An estimate: `time_to_empty_now` / `_avg` (seconds) against the charge
//!    left, `charge_now` (µAh) or `capacity` % of `charge_full` /
//!    `charge_full_design`, else of `[power] battery_mah`.
//!
//! The sign of `current_now` is not consistent between drivers; `status`
//! decides it: discharging is positive, charging negative.
//!
//! The R1's gauges (AXP2101 PMIC, CW2015) measure voltage only; the CW2015
//! works out a remaining run time, so the R1 is expected to land on (3) --
//! the readout says "estimate" there. Nothing here runs unless asked: the
//! page reads it every few seconds while it is on screen.

use std::path::Path;

const POWER_SUPPLY_DIR: &str = "/sys/class/power_supply";

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Source {
    CurrentNow,
    PowerNow,
    /// Derived from the gauge's remaining run time: coarse, and slow to
    /// follow a change.
    Estimate,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Reading {
    /// Positive: the battery discharging; negative: charging.
    pub ma: i32,
    pub source: Source,
}

/// The values of one supply that matter here, as the files say them.
#[derive(Clone, Debug, Default, PartialEq)]
pub struct Supply {
    pub status: Option<String>,
    pub current_now: Option<i64>,
    pub power_now: Option<i64>,
    pub voltage_now: Option<i64>,
    pub time_to_empty: Option<i64>,
    pub charge_now: Option<i64>,
    pub charge_full: Option<i64>,
    pub capacity: Option<i64>,
}

fn num(t: &str) -> Option<i64> {
    t.trim().parse().ok()
}

impl Supply {
    /// Reads `dir`'s files; a file the driver does not have stays None.
    pub fn read(dir: &Path) -> Supply {
        let f = |n: &str| std::fs::read_to_string(dir.join(n)).ok();
        let n = |name: &str| f(name).and_then(|t| num(&t));
        Supply {
            status: f("status").map(|t| t.trim().to_owned()),
            current_now: n("current_now").or_else(|| n("current_avg")),
            power_now: n("power_now").or_else(|| n("power_avg")),
            voltage_now: n("voltage_now").or_else(|| n("voltage_avg")),
            time_to_empty: n("time_to_empty_now").or_else(|| n("time_to_empty_avg")),
            charge_now: n("charge_now"),
            charge_full: n("charge_full").or_else(|| n("charge_full_design")),
            capacity: n("capacity"),
        }
    }
}

/// +1 discharging, -1 charging, 0 unknown.
fn direction(status: Option<&str>) -> i32 {
    match status {
        Some("Discharging") | Some("Not charging") => 1,
        Some("Charging") => -1,
        _ => 0,
    }
}

/// µA (or mA, by magnitude) to signed mA.
pub fn ma_from_current(raw: i64, status: Option<&str>) -> i32 {
    let ma = if raw.abs() < 5000 { raw.abs() } else { raw.abs() / 1000 } as i32;
    match direction(status) {
        0 => {
            // No status: the kernel ABI says negative is discharging.
            let s = if raw < 0 { 1 } else { -1 };
            s * ma
        }
        d => d * ma,
    }
}

/// The reading `s` allows; `battery_mah` stands in for a missing full charge.
pub fn reading_of(s: &Supply, battery_mah: i64) -> Option<Reading> {
    let st = s.status.as_deref();
    // "Full" with the cable in: nothing flows either way worth showing.
    if let Some(c) = s.current_now.filter(|&c| c != 0 || st == Some("Full")) {
        return Some(Reading { ma: ma_from_current(c, st), source: Source::CurrentNow });
    }
    if let (Some(p), Some(v)) = (s.power_now.filter(|&p| p != 0), s.voltage_now.filter(|&v| v > 1_000_000)) {
        let ma = (p.abs() * 1000 / v) as i32;
        let d = if direction(st) == -1 { -1 } else { 1 };
        return Some(Reading { ma: d * ma, source: Source::PowerNow });
    }
    // The run time only means something while discharging.
    if direction(st) == 1 {
        let tte = s.time_to_empty.filter(|&t| t > 0)?;
        let left_uah = match (s.charge_now, s.charge_full, s.capacity) {
            (Some(n), _, _) if n > 0 => n,
            (_, Some(f), Some(c)) if f > 0 => f * c.clamp(0, 100) / 100,
            (_, _, Some(c)) if battery_mah > 0 => battery_mah * 1000 * c.clamp(0, 100) / 100,
            _ => return None,
        };
        let ma = (left_uah * 3600 / tte / 1000) as i32;
        return Some(Reading { ma, source: Source::Estimate });
    }
    None
}

fn battery_dirs(root: &Path) -> Vec<std::path::PathBuf> {
    let Ok(d) = std::fs::read_dir(root) else { return Vec::new() };
    let mut v: Vec<_> = d
        .flatten()
        .map(|e| e.path())
        .filter(|p| std::fs::read_to_string(p.join("type")).is_ok_and(|t| t.trim() == "Battery"))
        .collect();
    v.sort();
    v
}

/// The best reading any battery supply under `root` gives.
pub fn read_at(root: &Path, battery_mah: i64) -> Option<Reading> {
    let rank = |r: &Reading| match r.source {
        Source::CurrentNow => 0,
        Source::PowerNow => 1,
        Source::Estimate => 2,
    };
    battery_dirs(root).iter().filter_map(|d| reading_of(&Supply::read(d), battery_mah)).min_by_key(rank)
}

/// The device's reading; the first call logs every battery supply's files,
/// so the log tells what this kernel exposes.
pub fn read() -> Option<Reading> {
    static LOGGED: std::sync::Once = std::sync::Once::new();
    let root = Path::new(POWER_SUPPLY_DIR);
    LOGGED.call_once(|| {
        for d in battery_dirs(root) {
            crate::log_info!("current: {} {:?}", d.display(), Supply::read(&d));
        }
    });
    let mah = crate::core::config::main().get_int("power", "battery_mah", 0);
    read_at(root, mah)
}

/// An exponential average that weighs by the time between samples, so the
/// page's period does not change what the average means.
#[derive(Clone, Copy, Debug, Default)]
pub struct Average {
    value: Option<f32>,
}

impl Average {
    /// Time constant: about a minute of history.
    pub const TAU_S: f32 = 60.0;
    pub const NEW: Average = Average { value: None };

    pub fn add(&mut self, ma: i32, dt_s: f32) -> i32 {
        let x = ma as f32;
        let v = match self.value {
            // A switch between charging and discharging starts over.
            // dt/(tau+dt) instead of 1-exp(-dt/tau): no libm call (expf is
            // one of the symbols check-abi has to keep under GLIBC_2.22).
            Some(v) if (v < 0.0) == (x < 0.0) => {
                let dt = dt_s.max(0.0);
                v + (x - v) * (dt / (Self::TAU_S + dt))
            }
            _ => x,
        };
        self.value = Some(v);
        v.round() as i32
    }

    pub fn reset(&mut self) {
        self.value = None;
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn units_and_sign() {
        assert_eq!(ma_from_current(123_456, Some("Discharging")), 123);
        assert_eq!(ma_from_current(-123_456, Some("Discharging")), 123);
        assert_eq!(ma_from_current(450_000, Some("Charging")), -450);
        assert_eq!(ma_from_current(-450_000, Some("Charging")), -450);
        assert_eq!(ma_from_current(87, Some("Discharging")), 87); // a driver in mA
        assert_eq!(ma_from_current(-90_000, None), 90);
        assert_eq!(ma_from_current(90_000, None), -90);
    }

    #[test]
    fn power_then_estimate() {
        let s = Supply { status: Some("Discharging".into()), power_now: Some(370_000), voltage_now: Some(3_700_000), ..Default::default() };
        assert_eq!(reading_of(&s, 0), Some(Reading { ma: 100, source: Source::PowerNow }));
        // 50 % of 1000 mAh in 5 h: 100 mA.
        let s = Supply { status: Some("Discharging".into()), time_to_empty: Some(5 * 3600), capacity: Some(50), ..Default::default() };
        assert_eq!(reading_of(&s, 1000), Some(Reading { ma: 100, source: Source::Estimate }));
        assert_eq!(reading_of(&s, 0), None);
        let s = Supply { charge_full: Some(2_000_000), ..s };
        assert_eq!(reading_of(&s, 0).unwrap().ma, 200);
        // No run time while charging.
        let s = Supply { status: Some("Charging".into()), ..s };
        assert_eq!(reading_of(&s, 1000), None);
    }

    #[test]
    fn sysfs_tree() {
        let root = std::env::temp_dir().join(format!("sonix-current-{}", std::process::id()));
        let bat = root.join("battery");
        let usb = root.join("usb");
        std::fs::create_dir_all(&bat).unwrap();
        std::fs::create_dir_all(&usb).unwrap();
        std::fs::write(usb.join("type"), "USB\n").unwrap();
        std::fs::write(usb.join("current_now"), "500000\n").unwrap();
        std::fs::write(bat.join("type"), "Battery\n").unwrap();
        std::fs::write(bat.join("status"), "Discharging\n").unwrap();
        std::fs::write(bat.join("capacity"), "80\n").unwrap();
        std::fs::write(bat.join("time_to_empty_now"), "28800\n").unwrap();
        assert_eq!(read_at(&root, 1200), Some(Reading { ma: 120, source: Source::Estimate }));
        std::fs::write(bat.join("current_now"), "-95000\n").unwrap();
        assert_eq!(read_at(&root, 1200), Some(Reading { ma: 95, source: Source::CurrentNow }));
        let _ = std::fs::remove_dir_all(root);
    }

    #[test]
    fn average_follows_with_time() {
        let mut a = Average::default();
        assert_eq!(a.add(100, 2.0), 100);
        let v = a.add(200, Average::TAU_S);
        assert_eq!(v, 150); // half way after one time constant
        assert_eq!(a.add(-300, 2.0), -300); // charging starts over
        a.reset();
        assert_eq!(a.add(50, 2.0), 50);
    }
}
