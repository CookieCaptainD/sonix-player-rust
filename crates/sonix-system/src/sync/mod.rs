//! Media sync with a simple-media-proxy (Navidrome music, Audiobookshelf
//! books and podcasts) over its `/v1` client API: pairing, the delta of the
//! subscribed items onto the card, and the player's plays and positions back
//! up as an idempotent event log. Offline-first: the player always plays
//! from the card; the proxy is only needed while syncing. The playlists and
//! smart playlists chosen for the device come along (`GET /v1/playlists`,
//! refetched when the delta's `playlists_version` moves) and are shown from
//! the card, see [`playlists`] and [`smart`].
//!
//! Threads: a sync or pairing runs on a thread of its own at background
//! priority; a scheduler thread wakes twice a minute for the nightly run and
//! for work left for when playback stops. The GUI polls `status()`.

pub mod download;
pub mod engine;
pub mod events;
pub mod model;
pub mod network;
pub mod platform;
pub mod playlists;
pub mod remote;
pub mod smart;
pub mod store;
pub mod transport;
#[cfg(test)]
mod tests;

use crate::core::config;
use engine::{Core, Engine, Layout, RunError, Settings, Summary};
use platform::{Changed, Device, Platform};
use std::collections::BTreeMap;
use std::sync::atomic::{AtomicBool, Ordering::SeqCst};
use std::sync::{Arc, Mutex, MutexGuard, OnceLock};
use std::time::{Duration, Instant};
use transport::{HttpTransport, Transport};

const SECTION: &str = "sync";
const STATE_DIR: &str = ".local/sync";
/// Digits of the code the web UI shows.
pub const PAIR_CODE_LEN: usize = 6;
/// How long the content view keeps the Wi-Fi after its last call.
const BROWSE_LINGER_MS: u64 = 60_000;
const SCHEDULER_TICK: Duration = Duration::from_secs(30);
/// The nightly window after the set time.
const SCHEDULE_WINDOW_MINUTES: i32 = 180;
const SCHEDULE_RETRY_MS: u64 = 30 * 60 * 1000;
const SCHEDULE_MIN_GAP_MS: i64 = 20 * 3600 * 1000;
pub const CLIENT_VERSION: &str = env!("CARGO_PKG_VERSION");

// ---------------------------------------------------------------------------
// settings ([sync] in the main config)
// ---------------------------------------------------------------------------

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Config {
    pub enabled: bool,
    /// "http://192.168.1.10:8086"
    pub url: String,
    /// The name the web UI gave this player when it was paired.
    pub device_name: String,
    /// Whose device it is (the proxy's user name).
    pub owner: String,
    pub token: String,
    /// The nightly run on.
    pub schedule: bool,
    /// Minute of the day it may start from.
    pub schedule_minute: i32,
    /// Scheduled runs only on the charger.
    pub charging_only: bool,
    /// No run below this, unless charging.
    pub min_battery: i32,
    /// The player's own cap in MB, 0 none.
    pub budget_mb: i64,
    pub verify_hash: bool,
}

pub fn config() -> Config {
    let c = config::main();
    Config {
        enabled: c.get_bool(SECTION, "enabled", false),
        url: c.get_or(SECTION, "url", "").to_string(),
        device_name: c.get_or(SECTION, "device_name", "").to_string(),
        owner: c.get_or(SECTION, "owner", "").to_string(),
        token: c.get_or(SECTION, "token", "").to_string(),
        schedule: c.get_bool(SECTION, "schedule", false),
        schedule_minute: (c.get_int(SECTION, "schedule_minute", 3 * 60) as i32).clamp(0, 24 * 60 - 1),
        charging_only: c.get_bool(SECTION, "charging_only", true),
        min_battery: (c.get_int(SECTION, "min_battery", 30) as i32).clamp(0, 100),
        budget_mb: c.get_int(SECTION, "budget_mb", 0).max(0),
        verify_hash: c.get_bool(SECTION, "verify_hash", true),
    }
}

fn set_str(key: &str, v: &str) {
    let mut c = config::main();
    c.set(SECTION, key, v);
    c.save();
}

fn set_bool(key: &str, v: bool) {
    let mut c = config::main();
    c.set_bool(SECTION, key, v);
    c.save();
}

pub fn set_enabled(on: bool) {
    set_bool("enabled", on);
    ENABLED.store(on, SeqCst);
    bump();
}

