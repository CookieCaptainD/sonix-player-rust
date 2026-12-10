//! Album collections in library.db (SONIX_COLLECTION / SONIX_COLLECTION_ITEM).
//! Positions passed to remove are the item's stable `idx` values, not page
//! offsets.

use super::{lib, Gen, Lib};
use crate::db::Step;

#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct Item {
    pub idx: i32,
    pub album: String,
    pub album_key: String,
    pub artist: String,
    pub folder: String,
    pub first_path: String,
}

#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct Entry {
    pub id: i32,
    pub name: String,
    pub albums: i32,
}

fn bump(l: &mut Lib) {
    l.bump(Gen::Collections);
}

pub fn revision() -> u32 {
    lib().generation[Gen::Collections as usize]
}

pub fn list() -> Vec<Entry> {
    let l = lib();
    let mut out = Vec::new();
    let Some(mut s) = l.prepare(
        "SELECT c.id, c.name, (SELECT COUNT(*) FROM SONIX_COLLECTION_ITEM i WHERE i.collection = c.id) \
         FROM SONIX_COLLECTION c ORDER BY c.name COLLATE NOCASE, c.id",
    ) else {
        return out;
    };
    while s.step() == Step::Row {
        out.push(Entry { id: s.int(0), name: s.text_or_empty(1), albums: s.int(2) });
    }
    out
}

pub fn exists(name: &str, id_out: &mut i32) -> bool {
    *id_out = -1;
    let l = lib();
    let Some(mut s) = l.prepare("SELECT id FROM SONIX_COLLECTION WHERE name=?1 COLLATE NOCASE LIMIT 1") else { return false };
    s.bind_text(1, name);
    if s.step() == Step::Row {
        *id_out = s.int(0);
        return true;
    }
    false
}

pub fn create(name: &str) -> i32 {
    let mut l = lib();
    if l.db.is_none() {
        return -1;
    }
    // explicit case-insensitive duplicate check for a clear failure
    if let Some(mut s) = l.prepare("SELECT id FROM SONIX_COLLECTION WHERE name=?1 COLLATE NOCASE LIMIT 1") {
        s.bind_text(1, name);
        if s.step() == Step::Row {
            return -1;
        }
    }
    let now = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|d| d.as_secs() as i64)
        .unwrap_or(0);
    let ok = l
        .prepare("INSERT INTO SONIX_COLLECTION(name, created) VALUES(?1, ?2)")
        .is_some_and(|mut s| {
            s.bind_text(1, name).bind_i64(2, now);
            s.step() == Step::Done
        });
    if !ok {
        return -1;
    }
    let id_out = l.db.as_ref().map(|db| db.last_insert_rowid() as i32).unwrap_or(-1);
    if id_out >= 0 {
        bump(&mut l);
    }
    id_out
}

pub fn rename(id: i32, name: &str) -> bool {
    let mut l = lib();
    if l.db.is_none() {
        return false;
    }
    // allow renaming to same name (no-op) but block collision with another row
    if let Some(mut s) = l.prepare("SELECT id FROM SONIX_COLLECTION WHERE name=?1 COLLATE NOCASE AND id<>?2 LIMIT 1") {
        s.bind_text(1, name).bind_int(2, id);
        if s.step() == Step::Row {
            return false;
        }
    }
    let ok = l.prepare("UPDATE SONIX_COLLECTION SET name=?1 WHERE id=?2").is_some_and(|mut s| {
        s.bind_text(1, name).bind_int(2, id);
        s.step() == Step::Done
    }) && l.changes() >= 0;
    if ok {
        // no-op rename still fine; bump only if changed
        // sqlite changes() counts actual row changes; but we want success on same-name
        bump(&mut l);
    }
    ok
}

pub fn delete(id: i32) -> bool {
    let mut l = lib();
    if l.db.is_none() {
        return false;
    }
    l.exec("BEGIN");
    let mut ok = l.prepare("DELETE FROM SONIX_COLLECTION_ITEM WHERE collection=?1").is_some_and(|mut s| {
        s.bind_int(1, id);
        s.step() == Step::Done
    });
    ok = ok && l.prepare("DELETE FROM SONIX_COLLECTION WHERE id=?1").is_some_and(|mut s| {
        s.bind_int(1, id);
        s.step() == Step::Done
    });
    l.exec(if ok { "COMMIT" } else { "ROLLBACK" });
    if ok {
        bump(&mut l);
    }
    ok
}

pub fn count(id: i32) -> i32 {
    let l = lib();
    let Some(mut s) = l.prepare("SELECT COUNT(*) FROM SONIX_COLLECTION_ITEM WHERE collection=?1") else { return 0 };
    s.bind_int(1, id);
    if s.step() == Step::Row { s.int(0) } else { 0 }
}

pub fn page(id: i32, offset: i32, count: i32) -> Vec<Item> {
    let l = lib();
    let mut out = Vec::new();
    if count <= 0 {
        return out;
    }
    let Some(mut s) = l.prepare(
        "SELECT idx, album, album_key, IFNULL(artist,''), IFNULL(folder,''), IFNULL(first_path,'') \
         FROM SONIX_COLLECTION_ITEM WHERE collection=?1 ORDER BY idx LIMIT ?2 OFFSET ?3",
    ) else {
        return out;
    };
    s.bind_int(1, id).bind_int(2, count).bind_int(3, offset.max(0));
    while s.step() == Step::Row {
        out.push(Item {
            idx: s.int(0),
            album: s.text_or_empty(1),
            album_key: s.text_or_empty(2),
            artist: s.text_or_empty(3),
            folder: s.text_or_empty(4),
            first_path: s.text_or_empty(5),
        });
    }
    out
}

