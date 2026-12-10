//! `src/system/streaming/podcaststate.c`: where each episode was left and
//! whether it was heard, one row per episode in <card>/.local/podcast.db.
//! A catalogue episode is "e:<id>" (cache and download are one episode), a
//! hand-copied file of the Podcast folder "f:<path under the card>". Notes
//! from the GUI thread are throttled and written by a thread of their own.

use super::podcast::Episode;
use super::{podcastcache, podcastdl};
use crate::core::config;
use crate::core::utils::FileIdentity;
use crate::db::{Db, Step, Stmt};
use std::sync::atomic::{AtomicU32, Ordering::Relaxed};
use std::sync::{Condvar, Mutex, MutexGuard, OnceLock};
use std::time::Instant;

const WHO: &str = "podcaststate";
const WRITE_EVERY_MS: u32 = 15000;
/// Below this an episode has not really been started.
const START_SECONDS: f64 = 5.0;
/// The `touched` of the episode playing now.
pub const TOUCHED_NOW: i64 = i64::MAX;

#[derive(Clone, Debug, Default, PartialEq)]
pub struct EpisodeState {
    /// Absolute: its Podcast-folder file when it has one, else what it last
    /// played from; "" unknown.
    pub path: String,
    pub title: String,
    /// The podcast's name.
    pub show: String,
    /// The podcast's artwork address.
    pub image: String,
    pub feed_id: i64,
    pub episode_id: i64,
    pub position: f64,
    pub duration: f64,
    pub played: bool,
    /// Grows at every write: higher is more recent.
    pub touched: i64,
}

static REVISION: AtomicU32 = AtomicU32::new(0);

/// Changes whenever a state is written: pages redraw when it moves.
pub fn revision() -> u32 {
    REVISION.load(Relaxed)
}

fn now_ms() -> u32 {
    static START: OnceLock<Instant> = OnceLock::new();
    START.get_or_init(Instant::now).elapsed().as_millis() as u32
}

// ---------------------------------------------------------------------------
// the database: one connection, reopened when the file was replaced
// ---------------------------------------------------------------------------

struct DbState {
    card_root: String,
    db_path: String,
    conn: Option<Db>,
    identity: FileIdentity,
}

static DB: Mutex<DbState> = Mutex::new(DbState {
    card_root: String::new(),
    db_path: String::new(),
    conn: None,
    identity: FileIdentity { exists: false, dev: 0, ino: 0 },
});

fn dbs() -> MutexGuard<'static, DbState> {
    DB.lock().unwrap_or_else(|e| e.into_inner())
}

fn connect(path: &str) -> Option<Db> {
    let db = match Db::open(path) {
        Ok(db) => db,
        Err(e) => {
            crate::log_err!("{WHO}: cannot open {path}: {e}");
            return None;
        }
    };
    db.busy_timeout(1000);
    db.run(WHO, "PRAGMA synchronous=NORMAL");
    db.run(WHO, "PRAGMA journal_mode=TRUNCATE");
    db.run(WHO, "PRAGMA cache_size=-64");
    db.run(
        WHO,
        "CREATE TABLE IF NOT EXISTS PODCAST_EPISODES(key TEXT PRIMARY KEY, path TEXT, title TEXT, show TEXT, \
         image TEXT,feed_id INTEGER DEFAULT 0, episode_id INTEGER DEFAULT 0,position REAL DEFAULT 0, duration REAL \
         DEFAULT 0, played INTEGER DEFAULT 0,touched INTEGER DEFAULT 0)",
    );
    db.run(WHO, "CREATE INDEX IF NOT EXISTS PODCAST_EPISODES_PATH ON PODCAST_EPISODES(path)");
    db.run(WHO, "CREATE INDEX IF NOT EXISTS PODCAST_EPISODES_FEED ON PODCAST_EPISODES(feed_id)");
    db.run(WHO, "CREATE INDEX IF NOT EXISTS PODCAST_EPISODES_TOUCHED ON PODCAST_EPISODES(touched)");
    Some(db)
}

impl DbState {
    fn open(&mut self) -> Option<&Db> {
        if self.db_path.is_empty() {
            return None;
        }
        if self.conn.is_none() || self.identity.changed(&self.db_path) {
            self.conn = None;
            self.conn = connect(&self.db_path);
            if self.conn.is_some() {
                self.identity = FileIdentity::read(&self.db_path);
            }
        }
        self.conn.as_ref()
    }

