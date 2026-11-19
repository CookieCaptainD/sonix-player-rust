//! `src/system/bluetooth/btplayer.c`: the MPRIS player this device shows to
//! bluez (Media1.RegisterPlayer), so headphones learn what is playing --
//! without it bluez answers STOPPED for ever and every tap is a PLAY. The
//! transport commands also arrive here as method calls; both roads end at
//! the same key handler, and a duplicate of one gesture is dropped.

use super::dbuslite::{Conn, Msg, Writer};
use crate::audio::player::{self, Status};
use std::sync::atomic::{AtomicBool, AtomicU32, Ordering::Relaxed};
use std::sync::Mutex;
use std::time::Duration;

const PLAYER_PATH: &str = "/org/mpris/MediaPlayer2";
const PLAYER_IFACE: &str = "org.mpris.MediaPlayer2.Player";
const PROPS_IFACE: &str = "org.freedesktop.DBus.Properties";
const BLUEZ: &str = "org.bluez";
const ADAPTER: &str = "/org/bluez/hci0";
const MEDIA_IFACE: &str = "org.bluez.Media1";
const POLL_MS: u64 = 500;
/// A failure is almost always "bluetoothd is not up yet".
const RETRY_MS: u64 = 3000;
/// Two copies of one gesture arrive milliseconds apart; a second press is a
/// fifth of a second away at least.
const DUPLICATE_WINDOW_MS: u32 = 150;

/// What the player has loaded (device_state, not ported yet).
#[derive(Clone, Debug, Default, PartialEq)]
pub struct NowPlaying {
    pub title: String,
    pub artist: String,
    pub album_artist: String,
    pub album: String,
    pub current_file: String,
    pub live: bool,
    pub total_secs: f64,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Key {
    Next,
    Prev,
    PlayPause,
}

#[derive(Clone, Copy, Default)]
pub struct Hooks {
    pub now_playing: Option<fn() -> NowPlaying>,
    /// gui_notify_key: onto the GUI thread with the player's own controls.
    pub key: Option<fn(Key)>,
    /// bluetooth_get_enabled.
    pub bt_enabled: Option<fn() -> bool>,
}

static HOOKS: Mutex<Hooks> = Mutex::new(Hooks { now_playing: None, key: None, bt_enabled: None });
static STOPPING: AtomicBool = AtomicBool::new(false);
static REGISTERED: AtomicBool = AtomicBool::new(false);
static LAST_COMMAND_MS: AtomicU32 = AtomicU32::new(0);
static WORKER: Mutex<Option<std::thread::JoinHandle<()>>> = Mutex::new(None);

pub fn set_hooks(h: Hooks) {
    *HOOKS.lock().unwrap_or_else(|e| e.into_inner()) = h;
}

pub fn hooks() -> Hooks {
    *HOOKS.lock().unwrap_or_else(|e| e.into_inner())
}

pub fn registered() -> bool {
    REGISTERED.load(Relaxed)
}

fn now_ms() -> u32 {
    static START: std::sync::OnceLock<std::time::Instant> = std::sync::OnceLock::new();
    START.get_or_init(std::time::Instant::now).elapsed().as_millis() as u32 | 1
}

/// Records a transport command now; true when it repeats one a moment ago
/// (the input node and this object can both carry one tap).
pub fn command_is_duplicate() -> bool {
    let now = now_ms();
    let last = LAST_COMMAND_MS.swap(now, Relaxed);
    last != 0 && now.wrapping_sub(last) < DUPLICATE_WINDOW_MS
}

fn status_now() -> &'static str {
    match player::status() {
        Status::Playing => "Playing",
        Status::Paused => "Paused",
        Status::Stopped => "Stopped",
    }
}

#[derive(Default, PartialEq)]
struct Track {
    title: String,
    artist: String,
    album: String,
    length_us: i64,
    /// For noticing a change.
    id: String,
}

