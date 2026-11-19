//! `src/system/streaming/podcastcache.c`: episodes downloaded to the card
//! and played like any file, the third twin of qobuzcache and tidalcache. An
//! episode has a direct URL; the sidecar keeps the podcast id. 2 GB ceiling
//! (an hour of talk is 60 MB), pruned by last listen.

use super::cachecore::{self, Core, Download};
use super::{podcastdl, streamturn};
use crate::core::lang::tr;
use crate::decode::growfile;
use crate::net::http;
use std::cell::RefCell;
use std::sync::{Mutex, Once};
use std::time::Instant;

pub const DIR: &str = ".local/podcast-cache";
pub const MAX_BYTES: i64 = 2048 * 1024 * 1024;
pub const CLEAR_EVERY: u32 = 10;
pub const PROTECTED_MAX: usize = 64;
const FETCH_TIMEOUT_SECS: u32 = 20;

static CORE: Core = Core::new("podcastcache");
static CACHE_DIR: Mutex<String> = Mutex::new(String::new());
static SLOW_START: Mutex<Option<fn(i32)>> = Mutex::new(None);

thread_local! {
    static LAST_ERROR: RefCell<String> = const { RefCell::new(String::new()) };
}

/// Why the last start() on this thread failed.
pub fn last_error() -> String {
    LAST_ERROR.with(|e| e.borrow().clone())
}

fn set_error(what: &str) {
    LAST_ERROR.with(|e| *e.borrow_mut() = what.to_string());
}

/// The cache directory, or "" with no card.
pub fn dir() -> String {
    CACHE_DIR.lock().unwrap_or_else(|e| e.into_inner()).clone()
}

pub fn set_root(sd_root: &str) {
    static REGISTER: Once = Once::new();
    REGISTER.call_once(|| streamturn::register_abandon(abandon_all));
    *CACHE_DIR.lock().unwrap_or_else(|e| e.into_inner()) =
        if sd_root.is_empty() { String::new() } else { format!("{sd_root}/{DIR}") };
}

pub fn ready() -> bool {
    !dir().is_empty()
}

/// Podcasts are overwhelmingly MP3: the fallback.
fn extension_for(mime: &str) -> &'static str {
    if mime.is_empty() || mime.contains("mpeg") || mime.contains("mp3") {
        "mp3"
    } else if mime.contains("mp4") || mime.contains("m4a") || mime.contains("aac") {
        "m4a"
    } else if mime.contains("ogg") || mime.contains("opus") {
        "opus"
    } else if mime.contains("wav") {
        "wav"
    } else if mime.contains("flac") {
        "flac"
    } else {
        "mp3"
    }
}

/// The path this episode would have, or "" with no card.
pub fn path(episode_id: i64, mime: &str) -> String {
    let d = dir();
    if d.is_empty() {
        return String::new();
    }
    format!("{d}/{episode_id}.{}", extension_for(mime))
}

fn marker_path(path: &str) -> String {
    format!("{path}.incompleto")
}

/// Downloaded in full: present, not empty, no "incomplete" marker.
pub fn has(episode_id: i64, mime: &str) -> Option<String> {
    let p = path(episode_id, mime);
    if p.is_empty() || std::path::Path::new(&marker_path(&p)).exists() {
        return None;
    }
    std::fs::metadata(&p).is_ok_and(|m| m.len() > 0).then_some(p)
}

/// Like has(), trying every extension this cache uses.
pub fn find(episode_id: i64) -> Option<String> {
    ["audio/mpeg", "audio/mp4", "audio/opus", "audio/wav", "audio/flac"].iter().find_map(|m| has(episode_id, m))
}

pub fn bytes() -> i64 {
    let d = dir();
    if d.is_empty() {
        0
    } else {
        CORE.scan(&d).1
    }
}

pub fn clear() {
    let d = dir();
    if !d.is_empty() {
        let n = CORE.clear(&d, false);
        crate::log_info!("podcastcache: cleared ({n} files)");
    }
}

pub fn set_protected(paths: &[String]) {
    CORE.set_protected(paths, PROTECTED_MAX);
}

/// A staging area, not a library: swept every CLEAR_EVERY episodes, sparing
/// what is in use.
pub fn note_played(path: &str) {
    let d = dir();
    if d.is_empty() || !CORE.note_played(path, CLEAR_EVERY) {
        return;
    }
    crate::log_info!("podcastcache: {CLEAR_EVERY} episodes since the last sweep, cleaning up");
    let n = CORE.clear(&d, true);
    crate::log_info!("podcastcache: cleared ({n} files)");
}

/// At shutdown: the episodes, and the covers in .local/podcast-art beside.
pub fn clear_on_exit() {
    let d = dir();
    if d.is_empty() {
        return;
    }
    crate::log_info!("podcastcache: shutting down, clearing the cache");
    let n = CORE.clear(&d, false);
    crate::log_info!("podcastcache: cleared ({n} files)");
    if let Some(parent) = std::path::Path::new(&d).parent() {
        let n = cachecore::clear_dir(&parent.join("podcast-art").to_string_lossy());
        crate::log_info!("podcastcache: covers cleared ({n} files)");
    }
}

