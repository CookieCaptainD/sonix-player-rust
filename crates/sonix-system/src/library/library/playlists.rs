//! The playlists' own tables in library.db, one "M3U_<name>" table each.
//! Positions passed in count the entries as the page shows them
//! (PLAYLIST_SHOWN), not the table's rows.

use super::{lib, playlist_table, Gen, Lib, PLAYLIST_ARTIST, PLAYLIST_PREFIX, PLAYLIST_SHOWN, PLAYLIST_TITLE};
use crate::db::{Step, Stmt};

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
#[repr(i32)]
pub enum Kind {
    Music = 0,
    Podcast = 1,
}

impl Kind {
    pub fn from_i32(v: i32) -> Self {
        if v == 1 { Kind::Podcast } else { Kind::Music }
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
#[repr(i32)]
pub enum EntryKind {
    Music = 0,
    Podcast = 1,
}

/// One entry of a playlist.
#[derive(Clone, Debug, Default, PartialEq)]
pub struct Row {
    pub path: String,
    pub title: String,
    pub artist: String,
    pub seconds: i64,
    pub present: bool,
    pub entry_kind: i32,
    pub feed_id: i64,
    pub episode_id: i64,
    pub enclosure: String,
    pub feed_title: String,
    pub image: String,
    pub feed_url: String,
    pub guid: String,
}

fn create_locked(l: &Lib, quoted: &str) -> bool {
    l.exec(&format!("CREATE TABLE IF NOT EXISTS {quoted}(idx INTEGER PRIMARY KEY, path TEXT, title TEXT, artist TEXT, seconds INT, present INT, mount INT, entry_kind INT DEFAULT 0, feed_id INTEGER DEFAULT 0, episode_id INTEGER DEFAULT 0, enclosure TEXT DEFAULT '', feed_title TEXT DEFAULT '', image TEXT DEFAULT '', feed_url TEXT DEFAULT '', guid TEXT DEFAULT '')"))
}

fn ensure_columns_locked(l: &Lib, quoted: &str) {
    // Additive migration for old playlist tables.
    for col in [
        "ALTER TABLE {t} ADD COLUMN entry_kind INT DEFAULT 0",
        "ALTER TABLE {t} ADD COLUMN feed_id INTEGER DEFAULT 0",
        "ALTER TABLE {t} ADD COLUMN episode_id INTEGER DEFAULT 0",
        "ALTER TABLE {t} ADD COLUMN enclosure TEXT DEFAULT ''",
        "ALTER TABLE {t} ADD COLUMN feed_title TEXT DEFAULT ''",
        "ALTER TABLE {t} ADD COLUMN image TEXT DEFAULT ''",
        "ALTER TABLE {t} ADD COLUMN feed_url TEXT DEFAULT ''",
        "ALTER TABLE {t} ADD COLUMN guid TEXT DEFAULT ''",
    ] {
        let sql = col.replace("{t}", quoted);
        l.exec_quiet(&sql);
    }
}

fn ensure_meta_locked(l: &Lib, name: &str, kind: Kind) {
    if let Some(mut s) = l.prepare("INSERT OR IGNORE INTO PLAYLIST_META(name,kind) VALUES(?,?)") {
        s.bind_text(1, name).bind_int(2, kind as i32);
        s.step();
    }
}

fn ensure_existing_meta_locked(l: &Lib, name: &str) {
    ensure_meta_locked(l, name, Kind::Music);
}

pub fn get_kind(name: &str) -> Kind {
    let l = lib();
    let mut s = match l.prepare("SELECT kind FROM PLAYLIST_META WHERE name=?") {
        Some(s) => s,
        None => return Kind::Music,
    };
    s.bind_text(1, name);
    if s.step() == Step::Row { Kind::from_i32(s.int(0)) } else { Kind::Music }
}

pub fn set_kind(name: &str, kind: Kind) -> bool {
    let l = lib();
    let mut s = match l.prepare("INSERT OR REPLACE INTO PLAYLIST_META(name,kind) VALUES(?,?)") {
        Some(s) => s,
        None => return false,
    };
    s.bind_text(1, name).bind_int(2, kind as i32);
    s.step() == Step::Done
}

fn exists_locked(l: &Lib, name: &str) -> bool {
    let Some(mut s) = l.prepare("SELECT 1 FROM sqlite_master WHERE type='table' AND name=?") else { return false };
    s.bind_text(1, &format!("{PLAYLIST_PREFIX}{name}"));
    s.step() == Step::Row
}

pub fn exists(name: &str) -> bool {
    !name.is_empty() && exists_locked(&lib(), name)
}

/// Every playlist, in list order.
pub fn names() -> Vec<String> {
    let l = lib();
    let mut out = Vec::new();
    // The underscore is a LIKE wildcard, hence the escape.
    if let Some(mut s) = l.prepare("SELECT name FROM sqlite_master WHERE type='table' AND name LIKE 'M3U\\_%' ESCAPE '\\' ORDER BY name COLLATE listorder") {
        while s.step() == Step::Row {
            if let Some(n) = s.text(0).and_then(|t| t.strip_prefix(PLAYLIST_PREFIX).filter(|n| !n.is_empty()).map(str::to_string)) {
                // Ensure old playlists have meta so kind filtering works.
                ensure_existing_meta_locked(&l, &n);
                out.push(n);
            }
        }
    };
    out
}

pub fn names_by_kind(kind: Kind) -> Vec<String> {
    names().into_iter().filter(|n| get_kind(n) == kind).collect()
}

/// Runs `f` with the lock and the quoted table when the playlist exists;
/// bumps the playlists' generation when it returns true.
fn with_existing<T>(name: &str, fail: T, f: impl FnOnce(&Lib, &str) -> (T, bool)) -> T {
    let Some(q) = playlist_table(name) else { return fail };
    let mut l = lib();
    if l.db.is_none() || !exists_locked(&l, name) {
        return fail;
    }
    ensure_columns_locked(&l, &q);
    ensure_existing_meta_locked(&l, name);
    let (r, changed) = f(&l, &q);
    if changed {
        l.bump(Gen::Playlists);
    }
    r
}

pub fn create(name: &str) -> bool { create_kind(name, Kind::Music) }

pub fn create_kind(name: &str, kind: Kind) -> bool {
    let Some(q) = playlist_table(name) else { return false };
    let mut l = lib();
    let ok = l.db.is_some() && !exists_locked(&l, name) && create_locked(&l, &q);
    if ok {
        ensure_columns_locked(&l, &q);
        ensure_meta_locked(&l, name, kind);
        l.bump(Gen::Playlists);
    }
    ok
}

pub fn drop_table(name: &str) -> bool {
    with_existing(name, false, |l, q| {
        let ok = l.exec(&format!("DROP TABLE {q}"));
        if ok {
            if let Some(mut s) = l.prepare("DELETE FROM PLAYLIST_META WHERE name=?") {
                s.bind_text(1, name);
                s.step();
            }
        }
        (ok, ok)
    })
}

pub fn rename(name: &str, new_name: &str) -> bool {
    let (Some(from), Some(to)) = (playlist_table(name), playlist_table(new_name)) else { return false };
    if name == new_name {
        return true;
    }
    let mut l = lib();
    let ok = l.db.is_some() && exists_locked(&l, name) && !exists_locked(&l, new_name) && l.exec(&format!("ALTER TABLE {from} RENAME TO {to}"));
    if ok {
        ensure_existing_meta_locked(&l, name);
        if let Some(mut s) = l.prepare("UPDATE PLAYLIST_META SET name=? WHERE name=?") {
            s.bind_text(1, new_name).bind_text(2, name);
            s.step();
        }
        l.bump(Gen::Playlists);
    }
    ok
}

fn insert_sql(q: &str) -> String {
    format!("INSERT INTO {q}(path,title,artist,seconds,present,entry_kind,feed_id,episode_id,enclosure,feed_title,image,feed_url,guid) VALUES(?,?,?,?,?,?,?,?,?,?,?,?,?)")
}

fn bind_row(s: &mut Stmt, row: &Row) {
    s.bind_text(1, &row.path)
        .bind_text(2, &row.title)
        .bind_text(3, &row.artist)
        .bind_i64(4, row.seconds)
        .bind_int(5, row.present as i32)
        .bind_int(6, row.entry_kind)
        .bind_i64(7, row.feed_id)
        .bind_i64(8, row.episode_id)
        .bind_text(9, &row.enclosure)
        .bind_text(10, &row.feed_title)
        .bind_text(11, &row.image)
        .bind_text(12, &row.feed_url)
        .bind_text(13, &row.guid);
}

fn read_row(s: &Stmt) -> Row {
    Row {
        path: s.text_or_empty(0),
        title: s.text_or_empty(1),
        artist: s.text_or_empty(2),
        seconds: s.i64(3),
        present: s.int(4) != 0,
        entry_kind: s.int(5),
        feed_id: s.i64(6),
        episode_id: s.i64(7),
        enclosure: s.text_or_empty(8),
        feed_title: s.text_or_empty(9),
        image: s.text_or_empty(10),
        feed_url: s.text_or_empty(11),
        guid: s.text_or_empty(12),
    }
}

fn select_cols() -> &'static str {
    "p.path, COALESCE(NULLIF((SELECT m.name FROM MEDIA_TABLE m WHERE m.path = p.path LIMIT 1), ''), p.title), COALESCE(NULLIF((SELECT m.artist FROM MEDIA_TABLE m WHERE m.path = p.path LIMIT 1), ''), p.artist), p.seconds, p.present, COALESCE(p.entry_kind,0), COALESCE(p.feed_id,0), COALESCE(p.episode_id,0), COALESCE(p.enclosure,''), COALESCE(p.feed_title,''), COALESCE(p.image,''), COALESCE(p.feed_url,''), COALESCE(p.guid,'')"
}

/// One row in, the table made if need be.
pub fn append(name: &str, row: &Row) -> bool {
    let Some(q) = playlist_table(name) else { return false };
    let mut l = lib();
    let ok = l.db.is_some()
        && create_locked(&l, &q)
        && { ensure_columns_locked(&l, &q); ensure_existing_meta_locked(&l, name); true }
        && l.prepare(&insert_sql(&q)).is_some_and(|mut s| {
            bind_row(&mut s, row);
            s.step() == Step::Done
        });
    if ok {
        l.bump(Gen::Playlists);
    }
    ok
}

/// A page of entries, every row whether present or not.
pub fn page(name: &str, offset: usize, count: usize) -> Vec<Row> {
    if count == 0 {
        return Vec::new();
    }
    with_existing(name, Vec::new(), |l, q| {
        let mut out = Vec::new();
        if let Some(mut s) = l.prepare(&format!("SELECT {} FROM {q} p ORDER BY p.idx LIMIT ? OFFSET ?", select_cols())) {
            s.bind_i64(1, count as i64).bind_i64(2, offset as i64);
            while out.len() < count && s.step() == Step::Row {
                out.push(read_row(&s));
            }
        }
        (out, false)
    })
}

/// Every row.
pub fn rows(name: &str) -> Vec<Row> {
    page(name, 0, usize::MAX >> 1)
}

/// Writes a playlist a row at a time: one transaction for the lot when one
/// will start (a scan may hold one), the lock given back between rows so
/// the caller can ask the index what the next one says.
pub struct Writer {
    sql: String,
    failed: bool,
    owns_transaction: bool,
}

impl Writer {
    pub fn begin(name: &str) -> Option<Writer> {
        let q = playlist_table(name)?;
        let l = lib();
        if l.db.is_none() || !create_locked(&l, &q) {
            return None;
        }
        ensure_columns_locked(&l, &q);
        ensure_existing_meta_locked(&l, name);
        let sql = insert_sql(&q);
        if l.prepare(&sql).is_none() {
            return None;
        }
        let owns_transaction = l.exec_quiet("BEGIN");
        Some(Writer { sql, failed: false, owns_transaction })
    }

