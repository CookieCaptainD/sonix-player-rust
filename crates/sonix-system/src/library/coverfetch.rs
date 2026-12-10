//! Fetch missing album covers from MusicBrainz / Cover Art Archive.
//!
//! Port of the C PR "Fetch covers from MusicBrainz across the library" (#27):
//! search MusicBrainz for a release matching album+artist, download the front
//! cover from Cover Art Archive, and save it as `cover.jpg` next to the track.
//! The batch scan walks albums that have no cover yet.

use std::fs;
use std::io::Write;
use std::path::Path;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Mutex, OnceLock};
use std::time::{Duration, Instant};

use crate::core::json;
use crate::library::albumart;
use crate::library::library::{self, Filter, List};
use crate::net::http;

const MB_API: &str = "https://musicbrainz.org/ws/2/release";
const CAA: &str = "https://coverartarchive.org/release";
const TIMEOUT_SECS: u32 = 25;
const MAX_JSON_BYTES: usize = 256 * 1024;
const MAX_IMAGE_BYTES: usize = 4 * 1024 * 1024;
const MAX_RESULTS: usize = 5;
const MB_INTERVAL: Duration = Duration::from_millis(1100);
const COVER_NAME: &str = "cover.jpg";

static NEGATIVE: OnceLock<Mutex<Vec<String>>> = OnceLock::new();
static LAST_MB: OnceLock<Mutex<Option<Instant>>> = OnceLock::new();
static RUNNING: AtomicBool = AtomicBool::new(false);

fn negative() -> &'static Mutex<Vec<String>> {
    NEGATIVE.get_or_init(|| Mutex::new(Vec::new()))
}

fn last_mb() -> &'static Mutex<Option<Instant>> {
    LAST_MB.get_or_init(|| Mutex::new(None))
}

pub fn busy() -> bool {
    RUNNING.load(Ordering::Relaxed)
}

pub fn key(album: &str, artist: &str) -> String {
    let mut out = String::with_capacity(album.len() + artist.len() + 1);
    for c in album.chars() {
        for lc in c.to_lowercase() {
            out.push(lc);
        }
    }
    out.push('|');
    for c in artist.chars() {
        for lc in c.to_lowercase() {
            out.push(lc);
        }
    }
    out
}

pub fn negative_has(k: &str) -> bool {
    if k.is_empty() {
        return false;
    }
    negative().lock().unwrap_or_else(|e| e.into_inner()).iter().any(|v| v == k)
}

pub fn negative_add(k: &str) {
    if k.is_empty() {
        return;
    }
    let mut g = negative().lock().unwrap_or_else(|e| e.into_inner());
    if !g.iter().any(|v| v == k) {
        if g.len() >= 256 {
            g.remove(0);
        }
        g.push(k.to_string());
    }
}

pub fn negative_clear() {
    negative().lock().unwrap_or_else(|e| e.into_inner()).clear();
}

fn pace_mb() {
    let mut g = last_mb().lock().unwrap_or_else(|e| e.into_inner());
    if let Some(last) = *g {
        let elapsed = last.elapsed();
        if elapsed < MB_INTERVAL {
            std::thread::sleep(MB_INTERVAL - elapsed);
        }
    }
    *g = Some(Instant::now());
}

fn url_encode(s: &str, out: &mut String) {
    for b in s.bytes() {
        match b {
            b'A'..=b'Z' | b'a'..=b'z' | b'0'..=b'9' | b'-' | b'_' | b'.' | b'~' => out.push(b as char),
            b' ' => out.push_str("%20"),
            _ => {
                out.push('%');
                const HEX: &[u8; 16] = b"0123456789ABCDEF";
                out.push(HEX[(b >> 4) as usize] as char);
                out.push(HEX[(b & 0x0F) as usize] as char);
            }
        }
    }
}

pub fn mb_query(album: &str, artist: &str) -> String {
    let mut out = String::from("query=release:");
    url_encode(album, &mut out);
    out.push_str("%20AND%20artist:");
    url_encode(artist, &mut out);
    out
}

fn is_supported_image(data: &[u8]) -> bool {
    data.len() >= 12
        && (data.starts_with(&[0xFF, 0xD8, 0xFF])
            || data.starts_with(&[0x89, b'P', b'N', b'G', 0x0D, 0x0A, 0x1A, 0x0A])
            || (data.starts_with(b"GIF8") && (data[4] == b'7' || data[4] == b'9') && data[5] == b'a'))
}

fn dir_of_track(track_path: &str) -> Option<&str> {
    let slash = track_path.rfind('/')?;
    if slash == 0 {
        Some("/")
    } else {
        Some(&track_path[..slash])
    }
}

fn save_cover(dir: &str, bytes: &[u8]) -> bool {
    if bytes.len() < 12 || bytes.len() > MAX_IMAGE_BYTES || !is_supported_image(bytes) {
        return false;
    }
    let target = format!("{dir}/{COVER_NAME}");
    if Path::new(&target).exists() {
        return false;
    }
    let tmp = format!("{target}.part.{}", std::process::id());
    let ok = (|| {
        let mut f = fs::File::create(&tmp).ok()?;
        f.write_all(bytes).ok()?;
        f.sync_all().ok()?;
        Some(())
    })()
    .is_some();
    if !ok {
        let _ = fs::remove_file(&tmp);
        return false;
    }
    if fs::rename(&tmp, &target).is_err() {
        let _ = fs::remove_file(&tmp);
        return false;
    }
    true
}

