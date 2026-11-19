//! `src/system/bluetooth/btstack.c`: the player's own Bluetooth stack -- one
//! D-Bus connection speaking to bluez and bluealsa directly, in place of the
//! bluez-tools binaries. State arrives by signal (InterfacesAdded/Removed,
//! PropertiesChanged) into a cache; the pairing agent lives here; "can the
//! player make a sound over Bluetooth" is bluealsa's PCM object existing.
//! Every call blocks and belongs to the Bluetooth worker; signal handlers
//! only update the cache and ring the change callback.

use super::dbuslite::{Conn, Msg, Reader, Reply, Writer};
use std::sync::{Mutex, MutexGuard};
use std::time::Duration;

const BLUEZ: &str = "org.bluez";
const BLUEZ_ROOT: &str = "/org/bluez";
const ADAPTER_PATH: &str = "/org/bluez/hci0";
const ADAPTER_IFACE: &str = "org.bluez.Adapter1";
const DEVICE_IFACE: &str = "org.bluez.Device1";
const TRANSPORT_IFACE: &str = "org.bluez.MediaTransport1";
const AGENT_MANAGER_IFACE: &str = "org.bluez.AgentManager1";
const AGENT_IFACE: &str = "org.bluez.Agent1";
const MEDIA_PLAYER_IFACE: &str = "org.bluez.MediaPlayer1";
const MEDIA_CONTROL_IFACE: &str = "org.bluez.MediaControl1";
const BALSA: &str = "org.bluealsa";
const BALSA_PCM_IFACE: &str = "org.bluealsa.PCM1";
const BALSA_MANAGER_PATH: &str = "/org/bluealsa";
const BALSA_MANAGER_IFACE: &str = "org.bluealsa.Manager1";
const PROPS_IFACE: &str = "org.freedesktop.DBus.Properties";
const OBJMAN_IFACE: &str = "org.freedesktop.DBus.ObjectManager";
/// No keypad, no display: Just Works, what every pair of headphones expects.
const AGENT_PATH: &str = "/org/sonix/bluetooth/agent";
const AGENT_CAPABILITY: &str = "NoInputNoOutput";
const UUID_A2DP_SINK: &str = "0000110b-0000-1000-8000-00805f9b34fb";
const UUID_A2DP_SOURCE: &str = "0000110a-0000-1000-8000-00805f9b34fb";
const CALL_MS: u64 = 8000;
const MAX_PCMS: usize = 4;
const MAX_TRANSPORTS: usize = 8;

#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct Device {
    /// AA:BB:CC:DD:EE:FF, as bluez spells it.
    pub address: String,
    pub name: String,
    pub paired: bool,
    pub trusted: bool,
    /// The ACL link, not the audio profile.
    pub connected: bool,
    /// Advertises the A2DP sink UUID: headphones, not a phone.
    pub audio_sink: bool,
    /// Class of device, 0 when bluez has none (every LE-only device).
    pub cod: u32,
    pub rssi: i32,
}

#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct Track {
    pub title: String,
    pub artist: String,
    pub album: String,
    pub duration_ms: u32,
}

#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct StreamInfo {
    pub codec: String,
    pub rate: u32,
    pub channels: u32,
    /// 0 for a format word this build does not name.
    pub bits: u32,
}

struct Transport {
    path: String,
    /// pending or active.
    sending: bool,
}

#[derive(Default)]
struct Stack {
    conn: Option<Conn>,
    change_cb: Option<fn()>,
    /// Addresses with an A2DP sink PCM (headphones), and a source PCM (a
    /// phone streaming here).
    sinks: Vec<String>,
    sources: Vec<String>,
    transports: Vec<Transport>,
    transport_serial: u32,
    media_status: String,
    media_track: Track,
    media_serial: u32,
    /// The streaming device's player object, remembered between polls.
    player_path: String,
    player_address: String,
}

static STACK: Mutex<Option<Stack>> = Mutex::new(None);

fn with<R>(f: impl FnOnce(&mut Stack) -> R) -> R {
    let mut g: MutexGuard<Option<Stack>> = STACK.lock().unwrap_or_else(|e| e.into_inner());
    f(g.get_or_insert_with(Stack::default))
}

fn conn() -> Option<Conn> {
    with(|s| s.conn.clone())
}

// ---------------------------------------------------------------------------
// Addresses and object paths: the one place a string from the air becomes
// something sent to a daemon, so its shape is checked.
// ---------------------------------------------------------------------------

/// AA:BB:CC:DD:EE:FF -> /org/bluez/hci0/dev_AA_BB_CC_DD_EE_FF.
pub fn device_path(address: &str) -> Option<String> {
    let mut clean = String::with_capacity(17);
    for c in address.chars() {
        match c {
            ':' | '-' => clean.push('_'),
            c if c.is_ascii_hexdigit() => clean.push(c.to_ascii_uppercase()),
            _ => return None,
        }
    }
    (clean.len() == 17).then(|| format!("{ADAPTER_PATH}/dev_{clean}"))
}

/// bluealsa's PCM for one direction: "a2dpsrc/sink" is this device as an A2DP
/// source writing to headphones, "a2dpsnk/source" this device as a sink read
/// from a phone (profile and mode are always opposites).
pub fn pcm_path(address: &str, receiving: bool) -> Option<String> {
    let p = device_path(address)?;
    let leaf = &p[p.rfind('/')?..];
    Some(format!("/org/bluealsa/hci0{leaf}/{}", if receiving { "a2dpsnk/source" } else { "a2dpsrc/sink" }))
}

