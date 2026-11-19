//! `src/system/bluetooth/bluetooth.c`: the stack's bring-up and tear-down
//! (UART firmware, bluetoothd, bluealsa), the device lists, pairing and
//! connecting, the codec choice and the receiving side -- all on one worker
//! thread that owns the D-Bus connection, fed by a small job queue.

use super::btstack::{self, StreamInfo, Track};
use super::{airpods, btlog, btreceiver, btvolume};
use crate::audio::player;
use crate::core::config;
use std::collections::VecDeque;
use std::ffi::CString;
use std::io::Write;
use std::path::Path;
use std::sync::atomic::{AtomicBool, Ordering::Relaxed};
use std::sync::{Condvar, LazyLock, Mutex, MutexGuard, OnceLock};
use std::time::Duration;

const BT_TRANSPORT_BIN: &str = "/usr/bin/brcm_patchram_plus";
const BT_TRANSPORT_TTY: &str = "/dev/ttyS0";
const BT_FIRMWARE_DIR: &str = "/lib/firmware/bt_bcm";
const BT_FIRMWARE_AW: &str = "BCM4343A1_001.002.009.0122.0538.hcd"; // chipvendor 0x81
const BT_FIRMWARE_AP: &str = "BCM4343A1_001.002.009.1010.1030.hcd";
const BT_CHIPVENDOR: &str = "/sys/devices/platform/md_ingenic,mmc.0/mmc_host/mmc0/mmc0:0001/mmc0:0001:2/chipvendor";
const BT_RFKILL: &str = "/sys/class/rfkill/rfkill0/state";
const BLUETOOTHD_BIN: &str = "/usr/libexec/bluetooth/bluetoothd";
const BLUEALSA_BIN: &str = "/usr/bin/bluealsa";
const DBUS_DAEMON_BIN: &str = "/usr/bin/dbus-daemon";
const DBUS_SYSTEM_CONF: &str = "/usr/share/dbus-1/system.conf";
const DBUS_UUIDGEN_BIN: &str = "/usr/bin/dbus-uuidgen";
const DBUS_MACHINE_ID: &str = "/var/lib/dbus/machine-id";
/// The device's Bluetooth identity: change it and every paired headphone
/// holds a link key for a device it has never met.
const BT_MAC_FILE: &str = "/usr/data/bt_macaddr.txt";
/// What the address is derived from when that file is not there.
const BT_WIFI_MAC_FILE: &str = "/sys/class/net/wlan0/address";
const BT_ALSA_CONF: &str = "/usr/data/alsa.conf";

/// The paired-list poll: a backstop, bluez signals every change.
const BT_POLL_MS: u32 = 15000;
const BT_POLL_STANDBY_MS: u32 = 120000;
const BT_IDLE_WAIT_MS: u32 = 300000;
const WAIT_TRANSPORT_MS: u32 = 12000;
const WAIT_BLUETOOTHD_MS: u64 = 8000;
const WAIT_BLUEALSA_MS: u64 = 6000;
const WAIT_STOCK_BRINGUP_MS: u32 = 20000;
const WAIT_WIFI_MAC_MS: u32 = 3000;
const STOP_GRACE_MS: u32 = 1500;
const COMM_MAX: usize = 15;

pub const MAX_DEVICES: usize = 24;
pub const NAME_MAX: usize = 64;
pub const MAX_CODECS: usize = 12;
pub const CODEC_MAX: usize = 24;
const JOB_QUEUE_LEN: usize = 12;
const RENAMES_MAX: usize = 4;
/// The sink going is believed only when bluez agrees, or after this long.
const A2DP_GRACE_MS: u32 = 3000;
const SCAN_SECONDS: u32 = 10;
const LAST_DEVICE_KEY: &str = "bt_last_device";
const A2DP_CONFIRM_MS: u32 = 6000;
const SELF_RECONNECT_GRACE_MS: u32 = 8000;
const CONNECT_TIMEOUT_MS: u64 = 25000;
const PAIR_TIMEOUT_MS: u64 = 40000;
const REFUSED_SETTLE_MS: u32 = 2000;
const PAIR_LATE_MS: u32 = 2000;
const COD_MAJOR_AUDIO: u32 = 0x04;

#[derive(Clone, Copy, Debug, PartialEq, Eq, Default)]
pub enum State {
    #[default]
    Off,
    /// Powered, nothing connected.
    On,
    Connected,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Default)]
pub enum Op {
    #[default]
    Idle,
    Busy,
    Ok,
    Failed,
}

#[derive(Clone, Debug, Default, PartialEq)]
pub struct Device {
    pub mac: String,
    pub name: String,
    pub paired: bool,
    pub connected: bool,
    pub trusted: bool,
    /// Scan results only, 0 when unknown.
    pub rssi: i32,
}

pub type Stream = StreamInfo;

/// What is not ported yet (power, sonixlink).
#[derive(Clone, Copy, Default)]
pub struct Hooks {
    /// power_screen_is_on.
    pub screen_on: Option<fn() -> bool>,
    /// sonixlink_bt_is_peer: a phone that is the remote control, not a sink.
    pub sonixlink_is_peer: Option<fn(&str) -> bool>,
}

static HOOKS: Mutex<Hooks> = Mutex::new(Hooks { screen_on: None, sonixlink_is_peer: None });

pub fn set_hooks(h: Hooks) {
    *HOOKS.lock().unwrap_or_else(|e| e.into_inner()) = h;
}

/// Only power's screen question, leaving the SonixLink hook as it is.
pub fn set_screen_on_query(f: fn() -> bool) {
    HOOKS.lock().unwrap_or_else(|e| e.into_inner()).screen_on = Some(f);
}

/// Only the SonixLink hook, leaving screen_on as it is.
pub fn set_sonixlink_is_peer(f: fn(&str) -> bool) {
    HOOKS.lock().unwrap_or_else(|e| e.into_inner()).sonixlink_is_peer = Some(f);
}

fn screen_on() -> bool {
    HOOKS.lock().unwrap_or_else(|e| e.into_inner()).screen_on.is_none_or(|f| f())
}

fn is_sonixlink_peer(mac: &str) -> bool {
    HOOKS.lock().unwrap_or_else(|e| e.into_inner()).sonixlink_is_peer.is_some_and(|f| f(mac))
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum JobKind {
    /// arg: 1 on, 0 park off, -1 deliberate off.
    Power,
    Scan,
    ScanStop,
    Refresh,
    Pair,
    Connect,
    Disconnect,
    Forget,
    Codecs,
    LdacQuality,
    ReceiverProfile,
    Discoverable,
    SetName,
    SetAlias,
    SetCodec,
    Volume,
    RxInfo,
    RxCodec,
    Media,
}

#[derive(Clone, Debug)]
struct Job {
    kind: JobKind,
    mac: String,
    text: String,
    arg: i32,
}

impl Job {
    fn new(kind: JobKind) -> Self {
        Job { kind, mac: String::new(), text: String::new(), arg: 0 }
    }
    fn arg(kind: JobKind, arg: i32) -> Self {
        Job { arg, ..Job::new(kind) }
    }
    fn text(kind: JobKind, text: &str) -> Self {
        Job { text: truncate(text, CODEC_MAX - 1), ..Job::new(kind) }
    }
}

#[derive(Clone, Default)]
struct Rename {
    pending: bool,
    mac: String,
    /// Empty: back to the name the device announces.
    name: String,
}

struct Shared {
    queue: VecDeque<Job>,
    enabled: bool,
    busy: bool,
    scanning: bool,
    discoverable: bool,
    seen_count: usize,
    hidden_count: usize,
    state: State,
    serial: u32,
    paired: Vec<Device>,
    found: Vec<Device>,
    op: Op,
    op_name: String,
    local_name: String,
    renames: [Rename; RENAMES_MAX],
    volume_sync: bool,
    /// A bluealsa PCM exists: the only truthful source.
    a2dp_connected: bool,
    output_generation: u32,
    receiver_profile: bool,
    a2dp_mac: String,
    sink_rate: u32,
    a2dp_streams: String,
    a2dp_streams_at: u32,
    a2dp_streams_wanted: bool,
    codecs: Vec<String>,
    codec_selected: String,
    pending_volume: i32,
    rx_stream: Stream,
    rx_serial: u32,
}

static S: LazyLock<Mutex<Shared>> = LazyLock::new(|| {
    Mutex::new(Shared {
        queue: VecDeque::new(),
        enabled: false,
        busy: false,
        scanning: false,
        discoverable: false,
        seen_count: 0,
        hidden_count: 0,
        state: State::Off,
        serial: 0,
        paired: Vec::new(),
        found: Vec::new(),
        op: Op::Idle,
        op_name: String::new(),
        local_name: "HiBy Music".into(),
        renames: Default::default(),
        volume_sync: false,
        a2dp_connected: false,
        output_generation: 0,
        receiver_profile: false,
        a2dp_mac: String::new(),
        sink_rate: 0,
        a2dp_streams: String::new(),
        a2dp_streams_at: 0,
        a2dp_streams_wanted: false,
        codecs: Vec::new(),
        codec_selected: String::new(),
        pending_volume: -1,
        rx_stream: Stream::default(),
        rx_serial: 0,
    })
});
static WAKE: Condvar = Condvar::new();
static WORKER_RUNNING: AtomicBool = AtomicBool::new(false);

fn st() -> MutexGuard<'static, Shared> {
    S.lock().unwrap_or_else(|e| e.into_inner())
}

/// State only the worker touches.
#[derive(Default)]
struct WorkerOnly {
    /// The device the automatic codec choice was made for.
    codec_auto_done: String,
    a2dp_missing_since: u32,
    /// The next sink is a new daemon's.
    bluealsa_restarted: bool,
}

static W: Mutex<WorkerOnly> =
    Mutex::new(WorkerOnly { codec_auto_done: String::new(), a2dp_missing_since: 0, bluealsa_restarted: false });

fn w() -> MutexGuard<'static, WorkerOnly> {
    W.lock().unwrap_or_else(|e| e.into_inner())
}

/// What this bluealsa can encode (source) and decode (sink).
static LOCAL_CODECS: Mutex<(Vec<String>, Vec<String>)> = Mutex::new((Vec::new(), Vec::new()));

// ---------------------------------------------------------------------------
// small helpers
// ---------------------------------------------------------------------------

fn truncate(s: &str, max: usize) -> String {
    let mut end = s.len().min(max);
    while !s.is_char_boundary(end) {
        end -= 1;
    }
    s[..end].to_string()
}

fn slurp(path: &str) -> Option<String> {
    let b = std::fs::read(path).ok()?;
    (!b.is_empty()).then(|| String::from_utf8_lossy(&b).into_owned())
}

fn first_line(s: &str) -> &str {
    s.split(['\r', '\n']).next().unwrap_or("")
}

fn write_file(path: &str, text: &str) -> bool {
    std::fs::OpenOptions::new().write(true).open(path).and_then(|mut f| f.write_all(text.as_bytes())).is_ok()
}

fn sleep_ms(ms: u32) {
    std::thread::sleep(Duration::from_millis(ms as u64));
}

fn now_ms() -> u32 {
    static START: OnceLock<std::time::Instant> = OnceLock::new();
    START.get_or_init(std::time::Instant::now).elapsed().as_millis() as u32
}

