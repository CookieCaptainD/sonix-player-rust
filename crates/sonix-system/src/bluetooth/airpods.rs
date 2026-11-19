//! `src/system/bluetooth/airpods.c`: what a pair of AirPods says about
//! itself over Apple's accessory protocol (AAP, L2CAP PSM 0x1001 on the same
//! classic link as the music): battery of each bud and the case as real
//! percentages, the model, the noise-control mode and the long-press cycle.
//! Connect, handshake, ask for notifications, read; the rest is stepped
//! over. One worker owns the socket; callers get copies.

use std::sync::{Condvar, Mutex, MutexGuard};
use std::time::{Duration, Instant};

const AF_BLUETOOTH: i32 = 31;
const BTPROTO_L2CAP: i32 = 0;
const AAP_PSM: u16 = 0x1001;
const AAP_HANDSHAKE: [u8; 16] = [0x00, 0x00, 0x04, 0x00, 0x01, 0x00, 0x02, 0x00, 0, 0, 0, 0, 0, 0, 0, 0];
/// "Send me everything" (the mask an iPhone ends up sending).
const AAP_REQUEST_NOTIFICATIONS: [u8; 10] = [0x04, 0x00, 0x04, 0x00, 0x0F, 0x00, 0xFF, 0xFF, 0xFF, 0xFF];
const OPCODE_BATTERY: u8 = 0x04;
const OPCODE_SETTING: u8 = 0x09;
const OPCODE_METADATA: u8 = 0x1D;
const SETTING_NOISE: u8 = 0x0D;
const SETTING_NOISE_CYCLE: u8 = 0x1A;
const BATTERY_SINGLE: u8 = 0x01;
const BATTERY_RIGHT: u8 = 0x02;
const BATTERY_LEFT: u8 = 0x04;
const BATTERY_CASE: u8 = 0x08;
const RETRY_MS: u64 = 4000;
/// Before giving up on a device: it is not Apple.
const CONNECT_ATTEMPTS: u32 = 3;
const NOTIFY_RETRY_MS: u128 = 2000;
const POLL_MS: i32 = 400;

pub const CYCLE_CANCELLATION: u8 = 0x02;
pub const CYCLE_TRANSPARENCY: u8 = 0x04;
pub const CYCLE_ADAPTIVE: u8 = 0x08;
pub const CYCLE_ALL: u8 = CYCLE_CANCELLATION | CYCLE_TRANSPARENCY | CYCLE_ADAPTIVE;

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub enum Model {
    #[default]
    Unknown,
    Gen1,
    Gen2,
    Gen3,
    Gen4,
    Pro,
    Max,
}

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub enum Charge {
    #[default]
    Unknown,
    Charging,
    NotCharging,
    /// In the case, or not there.
    Absent,
}

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub enum Noise {
    #[default]
    Unknown,
    Off,
    Cancellation,
    Transparency,
    Adaptive,
}

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct Level {
    /// False when this part was not in the last report.
    pub known: bool,
    pub percent: i32,
    pub charge: Charge,
}

#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct State {
    pub connected: bool,
    pub have_battery: bool,
    pub model: Model,
    /// "A2084" and its like.
    pub model_number: String,
    /// A product name, never translated.
    pub name: String,
    pub has_noise_control: bool,
    pub has_adaptive: bool,
    pub has_press_hold: bool,
    pub noise: Noise,
    pub noise_cycle: u8,
    pub cycle_known: bool,
    pub left: Level,
    pub right: Level,
    /// The Max: one headset, one battery.
    pub single: Level,
    pub charging_case: Level,
    /// Bumps on every change.
    pub serial: u32,
}

