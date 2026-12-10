//! `playlists.c`: the user's playlists. The tables are library.db's (see
//! [`super::library::playlists`]); what is here is the M3U side: the
//! one-time move of a card's marked .m3u files into tables, Import, and
//! Backup as an ordinary extended M3U with the marker line on top:
//!
//! ```text
//! #EXTM3U
//! #[Sonix Playlist]
//! #EXTINF:213,Artist - Title
//! /mnt/sd/Music/Album/01 Title.flac
//! ```

use super::library::playlists as table;
use super::library::{self, state};
use std::io::{BufRead, BufReader, Write};
use std::sync::Mutex;
use std::time::Instant;

pub const MARKER: &str = "[Sonix Playlist]";
const MARKER_HEADER: &str = "#EXTM3U\n#[Sonix Playlist]\n";
/// Only the header is searched for the marker.
const MARKER_SEARCH_LINES: usize = 16;
/// How long one playlist may spend reading tags of entries the library
/// does not know.
const TAG_BUDGET_MS: u128 = 250;
const PAGE: usize = 32;
const IMPORT_MAX_ENTRIES: usize = 5000;
pub const IMPORT_MISSING_MAX: usize = 20;
const LINE_MAX: usize = 1023;

struct Dirs {
    card_root: String,
    dir: String,
    playlist_data: String,
    /// Cleared on each init: the next card has its own flag.
    migration_tried: bool,
}

static DIRS: Mutex<Dirs> = Mutex::new(Dirs { card_root: String::new(), dir: String::new(), playlist_data: String::new(), migration_tried: false });

fn dirs() -> std::sync::MutexGuard<'static, Dirs> {
    DIRS.lock().unwrap_or_else(|e| e.into_inner())
}

/// The card, and with it where backups live: <sd_root>/Playlist.
pub fn init(sd_root: &str) {
    let mut d = dirs();
    d.migration_tried = false;
    if sd_root.is_empty() {
        d.dir.clear();
        d.card_root.clear();
        return;
    }
    d.card_root = sd_root.to_string();
    d.dir = format!("{sd_root}/Playlist");
    d.playlist_data = format!("{sd_root}/playlist_data");
}

pub fn dir() -> String {
    dirs().dir.clone()
}

/// Made on demand: a card with no playlists does not grow an empty folder.
fn ensure_dir(dir: &str) -> bool {
    if dir.is_empty() {
        return false;
    }
    if let Ok(m) = std::fs::metadata(dir) {
        return m.is_dir();
    }
    match std::fs::create_dir(dir) {
        Ok(()) => true,
        Err(e) => {
            crate::log_err!("playlists: cannot create '{dir}': {e}");
            false
        }
    }
}

/// A name becomes a file name: what a FAT card cannot carry is refused.
pub fn name_is_usable(name: &str) -> bool {
    !name.is_empty() && !name.starts_with('.') && name.len() <= 200 && !name.chars().any(|c| "/\\:*?\"<>|".contains(c))
}

fn file_for(name: &str) -> Option<String> {
    let d = dir();
    (!d.is_empty() && name_is_usable(name)).then(|| format!("{d}/{name}.m3u"))
}

// ---------------------------------------------------------------------------
// reading lines
// ---------------------------------------------------------------------------

/// One line without its end of line, cut at the buffer the C read into.
fn read_line(r: &mut impl BufRead) -> Option<String> {
    let mut raw = Vec::new();
    if r.read_until(b'\n', &mut raw).ok()? == 0 {
        return None;
    }
    while matches!(raw.last(), Some(b'\n' | b'\r')) {
        raw.pop();
    }
    raw.truncate(LINE_MAX);
    Some(String::from_utf8_lossy(&raw).into_owned())
}

/// Past a byte order mark and the blanks in front.
fn line_body(line: &str) -> &str {
    line.strip_prefix('\u{FEFF}').unwrap_or(line).trim_start_matches([' ', '\t'])
}

/// The marker, written as a comment or bare.
fn is_marker_line(line: &str) -> bool {
    let l = line.trim_start_matches(['#', ' ', '\t']);
    l.len() >= MARKER.len() && l.as_bytes()[..MARKER.len()].eq_ignore_ascii_case(MARKER.as_bytes()) && l[MARKER.len()..].chars().all(|c| matches!(c, ' ' | '\t' | '\r'))
}