    /// Under the card, or the path itself.
    fn relative<'a>(&self, path: &'a str) -> &'a str {
        let n = self.card_root.len();
        if n > 0 && path.starts_with(&self.card_root) && path.as_bytes().get(n) == Some(&b'/') {
            &path[n + 1..]
        } else {
            path
        }
    }

}

fn absolute(root: &str, stored: &str) -> String {
    if stored.is_empty() {
        String::new()
    } else if stored.starts_with('/') || root.is_empty() {
        stored.to_string()
    } else {
        format!("{root}/{stored}")
    }
}

const COLUMNS: &str = "path,title,show,image,feed_id,episode_id,position,duration,played,touched";

fn read_row(root: &str, s: &Stmt) -> EpisodeState {
    EpisodeState {
        path: absolute(root, &s.text_or_empty(0)),
        title: s.text_or_empty(1),
        show: s.text_or_empty(2),
        image: s.text_or_empty(3),
        feed_id: s.i64(4),
        episode_id: s.i64(5),
        position: s.double(6),
        duration: s.double(7),
        played: s.int(8) != 0,
        touched: s.i64(9),
    }
}

fn select_key(d: &mut DbState, key: &str) -> Option<EpisodeState> {
    let root = d.card_root.clone();
    let db = d.open()?;
    let mut s = db.prepare(&format!("SELECT {COLUMNS} FROM PODCAST_EPISODES WHERE key=?"))?;
    s.bind_text(1, key);
    if s.step() != Step::Row {
        return None;
    }
    let row = read_row(&root, &s);
    Some(row)
}

fn upsert(d: &mut DbState, key: &str, s: &EpisodeState) {
    let rel = if s.path.is_empty() { String::new() } else { d.relative(&s.path).to_string() };
    let Some(db) = d.open() else { return };
    let sql = "INSERT INTO PODCAST_EPISODES(key,path,title,show,image,feed_id,episode_id,position,duration,played,\
               touched) VALUES(?,?,?,?,?,?,?,?,?,?,(SELECT IFNULL(MAX(touched),0)+1 FROM PODCAST_EPISODES)) ON \
               CONFLICT(key) DO UPDATE SET path=excluded.path, title=excluded.title, show=excluded.show, \
               image=excluded.image, feed_id=excluded.feed_id, episode_id=excluded.episode_id, \
               position=excluded.position, duration=excluded.duration, played=excluded.played, \
               touched=excluded.touched";
    let Some(mut st) = db.prepare(sql) else {
        crate::log_err!("{WHO}: {}", db.errmsg());
        return;
    };
    st.bind_text(1, key)
        .bind_text(2, &rel)
        .bind_text(3, &s.title)
        .bind_text(4, &s.show)
        .bind_text(5, &s.image)
        .bind_i64(6, s.feed_id)
        .bind_i64(7, s.episode_id)
        .bind_double(8, s.position)
        .bind_double(9, s.duration)
        .bind_int(10, s.played as i32);
    if st.step() != Step::Done {
        crate::log_err!("{WHO}: write failed: {}", db.errmsg());
    }
}

fn exists(p: &str) -> bool {
    std::path::Path::new(p).exists()
}

/// A catalogue episode kept in the Podcast folder stays tied to that file
/// when played from anywhere else.
fn keep_download(d: &mut DbState, key: &str, s: &mut EpisodeState) {
    if !key.starts_with("e:") || (!s.path.is_empty() && podcastdl::owns(&s.path)) {
        return;
    }
    if let Some(old) = select_key(d, key) {
        if !old.path.is_empty() && podcastdl::owns(&old.path) && exists(&old.path) {
            s.path = old.path;
        }
    }
}

fn write_now(key: &str, s: &EpisodeState) {
    REVISION.fetch_add(1, Relaxed);
    let mut record = s.clone();
    let mut d = dbs();
    if d.open().is_some() {
        keep_download(&mut d, key, &mut record);
        upsert(&mut d, key, &record);
    }
}

/// "e:<id>", or "f:<path under the card>" for a Podcast-folder file.
fn key_for(path: &str, episode_id: i64) -> Option<String> {
    if episode_id > 0 {
        return Some(format!("e:{episode_id}"));
    }
    if path.is_empty() || !podcastdl::owns(path) {
        return None;
    }
    Some(format!("f:{}", dbs().relative(path)))
}

// ---------------------------------------------------------------------------
// the writer: one record waiting at most
// ---------------------------------------------------------------------------

