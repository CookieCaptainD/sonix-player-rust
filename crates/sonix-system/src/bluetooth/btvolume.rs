//! `src/system/bluetooth/btvolume.c`: the bridge between the player's volume
//! and a pair of Bluetooth headphones', over bluealsa's PCM1 properties.
//! SoftVolume=false hands the level to the headphones as AVRCP absolute
//! volume and follows what comes back (synchronised); true attenuates here
//! and ignores them (separate). PropertiesChanged instead of polling
//! bluealsa-cli. One worker makes every call; signals are only recorded.

use super::dbuslite::{Conn, Msg};
use crate::audio::alsa_controls;
use std::sync::{Condvar, Mutex, MutexGuard};
use std::time::{Duration, Instant};

const BLUEALSA: &str = "org.bluealsa";
const PCM_IFACE: &str = "org.bluealsa.PCM1";
const PROPS_IFACE: &str = "org.freedesktop.DBus.Properties";
const CALL_MS: u64 = 3000;
const RETRY_MS: u64 = 3000;
const TICK_MS: u64 = 250;
const IDLE_WAIT_MS: u64 = 600;
const BT_VOLUME_MAX: i32 = 127;
/// A fresh transport starts at bluealsa's 127; the headphones' own level
/// arrives just after as a PropertiesChanged.
const ADOPT_SETTLE_MS: u128 = 2500;

#[derive(Clone, Copy, PartialEq, Eq)]
enum Phase {
    Idle,
    /// SoftVolume still to be written.
    Setup,
    /// Synchronised; the headphones' level still to be read.
    Adopt,
    Ready,
}

struct Shared {
    want_path: String,
    have_path: String,
    want_sync: bool,
    have_sync: bool,
    /// bluealsa restarted, or moved a property underneath.
    bus_reset: bool,
    pending_local: Option<i32>,
    pending_remote: Option<i32>,
    /// What the stream holds as far as this side knows.
    last_bt: Option<i32>,
    path_live: bool,
    /// The stream is there but does not answer about its volume.
    bus_broken: bool,
    /// Adopted once per connection, not per bus change (bluealsa resets its
    /// level at every PCM reopen).
    adopted_path: String,
    stopping: bool,
    running: bool,
    notify: Option<fn(i32)>,
}

static SHARED: Mutex<Shared> = Mutex::new(Shared {
    want_path: String::new(),
    have_path: String::new(),
    want_sync: true,
    have_sync: true,
    bus_reset: false,
    pending_local: None,
    pending_remote: None,
    last_bt: None,
    path_live: false,
    bus_broken: false,
    adopted_path: String::new(),
    stopping: false,
    running: false,
    notify: None,
});
static WAKE: Condvar = Condvar::new();
static WORKER: Mutex<Option<std::thread::JoinHandle<()>>> = Mutex::new(None);

fn lock() -> MutexGuard<'static, Shared> {
    SHARED.lock().unwrap_or_else(|e| e.into_inner())
}

pub fn local_to_bt(percent: i32) -> i32 {
    (percent.clamp(0, 100) * BT_VOLUME_MAX + 50) / 100
}

pub fn bt_to_local(volume: i32) -> i32 {
    (volume.clamp(0, BT_VOLUME_MAX) * 100 + 63) / BT_VOLUME_MAX
}

/// gui_notify_volume: the slider over the player.
pub fn set_notify(f: Option<fn(i32)>) {
    lock().notify = f;
}

fn set_soft(c: &Conn, path: &str, soft: bool) -> bool {
    c.call(BLUEALSA, path, PROPS_IFACE, "Set", "ssv", |w| {
        w.string(PCM_IFACE);
        w.string("SoftVolume");
        w.variant_bool(soft);
    }, CALL_MS)
    .map_err(|e| crate::log_err!("btvolume: SoftVolume not written ({})", if e.is_empty() { "no reply" } else { &e }))
    .is_ok()
}

