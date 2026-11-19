//! `src/system/remote/sonixlink_bt.c`: SonixLink over Bluetooth. The same
//! HTTP requests on an RFCOMM link, for a paired phone. Registered with bluez
//! as a Profile1; bluez accepts the link and hands the socket over in
//! NewConnection, and it goes to the SonixLink worker. Registered while
//! SonixLink and Bluetooth are both on.

use crate::bluetooth::dbuslite::{Conn, Msg};
use std::sync::atomic::{AtomicBool, Ordering::Relaxed};
use std::sync::Mutex;
use std::time::{Duration, Instant};

/// The service UUID; written the same in the app.
pub const UUID: &str = "8d6e3a52-4c1f-4b7e-9a2d-5f0c7e1b3a90";
/// Fixed, so the app can reach it by number when SDP fails. Away from
/// channel 1, which HiByLink's stock record uses.
pub const CHANNEL: u16 = 22;

const BLUEZ_NAME: &str = "org.bluez";
const PROFILE_MANAGER_PATH: &str = "/org/bluez";
const PROFILE_MANAGER: &str = "org.bluez.ProfileManager1";
const PROFILE_IFACE: &str = "org.bluez.Profile1";
const PROFILE_PATH: &str = "/org/sonix/sonixlink";
const POLL_MS: u64 = 2000;
const RETRY_MS: u64 = 5000;
/// bluetoothd's adapter and ProfileManager1 come up after its name.
const BLUEZ_SETTLE_MS: u64 = 1500;
/// Registering again answers AlreadyExists while the profile is there.
const CHECK_MS: u64 = 30000;
const PEERS_MAX: usize = 4;

/// org.bluez changed owner: a new bluetoothd has no profile.
static BLUEZ_MOVED: AtomicBool = AtomicBool::new(false);
static REGISTERED: AtomicBool = AtomicBool::new(false);
static STARTED: AtomicBool = AtomicBool::new(false);
static PEERS: Mutex<Vec<String>> = Mutex::new(Vec::new());

/// "/org/bluez/hci0/dev_AA_BB_CC_DD_EE_FF" -> "AA:BB:CC:DD:EE:FF".
fn mac_of(device_path: &str) -> Option<String> {
    let at = device_path.find("dev_")?;
    let rest = device_path[at + 4..].as_bytes();
    (rest.len() >= 17).then(|| rest[..17].iter().map(|&b| if b == b'_' { ':' } else { b as char }).collect())
}

fn remember_peer(device_path: &str) {
    let Some(mac) = mac_of(device_path) else { return };
    let mut p = PEERS.lock().unwrap_or_else(|e| e.into_inner());
    if !p.iter().any(|m| m.eq_ignore_ascii_case(&mac)) {
        if p.len() == PEERS_MAX {
            p.remove(0);
        }
        p.push(mac);
    }
}

/// Whether `mac` has opened a SonixLink link since the start: a remote, not
/// headphones.
pub fn is_peer(mac: &str) -> bool {
    !mac.is_empty() && PEERS.lock().unwrap_or_else(|e| e.into_inner()).iter().any(|m| m.eq_ignore_ascii_case(mac))
}

fn on_call(c: &Conn, m: &Msg) {
    if m.path != PROFILE_PATH || m.interface != PROFILE_IFACE {
        c.error(m, "org.freedesktop.DBus.Error.UnknownMethod", "unknown");
        return;
    }
    if m.member == "NewConnection" {
        let mut r = m.reader();
        let device = r.string().unwrap_or_default();
        let Some(fd) = r.u32().and_then(|i| m.take_fd(i)) else {
            c.error(m, "org.bluez.Error.Rejected", "no socket");
            return;
        };
        c.reply(m, "", |_| {});
        crate::log_info!("sonixlink: Bluetooth link from {device}");
        remember_peer(&device);
        super::sonixlink::adopt_link(fd);
        return;
    }
    if m.member == "Release" {
        REGISTERED.store(false, Relaxed);
    }
    // RequestDisconnection and Release want only an answer.
    c.reply(m, "", |_| {});
}

