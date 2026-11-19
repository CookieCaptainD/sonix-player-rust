//! What podcastcache.c, qobuzcache.c and tidalcache.c each carry a copy of:
//! the generation that abandons downloads, the socket an abandon shakes
//! loose, the episode/track downloading now, the write loop that feeds
//! growfile, the measured prebuffer, and the scan / prune / clear of a cache
//! directory that spares what grows, what is queued and what just played.

use super::streamturn::{STREAM_HEAD_MAX_SECS, STREAM_HEAD_SECS, STREAM_PREBUFFER, STREAM_PROBE};
use crate::decode::growfile;
use crate::net::http::{Stream, Waker};
use std::collections::VecDeque;
use std::io::Write;
use std::sync::atomic::{AtomicBool, AtomicU32, Ordering::Relaxed};
use std::sync::Mutex;

pub const CHUNK: usize = 32768;
const RECENT_MAX: usize = 8;
const PRUNE_MAX_ENTRIES: usize = 512;

/// The per-cache state that lives for the program.
pub struct Core {
    pub name: &'static str,
    generation: AtomicU32,
    /// The stream of the download in progress and its id (0 = none).
    active: Mutex<(Option<Waker>, i64)>,
    network_wanted: AtomicBool,
    protected: Mutex<Vec<String>>,
    recent: Mutex<VecDeque<String>>,
    played_since_clear: AtomicU32,
}

impl Core {
    pub const fn new(name: &'static str) -> Core {
        Core {
            name,
            generation: AtomicU32::new(1),
            active: Mutex::new((None, 0)),
            network_wanted: AtomicBool::new(false),
            protected: Mutex::new(Vec::new()),
            recent: Mutex::new(VecDeque::new()),
            played_since_clear: AtomicU32::new(0),
        }
    }

    pub fn generation(&self) -> u32 {
        self.generation.load(Relaxed)
    }

    /// Raises the generation and closes the socket under a blocked recv(),
    /// so the downloader lets go of the turn at once.
    pub fn abandon(&self) {
        self.generation.fetch_add(1, Relaxed);
        if let Some(w) = &self.active.lock().unwrap_or_else(|e| e.into_inner()).0 {
            w.wake();
        }
    }

    pub fn downloading_id(&self) -> i64 {
        self.active.lock().unwrap_or_else(|e| e.into_inner()).1
    }

    pub fn set_active_id(&self, id: i64) {
        self.active.lock().unwrap_or_else(|e| e.into_inner()).1 = id;
    }

    pub fn set_active_stream(&self, waker: Option<Waker>, id: i64) {
        *self.active.lock().unwrap_or_else(|e| e.into_inner()) = (waker, id);
    }

    /// Out of sight of any abandon, and the id no longer advertised.
    pub fn clear_active(&self, id: i64) {
        let mut a = self.active.lock().unwrap_or_else(|e| e.into_inner());
        a.0 = None;
        if a.1 == id {
            a.1 = 0;
        }
    }

    pub fn set_network_wanted(&self, wanted: bool) {
        self.network_wanted.store(wanted, Relaxed);
    }

    pub fn network_wanted(&self) -> bool {
        self.network_wanted.load(Relaxed)
    }

    pub fn set_protected(&self, paths: &[String], max: usize) {
        *self.protected.lock().unwrap_or_else(|e| e.into_inner()) =
            paths.iter().filter(|p| !p.is_empty()).take(max).cloned().collect();
    }

    fn is_protected_stem(&self, stem: &str) -> bool {
        self.protected.lock().unwrap_or_else(|e| e.into_inner()).iter().any(|p| p.starts_with(stem))
    }

    fn is_recent_stem(&self, stem: &str) -> bool {
        self.recent.lock().unwrap_or_else(|e| e.into_inner()).iter().any(|p| p.starts_with(stem))
    }