fn eq_ci(a: &str, b: &str) -> bool {
    a.eq_ignore_ascii_case(b)
}

// ---------------------------------------------------------------------------
// processes
// ---------------------------------------------------------------------------

/// An exited, uncollected process keeps its /proc entry while owning nothing.
fn process_is_zombie(pid: &str) -> bool {
    let Some(line) = slurp(&format!("/proc/{pid}/stat")) else { return false };
    // The name is in brackets and may contain one: the last bracket.
    let Some(close) = line.rfind(')') else { return false };
    line[close + 1..].trim_start_matches(' ').starts_with('Z')
}

/// /proc/<pid>/comm holds fifteen characters: brcm_patchram_plus arrives cut.
fn comm_matches(comm: &str, name: &str) -> bool {
    comm == &name[..name.len().min(COMM_MAX)]
}

fn pids_of(name: &str) -> Vec<i32> {
    let Ok(dir) = std::fs::read_dir("/proc") else { return Vec::new() };
    let mut out = Vec::new();
    for e in dir.flatten() {
        let file = e.file_name();
        let Some(pid) = file.to_str() else { continue };
        if !pid.starts_with(|c: char| c.is_ascii_digit()) {
            continue;
        }
        let comm = slurp(&format!("/proc/{pid}/comm")).unwrap_or_default();
        if !comm_matches(first_line(&comm), name) || process_is_zombie(pid) {
            continue;
        }
        if let Ok(n) = pid.parse() {
            out.push(n);
        }
    }
    out
}

fn process_running(name: &str) -> bool {
    !pids_of(name).is_empty()
}

/// Resident KB of the processes with this name, for the log line.
fn process_rss_kb(name: &str) -> i64 {
    let page_kb = (unsafe { libc::sysconf(libc::_SC_PAGESIZE) } / 1024) as i64;
    pids_of(name)
        .iter()
        .filter_map(|pid| slurp(&format!("/proc/{pid}/statm")))
        .filter_map(|s| s.split_whitespace().nth(1).and_then(|r| r.parse::<i64>().ok()))
        .map(|pages| pages * page_kb)
        .sum()
}

fn signal_all(name: &str, sig: i32) {
    for pid in pids_of(name) {
        if pid > 1 {
            unsafe { libc::kill(pid, sig) };
        }
    }
}

/// SIGTERM, wait, SIGKILL, wait: whether the name is gone, checked. By name:
/// bluetoothd re-execs itself and dbus can activate it.
fn stop_process(name: &str) -> bool {
    if !process_running(name) {
        return true;
    }
    signal_all(name, libc::SIGTERM);
    let mut waited = 0;
    while waited < STOP_GRACE_MS && process_running(name) {
        sleep_ms(50);
        waited += 50;
    }
    if !process_running(name) {
        return true;
    }
    crate::log_err!("bluetooth: {name} ignored SIGTERM, killing it");
    signal_all(name, libc::SIGKILL);
    // Not instant: a process blocked on the UART dies when that call returns.
    let mut waited = 0;
    while waited < 2000 && process_running(name) {
        sleep_ms(50);
        waited += 50;
    }
    !process_running(name)
}

/// Starts a daemon and lets go of it (double fork: init adopts it). Its
/// stdout and stderr go to the player's log.
fn spawn_daemon(path: &str, argv: &[&str]) -> bool {
    let Ok(cpath) = CString::new(path) else { return false };
    let cargs: Vec<CString> = argv.iter().filter_map(|a| CString::new(*a).ok()).collect();
    let mut ptrs: Vec<*const libc::c_char> = cargs.iter().map(|c| c.as_ptr()).collect();
    ptrs.push(std::ptr::null());
    let pid = unsafe { libc::fork() };
    if pid < 0 {
        crate::log_err!("bluetooth: fork for {path} failed: {}", std::io::Error::last_os_error());
        return false;
    }
    if pid == 0 {
        unsafe {
            if libc::fork() != 0 {
                libc::_exit(0);
            }
            libc::setsid();
            let devnull = libc::open(c"/dev/null".as_ptr(), libc::O_RDONLY);
            if devnull >= 0 {
                libc::dup2(devnull, 0);
                libc::close(devnull);
            }
            crate::core::logging::child_stdio();
            libc::execv(cpath.as_ptr(), ptrs.as_ptr());
            libc::_exit(127);
        }
    }
    let mut status = 0;
    while unsafe { libc::waitpid(pid, &mut status, 0) } < 0
        && std::io::Error::last_os_error().raw_os_error() == Some(libc::EINTR)
    {}
    true
}

/// bluez reads SIGUSR2 as "every debug line on", for good.
pub fn daemon_debug_on() {
    signal_all("bluetoothd", libc::SIGUSR2);
}

/// A helper run and waited for, only ever with this file's own arguments.
fn run_and_wait(path: &str, args: &[&str], timeout_ms: u32) -> i32 {
    let Ok(mut child) = std::process::Command::new(path).args(args).stdin(std::process::Stdio::null()).spawn()
    else {
        return -1;
    };
    let mut waited = 0;
    loop {
        match child.try_wait() {
            Ok(Some(s)) => return s.code().unwrap_or(-1),
            Ok(None) => {}
            Err(_) => return -1,
        }
        if waited >= timeout_ms {
            let _ = child.kill();
            let _ = child.wait();
            return -1;
        }
        sleep_ms(25);
        waited += 25;
    }
}

// ---------------------------------------------------------------------------
// the HCI transport, without hciconfig: two ioctls on an HCI socket
// ---------------------------------------------------------------------------

const AF_BLUETOOTH: i32 = 31;
const BTPROTO_HCI: i32 = 1;
// _IOW('H', 201/202, int); MIPS has its own _IOC layout.
#[cfg(any(target_arch = "mips", target_arch = "mips64"))]
const HCIDEVUP: u32 = 0x8004_48C9;
#[cfg(any(target_arch = "mips", target_arch = "mips64"))]
const HCIDEVDOWN: u32 = 0x8004_48CA;
#[cfg(not(any(target_arch = "mips", target_arch = "mips64")))]
const HCIDEVUP: u32 = 0x4004_48C9;
#[cfg(not(any(target_arch = "mips", target_arch = "mips64")))]
const HCIDEVDOWN: u32 = 0x4004_48CA;

fn hci_ioctl(request: u32) -> Result<(), i32> {
    let fd = unsafe { libc::socket(AF_BLUETOOTH, libc::SOCK_RAW | libc::SOCK_CLOEXEC, BTPROTO_HCI) };
    if fd < 0 {
        return Err(std::io::Error::last_os_error().raw_os_error().unwrap_or(0));
    }
    let rc = unsafe { libc::ioctl(fd, request as _, 0 as libc::c_int) };
    let err = std::io::Error::last_os_error().raw_os_error().unwrap_or(0);
    unsafe { libc::close(fd) };
    if rc == 0 {
        Ok(())
    } else {
        Err(err)
    }
}

/// hci0 up, or already up (EALREADY).
fn hci_up() -> bool {
    match hci_ioctl(HCIDEVUP) {
        Ok(()) => true,
        Err(e) => e == libc::EALREADY,
    }
}

fn hci_down() {
    let _ = hci_ioctl(HCIDEVDOWN);
}

// ---------------------------------------------------------------------------
// bringing the stack up
// ---------------------------------------------------------------------------

/// bluez puts the headphones' media keys on an input device it makes through
/// /dev/uinput, which this rootfs does not have.
fn ensure_uinput() {
    if Path::new("/dev/uinput").exists() {
        return;
    }
    run_and_wait("/sbin/modprobe", &["uinput"], 4000);
    if Path::new("/dev/uinput").exists() {
        crate::log_err!("bluetooth: /dev/uinput arrived with the module");
        return;
    }
    // Built in: only the node is missing. Misc devices are major 10.
    let minor = slurp("/proc/misc").and_then(|misc| {
        misc.lines().find_map(|l| {
            let mut it = l.split_whitespace();
            let n: u32 = it.next()?.parse().ok()?;
            (it.next()? == "uinput").then_some(n)
        })
    });
    let Some(minor) = minor else {
        crate::log_err!("bluetooth: no uinput in /proc/misc -- the headphone buttons cannot arrive");
        return;
    };
    let rc = unsafe { libc::mknod(c"/dev/uinput".as_ptr(), libc::S_IFCHR | 0o600, libc::makedev(10, minor)) };
    if rc != 0 {
        crate::log_err!("bluetooth: /dev/uinput (10,{minor}) not created: {}", std::io::Error::last_os_error());
        return;
    }
    crate::log_err!("bluetooth: /dev/uinput created (10,{minor})");
}

fn ensure_dbus() {
    if process_running("dbus-daemon") {
        return;
    }
    // A stale pid file stops dbus-daemon from starting, and it is stale now.
    let _ = std::fs::remove_file("/var/run/messagebus.pid");
    {
        use std::os::unix::fs::DirBuilderExt;
        let _ = std::fs::DirBuilder::new().mode(0o755).create("/var/lib/dbus");
    }
    if slurp(DBUS_MACHINE_ID).is_none() {
        // Written once and kept.
        run_and_wait(DBUS_UUIDGEN_BIN, &[&format!("--ensure={DBUS_MACHINE_ID}")], 4000);
    }
    spawn_daemon(DBUS_DAEMON_BIN, &["dbus-daemon", &format!("--config-file={DBUS_SYSTEM_CONF}")]);
    let mut waited = 0;
    while waited < 3000 && !process_running("dbus-daemon") {
        sleep_ms(50);
        waited += 50;
    }
    crate::log_err!(
        "bluetooth: dbus-daemon {}",
        if process_running("dbus-daemon") { "started" } else { "did NOT start" }
    );
}

/// The firmware's own bring-up, if still in flight, is waited for, not raced:
/// two brcm_patchram_plus on one UART is not recoverable.
fn wait_out_stock_bringup() {
    if !process_running("brcm_patchram_plus") && !process_running("bt_init") {
        return;
    }
    crate::log_err!("bluetooth: the stock bring-up is running; waiting for it instead of doubling it");
    let mut waited = 0;
    while waited < WAIT_STOCK_BRINGUP_MS {
        if hci_up() {
            return;
        }
        sleep_ms(200);
        waited += 200;
    }
}

/// 0x81 is the AW-NB372SM; anything else, and no node, take the AP6212 blob.
fn firmware_name() -> String {
    let blob = match slurp(BT_CHIPVENDOR) {
        Some(v) if !v.starts_with("0x81") => BT_FIRMWARE_AP,
        _ => BT_FIRMWARE_AW,
    };
    format!("{BT_FIRMWARE_DIR}/{blob}")
}

/// AA:BB:CC:DD:EE:FF and nothing else.
fn address_is_shaped(text: &str) -> bool {
    text.len() == 17
        && text.bytes().enumerate().all(|(i, c)| if i % 3 == 2 { c == b':' } else { c.is_ascii_hexdigit() })
}

fn format_address(b: &[u8; 6]) -> String {
    format!("{:02X}:{:02X}:{:02X}:{:02X}:{:02X}:{:02X}", b[0], b[1], b[2], b[3], b[4], b[5])
}

fn parse_address(text: &str) -> Option<[u8; 6]> {
    let mut out = [0u8; 6];
    let mut parts = text.split(':');
    for b in &mut out {
        let p = parts.next()?;
        if p.is_empty() || p.len() > 2 {
            return None;
        }
        *b = u8::from_str_radix(p, 16).ok()?;
    }
    Some(out)
}