/// A new address means a new server: the token and the cursor go.
pub fn set_url(url: &str) {
    let url = normalize_url(url);
    if url != config().url {
        set_str("url", &url);
        forget_pairing();
        if let Some(core) = core() {
            let mut c = lock(&core);
            // The new server's full list decides what stays.
            c.state.cursor = 0;
            c.state.reconcile = true;
            c.save_state();
        }
    }
    bump();
}

fn forget_pairing() {
    let mut c = config::main();
    for k in ["token", "device_name", "owner"] {
        c.set(SECTION, k, "");
    }
    c.save();
    drop(c);
    browse_reset();
}

pub fn set_schedule(on: bool) {
    set_bool("schedule", on);
    bump();
}

pub fn set_schedule_minute(m: i32) {
    let mut c = config::main();
    c.set_int(SECTION, "schedule_minute", m.clamp(0, 24 * 60 - 1) as i64);
    c.save();
    bump();
}

pub fn set_charging_only(on: bool) {
    set_bool("charging_only", on);
    bump();
}

/// "host:8086" -> "http://host:8086"; trailing slashes off.
pub fn normalize_url(url: &str) -> String {
    let u = url.trim().trim_end_matches('/');
    if u.is_empty() {
        return String::new();
    }
    if u.starts_with("http://") || u.starts_with("https://") {
        u.to_string()
    } else {
        format!("http://{u}")
    }
}

/// Stable, chosen once: "sonix-" and 16 hex digits.
pub fn device_id() -> String {
    let mut c = config::main();
    if let Some(id) = c.get(SECTION, "device_id").filter(|i| valid_device_id(i)) {
        return id.to_string();
    }
    let id = format!("sonix-{}", &random_hex()[..16]);
    c.set(SECTION, "device_id", &id);
    c.save();
    id
}

pub fn valid_device_id(id: &str) -> bool {
    (1..=128).contains(&id.len()) && id.bytes().all(|b| b.is_ascii_alphanumeric() || b"._:-".contains(&b))
}

/// Not cryptographic, but different per device and per call: the clock to
/// the nanosecond, the process, a stack address and the boot time.
fn random_hex() -> String {
    let mut h = crate::core::sha256::Sha256::new();
    let t = std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH).unwrap_or_default();
    h.update(&t.as_nanos().to_le_bytes());
    h.update(&std::process::id().to_le_bytes());
    let probe = 0u8;
    h.update(&(&probe as *const u8 as usize).to_le_bytes());
    if let Ok(b) = std::fs::read("/proc/sys/kernel/random/boot_id") {
        h.update(&b);
    }
    h.update(&format!("{:?}", Instant::now()).into_bytes());
    h.finalize_hex()
}

// ---------------------------------------------------------------------------
// status
// ---------------------------------------------------------------------------

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub enum Activity {
    #[default]
    Idle,
    Connecting,
    Pairing,
    Uploading,
    Checking,
    Downloading,
}

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub enum Outcome {
    #[default]
    None,
    Ok,
    /// Stopped early but nothing failed (cancel, low battery).
    Partial,
    NotConfigured,
    NotPaired,
    NoCard,
    NoWifi,
    NoNetwork,
    LowBattery,
    Cancelled,
    ServerError,
    Paired,
    /// 401: the code was wrong or ran out; another try may follow.
    PairingRejected,
    /// 409: this device belongs to another user of the proxy.
    PairingConflict,
    /// 429: too many wrong codes; wait a minute.
    PairingWait,
    /// The provider is locked on the proxy until its owner signs in.
    ProviderLocked,
}

impl Outcome {
    /// The language key telling the user.
    pub fn key(self) -> &'static str {
        match self {
            Outcome::None => "sync_never",
            Outcome::Ok => "sync_result_ok",
            Outcome::Partial => "sync_result_partial",
            Outcome::NotConfigured => "sync_result_not_configured",
            Outcome::NotPaired => "sync_result_not_paired",
            Outcome::NoCard => "sync_result_no_card",
            Outcome::NoWifi => "sync_result_no_wifi",
            Outcome::NoNetwork => "sync_result_no_network",
            Outcome::LowBattery => "sync_result_low_battery",
            Outcome::Cancelled => "sync_result_cancelled",
            Outcome::ServerError => "sync_result_server_error",
            Outcome::Paired => "sync_result_paired",
            Outcome::PairingRejected => "sync_result_pairing_rejected",
            Outcome::PairingConflict => "sync_result_pairing_conflict",
            Outcome::PairingWait => "sync_result_pairing_wait",
            Outcome::ProviderLocked => "sync_result_provider_locked",
        }
    }

    fn from_name(s: &str) -> Outcome {
        ALL_OUTCOMES.iter().copied().find(|o| o.key() == s).unwrap_or_default()
    }
}

