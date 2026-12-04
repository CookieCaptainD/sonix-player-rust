//! The Wi-Fi around a sync: on if it was off, wait for a link and the proxy,
//! run, and back to how it was – on every way out (success, error, timeout,
//! cancel, low battery). The hand-back lives in a guard's Drop, so no path
//! can forget it.

use super::platform::Platform;
use std::sync::atomic::{AtomicBool, Ordering::Relaxed};

pub const CONNECT_TIMEOUT_MS: u64 = 60_000;
const POLL_MS: u64 = 500;
const REACH_EVERY_MS: u64 = 3000;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum NetFail {
    /// No Wi-Fi hardware (or no interface).
    NoWifi,
    /// No link or no proxy within the timeout.
    Timeout,
    Cancelled,
}

/// Puts the radio back as it was found.
pub struct WifiGuard<'a> {
    p: &'a dyn Platform,
    /// We switched it on: we switch it off again.
    turned_on: bool,
}

impl<'a> WifiGuard<'a> {
    pub fn acquire(p: &'a dyn Platform) -> Result<WifiGuard<'a>, NetFail> {
        if p.wifi_enabled() {
            return Ok(WifiGuard { p, turned_on: false });
        }
        if !p.wifi_available() {
            return Err(NetFail::NoWifi);
        }
        crate::log_info!("sync: switching Wi-Fi on for the sync");
        p.set_wifi(true);
        Ok(WifiGuard { p, turned_on: true })
    }

    pub fn turned_on(&self) -> bool {
        self.turned_on
    }
}

impl Drop for WifiGuard<'_> {
    fn drop(&mut self) {
        // Someone switched it off meanwhile: that stands.
        if self.turned_on && self.p.wifi_enabled() {
            crate::log_info!("sync: switching Wi-Fi off again");
            self.p.set_wifi(false);
        }
    }
}

/// Waits until associated and `reachable` answers (the proxy's
/// capabilities), the timeout passes, or `cancel` is set.
pub fn wait_online(p: &dyn Platform, cancel: &AtomicBool, timeout_ms: u64, reachable: &mut dyn FnMut() -> bool) -> Result<(), NetFail> {
    let mut waited = 0u64;
    let mut since_try = REACH_EVERY_MS; // try at once when already up
    loop {
        if cancel.load(Relaxed) {
            return Err(NetFail::Cancelled);
        }
        if p.wifi_connected() && since_try >= REACH_EVERY_MS {
            since_try = 0;
            if reachable() {
                return Ok(());
            }
        }
        if waited >= timeout_ms {
            return Err(NetFail::Timeout);
        }
        p.sleep_ms(POLL_MS);
        waited += POLL_MS;
        since_try += POLL_MS;
    }
}

/// The whole frame: radio up, online, `body`, radio back.
pub fn with_network<R>(
    p: &dyn Platform,
    cancel: &AtomicBool,
    timeout_ms: u64,
    reachable: &mut dyn FnMut() -> bool,
    body: impl FnOnce() -> R,
) -> Result<R, NetFail> {
    let _guard = WifiGuard::acquire(p)?;
    wait_online(p, cancel, timeout_ms, reachable)?;
    Ok(body())
}

#[cfg(test)]
pub(crate) mod tests {
    use super::*;
    use crate::sync::model::Progress;
    use crate::sync::platform::{Applied, Changed};
    use crate::sync::store::Record;
    use std::sync::Mutex;

    /// A device in memory: the Wi-Fi connects `connect_after_ms` after it
    /// is switched on (never with None).
    pub struct FakeDevice {
        pub available: bool,
        pub wifi_on: Mutex<bool>,
        pub connect_after_ms: Option<u64>,
        pub on_for_ms: Mutex<u64>,
        pub switches: Mutex<Vec<bool>>,
        pub battery: Mutex<Option<i32>>,
        pub charging: Mutex<bool>,
        pub playing: Mutex<Option<String>>,
        pub free: Option<u64>,
        pub applied: Mutex<Vec<(String, Progress)>>,
        pub apply_answer: Mutex<Applied>,
        pub rescans: Mutex<Vec<Changed>>,
        pub now: i64,
    }

    impl FakeDevice {
        pub fn new(wifi_on: bool) -> FakeDevice {
            FakeDevice {
                available: true,
                wifi_on: Mutex::new(wifi_on),
                connect_after_ms: Some(1000),
                on_for_ms: Mutex::new(if wifi_on { 10_000 } else { 0 }),
                switches: Mutex::new(vec![]),
                battery: Mutex::new(Some(80)),
                charging: Mutex::new(false),
                playing: Mutex::new(None),
                free: None,
                applied: Mutex::new(vec![]),
                apply_answer: Mutex::new(Applied::Done),
                rescans: Mutex::new(vec![]),
                now: 1_700_000_000_000,
            }
        }
    }

