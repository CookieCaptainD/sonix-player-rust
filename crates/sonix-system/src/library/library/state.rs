//! What library.c keeps besides the index: the remembered track and
//! position, the playback queue (as rows or as the query it came from), the
//! cached playlist counts and the mount serial they are checked against.

use super::{lib, Filter, IndexSpec, List, Order};
use crate::db::Step;
use std::sync::Mutex;

/// Raised on every open of the card's database, kept on the card: a count
/// checked against an earlier mount is checked again. A mutex: mips32 has
/// no 64-bit atomics.
static MOUNT_SERIAL: Mutex<i64> = Mutex::new(0);

fn mount_serial() -> i64 {
    *MOUNT_SERIAL.lock().unwrap_or_else(|e| e.into_inner())
}

pub(crate) fn next_mount_serial() {
    let l = lib();
    let mut serial = 0;
    if let Some(mut s) = l.prepare("SELECT serial FROM MOUNT_SERIAL WHERE id=0") {
        if s.step() == Step::Row {
            serial = s.i64(0);
        }
    }
    serial += 1;
    if let Some(mut s) = l.prepare("INSERT OR REPLACE INTO MOUNT_SERIAL(id,serial) VALUES(0,?)") {
        s.bind_i64(1, serial);
        s.step();
    }
    *MOUNT_SERIAL.lock().unwrap_or_else(|e| e.into_inner()) = serial;
}

// ---------------------------------------------------------------------------
// playlist counts
// ---------------------------------------------------------------------------

/// The cached count for a playlist file as it is stamped; None when not.
pub fn playlist_count_get(path: &str, mtime: i64, size: i64) -> Option<i32> {
    if path.is_empty() {
        return None;
    }
    let l = lib();
    let mut s = l.prepare("SELECT tracks FROM PLAYLIST_COUNTS WHERE path=? AND mtime=? AND size=?")?;
    s.bind_text(1, path).bind_i64(2, mtime).bind_i64(3, size);
    (s.step() == Step::Row).then(|| s.int(0))
}

/// Whether that count was checked against the card in the reader now.
pub fn playlist_count_is_verified(path: &str, mtime: i64, size: i64) -> bool {
    if path.is_empty() {
        return false;
    }
    let l = lib();
    let Some(mut s) = l.prepare("SELECT 1 FROM PLAYLIST_COUNTS WHERE path=? AND mtime=? AND size=? AND mount=?") else { return false };
    s.bind_text(1, path).bind_i64(2, mtime).bind_i64(3, size).bind_i64(4, mount_serial());
    s.step() == Step::Row
}

pub fn playlist_count_save(path: &str, mtime: i64, size: i64, tracks: i32) {
    if path.is_empty() || tracks < 0 {
        return;
    }
    let l = lib();
    if let Some(mut s) = l.prepare("INSERT OR REPLACE INTO PLAYLIST_COUNTS(path,mtime,size,tracks,mount) VALUES(?,?,?,?,?)") {
        s.bind_text(1, path).bind_i64(2, mtime).bind_i64(3, size).bind_int(4, tracks).bind_i64(5, mount_serial());
        s.step();
    };
}

pub fn playlists_migrated() -> bool {
    let l = lib();
    let Some(mut s) = l.prepare("SELECT done FROM PLAYLIST_MIGRATION WHERE id=0") else { return false };
    s.step() == Step::Row && s.int(0) != 0
}

pub fn playlists_set_migrated() {
    lib().exec("INSERT OR REPLACE INTO PLAYLIST_MIGRATION(id,done) VALUES(0,1)");
}

// ---------------------------------------------------------------------------
// the remembered track ("Ricorda traccia")
// ---------------------------------------------------------------------------

pub fn playback_state_save(path: &str, position: f64) {
    if path.is_empty() {
        return;
    }
    let l = lib();
    if let Some(mut s) = l.prepare("INSERT OR REPLACE INTO PLAYBACK_STATE(id,path,position,updated_at) VALUES(0,?,?,strftime('%s','now'))") {
        s.bind_text(1, path).bind_double(2, position);
        s.step();
    };
}

pub fn playback_state_load() -> Option<(String, f64)> {
    let l = lib();
    let mut s = l.prepare("SELECT path, position FROM PLAYBACK_STATE WHERE id=0")?;
    if s.step() != Step::Row {
        return None;
    }
    let path = s.text(0).filter(|p| !p.is_empty())?;
    Some((path, s.double(1)))
}

// ---------------------------------------------------------------------------
// the queue
// ---------------------------------------------------------------------------

/// The queue as the query it was built from, plus what "add to queue" put
/// there after (with where each sits). A savepoint and not BEGIN: a scan
/// may hold a transaction open.
pub fn queue_save_query(spec: Option<&IndexSpec>, position: i32, extra: &[(String, i32)]) {
    let l = lib();
    if l.db.is_none() {
        return;
    }
    l.exec("SAVEPOINT queue_save");
    // The two ways of writing a queue down are exclusive.
    l.exec("DELETE FROM PLAYBACK_QUEUE");
    l.exec("DELETE FROM PLAYBACK_QUEUE_STATE");
    l.exec("DELETE FROM PLAYBACK_QUEUE_QUERY");
    if let Some(spec) = spec {
        if let Some(mut s) = l.prepare("INSERT INTO PLAYBACK_QUEUE_QUERY(id,kind,filter,ord,desc,value,pos,updated_at) VALUES(0,?,?,?,?,?,?,strftime('%s','now'))") {
            s.bind_int(1, spec.kind as i32).bind_int(2, spec.filter as i32).bind_int(3, spec.order as i32).bind_int(4, spec.desc as i32).bind_text(5, &spec_value_stored(spec)).bind_int(6, position);
            s.step();
        }
    }
    if !extra.is_empty() {
        if let Some(mut s) = l.prepare("INSERT INTO PLAYBACK_QUEUE(idx,path,slot) VALUES(?,?,?)") {
            for (i, (path, slot)) in extra.iter().enumerate() {
                if path.is_empty() {
                    continue;
                }
                s.reset();
                s.bind_int(1, i as i32).bind_text(2, path).bind_int(3, *slot);
                s.step();
            }
        }
    }
    l.exec("RELEASE queue_save");
}