fn file_is_marked(path: &str) -> bool {
    let Ok(f) = std::fs::File::open(path) else { return false };
    let mut r = BufReader::new(f);
    for _ in 0..MARKER_SEARCH_LINES {
        let Some(line) = read_line(&mut r) else { break };
        let t = line_body(&line);
        if t.is_empty() {
            continue;
        }
        if is_marker_line(t) {
            return true;
        }
        if !t.starts_with('#') {
            break; // the first entry: the marker was not above it
        }
    }
    false
}

/// "." and ".." segments and doubled separators out of an absolute path,
/// without touching the disk. ".." at the root stays at the root.
fn collapse_dots(path: &str) -> String {
    if !path.starts_with('/') {
        return path.to_string();
    }
    let mut parts: Vec<&str> = Vec::new();
    for seg in path[1..].split('/') {
        match seg {
            "" | "." => {}
            ".." => {
                parts.pop();
            }
            s => parts.push(s),
        }
    }
    format!("/{}", parts.join("/"))
}

/// One line of a playlist as a path this player can open: a drive letter
/// (the stock player's "a:\Music\...") becomes the card, backslashes become
/// separators, and a relative path is read against `base` (the Playlist
/// folder when None).
fn resolve_entry(line: &str, base: Option<&str>) -> String {
    let line = line_body(line);
    let b = line.as_bytes();
    let card_root = dirs().card_root.clone();
    let drive = b.len() >= 3 && b[0].is_ascii_alphabetic() && b[1] == b':' && (b[2] == b'\\' || b[2] == b'/');
    let out = if drive {
        format!("{card_root}{}", &line[2..])
    } else if line.starts_with('/') {
        line.to_string()
    } else if line.starts_with('\\') {
        format!("{card_root}{line}")
    } else {
        let base = base.map(str::to_string).unwrap_or_else(|| {
            let d = dir();
            if d.is_empty() {
                ".".into()
            } else {
                d
            }
        });
        format!("{base}/{line}")
    };
    collapse_dots(&out.replace('\\', "/"))
}

/// Whether the file an entry points at is there and is something the queue
/// plays. A sheet's track needs its sheet.
fn entry_is_present(path: &str) -> bool {
    let (sheet, track) = super::cue::split_path(path);
    if track > 0 {
        return std::path::Path::new(sheet).exists();
    }
    crate::playback::playlist::is_playable_file(path) && std::path::Path::new(path).exists()
}

/// The tag-reading budget one list shares.
#[derive(Default)]
struct TagBudget {
    started: Option<Instant>,
    spent: bool,
}

/// What a row is called: the index, the track's tags (within the budget),
/// the #EXTINF text, the file name.
fn name_entry(path: &str, extinf: Option<&str>, budget: &mut TagBudget) -> (String, String) {
    let (mut title, mut artist) = library::track_names(path).unwrap_or_default();
    if title.is_empty() && !budget.spent {
        let started = *budget.started.get_or_insert_with(Instant::now);
        let meta = super::metadata::read(path);
        if !meta.title.is_empty() {
            title = meta.title;
        }
        if !meta.artist.is_empty() {
            artist = meta.artist;
        }
        if started.elapsed().as_millis() >= TAG_BUDGET_MS {
            budget.spent = true;
            crate::log_err!("playlists: too many entries the library does not know; the rest keep their file names (scan the library to name them)");
        }
    }
    if title.is_empty() {
        if let Some(e) = extinf.filter(|e| !e.is_empty()) {
            title = e.to_string();
        }
    }
    if title.is_empty() {
        title = path.rsplit('/').next().unwrap_or(path).to_string();
    }
    (title, artist)
}

/// The name and artist a track is listed under: the index's, else its tags,
/// else the file name for the title.
pub fn track_names(path: &str) -> (String, String) {
    if path.is_empty() {
        return Default::default();
    }
    let (mut title, mut artist) = library::track_names(path).unwrap_or_default();
    if title.is_empty() {
        let meta = super::metadata::read(path);
        if !meta.title.is_empty() {
            title = meta.title;
        }
        if !meta.artist.is_empty() {
            artist = meta.artist;
        }
    }
    if title.is_empty() {
        title = path.rsplit('/').next().unwrap_or(path).to_string();
    }
    (title, artist)
}

