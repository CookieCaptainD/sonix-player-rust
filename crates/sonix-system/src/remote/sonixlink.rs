//! `src/system/remote/sonixlink.c`: the player, answered over the network by
//! a phone. HTTP with JSON bodies; the library is not paged over the wire:
//! the phone downloads the index once and queries it with its own SQLite.
//!
//! ```text
//! GET  /api/info /api/db /api/covers /api/state /api/queue /api/history
//!      /api/favourites /api/playlists /api/playlist?name= /api/cover?path=
//!      /api/art?path=[&max=] /api/browse?path= /api/thumbkeys /api/thumbs?keys=
//!      /api/ping /api/bye
//! POST /api/command?do=...
//! ```
//!
//! Found by a DNS-SD record for `_sonixlink._tcp` and a UDP beacon. One worker
//! thread owns every socket; state comes in through [`publish`], commands
//! leave through [`take_command`].

use crate::core::config;
use crate::db::{Db, Step};
use std::fs::File;
use std::io::Read;
use std::net::{Ipv4Addr, UdpSocket};
use std::os::fd::{AsRawFd, FromRawFd, OwnedFd, RawFd};
use std::sync::atomic::{AtomicBool, Ordering::Relaxed};
use std::sync::{Condvar, Mutex, MutexGuard};
use std::time::{Duration, Instant};

pub const TEXT_MAX: usize = 256;
pub const PATH_MAX: usize = 512;
/// The port the interface shows and the phone connects to.
pub const PORT: u16 = 7800;
/// The most of the queue the phone is shown at once.
pub const QUEUE_WINDOW: usize = 200;

const BEACON_PORT: u16 = 7801;
const BEACON_MS: u64 = 2000;
const TICK_MS: i32 = 200;
/// Outlasts several missed heartbeats; /api/bye forgets at once.
const PEER_ALIVE_MS: u128 = 20000;
const BROWSE_MAX: usize = 5000;
const MDNS_ADDR: Ipv4Addr = Ipv4Addr::new(224, 0, 0, 251);
const MDNS_PORT: u16 = 5353;
const MDNS_TTL: u32 = 120;
const MDNS_ANNOUNCE_MS: u64 = 30000;
const SERVICE_TYPE: &str = "_sonixlink._tcp.local";
const DEFAULT_NAME: &str = "Sonix Player";
const CMD_QUEUE_LEN: usize = 16;
/// One more than a polling phone needs at once, plus the Bluetooth link.
const MAX_CLIENTS: usize = 6;
const PERSISTENT_IDLE_MS: u128 = 30000;
const PENDING_LINKS: usize = 2;
const REQUEST_MAX: usize = 2048;
const BODY_PATHS_MAX: usize = 5000;
const BODY_MAX: usize = 1024 * 1024;
const HISTORY_DEFAULT_LIMIT: i32 = 200;
const HISTORY_MAX_LIMIT: i32 = 1000;
const THUMBS_PER_ASK: usize = 64;
const ART_MAX_SIDE_LIMIT: i32 = 1280;
const ART_JPEG_QUALITY: i32 = 85;
const ART_KEPT: usize = 3;
const ART_PREPARE_FOR_MS: u128 = 10 * 60 * 1000;
const ACCENT_DEFAULT: &str = "#3584e4";

/// The five orders, in the order the phone cycles them.
pub mod mode {
    pub const NORMAL: i32 = 0;
    pub const REPEAT_ALL: i32 = 1;
    pub const REPEAT_ONE: i32 = 2;
    pub const SHUFFLE: i32 = 3;
    pub const SHUFFLE_REPEAT: i32 = 4;
}

/// Which list a track was started from, so the queue becomes that list.
pub mod list {
    pub const ALL: i32 = 0;
    pub const ALBUM: i32 = 1;
    pub const ARTIST: i32 = 2;
    pub const ALBUM_ARTIST: i32 = 3;
    pub const GENRE: i32 = 4;
    pub const FAVOURITES: i32 = 5;
    /// `value` is the playlist's name, without M3U_.
    pub const PLAYLIST: i32 = 6;
    /// The queue as it stands: do not rebuild it.
    pub const QUEUE: i32 = 7;
    pub const FOLDER: i32 = 8;
    pub const ALBUMS: i32 = 9;
}

/// The circle-play menu's rows.
pub mod play_how {
    pub const SEQUENCE: i32 = 0;
    pub const SHUFFLE: i32 = 1;
    pub const RANDOM_TO_QUEUE: i32 = 2;
}

/// What the player is doing; filled in by the interface, handed over whole.
#[derive(Clone, Debug, Default, PartialEq)]
pub struct State {
    /// 0 stopped, 1 playing, 2 paused.
    pub play_state: i32,
    pub play_mode: i32,
    pub volume: i32,
    pub progress_secs: u32,
    pub duration_secs: u32,
    pub title: String,
    pub artist: String,
    pub album: String,
    pub album_artist: String,
    pub path: String,
    pub sample_rate: u32,
    pub bitrate: u32,
    pub bits: u8,
    pub lossless: bool,
    pub battery_percent: i32,
    pub charging: bool,
    pub favourite: bool,
    /// "#rrggbb".
    pub accent: String,
    /// -1 when there is no queue.
    pub queue_position: i32,
    pub queue_count: i32,
    pub queue_revision: u32,
    pub scanning: bool,
    pub scan_count: u32,
    pub track_count: u32,
    pub sort_desc: u32,
    pub sort_added: u32,
    pub artist_by_album: bool,
    pub favourites_reversed: bool,
    pub display_position: i32,
    pub display_count: i32,
    pub favourites_revision: u32,
    pub playlists_revision: u32,
    pub history_revision: i64,
}

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub enum Kind {
    #[default]
    None,
    Play,
    Pause,
    Toggle,
    Stop,
    Next,
    Prev,
    /// arg: seconds from the start.
    Seek,
    /// arg: 0..100.
    Volume,
    /// arg: a [`mode`].
    Mode,
    /// The track in `path`, picked from `list`/`value`.
    PlayPath,
    Scan,
    /// arg: 1 star, 0 unstar, -1 toggle; `path` says which.
    Favourite,
    /// arg: entry of the current queue to jump to.
    QueueIndex,
    /// `list`/`value` say which, `arg` how ([`play_how`]).
    PlayAll,
    QueueNext,
    FavouritesAdd,
    FavouritesRemove,
    PlaylistAdd,
    PlaylistRemove,
    /// `paths` are queue indices as text.
    QueueRemove,
    /// `arg` moved to `arg2`.
    QueueMove,
    /// History entry `id` after the track playing, and played.
    HistoryPlay,
    /// History entry `id` put in at slot `arg`.
    HistoryInsert,
}

#[derive(Clone, Debug, Default, PartialEq)]
pub struct Command {
    pub kind: Kind,
    pub arg: i32,
    pub path: String,
    pub list: i32,
    pub value: String,
    /// The selection commands' tracks.
    pub paths: Vec<String>,
    pub arg2: i32,
    pub id: i64,
    pub revision: u32,
    pub has_revision: bool,
}

/// Where a track sits on its record (`library/folderorder.h`).
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct Place {
    pub album: u16,
    pub disc: u16,
    /// 0 when unknown.
    pub track: u16,
}

/// By album, disc, track; every known place before every unknown one;
/// Equal when the places do not decide.
pub fn place_cmp(a: &Place, b: &Place) -> std::cmp::Ordering {
    use std::cmp::Ordering::*;
    let (ka, kb) = (a.track > 0, b.track > 0);
    if ka != kb {
        return if ka { Less } else { Greater };
    }
    if !ka {
        return Equal;
    }
    (a.album, a.disc, a.track).cmp(&(b.album, b.disc, b.track))
}

/// What sonixlink asks of modules not ported yet.
#[derive(Clone, Copy)]
pub struct Hooks {
    /// albumart_load_for_file: the artwork bytes, None when there is none or
    /// the card faulted under the read.
    pub load_art: fn(&str) -> Option<Vec<u8>>,
    /// folderorder_places(folder, names, read_tags=true).
    pub places: fn(&str, &[String]) -> Vec<Place>,
}

static HOOKS: Mutex<Hooks> = Mutex::new(Hooks { load_art: |_| None, places: |_, n| vec![Place::default(); n.len()] });

pub fn set_hooks(h: Hooks) {
    *HOOKS.lock().unwrap_or_else(|e| e.into_inner()) = h;
}

fn hooks() -> Hooks {
    *HOOKS.lock().unwrap_or_else(|e| e.into_inner())
}

/// playlist_is_junk_name: what a desktop scatters over a card.
pub fn is_junk_name(name: &str) -> bool {
    if name.is_empty() || name.starts_with("._") {
        return true;
    }
    const JUNK: &[&str] = &[".DS_Store", "__MACOSX", ".Spotlight-V100", ".Trashes", ".fseventsd", "$RECYCLE.BIN", "System Volume Information"];
    JUNK.iter().any(|j| j.eq_ignore_ascii_case(name))
}

// ---------------------------------------------------------------------------
// shared state
// ---------------------------------------------------------------------------

struct Window {
    paths: Vec<String>,
    first: i32,
    total: i32,
    position: i32,
    revision: u32,
    wanted: i32,
}

struct Shared {
    enabled: bool,
    peer: String,
    address: String,
    last_seen: Option<Instant>,
    db_path: String,
    thumbs_path: String,
    card_root: String,
    device_name: String,
    state: State,
    queue: std::collections::VecDeque<Command>,
    pending_path: String,
    pending_links: Vec<OwnedFd>,
    window: Window,
}