/// The Wi-Fi radio's address with the last byte moved on and the
/// locally-administered bit set: the same after every factory reset.
fn address_from_wifi_text(raw: &str) -> Option<String> {
    let mut b = parse_address(first_line(raw))?;
    b[0] = (b[0] | 0x02) & 0xFE;
    b[5] = b[5].wrapping_add(1);
    Some(format_address(&b))
}

fn address_from_wifi() -> Option<String> {
    let mut waited = 0;
    let raw = loop {
        if let Some(r) = slurp(BT_WIFI_MAC_FILE) {
            break r;
        }
        if waited >= WAIT_WIFI_MAC_MS {
            crate::log_err!("bluetooth: no {BT_WIFI_MAC_FILE} after {WAIT_WIFI_MAC_MS} ms");
            return None;
        }
        sleep_ms(200);
        waited += 200;
    };
    address_from_wifi_text(&raw)
}

fn address_from_random() -> Option<String> {
    use std::io::Read;
    let mut b = [0u8; 6];
    std::fs::File::open("/dev/urandom").and_then(|mut f| f.read_exact(&mut b)).ok()?;
    b[0] = (b[0] | 0x02) & 0xFE;
    Some(format_address(&b))
}

/// The address for brcm_patchram_plus, made and written down when there is
/// none: one that changes is worse than one that was invented.
fn device_address() -> Option<String> {
    match slurp(BT_MAC_FILE) {
        Some(stored) => {
            let line = first_line(&stored);
            if address_is_shaped(line) {
                return Some(line.to_string());
            }
            crate::log_err!("bluetooth: the address in {BT_MAC_FILE} is not an address; making one");
        }
        None => crate::log_err!("bluetooth: {BT_MAC_FILE} is not there; making an address for this device"),
    }
    let out = address_from_wifi().or_else(address_from_random)?;
    let file = {
        use std::os::unix::fs::OpenOptionsExt;
        std::fs::OpenOptions::new().write(true).create(true).truncate(true).mode(0o644).open(BT_MAC_FILE)
    };
    match file {
        Err(_) => {
            crate::log_err!("bluetooth: {BT_MAC_FILE} could not be written; {out} will not survive a reboot");
        }
        Ok(mut f) => {
            let written = f.write_all(format!("{out}\n").as_bytes()).is_ok();
            crate::log_err!(
                "bluetooth: this device is {out}{}",
                if written { ", written down" } else { " but it was not written down" }
            );
        }
    }
    Some(out)
}

fn ensure_transport() -> bool {
    if hci_up() {
        return true;
    }
    write_file(BT_RFKILL, "1");
    wait_out_stock_bringup();
    if hci_up() {
        return true;
    }
    let Some(address) = device_address() else {
        crate::log_err!("bluetooth: no address for this device; the firmware cannot be loaded");
        return false;
    };
    let firmware = firmware_name();
    crate::log_err!("bluetooth: loading {firmware} over {BT_TRANSPORT_TTY}");
    let argv = [
        "brcm_patchram_plus",
        "--enable_hci",
        "--baudrate",
        "3000000",
        "--no2bytes",
        "--patchram",
        &firmware,
        BT_TRANSPORT_TTY,
        "--tosleep=50000",
        "--use_baudrate_for_download",
        "--enable_lpm",
        "--bd_addr",
        &address,
    ];
    if !spawn_daemon(BT_TRANSPORT_BIN, &argv) {
        return false;
    }
    let began = now_ms();
    let mut waited = 0;
    while waited < WAIT_TRANSPORT_MS {
        if hci_up() {
            crate::log_err!("bluetooth: hci0 up after {} ms", now_ms().wrapping_sub(began));
            return true;
        }
        sleep_ms(100);
        waited += 100;
    }
    crate::log_err!("bluetooth: hci0 did not arrive in {WAIT_TRANSPORT_MS} ms");
    false
}

fn ensure_bluetoothd() -> bool {
    // bluez keeps one default agent: the firmware's has to go first.
    if process_running("bt-agent") {
        crate::log_err!("bluetooth: stopping bt-agent; the player is the agent now");
        stop_process("bt-agent");
    }
    if !process_running("bluetoothd") {
        // -d only with the Bluetooth log on.
        let mut argv = vec!["bluetoothd", "-E", "-C"];
        if btlog::enabled() {
            argv.push("-d");
        }
        spawn_daemon(BLUETOOTHD_BIN, &argv);
    }
    if !btstack::wait_service("org.bluez", WAIT_BLUETOOTHD_MS) {
        crate::log_err!("bluetooth: bluetoothd did not claim org.bluez");
        return false;
    }
    // The name on the bus is not yet a controller bluez can drive.
    if !btstack::wait_adapter(WAIT_BLUETOOTHD_MS) {
        crate::log_err!("bluetooth: org.bluez is there but hci0 has no Adapter1");
        return false;
    }
    true
}

/// bluealsa's own help text, once: the two daemons that can be on the
/// firmware do not take the same options, and an unknown one is an exit.
fn bluealsa_help() -> &'static str {
    static HELP: OnceLock<String> = OnceLock::new();
    HELP.get_or_init(|| {
        let Ok(out) = std::process::Command::new(BLUEALSA_BIN)
            .arg("-h")
            .stdin(std::process::Stdio::null())
            .output()
        else {
            return String::new();
        };
        let mut text = String::from_utf8_lossy(&out.stdout).into_owned();
        text.push_str(&String::from_utf8_lossy(&out.stderr));
        truncate(&text, 8191)
    })
}

fn bluealsa_knows_option(option: &str) -> bool {
    let help = bluealsa_help();
    !help.is_empty() && help.contains(option)
}

/// "  a2dp-source:\tSBC, AAC, aptX" -> the names.
fn parse_codec_line(line: &str) -> Vec<String> {
    let Some((_, list)) = line.split_once(':') else { return Vec::new() };
    list.split(',')
        .filter_map(|piece| {
            let name: String = piece
                .trim_start_matches([' ', '\t'])
                .chars()
                .take_while(|c| *c != ' ' && *c != '\t')
                .collect();
            (!name.is_empty()).then(|| truncate(&name, CODEC_MAX - 1))
        })
        .take(MAX_CODECS)
        .collect()
}

/// The "Available BT audio codecs:" section, matched by its shape.
fn parse_local_codecs(help: &str) -> Option<(Vec<String>, Vec<String>)> {
    let at = help.find("Available BT audio codecs:")?;
    let (mut source, mut sink) = (Vec::new(), Vec::new());
    for line in help[at..].lines().skip(1) {
        let trimmed = line.trim_start_matches([' ', '\t']);
        if trimmed.is_empty() {
            break; // the blank line that ends the section
        }
        if trimmed.starts_with("a2dp-source") {
            source = parse_codec_line(trimmed);
        } else if trimmed.starts_with("a2dp-sink") {
            sink = parse_codec_line(trimmed);
        }
    }
    Some((source, sink))
}

fn read_local_codecs() {
    let help = bluealsa_help();
    if help.is_empty() {
        crate::log_err!("bluetooth: bluealsa did not answer -h; its codecs are unknown");
        return;
    }
    let Some((source, sink)) = parse_local_codecs(help) else {
        crate::log_err!("bluetooth: this bluealsa does not list its codecs");
        return;
    };
    for (verb, list) in [("send", &source), ("receive", &sink)] {
        let line = if list.is_empty() { "nothing".to_string() } else { list.join(", ") };
        crate::log_err!("bluetooth: can {verb} {line}");
    }
    *LOCAL_CODECS.lock().unwrap_or_else(|e| e.into_inner()) = (source, sink);
}

/// Being compiled in is not being offered: every listed codec is asked for
/// by name with -c, minus SBC and AAC (always on), each name once.
fn codecs_to_ask_for(source: &[String], sink: &[String]) -> Vec<String> {
    let mut out: Vec<String> = Vec::new();
    for name in source.iter().chain(sink) {
        if out.len() >= MAX_CODECS {
            break;
        }
        if eq_ci(name, "SBC") || eq_ci(name, "AAC") || out.iter().any(|o| eq_ci(o, name)) {
            continue;
        }
        out.push(name.clone());
    }
    out
}

fn receiver_profile_wanted() -> bool {
    st().receiver_profile
}

/// Whether the running bluealsa carries the A2DP sink, from its command line.
fn bluealsa_has_sink() -> bool {
    pids_of("bluealsa").iter().any(|pid| {
        std::fs::read(format!("/proc/{pid}/cmdline"))
            .map(|args| args.split(|b| *b == 0).any(|a| a == b"a2dp-sink"))
            .unwrap_or(false)
    })
}

fn ensure_bluealsa() -> bool {
    // Before the daemon: the -c arguments are built out of the help text.
    static CODECS_READ: AtomicBool = AtomicBool::new(false);
    if !CODECS_READ.swap(true, Relaxed) {
        read_local_codecs();
    }

    // A daemon left from before may carry the other set of profiles.
    let want_sink = receiver_profile_wanted();
    if process_running("bluealsa") && bluealsa_has_sink() != want_sink {
        crate::log_err!(
            "bluetooth: bluealsa is running {} the A2DP sink; starting it again",
            if want_sink { "without" } else { "with" }
        );
        stop_process("bluealsa");
        sleep_ms(300);
    }

    if !process_running("bluealsa") {
        // --keep-alive: off by default, because a reused transport sends no
        // AVDTP START at a track change and the headphones drop every packet.
        let keep_alive = config::main().get_int("bluetooth", "keep_alive_secs", 0).max(0);
        let keepalive = format!("--keep-alive={keep_alive}");
        // The encoder threads on SCHED_FIFO, when this bluealsa knows how.
        let wanted = config::main().get_int("bluetooth", "io_rt_priority", 12);
        let rt = wanted > 0 && bluealsa_knows_option("--io-rt-priority");
        let rtprio = format!("--io-rt-priority={wanted}");
        if rt {
            crate::log_err!("bluetooth: encoder threads at SCHED_FIFO {wanted}");
        } else if wanted > 0 {
            crate::log_err!("bluetooth: this bluealsa has no --io-rt-priority; the encoder stays at normal priority");
        }
        // LDAC's bit rate: a daemon option, so changing it restarts the daemon.
        let quality = ldac_quality();
        let ldac = if quality == "abr" {
            bluealsa_knows_option("--ldac-abr").then(|| "--ldac-abr".to_string())
        } else {
            bluealsa_knows_option("--ldac-quality").then(|| format!("--ldac-quality={quality}"))
        };
        if let Some(l) = &ldac {
            crate::log_err!("bluetooth: LDAC {l}");
        }
        let codecs = {
            let lc = LOCAL_CODECS.lock().unwrap_or_else(|e| e.into_inner());
            codecs_to_ask_for(&lc.0, &lc.1)
        };

        let mut argv: Vec<&str> = vec!["bluealsa", "-p", "a2dp-source"];
        if want_sink {
            argv.extend(["-p", "a2dp-sink"]);
        }
        crate::log_err!("bluetooth: bluealsa with the A2DP source{}", if want_sink { " and sink" } else { " only" });
        argv.push("--a2dp-volume");
        argv.push(&keepalive);
        if rt {
            argv.push(&rtprio);
        }
        if let Some(l) = &ldac {
            argv.push(l);
        }
        for c in &codecs {
            argv.push("-c");
            argv.push(c);
        }
        // With the Bluetooth log on, its complaints go to syslog, in order with bluez's.
        if btlog::enabled() && bluealsa_knows_option("--syslog") {
            argv.push("--syslog");
        }
        if !codecs.is_empty() {
            crate::log_err!("bluetooth: offering {} on top of SBC and AAC", codecs.join(", "));
        }
        crate::log_err!("bluetooth: the A2DP transport stays up {keep_alive} s after the last client");
        spawn_daemon(BLUEALSA_BIN, &argv);
    }
    if !btstack::wait_service("org.bluealsa", WAIT_BLUEALSA_MS) {
        crate::log_err!("bluetooth: bluealsa did not claim org.bluealsa");
        return false;
    }
    // Which daemon answered: stock 4.1.1 and ours behave differently.
    if let Some(v) = btstack::bluealsa_version() {
        crate::log_err!("bluetooth: bluealsa v{v} on the bus");
    }
    true
}