/// "#EXTINF:<seconds>,<title>" as (seconds, title).
fn parse_extinf(t: &str) -> Option<(i64, String)> {
    let rest = t.strip_prefix("#EXTINF:")?;
    let secs = super::metadata::strtol(rest.as_bytes()) as i64;
    Some((secs, rest.split_once(',').map_or(String::new(), |(_, title)| title.to_string())))
}

// ---------------------------------------------------------------------------
// the one-time move off the card
// ---------------------------------------------------------------------------

/// A .m3u straight into a playlist of its own; how many rows went in.
fn rows_from_file(name: &str, file: &str) -> usize {
    let Ok(f) = std::fs::File::open(file) else { return 0 };
    let Some(mut w) = table::Writer::begin(name) else { return 0 };
    let mut r = BufReader::new(f);
    let (mut count, mut ok) = (0, true);
    let mut pending: Option<(i64, String)> = None;
    let mut budget = TagBudget::default();
    while ok {
        let Some(line) = read_line(&mut r) else { break };
        let t = line_body(&line);
        if t.is_empty() {
            continue;
        }
        if t.starts_with('#') {
            if let Some(e) = parse_extinf(t) {
                pending = Some(e);
            }
            continue;
        }
        if is_marker_line(t) {
            continue;
        }
        let path = resolve_entry(t, None);
        let (seconds, extinf) = pending.take().unwrap_or((-1, String::new()));
        let (title, artist) = name_entry(&path, Some(&extinf), &mut budget);
        let present = entry_is_present(&path);
        ok = w.row(&table::Row { path, title, artist, seconds, present, ..Default::default() });
        if ok {
            count += 1;
        }
    }
    if !w.end(ok && count > 0) {
        return 0;
    }
    count
}

fn migrate_folder_once() {
    let dir = {
        let d = dirs();
        if d.migration_tried || d.dir.is_empty() {
            return;
        }
        d.dir.clone()
    };
    if state::playlists_migrated() {
        return;
    }
    dirs().migration_tried = true;
    let Ok(rd) = std::fs::read_dir(&dir) else {
        state::playlists_set_migrated(); // no folder, nothing to move, never again
        return;
    };
    let (mut moved, mut tracks) = (0, 0);
    for e in rd.flatten() {
        let file = e.file_name().to_string_lossy().into_owned();
        if file.len() < 5 || !file[file.len() - 4..].eq_ignore_ascii_case(".m3u") {
            continue;
        }
        let full = format!("{dir}/{file}");
        // Only the ones this player wrote.
        if full.len() >= 600 || !file_is_marked(&full) {
            continue;
        }
        let name = &file[..file.len() - 4];
        if !name_is_usable(name) || table::exists(name) {
            continue;
        }
        let n = rows_from_file(name, &full);
        if n > 0 {
            moved += 1;
            tracks += n;
        }
    }
    state::playlists_set_migrated();
    if moved > 0 {
        crate::log_err!("playlists: {moved} playlist{} ({tracks} tracks) moved from the card into the index; the files stay as backups", if moved == 1 { "" } else { "s" });
    }
}

// ---------------------------------------------------------------------------
// the playlists
// ---------------------------------------------------------------------------

/// Every playlist by name; the first call on a card also moves the old
/// .m3u files in.
pub fn names() -> Vec<String> {
    migrate_folder_once();
    table::names()
}

pub fn names_by_kind(kind: table::Kind) -> Vec<String> {
    migrate_folder_once();
    table::names_by_kind(kind)
}

pub fn kind(name: &str) -> table::Kind {
    table::get_kind(name)
}

pub fn exists(name: &str) -> bool {
    name_is_usable(name) && table::exists(name)
}

pub fn create(name: &str) -> bool {
    name_is_usable(name) && table::create(name)
}

pub fn create_kind(name: &str, kind: table::Kind) -> bool {
    name_is_usable(name) && table::create_kind(name, kind)
}

/// The seconds an #EXTINF wants; -1 when it cannot be had cheaply.
#[cfg(not(unix))]
fn track_seconds(_: &str) -> i64 {
    -1
}

#[cfg(unix)]
fn track_seconds(path: &str) -> i64 {
    use crate::decode::{decoder::Decoder, format};
    let f = format::detect(path);
    if f == format::Format::Unknown {
        return -1;
    }
    let Some(d) = Decoder::open_info(path, f) else { return -1 };
    let (frames, rate) = (d.total_pcm_frames(), d.sample_rate() as u64);
    if frames == 0 || rate == 0 {
        return -1;
    }
    ((frames + rate / 2) / rate) as i64
}