pub fn owns(path: &str) -> bool {
    let d = dir();
    !d.is_empty() && path.starts_with(&d)
}

/// Any episode on the card: this cache or the Podcast folder.
pub fn is_episode(path: &str) -> bool {
    owns(path) || podcastdl::owns(path)
}

pub fn feed_id(path: &str) -> Option<i64> {
    if !is_episode(path) {
        return None;
    }
    cachecore::read_tag(path, "feed_id").and_then(|t| crate::core::utils::strtoll(&t)).filter(|id| *id > 0)
}

pub fn tag(path: &str, key: &str) -> Option<String> {
    if !is_episode(path) {
        return None;
    }
    cachecore::read_tag(path, key)
}

/// The id: the file name here ("12345678.mp3"), the sidecar for a kept one.
pub fn episode_id(path: &str) -> i64 {
    if podcastdl::owns(path) {
        return cachecore::read_tag(path, "episode_id").and_then(|t| crate::core::utils::strtoll(&t)).unwrap_or(0);
    }
    if !owns(path) {
        return 0;
    }
    let name = path.rsplit('/').next().unwrap_or(path);
    let digits = name.bytes().take_while(u8::is_ascii_digit).count();
    // The digits must run into the extension dot.
    if digits == 0 || name.as_bytes().get(digits) != Some(&b'.') {
        return 0;
    }
    name[..digits].parse::<i64>().ok().filter(|id| *id > 0).unwrap_or(0)
}

// ---------------------------------------------------------------------------
// downloading
// ---------------------------------------------------------------------------

pub fn set_slow_start_cb(cb: Option<fn(i32)>) {
    *SLOW_START.lock().unwrap_or_else(|e| e.into_inner()) = cb;
}

pub fn wait_idle() {
    streamturn::wait_idle();
}

pub fn abandon_all() {
    CORE.abandon();
}

pub fn downloading_id() -> i64 {
    CORE.downloading_id()
}

pub fn set_network_wanted(wanted: bool) {
    CORE.set_network_wanted(wanted);
}

pub fn network_wanted() -> bool {
    CORE.network_wanted()
}

fn interrupted(d: &Download) -> String {
    tr(if CORE.generation() != d.generation { "download_cancelled" } else { "download_interrupted" })
}

/// Starts downloading into the cache and returns the local path once enough
/// is in hand for the decoder; the rest arrives on its own thread. Blocks
/// for the prebuffer: workers only.
pub fn start(episode_id: i64, url: &str, mime: &str, duration_secs: i32) -> Option<String> {
    set_error("");
    if !ready() {
        crate::log_err!("podcastcache: no card to write to");
        set_error(&tr("download_no_card"));
        return None;
    }
    if url.is_empty() {
        set_error(&tr("podcast_this_episode_has_no_download_address"));
        return None;
    }
    if let Some(p) = has(episode_id, mime) {
        return Some(p);
    }
    if !cachecore::ensure_dir(&dir(), "podcastcache") {
        set_error(&tr("cache_folder_failed"));
        return None;
    }
    let path = path(episode_id, mime);
    let marker = marker_path(&path);
    // Already downloading, and being listened to: restarting would truncate
    // it under the decoder.
    if growfile::is_growing(&path) {
        return Some(path);
    }
    // One at a time. The running one is not abandoned here: prefetch calls
    // this too; abandoning belongs to whoever took a user command.
    streamturn::acquire();
    // After the wait, or a change during it would cancel this at once.
    let generation = CORE.generation();
    // Advertised now, before the seconds of DNS/TCP/TLS below.
    CORE.set_active_id(episode_id);

    let Some(stream) = http::Stream::open(url, FETCH_TIMEOUT_SECS) else {
        let why = http::last_error().unwrap_or_default();
        crate::log_err!("podcastcache: {episode_id} does not open{}{why}", if why.is_empty() { "" } else { ": " });
        set_error(&if why.is_empty() { tr("podcast_cannot_reach_the_podcast_server") } else { why });
        CORE.clear_active(episode_id);
        streamturn::release();
        return None;
    };
    let total = stream.content_length;
    CORE.prune(&dir(), MAX_BYTES, total.max(0));

    // The marker before the file: an orphan marker does nothing.
    let _ = std::fs::File::create(&marker);
    let file = match std::fs::File::create(&path) {
        Ok(f) => f,
        Err(e) => {
            crate::log_err!("podcastcache: {path} does not open for writing: {e}");
            set_error(&tr(if e.raw_os_error() == Some(28) { "card_full" } else { "card_write_failed" }));
            CORE.clear_active(episode_id);
            streamturn::release();
            return None;
        }
    };
    CORE.set_active_stream(stream.waker(), episode_id);
    growfile::announce(&path, total);
    let mut d = Download { id: episode_id, path: path.clone(), marker, stream, file, done: 0, total, generation };

    // The prebuffer, measured instead of guessed.
    let mut want = cachecore::initial_want(total, duration_secs);
    let probe = cachecore::probe_size(want);
    crate::log_info!(
        "podcastcache: {episode_id} runs {duration_secs} s for {} KB -> starting with {} KB",
        total / 1024,
        want / 1024
    );
    let t0 = Instant::now();
    let mut finished = match d.pump(&CORE, probe) {
        Ok(f) => f,
        Err(()) => {
            set_error(&interrupted(&d));
            d.end(&CORE, false);
            return None;
        }
    };
    if !finished && total > 0 && duration_secs > 0 {
        let (w, measured, required) =
            cachecore::measured_want(want, total, duration_secs, d.done, t0.elapsed().as_secs_f64());
        want = w;
        if measured > 0.0 && required > 0.0 {
            crate::log_info!(
                "podcastcache: {episode_id} needs {:.0} KB/s, the network gives {:.0} -> starting with {} KB of {}",
                required / 1024.0,
                measured / 1024.0,
                want / 1024,
                total / 1024
            );
            let wait_secs = ((want - d.done) as f64 / measured) as i32;
            if wait_secs >= 2 {
                if let Some(cb) = *SLOW_START.lock().unwrap_or_else(|e| e.into_inner()) {
                    cb(wait_secs);
                }
            }
        }
    }
    if !finished && d.done < want {
        match d.pump(&CORE, want) {
            Ok(f) => finished = f,
            Err(()) => {
                set_error(&interrupted(&d));
                d.end(&CORE, false);
                return None;
            }
        }
    }
    if finished {
        d.end(&CORE, true); // a short episode: all here already
        return Some(path);
    }
    let (started_done, started_total) = (d.done, d.total);
    let spawned = std::thread::Builder::new().name("podcast download".into()).spawn(move || {
        // Background: one core, and the interface needs it.
        crate::core::thread::be_background(Some("podcast download"));
        let ok = d.pump(&CORE, 0);
        d.end(&CORE, ok == Ok(true));
    });
    if spawned.is_err() {
        // The closure (and with it the download) is gone; the turn with it.
        set_error(&tr("cannot_start_the_download"));
        CORE.clear_active(episode_id);
        growfile::finish(&path, false);
        streamturn::release();
        return None;
    }
    crate::log_info!("podcastcache: {episode_id} starts at {} KB of {} KB", started_done / 1024, started_total.max(0) / 1024);
    Some(path)
}