const ALL_OUTCOMES: [Outcome; 16] = [
    Outcome::None,
    Outcome::Ok,
    Outcome::Partial,
    Outcome::NotConfigured,
    Outcome::NotPaired,
    Outcome::NoCard,
    Outcome::NoWifi,
    Outcome::NoNetwork,
    Outcome::LowBattery,
    Outcome::Cancelled,
    Outcome::ServerError,
    Outcome::Paired,
    Outcome::PairingRejected,
    Outcome::PairingConflict,
    Outcome::PairingWait,
    Outcome::ProviderLocked,
];

#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct Status {
    pub running: bool,
    pub activity: Activity,
    pub done: u32,
    pub total: u32,
    /// The provider whose sync runs; None for all.
    pub provider: Option<String>,
    pub paired: bool,
    /// Wall-clock ms of the last complete sync, 0 never.
    pub last_sync_ms: i64,
    pub last_outcome: Outcome,
    pub last: Summary,
    pub items: usize,
    pub pending_events: usize,
    /// Moves on every change: the page repaints when it does.
    pub serial: u32,
}

static ENABLED: AtomicBool = AtomicBool::new(false);
static RUNNING: AtomicBool = AtomicBool::new(false);
static CANCEL: AtomicBool = AtomicBool::new(false);
static STATUS: Mutex<Option<Status>> = Mutex::new(None);
static CORE: Mutex<Option<(String, Arc<Mutex<Core>>)>> = Mutex::new(None);
static PENDING_RESCAN: Mutex<Changed> = Mutex::new(Changed { music: false, audiobooks: false, podcasts: false });
static SCHEDULER: OnceLock<()> = OnceLock::new();

fn st() -> MutexGuard<'static, Option<Status>> {
    STATUS.lock().unwrap_or_else(|e| e.into_inner())
}

fn with_status(f: impl FnOnce(&mut Status)) {
    let mut g = st();
    let s = g.get_or_insert_with(Status::default);
    f(s);
    s.serial = s.serial.wrapping_add(1);
}

fn bump() {
    with_status(|_| {});
}

fn lock(core: &Mutex<Core>) -> MutexGuard<'_, Core> {
    core.lock().unwrap_or_else(|e| e.into_inner())
}

pub fn status() -> Status {
    let mut s = st().clone().unwrap_or_default();
    let cfg = config::main();
    s.paired = !cfg.get_or(SECTION, "token", "").is_empty();
    s.last_sync_ms = cfg.get_int(SECTION, "last_sync_ms", 0);
    if s.last_outcome == Outcome::None {
        s.last_outcome = Outcome::from_name(cfg.get_or(SECTION, "last_result", ""));
    }
    drop(cfg);
    // Asked by the GUI: never wait for a sync step that holds the state.
    if let Some(core) = core() {
        let c = match core.try_lock() {
            Ok(c) => Some(c),
            Err(std::sync::TryLockError::Poisoned(e)) => Some(e.into_inner()),
            Err(std::sync::TryLockError::WouldBlock) => None,
        };
        match c {
            Some(c) => {
                s.items = c.state.items.len();
                s.pending_events = c.events.len();
                *LAST_COUNTS.lock().unwrap_or_else(|e| e.into_inner()) = (s.items, s.pending_events);
            }
            None => (s.items, s.pending_events) = *LAST_COUNTS.lock().unwrap_or_else(|e| e.into_inner()),
        }
    }
    s
}

/// What status() last read, for when the state is busy.
static LAST_COUNTS: Mutex<(usize, usize)> = Mutex::new((0, 0));

pub fn busy() -> bool {
    RUNNING.load(SeqCst)
}

pub fn cancel() {
    CANCEL.store(true, SeqCst);
}

// ---------------------------------------------------------------------------
// the state on the card
// ---------------------------------------------------------------------------

fn epoch() -> &'static str {
    static E: OnceLock<String> = OnceLock::new();
    E.get_or_init(|| random_hex()[..10].to_string())
}

/// The card's sync state, loaded on first use and again for another card.
fn core() -> Option<Arc<Mutex<Core>>> {
    let root = crate::device::sd_root()?;
    let mut g = CORE.lock().unwrap_or_else(|e| e.into_inner());
    if let Some((r, c)) = g.as_ref() {
        if *r == root {
            return Some(c.clone());
        }
    }
    let dir = store::Dir(std::path::Path::new(&root).join(STATE_DIR));
    let c = Arc::new(Mutex::new(Core::new(Some(dir), epoch())));
    *g = Some((root, c.clone()));
    Some(c)
}