    impl Platform for FakeDevice {
        fn wifi_available(&self) -> bool {
            self.available
        }
        fn wifi_enabled(&self) -> bool {
            *self.wifi_on.lock().unwrap()
        }
        fn set_wifi(&self, on: bool) {
            *self.wifi_on.lock().unwrap() = on;
            *self.on_for_ms.lock().unwrap() = 0;
            self.switches.lock().unwrap().push(on);
        }
        fn wifi_connected(&self) -> bool {
            self.wifi_enabled() && self.connect_after_ms.is_some_and(|a| *self.on_for_ms.lock().unwrap() >= a)
        }
        fn battery_percent(&self) -> Option<i32> {
            *self.battery.lock().unwrap()
        }
        fn charging(&self) -> bool {
            *self.charging.lock().unwrap()
        }
        fn now_ms(&self) -> i64 {
            self.now
        }
        fn sleep_ms(&self, ms: u64) {
            *self.on_for_ms.lock().unwrap() += ms;
        }
        fn playing_file(&self) -> Option<String> {
            self.playing.lock().unwrap().clone()
        }
        fn free_bytes(&self, _: &str) -> Option<u64> {
            self.free
        }
        fn apply_progress(&self, rec: &Record, p: &Progress) -> Applied {
            let a = *self.apply_answer.lock().unwrap();
            if a == Applied::Done {
                self.applied.lock().unwrap().push((rec.id.clone(), *p));
            }
            a
        }
        fn rescan(&self, c: Changed) {
            self.rescans.lock().unwrap().push(c);
        }
    }

    #[test]
    fn off_before_is_off_after_on_success_and_error() {
        let d = FakeDevice::new(false);
        let cancel = AtomicBool::new(false);
        let r = with_network(&d, &cancel, 10_000, &mut || true, || 7);
        assert_eq!(r, Ok(7));
        assert_eq!(*d.switches.lock().unwrap(), vec![true, false]);
        assert!(!d.wifi_enabled());

        // The body failing (an error inside the sync) changes nothing.
        let d = FakeDevice::new(false);
        let r: Result<Result<(), &str>, _> = with_network(&d, &cancel, 10_000, &mut || true, || Err("server broke"));
        assert_eq!(r, Ok(Err("server broke")));
        assert!(!d.wifi_enabled());
    }

    #[test]
    fn on_before_stays_on() {
        let d = FakeDevice::new(true);
        let cancel = AtomicBool::new(false);
        assert_eq!(with_network(&d, &cancel, 10_000, &mut || true, || ()), Ok(()));
        assert!(d.switches.lock().unwrap().is_empty());
        assert!(d.wifi_enabled());
    }

    #[test]
    fn timeout_cancel_and_unreachable_restore() {
        let mut d = FakeDevice::new(false);
        d.connect_after_ms = None;
        let cancel = AtomicBool::new(false);
        assert_eq!(with_network(&d, &cancel, 5000, &mut || true, || ()), Err(NetFail::Timeout));
        assert!(!d.wifi_enabled());

        // Linked, but the proxy never answers.
        let d = FakeDevice::new(false);
        let mut tries = 0;
        assert_eq!(
            with_network(&d, &cancel, 8000, &mut || {
                tries += 1;
                false
            }, || ()),
            Err(NetFail::Timeout)
        );
        assert!(tries >= 2);
        assert!(!d.wifi_enabled());

        let d = FakeDevice::new(false);
        cancel.store(true, Relaxed);
        assert_eq!(with_network(&d, &cancel, 5000, &mut || true, || ()), Err(NetFail::Cancelled));
        assert_eq!(*d.switches.lock().unwrap(), vec![true, false]);
    }

    #[test]
    fn no_wifi_touches_nothing_and_user_switch_off_stands() {
        let mut d = FakeDevice::new(false);
        d.available = false;
        let cancel = AtomicBool::new(false);
        assert_eq!(with_network(&d, &cancel, 5000, &mut || true, || ()), Err(NetFail::NoWifi));
        assert!(d.switches.lock().unwrap().is_empty());

        // Switched off by hand during the sync: not switched again.
        let d = FakeDevice::new(false);
        with_network(&d, &cancel, 5000, &mut || true, || d.set_wifi(false)).unwrap();
        assert_eq!(*d.switches.lock().unwrap(), vec![true, false]);
    }
}
