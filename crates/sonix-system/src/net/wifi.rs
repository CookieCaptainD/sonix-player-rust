//! `src/system/net/wifi.c`: the Wi-Fi radio the stock player's way -- every
//! change a request to sys_server (WIFI:ON, WIFI:SCAN, ...), answers read
//! back from /data/wifi_*.txt, with wpa_cli and the scripts by hand where
//! the daemon is missing. A join goes through wpa_cli first (exec, no shell:
//! SSIDs and passphrases are what the user typed). Everything blocking runs
//! on this module's worker; callers read snapshots and poll.

use crate::core::config;
use crate::device::{clock, sysserver};
use std::collections::VecDeque;
use std::sync::{Condvar, Mutex, MutexGuard};
use std::time::{Duration, Instant};

const IFACE: &str = "wlan0";
const RESULT_FILE: &str = "/data/wifi_result.txt";
const STATUS_FILE: &str = "/data/wifi_status.txt";
const NETWORK_FILE: &str = "/data/wifi_network.txt";
const WPA_CLI: &str = "wpa_cli";
const WIFI_ON_SCRIPT: &str = "/usr/bin/wifi_on.sh";
const WIFI_OFF_SCRIPT: &str = "/usr/bin/wifi_off.sh";
const HOSTNAME: &str = "HiBy_Music";
const RADIO_POWER: &str = "/sys/devices/platform/bcm_wlbt_power/wifi_power";
/// wpa_supplicant needs a good two seconds to walk the channels.
const SCAN_SETTLE_MS: u64 = 3000;
const STATUS_POLL_MS: u64 = 2000;
/// Screen off: each poll is a fork of the whole player.
const STATUS_POLL_STANDBY_MS: u64 = 10000;
const IDLE_WAIT_MS: u64 = 300000;
const DHCP_RETRY_MS: u128 = 20000;
const ASSOC_TIMEOUT_MS: u64 = 30000;
const ASSOC_POLL_MS: u64 = 500;
/// DISCONNECTED is where the supplicant parks between attempts: only this
/// long of it means the join is not coming.
const ASSOC_PARKED_MS: u64 = 10000;
const RSSI_MAX_DBM: i32 = -55;
const RSSI_HIGH_DBM: i32 = -67;
const RSSI_LOW_DBM: i32 = -80;
pub const MAX_NETWORKS: usize = 40;
const JOB_QUEUE_LEN: usize = 8;

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub enum State {
    #[default]
    Off,
    /// Up, associated with nothing.
    On,
    Connecting,
    /// Associated, and with an address.
    Connected,
}

#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct Network {
    pub ssid: String,
    /// dBm from the scan, 0 when unknown.
    pub signal: i32,
    /// 0..3.
    pub bars: i32,
    pub secured: bool,
    pub saved: bool,
    pub current: bool,
    /// wpa_supplicant's id, -1 when not saved.
    pub id: i32,
}

#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct Status {
    pub state: State,
    pub ssid: String,
    pub ip: String,
    pub mac: String,
    pub signal: i32,
    pub bars: i32,
}

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub enum Op {
    #[default]
    Idle,
    Busy,
    Ok,
    Failed,
}

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub enum OpKind {
    #[default]
    Connect,
    Disconnect,
    Forget,
}

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub enum Fail {
    #[default]
    None,
    Other,
    /// The passphrase was refused or is malformed: worth asking again.
    WrongKey,
    /// The command never reached wpa_supplicant.
    Refused,
}

enum Job {
    Power(bool),
    Scan,
    Connect(String, String, bool),
    Disconnect,
    Forget(String),
}

#[derive(Default)]
struct Shared {
    running: bool,
    jobs: VecDeque<Job>,
    enabled: bool,
    power_busy: bool,
    scanning: bool,
    status: Status,
    networks: Vec<Network>,
    serial: u32,
    op: Op,
    op_ssid: String,
    fail: Fail,
    opkind: OpKind,
    /// Left or forgotten: nothing is current until the radio says otherwise
    /// (list_networks' CURRENT lingers).
    link_dropped: bool,
    poll_slow: bool,
    screen_on: Option<fn() -> bool>,
}

static SHARED: Mutex<Option<Shared>> = Mutex::new(None);
static WAKE: Condvar = Condvar::new();