    /// A small ring of what just played: the window between "the file
    /// exists" and "the queue knows about it". True when a sweep is due.
    pub fn note_played(&self, path: &str, every: u32) -> bool {
        if !path.is_empty() {
            let mut r = self.recent.lock().unwrap_or_else(|e| e.into_inner());
            if r.len() >= RECENT_MAX {
                r.pop_front();
            }
            r.push_back(path.to_string());
        }
        let n = self.played_since_clear.fetch_add(1, Relaxed) + 1;
        if n < every {
            return false;
        }
        self.played_since_clear.store(0, Relaxed);
        true
    }

    /// `dir/name` without its last extension: "101.flac", "101.flac.tags" and
    /// "101.jpg" share "dir/101.flac" or "dir/101" as a prefix.
    fn stem(dir: &str, name: &str) -> String {
        let full = format!("{dir}/{name}");
        match name.rfind('.') {
            Some(dot) => full[..dir.len() + 1 + dot].to_string(),
            None => full,
        }
    }

    /// Spared: growing, queued, or just played.
    fn spared(&self, dir: &str, name: &str) -> bool {
        let stem = Self::stem(dir, name);
        growfile::prefix_is_growing(&stem) || self.is_protected_stem(&stem) || self.is_recent_stem(&stem)
    }

    /// Every file in `dir` (dot files skipped) with size and access time;
    /// the total counts everything, the list leaves out what grows.
    pub fn scan(&self, dir: &str) -> (Vec<Entry>, i64) {
        let mut out = Vec::new();
        let mut total = 0i64;
        let Ok(rd) = std::fs::read_dir(dir) else { return (out, 0) };
        for e in rd.flatten() {
            let name = e.file_name().to_string_lossy().into_owned();
            if name.starts_with('.') {
                continue;
            }
            let Ok(md) = std::fs::metadata(e.path()) else { continue };
            if !md.is_file() {
                continue;
            }
            total += md.len() as i64;
            if growfile::prefix_is_growing(&Self::stem(dir, &name)) {
                continue;
            }
            if out.len() < PRUNE_MAX_ENTRIES && name.len() < 64 {
                out.push(Entry { name, size: md.len() as i64, atime: atime(&md) });
            }
        }
        (out, total)
    }

    /// Least recently listened first, until `keep_room_for` fits under `max`.
    pub fn prune(&self, dir: &str, max: i64, keep_room_for: i64) {
        let (mut entries, mut total) = self.scan(dir);
        if total + keep_room_for <= max {
            return;
        }
        entries.sort_by_key(|e| e.atime);
        for e in entries {
            if total + keep_room_for <= max {
                break;
            }
            let stem = Self::stem(dir, &e.name);
            if self.is_protected_stem(&stem) || self.is_recent_stem(&stem) {
                continue;
            }
            if std::fs::remove_file(format!("{dir}/{}", e.name)).is_ok() {
                total -= e.size;
                crate::log_info!("{}: removed {} ({} KB)", self.name, e.name, e.size / 1024);
            }
        }
    }

    /// Removes the cache's files; `keep_playing` spares what is in use.
    pub fn clear(&self, dir: &str, keep_playing: bool) -> usize {
        let Ok(rd) = std::fs::read_dir(dir) else { return 0 };
        let mut removed = 0;
        for e in rd.flatten() {
            let name = e.file_name().to_string_lossy().into_owned();
            if name.starts_with('.') || (keep_playing && self.spared(dir, &name)) {
                continue;
            }
            if std::fs::remove_file(e.path()).is_ok() {
                removed += 1;
            }
        }
        removed
    }
}

#[derive(Clone, Debug)]
pub struct Entry {
    pub name: String,
    pub size: i64,
    pub atime: i64,
}

#[cfg(unix)]
fn atime(md: &std::fs::Metadata) -> i64 {
    use std::os::unix::fs::MetadataExt;
    md.atime()
}

#[cfg(not(unix))]
fn atime(md: &std::fs::Metadata) -> i64 {
    md.accessed().ok().and_then(|t| t.duration_since(std::time::UNIX_EPOCH).ok()).map_or(0, |d| d.as_secs() as i64)
}

/// mkdir -p.
pub fn ensure_dir(dir: &str, who: &str) -> bool {
    match std::fs::create_dir_all(dir) {
        Ok(()) => true,
        Err(e) => {
            crate::log_err!("{who}: cannot create {dir}: {e}");
            false
        }
    }
}