    pub fn row(&mut self, row: &Row) -> bool {
        if self.failed {
            return false;
        }
        let l = lib();
        let ok = l.prepare(&self.sql).is_some_and(|mut s| {
            bind_row(&mut s, row);
            s.step() == Step::Done
        });
        self.failed |= !ok;
        ok
    }

    /// Committed when `keep` and nothing failed.
    pub fn end(self, keep: bool) -> bool {
        let ok = keep && !self.failed;
        let mut l = lib();
        if self.owns_transaction {
            l.exec(if ok { "COMMIT" } else { "ROLLBACK" });
        }
        l.bump(Gen::Playlists);
        ok
    }
}

pub fn append_all(name: &str, rows: &[Row]) -> bool {
    let Some(mut w) = Writer::begin(name) else { return false };
    let ok = rows.iter().all(|r| w.row(r));
    w.end(ok)
}

/// Moves one shown entry from one position to another: the idx values of
/// the stretch between are permuted among themselves, the dragged row
/// parked on -1 first so no update lands on an occupied key.
pub fn move_entry(name: &str, from: usize, to: usize) -> bool {
    if from == to {
        return false;
    }
    let (low, high) = (from.min(to), from.max(to));
    let span = high - low + 1;
    with_existing(name, false, |l, q| {
        let mut keys = Vec::with_capacity(span);
        if let Some(mut s) = l.prepare(&format!("SELECT p.idx FROM {q} p WHERE {PLAYLIST_SHOWN} ORDER BY p.idx LIMIT ? OFFSET ?")) {
            s.bind_i64(1, span as i64).bind_i64(2, low as i64);
            while keys.len() < span && s.step() == Step::Row {
                keys.push(s.i64(0));
            }
        }
        if keys.len() != span {
            return (false, false);
        }
        l.exec("BEGIN");
        let mut ok = false;
        if let Some(mut s) = l.prepare(&format!("UPDATE {q} SET idx=? WHERE idx=?")) {
            let mut set = |a: i64, b: i64| {
                s.bind_i64(1, a).bind_i64(2, b);
                let r = s.step() == Step::Done;
                s.reset();
                r
            };
            const PARKED: i64 = -1;
            ok = set(PARKED, keys[from - low]);
            if from < to {
                for i in from + 1..=to {
                    ok = ok && set(keys[i - 1 - low], keys[i - low]);
                }
            } else {
                for i in (to..from).rev() {
                    ok = ok && set(keys[i + 1 - low], keys[i - low]);
                }
            }
            ok = ok && set(keys[to - low], PARKED);
        }
        l.exec(if ok { "COMMIT" } else { "ROLLBACK" });
        (ok, ok)
    })
}

/// The first entry of `path` out.
pub fn remove_path(name: &str, path: &str) -> bool {
    if path.is_empty() {
        return false;
    }
    with_existing(name, false, |l, q| {
        let ok = l.prepare(&format!("DELETE FROM {q} WHERE idx=(SELECT idx FROM {q} WHERE path=? ORDER BY idx LIMIT 1)")).is_some_and(|mut s| {
            s.bind_text(1, path);
            s.step() == Step::Done
        }) && l.changes() > 0;
        (ok, ok)
    })
}

pub fn contains(name: &str, path: &str) -> bool {
    if path.is_empty() {
        return false;
    }
    with_existing(name, false, |l, q| {
        let found = l.prepare(&format!("SELECT 1 FROM {q} WHERE path=? LIMIT 1")).is_some_and(|mut s| {
            s.bind_text(1, path);
            s.step() == Step::Row
        });
        (found, false)
    })
}

/// Shown positions out; every idx read before anything is deleted.
pub fn remove_positions(name: &str, positions: &[i32]) -> usize {
    if positions.is_empty() {
        return 0;
    }
    with_existing(name, 0, |l, q| {
        let mut keys = Vec::new();
        if let Some(mut s) = l.prepare(&format!("SELECT p.idx FROM {q} p WHERE {PLAYLIST_SHOWN} ORDER BY p.idx LIMIT 1 OFFSET ?")) {
            for &p in positions.iter().filter(|&&p| p >= 0) {
                s.bind_int(1, p);
                if s.step() == Step::Row {
                    keys.push(s.i64(0));
                }
                s.reset();
            }
        }
        l.exec("BEGIN");
        let mut removed = 0;
        let mut ok = false;
        if let Some(mut s) = l.prepare(&format!("DELETE FROM {q} WHERE idx=?")) {
            ok = true;
            for k in &keys {
                s.bind_i64(1, *k);
                ok = s.step() == Step::Done;
                if !ok {
                    break;
                }
                if l.changes() > 0 {
                    removed += 1;
                }
                s.reset();
            }
        }
        l.exec(if ok { "COMMIT" } else { "ROLLBACK" });
        if !ok {
            removed = 0;
        }
        (removed, removed > 0)
    })
}

/// The number under the playlist's name: the entries shown.
pub fn count(name: &str) -> i64 {
    with_existing(name, 0, |l, q| (l.count_rows(&format!("SELECT COUNT(*) FROM {q} p WHERE {PLAYLIST_SHOWN}")), false))
}