/// .../dev_AA_BB_CC_DD_EE_FF/... -> AA:BB:CC:DD:EE:FF.
pub fn address_from_path(path: &str) -> Option<String> {
    let at = path.find("/dev_")? + 5;
    let raw = path.get(at..at + 17)?;
    raw.chars()
        .map(|c| match c {
            '_' => Some(':'),
            c if c.is_ascii_hexdigit() => Some(c),
            _ => None,
        })
        .collect()
}

fn path_is_transport(p: &str) -> bool {
    p.starts_with("/org/bluez/") && p.contains("/dev_") && p.contains("/fd")
}

fn path_is_a2dp_sink(p: &str) -> bool {
    p.starts_with("/org/bluealsa/") && p.contains("/a2dpsrc/sink")
}

fn path_is_a2dp_source(p: &str) -> bool {
    p.starts_with("/org/bluealsa/") && p.contains("/a2dpsnk/source")
}

fn leaf(p: &str) -> &str {
    p.rsplit('/').next().unwrap_or(p)
}

// ---------------------------------------------------------------------------
// Caches (under the stack lock)
// ---------------------------------------------------------------------------

impl Stack {
    fn transport_note(&mut self, path: &str, state: &str) {
        let sending = state == "pending" || state == "active";
        match self.transports.iter_mut().find(|t| t.path == path) {
            Some(t) => t.sending = sending,
            None => {
                // The oldest goes: one whose removal was never announced.
                if self.transports.len() == MAX_TRANSPORTS {
                    self.transports.remove(0);
                }
                self.transports.push(Transport { path: path.to_string(), sending });
            }
        }
        self.transport_serial = self.transport_serial.wrapping_add(1);
    }

    fn transport_forget(&mut self, path: &str) {
        if let Some(i) = self.transports.iter().position(|t| t.path == path) {
            self.transports.remove(i);
            self.transport_serial = self.transport_serial.wrapping_add(1);
        }
    }

    fn store_track(&mut self, fresh: Track) {
        // The sender repeats the same metadata on every status change.
        if self.media_track != fresh {
            self.media_track = fresh;
            self.media_serial = self.media_serial.wrapping_add(1);
        }
    }
}

fn pcm_add(list: &mut Vec<String>, a: &str) {
    if !list.iter().any(|x| x.eq_ignore_ascii_case(a)) && list.len() < MAX_PCMS {
        list.push(a.to_string());
    }
}

fn pcm_remove(list: &mut Vec<String>, a: &str) {
    list.retain(|x| !x.eq_ignore_ascii_case(a));
}

/// 1 when a transport of `address` is pending or active, 0 when all are
/// idle, -1 when none was announced; and the serial of the transport cache.
pub fn transport_sending(address: &str) -> (i32, u32) {
    let dev = format!("dev_{}", address.replace(':', "_"));
    with(|s| {
        let mut answer = -1;
        for t in &s.transports {
            let Some(i) = t.path.find(&dev) else { continue };
            if t.path.as_bytes().get(i + dev.len()) != Some(&b'/') {
                continue;
            }
            if t.sending {
                answer = 1;
                break;
            }
            answer = 0;
        }
        (answer, s.transport_serial)
    })
}

/// The connected A2DP sink (headphones), from the signal cache.
pub fn audio_sink() -> Option<String> {
    with(|s| s.sinks.first().cloned())
}

/// A phone or computer streaming to this device.
pub fn audio_source() -> Option<String> {
    with(|s| s.sources.first().cloned())
}

// ---------------------------------------------------------------------------
// Reading dictionaries: the keys that matter picked out, the rest stepped
// over by signature.
// ---------------------------------------------------------------------------

/// Walks one a{sv}, handing each key, its signature and the reader to `f`;
/// `f` returns false when it did not consume the value (it is then skipped).
fn each_prop(r: &mut Reader, mut f: impl FnMut(&str, &str, &mut Reader) -> bool) -> bool {
    let Some(it) = r.array_begin("{sv}") else { return false };
    while r.more(&it) {
        let (Some(key), Some(sig)) = (r.string(), r.signature()) else { return false };
        if !f(&key, &sig, r) && !r.skip(&sig) {
            return false;
        }
    }
    !r.bad
}

fn read_track(r: &mut Reader) -> Track {
    let mut t = Track::default();
    each_prop(r, |k, sig, r| match (k, sig) {
        ("Title", "s") => r.string().map(|v| t.title = v).is_some(),
        ("Artist", "s") => r.string().map(|v| t.artist = v).is_some(),
        ("Album", "s") => r.string().map(|v| t.album = v).is_some(),
        ("Duration", "u") => r.u32().map(|v| t.duration_ms = v).is_some(),
        _ => false,
    });
    t
}

fn read_device(r: &mut Reader, dev: &mut Device) {
    each_prop(r, |k, sig, r| match (k, sig) {
        ("Address", "s") => r.string().map(|v| dev.address = v).is_some(),
        // Alias wins when both arrive; bluez falls it back to Name itself.
        ("Alias" | "Name", "s") => r
            .string()
            .map(|v| {
                if !v.is_empty() && (k == "Alias" || dev.name.is_empty()) {
                    dev.name = v.chars().take(63).collect();
                }
            })
            .is_some(),
        ("Paired", "b") => r.bool().map(|v| dev.paired = v).is_some(),
        ("Trusted", "b") => r.bool().map(|v| dev.trusted = v).is_some(),
        ("Connected", "b") => r.bool().map(|v| dev.connected = v).is_some(),
        ("RSSI", "n") => r.u16().map(|v| dev.rssi = v as i16 as i32).is_some(),
        // In every BR/EDR inquiry result: known before the name is.
        ("Class", "u") => r.u32().map(|v| dev.cod = v).is_some(),
        ("UUIDs", "as") => {
            if let Some(it) = r.array_begin("s") {
                while r.more(&it) {
                    match r.string() {
                        Some(u) if u.eq_ignore_ascii_case(UUID_A2DP_SINK) => dev.audio_sink = true,
                        Some(_) => {}
                        None => break,
                    }
                }
            }
            true
        }
        _ => false,
    });
}