/// Removes every non-dot file of `dir`; how many went.
pub fn clear_dir(dir: &str) -> usize {
    let Ok(rd) = std::fs::read_dir(dir) else { return 0 };
    rd.flatten()
        .filter(|e| !e.file_name().to_string_lossy().starts_with('.'))
        .filter(|e| std::fs::remove_file(e.path()).is_ok())
        .count()
}

/// "<path without extension>.jpg": the name the cover loader looks for.
pub fn cover_path(path: &str) -> String {
    let base = match (path.rfind('.'), path.rfind('/')) {
        (Some(d), Some(s)) if d > s => &path[..d],
        (Some(d), None) => &path[..d],
        _ => path,
    };
    format!("{base}.jpg")
}

/// Fetches `url` to the cover beside `path` unless it is there already.
pub fn fetch_cover_to(path: &str, url: &str, timeout_secs: u32) -> bool {
    let cover = cover_path(path);
    if std::fs::metadata(&cover).is_ok_and(|m| m.len() > 0) {
        return true;
    }
    if url.is_empty() {
        return false;
    }
    // 8 MB: real covers reach 3000x3000.
    let Some(body) = crate::net::http::get(url, 8 * 1024 * 1024, timeout_secs).filter(|b| !b.is_empty()) else {
        return false;
    };
    if std::fs::write(&cover, &body).is_err() {
        let _ = std::fs::remove_file(&cover);
        return false;
    }
    true
}

/// Writes `lines` (key=value) to `<path>.tags` through a temporary file.
pub fn write_tags(path: &str, lines: &[(&str, String)]) {
    let tags = format!("{path}.tags");
    let tmp = format!("{tags}.tmp");
    let text: String = lines.iter().map(|(k, v)| format!("{k}={v}\n")).collect();
    if std::fs::write(&tmp, text).is_err() || std::fs::rename(&tmp, &tags).is_err() {
        let _ = std::fs::remove_file(&tmp);
    }
}

/// One key of `<path>.tags`, or None when absent or empty.
pub fn read_tag(path: &str, key: &str) -> Option<String> {
    let text = std::fs::read(format!("{path}.tags")).ok()?;
    let text = String::from_utf8_lossy(&text);
    text.lines().find_map(|l| l.strip_prefix(key)?.strip_prefix('=')).map(|v| v.trim_end_matches('\r').to_string()).filter(|v| !v.is_empty())
}

// ---------------------------------------------------------------------------
// the download
// ---------------------------------------------------------------------------

/// A file written straight to its final name while the decoder reads it, with
/// an empty "incomplete" marker beside it until everything arrived.
pub struct Download {
    pub id: i64,
    pub path: String,
    pub marker: String,
    pub stream: Stream,
    pub file: std::fs::File,
    pub done: i64,
    pub total: i64,
    pub generation: u32,
}

impl Download {
    /// Writes until `until` bytes (0: to the end). Err when it went wrong
    /// or the generation moved; Ok(true) when the stream ended.
    pub fn pump(&mut self, core: &Core, until: i64) -> Result<bool, ()> {
        let mut buf = vec![0u8; CHUNK];
        while until == 0 || self.done < until {
            if core.generation() != self.generation {
                return Err(()); // something else is being listened to now
            }
            let n = self.stream.read(&mut buf);
            if n < 0 {
                return Err(());
            }
            if n == 0 {
                return Ok(true);
            }
            // Written through before the new length is announced.
            if self.file.write_all(&buf[..n as usize]).is_err() {
                crate::log_err!("{}: write failed (card full?)", core.name);
                return Err(());
            }
            self.done += n as i64;
            growfile::progress(&self.path, self.done);
        }
        Ok(false)
    }

