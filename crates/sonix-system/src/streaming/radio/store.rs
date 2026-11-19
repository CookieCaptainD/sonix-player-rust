//! radio.c, what stays: the starred and the recent stations in
//! <card>/.local/radio.db, the stations written into radio.txt on the card,
//! and the list a station was started from (previous and next walk it).
//! Every call works with no card: it does nothing and returns nothing.

use super::{transport, Station, CUSTOM_MAX, RECENT_MAX};
use crate::core::utils::FileIdentity;
use crate::db::{Db, Step, Stmt};
use std::sync::{Mutex, MutexGuard};

const WHO: &str = "radio";

struct Store {
    db: Option<Db>,
    path: String,
    identity: FileIdentity,
    /// The card root, also where radio.txt is looked for.
    root: String,
}

static STORE: Mutex<Store> =
    Mutex::new(Store { db: None, path: String::new(), identity: FileIdentity { exists: false, dev: 0, ino: 0 }, root: String::new() });

fn store() -> MutexGuard<'static, Store> {
    STORE.lock().unwrap_or_else(|e| e.into_inner())
}

const SCHEMA: [&str; 3] = [
    "CREATE TABLE IF NOT EXISTS FAVOURITES ( uuid TEXT PRIMARY KEY, name TEXT, url TEXT, favicon TEXT, codec TEXT, \
     bitrate INTEGER, country TEXT, tags TEXT, added INTEGER)",
    // One row per station: playing it again moves it to the top.
    "CREATE TABLE IF NOT EXISTS RECENT ( uuid TEXT PRIMARY KEY, name TEXT, url TEXT, favicon TEXT, codec TEXT, \
     bitrate INTEGER, country TEXT, tags TEXT, played INTEGER)",
    "CREATE INDEX IF NOT EXISTS RECENT_PLAYED ON RECENT(played DESC)",
];

/// Opens (and creates) the database; the root is kept for radio.txt.
pub fn open(sd_root: &str) -> bool {
    let mut s = store();
    if !sd_root.is_empty() {
        s.root = sd_root.to_string();
    }
    if s.db.is_some() {
        return true;
    }
    if sd_root.is_empty() {
        return false;
    }
    let path = format!("{sd_root}/.local/radio.db");
    let db = match Db::open(&path) {
        Ok(db) => db,
        Err(e) => {
            crate::log_err!("{WHO}: cannot open {path}: {e}");
            return false;
        }
    };
    // The card is slow and can be pulled: the library's settings.
    for sql in ["PRAGMA synchronous=NORMAL", "PRAGMA journal_mode=TRUNCATE", "PRAGMA cache_size=-64"].iter().chain(SCHEMA.iter()) {
        db.run(WHO, sql);
    }
    s.identity = FileIdentity::read(&path);
    crate::log_info!("radio: {path} open");
    s.path = path;
    s.db = Some(db);
    true
}

pub fn close() {
    store().db = None;
}

pub fn reopen_if_replaced() {
    let (replaced, root, path) = {
        let s = store();
        (s.db.is_some() && !s.path.is_empty() && s.identity.changed(&s.path), s.root.clone(), s.path.clone())
    };
    if !replaced || root.is_empty() {
        return;
    }
    crate::log_info!("radio: {path} was deleted or replaced; opening it again");
    close();
    let _ = std::fs::create_dir(format!("{root}/.local"));
    open(&root);
}

fn station_from_row(r: &Stmt) -> Station {
    Station {
        uuid: r.text_or_empty(0),
        name: r.text_or_empty(1),
        url: r.text_or_empty(2),
        favicon: r.text_or_empty(3),
        codec: r.text_or_empty(4),
        bitrate: r.int(5),
        country: r.text_or_empty(6),
        tags: r.text_or_empty(7),
    }
}

fn now_secs() -> i64 {
    std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH).map_or(0, |d| d.as_secs() as i64)
}

fn put(db: &Db, table: &str, stamp: &str, s: &Station) {
    if s.uuid.is_empty() {
        return;
    }
    let sql = format!("INSERT OR REPLACE INTO {table} (uuid,name,url,favicon,codec,bitrate,country,tags,{stamp}) VALUES (?,?,?,?,?,?,?,?,?)");
    if let Some(mut st) = db.prepare(&sql) {
        st.bind_text(1, &s.uuid)
            .bind_text(2, &s.name)
            .bind_text(3, &s.url)
            .bind_text(4, &s.favicon)
            .bind_text(5, &s.codec)
            .bind_int(6, s.bitrate)
            .bind_text(7, &s.country)
            .bind_text(8, &s.tags)
            .bind_i64(9, now_secs());
        st.step();
    }
}

fn get(table: &str, order: &str, index: usize) -> Option<Station> {
    let s = store();
    let db = s.db.as_ref()?;
    let mut st = db.prepare(&format!(
        "SELECT uuid,name,url,favicon,codec,bitrate,country,tags FROM {table} ORDER BY {order} LIMIT 1 OFFSET {index}"
    ))?;
    let row = (st.step() == Step::Row).then(|| station_from_row(&st));
    row
}