fn mono_ms() -> i64 {
    static START: OnceLock<Instant> = OnceLock::new();
    START.get_or_init(Instant::now).elapsed().as_millis() as i64
}

// ---------------------------------------------------------------------------
// what the player tells the sync (cheap when nothing is synced)
// ---------------------------------------------------------------------------

fn hook(f: impl FnOnce(&mut Core, i64)) {
    if !ENABLED.load(SeqCst) {
        return;
    }
    let Some(core) = core() else { return };
    let now = Device.now_ms();
    let mut c = lock(&core);
    if c.index.is_empty() {
        return;
    }
    f(&mut c, now);
}

/// A play began (any synced file).
pub fn on_play_started(path: &str) {
    hook(|c, now| c.note_started(path, now, mono_ms()));
}

/// A track's play counted (play counts / scrobble).
pub fn on_play_counted(path: &str) {
    hook(|c, now| c.note_counted(path, now));
}

/// A book or episode position; `force` on pause/stop.
pub fn on_position(path: &str, seconds: f64, finished: bool, force: bool) {
    hook(|c, now| c.note_position(path, seconds, finished, force, now, mono_ms()));
}

/// The user deleted a file on the player.
pub fn on_deleted(path: &str) {
    hook(|c, now| c.note_deleted(path, now));
}

/// The proxy's playlists as far as they are on the card, smart ones
/// evaluated with what was heard since the last sync. Works offline and with
/// the sync switched off (what was synced stays on the card).
pub fn offline_playlists() -> Vec<playlists::Resolved> {
    let Some(core) = core() else { return Vec::new() };
    let c = lock(&core);
    if c.playlists.playlists.is_empty() {
        return Vec::new();
    }
    c.resolved_playlists(Device.now_ms())
}

// ---------------------------------------------------------------------------
// runs
// ---------------------------------------------------------------------------

fn outcome_of(e: RunError) -> Outcome {
    match e {
        RunError::Unauthorized => Outcome::NotPaired,
        RunError::Network => Outcome::NoNetwork,
        RunError::Cancelled => Outcome::Cancelled,
        RunError::LowBattery => Outcome::LowBattery,
        RunError::Server(_) | RunError::Protocol => Outcome::ServerError,
    }
}

fn outcome_of_net(e: network::NetFail) -> Outcome {
    match e {
        network::NetFail::NoWifi => Outcome::NoWifi,
        network::NetFail::Timeout => Outcome::NoNetwork,
        network::NetFail::Cancelled => Outcome::Cancelled,
    }
}

fn reachable(tr: &dyn Transport) -> bool {
    tr.get("/v1/capabilities", "").is_ok_and(|r| r.ok())
}

fn finish(outcome: Outcome, sum: Summary) {
    {
        let mut c = config::main();
        c.set(SECTION, "last_result", outcome.key());
        if outcome == Outcome::Ok {
            let now = Device.now_ms();
            if now > 0 {
                c.set_int(SECTION, "last_sync_ms", now);
            }
        }
        c.save();
    }
    crate::log_info!("sync: done: {outcome:?} {sum:?}");
    with_status(|s| {
        s.running = false;
        s.activity = Activity::Idle;
        s.provider = None;
        s.last_outcome = outcome;
        s.last = sum;
    });
}

/// A sync asked for while one ran: Some(None) all, Some(Some(p)) one provider.
static PENDING_SYNC: Mutex<Option<Option<String>>> = Mutex::new(None);

fn queue_sync(only: Option<String>) {
    let mut g = PENDING_SYNC.lock().unwrap_or_else(|e| e.into_inner());
    *g = Some(match (g.take(), only) {
        (None, o) => o,
        (Some(Some(a)), Some(b)) if a == b => Some(a),
        _ => None, // two providers, or one and all: all
    });
}

/// The whole run on the calling thread, then what was asked for meanwhile;
/// true when it ran at all.
fn run_sync(only: Option<String>) -> bool {
    if RUNNING.swap(true, SeqCst) {
        queue_sync(only);
        return false;
    }
    crate::core::thread::be_background(Some("sync"));
    let mut next = Some(only);
    while let Some(only) = next.take() {
        CANCEL.store(false, SeqCst);
        with_status(|s| {
            s.running = true;
            s.activity = Activity::Connecting;
            s.provider = only.clone();
            s.done = 0;
            s.total = 0;
        });
        let mut sum = Summary::default();
        let outcome = sync_body(&mut sum, only);
        if outcome == Outcome::NotPaired {
            set_str("token", "");
        }
        let changed = sum.changed;
        let cancelled = outcome == Outcome::Cancelled;
        finish(outcome, sum);
        if changed.any() {
            Device.rescan(changed);
        }
        let queued = PENDING_SYNC.lock().unwrap_or_else(|e| e.into_inner()).take();
        if !cancelled {
            next = queued;
        }
    }
    RUNNING.store(false, SeqCst);
    true
}