pub fn remove_positions(id: i32, positions: &[i32]) -> usize {
    if positions.is_empty() {
        return 0;
    }
    let mut l = lib();
    if l.db.is_none() {
        return 0;
    }
    l.exec("BEGIN");
    let mut removed = 0usize;
    let mut ok = true;
    if let Some(mut s) = l.prepare("DELETE FROM SONIX_COLLECTION_ITEM WHERE collection=?1 AND idx=?2") {
        for &p in positions {
            s.bind_int(1, id).bind_int(2, p);
            ok = s.step() == Step::Done;
            if !ok {
                break;
            }
            if l.changes() > 0 {
                removed += 1;
            }
            s.reset();
        }
    } else {
        ok = false;
    }
    l.exec(if ok { "COMMIT" } else { "ROLLBACK" });
    if !ok {
        return 0;
    }
    if removed > 0 {
        bump(&mut l);
    }
    removed
}

pub struct Writer {
    collection: i32,
    next_idx: i32,
    added: i32,
    skipped: i32,
    failed: bool,
    owns_tx: bool,
}

impl Writer {
    pub fn begin(collection: i32) -> Option<Self> {
        let l = lib();
        if l.db.is_none() {
            return None;
        }
        let mut next_idx = 0;
        if let Some(mut s) = l.prepare("SELECT COALESCE(MAX(idx), -1) + 1 FROM SONIX_COLLECTION_ITEM WHERE collection=?1") {
            s.bind_int(1, collection);
            if s.step() == Step::Row {
                next_idx = s.int(0);
            }
        }
        let owns_tx = l.exec_quiet("BEGIN");
        Some(Self { collection, next_idx, added: 0, skipped: 0, failed: false, owns_tx })
    }

    pub fn row(&mut self, item: &Item) -> bool {
        if self.failed {
            return false;
        }
        let l = lib();
        let ok = l.prepare(
            "INSERT OR IGNORE INTO SONIX_COLLECTION_ITEM(collection, idx, album, album_key, artist, folder, first_path) \
             VALUES(?1, ?2, ?3, ?4, ?5, ?6, ?7)",
        ).is_some_and(|mut s| {
            s.bind_int(1, self.collection)
                .bind_int(2, self.next_idx)
                .bind_text(3, &item.album)
                .bind_text(4, &item.album_key)
                .bind_text(5, &item.artist)
                .bind_text(6, &item.folder)
                .bind_text(7, &item.first_path);
            s.step() == Step::Done
        });
        if !ok {
            self.failed = true;
            return false;
        }
        if l.changes() > 0 {
            self.added += 1;
            self.next_idx += 1;
        } else {
            self.skipped += 1;
        }
        true
    }

    pub fn end(self, keep: bool) -> (bool, i32, i32) {
        let ok = keep && !self.failed;
        let mut l = lib();
        if self.owns_tx {
            l.exec(if ok { "COMMIT" } else { "ROLLBACK" });
        }
        if ok && self.added > 0 {
            bump(&mut l);
        }
        (ok, self.added, self.skipped)
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum UpdateResult {
    Failed,
    Updated,
    Merged,
}

/// Update a stored item after successful resolution, or merge it away if it now
/// collides with another row in the same collection.
pub fn update_item(id: i32, position: i32, item: &Item) -> UpdateResult {
    let mut l = lib();
    if l.db.is_none() {
        return UpdateResult::Failed;
    }
    l.exec("BEGIN");
    // If another row already holds this album value, merge (delete this one).
    let mut collision = false;
    if let Some(mut s) = l.prepare(
        "SELECT 1 FROM SONIX_COLLECTION_ITEM WHERE collection=?1 AND idx<>?2 AND album=?3 COLLATE NOCASE AND album_key=?4 LIMIT 1",
    ) {
        s.bind_int(1, id).bind_int(2, position).bind_text(3, &item.album).bind_text(4, &item.album_key);
        collision = s.step() == Step::Row;
    }
    let result = if collision {
        let ok = l.prepare("DELETE FROM SONIX_COLLECTION_ITEM WHERE collection=?1 AND idx=?2").is_some_and(|mut s| {
            s.bind_int(1, id).bind_int(2, position);
            s.step() == Step::Done
        });
        if ok { UpdateResult::Merged } else { UpdateResult::Failed }
    } else {
        let ok = l.prepare(
            "UPDATE SONIX_COLLECTION_ITEM SET album=?1, album_key=?2, artist=?3, folder=?4, first_path=?5 WHERE collection=?6 AND idx=?7",
        ).is_some_and(|mut s| {
            s.bind_text(1, &item.album).bind_text(2, &item.album_key).bind_text(3, &item.artist)
                .bind_text(4, &item.folder).bind_text(5, &item.first_path)
                .bind_int(6, id).bind_int(7, position);
            s.step() == Step::Done
        });
        if ok { UpdateResult::Updated } else { UpdateResult::Failed }
    };
    let ok = result != UpdateResult::Failed;
    l.exec(if ok { "COMMIT" } else { "ROLLBACK" });
    if ok {
        bump(&mut l);
    }
    result
}