fn read_local_name() {
    // What the user chose wins over the firmware's factory name.
    let chosen = config::main().get_or("wireless", "bt_name", "").to_string();
    if !chosen.is_empty() {
        st().local_name = chosen;
        return;
    }
    let file = format!("{}/bt_name", crate::core::respath::RESOURCE_DIR);
    if let Some(buf) = slurp(&file) {
        let name = truncate(first_line(&buf), NAME_MAX - 1);
        if !name.is_empty() {
            st().local_name = name;
        }
    }
}

/// The radio switch, a controller, or the loader that attaches one.
pub fn available() -> bool {
    Path::new("/sys/class/rfkill/rfkill0").exists()
        || Path::new("/sys/class/bluetooth").exists()
        || Path::new(BT_TRANSPORT_BIN).exists()
}

// ---------------------------------------------------------------------------
// jobs and state
// ---------------------------------------------------------------------------

fn set_op(op: Op, name: Option<&str>) {
    let mut s = st();
    s.op = op;
    if let Some(n) = name {
        s.op_name = n.to_string();
    }
}

fn read_sink_rate(mac: Option<&str>) {
    let rate = mac.filter(|m| !m.is_empty()).and_then(|m| btstack::stream_info(m, false)).map_or(0, |i| i.rate);
    st().sink_rate = rate;
}

/// The bluealsa PCM of the sink while there is one, the jack otherwise;
/// picked up at the next PCM open.
fn apply_output_routing() {
    let pcm = output_pcm();
    player::set_output_device(if pcm.is_empty() { None } else { Some(&pcm) });
}

/// bluez's "AA-BB-CC-DD-EE-FF" alias of anything that never told it a name.
fn name_is_just_address(name: &str, mac: &str) -> bool {
    if name.is_empty() {
        return true;
    }
    let strip = |s: &str| -> Vec<u8> {
        s.bytes().filter(|c| !matches!(c, b':' | b'-' | b' ')).map(|c| c | 0x20).collect()
    };
    strip(name) == strip(mac)
}

/// The template the patched bluealsa reads its LDAC/UAT settings from, kept
/// pointing at the connected sink as the stock player does.
fn rewrite_alsa_conf_text(before: &str, mac: &str) -> Option<String> {
    let mut after = String::new();
    for line in before.split('\n').filter(|l| !l.is_empty()) {
        let emit = if line.starts_with("pcm.") {
            format!("pcm.bluealsa:DEV={mac} {{")
        } else if let Some(i) = line.find("device ") {
            format!("{}{mac}", &line[..i + "device ".len()])
        } else {
            line.to_string()
        };
        after.push_str(&emit);
        after.push('\n');
        if after.len() >= 4096 {
            return None; // would not fit: leave the file as it was
        }
    }
    Some(after)
}

fn rewrite_alsa_conf(mac: &str) {
    let Some(before) = slurp(BT_ALSA_CONF) else { return };
    let before = truncate(&before, 4095);
    if let Some(after) = rewrite_alsa_conf_text(&before, mac) {
        let _ = std::fs::write(BT_ALSA_CONF, after);
    }
}

fn device_still_connected(mac: &str) -> bool {
    st().paired.iter().any(|d| d.connected && eq_ci(&d.mac, mac))
}

/// Takes the audio state from bluealsa's PCM objects and moves the sound.
/// An ACL link can be up with no audio profile on it.
fn refresh_audio_state() {
    let sink = btstack::audio_sink();
    if let Some(mac) = &sink {
        w().a2dp_missing_since = 0;
        let restarted = std::mem::take(&mut w().bluealsa_restarted);
        if restarted {
            // Before the player is told: it reopens at the rate this reads.
            read_sink_rate(Some(mac));
            st().output_generation += 1;
            crate::log_err!("bluetooth: the stream is back on the new bluealsa; the player opens it again");
        }
    } else {
        let (had_sink, last) = {
            let s = st();
            (s.a2dp_connected, s.a2dp_mac.clone())
        };
        if had_sink && !last.is_empty() && device_still_connected(&last) {
            let since = {
                let mut wo = w();
                if wo.a2dp_missing_since == 0 {
                    wo.a2dp_missing_since = now_ms() | 1;
                    crate::log_err!("bluetooth: the PCM on {last} went away but the link is still up; waiting");
                }
                wo.a2dp_missing_since
            };
            if now_ms().wrapping_sub(since) < A2DP_GRACE_MS {
                return;
            }
            crate::log_err!("bluetooth: the PCM on {last} has been gone for {A2DP_GRACE_MS} ms; back to the jack");
        }
        w().a2dp_missing_since = 0;
    }

    let changed = {
        let mut s = st();
        let connected = sink.is_some();
        let changed = connected != s.a2dp_connected || sink.as_ref().is_some_and(|m| !eq_ci(&s.a2dp_mac, m));
        s.a2dp_connected = connected;
        s.a2dp_mac = sink.clone().unwrap_or_default();
        if connected {
            s.state = State::Connected;
        }
        if changed {
            s.serial = s.serial.wrapping_add(1);
        }
        changed
    };
    if !changed {
        return;
    }
    match &sink {
        Some(mac) => {
            crate::log_err!("bluetooth: audio on {mac}");
            // First: the choice below can land on LDAC, which reads this file.
            rewrite_alsa_conf(mac);
            // While nothing plays yet: choosing rebuilds the transport.
            do_auto_codec(mac);
            if let Some(path) = btstack::audio_info(mac) {
                crate::log_err!("bluetooth: bluealsa is encoding {path}");
            }
            // The rate before the output is pointed there.
            read_sink_rate(Some(mac));
        }
        None => {
            crate::log_err!("bluetooth: audio back on the jack");
            w().codec_auto_done.clear();
            read_sink_rate(None);
        }
    }
    apply_output_routing();
    do_read_codecs();
}

/// Headphones bluez has no name for yet still get a row: the class of device
/// or the A2DP sink UUID says it is something to listen through.
fn anonymous_is_audio(d: &btstack::Device) -> bool {
    d.audio_sink || ((d.cod >> 8) & 0x1f) == COD_MAJOR_AUDIO
}

/// The two lists the interface shows, out of everything bluez knows.
fn split_devices(devices: &[btstack::Device]) -> (Vec<Device>, Vec<Device>, usize, bool) {
    let (mut paired, mut found, mut anonymous) = (Vec::new(), Vec::new(), Vec::new());
    let mut hidden = 0;
    let mut any_connected = false;
    for d in devices {
        let mut row = Device {
            mac: d.address.clone(),
            name: truncate(&d.name, NAME_MAX - 1),
            paired: d.paired,
            connected: d.connected,
            trusted: d.trusted,
            rssi: d.rssi,
        };
        if name_is_just_address(&row.name, &row.mac) {
            row.name.clear();
        }
        if row.paired {
            if row.name.is_empty() {
                row.name = row.mac.clone();
            }
            any_connected |= row.connected;
            if paired.len() < MAX_DEVICES {
                paired.push(row);
            }
        } else if !row.name.is_empty() {
            if found.len() < MAX_DEVICES {
                found.push(row);
            }
        } else if anonymous_is_audio(d) {
            row.name = row.mac.clone();
            if anonymous.len() < MAX_DEVICES {
                anonymous.push(row);
            }
        } else {
            hidden += 1;
        }
    }
    // After the named ones: a list that opens with hex reads as junk.
    for a in anonymous {
        if found.len() >= MAX_DEVICES {
            break;
        }
        found.push(a);
    }
    (paired, found, hidden, any_connected)
}

fn refresh_devices() {
    let devices = btstack::devices();
    let (mut paired, found, hidden, any_connected) = split_devices(&devices);
    {
        let mut s = st();
        // A rename bluez does not have yet is shown already.
        for r in s.renames.iter().filter(|r| r.pending && !r.name.is_empty()) {
            for p in paired.iter_mut().filter(|p| eq_ci(&p.mac, &r.mac)) {
                p.name = r.name.clone();
            }
        }
        s.paired = paired;
        s.found = found;
        s.seen_count = devices.len();
        s.hidden_count = hidden;
        if s.enabled && !s.a2dp_connected {
            s.state = if any_connected { State::Connected } else { State::On };
        }
        s.serial = s.serial.wrapping_add(1);
    }
    refresh_audio_state();
}

/// Hands bluez every rename waiting for it; the long steps call this between
/// their waits.
fn apply_renames() {
    let mut changed = false;
    for r in 0..RENAMES_MAX {
        let (pending, mac, name) = {
            let s = st();
            (s.renames[r].pending, s.renames[r].mac.clone(), s.renames[r].name.clone())
        };
        if !pending {
            continue;
        }
        crate::log_err!("bluetooth: renaming {mac} to '{name}'");
        if !btstack::set_device_alias(&mac, &name) {
            crate::log_err!("bluetooth: bluez did not take the new name of {mac}");
        }
        // Done with, whatever bluez answered -- unless typed again meanwhile.
        {
            let mut s = st();
            if eq_ci(&s.renames[r].mac, &mac) && s.renames[r].name == name {
                s.renames[r].pending = false;
            }
        }
        changed = true;
    }
    if changed {
        refresh_devices();
    }
}

fn do_scan() {
    if !btstack::discovery(true) {
        crate::log_err!("bluetooth: the search could not be started; bluez did not take the discovery");
        st().scanning = false;
        return;
    }
    for _ in 0..SCAN_SECONDS {
        sleep_ms(1000);
        let abandon = {
            let s = st();
            !s.enabled || !s.scanning
        };
        if abandon {
            break;
        }
        // Every second: the list grows in front of the user.
        refresh_devices();
        apply_renames();
    }
    btstack::discovery(false);
    st().scanning = false;
    refresh_devices();
    let s = st();
    crate::log_err!(
        "bluetooth: scan over, bluez holds {} devices, {} paired, {} in the list, {} nameless and dropped",
        s.seen_count,
        s.paired.len(),
        s.found.len(),
        s.hidden_count
    );
}

fn do_scan_stop() {
    st().scanning = false;
    btstack::discovery(false);
}

// ---------------------------------------------------------------------------
// coming back to the headphones
// ---------------------------------------------------------------------------