fn sync_body(sum: &mut Summary, only: Option<String>) -> Outcome {
    let cfg = config();
    if cfg.url.is_empty() {
        return Outcome::NotConfigured;
    }
    if cfg.token.is_empty() {
        return Outcome::NotPaired;
    }
    let Some(root) = crate::device::sd_root() else { return Outcome::NoCard };
    let Some(core) = core() else { return Outcome::NoCard };
    let p = Device;
    if !p.charging() && p.battery_percent().is_some_and(|b| b < cfg.min_battery) {
        return Outcome::LowBattery;
    }
    let tr = HttpTransport::new(&cfg.url, Some(&cfg.token));
    let layout = Layout::new(&root);
    let settings = Settings {
        verify_hash: cfg.verify_hash,
        budget_bytes: (cfg.budget_mb > 0).then(|| cfg.budget_mb as u64 * 1024 * 1024),
        only_provider: only,
        ..Settings::default()
    };
    let report = |phase: engine::Phase, done: u32, total: u32| {
        with_status(|s| {
            s.activity = match phase {
                engine::Phase::Events => Activity::Uploading,
                engine::Phase::Changes => Activity::Checking,
                engine::Phase::Downloads => Activity::Downloading,
            };
            s.done = done;
            s.total = total;
        })
    };
    let eng = Engine { tr: &tr, p: &p, core: &core, layout: &layout, cfg: &settings, cancel: &CANCEL, report: &report };
    match network::with_network(&p, &CANCEL, network::CONNECT_TIMEOUT_MS, &mut || reachable(&tr), || eng.run(sum)) {
        Err(e) => outcome_of_net(e),
        Ok(Ok(())) if sum.provider_locked => Outcome::ProviderLocked,
        Ok(Ok(())) if sum.pending_files > 0 => Outcome::Partial,
        Ok(Ok(())) => Outcome::Ok,
        Ok(Err(e)) => outcome_of(e),
    }
}

fn spawn_sync(only: Option<String>) -> bool {
    if busy() {
        queue_sync(only);
        return true;
    }
    std::thread::Builder::new()
        .name("sync".into())
        .spawn(move || {
            run_sync(only);
        })
        .is_ok()
}

/// "Sync everything": on a thread of its own; false when one is running.
pub fn sync_now() -> bool {
    if busy() {
        return false;
    }
    spawn_sync(None)
}

/// A provider's sync button, and the sync after a change of its selection:
/// only its files are fetched. Queued behind a sync that runs.
pub fn sync_provider(provider: &str) -> bool {
    spawn_sync(Some(provider.to_string()))
}

// ---------------------------------------------------------------------------
// pairing
// ---------------------------------------------------------------------------

/// The code the web UI shows: six digits, nothing else.
pub fn valid_code(code: &str) -> bool {
    code.len() == PAIR_CODE_LEN && code.bytes().all(|b| b.is_ascii_digit())
}

/// Pairs with the 6-digit code from the web UI, on a thread of its own. The
/// outcome comes as the status' `last_outcome` (Paired, PairingRejected,
/// PairingConflict, PairingWait, ...).
pub fn pair_code(code: &str) -> bool {
    if !valid_code(code) || RUNNING.swap(true, SeqCst) {
        return false;
    }
    CANCEL.store(false, SeqCst);
    let code = code.to_string();
    let spawned = std::thread::Builder::new()
        .name("sync-pair".into())
        .spawn(move || {
            crate::core::thread::be_background(Some("sync-pair"));
            with_status(|s| {
                s.running = true;
                s.activity = Activity::Pairing;
            });
            let outcome = pair_body(&code);
            finish(outcome, Summary::default());
            RUNNING.store(false, SeqCst);
        })
        .is_ok();
    if !spawned {
        RUNNING.store(false, SeqCst);
    }
    spawned
}

/// Forgets the token (the proxy's web UI removes the device).
pub fn unpair() {
    forget_pairing();
    bump();
}

