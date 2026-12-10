//! Album collections: named shelves of whole albums.

use super::library::collate::{self, ALBUM_KEY_SEP};
use super::library::{self as db, lib};

pub use super::library::collections::{Entry, Item, UpdateResult};

pub const NAME_MAX: usize = 200;

#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct Album {
    pub idx: i32,
    pub name: String,
    pub artist: String,
    pub path: String,
    pub value: String,
    pub missing: bool,
}

#[derive(Clone, Debug, Default, PartialEq, Eq)]
struct Snap {
    album: String,
    album_key: String,
    artist: String,
    folder: String,
    first_path: String,
}

fn folder_of(path: &str) -> String {
    path.rsplit_once('/').map(|(d, _)| d.to_string()).unwrap_or_default()
}

fn album_value(album: &str, key: &str) -> String {
    format!("{album}{ALBUM_KEY_SEP}{key}")
}

fn snap_from_value(value: &str) -> Option<Snap> {
    let (name, key) = value.split_once(ALBUM_KEY_SEP)?;
    let l = lib();
    // One representative track for this album group.
    let mut s = l.prepare(
        "SELECT IFNULL(album_artist,''), IFNULL(artist,''), IFNULL(path,'') \
         FROM MEDIA_TABLE WHERE album=?1 AND album_key=?2 ORDER BY COALESCE(disc,1), dis_id LIMIT 1",
    )?;
    s.bind_text(1, name).bind_text(2, key);
    if s.step() != crate::db::Step::Row {
        return None;
    }
    let album_artist = s.text_or_empty(0);
    let artist = s.text_or_empty(1);
    let first_path = s.text_or_empty(2);
    let artist = if !album_artist.is_empty() { album_artist } else { artist };
    let folder = folder_of(&first_path);
    Some(Snap { album: name.to_string(), album_key: key.to_string(), artist, folder, first_path })
}

fn snap_by_name_folded(name: &str) -> Vec<Snap> {
    let l = lib();
    let mut out = Vec::new();
    let folded = collate::fold_text(name);
    // scan album groups; no perfect index for folded compare, but albums table is small
    let Some(mut s) = l.prepare(
        "SELECT g.album, g.album_key, \
                IFNULL((SELECT COALESCE(NULLIF(m.album_artist,''), m.artist, '') FROM MEDIA_TABLE m WHERE m.album=g.album AND m.album_key=g.album_key ORDER BY COALESCE(m.disc,1), m.dis_id LIMIT 1),''), \
                IFNULL((SELECT m.path FROM MEDIA_TABLE m WHERE m.album=g.album AND m.album_key=g.album_key ORDER BY COALESCE(m.disc,1), m.dis_id LIMIT 1),'') \
         FROM ALBUM_GROUP_TABLE g",
    ) else { return out; };
    while s.step() == crate::db::Step::Row {
        let album = s.text_or_empty(0);
        if collate::fold_text(&album) != folded {
            continue;
        }
        let album_key = s.text_or_empty(1);
        let artist = s.text_or_empty(2);
        let first_path = s.text_or_empty(3);
        let folder = folder_of(&first_path);
        out.push(Snap { album, album_key, artist, folder, first_path });
    }
    out
}

fn snap_by_key(key: &str) -> Vec<Snap> {
    let l = lib();
    let mut out = Vec::new();
    let Some(mut s) = l.prepare(
        "SELECT g.album, g.album_key, \
                IFNULL((SELECT COALESCE(NULLIF(m.album_artist,''), m.artist, '') FROM MEDIA_TABLE m WHERE m.album=g.album AND m.album_key=g.album_key ORDER BY COALESCE(m.disc,1), m.dis_id LIMIT 1),''), \
                IFNULL((SELECT m.path FROM MEDIA_TABLE m WHERE m.album=g.album AND m.album_key=g.album_key ORDER BY COALESCE(m.disc,1), m.dis_id LIMIT 1),'') \
         FROM ALBUM_GROUP_TABLE g WHERE g.album_key=?1",
    ) else { return out; };
    s.bind_text(1, key);
    while s.step() == crate::db::Step::Row {
        let album = s.text_or_empty(0);
        let album_key = s.text_or_empty(1);
        let artist = s.text_or_empty(2);
        let first_path = s.text_or_empty(3);
        let folder = folder_of(&first_path);
        out.push(Snap { album, album_key, artist, folder, first_path });
    }
    out
}