/// Model number, family, name, noise control, adaptive, configurable press.
const MODELS: &[(&str, Model, &str, bool, bool, bool)] = &[
    ("A1523", Model::Gen1, "AirPods", false, false, false),
    ("A1722", Model::Gen1, "AirPods", false, false, false),
    ("A2031", Model::Gen2, "AirPods 2", false, false, false),
    ("A2032", Model::Gen2, "AirPods 2", false, false, false),
    ("A2564", Model::Gen3, "AirPods 3", false, false, false),
    ("A2565", Model::Gen3, "AirPods 3", false, false, false),
    ("A3050", Model::Gen4, "AirPods 4", false, false, false),
    ("A3053", Model::Gen4, "AirPods 4", false, false, false),
    ("A3054", Model::Gen4, "AirPods 4", false, false, false),
    ("A3058", Model::Gen4, "AirPods 4", false, false, false),
    ("A3055", Model::Gen4, "AirPods 4 ANC", true, true, true),
    ("A3056", Model::Gen4, "AirPods 4 ANC", true, true, true),
    ("A3057", Model::Gen4, "AirPods 4 ANC", true, true, true),
    ("A3059", Model::Gen4, "AirPods 4 ANC", true, true, true),
    ("A2083", Model::Pro, "AirPods Pro", true, false, false),
    ("A2084", Model::Pro, "AirPods Pro", true, false, false),
    ("A2190", Model::Pro, "AirPods Pro", true, false, false),
    ("A2698", Model::Pro, "AirPods Pro 2", true, true, true),
    ("A2699", Model::Pro, "AirPods Pro 2", true, true, true),
    ("A2700", Model::Pro, "AirPods Pro 2", true, true, true),
    ("A2931", Model::Pro, "AirPods Pro 2", true, true, true),
    ("A2968", Model::Pro, "AirPods Pro 2", true, true, true),
    ("A3047", Model::Pro, "AirPods Pro 2", true, true, true),
    ("A3048", Model::Pro, "AirPods Pro 2", true, true, true),
    ("A3049", Model::Pro, "AirPods Pro 2", true, true, true),
    ("A3063", Model::Pro, "AirPods Pro 3", true, true, true),
    ("A3064", Model::Pro, "AirPods Pro 3", true, true, true),
    ("A3065", Model::Pro, "AirPods Pro 3", true, true, true),
    ("A3122", Model::Pro, "AirPods Pro 3", true, true, true),
    ("A2096", Model::Max, "AirPods Max", true, false, false),
    ("A3184", Model::Max, "AirPods Max", true, false, false),
];

/// The family from the Bluetooth name, for a pair that never sends its
/// metadata ("Mattia's AirPods Pro").
fn model_from_name(name: &str) -> Model {
    let l = name.to_lowercase();
    if !l.contains("airpods") {
        Model::Unknown
    } else if l.contains("max") {
        Model::Max
    } else if l.contains("pro") {
        Model::Pro
    } else {
        Model::Unknown
    }
}

fn default_name(m: Model) -> &'static str {
    match m {
        Model::Pro => "AirPods Pro",
        Model::Max => "AirPods Max",
        _ => "AirPods",
    }
}

#[derive(Default)]
struct Shared {
    state: State,
    want_mac: String,
    want_name: String,
    have_mac: String,
    failures: u32,
    pending_noise: Noise,
    pending_cycle: Option<u8>,
    stopping: bool,
    running: bool,
    seen_settings: [u8; 32],
}

static SHARED: Mutex<Option<Shared>> = Mutex::new(None);
static WAKE: Condvar = Condvar::new();
static WORKER: Mutex<Option<std::thread::JoinHandle<()>>> = Mutex::new(None);