/// Appends a track, creating the playlist if need be; its names and length
/// are written down with it.
pub fn add_track(name: &str, path: &str) -> bool {
    if !name_is_usable(name) || path.is_empty() {
        return false;
    }
    let (title, artist) = track_names(path);
    table::append(name, &table::Row { path: path.to_string(), title, artist, seconds: track_seconds(path), present: true, ..Default::default() })
}

pub fn add_podcast_episode(
    name: &str,
    ep: &crate::streaming::podcast::Episode,
    feed_title: &str,
    feed_url: &str,
    feed_image: &str,
    local_path: Option<&str>,
) -> bool {
    if !name_is_usable(name) {
        return false;
    }
    let local = local_path.unwrap_or("");
    let present = !local.is_empty() && std::path::Path::new(local).exists();
    let row = table::Row {
        path: if present { local.to_string() } else { String::new() },
        title: if !ep.title.is_empty() { ep.title.clone() } else { ep.enclosure.clone() },
        artist: if !ep.feed_title.is_empty() { ep.feed_title.clone() } else { feed_title.to_string() },
        seconds: ep.duration_secs.max(0) as i64,
        present,
        entry_kind: table::EntryKind::Podcast as i32,
        feed_id: ep.feed_id,
        episode_id: ep.id,
        enclosure: ep.enclosure.clone(),
        feed_title: if !feed_title.is_empty() { feed_title.to_string() } else { ep.feed_title.clone() },
        image: if !ep.image.is_empty() { ep.image.clone() } else { feed_image.to_string() },
        feed_url: feed_url.to_string(),
        guid: String::new(),
    };
    table::append(name, &row)
}

pub fn remove_track(name: &str, path: &str) -> bool {
    name_is_usable(name) && !path.is_empty() && table::remove_path(name, path)
}

pub fn has_track(name: &str, path: &str) -> bool {
    name_is_usable(name) && !path.is_empty() && table::contains(name, path)
}

pub fn remove_positions(name: &str, positions: &[i32]) -> usize {
    if name_is_usable(name) {
        table::remove_positions(name, positions)
    } else {
        0
    }
}

/// Drops the playlist; its backup stays.
pub fn delete(name: &str) -> bool {
    name_is_usable(name) && table::drop_table(name)
}

/// Table names compare exactly: "prova" and "Prova" are two playlists.
pub fn rename(name: &str, new_name: &str) -> bool {
    name_is_usable(name) && name_is_usable(new_name) && table::rename(name, new_name)
}

/// The entries present, as (path, title, artist).
pub fn load(name: &str) -> Vec<(String, String, Option<String>)> {
    if !name_is_usable(name) {
        return Vec::new();
    }
    let capacity = count_tracks(name).max(0) as usize;
    let mut out = Vec::new();
    let mut offset = 0;
    while out.len() < capacity {
        let page = table::page(name, offset, PAGE);
        let got = page.len();
        for r in page.into_iter().filter(|r| r.present) {
            if out.len() >= capacity {
                break;
            }
            out.push((r.path, r.title, (!r.artist.is_empty()).then_some(r.artist)));
        }
        if got < PAGE {
            break;
        }
        offset += PAGE;
    }
    out
}

pub fn count_tracks(name: &str) -> i64 {
    if name_is_usable(name) {
        table::count(name)
    } else {
        0
    }
}