pub fn queue_load_query() -> Option<(IndexSpec, i32)> {
    let l = lib();
    let mut s = l.prepare("SELECT kind, filter, ord, desc, value, pos FROM PLAYBACK_QUEUE_QUERY WHERE id=0")?;
    if s.step() != Step::Row {
        return None;
    }
    let stored = s.text_or_empty(4);
    let (value, query) = match stored.split_once(QUERY_SEP) {
        Some((v, q)) => (v.to_string(), q.to_string()),
        None => (stored, String::new()),
    };
    let spec = IndexSpec {
        kind: List::from_i32(s.int(0)).unwrap_or(List::Tracks),
        filter: Filter::from_i32(s.int(1)).unwrap_or(Filter::None),
        order: Order::from_i32(s.int(2)).unwrap_or(Order::Default),
        desc: s.int(3) != 0,
        value,
        query,
    };
    Some((spec, s.int(5)))
}

/// A filtered list's query rides in the value column behind this, so the
/// table keeps its shape.
const QUERY_SEP: char = '\u{1e}';

fn spec_value_stored(spec: &IndexSpec) -> String {
    if spec.query.is_empty() {
        spec.value.clone()
    } else {
        format!("{}{QUERY_SEP}{}", spec.value, spec.query)
    }
}

/// A full rewrite in one transaction.
pub fn queue_save(paths: &[String], current: i32, custom: bool) {
    let l = lib();
    if l.db.is_none() {
        return;
    }
    l.exec_quiet("BEGIN");
    l.exec_quiet("DELETE FROM PLAYBACK_QUEUE");
    // A queue written as rows retires whichever query was standing.
    l.exec_quiet("DELETE FROM PLAYBACK_QUEUE_QUERY");
    if let Some(mut s) = l.prepare("INSERT INTO PLAYBACK_QUEUE(idx,path) VALUES(?,?)") {
        for (i, p) in paths.iter().enumerate() {
            if p.is_empty() {
                continue;
            }
            s.bind_int(1, i as i32).bind_text(2, p);
            s.step();
            s.reset();
        }
    }
    if let Some(mut s) = l.prepare("INSERT OR REPLACE INTO PLAYBACK_QUEUE_STATE(id,pos,custom,updated_at) VALUES(0,?,?,strftime('%s','now'))") {
        s.bind_int(1, current).bind_int(2, custom as i32);
        s.step();
    }
    l.exec_quiet("COMMIT");
}

/// The album the queue is, beside whichever form holds it; None clears it.
pub fn queue_save_album(album: Option<&str>) {
    let l = lib();
    match album.filter(|a| !a.is_empty()) {
        Some(a) => {
            if let Some(mut s) = l.prepare("INSERT OR REPLACE INTO PLAYBACK_QUEUE_ALBUM(id,album) VALUES(0,?)") {
                s.bind_text(1, a);
                s.step();
            }
        }
        None => {
            l.exec_quiet("DELETE FROM PLAYBACK_QUEUE_ALBUM");
        }
    }
}

pub fn queue_load_album() -> Option<String> {
    let l = lib();
    let mut s = l.prepare("SELECT album FROM PLAYBACK_QUEUE_ALBUM WHERE id=0")?;
    if s.step() != Step::Row {
        return None;
    }
    s.text(0).filter(|a| !a.is_empty())
}

/// The common case: only the position moved.
pub fn queue_save_index(current: i32) {
    let l = lib();
    if let Some(mut s) = l.prepare("UPDATE PLAYBACK_QUEUE_STATE SET pos=?, updated_at=strftime('%s','now') WHERE id=0") {
        s.bind_int(1, current);
        s.step();
    };
}

/// (paths, index, custom); empty paths when there is no queue.
pub fn queue_load() -> (Vec<String>, i32, bool) {
    let l = lib();
    let mut paths = Vec::new();
    if let Some(mut s) = l.prepare("SELECT path FROM PLAYBACK_QUEUE ORDER BY idx") {
        while s.step() == Step::Row {
            if let Some(p) = s.text(0).filter(|p| !p.is_empty()) {
                paths.push(p);
            }
        }
    }
    if paths.is_empty() {
        return (paths, 0, false);
    }
    let (mut index, mut custom) = (0, false);
    if let Some(mut s) = l.prepare("SELECT pos, custom FROM PLAYBACK_QUEUE_STATE WHERE id=0") {
        if s.step() == Step::Row {
            index = s.int(0);
            custom = s.int(1) != 0;
        }
    }
    (paths, index, custom)
}

/// The rows beside a stored query, in the order they go back in: by slot,
/// a row with none (written before the column existed) last.
pub fn queue_load_extra() -> Vec<(String, i32)> {
    let l = lib();
    let mut out = Vec::new();
    if let Some(mut s) = l.prepare("SELECT path, IFNULL(slot,-1) FROM PLAYBACK_QUEUE ORDER BY (IFNULL(slot,-1) < 0), IFNULL(slot,-1), idx") {
        while s.step() == Step::Row {
            if let Some(p) = s.text(0).filter(|p| !p.is_empty()) {
                out.push((p, s.int(1)));
            }
        }
    };
    out
}