/// A live stream's station name is its title; it has no length (0 in MPRIS).
fn track_now() -> Track {
    let s = hooks().now_playing.map(|f| f()).unwrap_or_default();
    let mut title = s.title.clone();
    if title.is_empty() && !s.current_file.is_empty() {
        title = s.current_file.rsplit('/').next().unwrap_or(&s.current_file).to_string();
    }
    Track {
        title,
        artist: if s.artist.is_empty() { s.album_artist.clone() } else { s.artist.clone() },
        album: s.album.clone(),
        length_us: if s.live { 0 } else { (s.total_secs * 1_000_000.0) as i64 },
        id: if s.live { s.title } else { s.current_file },
    }
}

/// mpris:trackid is an object path: a string there is rejected by bluez.
fn dict_metadata(w: &mut Writer, t: &Track) {
    w.dict_variant_begin("Metadata", "a{sv}");
    w.array("{sv}", |w| {
        w.dict_path("mpris:trackid", "/org/mpris/MediaPlayer2/track");
        if t.length_us > 0 {
            w.dict_i64("mpris:length", t.length_us);
        }
        if !t.title.is_empty() {
            w.dict_string("xesam:title", &t.title);
        }
        if !t.artist.is_empty() {
            w.dict_strings("xesam:artist", &[&t.artist]);
        }
        if !t.album.is_empty() {
            w.dict_string("xesam:album", &t.album);
        }
    });
}

/// For GetAll and for RegisterPlayer. Seeking is not offered.
fn all_properties(w: &mut Writer) {
    let t = track_now();
    w.array("{sv}", |w| {
        w.dict_string("PlaybackStatus", status_now());
        w.dict_string("LoopStatus", "None");
        w.dict_bool("Shuffle", false);
        w.dict_bool("CanGoNext", true);
        w.dict_bool("CanGoPrevious", true);
        w.dict_bool("CanPlay", true);
        w.dict_bool("CanPause", true);
        w.dict_bool("CanSeek", false);
        w.dict_bool("CanControl", true);
        dict_metadata(w, &t);
    });
}

fn run_command(member: &str) {
    if command_is_duplicate() {
        crate::log_info!("btplayer: {member} also arrived from the input node; leaving it to that one");
        return;
    }
    let status = player::status();
    let key = hooks().key;
    let press = |k: Key| {
        if let Some(f) = key {
            f(k);
        }
    };
    match member {
        "Next" => press(Key::Next),
        "Previous" => press(Key::Prev),
        "PlayPause" => press(Key::PlayPause),
        "Play" if status != Status::Playing => press(Key::PlayPause),
        "Pause" | "Stop" if status == Status::Playing => press(Key::PlayPause),
        _ => {}
    }
    crate::log_info!(
        "btplayer: {member} (was {})",
        match status {
            Status::Playing => "playing",
            Status::Paused => "paused",
            Status::Stopped => "stopped",
        }
    );
}

fn on_call(c: &Conn, m: &Msg) {
    if m.interface == PROPS_IFACE {
        match m.member.as_str() {
            "GetAll" => {
                c.reply(m, "a{sv}", all_properties);
                return;
            }
            "Get" => {
                let mut r = m.reader();
                let _iface = r.string();
                let prop = r.string().unwrap_or_default();
                c.reply(m, "v", |w| match prop.as_str() {
                    "PlaybackStatus" => w.variant_string(status_now()),
                    "LoopStatus" => w.variant_string("None"),
                    "CanSeek" | "Shuffle" => w.variant_bool(false),
                    // Better true than a timeout for anything else.
                    _ => w.variant_bool(true),
                });
                return;
            }
            "Set" => {
                c.error(m, "org.freedesktop.DBus.Error.PropertyReadOnly", "this player does not accept writes");
                return;
            }
            _ => {}
        }
    }
    if m.interface == PLAYER_IFACE {
        run_command(&m.member);
        c.reply(m, "", |_| {});
        return;
    }
    c.error(m, "org.freedesktop.DBus.Error.UnknownMethod", &m.member);
}