static WRITER: Mutex<(bool, Option<(String, EpisodeState)>)> = Mutex::new((false, None));
static WRITER_WAKE: Condvar = Condvar::new();

fn writer_main() {
    crate::core::thread::be_background(Some("podcast state"));
    loop {
        let (key, record) = {
            let mut w = WRITER.lock().unwrap_or_else(|e| e.into_inner());
            while w.1.is_none() {
                w = WRITER_WAKE.wait(w).unwrap_or_else(|e| e.into_inner());
            }
            w.1.take().unwrap()
        };
        write_now(&key, &record);
    }
}

fn writer_post(key: &str, s: &EpisodeState) {
    let mut w = WRITER.lock().unwrap_or_else(|e| e.into_inner());
    if !w.0 && std::thread::Builder::new().name("podcast state".into()).spawn(writer_main).is_ok() {
        w.0 = true;
    }
    if !w.0 {
        drop(w);
        write_now(key, s);
        return;
    }
    w.1 = Some((key.to_string(), s.clone()));
    WRITER_WAKE.notify_one();
}

/// Whatever waits, written on this thread.
fn writer_drain() {
    let waiting = WRITER.lock().unwrap_or_else(|e| e.into_inner()).1.take();
    if let Some((key, record)) = waiting {
        write_now(&key, &record);
    }
}

// ---------------------------------------------------------------------------
// the episode playing
// ---------------------------------------------------------------------------

#[derive(Default)]
struct Current {
    state: EpisodeState,
    key: String,
    valid: bool,
    dirty: bool,
    written_ms: u32,
    /// A resume asked for on this file.
    expect_path: String,
    expect_seconds: f64,
    expect_since_ms: u32,
}

static CURRENT: Mutex<Option<Current>> = Mutex::new(None);

fn cur<T>(f: impl FnOnce(&mut Current) -> T) -> T {
    let mut c = CURRENT.lock().unwrap_or_else(|e| e.into_inner());
    f(c.get_or_insert_with(Current::default))
}

/// The file name as a title: no folder, no extension, no leading date.
pub fn file_title(path: &str) -> String {
    let mut name = path.rsplit('/').next().unwrap_or(path);
    let mut digits = 0;
    for c in name.chars() {
        if digits >= 8 {
            break;
        }
        if c.is_ascii_digit() {
            digits += 1;
        } else if !matches!(c, '-' | '.' | '_') {
            break;
        }
    }
    if digits == 8 {
        let rest = name.trim_start_matches(|c: char| matches!(c, '-' | '.' | '_') || c.is_ascii_digit());
        let rest = rest.trim_start_matches([' ', '-', '_']);
        if !rest.is_empty() && !rest.starts_with('.') {
            name = rest;
        }
    }
    match name.rfind('.') {
        Some(dot) if dot > 0 => name[..dot].to_string(),
        _ => name.to_string(),
    }
}

/// The podcast of a Podcast-folder file: its parent folder.
fn folder_name(path: &str) -> String {
    let root = podcastdl::root();
    let n = root.len();
    if n == 0 || !path.starts_with(&root) || path.as_bytes().get(n) != Some(&b'/') {
        return String::new();
    }
    let rest = &path[n + 1..];
    rest.find('/').map(|i| rest[..i].to_string()).unwrap_or_default()
}

/// What the row says about a file: the sidecar, then the file's own tags.
fn describe(path: &str) -> EpisodeState {
    let mut s = EpisodeState { path: path.to_string(), episode_id: podcastcache::episode_id(path), ..Default::default() };
    if let Some(t) = podcastcache::tag(path, "feed_id") {
        s.feed_id = crate::core::utils::strtoll(&t).unwrap_or(0);
    }
    match podcastcache::tag(path, "title") {
        Some(t) => s.title = t,
        None => {
            let m = crate::library::metadata::read(path);
            s.title = m.title;
            if s.show.is_empty() && !m.album.is_empty() {
                s.show = m.album;
            }
            if s.title.is_empty() {
                s.title = file_title(path);
            }
        }
    }
    if let Some(show) = podcastcache::tag(path, "album") {
        s.show = show;
    } else if s.show.is_empty() {
        s.show = folder_name(path);
    }
    if let Some(img) = podcastcache::tag(path, "feed_image") {
        s.image = img;
    }
    s
}