/// The State inside an interfaces dictionary a{sa{sv}}, if it holds a
/// MediaTransport1.
fn read_transport_state(r: &mut Reader) -> Option<String> {
    let it = r.array_begin("{sa{sv}}")?;
    let mut state = None;
    while r.more(&it) {
        let iface = r.string()?;
        if iface != TRANSPORT_IFACE {
            if !r.skip("a{sv}") {
                return state;
            }
            continue;
        }
        each_prop(r, |k, sig, r| {
            if k == "State" && sig == "s" {
                state = r.string();
                true
            } else {
                false
            }
        });
    }
    state
}

// ---------------------------------------------------------------------------
// Signals (reader thread: cache and callback only, never a call)
// ---------------------------------------------------------------------------

fn note_change() {
    if let Some(cb) = with(|s| s.change_cb) {
        cb();
    }
}

fn on_signal(_c: &Conn, m: &Msg) {
    let mut r = m.reader();
    if m.interface == OBJMAN_IFACE && (m.member == "InterfacesAdded" || m.member == "InterfacesRemoved") {
        let Some(path) = r.string() else { return };
        let added = m.member == "InterfacesAdded";
        if path_is_transport(&path) {
            if added {
                if let Some(state) = read_transport_state(&mut r) {
                    with(|s| s.transport_note(&path, &state));
                    crate::log_err!("btstack: the A2DP stream {} is there, {state}", leaf(&path));
                }
            } else {
                with(|s| s.transport_forget(&path));
            }
            return note_change();
        }
        if let Some(a) = address_from_path(&path) {
            if path_is_a2dp_sink(&path) {
                with(|s| if added { pcm_add(&mut s.sinks, &a) } else { pcm_remove(&mut s.sinks, &a) });
                crate::log_err!("btstack: the A2DP sink on {a} is {}", if added { "ready" } else { "gone" });
            } else if path_is_a2dp_source(&path) {
                with(|s| if added { pcm_add(&mut s.sources, &a) } else { pcm_remove(&mut s.sources, &a) });
                crate::log_err!(
                    "btstack: {a} {} this device",
                    if added { "is streaming to" } else { "has stopped streaming to" }
                );
            }
        }
        return note_change();
    }
    if m.interface == PROPS_IFACE && m.member == "PropertiesChanged" {
        let Some(iface) = r.string() else { return };
        if iface == TRANSPORT_IFACE {
            // Only an active stream is rendered: said the instant it changes.
            each_prop(&mut r, |k, sig, r| {
                if k == "State" && sig == "s" {
                    if let Some(state) = r.string() {
                        with(|s| s.transport_note(&m.path, &state));
                        crate::log_err!("btstack: the A2DP stream {} -> {state}", leaf(&m.path));
                    }
                    true
                } else {
                    false
                }
            });
        } else if iface == MEDIA_PLAYER_IFACE {
            // The one honest answer to "play or pause", whichever end changed it.
            each_prop(&mut r, |k, sig, r| match (k, sig) {
                ("Status", "s") => {
                    if let Some(st) = r.string() {
                        crate::log_err!("btstack: the remote player is {st}");
                        with(|s| s.media_status = st);
                    }
                    true
                }
                ("Track", "a{sv}") => {
                    let t = read_track(r);
                    with(|s| s.store_track(t));
                    true
                }
                _ => false,
            });
        }
    }
    // Anything else let through is a reason to re-read.
    note_change();
}

// ---------------------------------------------------------------------------
// The pairing agent: the user tapping the device IS the confirmation; an
// agent that does not reply leaves bluez waiting its whole timeout.
// ---------------------------------------------------------------------------

fn on_call(c: &Conn, m: &Msg) {
    if m.interface != AGENT_IFACE {
        c.error(m, "org.freedesktop.DBus.Error.UnknownInterface", "no such interface here");
        return;
    }
    match m.member.as_str() {
        "Release" | "Cancel" | "RequestConfirmation" | "RequestAuthorization" | "DisplayPasskey" | "DisplayPinCode" => {
            crate::log_err!("btstack: agent {} -> accepted", m.member);
            c.reply(m, "", |_| {});
        }
        "AuthorizeService" => {
            // Logged, not filtered: refusing vendor services broke remote keys.
            let mut r = m.reader();
            let path = r.string().unwrap_or_default();
            let uuid = r.string().unwrap_or_default();
            crate::log_err!("btstack: agent authorising {uuid} on {path}");
            c.reply(m, "", |_| {});
        }
        "RequestPinCode" | "RequestPasskey" => {
            // Refused outright: bluez gives up at once instead of waiting.
            crate::log_err!("btstack: agent {} -> refused (no keypad on this device)", m.member);
            c.error(m, "org.bluez.Error.Rejected", "no input on this device");
        }
        _ => {
            c.error(m, "org.freedesktop.DBus.Error.UnknownMethod", "not implemented");
        }
    }
}