fn count(table: &str) -> usize {
    let s = store();
    let Some(db) = s.db.as_ref() else { return 0 };
    let Some(mut st) = db.prepare(&format!("SELECT COUNT(*) FROM {table}")) else { return 0 };
    let n = if st.step() == Step::Row { st.int(0).max(0) as usize } else { 0 };
    n
}

pub fn fav_count() -> usize {
    count("FAVOURITES")
}

pub fn fav_get(index: usize) -> Option<Station> {
    get("FAVOURITES", "added DESC", index)
}

pub fn fav_contains(uuid: &str) -> bool {
    if uuid.is_empty() {
        return false;
    }
    let s = store();
    let Some(db) = s.db.as_ref() else { return false };
    let Some(mut st) = db.prepare("SELECT 1 FROM FAVOURITES WHERE uuid=?") else { return false };
    st.bind_text(1, uuid);
    let found = st.step() == Step::Row;
    found
}

pub fn fav_add(station: &Station) {
    let s = store();
    if let Some(db) = s.db.as_ref() {
        put(db, "FAVOURITES", "added", station);
    }
}

pub fn fav_remove(uuid: &str) {
    if uuid.is_empty() {
        return;
    }
    let s = store();
    if let Some(mut st) = s.db.as_ref().and_then(|db| db.prepare("DELETE FROM FAVOURITES WHERE uuid=?")) {
        st.bind_text(1, uuid);
        st.step();
    };
}

pub fn recent_count() -> usize {
    count("RECENT").min(RECENT_MAX)
}

pub fn recent_get(index: usize) -> Option<Station> {
    if index >= RECENT_MAX {
        return None;
    }
    get("RECENT", "played DESC", index)
}

/// As just played, the list trimmed back to RECENT_MAX.
pub(super) fn recent_note(station: &Station) {
    let s = store();
    let Some(db) = s.db.as_ref() else { return };
    put(db, "RECENT", "played", station);
    db.run(WHO, &format!("DELETE FROM RECENT WHERE uuid NOT IN (SELECT uuid FROM RECENT ORDER BY played DESC LIMIT {RECENT_MAX})"));
}

// ---------------------------------------------------------------------------
// radio.txt: "name, url" per line, "[HEADING]" groups, # comments
// ---------------------------------------------------------------------------

struct Custom {
    stations: Vec<(Station, String)>,
    present: bool,
}

static CUSTOM: Mutex<Custom> = Mutex::new(Custom { stations: Vec::new(), present: false });

fn custom() -> MutexGuard<'static, Custom> {
    CUSTOM.lock().unwrap_or_else(|e| e.into_inner())
}

#[derive(Debug, PartialEq)]
enum Line {
    Station(Station),
    Heading(String),
    Ignored,
    Bad,
}

/// The name before the FIRST comma, the address after it.
fn parse_line(line: &str) -> Line {
    let text = line.trim_matches([' ', '\t', '\r', '\n']);
    if text.is_empty() || text.starts_with('#') {
        return Line::Ignored;
    }
    // A whole line in brackets with something inside.
    if text.len() >= 3 && text.starts_with('[') && text.ends_with(']') {
        let inside = text[1..text.len() - 1].trim_matches([' ', '\t']);
        if !inside.is_empty() {
            return Line::Heading(inside.to_string());
        }
    }
    let Some((name, url)) = text.split_once(',') else { return Line::Bad };
    let (name, url) = (name.trim_matches([' ', '\t']), url.trim_matches([' ', '\t']));
    if name.is_empty() || url.is_empty() {
        return Line::Bad;
    }
    // A uuid of its own: "txt:" and the address.
    let tail: String = url.chars().take(30).collect();
    Line::Station(Station { name: name.to_string(), url: url.to_string(), uuid: format!("txt:{tail}"), ..Default::default() })
}

/// Read again; a heading waits for the station under it.
pub fn custom_reload() {
    let root = store().root.clone();
    let mut c = custom();
    c.stations.clear();
    c.present = false;
    if root.is_empty() {
        return;
    }
    let path = format!("{root}/radio.txt");
    let Ok(bytes) = std::fs::read(&path) else { return };
    c.present = true;
    let text = String::from_utf8_lossy(&bytes);
    let (mut bad, mut headings) = (0, 0);
    let mut pending = String::new();
    for line in text.lines() {
        if c.stations.len() >= CUSTOM_MAX {
            break;
        }
        match parse_line(line) {
            Line::Station(s) => c.stations.push((s, std::mem::take(&mut pending))),
            Line::Heading(h) => {
                pending = h;
                headings += 1;
            }
            Line::Bad => bad += 1,
            Line::Ignored => {}
        }
    }
    crate::log_err!("radio: {path} -- {} stations, {headings} headings, {bad} unreadable lines", c.stations.len());
}