fn folded_eq(a: &str, b: &str) -> bool {
    collate::fold_text(a) == collate::fold_text(b)
}

fn corroborated(item: &Item, cand: &Snap) -> bool {
    if !item.artist.is_empty() && !cand.artist.is_empty() && folded_eq(&item.artist, &cand.artist) {
        return true;
    }
    if !item.folder.is_empty() && !cand.folder.is_empty() && folded_eq(&item.folder, &cand.folder) {
        return true;
    }
    if item.artist.is_empty() && item.folder.is_empty() && cand.artist.is_empty() && cand.folder.is_empty() {
        return folded_eq(&item.album, &cand.album);
    }
    // if snapshots were empty on one side only, fall back to title match
    if item.artist.is_empty() && item.folder.is_empty() {
        return folded_eq(&item.album, &cand.album);
    }
    false
}

#[derive(Clone, Copy)]
enum ResolveStep {
    Exact,
    Healed,
    Missing,
}

fn resolve(item: &Item) -> (ResolveStep, Option<Snap>) {
    let value = album_value(&item.album, &item.album_key);
    if let Some(s) = snap_from_value(&value) {
        return (ResolveStep::Exact, Some(s));
    }
    // same key + folded album name, unique, corroborated
    let key_cands: Vec<Snap> = snap_by_key(&item.album_key)
        .into_iter()
        .filter(|c| folded_eq(&item.album, &c.album) && corroborated(item, c))
        .collect();
    if key_cands.len() == 1 {
        return (ResolveStep::Healed, Some(key_cands.into_iter().next().unwrap()));
    }
    // first_path -> track album value
    if !item.first_path.is_empty() && std::path::Path::new(&item.first_path).exists() {
        if let Some(v) = db::track_album_value(&item.first_path) {
            if let Some(s) = snap_from_value(&v) {
                if corroborated(item, &s) || (item.artist.is_empty() && item.folder.is_empty() && folded_eq(&item.album, &s.album)) {
                    return (ResolveStep::Healed, Some(s));
                }
            }
        }
    }
    // name + artist / name + folder
    let named = snap_by_name_folded(&item.album);
    if !item.artist.is_empty() {
        let m: Vec<Snap> = named.iter().filter(|c| folded_eq(&item.artist, &c.artist)).cloned().collect();
        if m.len() == 1 {
            return (ResolveStep::Healed, Some(m.into_iter().next().unwrap()));
        }
    }
    if !item.folder.is_empty() {
        let m: Vec<Snap> = named.into_iter().filter(|c| folded_eq(&item.folder, &c.folder)).collect();
        if m.len() == 1 {
            return (ResolveStep::Healed, Some(m.into_iter().next().unwrap()));
        }
    }
    (ResolveStep::Missing, None)
}

pub fn list() -> Vec<Entry> {
    db::collections::list()
}

pub fn exists(name: &str) -> (bool, i32) {
    let mut id = -1;
    let ok = db::collections::exists(name, &mut id);
    (ok, id)
}

pub fn create(name: &str) -> i32 {
    if name.trim().is_empty() || name.len() > NAME_MAX {
        return -1;
    }
    db::collections::create(name)
}

pub fn rename(id: i32, name: &str) -> bool {
    if name.trim().is_empty() || name.len() > NAME_MAX {
        return false;
    }
    db::collections::rename(id, name)
}