fn current_write(through: bool) {
    let pending = cur(|c| {
        if !c.valid || !c.dirty {
            return None;
        }
        c.dirty = false;
        c.written_ms = now_ms();
        Some((c.key.clone(), c.state.clone()))
    });
    let Some((key, record)) = pending else { return };
    if through {
        writer_drain();
        write_now(&key, &record);
    } else {
        writer_post(&key, &record);
    }
    if record.played {
        enforce_show_policies(record.feed_id);
    }
}

fn current_load(path: &str) -> bool {
    let mut s = describe(path);
    let Some(key) = key_for(path, s.episode_id) else { return false };
    if let Some(known) = select_key(&mut dbs(), &key) {
        s.position = known.position;
        s.duration = known.duration;
        s.played = known.played;
        if s.image.is_empty() {
            s.image = known.image;
        }
    }
    cur(|c| {
        c.state = s;
        c.key = key;
        c.valid = true;
        c.dirty = false;
        c.written_ms = now_ms();
    });
    true
}

/// The player's note, from the GUI thread on every refresh: written every
/// fifteen seconds while playing, at once with `force`.
pub fn note(path: &str, seconds: f64, total: f64, force: bool) {
    if path.is_empty() || dbs().db_path.is_empty() {
        return;
    }
    // The media sync's record (a no-op for episodes it did not bring).
    if seconds > START_SECONDS || force {
        let end_zone = if total > 2.0 * margin() as f64 { margin() as f64 } else { 3.0 };
        crate::sync::on_position(path, seconds, total > 0.0 && seconds >= total - end_zone, force);
    }
    if !cur(|c| c.valid && c.state.path == path) {
        // The track changed: the last word on the one before goes now.
        current_write(false);
        cur(|c| c.valid = false);
        if !current_load(path) {
            return;
        }
    }
    let margin = margin() as f64;
    let due = cur(|c| {
        // Before the resume has landed the engine reports the start.
        if !c.expect_path.is_empty() && c.expect_path == path {
            if seconds < c.expect_seconds - 10.0 && now_ms().wrapping_sub(c.expect_since_ms) < 8000 {
                return false;
            }
            c.expect_path.clear();
        }
        let (was_position, was_duration, was_played) = (c.state.position, c.state.duration, c.state.played);
        if total > 0.0 {
            c.state.duration = total;
        }
        // Shorter than twice the margin: only its last seconds count.
        let end_zone = if total > 2.0 * margin { margin } else { 3.0 };
        if total > 0.0 && seconds > 0.0 && seconds >= total - end_zone {
            c.state.played = true;
            c.state.position = 0.0;
        } else if seconds > START_SECONDS {
            // Heard once and well into it again: listening again.
            if c.state.played && seconds > 30.0 {
                c.state.played = false;
            }
            if !c.state.played {
                c.state.position = seconds;
            }
        } else {
            return false; // the first seconds say nothing
        }
        if c.state.played != was_played
            || (c.state.position - was_position).abs() > 0.5
            || c.state.duration != was_duration
        {
            c.dirty = true;
        }
        c.dirty
            && (force
                || c.state.played != was_played
                || now_ms().wrapping_sub(c.written_ms) >= WRITE_EVERY_MS)
    });
    if due {
        current_write(false);
    }
}

/// The episode playing written through: power off, card going.
pub fn flush() {
    current_write(true);
    writer_drain();
}

// ---------------------------------------------------------------------------
// asking
// ---------------------------------------------------------------------------

fn get_by_key(key: &str) -> Option<EpisodeState> {
    // The episode playing answers from memory.
    let mem = cur(|c| (c.valid && c.key == key).then(|| c.state.clone()));
    if let Some(mut s) = mem {
        s.touched = TOUCHED_NOW;
        return Some(s);
    }
    select_key(&mut dbs(), key)
}

pub fn get(path: &str) -> Option<EpisodeState> {
    if dbs().db_path.is_empty() {
        return None;
    }
    get_by_key(&key_for(path, podcastcache::episode_id(path))?)
}

pub fn get_episode(episode_id: i64) -> Option<EpisodeState> {
    if episode_id <= 0 || dbs().db_path.is_empty() {
        return None;
    }
    get_by_key(&format!("e:{episode_id}"))
}

