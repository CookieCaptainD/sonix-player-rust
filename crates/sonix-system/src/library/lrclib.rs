//! `lrclib.c`: lyrics from LRCLIB (lrclib.net), searched by a track's tags,
//! and the one picked saved as an .lrc beside the track. Both block: not on
//! the interface thread.

use crate::core::json::{Doc, Type};
use crate::net::http;
use std::io::Write;

const LRCLIB_API: &str = "https://lrclib.net/api";
/// LRCLIB can keep a search quiet for well over ten seconds.
const TIMEOUT_SECS: u32 = 25;
/// It drops requests under load; the same request later goes through.
const ATTEMPTS: u32 = 3;
const RETRY_PAUSE_SECS: u64 = 2;
const FREE_ATTEMPTS: u32 = 1;
const FREE_TIMEOUT_SECS: u32 = 15;
const MAX_BYTES: usize = 1024 * 1024;
const DURATION_SLACK: i32 = 2;
const FIELD_MAX: usize = 160;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Outcome {
    NotFound,
    /// Only records that say the track has no words.
    Instrumental,
    /// No title or artist to search with.
    NoTags,
    Network,
}

#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct Record {
    pub track: String,
    pub artist: String,
    pub album: String,
    /// Seconds, 0 when the record does not say.
    pub duration: i32,
    pub synced: bool,
    /// Timed lyrics when there are some, plain otherwise.
    pub text: String,
}

fn cut(s: String) -> String {
    if s.len() < FIELD_MAX {
        return s;
    }
    let mut n = FIELD_MAX - 1;
    while !s.is_char_boundary(n) {
        n -= 1;
    }
    s[..n].to_string()
}

/// GET with retries; a 4xx other than 429 is an answer.
fn api_get(url: &str, attempts: u32, timeout: u32) -> (Option<Vec<u8>>, i32) {
    let mut status = 0;
    for attempt in 1..=attempts {
        let (body, st) = http::get_ex(url, None, false, MAX_BYTES, timeout);
        status = st;
        if body.is_some() {
            return (body, st);
        }
        let transient = st <= 0 || st == 429 || st >= 500;
        let why = http::last_error().map(|w| format!(": {w}")).unwrap_or_default();
        crate::log_err!("lrclib: attempt {attempt}/{attempts} failed (HTTP {st}{why})");
        if !transient || attempt == attempts {
            break;
        }
        std::thread::sleep(std::time::Duration::from_secs(RETRY_PAUSE_SECS * attempt as u64));
    }
    (None, status)
}

/// The records with words parsed out of a search answer; None when the
/// answer is not an array.
pub fn parse_records(body: &str, instrumental: &mut bool) -> Option<Vec<Record>> {
    let doc = Doc::parse(body)?;
    let root = doc.root();
    if doc.ty(root) != Some(Type::Array) {
        return None;
    }
    let mut out = Vec::new();
    for rec in doc.items(root) {
        if doc.ty(rec) != Some(Type::Object) {
            continue;
        }
        let text_of = |k: &str| doc.get(rec, k).filter(|&t| doc.ty(t) == Some(Type::String)).and_then(|t| doc.str(t)).filter(|s| !s.is_empty());
        let (text, synced) = match text_of("syncedLyrics") {
            Some(t) => (t, true),
            None => match text_of("plainLyrics") {
                Some(t) => (t, false),
                None => {
                    *instrumental |= doc.obj_bool(rec, "instrumental", false);
                    continue;
                }
            },
        };
        out.push(Record {
            track: cut(doc.obj_str(rec, "trackName").unwrap_or_default()),
            artist: cut(doc.obj_str(rec, "artistName").unwrap_or_default()),
            album: cut(doc.obj_str(rec, "albumName").unwrap_or_default()),
            duration: (doc.get(rec, "duration").and_then(|t| doc.float(t)).unwrap_or(0.0) + 0.5) as i32,
            synced,
            text,
        });
    }
    Some(out)
}

/// One search: Ok(records) or the reason there are none.
fn search(query: &str, attempts: u32, timeout: u32, list: &mut Vec<Record>, instrumental: &mut bool) -> Result<(), Outcome> {
    let url = format!("{LRCLIB_API}/search?{query}");
    if url.len() >= 3200 {
        return Err(Outcome::NotFound);
    }
    let (body, status) = api_get(&url, attempts, timeout);
    let Some(body) = body else { return Err(if status == 404 { Outcome::NotFound } else { Outcome::Network }) };
    match parse_records(&String::from_utf8_lossy(&body), instrumental) {
        Some(found) => {
            list.extend(found);
            Ok(())
        }
        None => Err(Outcome::Network),
    }
}