fn remember_last_device(mac: &str) {
    if mac.is_empty() {
        return;
    }
    let mut c = config::main();
    if eq_ci(c.get_or("wireless", LAST_DEVICE_KEY, ""), mac) {
        return; // no write, no card wear
    }
    c.set("wireless", LAST_DEVICE_KEY, mac);
    c.save();
}

/// Forgetting a device forgets it here too, or every power-on waits for it.
fn forget_last_device(mac: &str) {
    if mac.is_empty() {
        return;
    }
    {
        let mut c = config::main();
        if !eq_ci(c.get_or("wireless", LAST_DEVICE_KEY, ""), mac) {
            return;
        }
        c.set("wireless", LAST_DEVICE_KEY, "");
        c.save();
    }
    crate::log_err!("bluetooth: {mac} was the last device; nothing to go back to now");
}

fn still_wanted() -> bool {
    st().enabled
}

/// Waits for the bluealsa PCM of this device, or the deadline.
fn wait_for_a2dp(mac: &str, timeout_ms: u32) -> bool {
    let mut waited = 0;
    loop {
        if btstack::audio_sink().is_some_and(|s| eq_ci(&s, mac)) {
            return true;
        }
        if !still_wanted() || waited >= timeout_ms {
            return false;
        }
        apply_renames();
        sleep_ms(100);
        waited += 100;
    }
}

/// The connected sink other than `except`: one pair of headphones at a time.
/// A device streaming here, or a SonixLink remote, is not a sink.
fn other_connected_sink(except: &str) -> Option<String> {
    let sender = btstack::audio_source();
    let paired = st().paired.clone();
    paired
        .iter()
        .filter(|d| !sender.as_ref().is_some_and(|s| eq_ci(&d.mac, s)))
        .filter(|d| !is_sonixlink_peer(&d.mac))
        .find(|d| d.connected && !eq_ci(&d.mac, except))
        .map(|d| d.mac.clone())
}

/// The user has asked for something since the job that is running now.
fn user_job_waiting() -> bool {
    st().queue.iter().any(|j| {
        matches!(j.kind, JobKind::Scan | JobKind::Pair | JobKind::Connect | JobKind::Disconnect | JobKind::Forget)
    })
}

fn second_connect_allowed(mac: &str) -> bool {
    if !still_wanted() {
        return false;
    }
    if btstack::audio_source().is_some() || btreceiver::is_active() {
        crate::log_err!("bluetooth: something is streaming to this device; not asking {mac} again");
        return false;
    }
    if user_job_waiting() {
        crate::log_err!("bluetooth: the user asked for something else; not asking {mac} again");
        return false;
    }
    true
}

/// A refusal by the device itself, not a page timeout ("Host is down") nor
/// a timeout of this side (empty).
fn connect_was_refused(why: &str) -> bool {
    why.contains("org.bluez.Error.Failed") && !why.contains("Host is down")
}

fn connect_device(mac: &str) -> bool {
    // Never on top of a link that is already up: bluez pulls the profile down.
    if btstack::audio_sink().is_some_and(|s| eq_ci(&s, mac)) {
        crate::log_err!("bluetooth: {mac} is already connected with audio; leaving it alone");
        remember_last_device(mac);
        return true;
    }
    if let Some(incumbent) = other_connected_sink(mac) {
        crate::log_err!("bluetooth: disconnecting {incumbent} first (one sink at a time)");
        btstack::disconnect(&incumbent);
        sleep_ms(400);
    }

    let mut result = btstack::connect(mac, CONNECT_TIMEOUT_MS);
    if let Err(why) = &result {
        if connect_was_refused(why) {
            // Some speakers open their own stream at the same moment; the
            // collision loses bluez's side. Look for theirs, else ask once more.
            crate::log_err!("bluetooth: {mac} refused the link ({why})");
            if wait_for_a2dp(mac, REFUSED_SETTLE_MS) {
                crate::log_err!("bluetooth: {mac} brought its audio up by itself after all");
                result = Ok(());
            } else if second_connect_allowed(mac) {
                crate::log_err!("bluetooth: asking {mac} once more");
                result = btstack::connect(mac, CONNECT_TIMEOUT_MS);
            }
        }
    }
    let ok = result.is_ok();
    crate::log_err!("bluetooth: connect {mac} -> {}", if ok { "ok" } else { "FAILED" });
    if ok {
        remember_last_device(mac);
        // Connect says the ACL link is up, not the audio profile. A profile
        // that does not arrive is not reported as a failed connection.
        let mut audio = wait_for_a2dp(mac, A2DP_CONFIRM_MS);
        if !audio {
            crate::log_err!("bluetooth: asking {mac} for its A2DP stream by itself");
            if btstack::connect_a2dp(mac, CONNECT_TIMEOUT_MS) {
                audio = wait_for_a2dp(mac, A2DP_CONFIRM_MS);
            }
        }
        crate::log_err!("bluetooth: audio profile on {mac} {}", if audio { "came up" } else { "did NOT come up" });
    }
    refresh_devices();
    ok
}

fn device_is_paired(mac: &str) -> bool {
    btstack::devices().iter().any(|d| d.paired && eq_ci(&d.address, mac))
}

fn pair_and_connect(mac: &str) -> bool {
    // bluez ages a merely-seen device out after thirty seconds; a short
    // discovery puts it back.
    let mut waited = 0;
    while waited < 8000 {
        if btstack::devices().iter().any(|d| eq_ci(&d.address, mac)) {
            break;
        }
        if waited == 0 {
            btstack::discovery(true);
        }
        sleep_ms(500);
        waited += 500;
    }
    btstack::discovery(false);

    crate::log_err!("bluetooth: pairing {mac}");
    if !btstack::pair(mac, PAIR_TIMEOUT_MS) {
        // Some earbuds keep the bond and close the link before the answer.
        let mut paired = false;
        let mut waited = 0;
        while waited <= PAIR_LATE_MS && !paired {
            paired = device_is_paired(mac);
            if !paired && waited < PAIR_LATE_MS {
                sleep_ms(100);
            }
            waited += 100;
        }
        if !paired {
            crate::log_err!("bluetooth: {mac} would not pair");
            return false;
        }
        crate::log_err!("bluetooth: {mac} kept the bond although Pair failed; going on");
    }
    // Trusted: a device the user chose, which reconnects with nobody to ask.
    btstack::trust(mac, true);
    crate::log_err!("bluetooth: {mac} paired, connecting");
    connect_device(mac)
}

/// Whether going back to the last device should be given up: a queued user
/// job, another sink, a device streaming here, the receiver, or switch-off.
fn reconnect_should_stop(mac: &str) -> bool {
    apply_renames();
    if let Some(other) = btstack::audio_sink().filter(|o| !eq_ci(o, mac)) {
        crate::log_err!("bluetooth: {other} is playing now; not going back to {mac}");
        return true;
    }
    if let Some(other) = btstack::audio_source() {
        crate::log_err!("bluetooth: {other} is streaming to this device; not going back to {mac}");
        return true;
    }
    if btreceiver::is_active() {
        crate::log_err!("bluetooth: the receiver is on; not going back to {mac}");
        return true;
    }
    let (off, paired) = {
        let s = st();
        (!s.enabled, s.paired.clone())
    };
    let someone_else = paired
        .iter()
        .find(|d| d.connected && !eq_ci(&d.mac, mac) && !is_sonixlink_peer(&d.mac))
        .map(|d| d.mac.clone());
    let user_waiting = user_job_waiting();
    if off {
        return true;
    }
    if let Some(other) = someone_else {
        crate::log_err!("bluetooth: {other} is connected now; not going back to {mac}");
        return true;
    }
    if user_waiting {
        crate::log_err!("bluetooth: the user asked for something else; dropping the reconnect to {mac}");
    }
    user_waiting
}

fn reconnect_last() {
    let mac = config::main().get_or("wireless", LAST_DEVICE_KEY, "").to_string();
    if mac.is_empty() {
        crate::log_err!("bluetooth: no last device on file; nothing to go back to");
        return;
    }
    if let Some(sink) = btstack::audio_sink() {
        crate::log_err!("bluetooth: {sink} came back on its own");
        return;
    }
    // At boot bluez publishes its list a moment after it claims the bus.
    let mut paired = false;
    for attempt in 0..10 {
        paired = st().paired.iter().any(|d| eq_ci(&d.mac, &mac));
        if paired || attempt == 9 {
            break;
        }
        if reconnect_should_stop(&mac) {
            return;
        }
        sleep_ms(500);
        refresh_devices();
    }
    if !paired {
        crate::log_err!("bluetooth: {mac} is not in the paired list; not going back to it");
        return;
    }
    // A moment to come back by themselves, as headphones do.
    let mut waited = 0;
    while waited < SELF_RECONNECT_GRACE_MS {
        if btstack::audio_sink().is_some_and(|s| eq_ci(&s, &mac)) {
            crate::log_err!("bluetooth: {mac} came back on its own after {waited} ms");
            return;
        }
        if reconnect_should_stop(&mac) {
            return;
        }
        sleep_ms(250);
        waited += 250;
    }
    for attempt in 1..=3 {
        if reconnect_should_stop(&mac) {
            return;
        }
        crate::log_err!("bluetooth: going back to {mac} (attempt {attempt})");
        connect_device(&mac);
        if btstack::audio_sink().is_some_and(|s| eq_ci(&s, &mac)) {
            crate::log_err!("bluetooth: {mac} is back with audio");
            return;
        }
        if reconnect_should_stop(&mac) {
            return;
        }
        sleep_ms(1500);
    }
    crate::log_err!("bluetooth: {mac} did not come back with an audio profile after three tries");
}

// ---------------------------------------------------------------------------
// power
// ---------------------------------------------------------------------------

fn bring_stack_up() -> bool {
    let began = now_ms();
    ensure_dbus();
    // Before bluetoothd: a node that appears later is one a connection missed.
    ensure_uinput();
    if !ensure_transport() {
        return false;
    }
    if !btstack::open() {
        crate::log_err!("bluetooth: cannot open the system bus");
        return false;
    }
    btstack::set_change_cb(Some(on_bus_change));
    if !ensure_bluetoothd() {
        return false;
    }
    btstack::register_agent();
    if ensure_bluealsa() {
        btstack::refresh_audio();
    } else {
        crate::log_err!(
            "bluetooth: NO AUDIO -- bluealsa is not on the bus, so no A2DP endpoint is registered and every headset \
             connection will be refused"
        );
    }
    btstack::set_powered(true);
    // Pairable always; visible only while the list page asks. The timeout to
    // 0 first, or bluez hides it again after 180 s.
    btstack::set_pairable(true);
    btstack::set_discoverable_timeout(0);
    let visible = st().discoverable;
    btstack::set_discoverable(visible);
    read_local_name();
    let alias = st().local_name.clone();
    btstack::set_alias(&alias);
    crate::log_err!("bluetooth: stack up in {} ms", now_ms().wrapping_sub(began));
    true
}