// ---------------------------------------------------------------------------
// Calls
// ---------------------------------------------------------------------------

fn call(dest: &str, path: &str, iface: &str, member: &str, sig: &str, body: impl FnOnce(&mut Writer), ms: u64) -> Result<Reply, String> {
    let c = conn().ok_or_else(String::new)?;
    c.call(dest, path, iface, member, sig, body, ms)
}

/// A call without arguments; the error logged and handed back.
fn call_ok(dest: &str, path: &str, iface: &str, member: &str, ms: u64) -> Result<(), String> {
    call(dest, path, iface, member, "", |_| {}, ms).map(|_| ()).map_err(|e| {
        crate::log_err!("btstack: {iface}.{member} -> {}", if e.is_empty() { "no reply" } else { &e });
        e
    })
}

/// Properties.Get, the reply positioned after the variant's signature when
/// it is `expect`.
fn get_prop(dest: &str, path: &str, iface: &str, name: &str, expect: &str) -> Option<Reply> {
    let reply = call(dest, path, PROPS_IFACE, "Get", "ss", |w| {
        w.string(iface);
        w.string(name);
    }, CALL_MS)
    .ok()?;
    let mut r = reply.reader();
    (r.signature()? == expect).then_some(reply)
}

/// The reader of a Get reply, past the variant's signature.
fn after_sig(reply: &Reply) -> Reader<'_> {
    let mut r = reply.reader();
    r.signature();
    r
}

fn set_prop(dest: &str, path: &str, iface: &str, name: &str, shown: &str, value: impl FnOnce(&mut Writer)) -> bool {
    match call(dest, path, PROPS_IFACE, "Set", "ssv", |w| {
        w.string(iface);
        w.string(name);
        value(w);
    }, CALL_MS)
    {
        Ok(_) => true,
        Err(e) => {
            crate::log_err!("btstack: {name} = {shown} refused: {}", if e.is_empty() { "no reply" } else { &e });
            false
        }
    }
}

/// Whether a name has an owner on the bus: "bluetoothd is up" as opposed to
/// "the process exists".
pub fn service_ready(name: &str) -> bool {
    call("org.freedesktop.DBus", "/org/freedesktop/DBus", "org.freedesktop.DBus", "NameHasOwner", "s", |w| w.string(name), CALL_MS)
        .ok()
        .and_then(|r| r.reader().bool())
        .unwrap_or(false)
}

pub fn wait_service(name: &str, timeout_ms: u64) -> bool {
    let mut waited = 0;
    loop {
        if service_ready(name) {
            return true;
        }
        if waited >= timeout_ms {
            return false;
        }
        std::thread::sleep(Duration::from_millis(100));
        waited += 100;
    }
}

/// The agent registered and made the default; AlreadyExists is ours from a
/// previous run.
pub fn register_agent() -> bool {
    if let Err(e) = call(BLUEZ, BLUEZ_ROOT, AGENT_MANAGER_IFACE, "RegisterAgent", "os", |w| {
        w.path(AGENT_PATH);
        w.string(AGENT_CAPABILITY);
    }, CALL_MS)
    {
        if !e.contains("AlreadyExists") {
            crate::log_err!("btstack: RegisterAgent refused: {}", if e.is_empty() { "no reply" } else { &e });
            return false;
        }
    }
    if let Err(e) = call(BLUEZ, BLUEZ_ROOT, AGENT_MANAGER_IFACE, "RequestDefaultAgent", "o", |w| w.path(AGENT_PATH), CALL_MS) {
        crate::log_err!("btstack: RequestDefaultAgent refused: {}", if e.is_empty() { "no reply" } else { &e });
        return false;
    }
    crate::log_err!("btstack: agent registered at {AGENT_PATH}");
    true
}

const MATCHES: [&str; 4] = [
    "type='signal',sender='org.bluez',interface='org.freedesktop.DBus.ObjectManager'",
    "type='signal',sender='org.bluez',interface='org.freedesktop.DBus.Properties',member='PropertiesChanged'",
    "type='signal',sender='org.bluealsa',interface='org.freedesktop.DBus.ObjectManager'",
    "type='signal',sender='org.bluealsa',interface='org.freedesktop.DBus.Properties',member='PropertiesChanged'",
];

/// The system bus, the subscriptions, the agent's handler. Safe when open.
pub fn open() -> bool {
    if alive() {
        return true;
    }
    close();
    let Some(c) = Conn::connect_system(None, Some(Box::new(on_call))) else { return false };
    c.set_signal_handler(Some(Box::new(on_signal)));
    // A rule naming a service not on the bus yet is accepted all the same.
    for m in MATCHES {
        c.add_match(m);
    }
    with(|s| s.conn = Some(c));
    true
}

/// Closes the connection and forgets the cache built from it.
pub fn close() {
    let c = with(|s| {
        s.sinks.clear();
        s.conn.take()
    });
    if let Some(c) = c {
        c.disconnect();
    }
}

/// False once dbus-daemon has gone: time to open again.
pub fn alive() -> bool {
    with(|s| s.conn.as_ref().is_some_and(Conn::alive))
}

/// Rung on the reader thread: record and return.
pub fn set_change_cb(cb: Option<fn()>) {
    with(|s| s.change_cb = cb);
}

// ---------------------------------------------------------------------------
// The adapter
// ---------------------------------------------------------------------------

/// Adapter1 answers only once bluetoothd has the controller.
pub fn adapter_ready() -> bool {
    get_prop(BLUEZ, ADAPTER_PATH, ADAPTER_IFACE, "Powered", "b").is_some()
}