// ---------------------------------------------------------------------------
// import
// ---------------------------------------------------------------------------

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Location {
    SdRoot,
    Playlist,
    PlaylistData,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Candidate {
    /// What it would be called: the file name without extension.
    pub name: String,
    pub path: String,
    pub location: Location,
    /// A playlist already answers to `name`: importing replaces it.
    pub exists: bool,
}

fn has_playlist_extension(f: &str) -> bool {
    let l = f.to_ascii_lowercase();
    (l.len() >= 5 && l.ends_with(".m3u")) || (l.len() >= 6 && l.ends_with(".m3u8"))
}

/// The stem, what a card cannot carry replaced rather than refused.
fn name_from_file(file: &str) -> String {
    let stem = file.rfind('.').map_or(file, |d| &file[..d]);
    let mut s: String = stem.chars().map(|c| if "/\\:*?\"<>|".contains(c) { '_' } else { c }).collect();
    s.truncate(s.trim_end_matches(' ').len());
    let s = s.trim_start_matches('.');
    let mut s = s.to_string();
    if s.len() > 200 {
        let mut cut = 200;
        while !s.is_char_boundary(cut) {
            cut -= 1;
        }
        s.truncate(cut);
    }
    if s.is_empty() {
        "Playlist".into()
    } else {
        s
    }
}

fn consider(folder: &str, location: Location, max: usize, out: &mut Vec<Candidate>) {
    let Ok(rd) = std::fs::read_dir(folder) else { return };
    for e in rd.flatten() {
        if out.len() >= max {
            return;
        }
        let file = e.file_name().to_string_lossy().into_owned();
        if !has_playlist_extension(&file) {
            continue;
        }
        let full = format!("{folder}/{file}");
        if full.len() >= 512 || !std::fs::metadata(&full).is_ok_and(|m| m.is_file()) {
            continue;
        }
        let name = name_from_file(&file);
        let exists = table::exists(&name);
        out.push(Candidate { name, path: full, location, exists });
    }
}

/// Loose lists at the root of the card, the Playlist folder (where Backup
/// writes) and the stock player's playlist_data; by name.
pub fn importable(max: usize) -> Vec<Candidate> {
    let (root, dir, data) = {
        let d = dirs();
        (d.card_root.clone(), d.dir.clone(), d.playlist_data.clone())
    };
    let mut out = Vec::new();
    if root.is_empty() || max == 0 {
        return out;
    }
    consider(&root, Location::SdRoot, max, &mut out);
    if !dir.is_empty() {
        consider(&dir, Location::Playlist, max, &mut out);
    }
    if !data.is_empty() {
        consider(&data, Location::PlaylistData, max, &mut out);
    }
    out.sort_by(|a, b| a.name.to_ascii_lowercase().cmp(&b.name.to_ascii_lowercase()));
    out
}

#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct ImportResult {
    /// What the imported playlist ended up called.
    pub name: String,
    pub total: usize,
    pub found: usize,
    /// Of those, the ones the index found by file name.
    pub by_name: usize,
    pub missing: usize,
    /// The first IMPORT_MISSING_MAX of the missing, by file name.
    pub missing_names: Vec<String>,
}

struct Entry {
    path: String,
    title: Option<String>,
    seconds: i64,
    found: bool,
    by_name: bool,
    podcast: Option<table::Row>,
}

fn parse_sonix_podcast(line: &str) -> Option<table::Row> {
    let rest = line.strip_prefix("#SONIX-PODCAST;")?;
    let mut row = table::Row { entry_kind: table::EntryKind::Podcast as i32, present: false, seconds: -1, ..Default::default() };
    for part in rest.split(';') {
        let Some((k,v)) = part.split_once('=') else { continue };
        let v = v.replace("%3B", ";");
        match k {
            "feed_id" => row.feed_id = v.parse().unwrap_or(0),
            "episode_id" => row.episode_id = v.parse().unwrap_or(0),
            "feed_url" => row.feed_url = v,
            "guid" => row.guid = v,
            "image" => row.image = v,
            "enclosure" => row.enclosure = v,
            "feed_title" => row.feed_title = v,
            "title" => row.title = v,
            "artist" => row.artist = v,
            "seconds" => row.seconds = v.parse().unwrap_or(-1),
            _ => {}
        }
    }
    Some(row)
}

/// The source's name, or with a number added while one answers to it.
fn import_name(stem: &str) -> Option<String> {
    for attempt in 1..=99 {
        let name = if attempt == 1 {
            stem.to_string()
        } else {
            let mut s = stem.to_string();
            if s.len() > 190 {
                let mut c = 190;
                while !s.is_char_boundary(c) {
                    c -= 1;
                }
                s.truncate(c);
            }
            format!("{s} ({attempt})")
        };
        if !name_is_usable(&name) {
            return None;
        }
        if !table::exists(&name) {
            return Some(name);
        }
    }
    None
}