static S: Mutex<Shared> = Mutex::new(Shared {
    enabled: false,
    peer: String::new(),
    address: String::new(),
    last_seen: None,
    db_path: String::new(),
    thumbs_path: String::new(),
    card_root: String::new(),
    device_name: String::new(),
    state: State {
        play_state: 0,
        play_mode: 0,
        volume: 0,
        progress_secs: 0,
        duration_secs: 0,
        title: String::new(),
        artist: String::new(),
        album: String::new(),
        album_artist: String::new(),
        path: String::new(),
        sample_rate: 0,
        bitrate: 0,
        bits: 0,
        lossless: false,
        battery_percent: 0,
        charging: false,
        favourite: false,
        accent: String::new(),
        queue_position: 0,
        queue_count: 0,
        queue_revision: 0,
        scanning: false,
        scan_count: 0,
        track_count: 0,
        sort_desc: 0,
        sort_added: 0,
        artist_by_album: false,
        favourites_reversed: false,
        display_position: 0,
        display_count: 0,
        favourites_revision: 0,
        playlists_revision: 0,
        history_revision: 0,
    },
    queue: std::collections::VecDeque::new(),
    pending_path: String::new(),
    pending_links: Vec::new(),
    window: Window { paths: Vec::new(), first: 0, total: 0, position: 0, revision: 0, wanted: -1 },
});

static VERBOSE: AtomicBool = AtomicBool::new(false);
static WORKER: AtomicBool = AtomicBool::new(false);

fn st() -> MutexGuard<'static, Shared> {
    S.lock().unwrap_or_else(|e| e.into_inner())
}

/// At most `max - 1` bytes, cut on a character boundary (snprintf's limit).
fn cut(s: &str, max: usize) -> String {
    if s.len() < max {
        return s.to_string();
    }
    let mut n = max.saturating_sub(1);
    while n > 0 && !s.is_char_boundary(n) {
        n -= 1;
    }
    s[..n].to_string()
}

fn push(cmd: Command) {
    let mut s = st();
    if s.queue.len() < CMD_QUEUE_LEN {
        if !cmd.path.is_empty() {
            // Kept as well for take_path(), which predates commands carrying their own.
            s.pending_path = cmd.path.clone();
        }
        s.queue.push_back(cmd);
    }
}

fn push_list(kind: Kind, arg: i32, path: &str, list: i32, value: &str) {
    push(Command { kind, arg, path: cut(path, PATH_MAX), list, value: cut(value, TEXT_MAX), ..Default::default() });
}

fn push_simple(kind: Kind, arg: i32) {
    push_list(kind, arg, "", list::ALL, "");
}

/// The next command, oldest first.
pub fn take_command() -> Option<Command> {
    st().queue.pop_front()
}

/// The track the last path command asked for.
pub fn take_path() -> String {
    st().pending_path.clone()
}

/// `paths` holds entries from queue position `first`; `total` is the queue's
/// length, `position` where playback sits.
pub fn publish_queue(total: i32, position: i32, first: i32, paths: &[String], revision: u32) {
    let paths: Vec<String> = paths.iter().take(QUEUE_WINDOW).cloned().collect();
    let mut s = st();
    let w = &mut s.window;
    w.paths = paths;
    w.first = first.max(0);
    w.total = total.max(0);
    w.position = position;
    w.revision = revision;
}

/// The start of the stretch the phone asked for last, or -1.
pub fn queue_wanted() -> i32 {
    st().window.wanted
}

/// A fresh picture of the player; call it on a timer.
pub fn publish(state: &State) {
    let new_track = {
        let mut s = st();
        let new_track = s.state.path != state.path;
        s.state = state.clone();
        new_track
    };
    if new_track {
        art_prepare_for(&state.path);
    }
}

/// A connected Bluetooth link, served like a client but kept open; closed
/// at once when the service is off.
pub fn adopt_link(fd: OwnedFd) {
    let mut s = st();
    if s.enabled && s.pending_links.len() < PENDING_LINKS {
        s.pending_links.push(fd);
    }
}

pub fn is_connected() -> bool {
    st().last_seen.is_some_and(|t| t.elapsed().as_millis() < PEER_ALIVE_MS)
}

pub fn peer() -> String {
    st().peer.clone()
}

pub fn address() -> String {
    st().address.clone()
}

pub fn set_db_path(path: &str) {
    st().db_path = path.to_string();
}

pub fn set_card_root(path: &str) {
    let mut p = path.to_string();
    while p.len() > 1 && p.ends_with('/') {
        p.pop();
    }
    st().card_root = p;
}

pub fn set_thumbs_path(path: &str) {
    st().thumbs_path = path.to_string();
}

pub fn enabled() -> bool {
    st().enabled
}

/// Remembered across reboots in [wireless] sonixlink.
pub fn set_enabled(on: bool) {
    st().enabled = on;
    let mut c = config::main();
    c.set_int("wireless", "sonixlink", on as i64);
    c.save();
}

fn read_device_name() -> String {
    let path = format!("{}/bt_name", crate::core::respath::RESOURCE_DIR);
    let first = std::fs::read_to_string(path).ok().and_then(|t| t.split(['\r', '\n']).next().map(str::to_string)).unwrap_or_default();
    if first.is_empty() {
        DEFAULT_NAME.into()
    } else {
        cut(&first, 128)
    }
}

/// The Wi-Fi module's answer first, the interface list as the fallback.
fn local_address() -> Option<String> {
    let status = crate::net::wifi::status();
    if !status.ip.is_empty() {
        return Some(status.ip);
    }
    let mut list: *mut libc::ifaddrs = std::ptr::null_mut();
    if unsafe { libc::getifaddrs(&mut list) } != 0 {
        return None;
    }
    let mut found = None;
    let mut it = list;
    while !it.is_null() && found.is_none() {
        let a = unsafe { &*it };
        it = a.ifa_next;
        if a.ifa_addr.is_null() || unsafe { (*a.ifa_addr).sa_family } as i32 != libc::AF_INET {
            continue;
        }
        let flags = a.ifa_flags as i32;
        if flags & libc::IFF_UP == 0 || flags & libc::IFF_LOOPBACK != 0 {
            continue;
        }
        let sin = unsafe { &*(a.ifa_addr as *const libc::sockaddr_in) };
        found = Some(Ipv4Addr::from(u32::from_be(sin.sin_addr.s_addr)).to_string());
    }
    unsafe { libc::freeifaddrs(list) };
    found
}

// ---------------------------------------------------------------------------
// JSON
// ---------------------------------------------------------------------------

/// The five characters JSON insists on and anything below a space escaped;
/// UTF-8 goes through.
fn json_str(j: &mut String, text: &str) {
    j.push('"');
    for ch in text.chars() {
        match ch {
            '"' => j.push_str("\\\""),
            '\\' => j.push_str("\\\\"),
            '\n' => j.push_str("\\n"),
            '\r' => j.push_str("\\r"),
            '\t' => j.push_str("\\t"),
            c if (c as u32) < 0x20 => j.push_str(&format!("\\u{:04x}", c as u32)),
            c => j.push(c),
        }
    }
    j.push('"');
}

fn json_field(j: &mut String, name: &str, value: &str, comma: bool) {
    j.push('"');
    j.push_str(name);
    j.push_str("\":");
    json_str(j, value);
    if comma {
        j.push(',');
    }
}

// ---------------------------------------------------------------------------
// one client
// ---------------------------------------------------------------------------

struct Client {
    fd: OwnedFd,
    request: Vec<u8>,
    /// Headers, and the body when it is not a file.
    out: Vec<u8>,
    sent: usize,
    file: Option<File>,
    file_left: i64,
    opened: Instant,
    /// A Bluetooth link: a finished reply readies it for the next request.
    persistent: bool,
    body_want: usize,
    body: Vec<u8>,
}

impl Client {
    fn new(fd: OwnedFd, persistent: bool) -> Client {
        Client { fd, request: Vec::new(), out: Vec::new(), sent: 0, file: None, file_left: 0, opened: Instant::now(), persistent, body_want: 0, body: Vec::new() }
    }

    fn connection_header(&self) -> &'static str {
        if self.persistent {
            "Connection: keep-alive\r\n\r\n"
        } else {
            "Connection: close\r\n\r\n"
        }
    }

    fn busy(&self) -> bool {
        self.out.len() > self.sent || self.file.is_some()
    }

    fn head(&mut self, status: &str, ctype: &str, len: u64, extra: &str) {
        let h = format!(
            "HTTP/1.1 {status}\r\nContent-Type: {ctype}\r\nContent-Length: {len}\r\n{extra}Access-Control-Allow-Origin: *\r\n{}",
            self.connection_header()
        );
        self.out.extend_from_slice(h.as_bytes());
    }

    fn reply_raw(&mut self, status: &str, ctype: &str, body: &[u8]) {
        self.head(status, ctype, body.len() as u64, "");
        self.out.extend_from_slice(body);
    }

    fn reply_json(&mut self, json: String) {
        self.out.clear();
        self.reply_raw("200 OK", "application/json; charset=utf-8", json.as_bytes());
    }

    fn reply_status(&mut self, status: &str, message: &str) {
        self.reply_raw(status, "text/plain; charset=utf-8", message.as_bytes());
    }

    fn send_file(&mut self, f: File, ctype: &str, size: i64, extra: &str) {
        self.head("200 OK", ctype, size as u64, extra);
        self.file = Some(f);
        self.file_left = size;
    }

    /// A reply has gone out whole: false when the connection is to close.
    fn done(&mut self) -> bool {
        if !self.persistent {
            return false;
        }
        self.file = None;
        self.file_left = 0;
        self.out.clear();
        self.body.clear();
        self.body_want = 0;
        self.sent = 0;
        self.request.clear();
        self.opened = Instant::now();
        true
    }
}

// ---------------------------------------------------------------------------
// the routes
// ---------------------------------------------------------------------------

fn mode_name(m: i32) -> &'static str {
    match m {
        mode::REPEAT_ALL => "repeat_all",
        mode::REPEAT_ONE => "repeat_one",
        mode::SHUFFLE => "shuffle",
        mode::SHUFFLE_REPEAT => "shuffle_repeat",
        _ => "normal",
    }
}

fn mode_from_name(name: &str) -> Option<i32> {
    Some(match name {
        "repeat_all" => mode::REPEAT_ALL,
        "repeat_one" => mode::REPEAT_ONE,
        "shuffle" => mode::SHUFFLE,
        "shuffle_repeat" => mode::SHUFFLE_REPEAT,
        "normal" | "off" => mode::NORMAL,
        _ => return None,
    })
}