pub fn wait_adapter(timeout_ms: u64) -> bool {
    let mut waited = 0;
    loop {
        if adapter_ready() {
            return true;
        }
        if waited >= timeout_ms {
            return false;
        }
        std::thread::sleep(Duration::from_millis(200));
        waited += 200;
    }
}

pub fn set_powered(on: bool) -> bool {
    set_prop(BLUEZ, ADAPTER_PATH, ADAPTER_IFACE, "Powered", if on { "true" } else { "false" }, |w| w.variant_bool(on))
}

pub fn powered() -> Option<bool> {
    get_prop(BLUEZ, ADAPTER_PATH, ADAPTER_IFACE, "Powered", "b").and_then(|r| after_sig(&r).bool())
}

pub fn set_discoverable(on: bool) -> bool {
    set_prop(BLUEZ, ADAPTER_PATH, ADAPTER_IFACE, "Discoverable", if on { "true" } else { "false" }, |w| w.variant_bool(on))
}

/// 0 is "until told otherwise" (bluez's 180 hides the player mid-search).
pub fn set_discoverable_timeout(seconds: u32) -> bool {
    set_prop(BLUEZ, ADAPTER_PATH, ADAPTER_IFACE, "DiscoverableTimeout", &seconds.to_string(), |w| w.variant_u32(seconds))
}

pub fn set_pairable(on: bool) -> bool {
    set_prop(BLUEZ, ADAPTER_PATH, ADAPTER_IFACE, "Pairable", if on { "true" } else { "false" }, |w| w.variant_bool(on))
}

pub fn set_alias(alias: &str) -> bool {
    !alias.is_empty() && set_prop(BLUEZ, ADAPTER_PATH, ADAPTER_IFACE, "Alias", alias, |w| w.variant_string(alias))
}

/// "Already discovering" (and its siblings) is the wanted state, not a failure.
pub fn discovery(on: bool) -> bool {
    match call(BLUEZ, ADAPTER_PATH, ADAPTER_IFACE, if on { "StartDiscovery" } else { "StopDiscovery" }, "", |_| {}, CALL_MS) {
        Ok(_) => true,
        Err(e) if e.contains("InProgress") || e.contains("NotAuthorized") || e.contains("Failed") => {
            crate::log_err!("btstack: discovery {}: {e} (already in the wanted state)", if on { "on" } else { "off" });
            true
        }
        Err(e) => {
            crate::log_err!("btstack: discovery {} -> {}", if on { "on" } else { "off" }, if e.is_empty() { "no reply" } else { &e });
            false
        }
    }
}

// ---------------------------------------------------------------------------
// Devices
// ---------------------------------------------------------------------------

fn managed_objects(dest: &str) -> Result<Reply, String> {
    call(dest, "/", OBJMAN_IFACE, "GetManagedObjects", "", |_| {}, CALL_MS)
}

/// Walks a GetManagedObjects reply: `f(path, interface, reader)` for each
/// interface; it returns false when it did not consume the a{sv}.
fn each_object(reply: &Reply, mut f: impl FnMut(&str, &str, &mut Reader) -> bool) -> bool {
    let mut r = reply.reader();
    let Some(objects) = r.array_begin("{oa{sa{sv}}}") else { return false };
    while r.more(&objects) {
        let Some(path) = r.string() else { break };
        let Some(ifaces) = r.array_begin("{sa{sv}}") else { break };
        while r.more(&ifaces) {
            let Some(iface) = r.string() else { break };
            if !f(&path, &iface, &mut r) && !r.skip("a{sv}") {
                break;
            }
        }
        if r.bad {
            break;
        }
    }
    !r.bad
}

/// Every device bluez knows, paired and discovered.
pub fn devices() -> Vec<Device> {
    let reply = match managed_objects(BLUEZ) {
        Ok(r) => r,
        Err(e) => {
            crate::log_err!("btstack: GetManagedObjects -> {}", if e.is_empty() { "no reply" } else { &e });
            return Vec::new();
        }
    };
    let mut out: Vec<Device> = Vec::new();
    let mut last_path = String::new();
    let ok = each_object(&reply, |path, iface, r| {
        if iface != DEVICE_IFACE {
            return false;
        }
        let mut dev = Device::default();
        read_device(r, &mut dev);
        if dev.address.is_empty() {
            dev.address = address_from_path(path).unwrap_or_default();
        }
        // A record without an address cannot be acted on.
        if !dev.address.is_empty() && last_path != path {
            out.push(dev);
            last_path = path.to_string();
        }
        true
    });
    if !ok {
        crate::log_err!("btstack: the GetManagedObjects reply stopped parsing after {} devices", out.len());
    }
    out
}

fn device_call(address: &str, member: &str, ms: u64) -> Result<(), String> {
    let Some(path) = device_path(address) else {
        crate::log_err!("btstack: '{address}' is not an address");
        return Err(String::new());
    };
    call_ok(BLUEZ, &path, DEVICE_IFACE, member, ms)
}

/// Returns when the pairing finished, one way or the other.
pub fn pair(address: &str, timeout_ms: u64) -> bool {
    device_call(address, "Pair", timeout_ms).is_ok()
}

/// Every profile; returns with the ACL link up (not the audio). Err carries
/// bluez's refusal ("org.bluez.Error.Failed: Host is down").
pub fn connect(address: &str, timeout_ms: u64) -> Result<(), String> {
    device_call(address, "Connect", timeout_ms)
}