// ---------------------------------------------------------------------------
// sidecars
// ---------------------------------------------------------------------------

/// The tags the catalogue knows and the file does not; the podcast name as
/// both artist and album. The cover is fetched now only when asked.
#[allow(clippy::too_many_arguments)]
pub fn write_sidecars(
    episode_id: i64,
    mime: &str,
    title: &str,
    feed_title: &str,
    feed_id: i64,
    feed_author: &str,
    feed_image: &str,
    cover_url: &str,
    fetch_cover_now: bool,
) {
    let p = path(episode_id, mime);
    if p.is_empty() {
        return;
    }
    cachecore::write_tags(
        &p,
        &[
            ("title", title.to_string()),
            ("artist", feed_title.to_string()),
            ("album", feed_title.to_string()),
            ("feed_id", feed_id.to_string()),
            ("feed_author", feed_author.to_string()),
            ("feed_image", feed_image.to_string()),
            ("cover_url", cover_url.to_string()),
        ],
    );
    if fetch_cover_now && !cover_url.is_empty() {
        cachecore::fetch_cover_to(&p, cover_url, FETCH_TIMEOUT_SECS);
    }
}

/// The cover when the episode's turn comes: cover_url, then feed_image.
pub fn ensure_cover(path: &str) -> bool {
    if !owns(path) {
        return false;
    }
    if std::fs::metadata(cachecore::cover_path(path)).is_ok_and(|m| m.len() > 0) {
        return true;
    }
    if let Some(url) = tag(path, "cover_url") {
        if cachecore::fetch_cover_to(path, &url, FETCH_TIMEOUT_SECS) {
            return true;
        }
    }
    tag(path, "feed_image").is_some_and(|url| cachecore::fetch_cover_to(path, &url, FETCH_TIMEOUT_SECS))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn paths_and_ids() {
        set_root("/card");
        assert_eq!(path(12, "audio/mpeg"), "/card/.local/podcast-cache/12.mp3");
        assert_eq!(path(12, "audio/x-m4a"), "/card/.local/podcast-cache/12.m4a");
        assert_eq!(path(12, ""), "/card/.local/podcast-cache/12.mp3");
        assert_eq!(episode_id("/card/.local/podcast-cache/16795090626.mp3"), 16795090626);
        assert_eq!(episode_id("/card/.local/podcast-cache/12abc.mp3"), 0);
        assert_eq!(episode_id("/elsewhere/12.mp3"), 0);
        assert!(owns("/card/.local/podcast-cache/1.mp3"));
    }
}