/// Imports one list: every entry resolved to a path that opens, the ones
/// the card does not have at that path looked up in the index by file
/// name. With `overwrite` a playlist of the same name is replaced, once the
/// new rows are all in. Slow; never on the interface thread.
pub fn import(source: &str, overwrite: bool) -> Option<ImportResult> {
    let f = std::fs::File::open(source).ok()?;
    let mut out = ImportResult::default();
    let source_dir = match source.rfind('/') {
        Some(0) => "/".to_string(),
        Some(s) => source[..s].to_string(),
        None => ".".to_string(),
    };
    let card_root = dirs().card_root.clone();

    let mut entries: Vec<Entry> = Vec::new();
    let mut r = BufReader::new(f);
    let mut pending: Option<(i64, String)> = None;
    while entries.len() < IMPORT_MAX_ENTRIES {
        let Some(line) = read_line(&mut r) else { break };
        let t = line_body(&line);
        if t.is_empty() || is_marker_line(t) {
            continue;
        }
        if t.starts_with('#') {
            if let Some(e) = parse_extinf(t) {
                pending = Some(e);
            }
            continue;
        }
        let mut path = resolve_entry(t, Some(&source_dir));
        let mut found = entry_is_present(&path);
        // A list in the Playlist folder often keeps paths from the card's
        // root: one more look there before the by-name search.
        let b = t.as_bytes();
        let drive = b.len() >= 3 && b[1] == b':' && (b[2] == b'\\' || b[2] == b'/');
        if !found && !t.starts_with('/') && !t.starts_with('\\') && !card_root.is_empty() && source_dir != card_root && !drive {
            let from_root = resolve_entry(t, Some(&card_root));
            if entry_is_present(&from_root) {
                path = from_root;
                found = true;
            }
        }
        let (seconds, title) = pending.take().map_or((-1, None), |(s, t)| (s, (!t.is_empty()).then_some(t)));
        entries.push(Entry { path, title, seconds, found, by_name: false, podcast: None });
    }
    out.total = entries.len();
    if entries.is_empty() {
        return None;
    }

    // The rest by file name, in one pass over the index.
    let names: Vec<String> = entries.iter().map(|e| if e.found { String::new() } else { e.path.rsplit('/').next().unwrap_or(&e.path).to_string() }).collect();
    if names.iter().any(|n| !n.is_empty()) {
        let mut hits: Vec<Option<String>> = vec![None; entries.len()];
        library::match_basenames(&names, |slot, path| {
            if slot < hits.len() && hits[slot].is_none() {
                hits[slot] = Some(path.to_string());
            }
        });
        for (e, hit) in entries.iter_mut().zip(hits) {
            // The index describes the card as scanned; the file may be gone.
            if let Some(h) = hit.filter(|h| entry_is_present(h)) {
                e.path = h;
                e.found = true;
                e.by_name = true;
            }
        }
    }
    for e in &entries {
        if e.found {
            out.found += 1;
            out.by_name += e.by_name as usize;
        } else {
            out.missing += 1;
            if out.missing_names.len() < IMPORT_MISSING_MAX {
                let mut n = e.path.rsplit('/').next().unwrap_or(&e.path).to_string();
                if n.len() > 95 {
                    let mut c = 95;
                    while !n.is_char_boundary(c) {
                        c -= 1;
                    }
                    n.truncate(c);
                }
                out.missing_names.push(n);
            }
        }
    }
    if out.found == 0 {
        return None; // an empty playlist is the worst outcome of Import
    }

    let stem = name_from_file(source.rsplit('/').next().unwrap_or(source));
    let replacing = overwrite && name_is_usable(&stem) && table::exists(&stem);
    let name = if replacing {
        let mut s = stem.clone();
        if s.len() > 180 {
            let mut c = 180;
            while !s.is_char_boundary(c) {
                c -= 1;
            }
            s.truncate(c);
        }
        let n = format!("{s} (import)");
        if table::exists(&n) {
            table::drop_table(&n);
        }
        n
    } else {
        import_name(&stem)?
    };

    let mut w = table::Writer::begin(&name)?;
    let mut budget = TagBudget::default();
    let (mut written, mut ok) = (0, true);
    for e in entries.iter().filter(|e| e.found) {
        let (title, artist) = name_entry(&e.path, e.title.as_deref(), &mut budget);
        ok = w.row(&table::Row { path: e.path.clone(), title, artist, seconds: e.seconds, present: true, ..Default::default() });
        if !ok {
            break;
        }
        written += 1;
    }
    if !w.end(ok && written > 0) {
        if replacing {
            table::drop_table(&name); // the old playlist stays as it was
        }
        return None;
    }
    out.name = if replacing && table::drop_table(&stem) && table::rename(&name, &stem) { stem } else { name };
    Some(out)
}