fn list_from_name(name: &str) -> Option<i32> {
    Some(match name {
        "" | "all" => list::ALL,
        "album" => list::ALBUM,
        "artist" => list::ARTIST,
        "album_artist" => list::ALBUM_ARTIST,
        "genre" => list::GENRE,
        "favourites" => list::FAVOURITES,
        "playlist" => list::PLAYLIST,
        "queue" => list::QUEUE,
        "albums" => list::ALBUMS,
        "folder" => list::FOLDER,
        _ => return None,
    })
}

fn state_copy() -> State {
    st().state.clone()
}

fn db_path() -> String {
    st().db_path.clone()
}

/// Size and mtime of the index, when it is a regular file.
fn file_stat(path: &str) -> Option<(i64, i64)> {
    use std::os::unix::fs::MetadataExt;
    let m = std::fs::metadata(path).ok().filter(|m| !path.is_empty() && m.is_file())?;
    Some((m.size() as i64, m.mtime()))
}

// --- content fingerprints: a hash of what the phone reads, row order not counting

const FNV_OFFSET: u64 = 0xcbf29ce484222325;
const FNV_PRIME: u64 = 0x100000001b3;

fn fnv(mut h: u64, data: &[u8]) -> u64 {
    for &b in data {
        h ^= b as u64;
        h = h.wrapping_mul(FNV_PRIME);
    }
    h
}

/// Every row of one query folded into (sum, rows); false when it could not run.
fn hash_rows(db: &Db, sql: &str, sum: &mut u64, rows: &mut u64) -> bool {
    let Some(mut s) = db.prepare(sql) else { return false };
    let columns = s.column_count();
    let rc = loop {
        match s.step() {
            Step::Row => {}
            other => break other,
        }
        let mut h = FNV_OFFSET;
        for i in 0..columns {
            let t = s.column_type(i);
            h = fnv(h, &[t as u8]);
            match t {
                1 => h = fnv(h, &s.i64(i).to_ne_bytes()),
                2 => h = fnv(h, &s.double(i).to_ne_bytes()),
                3 | 4 => h = fnv(h, s.blob(i)),
                _ => {}
            }
        }
        *sum = sum.wrapping_add(h);
        *rows += 1;
    };
    rc == Step::Done
}

fn hash_index(path: &str) -> Option<u64> {
    let db = Db::open_readonly(path).ok()?;
    db.busy_timeout(1000);
    const TABLES: &[&str] = &["MEDIA_TABLE", "ALBUM_TABLE", "ALBUM_GROUP_TABLE", "ARTIST_TABLE", "ALBUM_ARTIST_TABLE", "GENRE_TABLE", "ARTIST_LINK", "ALBUM_ARTIST_LINK", "GENRE_LINK"];
    let mut total = FNV_OFFSET;
    for t in TABLES {
        let (mut sum, mut rows) = (0u64, 0u64);
        // A table missing from an older card is empty, not an error.
        hash_rows(&db, &format!("SELECT * FROM {t}"), &mut sum, &mut rows);
        total = fnv(total, &sum.to_ne_bytes());
        total = fnv(total, &rows.to_ne_bytes());
    }
    // The playlists, name included, so a rename counts.
    let mut names = db.prepare("SELECT name FROM sqlite_master WHERE type='table' AND substr(name,1,4)='M3U_' ORDER BY name")?;
    while names.step() == Step::Row {
        let Some(name) = names.text(0).filter(|n| !n.contains('"')) else { continue };
        let (mut sum, mut rows) = (0u64, 0u64);
        hash_rows(&db, &format!("SELECT * FROM \"{}\"", cut(&name, 301)), &mut sum, &mut rows);
        total = fnv(total, name.as_bytes());
        total = fnv(total, &sum.to_ne_bytes());
        total = fnv(total, &rows.to_ne_bytes());
    }
    Some(total)
}

fn hash_thumbs(path: &str) -> Option<u64> {
    let db = Db::open_readonly(path).ok()?;
    db.busy_timeout(1000);
    let (mut sum, mut rows) = (0u64, 0u64);
    let ok = hash_rows(&db, "SELECT key FROM thumbs", &mut sum, &mut rows);
    let total = fnv(fnv(FNV_OFFSET, &sum.to_ne_bytes()), &rows.to_ne_bytes());
    ok.then_some(total)
}

#[derive(Default)]
struct Print {
    path: String,
    size: i64,
    mtime: i64,
    text: String,
}

/// Worker thread only; kept against size and mtime, the hash takes a while.
static PRINTS: Mutex<(Option<Print>, Option<Print>)> = Mutex::new((None, None));

fn fingerprint(index: bool, path: &str, size: i64, mtime: i64) -> String {
    let mut p = PRINTS.lock().unwrap_or_else(|e| e.into_inner());
    let slot = if index { &mut p.0 } else { &mut p.1 };
    let cache = slot.get_or_insert_with(Print::default);
    if cache.path == path && cache.size == size && cache.mtime == mtime && !cache.text.is_empty() {
        return cache.text.clone();
    }
    let began = Instant::now();
    let Some(h) = (if index { hash_index(path) } else { hash_thumbs(path) }) else {
        cache.text.clear();
        return String::new();
    };
    *cache = Print { path: path.to_string(), size, mtime, text: format!("{h:016x}") };
    if VERBOSE.load(Relaxed) {
        crate::log_info!("sonixlink: fingerprint of {path} is {} ({} ms)", cache.text, began.elapsed().as_millis());
    }
    cache.text.clone()
}

fn sort_field(j: &mut String, s: &State) {
    j.push_str(&format!(
        "\"sort\":{{\"desc\":{},\"added\":{},\"artist_by_album\":{},\"favourites_reversed\":{}}},",
        s.sort_desc, s.sort_added, s.artist_by_album, s.favourites_reversed
    ));
}

fn accent(s: &State) -> &str {
    if s.accent.is_empty() {
        ACCENT_DEFAULT
    } else {
        &s.accent
    }
}

fn route_info(c: &mut Client) {
    let s = state_copy();
    let path = db_path();
    let db = file_stat(&path);
    let (size, mtime) = db.unwrap_or((0, 0));
    let mut j = String::from("{");
    json_field(&mut j, "name", &st().device_name.clone(), true);
    json_field(&mut j, "model", "HiBy R3 Pro II", true);
    json_field(&mut j, "firmware", &crate::device::sysinfo::versions().os_version, true);
    json_field(&mut j, "serial", crate::device::sysinfo::serial_number(), true);
    j.push_str(&format!("\"api\":1,\"port\":{PORT},\"tracks\":{},\"scanning\":{},", s.track_count, s.scanning));
    sort_field(&mut j, &s);
    j.push_str(&format!("\"db_available\":{},\"db_size\":{size},\"db_mtime\":{mtime},", db.is_some()));
    if db.is_some() && !s.scanning {
        json_field(&mut j, "db_hash", &fingerprint(true, &path, size, mtime), true);
    }
    let thumbs = st().thumbs_path.clone();
    let covers = file_stat(&thumbs).filter(|&(sz, _)| sz > 0);
    let (covers_size, covers_mtime) = covers.unwrap_or((0, 0));
    if covers.is_some() {
        json_field(&mut j, "covers_hash", &fingerprint(false, &thumbs, covers_size, covers_mtime), true);
    }
    json_field(&mut j, "accent", accent(&s), true);
    j.push_str(&format!("\"covers_available\":{},\"covers_size\":{covers_size},\"covers_mtime\":{covers_mtime}}}", covers.is_some()));
    c.reply_json(j);
}

fn route_state(c: &mut Client) {
    let s = state_copy();
    let mut j = format!("{{\"state\":{},", s.play_state);
    json_field(&mut j, "mode", mode_name(s.play_mode), true);
    j.push_str(&format!("\"volume\":{},\"position\":{},\"duration\":{},", s.volume, s.progress_secs, s.duration_secs));
    json_field(&mut j, "title", &s.title, true);
    json_field(&mut j, "artist", &s.artist, true);
    json_field(&mut j, "album", &s.album, true);
    json_field(&mut j, "album_artist", &s.album_artist, true);
    json_field(&mut j, "path", &s.path, true);
    j.push_str(&format!(
        "\"sample_rate\":{},\"bitrate\":{},\"bits\":{},\"lossless\":{},\"battery\":{},\"charging\":{},\"favourite\":{},",
        s.sample_rate, s.bitrate, s.bits, s.lossless, s.battery_percent, s.charging, s.favourite
    ));
    json_field(&mut j, "accent", accent(&s), true);
    sort_field(&mut j, &s);
    j.push_str(&format!(
        "\"queue_position\":{},\"queue_count\":{},\"queue_revision\":{},\"display_position\":{},\"display_count\":{},\"favourites_revision\":{},\"playlists_revision\":{},\"history_revision\":{},\"scanning\":{},\"scan_count\":{},\"tracks\":{}}}",
        s.queue_position, s.queue_count, s.queue_revision, s.display_position, s.display_count, s.favourites_revision, s.playlists_revision, s.history_revision, s.scanning, s.scan_count, s.track_count
    ));
    c.reply_json(j);
}

/// Refused while a scan rewrites the file: half a database is worse than none.
fn route_db(c: &mut Client) {
    if state_copy().scanning {
        return c.reply_status("503 Service Unavailable", "scanning");
    }
    let path = db_path();
    let Some((size, mtime)) = file_stat(&path) else { return c.reply_status("404 Not Found", "no database") };
    let Ok(f) = File::open(&path) else { return c.reply_status("500 Internal Server Error", "cannot open the database") };
    c.send_file(f, "application/vnd.sqlite3", size, &format!("X-Sonix-Db-Mtime: {mtime}\r\n"));
    crate::log_info!("sonixlink: sending the database, {size} bytes");
}

/// One query parameter's value, unescaped, at most `max - 1` bytes.
pub fn query_value(query: &str, key: &str, max: usize) -> Option<String> {
    for pair in query.split('&') {
        let Some(value) = pair.strip_prefix(key).and_then(|r| r.strip_prefix('=')) else { continue };
        let v = value.as_bytes();
        let mut out = Vec::new();
        let mut i = 0;
        while i < v.len() && out.len() + 1 < max {
            if v[i] == b'%' && i + 2 < v.len() && v[i + 1].is_ascii_hexdigit() && v[i + 2].is_ascii_hexdigit() {
                let hex = |b: u8| (b as char).to_digit(16).unwrap_or(0) as u8;
                out.push(hex(v[i + 1]) << 4 | hex(v[i + 2]));
                i += 3;
                continue;
            }
            out.push(if v[i] == b'+' { b' ' } else { v[i] });
            i += 1;
        }
        return Some(String::from_utf8_lossy(&out).into_owned());
    }
    None
}