pub fn delete(id: i32) -> bool {
    db::collections::delete(id)
}

pub fn album_count(id: i32) -> i32 {
    db::collections::count(id)
}

pub fn albums_page(id: i32, offset: i32, count: i32) -> Vec<Album> {
    let items = db::collections::page(id, offset, count);
    let mut out = Vec::with_capacity(items.len());
    let mut changed = false;
    for item in items {
        let (step, snap) = resolve(&item);
        match step {
            ResolveStep::Exact => {
                let s = snap.unwrap();
                out.push(Album { idx: item.idx, name: s.album.clone(), artist: s.artist.clone(), path: s.first_path.clone(), value: album_value(&s.album, &s.album_key), missing: false });
            }
            ResolveStep::Healed => {
                let s = snap.unwrap();
                let new_item = Item { idx: item.idx, album: s.album.clone(), album_key: s.album_key.clone(), artist: s.artist.clone(), folder: s.folder.clone(), first_path: s.first_path.clone() };
                let _ = db::collections::update_item(id, item.idx, &new_item);
                changed = true;
                out.push(Album { idx: item.idx, name: s.album, artist: s.artist, path: s.first_path.clone(), value: album_value(&new_item.album, &new_item.album_key), missing: false });
            }
            ResolveStep::Missing => {
                out.push(Album { idx: item.idx, name: item.album.clone(), artist: item.artist.clone(), path: if std::path::Path::new(&item.first_path).exists() { item.first_path.clone() } else { String::new() }, value: String::new(), missing: true });
            }
        }
    }
    // If a merge happened, count changed; caller can re-read. Keep it simple.
    let _ = changed;
    out
}

pub fn add_albums(id: i32, values: &[String]) -> (i32, i32, bool) {
    let Some(mut w) = db::collections::Writer::begin(id) else { return (0, 0, false) };
    let mut skipped = 0i32;
    for v in values {
        let Some(snap) = snap_from_value(v) else { skipped += 1; continue; };
        let item = Item { idx: 0, album: snap.album, album_key: snap.album_key, artist: snap.artist, folder: snap.folder, first_path: snap.first_path };
        if !w.row(&item) {
            // writer failed
            let (_ok, added, skipped2) = w.end(false);
            return (added, skipped + skipped2, false);
        }
    }
    let (ok, added, skipped2) = w.end(true);
    (added, skipped + skipped2, ok)
}

pub fn remove_album(id: i32, position: i32) -> bool {
    db::collections::remove_positions(id, &[position]) > 0
}

pub fn track_paths(id: i32) -> Vec<String> {
    // collect all resolved album values in order, then expand to track paths
    let mut out = Vec::new();
    let mut offset = 0i32;
    const PAGE: i32 = 64;
    loop {
        let page = albums_page(id, offset, PAGE);
        if page.is_empty() {
            break;
        }
        let n = page.len() as i32;
        for a in page {
            if a.missing || a.value.is_empty() {
                continue;
            }
            // gather tracks for this album
            append_album_tracks(&a.value, &mut out);
            if out.len() >= 20000 {
                out.truncate(20000);
                return out;
            }
        }
        offset += n;
        if n < PAGE { break; }
    }
    out
}

fn append_album_tracks(value: &str, out: &mut Vec<String>) {
    let Some((name, key)) = value.split_once(ALBUM_KEY_SEP) else { return };
    let l = lib();
    let Some(mut s) = l.prepare(
        "SELECT path FROM MEDIA_TABLE WHERE album=?1 AND album_key=?2 ORDER BY COALESCE(disc,1), dis_id, id",
    ) else { return };
    s.bind_text(1, name).bind_text(2, key);
    while s.step() == crate::db::Step::Row {
        let p = s.text_or_empty(0);
        if !p.is_empty() { out.push(p); }
        if out.len() >= 20000 { break; }
    }
}

pub fn revision() -> u32 {
    db::collections::revision()
}