// ---------------------------------------------------------------------------
// backup
// ---------------------------------------------------------------------------

/// The playlist as <card>/Playlist/<name>.m3u, every entry included,
/// through a temporary file. Where it was written.
pub fn backup(name: &str) -> Option<String> {
    let target = file_for(name)?;
    if !ensure_dir(&dir()) {
        return None;
    }
    let temp = format!("{target}.tmp");
    let write = || -> std::io::Result<()> {
        let mut w = std::io::BufWriter::new(std::fs::File::create(&temp)?);
        w.write_all(MARKER_HEADER.as_bytes())?;
        let mut offset = 0;
        loop {
            let page = table::page(name, offset, PAGE);
            for r in &page {
                if r.entry_kind == table::EntryKind::Podcast as i32 {
                    writeln!(w, "#SONIX-PODCAST;feed_id={};episode_id={};feed_url={};guid={};image={};enclosure={};feed_title={};title={};artist={};seconds={}",
                        r.feed_id, r.episode_id, r.feed_url.replace(';', "%3B"), r.guid.replace(';', "%3B"),
                        r.image.replace(';', "%3B"), r.enclosure.replace(';', "%3B"), r.feed_title.replace(';', "%3B"),
                        r.title.replace(';', "%3B"), r.artist.replace(';', "%3B"), r.seconds)?;
                }
                if r.artist.is_empty() {
                    writeln!(w, "#EXTINF:{},{}", r.seconds, r.title)?;
                } else {
                    writeln!(w, "#EXTINF:{},{} - {}", r.seconds, r.artist, r.title)?;
                }
                let line = if !r.path.is_empty() { r.path.clone() } else { r.enclosure.clone() };
                if !line.is_empty() {
                    writeln!(w, "{}", line)?;
                }
            }
            if page.len() < PAGE {
                break;
            }
            offset += PAGE;
        }
        w.into_inner().map_err(|e| e.into_error())?.sync_all()
    };
    if let Err(e) = write().and_then(|_| std::fs::rename(&temp, &target)) {
        crate::log_err!("playlists: cannot write '{temp}': {e}");
        let _ = std::fs::remove_file(&temp);
        return None;
    }
    Some(target)
}

/// The backup file's (path, mtime, size).
pub fn file_stamp(name: &str) -> Option<(String, i64, i64)> {
    let path = file_for(name)?;
    let m = std::fs::metadata(&path).ok()?;
    #[cfg(unix)]
    let mtime = {
        use std::os::unix::fs::MetadataExt;
        m.mtime()
    };
    #[cfg(not(unix))]
    let mtime = m.modified().ok().and_then(|t| t.duration_since(std::time::UNIX_EPOCH).ok()).map_or(0, |d| d.as_secs() as i64);
    Some((path, mtime, m.len() as i64))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn lines_and_paths() {
        assert!(is_marker_line("#[sonix playlist]  "));
        assert!(is_marker_line("[Sonix Playlist]"));
        assert!(!is_marker_line("#[Sonix Playlist] x"));
        assert_eq!(collapse_dots("/a/./b//../c/"), "/a/c");
        assert_eq!(collapse_dots("/../x"), "/x");
        assert_eq!(line_body("\u{FEFF}  /a"), "/a");
        assert_eq!(parse_extinf("#EXTINF:213,A - B"), Some((213, "A - B".into())));
        assert_eq!(name_from_file("..My:List .m3u8"), "My_List");
        assert_eq!(name_from_file(".m3u"), "Playlist");
        assert!(name_is_usable("Sera") && !name_is_usable(".x") && !name_is_usable("a/b"));
        init("/mnt/sd");
        assert_eq!(resolve_entry("a:\\Music\\x.flac", None), "/mnt/sd/Music/x.flac");
        assert_eq!(resolve_entry("\\Music\\x.flac", None), "/mnt/sd/Music/x.flac");
        assert_eq!(resolve_entry("../Music/x.flac", None), "/mnt/sd/Music/x.flac");
        assert_eq!(resolve_entry("x.flac", Some("/d")), "/d/x.flac");
        init("");
    }
}