fn qv(query: &str, key: &str, max: usize) -> String {
    query_value(query, key, max).unwrap_or_default()
}

/// C's atoi: leading blanks, a sign, digits; 0 when none.
fn atoi(s: &str) -> i64 {
    let t = s.trim_start();
    let (neg, digits) = match t.as_bytes().first() {
        Some(b'-') => (true, &t[1..]),
        Some(b'+') => (false, &t[1..]),
        _ => (false, t),
    };
    let end = digits.bytes().position(|b| !b.is_ascii_digit()).unwrap_or(digits.len());
    let n: i64 = digits[..end].parse().unwrap_or(0);
    if neg {
        -n
    } else {
        n
    }
}

/// The paths in a request's body, one a line.
fn body_paths(c: &Client) -> Vec<String> {
    let mut out = Vec::new();
    for line in c.body.split(|&b| b == b'\n') {
        if out.len() >= BODY_PATHS_MAX {
            break;
        }
        let line = line.strip_suffix(b"\r").unwrap_or(line);
        if !line.is_empty() && line.len() < PATH_MAX {
            out.push(String::from_utf8_lossy(line).into_owned());
        }
    }
    out
}

fn route_command(c: &mut Client, query: &str) {
    let what = qv(query, "do", 32);
    let value = qv(query, "value", PATH_MAX);
    let number = if value.is_empty() { 0 } else { atoi(&value) as i32 };
    match what.as_str() {
        "play" => push_simple(Kind::Play, 0),
        "pause" => push_simple(Kind::Pause, 0),
        "toggle" => push_simple(Kind::Toggle, 0),
        "stop" => push_simple(Kind::Stop, 0),
        "next" => push_simple(Kind::Next, 0),
        "prev" => push_simple(Kind::Prev, 0),
        "seek" => push_simple(Kind::Seek, number),
        "volume" => push_simple(Kind::Volume, number.clamp(0, 100)),
        "mode" => {
            let Some(m) = mode_from_name(&value) else { return c.reply_status("400 Bad Request", "unknown mode") };
            push_simple(Kind::Mode, m);
        }
        "play_path" => {
            let path = qv(query, "path", PATH_MAX);
            if path.is_empty() {
                return c.reply_status("400 Bad Request", "no path");
            }
            // Where it was picked from: otherwise every track queues the library.
            let Some(l) = list_from_name(&qv(query, "list", 32)) else { return c.reply_status("400 Bad Request", "unknown list") };
            push_list(Kind::PlayPath, 0, &path, l, &qv(query, "value", TEXT_MAX));
        }
        "favourite" => {
            let path = qv(query, "path", PATH_MAX);
            if path.is_empty() {
                return c.reply_status("400 Bad Request", "no path");
            }
            let want = match value.as_str() {
                "1" | "true" => 1,
                "0" | "false" => 0,
                _ => -1, // a tapped star toggles
            };
            push_list(Kind::Favourite, want, &path, list::ALL, "");
        }
        "queue_index" => push_simple(Kind::QueueIndex, number),
        "play_all" => {
            let l = list_from_name(&qv(query, "list", 32));
            let Some(l) = l.filter(|&l| l != list::QUEUE && l != list::FOLDER) else { return c.reply_status("400 Bad Request", "unknown list") };
            let arg = match qv(query, "how", 16).as_str() {
                "shuffle" => play_how::SHUFFLE,
                "random" => play_how::RANDOM_TO_QUEUE,
                _ => play_how::SEQUENCE,
            };
            push_list(Kind::PlayAll, arg, "", l, &value);
        }
        "queue_next" | "favourites_add" | "favourites_remove" | "playlist_add" | "playlist_remove" => {
            let to_playlist = what.starts_with("playlist_");
            if to_playlist && value.is_empty() {
                return c.reply_status("400 Bad Request", "no playlist");
            }
            // A longer name would reach the playlist code cut, as another playlist.
            if to_playlist && value.len() >= TEXT_MAX {
                return c.reply_status("400 Bad Request", "playlist name too long");
            }
            let paths = body_paths(c);
            if paths.is_empty() {
                return c.reply_status("400 Bad Request", "no paths");
            }
            let kind = match what.as_str() {
                "queue_next" => Kind::QueueNext,
                "favourites_add" => Kind::FavouritesAdd,
                "favourites_remove" => Kind::FavouritesRemove,
                "playlist_add" => Kind::PlaylistAdd,
                _ => Kind::PlaylistRemove,
            };
            push(Command { kind, value: cut(&value, TEXT_MAX), paths, ..Default::default() });
        }
        "queue_remove" | "queue_move" | "history_play" | "history_insert" => {
            let mut cmd = Command::default();
            if let Some(rev) = query_value(query, "rev", 32).filter(|r| !r.is_empty()) {
                cmd.revision = atoi(&rev) as u32;
                cmd.has_revision = true;
            }
            if what == "queue_remove" {
                cmd.kind = Kind::QueueRemove;
                cmd.paths = body_paths(c);
                if cmd.paths.is_empty() {
                    return c.reply_status("400 Bad Request", "no entries");
                }
            } else if what == "queue_move" {
                let (from, to) = (qv(query, "from", 16), qv(query, "to", 16));
                if from.is_empty() || to.is_empty() {
                    return c.reply_status("400 Bad Request", "from and to");
                }
                cmd.kind = Kind::QueueMove;
                cmd.arg = atoi(&from) as i32;
                cmd.arg2 = atoi(&to) as i32;
            } else {
                let id = qv(query, "id", 32);
                if id.is_empty() {
                    return c.reply_status("400 Bad Request", "which entry?");
                }
                cmd.id = atoi(&id);
                cmd.kind = Kind::HistoryPlay;
                if what == "history_insert" {
                    let at = qv(query, "at", 16);
                    if at.is_empty() {
                        return c.reply_status("400 Bad Request", "where?");
                    }
                    cmd.kind = Kind::HistoryInsert;
                    cmd.arg = atoi(&at) as i32;
                }
            }
            push(cmd);
        }
        "scan" => push_simple(Kind::Scan, 0),
        _ => return c.reply_status("400 Bad Request", "unknown command"),
    }
    if VERBOSE.load(Relaxed) {
        crate::log_info!("sonixlink: command {what} {value}");
    }
    c.reply_status("200 OK", "ok");
}

/// The artwork file the scan wrote down, sent as it is.
fn route_cover(c: &mut Client, query: &str) {
    let path = qv(query, "path", PATH_MAX);
    if path.is_empty() {
        return c.reply_status("400 Bad Request", "no path");
    }
    let Some((size, _)) = file_stat(&path).filter(|&(s, _)| s > 0 && s <= 8 * 1024 * 1024) else { return c.reply_status("404 Not Found", "no cover") };
    let Ok(f) = File::open(&path) else { return c.reply_status("404 Not Found", "no cover") };
    let png = path.len() > 4 && path.as_bytes()[path.len() - 4..].eq_ignore_ascii_case(b".png");
    c.send_file(f, if png { "image/png" } else { "image/jpeg" }, size, "");
}

/// The window as published, or with `from` the stretch the phone wants:
/// "pending" until the interface's next pump has published it.
fn route_queue(c: &mut Client, query: &str) {
    let from = query_value(query, "from", 16).filter(|f| !f.is_empty()).map(|f| (atoi(&f) as i32).max(0));
    let mut s = st();
    let w = &mut s.window;
    let mut pending = false;
    if let Some(from) = from {
        w.wanted = from;
        pending = from < w.total && w.first != from;
    }
    let mut j = format!("{{\"count\":{},\"position\":{},\"revision\":{},\"pending\":{},", w.total, w.position, w.revision, pending);
    let (first, paths): (i32, &[String]) = if pending { (from.unwrap_or(0), &[]) } else { (w.first, &w.paths) };
    j.push_str(&format!("\"first\":{first},\"paths\":["));
    for (i, p) in paths.iter().enumerate() {
        if i > 0 {
            j.push(',');
        }
        json_str(&mut j, p);
    }
    j.push_str("]}");
    drop(s);
    c.reply_json(j);
}

fn open_index() -> Option<Db> {
    let path = db_path();
    if path.is_empty() {
        return None;
    }
    let db = Db::open_readonly(&path).ok()?;
    db.busy_timeout(1000);
    Some(db)
}

/// Read live, so a star just set shows without the next index download.
fn route_favourites(c: &mut Client) {
    let mut j = String::from("{\"favourites\":[");
    let path = db_path();
    if let Some(db) = Db::open_readonly(&path).ok().filter(|_| !path.is_empty()) {
        if let Some(mut s) = db.prepare("SELECT path,name,artist FROM FAVOURITES ORDER BY added_at DESC") {
            let mut first = true;
            while s.step() == Step::Row {
                let p = s.text_or_empty(0);
                if p.is_empty() {
                    continue;
                }
                j.push_str(if first { "{" } else { ",{" });
                first = false;
                json_field(&mut j, "path", &p, true);
                json_field(&mut j, "name", &s.text_or_empty(1), true);
                json_field(&mut j, "artist", &s.text_or_empty(2), false);
                j.push('}');
            }
        };
    }
    j.push_str("]}");
    c.reply_json(j);
}