    /// Closes everything, records how it ended, and releases the turn last.
    pub fn end(self, core: &Core, mut ok: bool) {
        core.clear_active(self.id);
        let Download { id, path, marker, stream, file, done, total, .. } = self;
        // Unbuffered writes: nothing left to flush.
        drop(file);
        drop(stream);
        if ok && total > 0 && done != total {
            crate::log_err!("{}: {id} cut short at {done} of {total} bytes", core.name);
            ok = false;
        }
        if done == 0 {
            ok = false;
        }
        growfile::finish(&path, ok);
        if ok {
            let _ = std::fs::remove_file(&marker);
            crate::log_info!("{}: {id} complete ({} KB)", core.name, done / 1024);
        } else {
            crate::log_info!("{}: {id} not completed", core.name);
        }
        // After the marker: a waiter must not re-download what just finished.
        super::streamturn::release();
    }
}

/// The smallest head worth starting on: the headers must be in it.
pub const MIN_HEAD: i64 = 32 * 1024;

/// How much to hold before playing, from what the track consumes
/// (`total / duration`) and, after the probe, what the network gives.
pub fn initial_want(total: i64, duration_secs: i32) -> i64 {
    let mut want = STREAM_PREBUFFER as i64;
    if total > 0 && duration_secs > 0 {
        want = ((total as f64 / duration_secs as f64) * STREAM_HEAD_SECS) as i64;
        want = want.max(MIN_HEAD);
    }
    if total > 0 && total < want {
        want = total;
    }
    want
}

pub fn probe_size(want: i64) -> i64 {
    want.min(STREAM_PROBE as i64)
}

/// H >= total * (1 - M/R), a fifth of margin, capped at STREAM_HEAD_MAX_SECS
/// of audio; a measurement under a third of a second is no measurement.
pub fn measured_want(want: i64, total: i64, duration_secs: i32, done: i64, elapsed: f64) -> (i64, f64, f64) {
    let measured = if elapsed > 0.3 { done as f64 / elapsed } else { 0.0 };
    let required = total as f64 / duration_secs as f64;
    let mut want = want;
    if required > 0.0 {
        want = want.max((required * STREAM_HEAD_SECS) as i64).min(total);
    }
    if measured > 0.0 && required > 0.0 {
        let head = (total as f64 * (1.0 - measured / (required * 1.2))).min(required * STREAM_HEAD_MAX_SECS);
        if head > want as f64 {
            want = head as i64;
        }
        want = want.min(total);
    }
    (want, measured, required)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn prebuffer() {
        // 60 MB for an hour: 17 KB/s, three seconds of it but at least 32 KB.
        assert_eq!(initial_want(60_000_000, 3600), MIN_HEAD.max(50_000));
        assert_eq!(initial_want(0, 0), STREAM_PREBUFFER as i64);
        assert_eq!(initial_want(1000, 3600), 1000);
        // A network at half the rate: capped at twelve seconds of audio.
        let (w, m, r) = measured_want(50_000, 60_000_000, 3600, 8_333, 1.0);
        assert!((r - 16_666.6).abs() < 1.0 && (m - 8_333.0).abs() < 1.0);
        assert_eq!(w, (r * STREAM_HEAD_MAX_SECS) as i64);
        // Too short to count: only the floor.
        assert_eq!(measured_want(10, 60_000_000, 3600, 1, 0.1).0, (r * STREAM_HEAD_SECS) as i64);
    }

    #[test]
    fn stems_and_covers() {
        assert_eq!(Core::stem("/c", "101.flac.tags"), "/c/101.flac");
        assert_eq!(Core::stem("/c", "101.jpg"), "/c/101");
        assert_eq!(cover_path("/c/101.flac"), "/c/101.jpg");
        assert_eq!(cover_path("/c.d/101"), "/c.d/101.jpg");
    }

    #[test]
    fn tags_round_trip() {
        let dir = std::env::temp_dir().join(format!("sonix-tags-{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        let p = dir.join("1.mp3").to_string_lossy().into_owned();
        write_tags(&p, &[("title", "T".into()), ("feed_id", "42".into()), ("empty", String::new())]);
        assert_eq!(read_tag(&p, "feed_id").as_deref(), Some("42"));
        assert_eq!(read_tag(&p, "empty"), None);
        assert_eq!(read_tag(&p, "feed"), None);
        let _ = std::fs::remove_dir_all(&dir);
    }
}