/// Both channels at one level, neither muted (balance is another control).
fn set_stream_volume(c: &Conn, path: &str, v: i32) -> bool {
    let v = v.clamp(0, BT_VOLUME_MAX) as u16;
    c.call(BLUEALSA, path, PROPS_IFACE, "Set", "ssv", |w| {
        w.string(PCM_IFACE);
        w.string("Volume");
        w.variant_u16(v << 8 | v);
    }, CALL_MS)
    .map_err(|e| crate::log_err!("btvolume: volume not written ({})", if e.is_empty() { "no reply" } else { &e }))
    .is_ok()
}

/// The left channel (both are written together); the top bit is mute.
fn get_stream_volume(c: &Conn, path: &str) -> Option<i32> {
    let reply = c
        .call(BLUEALSA, path, PROPS_IFACE, "Get", "ss", |w| {
            w.string(PCM_IFACE);
            w.string("Volume");
        }, CALL_MS)
        .map_err(|e| crate::log_err!("btvolume: volume not read ({})", if e.is_empty() { "no reply" } else { &e }))
        .ok()?;
    let mut r = reply.reader();
    let sig = r.signature().unwrap_or_default();
    match (sig.starts_with('q'), r.u16()) {
        (true, Some(both)) => Some(((both >> 8) & 0x7f) as i32),
        _ => {
            crate::log_err!("btvolume: the reply was not a volume (signature '{sig}')");
            None
        }
    }
}

fn on_signal(_c: &Conn, m: &Msg) {
    if m.member == "NameOwnerChanged" {
        // bluealsa went or came back with every stream object it exported.
        let mut s = lock();
        s.bus_reset = true;
        s.last_bt = None;
        s.adopted_path.clear();
        WAKE.notify_all();
        return;
    }
    if m.member != "PropertiesChanged" {
        return;
    }
    let soft_wanted = {
        let s = lock();
        if s.have_path.is_empty() || m.path != s.have_path {
            return;
        }
        !s.have_sync
    };
    let mut r = m.reader();
    if r.string().as_deref() != Some(PCM_IFACE) {
        return;
    }
    let Some(it) = r.array_begin("{sv}") else { return };
    while r.more(&it) {
        let (Some(key), Some(sig)) = (r.string(), r.signature()) else { return };
        if key == "Volume" && sig.starts_with('q') {
            let Some(both) = r.u16() else { return };
            let left = ((both >> 8) & 0x7f) as i32;
            let mut s = lock();
            // A write from this side comes back too: known by its value.
            if s.last_bt != Some(left) {
                s.last_bt = Some(left);
                s.pending_remote = Some(left);
                WAKE.notify_all();
            }
        } else if key == "SoftVolume" && sig.starts_with('b') {
            let Some(soft) = r.bool() else { return };
            if soft != soft_wanted {
                lock().bus_reset = true; // something else moved it
                WAKE.notify_all();
            }
        } else if !r.skip(&sig) {
            return;
        }
    }
}

fn open_bus() -> Option<Conn> {
    let c = Conn::connect_system(None, None)?;
    c.set_signal_handler(Some(Box::new(on_signal)));
    c.add_match("type='signal',sender='org.bluealsa',interface='org.freedesktop.DBus.Properties',member='PropertiesChanged'");
    c.add_match("type='signal',sender='org.freedesktop.DBus',interface='org.freedesktop.DBus',member='NameOwnerChanged',arg0='org.bluealsa'");
    crate::log_info!("btvolume: connected to the system bus");
    Some(c)
}

/// The slider shows only for a level that really changed.
fn apply_local(percent: i32) {
    if percent == alsa_controls::volume_percent() {
        return;
    }
    alsa_controls::set_volume_percent(percent);
    if let Some(f) = lock().notify {
        f(percent);
    }
}