pub fn disconnect(address: &str) -> bool {
    device_call(address, "Disconnect", CALL_MS).is_ok()
}

fn connect_profile(address: &str, uuid: &str, what: &str, timeout_ms: u64) -> bool {
    let Some(path) = device_path(address) else { return false };
    match call(BLUEZ, &path, DEVICE_IFACE, "ConnectProfile", "s", |w| w.string(uuid), timeout_ms) {
        Ok(_) => true,
        Err(e) => {
            crate::log_err!("btstack: ConnectProfile({what}) on {address} -> {}", if e.is_empty() { "no reply" } else { &e });
            false
        }
    }
}

/// The headphones' A2DP stream alone, after bluealsa restarted under it.
pub fn connect_a2dp(address: &str, timeout_ms: u64) -> bool {
    connect_profile(address, UUID_A2DP_SINK, "A2DP sink", timeout_ms)
}

/// A phone's A2DP source streaming here.
pub fn connect_a2dp_source(address: &str, timeout_ms: u64) -> bool {
    connect_profile(address, UUID_A2DP_SOURCE, "A2DP source", timeout_ms)
}

pub fn trust(address: &str, on: bool) -> bool {
    device_path(address)
        .is_some_and(|p| set_prop(BLUEZ, &p, DEVICE_IFACE, "Trusted", if on { "true" } else { "false" }, |w| w.variant_bool(on)))
}

/// An empty alias gives the device back the name it announces.
pub fn set_device_alias(address: &str, alias: &str) -> bool {
    let Some(p) = device_path(address) else { return false };
    match call(BLUEZ, &p, PROPS_IFACE, "Set", "ssv", |w| {
        w.string(DEVICE_IFACE);
        w.string("Alias");
        w.variant_string(alias);
    }, CALL_MS)
    {
        Ok(_) => true,
        Err(e) => {
            crate::log_err!("btstack: alias of {address} -> {}", if e.is_empty() { "no reply" } else { &e });
            false
        }
    }
}

/// Forgets pairing and link key; one bluez does not have is forgotten.
pub fn remove(address: &str) -> bool {
    let Some(p) = device_path(address) else { return false };
    match call(BLUEZ, ADAPTER_PATH, ADAPTER_IFACE, "RemoveDevice", "o", |w| w.path(&p), CALL_MS) {
        Ok(_) => true,
        Err(e) if e.contains("DoesNotExist") => true,
        Err(e) => {
            crate::log_err!("btstack: RemoveDevice {address} -> {}", if e.is_empty() { "no reply" } else { &e });
            false
        }
    }
}

// ---------------------------------------------------------------------------
// bluealsa
// ---------------------------------------------------------------------------

/// The PCM list re-read: after connecting, existing objects were never
/// announced.
pub fn refresh_audio() {
    let Ok(reply) = managed_objects(BALSA) else {
        // Not on the bus yet: no PCM can exist.
        with(|s| {
            s.sinks.clear();
            s.sources.clear();
        });
        return;
    };
    let (mut sinks, mut sources) = (Vec::new(), Vec::new());
    let mut r = reply.reader();
    if let Some(objects) = r.array_begin("{oa{sa{sv}}}") {
        while r.more(&objects) {
            let Some(path) = r.string() else { break };
            if !r.skip("a{sa{sv}}") {
                break;
            }
            if let Some(a) = address_from_path(&path) {
                if path_is_a2dp_sink(&path) && sinks.len() < MAX_PCMS {
                    sinks.push(a);
                } else if path_is_a2dp_source(&path) && sources.len() < MAX_PCMS {
                    sources.push(a);
                }
            }
        }
    }
    with(|s| {
        s.sinks = sinks;
        s.sources = sources;
    });
}

/// The codecs a stream offers and the one it settled on.
pub fn codecs_dir(address: &str, receiving: bool) -> (Vec<String>, String) {
    let Some(path) = pcm_path(address, receiving) else { return (Vec::new(), String::new()) };
    // The selected one is a property (an older bluealsa without GetCodecs
    // still answers it).
    let selected = get_prop(BALSA, &path, BALSA_PCM_IFACE, "Codec", "s").and_then(|r| after_sig(&r).string()).unwrap_or_default();
    let reply = match call(BALSA, &path, BALSA_PCM_IFACE, "GetCodecs", "", |_| {}, CALL_MS) {
        Ok(r) => r,
        Err(e) => {
            crate::log_err!("btstack: GetCodecs on {address} -> {}", if e.is_empty() { "no reply" } else { &e });
            return (Vec::new(), selected);
        }
    };
    let mut out = Vec::new();
    let mut r = reply.reader();
    if let Some(it) = r.array_begin("{sa{sv}}") {
        while r.more(&it) {
            let Some(name) = r.string() else { break };
            if !r.skip("a{sv}") {
                break;
            }
            if !name.is_empty() {
                out.push(name);
            }
        }
    }
    (out, selected)
}

pub fn codecs(address: &str) -> (Vec<String>, String) {
    codecs_dir(address, false)
}

/// Renegotiating tears the stream down and builds it again: a longer wait.
pub fn select_codec_dir(address: &str, receiving: bool, codec: &str) -> bool {
    let Some(path) = pcm_path(address, receiving).filter(|_| !codec.is_empty()) else { return false };
    let r = call(BALSA, &path, BALSA_PCM_IFACE, "SelectCodec", "sa{sv}", |w| {
        w.string(codec);
        w.array("{sv}", |_| {}); // bluealsa picks the defaults
    }, 15000);
    crate::log_err!(
        "btstack: codec {codec} on {address} ({}) -> {}",
        if receiving { "sink" } else { "source" },
        match &r {
            Ok(_) => "ok".to_string(),
            Err(e) if e.is_empty() => "no reply".into(),
            Err(e) => e.clone(),
        }
    );
    r.is_ok()
}