fn emit(c: &Conn, props: impl FnOnce(&mut Writer)) {
    c.signal(PLAYER_PATH, PROPS_IFACE, "PropertiesChanged", "sa{sv}as", |w| {
        w.string(PLAYER_IFACE);
        w.array("{sv}", props);
        w.array("s", |_| {});
    });
}

fn register_with_bluez(c: &Conn) -> bool {
    match c.call(BLUEZ, ADAPTER, MEDIA_IFACE, "RegisterPlayer", "oa{sv}", |w| {
        w.path(PLAYER_PATH);
        all_properties(w);
    }, 5000)
    {
        Ok(_) => true,
        Err(e) => {
            // The dictionary's shape is what cannot be checked off the device.
            crate::log_err!("btplayer: RegisterPlayer refused ({})", if e.is_empty() { "no reply" } else { &e });
            false
        }
    }
}

fn teardown(conn: &mut Option<Conn>, sent: &mut (String, String)) {
    let Some(c) = conn.take() else { return };
    if REGISTERED.load(Relaxed) && c.alive() {
        let _ = c.call(BLUEZ, ADAPTER, MEDIA_IFACE, "UnregisterPlayer", "o", |w| w.path(PLAYER_PATH), 2000);
    }
    c.disconnect();
    REGISTERED.store(false, Relaxed);
    *sent = (String::new(), String::new());
}

fn worker() {
    let mut conn: Option<Conn> = None;
    // What bluez was last told: a change is emitted, not a tick.
    let mut sent = (String::new(), String::new());
    while !STOPPING.load(Relaxed) {
        if !hooks().bt_enabled.is_some_and(|f| f()) {
            teardown(&mut conn, &mut sent);
            std::thread::sleep(Duration::from_millis(RETRY_MS));
            continue;
        }
        if conn.as_ref().is_some_and(|c| !c.alive()) {
            crate::log_err!("btplayer: the bus dropped; reconnecting");
            teardown(&mut conn, &mut sent);
        }
        if conn.is_none() {
            let Some(c) = Conn::connect_system(None, Some(Box::new(on_call))) else {
                std::thread::sleep(Duration::from_millis(RETRY_MS));
                continue;
            };
            let ok = register_with_bluez(&c);
            REGISTERED.store(ok, Relaxed);
            conn = Some(c);
            if !ok {
                teardown(&mut conn, &mut sent);
                std::thread::sleep(Duration::from_millis(RETRY_MS));
                continue;
            }
            crate::log_info!("btplayer: registered with bluez on {ADAPTER}");
        }
        let c = conn.as_ref().unwrap();
        let status = status_now();
        if sent.0 != status {
            sent.0 = status.to_string();
            emit(c, |w| w.dict_string("PlaybackStatus", status));
            crate::log_info!("btplayer: status -> {status}");
        }
        let t = track_now();
        if sent.1 != t.id {
            sent.1 = t.id.clone();
            emit(c, |w| dict_metadata(w, &t));
        }
        std::thread::sleep(Duration::from_millis(POLL_MS));
    }
    teardown(&mut conn, &mut sent);
}

/// Connects, registers and keeps the state in step, retrying quietly while
/// Bluetooth is on.
pub fn init() {
    let mut w = WORKER.lock().unwrap_or_else(|e| e.into_inner());
    if w.is_some() {
        return;
    }
    STOPPING.store(false, Relaxed);
    match std::thread::Builder::new().name("btplayer".into()).spawn(worker) {
        Ok(h) => {
            *w = Some(h);
            crate::log_info!("thread: btplayer runs in the background");
        }
        Err(_) => crate::log_err!("btplayer: no thread; the player will not be registered"),
    }
}

pub fn stop() {
    let h = WORKER.lock().unwrap_or_else(|e| e.into_inner()).take();
    if let Some(h) = h {
        STOPPING.store(true, Relaxed);
        let _ = h.join();
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn duplicates() {
        assert!(!command_is_duplicate() || true); // first call may follow another test
        assert!(command_is_duplicate());
        std::thread::sleep(Duration::from_millis(DUPLICATE_WINDOW_MS as u64 + 20));
        assert!(!command_is_duplicate());
    }
}
