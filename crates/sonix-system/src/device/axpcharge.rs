//! `src/system/device/axpcharge.c`: charging on a player whose AXP2101 PMIC
//! is also its charger (the R1, no MP2731). Two switches written over I2C
//! (bus 0, 0x34): the charge limit (target 4.20 V instead of 4.40, REG64h)
//! and the current limit (at most 500 mA, REG62h, never raising a lower one).
//! Switching off writes back what was there. Re-asserted from the power tick.

use super::sysinfo;
use crate::core::config;
use std::sync::{Mutex, OnceLock};

const MP2731_NODE: &str = "/sys/class/power_supply/mp2731-charger";

/// True on a player charged by the PMIC alone: by the model table, else by
/// the MP2731's node being absent.
pub fn applies() -> bool {
    static ANSWER: OnceLock<bool> = OnceLock::new();
    *ANSWER.get_or_init(|| match sysinfo::model() {
        Some(m) => m.pmic_charger,
        None => !std::path::Path::new(MP2731_NODE).exists(),
    })
}

/// REG01h[2:0]: 4 is "charge done".
const REG_STATUS: u8 = 0x01;
const STATUS_DONE: u8 = 4;
/// REG62h[4:0]: N*25 mA up to 8, then 200 + (N-8)*100 mA; 11 is 500 mA.
const REG_CURRENT: u8 = 0x62;
const CURRENT_MASK: u8 = 0x1F;
const CURRENT_CAP: u8 = 11;
/// REG64h[2:0]: 3 is 4.20 V, 5 the stock 4.40 V.
const REG_VOLTAGE: u8 = 0x64;
const VOLTAGE_MASK: u8 = 0x07;
const VOLTAGE_CAP: u8 = 3;
const VOLTAGE_STOCK: u8 = 5;
/// REG18h[1]: the cell-charge enable (R1 PMIC is the charger).
const REG_CHARGE: u8 = 0x18;
const CHARGE_ENABLE_BIT: u8 = 0x02;
const REASSERT_MS: u128 = 5000;
/// The current found before the cap first lowered it.
const CURRENT_KEY: &str = "axp_charge_current";

pub fn current_ma(n: u8) -> i32 {
    if n <= 8 {
        n as i32 * 25
    } else {
        200 + (n as i32 - 8) * 100
    }
}

/// The register file the switches work on: the PMIC on the device, a plain
/// array in the tests.
trait Regs {
    fn read(&mut self, reg: u8) -> Option<u8>;
    fn write(&mut self, reg: u8, value: u8) -> bool;
}

struct Pmic;

impl Regs for Pmic {
    fn read(&mut self, reg: u8) -> Option<u8> {
        reg_read(reg)
    }
    fn write(&mut self, reg: u8, value: u8) -> bool {
        reg_write(reg, value)
    }
}

struct State {
    configured: bool,
    want_voltage: bool,
    want_current: bool,
    holding: bool,
    next: Option<std::time::Instant>,
    /// The voltage to go back to: as first found, unless it held the cap.
    voltage_stock: u8,
    voltage_seen: bool,
    first_contact: bool,
    // USB DAC: the cell-charge enable bit (REG18h[1]) held off while the
    // DAC toggle is off. A release is retried until confirmed; a confirmed
    // release is not re-asserted forever.
    want_charge_enabled: bool,
    charge_configured: bool,
    charge_release_pending: bool,
}

static STATE: Mutex<State> = Mutex::new(State {
    configured: false,
    want_voltage: false,
    want_current: false,
    holding: false,
    next: None,
    voltage_stock: VOLTAGE_STOCK,
    voltage_seen: false,
    first_contact: false,
    want_charge_enabled: true,
    charge_configured: false,
    charge_release_pending: false,
});

/// Writes `target` into the bits of `mask` and reads it back.
fn set_field(r: &mut impl Regs, reg: u8, mask: u8, target: u8) -> bool {
    let Some(v) = r.read(reg) else { return false };
    if v & mask == target {
        return true;
    }
    r.write(reg, (v & !mask) | target) && r.read(reg).is_some_and(|v| v & mask == target)
}

impl State {
    fn apply_voltage(&mut self, r: &mut impl Regs) -> bool {
        let Some(v) = r.read(REG_VOLTAGE) else { return false };
        if !self.voltage_seen {
            self.voltage_seen = true;
            if v & VOLTAGE_MASK != VOLTAGE_CAP {
                self.voltage_stock = v & VOLTAGE_MASK;
            }
        }
        set_field(r, REG_VOLTAGE, VOLTAGE_MASK, if self.want_voltage { VOLTAGE_CAP } else { self.voltage_stock })
    }