/// Within the slack of the length above all, then timed, the same album,
/// the closer length.
fn rank_of(r: &Record, duration: i32, album: &str) -> i32 {
    let mut score = 0;
    if duration > 0 && r.duration > 0 {
        let off = (r.duration - duration).abs();
        if off <= DURATION_SLACK {
            score += 1000;
        }
        score += (99 - off).max(0);
    }
    if r.synced {
        score += 200;
    }
    if !album.is_empty() && r.album.eq_ignore_ascii_case(album) {
        score += 100;
    }
    score
}

/// By title and artist, then the two as free text; the likeliest first.
pub fn search_lyrics(title: &str, artist: &str, album: &str, duration_secs: i32) -> Result<Vec<Record>, Outcome> {
    if title.is_empty() || artist.is_empty() {
        return Err(Outcome::NoTags);
    }
    let query = format!("track_name={}&artist_name={}", http::url_encode(title), http::url_encode(artist));
    let mut list = Vec::new();
    let mut instrumental = false;
    let mut result = search(&query, ATTEMPTS, TIMEOUT_SECS, &mut list, &mut instrumental);
    if result.is_ok() && list.is_empty() {
        result = Err(Outcome::NotFound);
    }
    if result == Err(Outcome::NotFound) && list.is_empty() {
        // The tags had their answer: a silent free-text search keeps it.
        let free = format!("q={}", http::url_encode(&format!("{title} {artist}")));
        let _ = search(&free, FREE_ATTEMPTS, FREE_TIMEOUT_SECS, &mut list, &mut instrumental);
    }
    if list.is_empty() {
        let outcome = match result {
            Err(Outcome::NotFound) if instrumental => Outcome::Instrumental,
            Err(o) => o,
            Ok(()) => Outcome::NotFound,
        };
        crate::log_err!("lrclib: '{title}' by '{artist}': {outcome:?}");
        return Err(outcome);
    }
    let duration = if duration_secs > 0 && duration_secs <= 3600 { duration_secs } else { 0 };
    // Stable: LRCLIB's own order between equals.
    list.sort_by_key(|r| std::cmp::Reverse(rank_of(r, duration, album)));
    crate::log_err!("lrclib: '{title}' by '{artist}': {} records", list.len());
    Ok(list)
}

/// "<dir>/<file name without extension>.lrc".
pub fn lrc_path_for(path: &str) -> String {
    let base_at = path.rfind('/').map_or(0, |s| s + 1);
    let stem = match path[base_at..].rfind('.') {
        Some(d) if d > 0 => base_at + d,
        _ => path.len(),
    };
    format!("{}.lrc", &path[..stem])
}

/// Written to a temporary name and renamed: no half file for load() to find.
pub fn save(path: &str, text: &str) -> bool {
    let target = lrc_path_for(path);
    let temp = format!("{target}.part");
    let result = (|| -> std::io::Result<()> {
        let mut f = std::fs::File::create(&temp)?;
        f.write_all(text.as_bytes())?;
        if !text.is_empty() && !text.ends_with('\n') {
            f.write_all(b"\n")?;
        }
        f.sync_all()?;
        drop(f);
        std::fs::rename(&temp, &target)
    })();
    match result {
        Ok(()) => {
            crate::log_err!("lrclib: saved {target} ({} bytes)", text.len());
            true
        }
        Err(_) => {
            let _ = std::fs::remove_file(&temp);
            crate::log_err!("lrclib: could not write {target}");
            false
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn records_and_ranking() {
        let body = r#"[{"trackName":"T","artistName":"A","albumName":"X","duration":181.6,"syncedLyrics":"[00:01.00]a","plainLyrics":"a"},
            {"trackName":"T","artistName":"A","albumName":"Y","duration":240,"syncedLyrics":null,"plainLyrics":"b"},
            {"instrumental":true,"syncedLyrics":null,"plainLyrics":null}]"#;
        let mut inst = false;
        let mut r = parse_records(body, &mut inst).unwrap();
        assert!(inst);
        assert_eq!(r.len(), 2);
        assert_eq!((r[0].duration, r[0].synced, r[1].synced), (182, true, false));
        r.sort_by_key(|x| std::cmp::Reverse(rank_of(x, 240, "y")));
        assert_eq!(r[0].album, "Y");
        assert_eq!(lrc_path_for("/m/a.b/song.flac"), "/m/a.b/song.lrc");
        assert_eq!(lrc_path_for("/m/a.b/song"), "/m/a.b/song.lrc");
        assert_eq!(lrc_path_for("/m/.hidden"), "/m/.hidden.lrc");
    }
}