/// Down in the order the stack is layered: audio, adapter, daemon, transport.
fn bring_stack_down(deliberate: bool) {
    apply_renames();
    btstack::discovery(false);
    // Disconnected properly rather than having the radio pulled.
    if let Some(sink) = btstack::audio_sink() {
        btstack::disconnect(&sink);
        let mut waited = 0;
        while waited < 1500 && btstack::audio_sink().is_some() {
            sleep_ms(100);
            waited += 100;
        }
    }
    // Nothing may hold a PCM on bluealsa when it goes.
    let was_on_bluealsa = player::output_device().starts_with("bluealsa");
    {
        let mut s = st();
        s.state = State::Off;
        s.paired.clear();
        s.found.clear();
        s.codecs.clear();
        s.codec_selected.clear();
        s.a2dp_connected = false;
        s.a2dp_mac.clear();
        s.serial = s.serial.wrapping_add(1);
    }
    apply_output_routing();
    if was_on_bluealsa && !player::suspend_quiesce(1500) {
        crate::log_err!("bluetooth: the device was still busy; stopping bluealsa under it");
    }
    let freed = process_rss_kb("bluealsa") + process_rss_kb("bluetoothd") + process_rss_kb("bt-agent");
    stop_process("bluealsa");
    btstack::set_powered(false);
    // The connection goes before bluetoothd, so dbus does not re-activate it.
    btstack::close();
    stop_process("bluetoothd");
    stop_process("bt-agent");
    if freed > 0 {
        crate::log_err!("bluetooth: daemons stopped, about {freed} KB back");
    }
    // The transport only for a deliberate switch-off: a park must come back fast.
    if deliberate {
        hci_down();
        if stop_process("brcm_patchram_plus") {
            write_file(BT_RFKILL, "0");
            crate::log_err!("bluetooth: radio off and the UART released");
        } else {
            crate::log_err!("bluetooth: brcm_patchram_plus is still running");
        }
    }
}

/// The boot-time stack down with the switch off: no bus, nothing connected.
pub fn power_down_stack() {
    if !process_running("bluetoothd") && !process_running("bluealsa") && !process_running("brcm_patchram_plus") {
        return;
    }
    let freed = process_rss_kb("bluealsa") + process_rss_kb("bluetoothd") + process_rss_kb("bt-agent");
    stop_process("bluealsa");
    stop_process("bluetoothd");
    stop_process("bt-agent");
    hci_down();
    if stop_process("brcm_patchram_plus") {
        write_file(BT_RFKILL, "0");
    }
    crate::log_err!("bluetooth: the boot-time stack is down, about {freed} KB back");
}

fn do_power(on: bool, deliberate: bool) {
    if !on {
        bring_stack_down(deliberate);
        return;
    }
    // Every time: after a suspend the daemons exist over a radio that does not answer.
    if !bring_stack_up() {
        st().state = State::Off;
        return;
    }
    st().state = State::On;
    refresh_devices();
    // The page stops saying "turning on" here, not after the reconnect.
    st().busy = false;
    reconnect_last();
}

// ---------------------------------------------------------------------------
// codecs
// ---------------------------------------------------------------------------

fn connected_mac() -> Option<String> {
    if let Some(m) = btstack::audio_sink() {
        return Some(m);
    }
    let paired = st().paired.clone();
    paired.iter().find(|d| d.connected && !is_sonixlink_peer(&d.mac)).map(|d| d.mac.clone())
}

/// Only what is listed here is chosen automatically.
const CODEC_RANKS: [(&str, i32); 5] = [("ldac", 50), ("aptxhd", 40), ("aptx", 30), ("aac", 20), ("sbc", 10)];

/// "aptX-HD" and "aptx_hd" are the same: letters and digits, lower case.
fn codec_normalise(name: &str) -> String {
    name.chars().filter(|c| c.is_ascii_alphanumeric()).map(|c| c.to_ascii_lowercase()).collect()
}

fn codec_rank(name: &str) -> i32 {
    let key = codec_normalise(name);
    CODEC_RANKS.iter().find(|(n, _)| *n == key).map_or(0, |(_, r)| *r)
}

/// The next codec to ask for: the best strictly between the floor (what is in
/// force) and the ceiling (what was just refused).
fn next_codec(codecs: &[String], floor: i32, ceiling: i32) -> Option<usize> {
    let mut best: Option<usize> = None;
    for (i, c) in codecs.iter().enumerate() {
        let r = codec_rank(c);
        if r <= floor || r >= ceiling {
            continue;
        }
        if best.is_none_or(|b| r > codec_rank(&codecs[b])) {
            best = Some(i);
        }
    }
    best
}

/// The best the two ends have in common, once per connection: SelectCodec
/// rebuilds the transport, right before the music and wrong during it.
fn do_auto_codec(mac: &str) {
    if mac.is_empty() {
        return;
    }
    {
        let mut wo = w();
        if eq_ci(&wo.codec_auto_done, mac) {
            return;
        }
        wo.codec_auto_done = mac.to_string();
    }
    let (codecs, selected) = btstack::codecs(mac);
    if codecs.is_empty() {
        return;
    }
    let floor = codec_rank(&selected);
    let mut ceiling = 1000;
    while let Some(best) = next_codec(&codecs, floor, ceiling) {
        crate::log_err!(
            "bluetooth: {mac} offers {}; asking for it instead of {}",
            codecs[best],
            if selected.is_empty() { "what it chose" } else { &selected }
        );
        if btstack::select_codec(mac, &codecs[best]) {
            do_read_codecs();
            return;
        }
        crate::log_err!("bluetooth: {mac} refused {}; trying the next one down", codecs[best]);
        ceiling = codec_rank(&codecs[best]);
    }
}

fn do_read_codecs() {
    let Some(mac) = connected_mac() else {
        let mut s = st();
        s.codecs.clear();
        s.codec_selected.clear();
        s.sink_rate = 0;
        s.serial = s.serial.wrapping_add(1);
        return;
    };
    let (codecs, selected) = btstack::codecs(&mac);
    // A codec chosen again can come with another rate.
    read_sink_rate(Some(&mac));
    let mut s = st();
    s.codecs = codecs.into_iter().take(MAX_CODECS).collect();
    s.codec_selected = selected;
    s.serial = s.serial.wrapping_add(1);
}

fn do_set_codec(codec: &str) {
    let Some(mac) = connected_mac().filter(|_| !codec.is_empty()) else {
        set_op(Op::Failed, None);
        return;
    };
    let done = btstack::select_codec(&mac, codec);
    // The stream is torn down and rebuilt; the PCM comes back a moment later.
    sleep_ms(600);
    do_read_codecs();
    set_op(if done { Op::Ok } else { Op::Failed }, Some(codec));
}

// ---------------------------------------------------------------------------
// the receiving side
// ---------------------------------------------------------------------------

/// The device streaming to this one: its address and the name the paired
/// list knows (the address when it knows none).
pub fn receiver_device() -> Option<(String, String)> {
    let mac = btstack::audio_source()?;
    let name = st()
        .paired
        .iter()
        .find(|d| eq_ci(&d.mac, &mac) && !d.name.is_empty())
        .map(|d| d.name.clone())
        .unwrap_or_else(|| mac.clone());
    Some((mac, name))
}

fn do_set_receiver_codec(codec: &str) {
    let Some(mac) = btstack::audio_source().filter(|_| !codec.is_empty()) else {
        set_op(Op::Failed, None);
        return;
    };
    // The sender's level, carried over: the new PCM starts at the default.
    let volume = btstack::pcm_volume_get(&mac, true);
    let done = btstack::select_codec_dir(&mac, true, codec);
    sleep_ms(600);
    if let (true, Some(v)) = (done, volume) {
        if !btstack::pcm_volume_set(&mac, true, v) {
            sleep_ms(400);
            btstack::pcm_volume_set(&mac, true, v);
        }
    }
    do_read_receiver();
    set_op(if done { Op::Ok } else { Op::Failed }, Some(codec));
}

fn do_read_receiver() {
    let sending = btstack::audio_source();
    let info = sending.as_deref().and_then(|m| btstack::stream_info(m, true));
    // Read outright: nothing has been announced yet when the link comes up.
    match &sending {
        Some(m) => btstack::refresh_media_status(m),
        None => btstack::forget_media(),
    }
    let mut s = st();
    s.rx_stream = info.unwrap_or_default();
    s.rx_serial = s.rx_serial.wrapping_add(1);
    s.serial = s.serial.wrapping_add(1);
}

fn do_media_command(member: &str) {
    let Some(mac) = btstack::audio_source().filter(|_| !member.is_empty()) else { return };
    if !btstack::media_command(&mac, member) {
        crate::log_err!("bluetooth: {member} was refused by {mac}");
        // The assumption made when it was posted did not happen: ask.
        btstack::refresh_media_status(&mac);
    }
}

pub fn receiver_playing() -> bool {
    btstack::media_status().is_some_and(|s| eq_ci(&s, "playing"))
}

pub fn receiver_note_playing(playing: bool) {
    btstack::note_media_status(if playing { "playing" } else { "paused" });
}

/// 1 sending, 0 idle, -1 unknown; and the transport serial.
pub fn receiver_sending() -> (i32, u32) {
    match btstack::audio_source() {
        Some(mac) => btstack::transport_sending(&mac),
        None => (-1, btstack::transport_sending("").1),
    }
}

pub fn receiver_stream() -> Option<Stream> {
    let s = st().rx_stream.clone();
    (!s.codec.is_empty()).then_some(s)
}

/// What the phone offered on the link that is up and which it uses; read on
/// the spot, only wanted while the receiver page is open.
pub fn receiver_codecs() -> (Vec<String>, String) {
    match btstack::audio_source() {
        Some(mac) => btstack::codecs_dir(&mac, true),
        None => (Vec::new(), String::new()),
    }
}

pub fn receiver_track() -> Option<Track> {
    btstack::media_track()
}

pub fn receiver_set_codec(codec: &str) {
    if !codec.is_empty() {
        post_job(Job::text(JobKind::RxCodec, codec));
    }
}

pub fn receiver_stream_serial() -> u32 {
    // The metadata moves on its own counter, carried into this one.
    st().rx_serial.wrapping_add(btstack::media_serial())
}

pub fn refresh_receiver() {
    post_job(Job::new(JobKind::RxInfo));
}

pub fn receiver_command(member: &str) {
    if !member.is_empty() {
        post_job(Job::text(JobKind::Media, member));
    }
}

fn do_set_volume(percent: i32) {
    // btvolume owns the level, over the bus.
    if btvolume::available() {
        btvolume::notify_local(percent);
    }
}

/// The name of a known device, for the toast; the address otherwise.
fn name_for(mac: &str) -> String {
    let s = st();
    s.paired
        .iter()
        .chain(s.found.iter())
        .find(|d| eq_ci(&d.mac, mac))
        .map(|d| d.name.clone())
        .unwrap_or_else(|| mac.to_string())
}

// ---------------------------------------------------------------------------
// what the bus says
// ---------------------------------------------------------------------------

/// On the D-Bus reader thread: no call of its own, only a wake-up.
fn on_bus_change() {
    post_job(Job::new(JobKind::Refresh));
}

/// The patched bluetoothd's "BT:CHANGE ..." on the sysserver socket: a free
/// hint that something moved.
fn notification_cb(message: &str) {
    if message.starts_with("BT:CHANGE ") || message.starts_with("BT:CODEC ") {
        post_job(Job::new(JobKind::Refresh));
    }
}

// ---------------------------------------------------------------------------
// worker
// ---------------------------------------------------------------------------