/// The latest entries, oldest first, with the title written down at the time.
fn route_history(c: &mut Client, query: &str) {
    let limit = query_value(query, "limit", 16).filter(|l| !l.is_empty()).map_or(HISTORY_DEFAULT_LIMIT, |l| atoi(&l).clamp(1, HISTORY_MAX_LIMIT as i64) as i32);
    let s = state_copy();
    let mut j = format!("{{\"revision\":{},\"items\":[", s.history_revision);
    if let Some(db) = open_index() {
        if let Some(mut q) = db.prepare("SELECT id, path, name, artist, played_at FROM (SELECT * FROM PLAY_HISTORY ORDER BY id DESC LIMIT ?1) ORDER BY id") {
            q.bind_int(1, limit);
            let mut first = true;
            while q.step() == Step::Row {
                let p = q.text_or_empty(1);
                if p.is_empty() {
                    continue;
                }
                j.push_str(if first { "{" } else { ",{" });
                first = false;
                j.push_str(&format!("\"id\":{},", q.i64(0)));
                json_field(&mut j, "path", &p, true);
                json_field(&mut j, "title", &q.text_or_empty(2), true);
                json_field(&mut j, "artist", &q.text_or_empty(3), true);
                j.push_str(&format!("\"played_at\":{}}}", q.i64(4)));
            }
        };
    }
    j.push_str("]}");
    c.reply_json(j);
}

/// Names with their track counts, read live.
fn route_playlists(c: &mut Client) {
    let s = state_copy();
    let mut j = format!("{{\"revision\":{},\"playlists\":[", s.playlists_revision);
    if let Some(db) = open_index() {
        if let Some(mut names) = db.prepare("SELECT name FROM sqlite_master WHERE type='table' AND name LIKE 'M3U\\_%' ESCAPE '\\' ORDER BY name") {
            let mut first = true;
            while names.step() == Step::Row {
                let Some(table) = names.text(0).filter(|t| t.len() > 4 && !t.contains('"')) else { continue };
                let mut count = 0;
                if let Some(mut q) = db.prepare(&format!("SELECT COUNT(*) FROM \"{}\" WHERE present<>0", cut(&table, 301))) {
                    if q.step() == Step::Row {
                        count = q.int(0);
                    }
                }
                j.push_str(if first { "{" } else { ",{" });
                first = false;
                json_field(&mut j, "name", &table[4..], true);
                j.push_str(&format!("\"count\":{count}}}"));
            }
        };
    }
    j.push_str("]}");
    c.reply_json(j);
}

/// One playlist's tracks in its order (only those on the card).
fn route_playlist(c: &mut Client, query: &str) {
    let name = qv(query, "name", 300);
    if name.is_empty() || name.contains('"') {
        return c.reply_status("400 Bad Request", "which playlist?");
    }
    let mut j = String::from("{");
    json_field(&mut j, "name", &name, true);
    j.push_str("\"tracks\":[");
    if let Some(db) = open_index() {
        if let Some(mut q) = db.prepare(&format!("SELECT path,title,artist FROM \"M3U_{name}\" WHERE present<>0 ORDER BY idx")) {
            let mut first = true;
            while q.step() == Step::Row {
                let p = q.text_or_empty(0);
                if p.is_empty() {
                    continue;
                }
                j.push_str(if first { "{" } else { ",{" });
                first = false;
                json_field(&mut j, "path", &p, true);
                json_field(&mut j, "title", &q.text_or_empty(1), true);
                json_field(&mut j, "artist", &q.text_or_empty(2), false);
                j.push('}');
            }
        };
    }
    j.push_str("]}");
    c.reply_json(j);
}

/// The player's own thumbnail cache (gui/cover.c), sent as it stands.
fn route_covers(c: &mut Client) {
    let path = st().thumbs_path.clone();
    let Some((size, mtime)) = file_stat(&path).filter(|&(s, _)| s > 0) else { return c.reply_status("404 Not Found", "no thumbnails yet") };
    let Ok(f) = File::open(&path) else { return c.reply_status("500 Internal Server Error", "cannot open the thumbnails") };
    c.send_file(f, "application/vnd.sqlite3", size, &format!("X-Sonix-Covers-Mtime: {mtime}\r\n"));
    crate::log_info!("sonixlink: sending the thumbnails, {size} bytes");
}

// --- thumbnails one at a time: the connection stays open between requests

static THUMBS_DB: Mutex<Option<(String, Db)>> = Mutex::new(None);

fn with_thumbs<R>(f: impl FnOnce(&Db) -> Option<R>) -> Result<Option<R>, ()> {
    let path = st().thumbs_path.clone();
    if path.is_empty() {
        return Err(());
    }
    let mut t = THUMBS_DB.lock().unwrap_or_else(|e| e.into_inner());
    if t.as_ref().map_or(true, |(p, _)| *p != path) {
        *t = None;
        let db = Db::open_readonly(&path).map_err(|_| ())?;
        // The interface writes this file while lists draw.
        db.busy_timeout(1000);
        let _ = db.exec("PRAGMA cache_size=-64");
        *t = Some((path, db));
    }
    let r = f(&t.as_ref().unwrap().1);
    if r.is_none() {
        *t = None; // the file may have been replaced under the connection
    }
    Ok(r)
}

/// Every key, 8 bytes little-endian each.
fn route_thumbkeys(c: &mut Client) {
    let r = with_thumbs(|db| {
        let mut s = db.prepare("SELECT key FROM thumbs")?;
        let mut body = Vec::new();
        while s.step() == Step::Row {
            let Some(key) = s.text(0).filter(|k| k.len() == 16) else { continue };
            let Ok(v) = u64::from_str_radix(&key, 16) else { continue };
            if !key.bytes().all(|b| b.is_ascii_hexdigit()) {
                continue;
            }
            body.extend_from_slice(&v.to_le_bytes());
        }
        Some(body)
    });
    match r {
        Err(()) => c.reply_status("404 Not Found", "no thumbnails yet"),
        Ok(None) => c.reply_status("500 Internal Server Error", "cannot read the thumbnails"),
        Ok(Some(body)) => c.reply_raw("200 OK", "application/octet-stream", &body),
    }
}

/// For each key held: the key, w and h (u16 LE), length (u32 LE), RGB565.
fn route_thumbs(c: &mut Client, query: &str) {
    let list = qv(query, "keys", THUMBS_PER_ASK * 17 + 1);
    if list.is_empty() {
        return c.reply_status("400 Bad Request", "no keys");
    }
    let r = with_thumbs(|db| {
        let mut s = db.prepare("SELECT w,h,pixels FROM thumbs WHERE key=?")?;
        let mut body = Vec::new();
        for key in list.split(',').filter(|k| !k.is_empty() && k.len() == 16).take(THUMBS_PER_ASK) {
            s.reset();
            s.bind_text(1, key);
            if s.step() != Step::Row {
                continue;
            }
            let (w, h) = (s.int(0), s.int(1));
            let pixels = s.blob(2);
            let picture = w > 0 && h > 0 && w <= 1024 && h <= 1024 && pixels.len() as i64 >= (w * h * 2) as i64;
            body.extend_from_slice(key.as_bytes());
            body.extend_from_slice(&(if picture { w as u16 } else { 0 }).to_le_bytes());
            body.extend_from_slice(&(if picture { h as u16 } else { 0 }).to_le_bytes());
            let len = if picture { (w * h * 2) as u32 } else { 0 };
            body.extend_from_slice(&len.to_le_bytes());
            body.extend_from_slice(&pixels[..len as usize]);
        }
        Some(body)
    });
    match r {
        Err(()) => c.reply_status("404 Not Found", "no thumbnails yet"),
        Ok(None) => c.reply_status("500 Internal Server Error", "cannot read the thumbnails"),
        Ok(Some(body)) => c.reply_raw("200 OK", "application/octet-stream", &body),
    }
}

// --- whole artwork; fitted ones made on a thread of their own

struct ArtEntry {
    path: String,
    side: i32,
    /// None: the track has no artwork.
    data: Option<(Vec<u8>, &'static str)>,
    used: Instant,
}

struct Art {
    kept: Vec<ArtEntry>,
    job: Option<(String, i32)>,
    busy: Option<(String, i32)>,
    last_side: i32,
    last_asked: Option<Instant>,
    started: bool,
}

static ART: Mutex<Art> = Mutex::new(Art { kept: Vec::new(), job: None, busy: None, last_side: 0, last_asked: None, started: false });
static ART_WAKE: Condvar = Condvar::new();

fn art() -> MutexGuard<'static, Art> {
    ART.lock().unwrap_or_else(|e| e.into_inner())
}

fn art_type_of(d: &[u8]) -> &'static str {
    if d.len() > 3 && d[0] == 0xFF && d[1] == 0xD8 {
        "image/jpeg"
    } else if d.len() > 8 && d[..4] == [0x89, b'P', b'N', b'G'] {
        "image/png"
    } else {
        "application/octet-stream"
    }
}

fn art_find<'a>(a: &'a mut Art, path: &str, side: i32) -> Option<&'a mut ArtEntry> {
    a.kept.iter_mut().find(|e| e.side == side && e.path == path)
}

fn art_worker() {
    crate::core::thread::be_background(Some("sonixlink art"));
    loop {
        let (path, side, done_already) = {
            let mut a = art();
            while a.job.is_none() {
                a = ART_WAKE.wait(a).unwrap_or_else(|e| e.into_inner());
            }
            let (path, side) = a.job.take().unwrap();
            a.busy = Some((path.clone(), side));
            let done = art_find(&mut a, &path, side).is_some();
            (path, side, done)
        };
        let mut data = None;
        if !done_already {
            let began = Instant::now();
            if let Some(original) = (hooks().load_art)(&path).filter(|d| !d.is_empty()) {
                data = Some(match crate::image::art_shrink::shrink_to_jpeg(&original, side, ART_JPEG_QUALITY) {
                    Some(j) => {
                        if VERBOSE.load(Relaxed) {
                            crate::log_info!("sonixlink: artwork {} -> {} bytes at {side} px in {} ms", original.len(), j.len(), began.elapsed().as_millis());
                        }
                        (j, "image/jpeg")
                    }
                    // Already small, or unreadable to the shrink: kept as it is.
                    None => {
                        let t = art_type_of(&original);
                        (original, t)
                    }
                });
            }
        }
        let mut a = art();
        if !done_already {
            if a.kept.len() == ART_KEPT {
                let oldest = (0..a.kept.len()).min_by_key(|&i| a.kept[i].used).unwrap_or(0);
                a.kept.remove(oldest);
            }
            a.kept.push(ArtEntry { path, side, data, used: Instant::now() });
        }
        a.busy = None;
    }
}