    /// On: a current above the cap is saved, then lowered. Off: only a
    /// register holding the cap is put back, and only to a saved value.
    fn apply_current(&mut self, r: &mut impl Regs) -> bool {
        let Some(v) = r.read(REG_CURRENT) else { return false };
        let field = v & CURRENT_MASK;
        let saved = config::main().get_int("power", CURRENT_KEY, -1);
        if self.want_current {
            if field <= CURRENT_CAP {
                return true;
            }
            if saved != field as i64 {
                let mut c = config::main();
                c.set_int("power", CURRENT_KEY, field as i64);
                c.save();
            }
            return set_field(r, REG_CURRENT, CURRENT_MASK, CURRENT_CAP);
        }
        if field != CURRENT_CAP || saved <= CURRENT_CAP as i64 || saved > CURRENT_MASK as i64 {
            return true;
        }
        set_field(r, REG_CURRENT, CURRENT_MASK, saved as u8)
    }

    fn apply(&mut self, r: &mut impl Regs) -> bool {
        let ok = self.apply_voltage(r);
        let ok = self.apply_current(r) && ok;
        self.holding = self.want_voltage && r.read(REG_STATUS).is_some_and(|s| s & 7 == STATUS_DONE);
        ok
    }

    fn apply_charge(&mut self, r: &mut impl Regs) -> bool {
        if !self.charge_configured {
            return true;
        }
        let want = self.want_charge_enabled;
        let ok = set_field(r, REG_CHARGE, CHARGE_ENABLE_BIT, if want { CHARGE_ENABLE_BIT } else { 0 });
        if want {
            // A release is retried until the PMIC confirms it, then left alone.
            self.charge_release_pending = !ok;
        } else {
            // A stop stays enforced until the PMIC agrees.
            self.charge_release_pending = false;
        }
        ok
    }

    fn charge_needs_tick(&self) -> bool {
        self.charge_configured && (!self.want_charge_enabled || self.charge_release_pending)
    }
}

fn state() -> std::sync::MutexGuard<'static, State> {
    STATE.lock().unwrap_or_else(|e| e.into_inner())
}

/// Both switches at once; nothing where applies() is false.
pub fn set(limit_voltage: bool, limit_current: bool) {
    if !applies() || cfg!(not(target_arch = "mips")) {
        return; // the simulator has no PMIC: shown and saved, nothing more
    }
    let mut s = state();
    if !s.first_contact {
        s.first_contact = true;
        match (reg_read(REG_VOLTAGE), reg_read(REG_CURRENT)) {
            (Some(v), Some(c)) => crate::log_info!(
                "axpcharge: found REG64h=0x{v:02x}, REG62h=0x{c:02x} ({} mA)",
                current_ma(c & CURRENT_MASK)
            ),
            _ => crate::log_info!("axpcharge: the PMIC does not answer on /dev/i2c-0 at 0x34"),
        }
    }
    s.configured = true;
    s.want_voltage = limit_voltage;
    s.want_current = limit_current;
    let ok = s.apply(&mut Pmic);
    s.next = Some(std::time::Instant::now());
    crate::log_info!(
        "axpcharge: charge limit {}, 500 mA limit {}{}",
        if limit_voltage { "on" } else { "off" },
        if limit_current { "on" } else { "off" },
        if ok { "" } else { " (the PMIC did not take it, retrying)" }
    );
}

/// How often the switches are re-asserted: every few seconds; in the
/// power-saving mode only on a charger (without one nothing charges and the
/// limits have nothing to limit), often for the first half minute after it
/// is plugged in (when the driver sets its own values), then once a minute.
/// None: not now.
fn reassert_every(saver: bool, charger: bool, plugged_ms: u128) -> Option<u128> {
    match (saver, charger) {
        (false, _) => Some(REASSERT_MS),
        (true, false) => None,
        (true, true) if plugged_ms < REASSERT_SETTLE_MS => Some(REASSERT_MS),
        (true, true) => Some(REASSERT_SAVER_MS),
    }
}

const REASSERT_SETTLE_MS: u128 = 30_000;
const REASSERT_SAVER_MS: u128 = 60_000;

static PLUGGED_AT: Mutex<Option<std::time::Instant>> = Mutex::new(None);

/// Re-asserts the switches, at most every few seconds; `charger`: VBUS.
pub fn tick(charger: bool) {
    let plugged_ms = {
        let mut p = PLUGGED_AT.lock().unwrap_or_else(|e| e.into_inner());
        if !charger {
            *p = None;
            0
        } else if p.is_none() {
            *p = Some(std::time::Instant::now());
            0
        } else {
            p.map_or(0, |t| t.elapsed().as_millis())
        }
    };
    let mut s = state();
    let need_limits = s.configured;
    let need_charge = s.charge_needs_tick();
    if !need_limits && !need_charge {
        return;
    }
    let Some(every) = reassert_every(super::saver::enabled(), charger, plugged_ms) else {
        s.next = None; // due at once when a charger comes
        s.holding = false;
        return;
    };
    if s.next.is_some_and(|t| t.elapsed().as_millis() < every) {
        return;
    }
    s.next = Some(std::time::Instant::now());
    if need_limits {
        s.apply(&mut Pmic);
    } else {
        s.holding = false;
    }
    if need_charge {
        s.apply_charge(&mut Pmic);
    }
}

