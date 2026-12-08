//! The playlists' own tables in library.db, one "M3U_<name>" table each.
//! Positions passed in count the entries as the page shows them
//! (PLAYLIST_SHOWN), not the table's rows.

use super::{lib, playlist_table, Gen, Lib, PLAYLIST_ARTIST, PLAYLIST_PREFIX, PLAYLIST_SHOWN, PLAYLIST_TITLE};
use crate::db::{Step, Stmt};

/// One entry of a playlist.
#[derive(Clone, Debug, Default, PartialEq)]
pub struct Row {
    pub path: String,
    pub title: String,
    pub artist: String,
    pub seconds: i64,
    pub present: bool,
}

/// `idx` orders the rows. `mount` is neither read nor written; it stays so
/// every playlist table has the one shape.
fn create_locked(l: &Lib, quoted: &str) -> bool {
    l.exec(&format!("CREATE TABLE IF NOT EXISTS {quoted}(idx INTEGER PRIMARY KEY, path TEXT, title TEXT, artist TEXT, seconds INT, present INT, mount INT)"))
}

fn exists_locked(l: &Lib, name: &str) -> bool {
    // Table identifiers are case-insensitive to SQLite, so "hits" and "Hits"
    // are the same playlist table: compare case-insensitively or a differently-
    // cased import would be missed as a replacement.
    let Some(mut s) = l.prepare("SELECT 1 FROM sqlite_master WHERE type='table' AND name=? COLLATE NOCASE") else { return false };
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
                out.push(n);
            }
        }
    };
    out
}

/// Runs `f` with the lock and the quoted table when the playlist exists;
/// bumps the playlists' generation when it returns true.
fn with_existing<T>(name: &str, fail: T, f: impl FnOnce(&Lib, &str) -> (T, bool)) -> T {
    let Some(q) = playlist_table(name) else { return fail };
    let mut l = lib();
    if l.db.is_none() || !exists_locked(&l, name) {
        return fail;
    }
    let (r, changed) = f(&l, &q);
    if changed {
        l.bump(Gen::Playlists);
    }
    r
}

pub fn create(name: &str) -> bool {
    let Some(q) = playlist_table(name) else { return false };
    let mut l = lib();
    let ok = l.db.is_some() && !exists_locked(&l, name) && create_locked(&l, &q);
    if ok {
        l.bump(Gen::Playlists);
    }
    ok
}

pub fn drop_table(name: &str) -> bool {
    with_existing(name, false, |l, q| {
        let ok = l.exec(&format!("DROP TABLE {q}"));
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
        l.bump(Gen::Playlists);
    }
    ok
}

fn insert_sql(q: &str) -> String {
    format!("INSERT INTO {q}(path,title,artist,seconds,present) VALUES(?,?,?,?,?)")
}

fn bind_row(s: &mut Stmt, row: &Row) {
    s.bind_text(1, &row.path).bind_text(2, &row.title).bind_text(3, &row.artist).bind_i64(4, row.seconds).bind_int(5, row.present as i32);
}

/// One row in, the table made if need be.
pub fn append(name: &str, row: &Row) -> bool {
    let Some(q) = playlist_table(name) else { return false };
    let mut l = lib();
    let ok = l.db.is_some()
        && create_locked(&l, &q)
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
        if let Some(mut s) = l.prepare(&format!("SELECT p.path, {PLAYLIST_TITLE}, {PLAYLIST_ARTIST}, p.seconds, p.present FROM {q} p ORDER BY p.idx LIMIT ? OFFSET ?")) {
            s.bind_i64(1, count as i64).bind_i64(2, offset as i64);
            while out.len() < count && s.step() == Step::Row {
                out.push(Row { path: s.text_or_empty(0), title: s.text_or_empty(1), artist: s.text_or_empty(2), seconds: s.i64(3), present: s.int(4) != 0 });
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
        let sql = insert_sql(&q);
        if l.db.is_none() || !create_locked(&l, &q) || l.prepare(&sql).is_none() {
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
