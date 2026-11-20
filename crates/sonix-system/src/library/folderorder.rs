//! `folderorder.c`: the order of the tracks in one folder, by album, disc
//! and track number rather than by file name. The browser lists a folder in
//! this order and the queue a folder starts is built in the same one.
//!
//! A file's place comes from the library index; a file the index does not
//! hold yet is opened for its tags when the caller allows it and there are
//! few such files, and what was read is kept for the folder last asked about.

use std::cmp::Ordering;
use std::sync::Mutex;

/// How many files of one folder may be opened for their tags.
const TAG_READS: usize = 64;

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct Place {
    /// The album's place among the folder's albums, by name.
    pub album: u16,
    /// 1 for a file with no disc tag.
    pub disc: u16,
    /// 0 when the file's place on its record is not known.
    pub track: u16,
}

struct ReadPlace {
    name: String,
    album: String,
    disc: u16,
    track: u16,
}

struct ReadCache {
    folder: Option<String>,
    places: Vec<ReadPlace>,
}

static READ: Mutex<ReadCache> = Mutex::new(ReadCache { folder: None, places: Vec::new() });

fn clamp16(v: i32) -> u16 {
    v.clamp(0, u16::MAX as i32) as u16
}

struct Work {
    albums: Vec<String>,
    album_of: Vec<Option<usize>>,
    disc: Vec<u16>,
    track: Vec<u16>,
    known: Vec<bool>,
}

impl Work {
    fn album(&mut self, album: &str) -> usize {
        match self.albums.iter().position(|a| a.eq_ignore_ascii_case(album)) {
            Some(i) => i,
            None => {
                self.albums.push(album.to_string());
                self.albums.len() - 1
            }
        }
    }

    fn set(&mut self, i: usize, album: &str, disc: i32, track: i32) {
        self.known[i] = true;
        if track <= 0 {
            return; // in the index with no track number: still unknown
        }
        let id = self.album(album);
        self.album_of[i] = Some(id);
        self.disc[i] = clamp16(if disc > 0 { disc } else { 1 });
        self.track[i] = clamp16(track);
    }
}

fn is_cue_track(name: &str) -> bool {
    crate::library::cue::split_path(name).1 > 0
}

/// One place per name, a file (or a sheet's track, as its virtual name) in
/// `folder`. `read_tags` allows opening files the index does not hold.
pub fn places(folder: &str, names: &[String], read_tags: bool) -> Vec<Place> {
    let count = names.len();
    let mut out = vec![Place::default(); count];
    if count == 0 {
        return out;
    }
    let mut w = Work { albums: Vec::new(), album_of: vec![None; count], disc: vec![0; count], track: vec![0; count], known: vec![false; count] };
    let paths: Vec<String> = names.iter().map(|n| format!("{folder}/{n}")).collect();
    crate::library::library::track_places(&paths, |i, album, disc, track| w.set(i, album, disc, track));

    let mut to_read = 0;
    {
        let cache = READ.lock().unwrap_or_else(|e| e.into_inner());
        let same = cache.folder.as_deref() == Some(folder);
        for (i, name) in names.iter().enumerate() {
            if w.known[i] || name.is_empty() || is_cue_track(name) {
                continue;
            }
            match cache.places.iter().find(|r| r.name == *name).filter(|_| same) {
                Some(r) => {
                    let (a, d, t) = (r.album.clone(), r.disc as i32, r.track as i32);
                    w.set(i, &a, d, t);
                }
                None => to_read += 1,
            }
        }
    }

    if read_tags && to_read > 0 && to_read <= TAG_READS {
        for (i, name) in names.iter().enumerate() {
            if w.known[i] || name.is_empty() || is_cue_track(name) {
                continue;
            }
            // Opened without the lock: the queue asking meanwhile is not made
            // to wait for the card.
            let tags = crate::library::metadata::read(&paths[i]);
            w.set(i, &tags.album, tags.disc_number, tags.track_number);
            let mut cache = READ.lock().unwrap_or_else(|e| e.into_inner());
            if cache.folder.as_deref() != Some(folder) {
                cache.places.clear();
                cache.folder = Some(folder.to_string());
            }
            if cache.places.len() < TAG_READS && !cache.places.iter().any(|r| r.name == *name) {
                cache.places.push(ReadPlace { name: name.clone(), album: tags.album, disc: clamp16(if tags.disc_number > 0 { tags.disc_number } else { 1 }), track: clamp16(tags.track_number) });
            }
        }
    }

    // Albums by name, ties by first appearance.
    let mut by_name: Vec<usize> = (0..w.albums.len()).collect();
    by_name.sort_by(|&a, &b| cmp_ci(&w.albums[a], &w.albums[b]).then(a.cmp(&b)));
    let mut rank = vec![0u16; w.albums.len()];
    for (r, &a) in by_name.iter().enumerate() {
        rank[a] = clamp16(r as i32);
    }
    for i in 0..count {
        if let Some(a) = w.album_of[i] {
            out[i] = Place { album: rank[a], disc: w.disc[i], track: w.track[i] };
        }
    }
    out
}

fn cmp_ci(a: &str, b: &str) -> Ordering {
    a.bytes().map(|c| c.to_ascii_lowercase()).cmp(b.bytes().map(|c| c.to_ascii_lowercase()))
}

/// Record order: album, disc, track, every known place before every
/// unknown one. Equal when the places do not decide (order those by name).
pub fn cmp(a: &Place, b: &Place) -> Ordering {
    let (ka, kb) = (a.track > 0, b.track > 0);
    if ka != kb {
        return if ka { Ordering::Less } else { Ordering::Greater };
    }
    if !ka {
        return Ordering::Equal;
    }
    (a.album, a.disc, a.track).cmp(&(b.album, b.disc, b.track))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn ordering() {
        let p = |album, disc, track| Place { album, disc, track };
        let mut v = vec![p(0, 0, 0), p(1, 1, 2), p(0, 2, 1), p(0, 1, 9)];
        v.sort_by(cmp);
        assert_eq!(v, vec![p(0, 1, 9), p(0, 2, 1), p(1, 1, 2), p(0, 0, 0)]);
        // Nothing indexed, nothing read: every place unknown.
        let names = vec!["b.flac".to_string(), "a.cue?track=2".to_string()];
        assert_eq!(places("/nowhere", &names, false), vec![Place::default(); 2]);
    }
}