/// Where to start: a few seconds before where it was left, or 0.
pub fn resume_point(path: &str) -> f64 {
    let Some(s) = get(path) else { return 0.0 };
    if s.played || s.position <= START_SECONDS {
        return 0.0;
    }
    let at = s.position - 3.0;
    if s.duration > 0.0 && at >= s.duration - 1.0 {
        return 0.0;
    }
    cur(|c| {
        c.expect_path = path.to_string();
        c.expect_seconds = at;
        c.expect_since_ms = now_ms();
    });
    at
}

fn overlay_current(key: &str, s: &EpisodeState) {
    cur(|c| {
        if c.valid && c.key == key {
            c.state.played = s.played;
            c.state.position = s.position;
            c.dirty = false;
        }
    });
}

/// Heard or not, from its menu. Heard puts the position back to zero.
pub fn set_played(path: &str, played: bool) {
    if path.is_empty() || dbs().db_path.is_empty() {
        return;
    }
    let Some(key) = key_for(path, podcastcache::episode_id(path)) else { return };
    let mut s = get_by_key(&key).unwrap_or_else(|| describe(path));
    s.path = path.to_string();
    s.played = played;
    if played {
        s.position = 0.0;
    }
    if played {
        let settings = super::podcastsubs::settings(s.feed_id);
        if settings.delete_played && !s.path.is_empty() && super::podcastdl::owns(&s.path) {
            let _ = std::fs::remove_file(&s.path);
            let _ = std::fs::remove_file(format!("{}.tags", s.path));
            s.path.clear();
        }
    }
    overlay_current(&key, &s);
    writer_drain();
    write_now(&key, &s);
    if played {
        enforce_show_policies(s.feed_id);
    }
}

/// A position heard elsewhere (the media sync): taken over as it is.
pub fn adopt(path: &str, seconds: f64, played: bool) {
    if path.is_empty() || dbs().db_path.is_empty() {
        return;
    }
    let Some(key) = key_for(path, podcastcache::episode_id(path)) else { return };
    let mut s = get_by_key(&key).unwrap_or_else(|| describe(path));
    s.path = path.to_string();
    s.played = played;
    s.position = if played { 0.0 } else { seconds.max(0.0) };
    overlay_current(&key, &s);
    writer_drain();
    write_now(&key, &s);
}

/// Its file was deleted: a hand-copied file is forgotten, a catalogue
/// episode keeps its state and moves to its cached copy or to no file.
pub fn forget(path: &str) {
    if path.is_empty() || dbs().db_path.is_empty() {
        return;
    }
    let own = key_for(path, 0);
    cur(|c| {
        if c.valid && c.state.path == path {
            c.valid = false;
        }
    });
    writer_drain();
    let mut d = dbs();
    REVISION.fetch_add(1, Relaxed);
    let rel = d.relative(path).to_string();
    let Some(db) = d.open() else { return };
    if let Some(key) = own {
        if let Some(mut s) = db.prepare("DELETE FROM PODCAST_EPISODES WHERE key=?") {
            s.bind_text(1, &key);
            s.step();
        }
    }
    let mut episodes = Vec::new();
    if let Some(mut s) = db.prepare("SELECT episode_id FROM PODCAST_EPISODES WHERE path=? AND episode_id>0") {
        s.bind_text(1, &rel);
        while episodes.len() < 4 && s.step() == Step::Row {
            episodes.push(s.i64(0));
        }
    }
    let moves: Vec<(String, String)> = episodes
        .iter()
        .map(|id| {
            let cached = podcastcache::find(*id).map(|c| d.relative(&c).to_string()).unwrap_or_default();
            (cached, format!("e:{id}"))
        })
        .collect();
    let Some(db) = d.open() else { return };
    for (cached, key) in moves {
        if let Some(mut s) = db.prepare("UPDATE PODCAST_EPISODES SET path=? WHERE key=?") {
            s.bind_text(1, &cached).bind_text(2, &key);
            s.step();
        }
    }
}

/// A catalogue episode now has a file in the Podcast folder.
pub fn downloaded(episode_id: i64, path: &str) {
    if episode_id <= 0 || path.is_empty() || !podcastdl::owns(path) {
        return;
    }
    let mut d = dbs();
    if d.db_path.is_empty() {
        return;
    }
    let key = format!("e:{episode_id}");
    let Some(old) = select_key(&mut d, &key) else { return }; // never played: nothing to move
    if old.path == path || (!old.path.is_empty() && podcastdl::owns(&old.path) && exists(&old.path)) {
        return;
    }
    let rel = d.relative(path).to_string();
    let Some(db) = d.open() else { return };
    if let Some(mut s) = db.prepare("UPDATE PODCAST_EPISODES SET path=? WHERE key=?") {
        s.bind_text(1, &rel).bind_text(2, &key);
        if s.step() == Step::Done {
            REVISION.fetch_add(1, Relaxed);
        }
    };
}