fn pair_body(code: &str) -> Outcome {
    let cfg = config();
    if cfg.url.is_empty() {
        return Outcome::NotConfigured;
    }
    let p = Device;
    let tr = HttpTransport::new(&cfg.url, None);
    let id = device_id();
    match network::with_network(&p, &CANCEL, network::CONNECT_TIMEOUT_MS, &mut || reachable(&tr), || pair_with_code(&tr, code, &id)) {
        Err(e) => outcome_of_net(e),
        Ok(Ok(paired)) => {
            let mut c = config::main();
            c.set(SECTION, "token", &paired.token);
            c.set(SECTION, "device_name", &paired.name);
            c.set(SECTION, "owner", &paired.owner);
            c.save();
            drop(c);
            browse_reset();
            // Maybe another owner, maybe another selection: the full list decides.
            if let Some(core) = core() {
                let mut c = lock(&core);
                c.state.cursor = 0;
                c.state.reconcile = true;
                c.save_state();
            }
            crate::log_info!("sync: paired as \"{}\" for {}", paired.name, paired.owner);
            Outcome::Paired
        }
        Ok(Err(o)) => o,
    }
}

/// `POST /v1/pair {code, device_id, model, client_version}` (no token).
pub fn pair_with_code(tr: &dyn Transport, code: &str, device_id: &str) -> Result<model::Paired, Outcome> {
    let r = tr.post("/v1/pair", &model::pair_request(code, device_id, CLIENT_VERSION)).map_err(|_| Outcome::NoNetwork)?;
    match r.status {
        200..=299 => model::parse_paired(&r.body).ok_or(Outcome::ServerError),
        // 400: not six digits -- the same to the user as a wrong code.
        400 | 401 => Err(Outcome::PairingRejected),
        409 => Err(Outcome::PairingConflict),
        429 => Err(Outcome::PairingWait),
        _ => Err(Outcome::ServerError),
    }
}

// ---------------------------------------------------------------------------
// the content view: providers, playlist checkboxes, search, virtual list
// ---------------------------------------------------------------------------

/// What the content view shows; filled by a worker thread, polled by the
/// page (`serial` moves on every change).
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct Browse {
    /// A call is under way.
    pub busy: bool,
    /// The last call failed: the language key saying why.
    pub error: Option<&'static str>,
    pub providers: Vec<remote::Provider>,
    pub providers_loaded: bool,
    /// Per provider: its playlists with the checkbox, its virtual list.
    pub playlists: BTreeMap<String, Vec<remote::ProviderPlaylist>>,
    pub virtual_items: BTreeMap<String, Vec<remote::Hit>>,
    /// The provider, the words and the result of the last search.
    pub provider: String,
    pub query: String,
    pub hits: Vec<remote::Hit>,
    pub searched: bool,
    pub serial: u32,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub enum Job {
    /// The providers, and the playlists and virtual list of each usable one.
    Providers,
    /// Playlists and virtual list of one provider again.
    Open(String),
    /// (provider, playlist, selected)
    Select(String, String, bool),
    /// (provider, query)
    Search(String, String),
    /// (provider, item or collection, add)
    Virtual(String, String, bool),
}

static BROWSE: Mutex<Option<Browse>> = Mutex::new(None);
static JOBS: Mutex<Vec<Job>> = Mutex::new(Vec::new());
static BROWSE_WORKER: AtomicBool = AtomicBool::new(false);

fn with_browse(f: impl FnOnce(&mut Browse)) {
    let mut g = BROWSE.lock().unwrap_or_else(|e| e.into_inner());
    let b = g.get_or_insert_with(Browse::default);
    f(b);
    b.serial = b.serial.wrapping_add(1);
}

pub fn browse() -> Browse {
    BROWSE.lock().unwrap_or_else(|e| e.into_inner()).clone().unwrap_or_default()
}

fn browse_reset() {
    JOBS.lock().unwrap_or_else(|e| e.into_inner()).clear();
    with_browse(|b| {
        let serial = b.serial;
        *b = Browse { serial, ..Browse::default() };
    });
}

/// Queues a call of the content view; the worker runs them in order with
/// the Wi-Fi up. A change (Select, Virtual) goes to the proxy first, then a
/// sync of that provider follows.
pub fn browse_request(job: Job) {
    {
        let mut q = JOBS.lock().unwrap_or_else(|e| e.into_inner());
        // A newer search or reload makes a waiting one pointless.
        q.retain(|j| !matches!((j, &job), (Job::Search(..), Job::Search(..)) | (Job::Providers, Job::Providers) | (Job::Open(_), Job::Open(_))));
        q.push(job);
    }
    with_browse(|b| b.busy = true);
    if !BROWSE_WORKER.swap(true, SeqCst) {
        let ok = std::thread::Builder::new().name("sync-browse".into()).spawn(browse_worker).is_ok();
        if !ok {
            BROWSE_WORKER.store(false, SeqCst);
            with_browse(|b| b.busy = false);
        }
    }
}

fn api_error_key(e: remote::ApiError) -> &'static str {
    match e {
        remote::ApiError::Unauthorized => Outcome::NotPaired.key(),
        remote::ApiError::Locked => Outcome::ProviderLocked.key(),
        remote::ApiError::NotFound => "sync_browse_not_found",
        remote::ApiError::Network => Outcome::NoNetwork.key(),
        remote::ApiError::Server(_) | remote::ApiError::Protocol => Outcome::ServerError.key(),
    }
}