pub fn custom_count() -> usize {
    custom().stations.len()
}

pub fn custom_get(index: usize) -> Option<Station> {
    custom().stations.get(index).map(|(s, _)| s.clone())
}

/// The heading this station opens, if any.
pub fn custom_heading(index: usize) -> Option<String> {
    custom().stations.get(index).map(|(_, h)| h.clone()).filter(|h| !h.is_empty())
}

pub fn custom_file_present() -> bool {
    custom().present
}

fn is_custom(s: &Station) -> bool {
    s.uuid.starts_with("txt:")
}

/// Where the loaded station is in radio.txt, or None.
pub fn custom_current_index() -> Option<usize> {
    let current = transport::current_station().filter(is_custom)?;
    custom().stations.iter().position(|(s, _)| s.url == current.url)
}

pub fn custom_can_step() -> bool {
    custom_count() > 1 && custom_current_index().is_some()
}

/// `step` places on in radio.txt, round from the end to the start.
pub fn custom_step(step: i32) -> bool {
    let (Some(index), count) = (custom_current_index(), custom_count()) else { return false };
    if count == 0 {
        return false;
    }
    let next = (index as i64 + step as i64).rem_euclid(count as i64) as usize;
    match custom_get(next) {
        Some(s) => {
            transport::play(&s);
            true
        }
        None => false,
    }
}

// ---------------------------------------------------------------------------
// the list a station was started from
// ---------------------------------------------------------------------------

static LIST: Mutex<Vec<Station>> = Mutex::new(Vec::new());

/// A copy of the list as it stood when a row was tapped; empty forgets it.
pub fn set_list(list: &[Station]) {
    *LIST.lock().unwrap_or_else(|e| e.into_inner()) = list.to_vec();
}

/// The directory's uuid when both have one, the address otherwise.
fn same_station(a: &Station, b: &Station) -> bool {
    if !a.uuid.is_empty() && !b.uuid.is_empty() {
        a.uuid == b.uuid
    } else {
        a.url == b.url
    }
}

/// (index, count) when the loaded station can step along its list.
pub fn list_position() -> Option<(usize, usize)> {
    let current = transport::current_station()?;
    let (index, count) = if is_custom(&current) {
        (custom_current_index(), custom_count())
    } else {
        let l = LIST.lock().unwrap_or_else(|e| e.into_inner());
        (l.iter().position(|s| same_station(s, &current)), l.len())
    };
    let index = index?;
    (count >= 2).then_some((index, count))
}

pub fn can_step() -> bool {
    list_position().is_some()
}

/// The next playable one `step` places on, round the end.
pub fn step(step: i32) -> bool {
    let Some(current) = transport::current_station() else { return false };
    if is_custom(&current) {
        return custom_can_step() && custom_step(step);
    }
    let next = {
        let l = LIST.lock().unwrap_or_else(|e| e.into_inner());
        let n = l.len() as i64;
        l.iter().position(|s| same_station(s, &current)).and_then(|index| {
            (1..n).map(|tries| &l[(index as i64 + step as i64 * tries).rem_euclid(n) as usize]).find(|s| super::station_problem(s).is_none()).cloned()
        })
    };
    next.is_some_and(|s| transport::play(&s))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn radio_txt_lines() {
        assert_eq!(parse_line("  # comment"), Line::Ignored);
        assert_eq!(parse_line("[ ROCK ]\r"), Line::Heading("ROCK".into()));
        assert_eq!(parse_line("no comma"), Line::Bad);
        let Line::Station(s) = parse_line("Radio Uno, Roma, http://x/y\r\n") else { panic!() };
        assert_eq!((s.name.as_str(), s.url.as_str(), s.uuid.as_str()), ("Radio Uno", "Roma, http://x/y", "txt:Roma, http://x/y"));
        let Line::Station(s) = parse_line("[Live] Radio, http://z") else { panic!() };
        assert_eq!(s.name, "[Live] Radio");
    }

    #[cfg(unix)]
    #[test]
    fn favourites_and_recent() {
        let dir = std::env::temp_dir().join(format!("sonix-radio-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(dir.join(".local")).unwrap();
        assert!(open(dir.to_str().unwrap()));
        let st = |u: &str| Station { uuid: u.into(), name: u.into(), url: format!("http://{u}"), ..Default::default() };
        fav_add(&st("a"));
        assert!(fav_contains("a") && fav_count() == 1);
        assert_eq!(fav_get(0).unwrap().url, "http://a");
        fav_remove("a");
        assert_eq!(fav_count(), 0);
        for i in 0..12 {
            recent_note(&st(&format!("r{i}")));
        }
        assert_eq!(recent_count(), RECENT_MAX);
        close();
        let _ = std::fs::remove_dir_all(&dir);
    }
}