/// `path` at `side` becomes the next job, replacing one not started.
fn art_queue_locked(a: &mut Art, path: &str, side: i32) {
    if art_find(a, path, side).is_some() || a.busy.as_ref().is_some_and(|(p, s)| *s == side && p == path) {
        return;
    }
    a.job = Some((path.to_string(), side));
    if !a.started && std::thread::Builder::new().name("sonixlink art".into()).spawn(art_worker).is_ok() {
        a.started = true;
    }
    ART_WAKE.notify_one();
}

/// The track has changed: its cover made now, at the size last asked for.
fn art_prepare_for(path: &str) {
    if path.is_empty() {
        return;
    }
    let mut a = art();
    if a.last_side > 0 && a.last_asked.is_some_and(|t| t.elapsed().as_millis() < ART_PREPARE_FOR_MS) {
        let side = a.last_side;
        art_queue_locked(&mut a, path, side);
    }
}

/// The artwork whole and undecoded; with `max` fitted, and "202 Accepted"
/// until the art thread has made it.
fn route_art(c: &mut Client, query: &str) {
    let path = qv(query, "path", PATH_MAX);
    if path.is_empty() {
        return c.reply_status("400 Bad Request", "no path");
    }
    let mut max_side = query_value(query, "max", 16).filter(|m| !m.is_empty()).map_or(0, |m| atoi(&m) as i32);
    if !(64..=ART_MAX_SIDE_LIMIT).contains(&max_side) {
        max_side = 0;
    }
    if max_side != 0 {
        let mut a = art();
        a.last_side = max_side;
        a.last_asked = Some(Instant::now());
        if let Some(e) = art_find(&mut a, &path, max_side) {
            e.used = Instant::now();
            match &e.data {
                None => c.reply_status("404 Not Found", "no artwork"),
                Some((d, t)) => c.reply_raw("200 OK", t, d),
            }
            return;
        }
        art_queue_locked(&mut a, &path, max_side);
        drop(a);
        return c.reply_status("202 Accepted", "preparing");
    }
    match (hooks().load_art)(&path).filter(|d| !d.is_empty()) {
        Some(d) => c.reply_raw("200 OK", art_type_of(&d), &d),
        None => c.reply_status("404 Not Found", "no artwork"),
    }
}

fn route_bye(c: &mut Client) {
    {
        let mut s = st();
        s.last_seen = None;
        s.peer.clear();
    }
    c.reply_status("200 OK", "bye");
}

// --- /api/browse: one folder of the card, as the file browser lists it

struct BrowseEntry {
    label: String,
    /// The real name, or the sheet's virtual one.
    file: String,
    place: Place,
    dir: bool,
}

fn browse_playable(name: &str) -> bool {
    const EXTS: &[&str] = &[".wav", ".mp3", ".flac", ".ogg", ".m4b", ".m4a", ".alac", ".aac", ".dsf", ".dff", ".aif", ".aiff", ".aifc", ".caf", ".opus", ".wv", ".ape"];
    !is_junk_name(name) && EXTS.iter().any(|e| crate::core::utils::has_extension(name, e))
}

fn strcasecmp(a: &str, b: &str) -> std::cmp::Ordering {
    a.bytes().map(|c| c.to_ascii_lowercase()).cmp(b.bytes().map(|c| c.to_ascii_lowercase()))
}

fn browse_cmp(a: &BrowseEntry, b: &BrowseEntry) -> std::cmp::Ordering {
    use std::cmp::Ordering::*;
    if a.dir != b.dir {
        return if a.dir { Less } else { Greater };
    }
    match place_cmp(&a.place, &b.place) {
        Equal => {}
        o => return o,
    }
    if let Some(o) = crate::library::cue::order_tracks(&a.file, &b.file) {
        return o;
    }
    strcasecmp(&a.file, &b.file)
}

/// `path` as the filesystem resolves it, `indexed` as the index spells it.
fn browse_read(path: &str, indexed: &str) -> Vec<BrowseEntry> {
    let Ok(rd) = std::fs::read_dir(path) else { return Vec::new() };
    let entries: Vec<_> = rd.flatten().collect();
    let mut out = Vec::new();
    // The sheets first: what they cut up is not listed a second time.
    let mut claims: Vec<String> = Vec::new();
    for de in &entries {
        let name = de.file_name().to_string_lossy().into_owned();
        if name.starts_with('.') || !crate::library::cue::is_sheet(&name) {
            continue;
        }
        let Some(sheet) = crate::library::cue::parse(&format!("{path}/{name}")) else { continue };
        if sheet.split {
            continue;
        }
        for t in &sheet.tracks {
            let label = if t.title.is_empty() { t.number.to_string() } else { format!("{}. {}", t.number, t.title) };
            if out.len() < BROWSE_MAX {
                out.push(BrowseEntry { label, file: crate::library::cue::virtual_path(&name, t.number), place: Place::default(), dir: false });
            }
        }
        if claims.len() < 32 {
            let a = &sheet.audio_path;
            claims.push(a.rsplit('/').next().unwrap_or(a).to_string());
        }
    }
    for de in &entries {
        let name = de.file_name().to_string_lossy().into_owned();
        if name.starts_with('.') || is_junk_name(&name) {
            continue;
        }
        let is_dir = match de.file_type() {
            Ok(t) if t.is_dir() => true,
            Ok(t) if t.is_file() || t.is_symlink() || browse_playable(&name) => false,
            _ => match std::fs::metadata(format!("{path}/{name}")) {
                Ok(m) => m.is_dir(),
                Err(_) => continue,
            },
        };
        if !is_dir && !browse_playable(&name) {
            continue;
        }
        if !is_dir && claims.contains(&name) {
            continue;
        }
        if out.len() >= BROWSE_MAX {
            break;
        }
        out.push(BrowseEntry { label: name.clone(), file: name, place: Place::default(), dir: is_dir });
    }
    // The record order, as the player's own browser has it.
    let tracks: Vec<usize> = (0..out.len()).filter(|&i| !out[i].dir).collect();
    if !tracks.is_empty() {
        let names: Vec<String> = tracks.iter().map(|&i| out[i].file.clone()).collect();
        let places = (hooks().places)(indexed, &names);
        for (k, &i) in tracks.iter().enumerate() {
            out[i].place = places.get(k).copied().unwrap_or_default();
        }
    }
    out.sort_by(browse_cmp);
    out
}

fn route_browse(c: &mut Client, query: &str) {
    let root = st().card_root.clone();
    let asked = qv(query, "path", PATH_MAX);
    // Resolved first, so neither ".." nor a link leads out of the card.
    let Some(real_root) = (!root.is_empty()).then(|| std::fs::canonicalize(&root).ok()).flatten() else { return c.reply_status("404 Not Found", "no card") };
    let Ok(real) = std::fs::canonicalize(if asked.is_empty() { &root } else { &asked }) else { return c.reply_status("404 Not Found", "no such folder") };
    let (real_root, real) = (real_root.to_string_lossy().into_owned(), real.to_string_lossy().into_owned());
    let rest = match real.strip_prefix(&real_root) {
        Some(r) if r.is_empty() || r.starts_with('/') => r.to_string(),
        _ => return c.reply_status("403 Forbidden", "outside the card"),
    };
    if !std::fs::metadata(&real).is_ok_and(|m| m.is_dir()) {
        return c.reply_status("404 Not Found", "not a folder");
    }
    // Under the root as the player (and its index) spells it.
    let shown = format!("{root}{rest}");
    let parent = if rest.is_empty() { String::new() } else { shown.rsplit_once('/').map_or(shown.clone(), |(p, _)| p.to_string()) };
    let list = browse_read(&real, &shown);
    let mut j = String::from("{");
    json_field(&mut j, "path", &shown, true);
    json_field(&mut j, "root", &root, true);
    json_field(&mut j, "parent", &parent, true);
    j.push_str("\"entries\":[");
    for (i, e) in list.iter().enumerate() {
        j.push_str(if i > 0 { ",{" } else { "{" });
        json_field(&mut j, "name", &e.label, true);
        json_field(&mut j, "path", &format!("{shown}/{}", e.file), true);
        j.push_str(&format!("\"dir\":{}}}", e.dir));
    }
    j.push_str("]}");
    c.reply_json(j);
}

/// A page for a browser, so the player can be checked without the app.
fn route_root(c: &mut Client) {
    let s = state_copy();
    let name = st().device_name.clone();
    let b = format!(
        "<!doctype html><meta charset=\"utf-8\"><title>SonixLink</title><style>body{{font:16px system-ui;margin:2rem;max-width:34rem}}a{{display:inline-block;margin:.2rem .4rem .2rem 0}}</style><h1>{name}</h1><p>{} tracks in the index.</p><p><a href=\"/api/info\">/api/info</a> <a href=\"/api/state\">/api/state</a> <a href=\"/api/db\">/api/db</a></p><p>Commands: <code>/api/command?do=play</code>, <code>?do=pause</code>, <code>?do=next</code>, <code>?do=prev</code>, <code>?do=volume&amp;value=50</code>, <code>?do=mode&amp;value=shuffle</code>.</p>",
        s.track_count
    );
    c.reply_raw("200 OK", "text/html; charset=utf-8", b.as_bytes());
}

/// "METHOD /path?query HTTP/1.1"; the method is not looked at.
fn serve_request(c: &mut Client) {
    let text = String::from_utf8_lossy(&c.request).into_owned();
    let line = text.split(['\r', '\n']).next().unwrap_or("");
    let Some((_, target)) = line.split_once(' ') else { return c.reply_status("400 Bad Request", "malformed request") };
    let target = target.split(' ').next().unwrap_or("");
    let (target, query) = target.split_once('?').unwrap_or((target, ""));
    if VERBOSE.load(Relaxed) {
        crate::log_info!("sonixlink: {target}?{query}");
    }
    match target {
        "/api/info" => route_info(c),
        "/api/state" => route_state(c),
        "/api/db" => route_db(c),
        "/api/command" => route_command(c, query),
        "/api/cover" => route_cover(c, query),
        "/api/art" => route_art(c, query),
        "/api/covers" => route_covers(c),
        "/api/thumbs" => route_thumbs(c, query),
        "/api/thumbkeys" => route_thumbkeys(c),
        "/api/queue" => route_queue(c, query),
        "/api/history" => route_history(c, query),
        "/api/browse" => route_browse(c, query),
        "/api/ping" => c.reply_status("200 OK", "ok"),
        "/api/bye" => route_bye(c),
        "/api/favourites" => route_favourites(c),
        "/api/playlists" => route_playlists(c),
        "/api/playlist" => route_playlist(c, query),
        "/" | "/index.html" => route_root(c),
        _ => c.reply_status("404 Not Found", "no such thing"),
    }
}