pub fn select_codec(address: &str, codec: &str) -> bool {
    select_codec_dir(address, false, codec)
}

/// The PCM's volume word, both channels with their mute bits, carried whole
/// across a codec change (the new PCM starts at bluealsa's default).
pub fn pcm_volume_get(address: &str, receiving: bool) -> Option<u16> {
    let path = pcm_path(address, receiving)?;
    get_prop(BALSA, &path, BALSA_PCM_IFACE, "Volume", "q").and_then(|r| after_sig(&r).u16())
}

pub fn pcm_volume_set(address: &str, receiving: bool, volume: u16) -> bool {
    let Some(path) = pcm_path(address, receiving) else { return false };
    match call(BALSA, &path, PROPS_IFACE, "Set", "ssv", |w| {
        w.string(BALSA_PCM_IFACE);
        w.string("Volume");
        w.variant_u16(volume);
    }, CALL_MS)
    {
        Ok(_) => true,
        Err(e) => {
            crate::log_err!("btstack: volume not restored on {path}: {}", if e.is_empty() { "no reply" } else { &e });
            false
        }
    }
}

/// bluealsa's format word: sign, endianness, width in the low byte.
pub fn format_name(f: u16) -> &'static str {
    match f {
        0x0108 => "8 bit",
        0x8210 => "16 bit",
        0x8318 => "24 bit (packed)",
        0x8418 => "24 bit",
        0x8420 => "32 bit",
        _ => "unknown format",
    }
}

fn format_bits(f: u16) -> u32 {
    match f & 0xFF {
        b @ (8 | 16 | 24 | 32) => b as u32,
        _ => 0,
    }
}

/// Codec, rate, channels and format of one stream (GetAll on the PCM).
fn pcm_props(address: &str, receiving: bool) -> Option<(String, u32, u8, u16)> {
    let path = pcm_path(address, receiving)?;
    let reply = call(BALSA, &path, PROPS_IFACE, "GetAll", "s", |w| w.string(BALSA_PCM_IFACE), CALL_MS).ok()?;
    let (mut codec, mut rate, mut ch, mut fmt) = (String::new(), 0u32, 0u8, 0u16);
    let mut r = reply.reader();
    let ok = each_prop(&mut r, |k, sig, r| match (k, sig) {
        ("Codec", "s") => r.string().map(|v| codec = v).is_some(),
        ("Sampling", "u") => r.u32().map(|v| rate = v).is_some(),
        ("Channels", "y") => r.byte().map(|v| ch = v).is_some(),
        ("Format", "q") => r.u16().map(|v| fmt = v).is_some(),
        _ => false,
    });
    ok.then_some((codec, rate, ch, fmt))
}

pub fn stream_info(address: &str, receiving: bool) -> Option<StreamInfo> {
    let (codec, rate, ch, fmt) = pcm_props(address, receiving)?;
    Some(StreamInfo { codec, rate, channels: ch as u32, bits: format_bits(fmt) })
}

/// "AAC, 44100 Hz, 2 ch, 16 bit": the half of the path the player does not
/// own ("it chops" at SBC 44.1 and at LDAC 96 are different problems).
pub fn audio_info(address: &str) -> Option<String> {
    let (codec, rate, ch, fmt) = pcm_props(address, false)?;
    Some(format!("{}, {rate} Hz, {ch} ch, {}", if codec.is_empty() { "?" } else { &codec }, format_name(fmt)))
}

/// The bluealsa daemon's version ("4.3.1"), the file in the firmware.
pub fn bluealsa_version() -> Option<String> {
    let v = get_prop(BALSA, BALSA_MANAGER_PATH, BALSA_MANAGER_IFACE, "Version", "s").and_then(|r| after_sig(&r).string())?;
    let v = v.strip_prefix('v').unwrap_or(&v).to_string();
    (!v.is_empty()).then_some(v)
}

/// "fdN=state" for each A2DP transport of the device: only "active" is
/// rendered, and more than one means an orphan.
pub fn a2dp_streams(address: &str) -> Option<String> {
    let dev = device_path(address)?;
    let reply = managed_objects(BLUEZ).ok()?;
    let mut parts = Vec::new();
    let ok = each_object(&reply, |path, iface, r| {
        let mine = path.starts_with(&dev) && path.as_bytes().get(dev.len()) == Some(&b'/');
        if !mine || iface != TRANSPORT_IFACE {
            return false;
        }
        let mut state = "?".to_string();
        each_prop(r, |k, sig, r| {
            if k == "State" && sig == "s" {
                if let Some(s) = r.string() {
                    state = s;
                }
                true
            } else {
                false
            }
        });
        parts.push(format!("{}={state}", leaf(path)));
        true
    });
    if !ok {
        return None;
    }
    Some(if parts.is_empty() { "no stream".into() } else { parts.join(" ") })
}

// ---------------------------------------------------------------------------
// AVRCP going out: the side keys tell the phone at the other end.
// ---------------------------------------------------------------------------

/// The player object the remote registered (numbered per device).
fn remote_player_path(address: &str) -> Option<String> {
    let prefix = device_path(address)?;
    let reply = managed_objects(BLUEZ).ok()?;
    let mut found = None;
    each_object(&reply, |path, iface, _| {
        if found.is_none() && iface == MEDIA_PLAYER_IFACE && path.starts_with(&prefix) && path.as_bytes().get(prefix.len()) == Some(&b'/') {
            found = Some(path.to_string());
        }
        false
    });
    found
}