/// USB DAC (R1 PMIC charger): allow or forbid cell charging by toggling
/// REG18h[1]. A stop stays enforced until confirmed; a release is retried
/// until confirmed and then left alone.
pub fn set_charging_enabled(enabled: bool) {
    if !applies() || cfg!(not(target_arch = "mips")) {
        return;
    }
    let mut s = state();
    s.charge_configured = true;
    s.want_charge_enabled = enabled;
    s.charge_release_pending = enabled;
    let ok = s.apply_charge(&mut Pmic);
    if enabled {
        s.charge_release_pending = !ok;
    }
    s.next = Some(std::time::Instant::now());
    crate::log_info!(
        "axpcharge: cell charging {}{}",
        if enabled { "allowed" } else { "stopped" },
        if ok { "" } else { " (the PMIC did not take it, retrying)" }
    );
}

/// Release the DAC charge stop (startup / poweroff / DAC exit).
pub fn release_charging() {
    set_charging_enabled(true);
}

/// The voltage cap is on and the PMIC reports the charge done.
pub fn holding() -> bool {
    state().holding
}

#[cfg(all(target_os = "linux", target_arch = "mips"))]
fn xfer(reg: u8, value: &mut u8, write: bool) -> bool {
    // linux/i2c-dev.h
    const I2C_SLAVE_FORCE: libc::c_ulong = 0x0706;
    const I2C_SMBUS: libc::c_ulong = 0x0720;
    const I2C_SMBUS_BYTE_DATA: u32 = 2;
    #[repr(C)]
    struct Args {
        read_write: u8,
        command: u8,
        size: u32,
        data: *mut [u8; 34],
    }
    let Ok(f) = std::fs::OpenOptions::new().read(true).write(true).open("/dev/i2c-0") else { return false };
    use std::os::fd::AsRawFd;
    let fd = f.as_raw_fd();
    // I2C_SLAVE_FORCE: the PMIC's own driver holds the address.
    if unsafe { libc::ioctl(fd, I2C_SLAVE_FORCE as _, 0x34 as libc::c_ulong) } < 0 {
        return false;
    }
    let mut data = [0u8; 34];
    data[0] = if write { *value } else { 0 };
    let mut args = Args { read_write: if write { 0 } else { 1 }, command: reg, size: I2C_SMBUS_BYTE_DATA, data: &mut data };
    if unsafe { libc::ioctl(fd, I2C_SMBUS as _, &mut args) } < 0 {
        return false;
    }
    if !write {
        *value = data[0];
    }
    true
}

#[cfg(not(all(target_os = "linux", target_arch = "mips")))]
fn xfer(_: u8, _: &mut u8, _: bool) -> bool {
    false
}

/// One PMIC register; None when it does not answer, always on the host.
pub fn reg_read(reg: u8) -> Option<u8> {
    let mut v = 0;
    xfer(reg, &mut v, false).then_some(v)
}

pub fn reg_write(reg: u8, value: u8) -> bool {
    let mut v = value;
    xfer(reg, &mut v, true)
}

#[cfg(test)]
mod tests {
    use super::*;

    struct Fake([u8; 256]);
    impl Regs for Fake {
        fn read(&mut self, reg: u8) -> Option<u8> {
            Some(self.0[reg as usize])
        }
        fn write(&mut self, reg: u8, value: u8) -> bool {
            self.0[reg as usize] = value;
            true
        }
    }

    #[test]
    fn voltage_cap_and_back() {
        let mut f = Fake([0; 256]);
        f.0[REG_VOLTAGE as usize] = 0xA5; // stock 4.40 V in the low bits
        f.0[REG_CURRENT as usize] = 8; // 200 mA: below the cap, left alone
        f.0[REG_STATUS as usize] = 4;
        let mut s = State {
            configured: true,
            want_voltage: true,
            want_current: true,
            holding: false,
            next: None,
            voltage_stock: VOLTAGE_STOCK,
            voltage_seen: false,
            first_contact: true,
        };
        assert!(s.apply(&mut f));
        assert_eq!(f.0[REG_VOLTAGE as usize], 0xA3);
        assert_eq!(f.0[REG_CURRENT as usize], 8);
        assert!(s.holding);
        s.want_voltage = false;
        assert!(s.apply(&mut f));
        assert_eq!(f.0[REG_VOLTAGE as usize], 0xA5);
        assert_eq!(current_ma(11), 500);
    }

    #[test]
    fn saver_leaves_the_pmic_alone_on_battery() {
        assert_eq!(reassert_every(false, false, 0), Some(REASSERT_MS));
        assert_eq!(reassert_every(true, false, 0), None);
        assert_eq!(reassert_every(true, true, 1000), Some(REASSERT_MS));
        assert_eq!(reassert_every(true, true, 60_000), Some(REASSERT_SAVER_MS));
    }
}