fn worker() {
    crate::core::thread::be_background(Some("btvolume"));
    let mut conn: Option<Conn> = None;
    let mut phase = Phase::Idle;
    let mut last_try: Option<Instant> = None;
    let mut adopt_deadline: Option<Instant> = None;
    loop {
        let (path, sync_on, mut local, mut remote, broken) = {
            let mut s = lock();
            if s.stopping {
                break;
            }
            let path = s.want_path.clone();
            let sync_on = s.want_sync;
            let mut local = s.pending_local.take();
            let mut remote = s.pending_remote.take();
            let reset = std::mem::take(&mut s.bus_reset);
            // Another stream, or synchronisation just on: adopt from scratch.
            if path != s.have_path || sync_on != s.have_sync {
                s.adopted_path.clear();
            }
            if path != s.have_path || sync_on != s.have_sync || reset {
                s.have_path = path.clone();
                s.have_sync = sync_on;
                s.last_bt = None;
                s.bus_broken = false;
                phase = if path.is_empty() { Phase::Idle } else { Phase::Setup };
                local = None; // queued for the old arrangement
                remote = None;
            }
            (path, sync_on, local, remote, s.bus_broken)
        };
        let mut wait_ms = IDLE_WAIT_MS;
        if conn.as_ref().is_some_and(|c| !c.alive()) {
            conn.take().unwrap().disconnect();
            phase = if path.is_empty() { Phase::Idle } else { Phase::Setup };
        }
        if path.is_empty() {
            // Not worth holding a socket for a device that may never come back.
            if let Some(c) = conn.take() {
                c.disconnect();
            }
            phase = Phase::Idle;
        } else if conn.is_none() {
            if last_try.is_none_or(|t| t.elapsed().as_millis() >= RETRY_MS as u128) {
                last_try = Some(Instant::now());
                conn = open_bus();
                if conn.is_some() {
                    phase = Phase::Setup;
                }
            }
            // At once once connected: the headphones announce their level
            // right after the transport comes up.
            wait_ms = if conn.is_some() { 0 } else { RETRY_MS };
        } else if broken {
            // Not the interface it was taken for: bluetooth falls back to
            // bluealsa-cli; a reconnect or a bluealsa restart tries again.
            wait_ms = RETRY_MS;
        } else {
            let c = conn.as_ref().unwrap();
            if phase == Phase::Setup {
                set_soft(c, &path, !sync_on);
                crate::log_info!(
                    "btvolume: {} for {path}",
                    if sync_on { "native volume (synchronised)" } else { "software volume (separate)" }
                );
                let already = lock().adopted_path == path;
                if sync_on && !already {
                    phase = Phase::Adopt;
                    adopt_deadline = None;
                } else {
                    // Separate, or adopted before: the player's level goes back.
                    phase = Phase::Ready;
                    local = Some(alsa_controls::volume_percent());
                }
            }
            if phase == Phase::Adopt {
                if !alsa_controls::volume_profile_is_bluetooth() {
                    // The level read would land on the jack's profile.
                    wait_ms = TICK_MS;
                } else if adopt_deadline.is_none() {
                    // What is on the stream now, and what this side's own
                    // writes look like. Not applied yet.
                    match get_stream_volume(c, &path) {
                        Some(v) => {
                            lock().last_bt = Some(v);
                            adopt_deadline = Some(Instant::now());
                            wait_ms = TICK_MS;
                        }
                        None => {
                            lock().bus_broken = true;
                            phase = Phase::Ready;
                            local = None;
                        }
                    }
                } else if local.is_some() {
                    crate::log_info!("btvolume: volume turned by hand; not adopting the headphones' level");
                    phase = Phase::Ready;
                } else if let Some(v) = remote {
                    crate::log_info!("btvolume: the headphones are at {v}/127; the player follows them");
                    apply_local(bt_to_local(v));
                    phase = Phase::Ready;
                    remote = None; // the adopted level is the level
                } else if adopt_deadline.is_some_and(|t| t.elapsed().as_millis() >= ADOPT_SETTLE_MS) {
                    // What the stream declares is bluealsa's maximum, not the
                    // headphones': the player's level wins instead.
                    crate::log_info!(
                        "btvolume: the headphones did not say their level (the stream is at {}/127); keeping the player's",
                        lock().last_bt.unwrap_or(-1)
                    );
                    phase = Phase::Ready;
                    local = Some(alsa_controls::volume_percent());
                } else {
                    wait_ms = TICK_MS;
                }
                if phase == Phase::Ready {
                    lock().adopted_path = path.clone();
                }
            }
            if phase == Phase::Ready {
                if let (Some(v), true) = (remote, sync_on) {
                    crate::log_info!("btvolume: the headphones moved the volume -> {v}/127");
                    apply_local(bt_to_local(v));
                    local = None;
                }
                if let Some(l) = local {
                    let wanted = local_to_bt(l);
                    // The scales are not one to one: a level already reading
                    // as this percent is left alone, or the sides nudge for ever.
                    let previous = {
                        let mut s = lock();
                        let mv = s.last_bt.is_none_or(|b| wanted != b && bt_to_local(b) != l);
                        if mv {
                            // Before the call: the echo can beat the reply.
                            let p = s.last_bt;
                            s.last_bt = Some(wanted);
                            Some(p)
                        } else {
                            None
                        }
                    };
                    if let Some(p) = previous {
                        if !set_stream_volume(c, &path, wanted) {
                            let mut s = lock();
                            if s.last_bt == Some(wanted) {
                                s.last_bt = p;
                            }
                            s.bus_broken = true;
                        }
                    }
                }
            }
        }
        let mut s = lock();
        s.path_live = conn.is_some() && !s.have_path.is_empty() && phase != Phase::Idle && !s.bus_broken;
        let work = s.stopping
            || s.pending_local.is_some()
            || s.pending_remote.is_some()
            || s.bus_reset
            || s.want_path != s.have_path
            || s.want_sync != s.have_sync;
        if !work && wait_ms > 0 {
            let _ = WAKE.wait_timeout(s, Duration::from_millis(wait_ms));
        }
    }
    if let Some(c) = conn {
        c.disconnect();
    }
}