fn browse_worker() {
    crate::core::thread::be_background(Some("sync-browse"));
    let cfg = config();
    let never = AtomicBool::new(false);
    let p = Device;
    let tr = HttpTransport::new(&cfg.url, Some(&cfg.token));
    let net = if cfg.url.is_empty() || cfg.token.is_empty() {
        Err(if cfg.url.is_empty() { Outcome::NotConfigured } else { Outcome::NotPaired })
    } else {
        network::with_network(&p, &never, network::CONNECT_TIMEOUT_MS, &mut || reachable(&tr), || {
            run_jobs(&tr);
            // The Wi-Fi stays a little for the next tap, and while the sync
            // a change started still runs.
            let mut idle = 0;
            while idle < BROWSE_LINGER_MS || busy() {
                if !JOBS.lock().unwrap_or_else(|e| e.into_inner()).is_empty() {
                    run_jobs(&tr);
                    idle = 0;
                }
                p.sleep_ms(500);
                idle += 500;
            }
        })
        .map_err(outcome_of_net)
    };
    BROWSE_WORKER.store(false, SeqCst);
    let left = std::mem::take(&mut *JOBS.lock().unwrap_or_else(|e| e.into_inner()));
    with_browse(|b| {
        b.busy = false;
        if let Err(o) = net {
            b.error = Some(o.key());
        }
    });
    // Asked for in the instant the worker gave up: a new one takes it.
    for j in left {
        if net.is_ok() {
            browse_request(j);
        }
    }
}

fn run_jobs(tr: &dyn Transport) {
    loop {
        let job = {
            let mut q = JOBS.lock().unwrap_or_else(|e| e.into_inner());
            if q.is_empty() {
                with_browse(|b| b.busy = false);
                return;
            }
            q.remove(0)
        };
        with_browse(|b| b.busy = true);
        let r = run_job(tr, &job, &|p| {
            sync_provider(p);
        });
        if r == Err(remote::ApiError::Unauthorized) {
            set_str("token", "");
        }
        with_browse(|b| b.error = r.err().map(api_error_key));
    }
}

/// One call; the page's state follows the proxy's answer.
pub fn run_job(tr: &dyn Transport, job: &Job, sync: &dyn Fn(&str)) -> Result<(), remote::ApiError> {
    match job {
        Job::Providers => {
            let list = remote::providers(tr)?;
            let usable: Vec<String> = list.iter().filter(|p| !p.locked).map(|p| p.id.clone()).collect();
            with_browse(|b| {
                b.playlists.retain(|id, _| usable.contains(id));
                b.virtual_items.retain(|id, _| usable.contains(id));
                b.providers = list;
                b.providers_loaded = true;
            });
            for p in &usable {
                // One that became locked meanwhile is shown without its lists.
                match run_job(tr, &Job::Open(p.clone()), sync) {
                    Err(remote::ApiError::Locked | remote::ApiError::NotFound) => {}
                    r => r?,
                }
            }
        }
        Job::Open(p) => {
            let lists = remote::playlists(tr, p)?;
            let virt = remote::virtual_items(tr, p)?;
            with_browse(|b| {
                b.playlists.insert(p.clone(), lists);
                b.virtual_items.insert(p.clone(), virt);
            });
        }
        Job::Select(p, list, on) => {
            let now = remote::set_selected(tr, p, list, *on)?;
            with_browse(|b| {
                if let Some(x) = b.playlists.get_mut(p).and_then(|l| l.iter_mut().find(|x| x.id == *list)) {
                    x.selected = now;
                }
                if let Some(x) = b.providers.iter_mut().find(|x| x.id == *p) {
                    x.selected_playlists = (x.selected_playlists + if now { 1 } else { -1 }).max(0);
                }
            });
            sync(p);
        }
        Job::Search(p, q) => {
            let hits = remote::search(tr, p, q, 50)?;
            with_browse(|b| {
                b.provider = p.clone();
                b.query = q.clone();
                b.hits = hits;
                b.searched = true;
            });
        }
        Job::Virtual(p, item, add) => {
            remote::set_virtual(tr, p, item, *add)?;
            let virt = remote::virtual_items(tr, p)?;
            with_browse(|b| {
                for h in b.hits.iter_mut().filter(|h| h.id == *item) {
                    h.in_virtual = *add;
                }
                if let Some(x) = b.providers.iter_mut().find(|x| x.id == *p) {
                    x.virtual_items = virt.len() as i64;
                }
                b.virtual_items.insert(p.clone(), virt);
            });
            sync(p);
        }
    }
    Ok(())
}