/// A refresh already waiting reads whatever the next would have: several
/// PropertiesChanged in a row must not push out the user's connection.
fn post_job(job: Job) {
    let kind = job.kind;
    let queued = {
        let mut s = st();
        let duplicate = kind == JobKind::Refresh && s.queue.iter().any(|j| j.kind == JobKind::Refresh);
        let queued = duplicate || s.queue.len() < JOB_QUEUE_LEN;
        if !duplicate && queued {
            s.queue.push_back(job);
            WAKE.notify_one();
        }
        queued
    };
    if !queued {
        crate::log_err!("bluetooth: job queue full ({JOB_QUEUE_LEN}); dropping a job of type {kind:?}");
    }
}

/// bluealsa again with the current options, then the A2DP stream of the
/// headphones that were playing asked for: bluez opens nothing by itself.
fn restart_bluealsa(why: &str) {
    let playing = {
        let s = st();
        if s.a2dp_connected { s.a2dp_mac.clone() } else { String::new() }
    };
    crate::log_err!("bluetooth: restarting bluealsa: {why}");
    w().bluealsa_restarted = !playing.is_empty();
    stop_process("bluealsa");
    sleep_ms(300);
    w().codec_auto_done.clear();
    if ensure_bluealsa() && !playing.is_empty() {
        // Its endpoints register a moment after its name.
        crate::log_err!("bluetooth: asking {playing} for its A2DP stream again");
        for attempt in 0..4 {
            sleep_ms(if attempt == 0 { 800 } else { 1500 });
            if btstack::connect_a2dp(&playing, CONNECT_TIMEOUT_MS) {
                break;
            }
        }
    }
}

/// With the receiver just opened: a phone already linked found no sink when it
/// connected, so its stream is asked for. Headphones are skipped.
fn invite_sources() {
    let mut waited = false;
    for d in btstack::devices().iter().filter(|d| d.connected && !d.audio_sink) {
        if !waited {
            sleep_ms(800);
            waited = true;
        }
        crate::log_err!("bluetooth: asking {} to stream here", d.address);
        btstack::connect_a2dp_source(&d.address, CONNECT_TIMEOUT_MS);
    }
}

fn run_job(job: Job) {
    match job.kind {
        JobKind::Power => {
            do_power(job.arg > 0, job.arg < 0);
            st().busy = false;
        }
        JobKind::Scan => do_scan(),
        JobKind::ScanStop => do_scan_stop(),
        JobKind::Refresh => refresh_devices(),
        JobKind::Pair => {
            let name = name_for(&job.mac);
            // Pairing and connecting are one step from the user's side.
            let ok = pair_and_connect(&job.mac);
            set_op(if ok { Op::Ok } else { Op::Failed }, Some(&name));
            refresh_devices();
        }
        JobKind::Connect => {
            let name = name_for(&job.mac);
            let ok = connect_device(&job.mac);
            set_op(if ok { Op::Ok } else { Op::Failed }, Some(&name));
            refresh_devices();
        }
        JobKind::Disconnect => {
            let name = name_for(&job.mac);
            crate::log_err!("bluetooth: disconnecting {} (asked for)", job.mac);
            btstack::disconnect(&job.mac);
            sleep_ms(400);
            refresh_devices();
            set_op(Op::Ok, Some(&name));
        }
        JobKind::Forget => {
            let name = name_for(&job.mac);
            crate::log_err!("bluetooth: forgetting {}", job.mac);
            btstack::disconnect(&job.mac);
            let ok = btstack::remove(&job.mac);
            set_op(if ok { Op::Ok } else { Op::Failed }, Some(&name));
            forget_last_device(&job.mac);
            refresh_devices();
        }
        JobKind::Codecs => do_read_codecs(),
        JobKind::LdacQuality => {
            if process_running("bluealsa") {
                restart_bluealsa(&format!("LDAC {}", ldac_quality()));
            }
        }
        JobKind::ReceiverProfile => {
            let want = receiver_profile_wanted();
            if process_running("bluealsa") && bluealsa_has_sink() != want {
                restart_bluealsa(if want { "receiver open" } else { "receiver closed" });
                if want {
                    invite_sources();
                }
            }
        }
        JobKind::Discoverable => {
            btstack::set_discoverable(job.arg != 0);
        }
        JobKind::SetName => {
            let alias = st().local_name.clone();
            btstack::set_alias(&alias);
        }
        JobKind::SetAlias => apply_renames(),
        JobKind::SetCodec => do_set_codec(&job.text),
        JobKind::Volume => {
            // The last value posted: a held key is one write, not fifty.
            let percent = std::mem::replace(&mut st().pending_volume, -1);
            if percent >= 0 {
                do_set_volume(percent);
            }
        }
        JobKind::RxInfo => do_read_receiver(),
        JobKind::RxCodec => do_set_receiver_codec(&job.text),
        JobKind::Media => do_media_command(&job.text),
    }
}

fn worker() {
    crate::core::thread::be_background(Some("bluetooth"));
    let mut last_poll: u32 = 0;
    loop {
        let (job, enabled, audio_active, active_mac, want_streams) = {
            let mut s = st();
            let mut job = s.queue.pop_front();
            if job.is_none() {
                // A job wakes the thread anyway; a longer wait only drops idle wake-ups.
                let mut wait_ms = if !s.enabled {
                    BT_IDLE_WAIT_MS
                } else if screen_on() {
                    BT_POLL_MS
                } else {
                    BT_POLL_STANDBY_MS
                };
                // A missing sink with its link up is due within the grace.
                if w().a2dp_missing_since != 0 && wait_ms > 500 {
                    wait_ms = 500;
                }
                if !s.a2dp_streams_wanted {
                    s = WAKE
                        .wait_timeout(s, Duration::from_millis(wait_ms as u64))
                        .unwrap_or_else(|e| e.into_inner())
                        .0;
                }
                job = s.queue.pop_front();
            }
            let want_streams = std::mem::take(&mut s.a2dp_streams_wanted);
            (job, s.enabled, s.enabled && s.a2dp_connected, s.a2dp_mac.clone(), want_streams)
        };

        // btvolume and airpods follow this address; nothing else tells them.
        let have_active = audio_active && !active_mac.is_empty();
        btvolume::set_device(have_active.then_some(active_mac.as_str()));
        if have_active {
            airpods::set_device(Some(&active_mac), &name_for(&active_mac));
        } else {
            airpods::set_device(None, "");
        }

        // Asked for by the track start, answered here, read two seconds later.
        if want_streams && have_active {
            if let Some(streams) = btstack::a2dp_streams(&active_mac) {
                let mut s = st();
                s.a2dp_streams = truncate(&streams, 191);
                s.a2dp_streams_at = now_ms();
            }
        }

        // Before the job: a rename whose wake-up did not fit still goes out.
        apply_renames();

        if let Some(job) = job {
            run_job(job);
            continue;
        }

        // The backstop for a lost signal or a dropped connection.
        let poll_period = if screen_on() { BT_POLL_MS } else { BT_POLL_STANDBY_MS };
        if enabled && now_ms().wrapping_sub(last_poll) >= poll_period {
            last_poll = now_ms();
            if !btstack::alive() {
                crate::log_err!("bluetooth: the bus connection dropped; opening it again");
                if btstack::open() {
                    btstack::set_change_cb(Some(on_bus_change));
                    btstack::register_agent();
                    btstack::refresh_audio();
                }
            }
            refresh_devices();
        }
    }
}

// ---------------------------------------------------------------------------
// public
// ---------------------------------------------------------------------------

pub fn init() {
    if WORKER_RUNNING.load(Relaxed) {
        return;
    }
    let (enabled, sync) = {
        let c = config::main();
        (c.get_int("wireless", "bluetooth", 0) != 0, c.get_int("wireless", "bt_volume_sync", 1) != 0)
    };
    {
        let mut s = st();
        s.enabled = enabled;
        s.volume_sync = sync;
    }
    // The settings page shows the name with the radio off.
    read_local_name();
    btvolume::init();
    btvolume::set_sync(sync);
    airpods::init();

    if std::thread::Builder::new().name("bluetooth".into()).spawn(worker).is_err() {
        crate::log_err!("bluetooth: could not start the worker thread");
        st().enabled = false;
        return;
    }
    WORKER_RUNNING.store(true, Relaxed);
    crate::device::sysserver::listen(notification_cb);

    if enabled && available() {
        st().busy = true;
        post_job(Job::arg(JobKind::Power, 1));
    } else if enabled {
        st().enabled = false;
    }
}

pub fn enabled() -> bool {
    st().enabled
}

fn set_enabled_inner(on: bool, remember: bool) {
    if !WORKER_RUNNING.load(Relaxed) {
        return;
    }
    {
        let mut s = st();
        if s.enabled == on {
            return;
        }
        s.enabled = on;
        s.busy = true;
        if !on {
            s.state = State::Off;
            s.found.clear();
            s.scanning = false;
            s.serial = s.serial.wrapping_add(1);
            // Everything queued concerns a radio that is going off. Renames
            // are kept: they go to bluez before the stack comes down.
            s.queue.clear();
        }
    }
    if remember {
        let mut c = config::main();
        c.set_int("wireless", "bluetooth", on as i64);
        c.save();
    }
    // The sign carries which kind of "off" this is.
    post_job(Job::arg(JobKind::Power, if on { 1 } else if remember { -1 } else { 0 }));
}

pub fn set_enabled(on: bool) {
    set_enabled_inner(on, true);
}

/// The idle park: same radio, the setting left alone.
pub fn set_enabled_transient(on: bool) {
    set_enabled_inner(on, false);
}

/// After a resume: the bring-up runs whatever it finds, then the headphones.
pub fn notify_resume() {
    if WORKER_RUNNING.load(Relaxed) && enabled() {
        post_job(Job::arg(JobKind::Power, 1));
    }
}

pub fn busy() -> bool {
    st().busy
}

pub fn state() -> State {
    let s = st();
    if s.enabled {
        s.state
    } else {
        State::Off
    }
}

pub fn local_name() -> String {
    st().local_name.clone()
}

/// Trimmed; empty is refused. Written down, and told to bluez when it is up.
pub fn set_local_name(name: &str) -> bool {
    let wanted = truncate(name, NAME_MAX - 1);
    let wanted = wanted.trim_matches([' ', '\t']);
    if wanted.is_empty() {
        return false;
    }
    let enabled = {
        let mut s = st();
        s.local_name = wanted.to_string();
        s.enabled
    };
    {
        let mut c = config::main();
        c.set("wireless", "bt_name", wanted);
        c.save();
    }
    if enabled {
        post_job(Job::new(JobKind::SetName));
    }
    true
}

pub fn devices_serial() -> u32 {
    st().serial
}

pub fn paired() -> Vec<Device> {
    st().paired.clone()
}

pub fn found() -> Vec<Device> {
    st().found.clone()
}

pub fn scan_start() {
    {
        let mut s = st();
        if s.scanning || !s.enabled || s.busy {
            return;
        }
        s.scanning = true;
    }
    post_job(Job::new(JobKind::Scan));
}

pub fn scan_stop() {
    post_job(Job::new(JobKind::ScanStop));
}

pub fn scan_running() -> bool {
    st().scanning
}

pub fn refresh() {
    if enabled() {
        post_job(Job::new(JobKind::Refresh));
    }
}

fn post_device_job(kind: JobKind, mac: &str) {
    if mac.is_empty() {
        return;
    }
    set_op(Op::Busy, None);
    post_job(Job { mac: mac.to_string(), ..Job::new(kind) });
}