/// Some(already) when bluez has the profile after the call.
fn register_profile(conn: &Conn) -> Option<bool> {
    let r = conn.call(
        BLUEZ_NAME,
        PROFILE_MANAGER_PATH,
        PROFILE_MANAGER,
        "RegisterProfile",
        "osa{sv}",
        |w| {
            w.path(PROFILE_PATH);
            w.string(UUID);
            w.array("{sv}", |w| {
                w.dict_string("Name", "SonixLink");
                w.dict_string("Role", "server");
                w.dict_variant_begin("Channel", "q");
                w.u16(CHANNEL);
                // A paired phone is enough: nothing asks each time.
                w.dict_bool("RequireAuthentication", false);
                w.dict_bool("RequireAuthorization", false);
            });
        },
        5000,
    );
    match r {
        Ok(_) => Some(false),
        Err(e) if e.contains("AlreadyExists") => Some(true),
        Err(e) => {
            crate::log_err!("sonixlink: RegisterProfile refused ({})", if e.is_empty() { "no reply" } else { &e });
            None
        }
    }
}

fn teardown(conn: &mut Option<Conn>) {
    let Some(c) = conn.take() else { return };
    if REGISTERED.load(Relaxed) && c.alive() {
        let _ = c.call(BLUEZ_NAME, PROFILE_MANAGER_PATH, PROFILE_MANAGER, "UnregisterProfile", "o", |w| w.path(PROFILE_PATH), 2000);
    }
    c.disconnect();
    REGISTERED.store(false, Relaxed);
}

fn worker() {
    crate::core::thread::be_background(Some("sonixlink bt"));
    let mut conn: Option<Conn> = None;
    let mut checked = Instant::now();
    loop {
        let wanted = super::sonixlink::enabled() && crate::bluetooth::bluetooth::enabled();
        if !wanted {
            if conn.is_some() {
                teardown(&mut conn);
                crate::log_info!("sonixlink: Bluetooth service withdrawn");
            }
            std::thread::sleep(Duration::from_millis(POLL_MS));
            continue;
        }
        if conn.is_some() && BLUEZ_MOVED.load(Relaxed) {
            crate::log_info!("sonixlink: bluetoothd restarted; registering the Bluetooth service again");
            teardown(&mut conn);
            std::thread::sleep(Duration::from_millis(BLUEZ_SETTLE_MS));
        }
        if conn.as_ref().is_some_and(|c| !c.alive() || !REGISTERED.load(Relaxed)) {
            teardown(&mut conn);
        }
        if conn.is_none() {
            if let Some(c) = Conn::connect_system_fds(None, Some(Box::new(on_call))) {
                c.set_signal_handler(Some(Box::new(|_, m| {
                    if m.member == "NameOwnerChanged" {
                        BLUEZ_MOVED.store(true, Relaxed);
                    }
                })));
                c.add_match(&format!("type='signal',sender='org.freedesktop.DBus',interface='org.freedesktop.DBus',member='NameOwnerChanged',arg0='{BLUEZ_NAME}'"));
                BLUEZ_MOVED.store(false, Relaxed);
                let ok = register_profile(&c).is_some();
                REGISTERED.store(ok, Relaxed);
                checked = Instant::now();
                conn = Some(c);
                if ok {
                    crate::log_info!("sonixlink: Bluetooth service registered ({UUID}, RFCOMM channel {CHANNEL})");
                } else {
                    teardown(&mut conn);
                }
            }
            if conn.is_none() {
                std::thread::sleep(Duration::from_millis(RETRY_MS));
                continue;
            }
        }
        if REGISTERED.load(Relaxed) && checked.elapsed() >= Duration::from_millis(CHECK_MS) {
            checked = Instant::now();
            match conn.as_ref().and_then(register_profile) {
                None => REGISTERED.store(false, Relaxed),
                Some(false) => crate::log_info!("sonixlink: the Bluetooth service had gone from bluez; registered again"),
                Some(true) => {}
            }
        }
        std::thread::sleep(Duration::from_millis(POLL_MS));
    }
}

/// The thread that keeps the registration in step with the two switches.
pub fn init() {
    if STARTED.swap(true, Relaxed) {
        return;
    }
    if std::thread::Builder::new().name("sonixlink bt".into()).spawn(worker).is_err() {
        crate::log_err!("sonixlink: no thread for the Bluetooth service");
        STARTED.store(false, Relaxed);
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn peers() {
        assert_eq!(mac_of("/org/bluez/hci0/dev_AA_BB_CC_DD_EE_FF").as_deref(), Some("AA:BB:CC:DD:EE:FF"));
        assert_eq!(mac_of("/org/bluez/hci0/dev_AA"), None);
        remember_peer("/org/bluez/hci0/dev_11_22_33_44_55_66");
        assert!(is_peer("11:22:33:44:55:66") && !is_peer(""));
    }
}