// ---------------------------------------------------------------------------
// sockets
// ---------------------------------------------------------------------------

fn find(hay: &[u8], needle: &[u8]) -> Option<usize> {
    hay.windows(needle.len()).position(|w| w == needle)
}

fn content_length(head: &[u8]) -> i64 {
    for line in head.split(|&b| b == b'\n') {
        if line.len() > 15 && line[..15].eq_ignore_ascii_case(b"Content-Length:") {
            return atoi(&String::from_utf8_lossy(&line[15..]));
        }
    }
    0
}

fn recv(fd: RawFd, buf: &mut [u8]) -> isize {
    unsafe { libc::recv(fd, buf.as_mut_ptr().cast(), buf.len(), 0) }
}

fn send(fd: RawFd, buf: &[u8]) -> isize {
    unsafe { libc::send(fd, buf.as_ptr().cast(), buf.len(), libc::MSG_NOSIGNAL) }
}

fn would_block() -> bool {
    matches!(std::io::Error::last_os_error().raw_os_error(), Some(libc::EINTR) | Some(libc::EAGAIN))
}

/// False when the client is to be closed.
fn read_client(c: &mut Client) -> bool {
    let fd = c.fd.as_raw_fd();
    if c.body_want > 0 {
        let mut chunk = [0u8; 4096];
        let n = recv(fd, &mut chunk);
        if n <= 0 {
            return n < 0 && would_block();
        }
        c.body.extend_from_slice(&chunk[..n as usize]);
        if c.body.len() >= c.body_want {
            c.body_want = 0;
            serve_request(c);
        }
        return true;
    }
    let have = c.request.len();
    c.request.resize(REQUEST_MAX - 1, 0);
    let n = recv(fd, &mut c.request[have..]);
    c.request.truncate(have + n.max(0) as usize);
    if n <= 0 {
        return n < 0 && would_block();
    }
    let head_len = find(&c.request, b"\r\n\r\n").map(|e| e + 4).or_else(|| find(&c.request, b"\n\n").map(|e| e + 2));
    let Some(head_len) = head_len else {
        if c.request.len() + 1 >= REQUEST_MAX {
            c.reply_status("431 Request Header Fields Too Large", "too long");
        }
        return true;
    };
    // A body: what arrived with the headers first, the rest as it comes.
    let length = content_length(&c.request[..head_len]);
    if length > 0 {
        if length as usize > BODY_MAX {
            c.reply_status("413 Payload Too Large", "too long");
            return true;
        }
        let already = (c.request.len() - head_len).min(length as usize);
        c.body = c.request[head_len..head_len + already].to_vec();
        c.request.truncate(head_len);
        if c.body.len() < length as usize {
            c.body_want = length as usize;
            return true;
        }
    }
    serve_request(c);
    true
}

/// What is ready, then the file; never blocks. False when it is to close.
fn write_client(c: &mut Client) -> bool {
    let fd = c.fd.as_raw_fd();
    while c.sent < c.out.len() {
        let n = send(fd, &c.out[c.sent..]);
        if n > 0 {
            c.sent += n as usize;
            continue;
        }
        if n < 0 && std::io::Error::last_os_error().raw_os_error() == Some(libc::EINTR) {
            continue;
        }
        return n < 0 && would_block();
    }
    let Some(f) = c.file.as_mut() else { return c.done() };
    let mut chunk = [0u8; 8192];
    let want = (c.file_left.max(0) as usize).min(chunk.len());
    let got = if want > 0 { f.read(&mut chunk[..want]).unwrap_or(0) } else { 0 };
    if got == 0 {
        return false; // shorter than it said: the reply is broken, so is the link
    }
    let mut at = 0;
    while at < got {
        let n = send(fd, &chunk[at..got]);
        if n > 0 {
            at += n as usize;
            continue;
        }
        if n < 0 && std::io::Error::last_os_error().raw_os_error() == Some(libc::EINTR) {
            continue;
        }
        return false;
    }
    c.file_left -= got as i64;
    if c.file_left <= 0 {
        return c.done();
    }
    true
}

fn set_send_timeout(fd: RawFd, secs: i64) {
    let tv = libc::timeval { tv_sec: secs as libc::time_t, tv_usec: 0 };
    unsafe { libc::setsockopt(fd, libc::SOL_SOCKET, libc::SO_SNDTIMEO, (&tv as *const libc::timeval).cast(), std::mem::size_of::<libc::timeval>() as libc::socklen_t) };
}

fn set_int_opt(fd: RawFd, level: i32, name: i32, v: i32) {
    unsafe { libc::setsockopt(fd, level, name, (&v as *const i32).cast(), 4) };
}

fn accept_client(listener: &std::net::TcpListener, clients: &mut [Option<Client>]) {
    let Ok((stream, from)) = listener.accept() else { return };
    // Every slot busy: refusing beats queueing, the phone polls again.
    let Some(slot) = clients.iter_mut().find(|c| c.is_none()) else { return };
    let _ = stream.set_nodelay(true);
    let _ = stream.set_nonblocking(false);
    let fd: OwnedFd = stream.into();
    set_send_timeout(fd.as_raw_fd(), 5);
    *slot = Some(Client::new(fd, false));
    let mut s = st();
    s.peer = from.ip().to_string();
    s.last_seen = Some(Instant::now());
}

// --- being found: a UDP beacon and just enough mDNS

fn send_beacon(sock: &UdpSocket, ip: &str, name: &str) {
    let msg = cut(&format!("SONIXLINK1 {ip} {PORT} {name}"), 256);
    let _ = sock.send_to(msg.as_bytes(), (Ipv4Addr::BROADCAST, BEACON_PORT));
}

fn open_mdns() -> Option<UdpSocket> {
    let fd = unsafe { libc::socket(libc::AF_INET, libc::SOCK_DGRAM | libc::SOCK_CLOEXEC, 0) };
    if fd < 0 {
        return None;
    }
    let sock = unsafe { UdpSocket::from_raw_fd(fd) };
    set_int_opt(fd, libc::SOL_SOCKET, libc::SO_REUSEADDR, 1);
    let mut addr: libc::sockaddr_in = unsafe { std::mem::zeroed() };
    addr.sin_family = libc::AF_INET as libc::sa_family_t;
    addr.sin_port = MDNS_PORT.to_be();
    if unsafe { libc::bind(fd, (&addr as *const libc::sockaddr_in).cast(), std::mem::size_of::<libc::sockaddr_in>() as libc::socklen_t) } != 0 {
        return None;
    }
    let _ = sock.join_multicast_v4(&MDNS_ADDR, &Ipv4Addr::UNSPECIFIED);
    let _ = sock.set_multicast_ttl_v4(255);
    Some(sock)
}

/// Length-prefixed labels, no compression.
fn put_name(out: &mut Vec<u8>, name: &str, max: usize) {
    for label in name.split('.') {
        if label.is_empty() || label.len() > 63 || out.len() + label.len() + 1 >= max {
            break;
        }
        out.push(label.len() as u8);
        out.extend_from_slice(label.as_bytes());
    }
    if out.len() < max {
        out.push(0);
    }
}

fn put_record_head(out: &mut Vec<u8>, name: &str, rtype: u16, class: u16) {
    put_name(out, name, 512);
    out.extend_from_slice(&rtype.to_be_bytes());
    out.extend_from_slice(&class.to_be_bytes());
    out.extend_from_slice(&MDNS_TTL.to_be_bytes());
}

/// Fills in the RDATA length written as a placeholder at `at`.
fn patch_len(out: &mut [u8], at: usize) {
    let len = (out.len() - at - 2) as u16;
    out[at..at + 2].copy_from_slice(&len.to_be_bytes());
}

/// PTR, SRV, TXT and A in one packet.
pub fn build_mdns_answer(instance: &str, host: &str, ip: &str) -> Vec<u8> {
    let mut out = Vec::with_capacity(512);
    for v in [0u16, 0x8400, 0, 4, 0, 0] {
        out.extend_from_slice(&v.to_be_bytes());
    }
    put_record_head(&mut out, SERVICE_TYPE, 12, 1);
    let at = out.len();
    out.extend_from_slice(&[0, 0]);
    put_name(&mut out, instance, 512);
    patch_len(&mut out, at);

    put_record_head(&mut out, instance, 33, 0x8001);
    let at = out.len();
    out.extend_from_slice(&[0, 0, 0, 0, 0, 0]);
    out[at + 6 - 2..at + 6].copy_from_slice(&PORT.to_be_bytes());
    put_name(&mut out, host, 512);
    patch_len(&mut out, at);

    put_record_head(&mut out, instance, 16, 0x8001);
    let at = out.len();
    out.extend_from_slice(&[0, 0]);
    out.push(5);
    out.extend_from_slice(b"api=1");
    patch_len(&mut out, at);

    put_record_head(&mut out, host, 1, 0x8001);
    out.extend_from_slice(&4u16.to_be_bytes());
    if let Ok(a) = ip.parse::<Ipv4Addr>() {
        out.extend_from_slice(&a.octets());
    }
    out.truncate(512);
    out
}

/// Whether a query asks about this service (or all services).
pub fn mdns_asks_for_us(p: &[u8]) -> bool {
    if p.len() < 12 || p[2] & 0x80 != 0 {
        return false;
    }
    let questions = u16::from_be_bytes([p[4], p[5]]);
    let mut at = 12;
    for _ in 0..questions {
        if at >= p.len() {
            break;
        }
        let mut name = Vec::new();
        while at < p.len() && p[at] != 0 {
            let label = p[at] as usize;
            if label & 0xc0 != 0 {
                return false;
            }
            at += 1;
            if at + label > p.len() || name.len() + label + 2 > 256 {
                return false;
            }
            if !name.is_empty() {
                name.push(b'.');
            }
            name.extend_from_slice(&p[at..at + label]);
            at += label;
        }
        at += 1 + 4;
        if name.eq_ignore_ascii_case(SERVICE_TYPE.as_bytes()) || name.eq_ignore_ascii_case(b"_services._dns-sd._udp.local") {
            return true;
        }
    }
    false
}