struct G(MutexGuard<'static, Option<Shared>>);

impl std::ops::Deref for G {
    type Target = Shared;
    fn deref(&self) -> &Shared {
        self.0.as_ref().unwrap()
    }
}

impl std::ops::DerefMut for G {
    fn deref_mut(&mut self) -> &mut Shared {
        self.0.as_mut().unwrap()
    }
}

fn lock() -> G {
    let mut g = SHARED.lock().unwrap_or_else(|e| e.into_inner());
    g.get_or_insert_with(Shared::default);
    G(g)
}

// ---------------------------------------------------------------------------
// Reading what arrives
// ---------------------------------------------------------------------------

fn charge_from(b: u8) -> Charge {
    match b {
        0x01 | 0x05 => Charge::Charging, // 0x05: optimised charging
        0x02 => Charge::NotCharging,
        0x04 => Charge::Absent,
        _ => Charge::Unknown,
    }
}

fn noise_from(b: u8) -> Noise {
    match b {
        0x01 => Noise::Off,
        0x02 => Noise::Cancellation,
        0x03 => Noise::Transparency,
        0x04 => Noise::Adaptive,
        _ => Noise::Unknown,
    }
}

fn byte_from(n: Noise) -> u8 {
    match n {
        Noise::Off => 1,
        Noise::Cancellation => 2,
        Noise::Transparency => 3,
        Noise::Adaptive => 4,
        Noise::Unknown => 0,
    }
}

/// 04 00 04 00 04 00 N, then N entries: component | 01 | level | status | 01.
/// Only the parts named are updated (a shut case stops being reported).
fn parse_battery(d: &[u8]) {
    if d.len() < 7 {
        return;
    }
    let count = d[6] as usize;
    if count < 1 || 7 + count * 5 > d.len() {
        return;
    }
    let mut s = lock();
    let before = (s.state.left, s.state.right, s.state.single, s.state.charging_case);
    for e in d[7..7 + count * 5].chunks_exact(5) {
        // Counterfeits answer 127 with the case shut: not a reading.
        if e[2] > 100 {
            continue;
        }
        let v = Level { known: true, percent: e[2] as i32, charge: charge_from(e[3]) };
        match e[0] {
            BATTERY_LEFT => s.state.left = v,
            BATTERY_RIGHT => s.state.right = v,
            BATTERY_SINGLE => s.state.single = v,
            BATTERY_CASE => s.state.charging_case = v,
            _ => {}
        }
    }
    let changed = before != (s.state.left, s.state.right, s.state.single, s.state.charging_case) || !s.state.have_battery;
    s.state.have_battery = true;
    if changed {
        s.state.serial = s.state.serial.wrapping_add(1);
        let p = |l: Level| if l.known { l.percent } else { -1 };
        crate::log_info!(
            "airpods: battery L={}% R={}% case={}%",
            p(s.state.left),
            p(s.state.right),
            p(s.state.charging_case)
        );
    }
}

/// 04 00 04 00 09 00 <which> <value> 00 00 00: the noise mode and the
/// long-press cycle are read; every other setting logged once.
fn parse_setting(d: &[u8]) {
    if d.len() < 8 {
        return;
    }
    let mut s = lock();
    match d[6] {
        SETTING_NOISE_CYCLE => {
            let mask = d[7] & CYCLE_ALL;
            if !s.state.cycle_known || s.state.noise_cycle != mask {
                s.state.noise_cycle = mask;
                s.state.cycle_known = true;
                s.state.serial = s.state.serial.wrapping_add(1);
                crate::log_info!("airpods: long press, modes 0x{mask:02x}");
            }
        }
        SETTING_NOISE => {
            let mode = noise_from(d[7]);
            if mode == Noise::Unknown {
                crate::log_info!("airpods: noise control, unknown value 0x{:02x}", d[7]);
            } else if s.state.noise != mode {
                s.state.noise = mode;
                s.state.serial = s.state.serial.wrapping_add(1);
                crate::log_info!("airpods: noise control -> {mode:?}");
            }
        }
        id => {
            let (i, bit) = ((id >> 3) as usize, 1u8 << (id & 7));
            if s.seen_settings[i] & bit == 0 {
                s.seen_settings[i] |= bit;
                crate::log_info!("airpods: setting 0x{id:02x} = 0x{:02x} (not used)", d[7]);
            }
        }
    }
}

/// "A" and four digits: cannot be a firmware version or a serial.
fn looks_like_model_number(s: &str) -> bool {
    s.len() == 5 && s.starts_with('A') && s[1..].bytes().all(|b| b.is_ascii_digit())
}

/// A run of NUL-terminated strings; the one shaped like a model number.
fn parse_metadata(d: &[u8]) {
    let found = d
        .get(6..)
        .unwrap_or(&[])
        .split(|&b| !(0x20..0x7f).contains(&b))
        .filter_map(|run| std::str::from_utf8(run).ok())
        .find(|t| looks_like_model_number(t))
        .map(str::to_string);
    let Some(found) = found else { return };
    let entry = MODELS.iter().find(|m| m.0 == found);
    let mut s = lock();
    let changed = s.state.model_number != found;
    s.state.model_number = found.clone();
    if let Some(&(_, model, name, nc, adaptive, press)) = entry {
        s.state.model = model;
        s.state.name = name.to_string();
        s.state.has_noise_control = nc;
        s.state.has_adaptive = adaptive;
        s.state.has_press_hold = press;
        // How a pair leaves the factory: every mode it has in the cycle.
        if !s.state.cycle_known {
            s.state.noise_cycle = CYCLE_CANCELLATION | CYCLE_TRANSPARENCY | if adaptive { CYCLE_ADAPTIVE } else { 0 };
        }
    }
    if changed {
        s.state.serial = s.state.serial.wrapping_add(1);
        crate::log_info!("airpods: model {found}");
    }
}

/// Hands the parsers one packet; false when it is the other end leaving.
pub fn feed_packet(d: &[u8]) -> bool {
    if d.len() < 4 {
        return true;
    }
    if d[..4] == [0x02, 0x00, 0x04, 0x00] {
        return false;
    }
    if d[..4] != [0x04, 0x00, 0x04, 0x00] || d.len() < 6 {
        return true;
    }
    match d[4] {
        OPCODE_BATTERY => parse_battery(d),
        OPCODE_SETTING => parse_setting(d),
        OPCODE_METADATA => parse_metadata(d),
        _ => {} // ear detection, stem presses, head tracking...
    }
    true
}

// ---------------------------------------------------------------------------
// The session
// ---------------------------------------------------------------------------

/// "AA:BB:..." into the six bytes the kernel wants, least significant first.
fn parse_mac(text: &str) -> Option<[u8; 6]> {
    let v: Vec<u8> = text.split(':').map(|p| u8::from_str_radix(p, 16)).collect::<Result<_, _>>().ok()?;
    let v: [u8; 6] = v.try_into().ok()?;
    let mut out = v;
    out.reverse();
    Some(out)
}

#[repr(C)]
struct SockaddrL2 {
    family: u16,
    psm: u16,
    bdaddr: [u8; 6],
    cid: u16,
    bdaddr_type: u8,
}

/// SEQPACKET: AAP has no length prefix, the L2CAP packet is the message.
fn aap_connect(mac: &str) -> Option<i32> {
    let bdaddr = parse_mac(mac)?;
    let fd = unsafe { libc::socket(AF_BLUETOOTH, libc::SOCK_SEQPACKET | libc::SOCK_CLOEXEC, BTPROTO_L2CAP) };
    if fd < 0 {
        return None;
    }
    let addr = SockaddrL2 { family: AF_BLUETOOTH as u16, psm: AAP_PSM.to_le(), bdaddr, cid: 0, bdaddr_type: 0 };
    let r = unsafe { libc::connect(fd, &addr as *const SockaddrL2 as *const libc::sockaddr, std::mem::size_of::<SockaddrL2>() as u32) };
    if r != 0 {
        unsafe { libc::close(fd) };
        return None;
    }
    Some(fd)
}

fn send_all(fd: i32, mut d: &[u8]) -> bool {
    while !d.is_empty() {
        let n = unsafe { libc::write(fd, d.as_ptr().cast(), d.len()) };
        if n <= 0 {
            if n < 0 && std::io::Error::last_os_error().raw_os_error() == Some(libc::EINTR) {
                continue;
            }
            return false;
        }
        d = &d[n as usize..];
    }
    true
}

fn should_stop(mac: &str) -> bool {
    let s = lock();
    s.stopping || s.want_mac != mac
}

/// Until it ends; poll() so a disconnect or a stop is seen within a tick.
fn run_session(fd: i32, mac: &str) {
    {
        let mut s = lock();
        s.state.connected = true;
        s.state.serial = s.state.serial.wrapping_add(1);
    }
    crate::log_info!("airpods: session open with {mac}");
    let notified_at = Instant::now();
    let mut notified_again = false;
    let mut buf = [0u8; 1024];
    while !should_stop(mac) {
        let mut pfd = libc::pollfd { fd, events: libc::POLLIN, revents: 0 };
        let ready = unsafe { libc::poll(&mut pfd, 1, POLL_MS) };
        if ready < 0 {
            if std::io::Error::last_os_error().raw_os_error() == Some(libc::EINTR) {
                continue;
            }
            break;
        }
        if ready > 0 {
            if pfd.revents & (libc::POLLHUP | libc::POLLERR | libc::POLLNVAL) != 0 {
                break;
            }
            let n = unsafe { libc::read(fd, buf.as_mut_ptr().cast(), buf.len()) };
            if n == 0 {
                break;
            }
            if n < 0 {
                let e = std::io::Error::last_os_error().raw_os_error();
                if e == Some(libc::EINTR) || e == Some(libc::EAGAIN) {
                    continue;
                }
                break;
            }
            if !feed_packet(&buf[..n as usize]) {
                break;
            }
        }
        // What the interface asked for goes out here, on the socket's thread.
        let (noise, cycle, have_battery) = {
            let mut s = lock();
            (std::mem::take(&mut s.pending_noise), s.pending_cycle.take(), s.state.have_battery)
        };
        if noise != Noise::Unknown
            && !send_all(fd, &[0x04, 0x00, 0x04, 0x00, OPCODE_SETTING, 0x00, SETTING_NOISE, byte_from(noise), 0, 0, 0])
        {
            break;
        }
        if let Some(c) = cycle {
            if !send_all(fd, &[0x04, 0x00, 0x04, 0x00, OPCODE_SETTING, 0x00, SETTING_NOISE_CYCLE, c, 0, 0, 0]) {
                break;
            }
        }
        // Some firmware wants asking twice, or the battery never comes.
        if !notified_again && !have_battery && notified_at.elapsed().as_millis() >= NOTIFY_RETRY_MS {
            notified_again = true;
            send_all(fd, &AAP_REQUEST_NOTIFICATIONS);
        }
    }
    unsafe { libc::close(fd) };
    crate::log_info!("airpods: session closed");
}

/// Commands go with the session they were asked of.
fn clear_state() {
    let mut s = lock();
    let serial = s.state.serial.wrapping_add(1);
    s.state = State { serial, ..State::default() };
    s.pending_noise = Noise::Unknown;
    s.pending_cycle = None;
}

/// A desktop has no adapter: SONIX_AIRPODS_FAKE="A2084,85,80,62,2" builds
/// the packets those numbers describe and feeds the same parsers.
fn fake_session() -> bool {
    let Ok(spec) = std::env::var("SONIX_AIRPODS_FAKE") else { return false };
    if spec.is_empty() {
        return false;
    }
    let f: Vec<&str> = spec.split(',').collect();
    let num = |i: usize| f.get(i).and_then(|v| v.trim().parse::<i32>().ok()).unwrap_or(-1);
    let number = f.first().copied().unwrap_or("").to_string();
    {
        let mut s = lock();
        s.state = State { connected: true, serial: s.state.serial.wrapping_add(1), ..State::default() };
    }
    if !number.is_empty() {
        let mut m = vec![0x04, 0x00, 0x04, 0x00, OPCODE_METADATA, 0x00, 0x01, 0xB2, 0x00, 0x08, 0x00];
        m.extend_from_slice(b"Sonix\0");
        m.extend_from_slice(number.as_bytes());
        m.push(0);
        feed_packet(&m);
    }
    let mut levels = [num(1), num(2), num(3)];
    let mut comps = [BATTERY_LEFT, BATTERY_RIGHT, BATTERY_CASE];
    if MODELS.iter().any(|m| m.0 == number && m.1 == Model::Max) {
        levels[1] = -1;
        levels[2] = -1;
        comps[0] = BATTERY_SINGLE;
    }
    let mut b = vec![0x04, 0x00, 0x04, 0x00, OPCODE_BATTERY, 0x00, 0x00];
    for (l, c) in levels.iter().zip(comps) {
        if *l >= 0 {
            b[6] += 1;
            b.extend_from_slice(&[c, 0x01, *l as u8, 0x02, 0x01]);
        }
    }
    feed_packet(&b);
    let noise = num(4);
    if noise > 0 {
        feed_packet(&[0x04, 0x00, 0x04, 0x00, OPCODE_SETTING, 0x00, SETTING_NOISE, noise as u8, 0, 0, 0]);
    }
    while !lock().stopping {
        std::thread::sleep(Duration::from_millis(200));
    }
    true
}

fn worker() {
    crate::core::thread::be_background(Some("airpods"));
    loop {
        let (mac, name, tried) = {
            let mut s = lock();
            if s.stopping {
                break;
            }
            if s.want_mac != s.have_mac {
                s.have_mac = s.want_mac.clone();
                s.failures = 0;
            }
            (s.want_mac.clone(), s.want_name.clone(), s.failures)
        };
        if fake_session() {
            break;
        }
        if !mac.is_empty() && tried < CONNECT_ATTEMPTS {
            if let Some(fd) = aap_connect(&mac) {
                {
                    let mut s = lock();
                    s.failures = 0;
                    let model = model_from_name(&name);
                    // Until the metadata says otherwise: two modes, no adaptive.
                    s.state = State {
                        model,
                        name: default_name(model).into(),
                        has_noise_control: matches!(model, Model::Pro | Model::Max),
                        serial: s.state.serial.wrapping_add(1),
                        ..State::default()
                    };
                }
                // The headphones answer the handshake before they listen.
                let ok = send_all(fd, &AAP_HANDSHAKE) && {
                    std::thread::sleep(Duration::from_millis(300));
                    send_all(fd, &AAP_REQUEST_NOTIFICATIONS)
                };
                if ok {
                    run_session(fd, &mac);
                } else {
                    unsafe { libc::close(fd) };
                }
                clear_state();
            } else {
                let mut s = lock();
                s.failures += 1;
                if s.failures == CONNECT_ATTEMPTS {
                    // Said once; not a socket every four seconds for ever.
                    crate::log_info!("airpods: {mac} does not answer on AAP, not an Apple device");
                }
            }
        }
        let s = lock();
        if !s.stopping && s.want_mac == s.have_mac {
            let _ = WAKE.wait_timeout(s.0, Duration::from_millis(RETRY_MS));
        }
    }
}

/// Starts the worker; it idles until there is a device.
pub fn init() {
    {
        let mut s = lock();
        if s.running {
            return;
        }
        s.running = true;
    }
    match std::thread::Builder::new().name("airpods".into()).spawn(worker) {
        Ok(h) => *WORKER.lock().unwrap() = Some(h),
        Err(_) => {
            crate::log_err!("airpods: could not start the thread");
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
        s.want_mac.clear();
        WAKE.notify_all();
    }
    if let Some(h) = WORKER.lock().unwrap().take() {
        let _ = h.join();
    }
    let mut s = lock();
    s.running = false;
    s.stopping = false;
}

/// The connected audio device (None for none); the name only guesses the
/// family for a pair that never sends its model number.
pub fn set_device(mac: Option<&str>, name: &str) {
    let mut s = lock();
    let wanted = mac.unwrap_or("");
    if wanted != s.want_mac {
        s.want_mac = wanted.to_string();
        s.want_name = name.to_string();
        WAKE.notify_all();
    }
}

/// A copy of the state while the session is up.
pub fn get() -> Option<State> {
    let s = lock();
    s.state.connected.then(|| s.state.clone())
}

/// Queued for the session's thread; taken as done at once (the next report
/// wins over it).
pub fn set_noise(mode: Noise) {
    let mut s = lock();
    if s.state.connected && s.state.has_noise_control && mode != Noise::Unknown {
        s.pending_noise = mode;
        if s.state.noise != mode {
            s.state.noise = mode;
            s.state.serial = s.state.serial.wrapping_add(1);
        }
    }
}

/// At least two modes, as the headphones require; never echoed, so taken
/// as done.
pub fn set_noise_cycle(modes: u8) {
    let modes = modes & CYCLE_ALL;
    if modes.count_ones() < 2 {
        return;
    }
    let mut s = lock();
    if s.state.connected && s.state.has_press_hold {
        s.pending_cycle = Some(modes);
        if !s.state.cycle_known || s.state.noise_cycle != modes {
            s.state.noise_cycle = modes;
            s.state.cycle_known = true;
            s.state.serial = s.state.serial.wrapping_add(1);
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn packets() {
        lock().state.connected = true;
        let mut m = vec![0x04, 0x00, 0x04, 0x00, OPCODE_METADATA, 0x00, 0x01, 0xB2, 0x00, 0x08, 0x00];
        m.extend_from_slice(b"Sonix\0A2698\0Apple Inc.\0");
        assert!(feed_packet(&m));
        assert!(feed_packet(&[
            4, 0, 4, 0, 4, 0, 3, BATTERY_LEFT, 1, 85, 2, 1, BATTERY_RIGHT, 1, 127, 2, 1, BATTERY_CASE, 1, 60, 1, 1
        ]));
        assert!(feed_packet(&[4, 0, 4, 0, 9, 0, SETTING_NOISE, 3, 0, 0, 0]));
        let s = get().unwrap();
        assert_eq!((s.model, s.name.as_str(), s.has_adaptive), (Model::Pro, "AirPods Pro 2", true));
        assert_eq!((s.left.percent, s.right.known, s.charging_case.charge), (85, false, Charge::Charging));
        assert_eq!((s.noise, s.noise_cycle), (Noise::Transparency, CYCLE_ALL));
        assert!(!feed_packet(&[2, 0, 4, 0]));
        assert_eq!(parse_mac("AA:BB:CC:DD:EE:01"), Some([1, 0xEE, 0xDD, 0xCC, 0xBB, 0xAA]));
        assert_eq!(model_from_name("Mattia's AirPods Max"), Model::Max);
        clear_state();
    }
}