pub fn pair(mac: &str) {
    post_device_job(JobKind::Pair, mac);
}

pub fn connect(mac: &str) {
    post_device_job(JobKind::Connect, mac);
}

pub fn disconnect(mac: &str) {
    post_device_job(JobKind::Disconnect, mac);
}

pub fn forget(mac: &str) {
    post_device_job(JobKind::Forget, mac);
}

/// A device's name in bluez. Empty gives it back its announced name.
pub fn rename(mac: &str, name: &str) -> bool {
    if mac.is_empty() {
        return false;
    }
    let wanted = truncate(name, NAME_MAX - 1);
    let wanted = wanted.trim_matches([' ', '\t']).to_string();
    {
        let mut s = st();
        if !s.enabled {
            return false; // the name lives in bluez, which is not running
        }
        // The device's own slot, a free one, or the first.
        let slot = s
            .renames
            .iter()
            .position(|r| r.pending && eq_ci(&r.mac, mac))
            .or_else(|| s.renames.iter().position(|r| !r.pending))
            .unwrap_or(0);
        s.renames[slot] = Rename { pending: true, mac: mac.to_string(), name: wanted.clone() };
        // On screen at once.
        if !wanted.is_empty() {
            let mut bumped = false;
            for d in s.paired.iter_mut().filter(|d| eq_ci(&d.mac, mac)) {
                d.name = wanted.clone();
                bumped = true;
            }
            if bumped {
                s.serial = s.serial.wrapping_add(1);
            }
        }
    }
    post_job(Job { mac: mac.to_string(), ..Job::new(JobKind::SetAlias) });
    true
}

/// The connected audio device; a SonixLink remote is not it.
pub fn connected_device() -> Option<Device> {
    let paired = st().paired.clone();
    paired.into_iter().find(|d| d.connected && !is_sonixlink_peer(&d.mac))
}

pub fn audio_active() -> bool {
    let s = st();
    s.enabled && s.a2dp_connected
}

pub fn sink_rate() -> u32 {
    let s = st();
    if s.enabled && s.a2dp_connected {
        s.sink_rate
    } else {
        0
    }
}

pub fn request_a2dp_streams() {
    st().a2dp_streams_wanted = true;
    WAKE.notify_one();
}

/// bluez's last answer about the A2DP streams and its age in ms.
pub fn a2dp_streams() -> Option<(String, i32)> {
    let s = st();
    (!s.a2dp_streams.is_empty())
        .then(|| (s.a2dp_streams.clone(), now_ms().wrapping_sub(s.a2dp_streams_at) as i32))
}

/// The bluealsa PCM name while a sink exists, empty for the jack.
pub fn output_pcm() -> String {
    let mac = {
        let s = st();
        if s.enabled && s.a2dp_connected {
            s.a2dp_mac.clone()
        } else {
            String::new()
        }
    };
    if mac.is_empty() {
        String::new()
    } else {
        format!("bluealsa:DEV={mac},PROFILE=a2dp")
    }
}

/// The connected sink's codecs and the one in use.
pub fn codecs() -> (Vec<String>, String) {
    let s = st();
    (s.codecs.clone(), s.codec_selected.clone())
}

pub fn refresh_codecs() {
    post_job(Job::new(JobKind::Codecs));
}

/// What this bluealsa can encode (or, receiving, decode).
pub fn local_codecs(receiving: bool) -> Vec<String> {
    let lc = LOCAL_CODECS.lock().unwrap_or_else(|e| e.into_inner());
    if receiving {
        lc.1.clone()
    } else {
        lc.0.clone()
    }
}

fn ldac_quality_known(mode: &str) -> bool {
    matches!(mode, "abr" | "high" | "standard" | "mobile")
}

pub fn output_generation() -> u32 {
    st().output_generation
}

pub fn ldac_quality() -> String {
    let mode = config::main().get_or("wireless", "bt_ldac_quality", "abr").to_string();
    if ldac_quality_known(&mode) {
        mode
    } else {
        "abr".into()
    }
}

pub fn set_ldac_quality(mode: &str) {
    if !ldac_quality_known(mode) || mode == ldac_quality() {
        return;
    }
    {
        let mut c = config::main();
        c.set("wireless", "bt_ldac_quality", mode);
        c.save();
    }
    // Read when the daemon starts: a running one is replaced.
    post_job(Job::new(JobKind::LdacQuality));
}

pub fn set_receiver_profile(on: bool) {
    let changed = {
        let mut s = st();
        let changed = s.receiver_profile != on;
        s.receiver_profile = on;
        changed
    };
    if changed {
        post_job(Job::new(JobKind::ReceiverProfile));
    }
}

/// Sent, not written down: lasts as long as the link that is up.
pub fn set_codec(codec: &str) {
    if codec.is_empty() {
        return;
    }
    set_op(Op::Busy, None);
    post_job(Job::text(JobKind::SetCodec, codec));
}

pub fn set_discoverable(on: bool) {
    let enabled = {
        let mut s = st();
        s.discoverable = on;
        s.enabled
    };
    if enabled {
        post_job(Job::arg(JobKind::Discoverable, on as i32));
    }
}

pub fn volume_sync() -> bool {
    st().volume_sync
}

pub fn set_volume_sync(on: bool) {
    st().volume_sync = on;
    btvolume::set_sync(on);
    let mut c = config::main();
    c.set_int("wireless", "bt_volume_sync", on as i64);
    c.save();
}

/// The player's volume moved: one job in flight picks up the latest value.
pub fn notify_volume(percent: i32) {
    let (wanted, already_queued) = {
        let mut s = st();
        let wanted = s.enabled && s.a2dp_connected;
        let already = s.pending_volume >= 0;
        if wanted {
            s.pending_volume = percent;
        }
        (wanted, already)
    };
    if wanted && !already_queued {
        post_job(Job::new(JobKind::Volume));
    }
}

/// The last operation's result and the device's name; Ok/Failed are taken.
pub fn take_op_result() -> (Op, String) {
    let mut s = st();
    let op = s.op;
    if matches!(op, Op::Ok | Op::Failed) {
        s.op = Op::Idle;
    }
    (op, s.op_name.clone())
}

/// Wires the modules that ask about Bluetooth without depending on it.
pub fn register_hooks() {
    player::set_hooks(player::Hooks {
        bluetooth_sink_rate: Some(sink_rate),
        bluetooth_audio_active: Some(audio_active),
        bluetooth_a2dp_streams: Some(a2dp_streams),
        bluetooth_request_a2dp_streams: Some(request_a2dp_streams),
    });
    btlog::set_debug_on_hook(Some(daemon_debug_on));
    let mut a = crate::audio::alsa_controls::hooks();
    a.bluetooth_volume = Some(notify_volume);
    crate::audio::alsa_controls::set_hooks(a);
    let mut u = crate::audio::usbaudio::hooks();
    u.bluetooth_audio_active = Some(audio_active);
    crate::audio::usbaudio::set_hooks(u);
    let mut b = super::btplayer::hooks();
    b.bt_enabled = Some(enabled);
    super::btplayer::set_hooks(b);
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn addresses() {
        assert!(address_is_shaped("AA:bb:01:23:45:6F"));
        assert!(!address_is_shaped("AA:bb:01:23:45:6"));
        assert!(!address_is_shaped("AA-bb-01-23-45-6F"));
        // Locally administered, unicast, last byte moved on.
        assert_eq!(address_from_wifi_text("01:22:33:44:55:ff\n").as_deref(), Some("02:22:33:44:55:00"));
        assert_eq!(address_from_wifi_text("garbage"), None);
    }

    #[test]
    fn comm_is_cut_at_fifteen() {
        assert!(comm_matches("brcm_patchram_p", "brcm_patchram_plus"));
        assert!(comm_matches("bluealsa", "bluealsa"));
        assert!(!comm_matches("bluealsa-aplay", "bluealsa"));
    }

    #[test]
    fn codecs_from_help() {
        let help = "Usage...\nAvailable BT profiles:\n  - a2dp-source\n\nAvailable BT audio codecs:\n  \
                    a2dp-source:\tSBC, AAC, aptX, aptX-HD, LDAC\n  a2dp-sink:\tSBC, AAC, LDAC\n\nmore";
        let (source, sink) = parse_local_codecs(help).unwrap();
        assert_eq!(source, ["SBC", "AAC", "aptX", "aptX-HD", "LDAC"]);
        assert_eq!(sink, ["SBC", "AAC", "LDAC"]);
        assert_eq!(codecs_to_ask_for(&source, &sink), ["aptX", "aptX-HD", "LDAC"]);
        assert!(parse_local_codecs("nothing").is_none());
    }

    #[test]
    fn codec_descent() {
        let offered: Vec<String> = ["SBC", "AAC", "aptX", "LDAC", "FastStream"].iter().map(|s| s.to_string()).collect();
        assert_eq!(codec_rank("aptX-HD"), 40);
        assert_eq!(codec_rank("aptx_hd"), 40);
        assert_eq!(codec_rank("FastStream"), 0);
        let floor = codec_rank("SBC");
        assert_eq!(next_codec(&offered, floor, 1000), Some(3)); // LDAC
        assert_eq!(next_codec(&offered, floor, 50), Some(2)); // refused: aptX
        assert_eq!(next_codec(&offered, floor, 20), None);
        assert_eq!(next_codec(&offered, codec_rank("LDAC"), 1000), None);
    }

    #[test]
    fn address_aliases() {
        assert!(name_is_just_address("", "AA:BB:CC:DD:EE:FF"));
        assert!(name_is_just_address("aa-bb-cc-dd-ee-ff", "AA:BB:CC:DD:EE:FF"));
        assert!(!name_is_just_address("WH-1000XM4", "AA:BB:CC:DD:EE:FF"));
    }

    #[test]
    fn alsa_conf_follows_the_sink() {
        let before = "pcm.bluealsa:DEV=00:00:00:00:00:00 {\n  type bluealsa\n\n  device 00:00:00:00:00:00\n}\n";
        let after = rewrite_alsa_conf_text(before, "11:22:33:44:55:66").unwrap();
        assert_eq!(after, "pcm.bluealsa:DEV=11:22:33:44:55:66 {\n  type bluealsa\n  device 11:22:33:44:55:66\n}\n");
    }

    #[test]
    fn lists_split() {
        let d = |a: &str, n: &str, paired: bool, audio: bool| btstack::Device {
            address: a.into(),
            name: n.into(),
            paired,
            audio_sink: audio,
            ..Default::default()
        };
        let all = [
            d("00:00:00:00:00:01", "", false, true),
            d("00:00:00:00:00:02", "Speaker", false, false),
            d("00:00:00:00:00:03", "00-00-00-00-00-03", true, false),
            d("00:00:00:00:00:04", "", false, false),
        ];
        let (paired, found, hidden, _) = split_devices(&all);
        assert_eq!(paired[0].name, "00:00:00:00:00:03");
        assert_eq!(found.iter().map(|f| f.name.as_str()).collect::<Vec<_>>(), ["Speaker", "00:00:00:00:00:01"]);
        assert_eq!(hidden, 1);
    }

    #[test]
    fn codec_lines() {
        assert_eq!(parse_codec_line("a2dp-sink:\tSBC,AAC , aptX HD"), ["SBC", "AAC", "aptX"]);
        assert!(parse_codec_line("no colon").is_empty());
    }
}