// ---------------------------------------------------------------------------
// scheduler and the work left for when playback stops
// ---------------------------------------------------------------------------

/// The library learns about synced files when nothing plays.
pub fn request_rescan(changed: Changed) {
    PENDING_RESCAN.lock().unwrap_or_else(|e| e.into_inner()).merge(changed);
    try_rescan();
}

fn try_rescan() {
    if crate::audio::player::status() == crate::audio::player::Status::Playing {
        return;
    }
    let Some(root) = crate::device::sd_root() else { return };
    let mut g = PENDING_RESCAN.lock().unwrap_or_else(|e| e.into_inner());
    if !g.any() {
        return;
    }
    if g.music && crate::library::library::scan::update_start(&root) {
        g.music = false;
    }
    if g.audiobooks && crate::library::audiobookdb::scan_start(&format!("{root}/{}", crate::library::audiobookdb::FOLDER)) {
        g.audiobooks = false;
    }
    // The Podcast folder is read as it is: nothing to index.
    g.podcasts = false;
}

/// Whether the nightly run is due now.
pub fn schedule_due(cfg: &Config, minute: Option<i32>, now_ms: i64, last_ok_ms: i64, charging: bool, battery: Option<i32>) -> bool {
    let Some(m) = minute else { return false };
    cfg.enabled
        && cfg.schedule
        && !cfg.url.is_empty()
        && !cfg.token.is_empty()
        && crate::playback::sleeptimer::in_window(m, cfg.schedule_minute, (cfg.schedule_minute + SCHEDULE_WINDOW_MINUTES) % (24 * 60))
        && (now_ms <= 0 || now_ms - last_ok_ms >= SCHEDULE_MIN_GAP_MS)
        && (charging || !cfg.charging_only)
        && (charging || battery.is_none_or(|b| b >= cfg.min_battery))
}

fn idle_work() {
    try_rescan();
    let Some(core) = core() else { return };
    let (deferred, pending_progress) = {
        let mut c = lock(&core);
        c.flush();
        (!c.state.deferred_deletes.is_empty(), c.state.items.values().any(|r| r.remote_progress.is_some()))
    };
    if !deferred && !pending_progress {
        return;
    }
    let Some(root) = crate::device::sd_root() else { return };
    let cfg = config();
    let tr = HttpTransport::new(&cfg.url, None); // not used: no network here
    let layout = Layout::new(&root);
    let settings = Settings::default();
    let never = AtomicBool::new(false);
    let eng = Engine { tr: &tr, p: &Device, core: &core, layout: &layout, cfg: &settings, cancel: &never, report: &|_, _, _| {} };
    let mut sum = Summary::default();
    eng.deferred_deletes(&mut sum);
    eng.apply_progress();
    if sum.changed.any() {
        request_rescan(sum.changed);
    }
}

fn scheduler() {
    crate::core::thread::be_background(Some("sync-sched"));
    let mut last_try: Option<Instant> = None;
    loop {
        std::thread::sleep(SCHEDULER_TICK);
        if !ENABLED.load(SeqCst) || busy() {
            continue;
        }
        idle_work();
        let cfg = config();
        let p = Device;
        let last_ok = config::main().get_int(SECTION, "last_sync_ms", 0);
        if last_try.is_some_and(|t| t.elapsed().as_millis() < SCHEDULE_RETRY_MS as u128) {
            continue;
        }
        if schedule_due(&cfg, crate::playback::sleeptimer::local_minute(), p.now_ms(), last_ok, p.charging(), p.battery_percent()) {
            crate::log_info!("sync: the scheduled run starts");
            last_try = Some(Instant::now());
            run_sync(None);
        }
    }
}

/// At startup: the switch, and the scheduler thread.
pub fn init() {
    ENABLED.store(config::main().get_bool(SECTION, "enabled", false), SeqCst);
    SCHEDULER.get_or_init(|| {
        if std::thread::Builder::new().name("sync-sched".into()).spawn(scheduler).is_err() {
            crate::log_err!("sync: could not start the scheduler");
        }
    });
}