/// Connects only while there is a stream; retries quietly.
pub fn init() {
    {
        let mut s = lock();
        if s.running {
            return;
        }
        s.running = true;
    }
    match std::thread::Builder::new().name("btvolume".into()).spawn(worker) {
        Ok(h) => *WORKER.lock().unwrap() = Some(h),
        Err(_) => {
            crate::log_err!("btvolume: could not start the thread");
            lock().running = false;
        }
    }
}

pub fn stop() {
    {
        let mut s = lock();
        if !s.running {
            return;
        }
        s.stopping = true;
        WAKE.notify_all();
    }
    if let Some(h) = WORKER.lock().unwrap().take() {
        let _ = h.join();
    }
    let mut s = lock();
    s.running = false;
    s.stopping = false;
}

/// The connected device (":" or "-" separated), None for none.
pub fn set_device(mac: Option<&str>) {
    let path = mac
        .filter(|m| !m.is_empty())
        .map(|m| format!("/org/bluealsa/hci0/dev_{}/a2dpsrc/sink", m.replace([':', '-'], "_")))
        .unwrap_or_default();
    let mut s = lock();
    if path != s.want_path {
        s.want_path = path;
        WAKE.notify_all();
    }
}

pub fn set_sync(on: bool) {
    let mut s = lock();
    if on != s.want_sync {
        s.want_sync = on;
        WAKE.notify_all();
    }
}

/// The player's volume moved; the stream follows on the worker.
pub fn notify_local(percent: i32) {
    lock().pending_local = Some(percent.clamp(0, 100));
    WAKE.notify_all();
}

/// False: the caller falls back to bluealsa-cli.
pub fn available() -> bool {
    lock().path_live
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn scales() {
        assert_eq!(local_to_bt(100), 127);
        assert_eq!(local_to_bt(50), 64);
        assert_eq!(bt_to_local(127), 100);
        assert_eq!(bt_to_local(0), 0);
        // Round trips land on the same percent.
        assert!((0..=100).all(|p| bt_to_local(local_to_bt(p)) == p));
    }
}