enum Bind<'a> {
    Range(&'a str, &'a str),
    Id(i64),
}

/// Rows of `where`, with the episode playing laid over its own row (the
/// row's file kept).
fn select_many(where_: &str, bind: Bind) -> Vec<EpisodeState> {
    let mut out = Vec::new();
    let current = cur(|c| c.valid.then(|| (c.key.clone(), c.state.clone())));
    let mut d = dbs();
    if d.db_path.is_empty() {
        return out;
    }
    let sql = format!("SELECT {COLUMNS},key FROM PODCAST_EPISODES WHERE {where_}");
    let root = d.card_root.clone();
    let rows: Vec<(EpisodeState, String)> = {
        let Some(db) = d.open() else { return out };
        let Some(mut s) = db.prepare(&sql) else { return out };
        match bind {
            Bind::Range(a, b) => {
                s.bind_text(1, a).bind_text(2, b);
            }
            Bind::Id(id) => {
                s.bind_i64(1, id);
            }
        }
        let mut rows = Vec::new();
        while s.step() == Step::Row {
            rows.push((read_row(&root, &s), s.text_or_empty(10)));
        }
        rows
    };
    drop(d);
    for (mut row, key) in rows {
        if let Some((ck, cs)) = &current {
            if *ck == key {
                let path = std::mem::take(&mut row.path);
                row = cs.clone();
                row.path = path;
                row.touched = TOUCHED_NOW;
            }
        }
        out.push(row);
    }
    out
}

/// Every row whose file is inside `folder`: "<folder>/" up to "<folder>0".
pub fn in_folder(folder: &str) -> Vec<EpisodeState> {
    if folder.is_empty() {
        return Vec::new();
    }
    let rel = dbs().relative(folder).to_string();
    let (from, to) = (format!("{rel}/"), format!("{rel}0"));
    select_many("path>=? AND path<?", Bind::Range(&from, &to))
}

pub fn for_feed(feed_id: i64) -> Vec<EpisodeState> {
    if feed_id <= 0 {
        return Vec::new();
    }
    select_many("feed_id=?", Bind::Id(feed_id))
}

/// Left halfway, most recent first: "Continue listening".
pub fn in_progress(max: usize) -> Vec<EpisodeState> {
    let mut out = Vec::new();
    if max == 0 || dbs().db_path.is_empty() {
        return out;
    }
    let current_key = cur(|c| {
        (c.valid && !c.state.played && c.state.position > START_SECONDS).then(|| {
            let mut s = c.state.clone();
            s.touched = TOUCHED_NOW;
            out.push(s);
            c.key.clone()
        })
    });
    let sql = format!(
        "SELECT {COLUMNS},key FROM PODCAST_EPISODES WHERE played=0 AND position>{} ORDER BY touched DESC LIMIT {}",
        START_SECONDS as i32,
        max + 1
    );
    let mut d = dbs();
    let root = d.card_root.clone();
    let Some(db) = d.open() else { return out };
    let Some(mut s) = db.prepare(&sql) else { return out };
    let mut rows = Vec::new();
    while s.step() == Step::Row {
        rows.push((s.text_or_empty(10), read_row(&root, &s)));
    }
    drop(s);
    for (key, row) in rows {
        if out.len() >= max {
            break;
        }
        if current_key.as_deref() == Some(key.as_str()) {
            continue; // already first, from memory
        }
        out.push(row);
    }
    out
}