struct Guard(MutexGuard<'static, Option<Shared>>);

impl std::ops::Deref for Guard {
    type Target = Shared;
    fn deref(&self) -> &Shared {
        self.0.as_ref().unwrap()
    }
}

impl std::ops::DerefMut for Guard {
    fn deref_mut(&mut self) -> &mut Shared {
        self.0.as_mut().unwrap()
    }
}

fn lock() -> Guard {
    let mut g = SHARED.lock().unwrap_or_else(|e| e.into_inner());
    g.get_or_insert_with(Shared::default);
    Guard(g)
}

fn sleep_ms(ms: u64) {
    std::thread::sleep(Duration::from_millis(ms));
}

/// power_screen_is_on, until power is ported.
pub fn set_screen_on_query(q: Option<fn() -> bool>) {
    lock().screen_on = q;
}

fn screen_on() -> bool {
    lock().screen_on.is_none_or(|f| f())
}

/// Each poll forks the player: slowed while bulk data moves over the radio.
pub fn set_status_poll_slow(slow: bool) {
    lock().poll_slow = slow;
}

// ---------------------------------------------------------------------------
// Running things: exec, never a shell (an SSID such as "; rm -rf /").
// ---------------------------------------------------------------------------

/// The exit status and stdout (up to `limit` bytes); -1 when it did not run.
fn run(argv: &[&str], limit: usize) -> (i32, String) {
    let out = std::process::Command::new(argv[0])
        .args(&argv[1..])
        .stdin(std::process::Stdio::null())
        .stderr(std::process::Stdio::inherit())
        .output();
    match out {
        Ok(o) => {
            let mut s = o.stdout;
            s.truncate(limit);
            (o.status.code().unwrap_or(-1), String::from_utf8_lossy(&s).into_owned())
        }
        Err(_) => (-1, String::new()),
    }
}

fn wpa(args: &[&str]) -> (i32, String) {
    let mut argv = vec![WPA_CLI, "-i", IFACE];
    argv.extend_from_slice(args);
    run(&argv, 16383)
}

/// wpa_cli exits 0 whatever the supplicant thought: the reply says.
fn wpa_ok(out: &str) -> bool {
    !out.is_empty() && !out.starts_with("FAIL")
}

fn slurp(path: &str) -> Option<String> {
    std::fs::read(path).ok().filter(|b| !b.is_empty()).map(|b| String::from_utf8_lossy(&b).into_owned())
}

pub fn available() -> bool {
    std::path::Path::new(&format!("/sys/class/net/{IFACE}")).exists() || std::path::Path::new(RADIO_POWER).exists()
}

// ---------------------------------------------------------------------------
// Parsing what wpa_supplicant says
// ---------------------------------------------------------------------------

pub fn bars_for(dbm: i32) -> i32 {
    match dbm {
        0 => 0,
        d if d >= RSSI_MAX_DBM => 3,
        d if d >= RSSI_HIGH_DBM => 2,
        d if d >= RSSI_LOW_DBM => 1,
        _ => 0,
    }
}

/// "key=value" out of a status/signal_poll block, trailing CR and spaces off.
pub fn status_field(text: &str, key: &str) -> Option<String> {
    text.lines().find_map(|l| l.strip_prefix(key)?.strip_prefix('=').map(|v| v.trim_end_matches(['\r', ' ']).to_string()))
}

/// printf_encode undone: every byte outside plain ASCII arrives as a C
/// escape (a hidden network as a run of "\x00").
pub fn ssid_unescape(text: &str) -> Vec<u8> {
    let b = text.as_bytes();
    let mut out = Vec::with_capacity(b.len());
    let mut i = 0;
    while i < b.len() {
        if b[i] != b'\\' || i + 1 >= b.len() {
            out.push(b[i]);
            i += 1;
            continue;
        }
        i += 1;
        match b[i] {
            b'n' => out.push(b'\n'),
            b'r' => out.push(b'\r'),
            b't' => out.push(b'\t'),
            b'e' => out.push(27),
            b'x' => {
                let mut v = 0u8;
                let mut digits = 0;
                while digits < 2 && i + 1 < b.len() && b[i + 1].is_ascii_hexdigit() {
                    v = v * 16 + (b[i + 1] as char).to_digit(16).unwrap() as u8;
                    i += 1;
                    digits += 1;
                }
                out.push(if digits == 0 { b'x' } else { v });
            }
            c => out.push(c), // backslash, quote, anything else
        }
        i += 1;
    }
    out
}

/// Empty, or nothing but NULs and control bytes: a hidden network.
fn ssid_is_hidden(ssid: &[u8]) -> bool {
    ssid.iter().all(|&c| c < 0x20 || c == 0x7f)
}

/// bssid, frequency, signal, flags, ssid -- the header and short lines out.
pub fn parse_scan_line(line: &str) -> Option<Network> {
    let f: Vec<&str> = line.splitn(5, '\t').collect();
    if f.len() < 5 || f[0].starts_with("bssid") {
        return None;
    }
    let raw = ssid_unescape(f[4]);
    if ssid_is_hidden(&raw) {
        return None;
    }
    let signal = f[2].trim().parse().unwrap_or(0);
    Some(Network {
        ssid: String::from_utf8_lossy(&raw).into_owned(),
        signal,
        bars: bars_for(signal),
        secured: f[3].contains("WPA") || f[3].contains("WEP"),
        id: -1,
        ..Network::default()
    })
}

/// id, ssid, bssid, flags: (ssid, id, current, flags).
pub fn parse_network_line(line: &str) -> Option<(String, i32, bool, String)> {
    let f: Vec<&str> = line.splitn(4, '\t').collect();
    if f.len() < 2 || !f[0].starts_with(|c: char| c.is_ascii_digit()) {
        return None;
    }
    let flags = f.get(3).map_or(String::new(), |s| s.to_string());
    Some((
        String::from_utf8_lossy(&ssid_unescape(f[1])).into_owned(),
        f[0].trim().parse().unwrap_or(-1),
        flags.contains("CURRENT"),
        flags,
    ))
}

/// The scan and the saved list merged: a mesh's access points collapse into
/// one network (the strongest), saved ones out of range added, the joined
/// one first, then by signal.
pub fn merge_networks(scan: &str, saved: &str) -> Vec<Network> {
    let mut found: Vec<Network> = Vec::new();
    for net in scan.lines().filter_map(parse_scan_line) {
        if found.len() >= MAX_NETWORKS {
            break;
        }
        match found.iter_mut().find(|n| n.ssid == net.ssid) {
            Some(n) => {
                if net.signal > n.signal {
                    n.signal = net.signal;
                    n.bars = net.bars;
                }
                n.secured |= net.secured;
            }
            None => found.push(net),
        }
    }
    for (ssid, id, current, _) in saved.lines().filter_map(parse_network_line) {
        if let Some(n) = found.iter_mut().find(|n| n.ssid == ssid) {
            n.saved = true;
            n.id = id;
            n.current |= current;
        } else if found.len() < MAX_NETWORKS && !ssid.is_empty() {
            // Unknown until seen again: the safer of the two.
            found.push(Network { ssid, saved: true, secured: true, current, id, ..Network::default() });
        }
    }
    // Stable: equal entries keep the order they came in.
    found.sort_by(|a, b| b.current.cmp(&a.current).then(b.signal.cmp(&a.signal)));
    found
}

// ---------------------------------------------------------------------------
// The readers: the daemon's file first (the stock path), wpa_cli otherwise.
// ---------------------------------------------------------------------------

fn read_scan_results() -> String {
    slurp(RESULT_FILE).filter(|s| s.contains('\t')).unwrap_or_else(|| wpa(&["scan_results"]).1)
}

fn read_saved_networks() -> String {
    slurp(NETWORK_FILE).filter(|s| s.contains('\t')).unwrap_or_else(|| wpa(&["list_networks"]).1)
}

/// wpa_cli first here: the daemon rewrites the status file only when asked.
fn read_status() -> String {
    let (rc, out) = wpa(&["status"]);
    if rc == 0 && out.contains("wpa_state=") {
        return out;
    }
    slurp(STATUS_FILE).unwrap_or_default()
}

fn have_sysserver() -> bool {
    use std::sync::OnceLock;
    static HAVE: OnceLock<bool> = OnceLock::new();
    *HAVE.get_or_init(sysserver::available)
}

fn set_op(op: Op, ssid: Option<&str>) {
    let mut s = lock();
    s.op = op;
    if let Some(x) = ssid {
        s.op_ssid = x.to_string();
    }
}

fn set_fail(f: Fail) {
    lock().fail = f;
}

fn do_power(on: bool) {
    if have_sysserver() && sysserver::request(&format!("WIFI:{}:{IFACE}", if on { "ON" } else { "OFF" })).is_ok() {
        // The interface finishes coming up shortly after the reply.
        sleep_ms(if on { 800 } else { 200 });
        return;
    }
    let script = if on { WIFI_ON_SCRIPT } else { WIFI_OFF_SCRIPT };
    if std::path::Path::new(script).exists() {
        run(&["sh", script], 0);
    }
    sleep_ms(if on { 1500 } else { 300 });
}

fn refresh_networks() {
    let mut found = merge_networks(&read_scan_results(), &read_saved_networks());
    let mut s = lock();
    if s.link_dropped {
        found.iter_mut().for_each(|n| n.current = false);
    }
    s.networks = found;
    s.serial = s.serial.wrapping_add(1);
}

fn do_scan() {
    let cmd = format!("WIFI:SCAN:{IFACE}");
    if have_sysserver() {
        let _ = sysserver::request(&cmd);
    } else {
        wpa(&["scan"]);
    }
    sleep_ms(SCAN_SETTLE_MS);
    // The daemon dumps the results the moment it asks: one sweep behind.
    if have_sysserver() {
        let _ = sysserver::request(&cmd);
        sleep_ms(300);
    }
    refresh_networks();
}

/// The id, from wpa_cli first (the daemon's file can name networks under
/// numbers since given to others; joining a stale id joins the wrong one).
fn saved_network_id(ssid: &str) -> i32 {
    let (rc, out) = wpa(&["list_networks"]);
    let text = if rc == 0 && out.contains('\t') { out } else { read_saved_networks() };
    text.lines().filter_map(parse_network_line).find(|(n, ..)| n == ssid).map_or(-1, |(_, id, ..)| id)
}

/// Quoted for wpa_supplicant (the quotes are part of the argument), with
/// quote and backslash escaped.
pub fn quoted(value: &str) -> String {
    let mut s = String::from("\"");
    for c in value.chars() {
        if c == '"' || c == '\\' {
            s.push('\\');
        }
        s.push(c);
    }
    s.push('"');
    s
}

/// 64 hex characters: the key itself, unquoted.
pub fn psk_is_raw_key(psk: &str) -> bool {
    psk.len() == 64 && psk.bytes().all(|c| c.is_ascii_hexdigit())
}

/// WPA-PSK is 8 to 63 characters.
pub fn psk_is_usable(psk: &str) -> bool {
    (8..=63).contains(&psk.len()) || psk_is_raw_key(psk)
}

/// TEMP-DISABLED: what a refused passphrase looks like from outside.
fn network_rejected(ssid: &str) -> bool {
    let (rc, out) = wpa(&["list_networks"]);
    rc == 0
        && out
            .lines()
            .filter_map(parse_network_line)
            .find(|(n, ..)| n == ssid)
            .is_some_and(|(.., flags)| flags.contains("TEMP-DISABLED"))
}

fn set_psk(id: &str, psk: &str) -> bool {
    let value = if psk_is_raw_key(psk) { psk.to_string() } else { quoted(psk) };
    let (_, out) = wpa(&["set_network", id, "psk", &value]);
    if !wpa_ok(&out) {
        crate::log_info!("wifi: wpa_supplicant refused the passphrase ({})", if out.is_empty() { "no reply" } else { out.trim() });
        return false;
    }
    true
}

#[derive(PartialEq, Eq)]
enum Direct {
    Ok,
    /// wpa_supplicant said no: asking the daemon would only repeat it.
    Refused,
    /// wpa_cli did not run.
    Unavailable,
}

fn connect_direct(ssid: &str, psk: &str, hidden: bool) -> Direct {
    let mut id = saved_network_id(ssid);
    let id_text;
    if id < 0 {
        let (rc, out) = wpa(&["add_network"]);
        if rc != 0 && out.is_empty() {
            crate::log_info!("wifi: wpa_cli did not run");
            return Direct::Unavailable;
        }
        if !wpa_ok(&out) {
            crate::log_info!("wifi: add_network failed ({})", out.trim());
            return Direct::Refused;
        }
        id = out.trim().parse().unwrap_or(-1);
        if id < 0 {
            return Direct::Refused;
        }
        id_text = id.to_string();
        let (_, out) = wpa(&["set_network", &id_text, "ssid", &quoted(ssid)]);
        if !wpa_ok(&out) {
            crate::log_info!("wifi: the network name was refused ({})", if out.is_empty() { "no reply" } else { out.trim() });
            return Direct::Refused;
        }
        // A network entered by hand may be one the router does not answer
        // scans for. scan_ssid makes the supplicant probe for this name
        // instead of waiting to hear it broadcast.
        if hidden {
            let (_, out) = wpa(&["set_network", &id_text, "scan_ssid", "1"]);
            if !wpa_ok(&out) {
                crate::log_info!("wifi: scan_ssid was refused ({})", if out.is_empty() { "no reply" } else { out.trim() });
                return Direct::Refused;
            }
        }
        if !psk.is_empty() {
            if !set_psk(&id_text, psk) {
                set_fail(Fail::WrongKey);
                return Direct::Refused;
            }
        } else {
            wpa(&["set_network", &id_text, "key_mgmt", "NONE"]);
        }
    } else {
        id_text = id.to_string();
        // The same network entered by hand a second time: it is already in
        // wpa_supplicant's list, and joining it again must not depend on
        // having been saved with scan_ssid the first time.
        if hidden {
            let (_, out) = wpa(&["set_network", &id_text, "scan_ssid", "1"]);
            if !wpa_ok(&out) {
                crate::log_info!("wifi: scan_ssid was refused ({})", if out.is_empty() { "no reply" } else { out.trim() });
                return Direct::Refused;
            }
        }
        // A network first joined open carries key_mgmt=NONE.
        if !psk.is_empty() {
            if !set_psk(&id_text, psk) {
                set_fail(Fail::WrongKey);
                return Direct::Refused;
            }
            wpa(&["set_network", &id_text, "key_mgmt", "WPA-PSK"]);
        }
    }
    wpa(&["enable_network", &id_text]);
    let (_, out) = wpa(&["select_network", &id_text]);
    if !wpa_ok(&out) {
        crate::log_info!("wifi: select_network {id_text} failed ({})", if out.is_empty() { "no reply" } else { out.trim() });
        return Direct::Refused;
    }
    wpa(&["save_config"]);
    crate::log_info!("wifi: joining \"{ssid}\" through wpa_cli, network {id_text}");
    Direct::Ok
}

/// Until COMPLETED, or until the supplicant sat still in DISCONNECTED or
/// INACTIVE for ASSOC_PARKED_MS. (associated, reached the 4-way handshake).
fn wait_for_association() -> (bool, bool) {
    let (mut last, mut parked, mut handshake) = (String::new(), 0, false);
    let mut elapsed = 0;
    while elapsed < ASSOC_TIMEOUT_MS {
        sleep_ms(ASSOC_POLL_MS);
        elapsed += ASSOC_POLL_MS;
        let Some(state) = status_field(&read_status(), "wpa_state") else { continue };
        if state != last {
            crate::log_info!("wifi: wpa_state={state} after {elapsed} ms");
            last = state.clone();
        }
        match state.as_str() {
            "COMPLETED" => return (true, handshake),
            // The AP answered to this name: what fails after it is the key.
            "4WAY_HANDSHAKE" => handshake = true,
            _ => {}
        }
        if state == "DISCONNECTED" || state == "INACTIVE" {
            parked += ASSOC_POLL_MS;
            if parked >= ASSOC_PARKED_MS {
                crate::log_info!("wifi: parked in {state}, giving up");
                return (false, handshake);
            }
        } else {
            parked = 0;
        }
    }
    crate::log_info!("wifi: no association within {ASSOC_TIMEOUT_MS} ms");
    (false, handshake)
}

fn request_dhcp() {
    run(&["udhcpc", "-i", IFACE, "-q", "-n", "-t", "6", "-x", &format!("hostname:{HOSTNAME}")], 0);
}

/// What the daemon's shell would swallow (or obey, as root).
fn text_is_shell_safe(text: &str) -> bool {
    !text.is_empty() && !text.contains(|c: char| ":;&|<>()$`\\\"'*?[]#~!\n\t".contains(c))
}

fn do_connect(ssid: &str, psk: &str, hidden: bool) {
    set_fail(Fail::None);
    lock().link_dropped = false;
    let has_psk = !psk.is_empty();
    if has_psk && !psk_is_usable(psk) {
        crate::log_info!("wifi: the passphrase is {} characters; WPA takes 8 to 63", psk.len());
        set_fail(Fail::WrongKey);
        return set_op(Op::Failed, Some(ssid));
    }
    crate::log_info!(
        "wifi: joining \"{ssid}\" ({} characters, {}{})",
        ssid.len(),
        if has_psk { "with a passphrase" } else { "open" },
        if hidden { ", hidden" } else { "" }
    );
    // wpa_cli first: the daemon answers OK to a command it already mangled.
    let direct = connect_direct(ssid, psk, hidden);
    let mut sent = direct == Direct::Ok;
    if direct == Direct::Unavailable && have_sysserver() {
        if hidden {
            // sys_server has no argument for scan_ssid: it would add the
            // network and wait for a beacon that never comes.
            crate::log_info!("wifi: no wpa_cli, and sys_server cannot ask for a hidden SSID");
        } else if !text_is_shell_safe(ssid) || (has_psk && !text_is_shell_safe(psk)) {
            crate::log_info!("wifi: no wpa_cli, and sys_server cannot carry this name or passphrase intact");
        } else {
            let id = saved_network_id(ssid);
            let cmd = if id >= 0 && !has_psk {
                format!("WIFI:CONNECT:{IFACE} {id}")
            } else {
                format!("WIFI:SSID_CONNECT:{IFACE}:{ssid}:{psk}")
            };
            sent = sysserver::request(&cmd).is_ok();
            crate::log_info!("wifi: joining \"{ssid}\" through sys_server -> {}", if sent { "accepted" } else { "refused" });
            // Accepted is not understood: stored under another name.
            if sent && saved_network_id(ssid) < 0 {
                crate::log_info!("wifi: sys_server stored the network under another name; not waiting for it");
                sent = false;
            }
        }
    }
    if !sent {
        if last_failure() == Fail::None {
            set_fail(Fail::Refused);
        }
        return set_op(Op::Failed, Some(ssid));
    }
    let (associated, handshake) = wait_for_association();
    if associated {
        request_dhcp();
    } else {
        set_fail(if has_psk && (handshake || network_rejected(ssid)) { Fail::WrongKey } else { Fail::Other });
        crate::log_info!(
            "wifi: \"{ssid}\" did not join ({})",
            if last_failure() == Fail::WrongKey { "wrong passphrase" } else { "no answer" }
        );
    }
    set_op(if associated { Op::Ok } else { Op::Failed }, Some(ssid));
    refresh_networks();
}

/// The live link forgotten at once, not at the next poll.
fn forget_link_state() {
    let mut s = lock();
    s.link_dropped = true;
    if matches!(s.status.state, State::Connected | State::Connecting) {
        s.status = Status { state: State::On, ..Status::default() };
    }
    s.networks.iter_mut().for_each(|n| n.current = false);
    s.serial = s.serial.wrapping_add(1);
}

fn do_disconnect() {
    if have_sysserver() {
        let id = lock().networks.iter().find(|n| n.current).map_or(-1, |n| n.id);
        if id >= 0 && sysserver::request(&format!("WIFI:DISCONNECT:{IFACE} {id}")).is_ok() {
            forget_link_state();
            set_op(Op::Ok, None);
            return refresh_networks();
        }
    }
    wpa(&["disconnect"]);
    forget_link_state();
    set_op(Op::Ok, None);
    refresh_networks();
}

fn do_forget(ssid: &str) {
    let id = saved_network_id(ssid);
    if id < 0 {
        return set_op(Op::Failed, Some(ssid));
    }
    let was_current = lock().networks.iter().any(|n| n.current && n.ssid == ssid);
    let mut done = have_sysserver() && sysserver::request(&format!("WIFI:REMOVE:{IFACE} {id}")).is_ok();
    if !done {
        done = wpa(&["remove_network", &id.to_string()]).0 == 0;
        wpa(&["save_config"]);
    }
    // The association can outlive the entry that describes it.
    if done && was_current {
        wpa(&["disconnect"]);
        forget_link_state();
    }
    set_op(if done { Op::Ok } else { Op::Failed }, Some(ssid));
    refresh_networks();
}

fn status_from(text: &str) -> Status {
    let state = match status_field(text, "wpa_state").as_deref() {
        None => State::On, // up, but the supplicant is not answering
        Some("COMPLETED") => State::Connected,
        Some("INACTIVE" | "DISCONNECTED" | "INTERFACE_DISABLED" | "SCANNING") => State::On,
        Some(_) => State::Connecting,
    };
    Status {
        state,
        ssid: status_field(text, "ssid").map_or(String::new(), |s| String::from_utf8_lossy(&ssid_unescape(&s)).into_owned()),
        ip: status_field(text, "ip_address").unwrap_or_default(),
        mac: status_field(text, "address").unwrap_or_default(),
        ..Status::default()
    }
}

/// Link state and signal; a DHCP request when associated without address;
/// the clock asked on a fresh link (the stock player's ntpdate moment).
fn poll_status(last_dhcp: &mut Option<Instant>) {
    let mut status = status_from(&read_status());
    if status.state == State::Connected {
        let (rc, out) = wpa(&["signal_poll"]);
        if rc == 0 {
            status.signal = status_field(&out, "RSSI").and_then(|r| r.trim().parse().ok()).unwrap_or(0);
        }
        status.bars = if status.signal != 0 { bars_for(status.signal) } else { 3 };
        if status.ip.is_empty() && last_dhcp.is_none_or(|t| t.elapsed().as_millis() > DHCP_RETRY_MS) {
            *last_dhcp = Some(Instant::now());
            request_dhcp();
        }
    }
    let (was, now) = {
        let mut s = lock();
        if status.state == State::Connected {
            s.link_dropped = false;
        }
        let online = |st: &Status| st.state == State::Connected && !st.ip.is_empty();
        let was = online(&s.status);
        // The switch has the last word.
        s.status = if s.enabled { status } else { Status::default() };
        (was, online(&s.status))
    };
    if now && !was {
        clock::network_sync();
    }
}

fn worker() {
    crate::core::thread::be_background(Some("wifi"));
    let mut last_poll: Option<Instant> = None;
    let mut last_dhcp = None;
    loop {
        let (job, enabled) = {
            let mut s = lock();
            if s.jobs.is_empty() {
                let wait = if !s.enabled {
                    IDLE_WAIT_MS
                } else if s.screen_on.is_none_or(|f| f()) {
                    STATUS_POLL_MS
                } else {
                    STATUS_POLL_STANDBY_MS
                };
                let g = WAKE.wait_timeout(s.0, Duration::from_millis(wait)).unwrap_or_else(|e| e.into_inner()).0;
                s = Guard(g);
            }
            let job = s.jobs.pop_front();
            (job, s.enabled)
        };
        if let Some(job) = job {
            match job {
                Job::Power(on) => {
                    do_power(on);
                    {
                        let mut s = lock();
                        s.power_busy = false;
                        if !on {
                            s.status = Status::default();
                            s.networks.clear();
                            s.serial = s.serial.wrapping_add(1);
                        }
                    }
                    if on {
                        poll_status(&mut last_dhcp);
                        do_scan();
                    }
                }
                Job::Scan => {
                    do_scan();
                    lock().scanning = false;
                }
                Job::Connect(ssid, psk, hidden) => {
                    do_connect(&ssid, &psk, hidden);
                    poll_status(&mut last_dhcp);
                }
                Job::Disconnect => {
                    do_disconnect();
                    poll_status(&mut last_dhcp);
                }
                Job::Forget(ssid) => {
                    do_forget(&ssid);
                    poll_status(&mut last_dhcp);
                }
            }
            continue;
        }
        let slow = lock().poll_slow;
        let period = if screen_on() && !slow { STATUS_POLL_MS } else { STATUS_POLL_STANDBY_MS };
        if enabled && last_poll.is_none_or(|t| t.elapsed().as_millis() as u64 >= period) {
            last_poll = Some(Instant::now());
            poll_status(&mut last_dhcp);
        }
    }
}

fn post(job: Job) {
    let mut s = lock();
    if s.jobs.len() < JOB_QUEUE_LEN {
        s.jobs.push_back(job);
        WAKE.notify_all();
    }
}

/// Starts the worker; brings the radio up if the switch was left on.
pub fn init() {
    let enabled = config::main().get_int("wireless", "wifi", 0) != 0;
    {
        let mut s = lock();
        if s.running {
            return;
        }
        s.enabled = enabled;
        s.status = Status::default();
    }
    if std::thread::Builder::new().name("wifi".into()).spawn(worker).is_err() {
        crate::log_err!("wifi: could not start the worker thread");
        lock().enabled = false;
        return;
    }
    lock().running = true;
    if enabled && available() {
        lock().power_busy = true;
        post(Job::Power(true));
    } else if enabled {
        lock().enabled = false; // no interface: the switch must not read on
    }
}

pub fn enabled() -> bool {
    lock().enabled
}

fn set_enabled_inner(on: bool, remember: bool) {
    {
        let mut s = lock();
        if !s.running || s.enabled == on {
            return;
        }
        s.enabled = on;
        s.power_busy = true;
        if !on {
            s.status = Status::default();
            s.networks.clear();
            s.serial = s.serial.wrapping_add(1);
        }
    }
    if remember {
        let mut c = config::main();
        c.set_int("wireless", "wifi", on as i64);
        c.save();
    }
    post(Job::Power(on));
}

/// The switch, remembered as the user's choice.
pub fn set_enabled(on: bool) {
    set_enabled_inner(on, true);
}

/// The idle park: the setting is left alone.
pub fn set_enabled_transient(on: bool) {
    set_enabled_inner(on, false);
}

pub fn busy() -> bool {
    lock().power_busy
}

pub fn status() -> Status {
    lock().status.clone()
}

/// wlan0's address from the kernel (an ioctl, no fork, no flapping): the
/// right question for "can a server still serve".
#[cfg(target_os = "linux")]
pub fn interface_address() -> Option<String> {
    #[repr(C)]
    struct IfReq {
        name: [u8; 16],
        addr: libc::sockaddr_in,
        _pad: [u8; 8],
    }
    let fd = unsafe { libc::socket(libc::AF_INET, libc::SOCK_DGRAM, 0) };
    if fd < 0 {
        return None;
    }
    let mut req: IfReq = unsafe { std::mem::zeroed() };
    req.name[..IFACE.len()].copy_from_slice(IFACE.as_bytes());
    let ok = unsafe { libc::ioctl(fd, libc::SIOCGIFADDR as _, &mut req) } == 0;
    unsafe { libc::close(fd) };
    let a = u32::from_be(req.addr.sin_addr.s_addr);
    (ok && a != 0).then(|| std::net::Ipv4Addr::from(a).to_string())
}

#[cfg(not(target_os = "linux"))]
pub fn interface_address() -> Option<String> {
    None
}

pub fn scan_start() {
    {
        let mut s = lock();
        if s.scanning || !s.enabled {
            return;
        }
        s.scanning = true;
    }
    post(Job::Scan);
}

pub fn scan_running() -> bool {
    lock().scanning
}

/// Bumped every time the list is replaced.
pub fn networks_serial() -> u32 {
    lock().serial
}

pub fn networks() -> Vec<Network> {
    lock().networks.clone()
}

/// `psk` ignored (may be empty) for an open network.
/// `hidden` probes for an SSID that does not answer scans (scan_ssid 1).
pub fn connect(ssid: &str, psk: &str, hidden: bool) {
    if ssid.is_empty() {
        return;
    }
    lock().opkind = OpKind::Connect;
    set_op(Op::Busy, Some(ssid));
    post(Job::Connect(ssid.to_string(), psk.to_string(), hidden));
}

pub fn disconnect() {
    lock().opkind = OpKind::Disconnect;
    set_op(Op::Busy, None);
    post(Job::Disconnect);
}

pub fn forget(ssid: &str) {
    if ssid.is_empty() {
        return;
    }
    lock().opkind = OpKind::Forget;
    set_op(Op::Busy, Some(ssid));
    post(Job::Forget(ssid.to_string()));
}

/// The last operation's state and SSID; Ok/Failed handed out only once.
pub fn take_op_result() -> (Op, String) {
    let mut s = lock();
    let r = (s.op, s.op_ssid.clone());
    if matches!(s.op, Op::Ok | Op::Failed) {
        s.op = Op::Idle;
    }
    r
}

pub fn last_failure() -> Fail {
    lock().fail
}

pub fn last_op_kind() -> OpKind {
    lock().opkind
}

/// What `ota` (and later the streaming modules) take from the network.
pub struct OtaNet;

impl crate::device::ota::Net for OtaNet {
    fn connected(&self) -> bool {
        status().state == State::Connected
    }
    fn get(&self, url: &str, headers: &str, limit: usize, timeout_secs: u32) -> Result<String, (i32, String)> {
        match super::http::get_ex(url, Some(headers), false, limit, timeout_secs) {
            (Some(b), _) => Ok(String::from_utf8_lossy(&b).into_owned()),
            (None, status) => Err((status, super::http::last_error().unwrap_or_default())),
        }
    }
    fn open(&self, url: &str, timeout_secs: u32) -> Result<Box<dyn crate::device::ota::Stream>, String> {
        super::http::Stream::open(url, timeout_secs)
            .map(|s| Box::new(s) as Box<dyn crate::device::ota::Stream>)
            .ok_or_else(|| super::http::last_error().unwrap_or_default())
    }
}

impl crate::device::ota::Stream for super::http::Stream {
    fn content_length(&self) -> i64 {
        self.content_length
    }
    fn read(&mut self, buf: &mut [u8]) -> isize {
        super::http::Stream::read(self, buf)
    }
    fn waker(&self) -> std::sync::Arc<dyn Fn() + Send + Sync> {
        let w = super::http::Stream::waker(self);
        std::sync::Arc::new(move || {
            if let Some(w) = &w {
                w.wake();
            }
        })
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parsing() {
        assert_eq!(ssid_unescape(r#"caf\xc3\xa9 \"x\"\\"#), "café \"x\"\\".as_bytes());
        assert!(parse_scan_line("bssid / frequency / signal level / flags / ssid").is_none());
        assert!(parse_scan_line("aa:bb\t2412\t-40\t[ESS]\t\\x00\\x00").is_none());
        let scan = "bssid\tf\ts\tfl\tssid\n\
                    aa\t2412\t-70\t[WPA2-PSK-CCMP][ESS]\tHome\n\
                    bb\t2437\t-50\t[WPA2-PSK-CCMP][ESS]\tHome\n\
                    cc\t2462\t-60\t[ESS]\tCafe #1\n";
        let saved = "network id / ssid / bssid / flags\n0\tHome\tany\t[CURRENT]\n1\tOld\tany\t[DISABLED]\n";
        let n = merge_networks(scan, saved);
        // As in the C: a saved network out of range has signal 0, above any dBm.
        assert_eq!(n.iter().map(|x| x.ssid.as_str()).collect::<Vec<_>>(), ["Home", "Old", "Cafe #1"]);
        assert_eq!((n[0].signal, n[0].bars, n[0].current, n[0].id), (-50, 3, true, 0));
        assert!(!n[2].secured && n[1].saved && n[1].secured);
        assert_eq!(quoted(r#"a"b\"#), r#""a\"b\\""#);
        assert!(psk_is_usable("12345678") && !psk_is_usable("short") && psk_is_raw_key(&"a".repeat(64)));
        assert!(!text_is_shell_safe("a#b") && text_is_shell_safe("Home Net"));
        let st = status_from("wpa_state=COMPLETED\r\nssid=Home\nip_address=10.0.0.2\naddress=aa:bb\n");
        assert_eq!((st.state, st.ssid.as_str(), st.ip.as_str()), (State::Connected, "Home", "10.0.0.2"));
        assert_eq!(status_from("garbage").state, State::On);
    }
}