// ---------------------------------------------------------------------------
// the worker
// ---------------------------------------------------------------------------

struct Net {
    listener: std::net::TcpListener,
    beacon: Option<UdpSocket>,
    mdns: Option<UdpSocket>,
    instance: String,
    host: String,
    last_beacon: Option<Instant>,
    last_mdns: Option<Instant>,
}

fn due(t: Option<Instant>, ms: u64) -> bool {
    t.map_or(true, |t| t.elapsed() >= Duration::from_millis(ms))
}

fn worker() {
    crate::core::thread::be_background(Some("sonixlink"));
    let mut net: Option<Net> = None;
    let mut clients: Vec<Option<Client>> = (0..MAX_CLIENTS).map(|_| None).collect();
    loop {
        // Bluetooth links handed over since the last pass.
        let links = std::mem::take(&mut st().pending_links);
        for fd in links {
            let Some(slot) = clients.iter_mut().find(|c| c.is_none()) else { continue };
            set_send_timeout(fd.as_raw_fd(), 5);
            *slot = Some(Client::new(fd, true));
            let mut s = st();
            s.peer = "Bluetooth".into();
            s.last_seen = Some(Instant::now());
            drop(s);
            crate::log_info!("sonixlink: a phone connected over Bluetooth");
        }

        if !enabled() {
            if net.take().is_some() {
                clients.iter_mut().for_each(|c| *c = None);
                st().address.clear();
                crate::log_info!("sonixlink: off");
            }
            std::thread::sleep(Duration::from_millis(300));
            continue;
        }

        if net.is_none() {
            let listener = match std::net::TcpListener::bind((Ipv4Addr::UNSPECIFIED, PORT)) {
                Ok(l) => l,
                Err(e) => {
                    crate::log_err!("sonixlink: port {PORT} unavailable: {e}");
                    std::thread::sleep(Duration::from_secs(1));
                    continue;
                }
            };
            let _ = listener.set_nonblocking(true);
            let beacon = UdpSocket::bind((Ipv4Addr::UNSPECIFIED, 0)).ok().filter(|b| b.set_broadcast(true).is_ok());
            let mdns = open_mdns();
            let name = read_device_name();
            // A dot would split the label.
            let clean = name.replace('.', " ");
            crate::log_info!("sonixlink: listening on port {PORT} as \"{name}\"{}", if mdns.is_some() { "" } else { " (without mDNS)" });
            st().device_name = name;
            net = Some(Net { listener, beacon, mdns, instance: format!("{clean}.{SERVICE_TYPE}"), host: format!("{clean}.local"), last_beacon: None, last_mdns: None });
        }
        let n = net.as_mut().unwrap();

        let ip = local_address();
        st().address = ip.as_ref().map_or(String::new(), |ip| format!("{ip}:{PORT}"));
        if let Some(ip) = &ip {
            if let Some(b) = &n.beacon {
                if due(n.last_beacon, BEACON_MS) {
                    n.last_beacon = Some(Instant::now());
                    send_beacon(b, ip, &st().device_name.clone());
                }
            }
            if let Some(m) = &n.mdns {
                if due(n.last_mdns, MDNS_ANNOUNCE_MS) {
                    n.last_mdns = Some(Instant::now());
                    let _ = m.send_to(&build_mdns_answer(&n.instance, &n.host, ip), (MDNS_ADDR, MDNS_PORT));
                }
            }
        }

        let mut fds = vec![libc::pollfd { fd: n.listener.as_raw_fd(), events: libc::POLLIN, revents: 0 }];
        let mdns_slot = n.mdns.as_ref().map(|m| {
            fds.push(libc::pollfd { fd: m.as_raw_fd(), events: libc::POLLIN, revents: 0 });
            fds.len() - 1
        });
        // Which client each descriptor belongs to, kept explicitly.
        let first_client = fds.len();
        let mut owner = Vec::new();
        for (i, c) in clients.iter().enumerate() {
            if let Some(c) = c {
                let events = if c.busy() { libc::POLLOUT } else { libc::POLLIN };
                fds.push(libc::pollfd { fd: c.fd.as_raw_fd(), events, revents: 0 });
                owner.push(i);
            }
        }
        let ready = unsafe { libc::poll(fds.as_mut_ptr(), fds.len() as libc::nfds_t, TICK_MS) };
        if ready < 0 && std::io::Error::last_os_error().raw_os_error() != Some(libc::EINTR) {
            std::thread::sleep(Duration::from_secs(1));
            continue;
        }
        if ready > 0 {
            if fds[0].revents & libc::POLLIN != 0 {
                accept_client(&n.listener, &mut clients);
            }
            if let (Some(slot), Some(m)) = (mdns_slot, &n.mdns) {
                if fds[slot].revents & libc::POLLIN != 0 {
                    let mut packet = [0u8; 1500];
                    if let Ok((got, _)) = m.recv_from(&mut packet) {
                        if let Some(ip) = ip.as_ref().filter(|_| mdns_asks_for_us(&packet[..got])) {
                            let _ = m.send_to(&build_mdns_answer(&n.instance, &n.host, ip), (MDNS_ADDR, MDNS_PORT));
                        }
                    }
                }
            }
            for (w, &i) in owner.iter().enumerate() {
                let revents = fds[first_client + w].revents;
                let Some(c) = clients[i].as_mut() else { continue };
                let keep = if revents & (libc::POLLHUP | libc::POLLERR) != 0 {
                    false
                } else if revents & libc::POLLIN != 0 {
                    st().last_seen = Some(Instant::now());
                    if c.persistent {
                        c.opened = Instant::now();
                    }
                    read_client(c)
                } else if revents & libc::POLLOUT != 0 {
                    write_client(c)
                } else {
                    true
                };
                if !keep {
                    clients[i] = None;
                }
            }
        }

        // A connection that arrived and said nothing holds a slot.
        for c in clients.iter_mut() {
            let close = c.as_ref().is_some_and(|c| {
                let idle = c.opened.elapsed().as_millis();
                if c.persistent {
                    !c.busy() && idle > PERSISTENT_IDLE_MS
                } else {
                    idle > 10000
                }
            });
            if close {
                *c = None;
            }
        }
    }
}

/// Starts the worker (idle until the switch is on) and the Bluetooth side.
pub fn init() {
    if WORKER.swap(true, Relaxed) {
        return;
    }
    {
        let c = config::main();
        st().enabled = c.get_int("wireless", "sonixlink", 0) != 0;
        VERBOSE.store(c.get_int("wireless", "sonixlink_log", 0) != 0, Relaxed);
    }
    if std::thread::Builder::new().name("sonixlink".into()).spawn(worker).is_err() {
        crate::log_err!("sonixlink: cannot start the thread");
        WORKER.store(false, Relaxed);
        return;
    }
    super::sonixlink_bt::init();
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn query_values() {
        assert_eq!(query_value("do=play_path&path=%2Fa%20b%2Bc+d&x=1", "path", 512).as_deref(), Some("/a b+c d"));
        assert_eq!(query_value("pathx=1&path=%zz", "path", 512).as_deref(), Some("%zz"));
        assert_eq!(query_value("a=1", "path", 512), None);
        assert_eq!(query_value("v=abcdef", "v", 4).as_deref(), Some("abc"));
        assert_eq!(atoi(" -12x"), -12);
    }

    #[test]
    fn commands_from_requests() {
        while take_command().is_some() {}
        let mut c = Client::new(unsafe { OwnedFd::from_raw_fd(libc::dup(0)) }, false);
        route_command(&mut c, "do=volume&value=140");
        assert_eq!(take_command().map(|c| (c.kind, c.arg)), Some((Kind::Volume, 100)));
        c.body = b"/a.flac\r\n\n/b.flac".to_vec();
        route_command(&mut c, "do=playlist_add&value=Mix");
        let cmd = take_command().unwrap();
        assert_eq!((cmd.kind, cmd.value.as_str(), cmd.paths.len()), (Kind::PlaylistAdd, "Mix", 2));
        route_command(&mut c, "do=history_insert&id=7&at=3&rev=9");
        let cmd = take_command().unwrap();
        assert_eq!((cmd.kind, cmd.id, cmd.arg, cmd.revision, cmd.has_revision), (Kind::HistoryInsert, 7, 3, 9, true));
        c.out.clear();
        route_command(&mut c, "do=mode&value=sideways");
        assert!(c.out.starts_with(b"HTTP/1.1 400"));
    }

    #[test]
    fn mdns_round_trip() {
        let a = build_mdns_answer("Box.local", "Box.local", "10.0.0.7");
        assert_eq!(&a[6..8], &[0, 4]);
        assert_eq!(&a[a.len() - 4..], &[10, 0, 0, 7]);
        let mut q = vec![0, 0, 0, 0, 0, 1, 0, 0, 0, 0, 0, 0];
        put_name(&mut q, "_SonixLink._tcp.local", 512);
        q.extend_from_slice(&[0, 12, 0, 1]);
        assert!(mdns_asks_for_us(&q));
        q[2] = 0x84;
        assert!(!mdns_asks_for_us(&q));
    }

    #[test]
    fn places_and_junk() {
        let k = Place { album: 0, disc: 1, track: 2 };
        assert_eq!(place_cmp(&k, &Place::default()), std::cmp::Ordering::Less);
        assert_eq!(place_cmp(&Place::default(), &Place::default()), std::cmp::Ordering::Equal);
        assert!(is_junk_name("._x.flac") && is_junk_name(".ds_store") && !is_junk_name("a.flac"));
    }

    #[test]
    fn json_escapes() {
        let mut j = String::new();
        json_str(&mut j, "a\"\\\n\u{1}é");
        assert_eq!(j, "\"a\\\"\\\\\\n\\u0001é\"");
    }
}