pub fn media_track() -> Option<Track> {
    let t = with(|s| s.media_track.clone());
    (!t.title.is_empty() || !t.artist.is_empty()).then_some(t)
}

/// Moves whenever the track cache changes.
pub fn media_serial() -> u32 {
    with(|s| s.media_serial)
}

/// "playing", "paused", "stopped"; None when nothing has said.
pub fn media_status() -> Option<String> {
    let s = with(|s| s.media_status.clone());
    (!s.is_empty()).then_some(s)
}

/// Status and track read outright (a link that came up brings no signal).
/// Only answers replace the cache: a Get refused mid-renegotiation says
/// nothing about what is playing.
pub fn refresh_media_status(address: &str) {
    if address.is_empty() || conn().is_none() {
        return;
    }
    let cached = with(|s| (s.player_address == address && !s.player_path.is_empty()).then(|| s.player_path.clone()));
    let path = match cached.or_else(|| remote_player_path(address)) {
        Some(p) => p,
        None => return with(|s| s.player_path.clear()),
    };
    with(|s| {
        s.player_path = path.clone();
        s.player_address = address.to_string();
    });
    let status = get_prop(BLUEZ, &path, MEDIA_PLAYER_IFACE, "Status", "s").and_then(|r| after_sig(&r).string());
    let track = get_prop(BLUEZ, &path, MEDIA_PLAYER_IFACE, "Track", "a{sv}").map(|r| read_track(&mut after_sig(&r)));
    if status.is_none() && track.is_none() {
        return with(|s| s.player_path.clear()); // gone or renumbered
    }
    with(|s| {
        if let Some(t) = track {
            s.store_track(t);
        }
        if let Some(st) = status {
            s.media_status = st;
        }
    });
}

/// The sender went away: nothing is playing.
pub fn forget_media() {
    with(|s| {
        s.player_path.clear();
        s.player_address.clear();
        s.store_track(Track::default());
        s.media_status.clear();
    });
}

/// A status recorded at once, so a second press before the confirming
/// signal does not send the same command twice.
pub fn note_media_status(status: &str) {
    with(|s| s.media_status = status.to_string());
}

/// "Play", "Pause", "Next", "Previous" -- on the remote's player, or on the
/// older MediaControl1 (deprecated, not absent) when it has none.
pub fn media_command(address: &str, member: &str) -> bool {
    if let Some(p) = remote_player_path(address) {
        if call_ok(BLUEZ, &p, MEDIA_PLAYER_IFACE, member, CALL_MS).is_ok() {
            return true;
        }
    }
    device_path(address).is_some_and(|p| call_ok(BLUEZ, &p, MEDIA_CONTROL_IFACE, member, CALL_MS).is_ok())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn paths_and_caches() {
        assert_eq!(device_path("aa:bb:cc:dd:ee:0f").as_deref(), Some("/org/bluez/hci0/dev_AA_BB_CC_DD_EE_0F"));
        assert!(device_path("aa:bb;cc:dd:ee:ff").is_none() && device_path("aa:bb").is_none());
        assert_eq!(
            pcm_path("AA:BB:CC:DD:EE:FF", true).as_deref(),
            Some("/org/bluealsa/hci0/dev_AA_BB_CC_DD_EE_FF/a2dpsnk/source")
        );
        assert_eq!(address_from_path("/org/bluealsa/hci0/dev_AA_BB_CC_DD_EE_FF/a2dpsrc/sink").as_deref(), Some("AA:BB:CC:DD:EE:FF"));
        assert!(path_is_transport("/org/bluez/hci0/dev_AA_BB_CC_DD_EE_FF/sep1/fd0"));
        with(|s| {
            s.transport_note("/org/bluez/hci0/dev_AA_BB_CC_DD_EE_FF/sep1/fd0", "idle");
            s.transport_note("/org/bluez/hci0/dev_AA_BB_CC_DD_EE_FF/sep1/fd1", "active");
        });
        assert_eq!(transport_sending("AA:BB:CC:DD:EE:FF").0, 1);
        assert_eq!(transport_sending("11:22:33:44:55:66").0, -1);
        with(|s| s.transport_forget("/org/bluez/hci0/dev_AA_BB_CC_DD_EE_FF/sep1/fd1"));
        assert_eq!(transport_sending("AA:BB:CC:DD:EE:FF").0, 0);
        assert_eq!(format_bits(0x8318), 24);
        assert_eq!(format_name(0x8210), "16 bit");
    }

    #[test]
    fn device_props() {
        let mut w = Writer::default();
        w.array("{sv}", |w| {
            w.dict_string("Address", "AA:BB:CC:DD:EE:FF");
            w.dict_string("Name", "Phones");
            w.dict_string("Alias", "My Phones");
            w.dict_bool("Paired", true);
            w.dict_variant_begin("RSSI", "n");
            w.u16((-60i16) as u16);
            w.dict_strings("UUIDs", &[UUID_A2DP_SINK]);
            w.dict_i64("Unknown", 5);
        });
        let mut r = Reader::new(w.bytes(), cfg!(target_endian = "big"));
        let mut d = Device::default();
        read_device(&mut r, &mut d);
        assert_eq!((d.name.as_str(), d.paired, d.rssi, d.audio_sink), ("My Phones", true, -60, true));
        assert!(!r.bad);
    }
}