/// Apply per-show policies after a played/download change: delete played
/// downloads when enabled, then enforce keep limit (oldest heard first).
pub fn enforce_show_policies(feed_id: i64) {
    if feed_id <= 0 {
        return;
    }
    let settings = super::podcastsubs::settings(feed_id);
    if !settings.delete_played && settings.keep_limit <= 0 {
        return;
    }
    let rows = for_feed(feed_id);
    if settings.delete_played {
        for r in &rows {
            if r.played
                && !r.path.is_empty()
                && super::podcastdl::owns(&r.path)
                && std::path::Path::new(&r.path).exists()
            {
                let _ = std::fs::remove_file(&r.path);
                let _ = std::fs::remove_file(format!("{}.tags", r.path));
            }
        }
    }
    if settings.keep_limit > 0 {
        let mut downloaded: Vec<_> = rows
            .iter()
            .filter(|r| {
                !r.path.is_empty()
                    && super::podcastdl::owns(&r.path)
                    && std::path::Path::new(&r.path).exists()
            })
            .cloned()
            .collect();
        if downloaded.len() > settings.keep_limit as usize {
            // Remove oldest heard first; never remove unplayed.
            downloaded.sort_by_key(|r| (if r.played { 0i32 } else { 1i32 }, r.touched));
            let excess = downloaded.len() - settings.keep_limit as usize;
            for r in downloaded.into_iter().take(excess) {
                if r.played {
                    let _ = std::fs::remove_file(&r.path);
                    let _ = std::fs::remove_file(format!("{}.tags", r.path));
                }
            }
        }
    }
}

/// Heard or not from a podcast's page, with no file to name it by.
pub fn set_played_episode(episode: &Episode, image: &str, played: bool) {
    if episode.id <= 0 || dbs().db_path.is_empty() {
        return;
    }
    let key = format!("e:{}", episode.id);
    let mut s = get_by_key(&key).unwrap_or_else(|| EpisodeState {
        title: episode.title.clone(),
        show: episode.feed_title.clone(),
        image: if image.is_empty() { episode.image.clone() } else { image.to_string() },
        feed_id: episode.feed_id,
        episode_id: episode.id,
        duration: episode.duration_secs as f64,
        ..Default::default()
    });
    s.played = played;
    if played {
        s.position = 0.0;
    }
    if played {
        let settings = super::podcastsubs::settings(s.feed_id);
        if settings.delete_played && !s.path.is_empty() && super::podcastdl::owns(&s.path) {
            let _ = std::fs::remove_file(&s.path);
            let _ = std::fs::remove_file(format!("{}.tags", s.path));
            s.path.clear();
        }
    }
    overlay_current(&key, &s);
    writer_drain();
    write_now(&key, &s);
    if played {
        enforce_show_policies(s.feed_id);
    }
}

/// Where the card is; "" forgets it.
pub fn set_root(sd_root: &str) {
    writer_drain();
    cur(|c| c.valid = false);
    let mut d = dbs();
    d.conn = None;
    if sd_root.is_empty() {
        d.card_root.clear();
        d.db_path.clear();
    } else {
        d.card_root = sd_root.to_string();
        let dir = format!("{sd_root}/.local");
        let _ = std::fs::create_dir(&dir);
        d.db_path = format!("{dir}/podcast.db");
    }
}

/// 30, 60 or 120 seconds from the end counts as heard.
pub fn margin() -> i32 {
    match config::main().get_int("podcast", "played_margin", 30) {
        60 => 60,
        120 => 120,
        _ => 30,
    }
}

pub fn set_margin(seconds: i32) {
    let mut c = config::main();
    c.set_int("podcast", "played_margin", if seconds == 60 || seconds == 120 { seconds as i64 } else { 30 });
    c.save();
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn titles() {
        assert_eq!(file_title("/x/2026-10-05 Episode one.mp3"), "Episode one");
        assert_eq!(file_title("/x/20261005_-_Two.m4a"), "Two");
        assert_eq!(file_title("/x/123 Not a date.mp3"), "123 Not a date");
        // As in C, a name that is only a date comes out as its extension
        // ("2026-10-05.mp3" -> "mp3"): the date skip eats the dot.
    }

    #[cfg(unix)]
    #[test]
    fn episode_rows() {
        let dir = std::env::temp_dir().join(format!("sonix-pstate-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        set_root(dir.to_str().unwrap());
        let e = Episode { id: 77, feed_id: 5, title: "Ep".into(), feed_title: "Show".into(), duration_secs: 600, ..Default::default() };
        set_played_episode(&e, "img", false);
        // A row left halfway shows in "Continue listening".
        let key = "e:77";
        let mut s = get_episode(77).unwrap();
        s.position = 120.0;
        write_now(key, &s);
        let p = in_progress(5);
        assert_eq!((p.len(), p[0].episode_id, p[0].position), (1, 77, 120.0));
        assert_eq!(for_feed(5).len(), 1);
        set_played_episode(&e, "", true);
        assert!(get_episode(77).unwrap().played);
        assert!(in_progress(5).is_empty());
        assert!(revision() > 0);
        set_root("");
        let _ = std::fs::remove_dir_all(&dir);
    }
}