fn fetch_cover_bytes(url: &str) -> Option<Vec<u8>> {
    let (body, status) = http::get_ex(url, None, false, MAX_IMAGE_BYTES + 2, TIMEOUT_SECS);
    let body = body?;
    if !(200..300).contains(&status) {
        return None;
    }
    if body.len() < 12 || body.len() > MAX_IMAGE_BYTES || !is_supported_image(&body) {
        return None;
    }
    Some(body)
}

/// Search MusicBrainz for a release front cover URL. Returns Ok(Some(url)) on a
/// usable match, Ok(None) for no match / cached miss, Err for network failure.
pub fn search_cover_url(album: &str, artist: &str) -> Result<Option<String>, ()> {
    let album = album.trim();
    let artist = artist.trim();
    if album.is_empty() || artist.is_empty() {
        return Ok(None);
    }
    let k = key(album, artist);
    if negative_has(&k) {
        return Ok(None);
    }

    let query = mb_query(album, artist);
    let url = format!("{MB_API}/?{query}&fmt=json&limit={MAX_RESULTS}");
    pace_mb();
    let (body, status) = http::get_ex(&url, None, false, MAX_JSON_BYTES, TIMEOUT_SECS);
    let Some(body) = body else {
        if status == 404 {
            negative_add(&k);
            return Ok(None);
        }
        return Err(());
    };
    let text = String::from_utf8(body).map_err(|_| ())?;
    let Some(doc) = json::Doc::parse(&text) else {
        return Err(());
    };
    let root = doc.root();
    let Some(releases) = doc.get(root, "releases") else {
        negative_add(&k);
        return Ok(None);
    };
    if doc.ty(releases) != Some(json::Type::Array) || doc.len(releases) == 0 {
        negative_add(&k);
        return Ok(None);
    }
    let count = doc.len(releases).min(MAX_RESULTS);
    for i in 0..count {
        let Some(rel) = doc.at(releases, i) else { continue };
        if doc.ty(rel) != Some(json::Type::Object) {
            continue;
        }
        let Some(id) = doc.obj_str(rel, "id") else { continue };
        if id.is_empty() {
            continue;
        }
        return Ok(Some(format!("{CAA}/{id}/front-500")));
    }
    negative_add(&k);
    Ok(None)
}

#[derive(Clone, Debug, Default)]
pub struct BatchReport {
    pub total: usize,
    pub found: usize,
    pub not_found: usize,
    pub failed: usize,
    pub aborted: bool,
}

/// Fetch covers for albums that have no cover art. Runs synchronously (call on
/// a background thread). Stops early if `keep_going` returns false.
pub fn fetch_missing_covers(keep_going: impl Fn() -> bool) -> BatchReport {
    let mut report = BatchReport::default();
    // Collect candidates first so we don't hold the library state in awkward ways
    // and to avoid nested scans while iterating.
    let mut jobs: Vec<(String, String, String)> = Vec::new(); // (album, artist, track_path)
    library::for_each(List::Albums, Filter::None, None, |row| {
        let Some(path) = row.path.as_deref() else { return true };
        // Skip if it already has art (embedded or local file).
        if albumart::load_for_file(path).is_some() {
            return true;
        }
        // Also skip if folder already has a cover file (cheap guard; load_for_file
        // would have caught it, but keeps intent explicit).
        let album = row.name.clone();
        let artist = library::album_artist(&album).unwrap_or_default();
        jobs.push((album, artist, path.to_string()));
        true
    });

    report.total = jobs.len();
    for (album, artist, track_path) in jobs {
        if !keep_going() {
            report.aborted = true;
            break;
        }
        let k = key(&album, &artist);
        if negative_has(&k) {
            report.not_found += 1;
            continue;
        }
        match search_cover_url(&album, &artist) {
            Ok(Some(url)) => {
                if !keep_going() {
                    report.aborted = true;
                    break;
                }
                let Some(dir) = dir_of_track(&track_path) else {
                    report.failed += 1;
                    continue;
                };
                match fetch_cover_bytes(&url) {
                    Some(bytes) if save_cover(dir, &bytes) => {
                        report.found += 1;
                        crate::log_info!("coverfetch: saved cover for '{album}' / '{artist}'");
                    }
                    Some(_) => {
                        // Image invalid or target appeared; count as not found-ish.
                        report.failed += 1;
                    }
                    None => {
                        report.failed += 1;
                    }
                }
            }
            Ok(None) => {
                report.not_found += 1;
            }
            Err(()) => {
                // Network issue; don't poison negative cache.
                report.failed += 1;
            }
        }
    }
    report
}

/// Start a batch fetch on a background thread. Returns false if one is already
/// running.
pub fn start_batch() -> bool {
    if RUNNING.compare_exchange(false, true, Ordering::SeqCst, Ordering::SeqCst).is_err() {
        return false;
    }
    std::thread::spawn(|| {
        let report = fetch_missing_covers(|| true);
        RUNNING.store(false, Ordering::SeqCst);
        crate::log_info!(
            "coverfetch: batch done total={} found={} not_found={} failed={} aborted={}",
            report.total, report.found, report.not_found, report.failed, report.aborted
        );
    });
    true
}

/// Run batch synchronously and return report (useful for tests/manual calls).
pub fn run_batch_blocking() -> BatchReport {
    if RUNNING.compare_exchange(false, true, Ordering::SeqCst, Ordering::SeqCst).is_err() {
        return BatchReport { aborted: true, ..BatchReport::default() };
    }
    let report = fetch_missing_covers(|| true);
    RUNNING.store(false, Ordering::SeqCst);
    report
}
