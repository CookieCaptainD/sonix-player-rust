//! `src/system/streaming/qobuzcache.c`: Qobuz tracks downloaded to the card
//! and played like any file (decoder_open wants a path, seeking goes back,
//! and the queue, EQ, ReplayGain and progress bar then just work). The shared
//! engine is cachecore::Cache; 1 GB, pruned by last listen.

use super::cachecore::{self, Cache, Spec};

pub const DIR: &str = ".local/qobuz-cache";
pub const MAX_BYTES: i64 = 1024 * 1024 * 1024;
pub const CLEAR_EVERY: u32 = 10;
pub const PROTECTED_MAX: usize = 64;
const FETCH_TIMEOUT_SECS: u32 = 20;

/// FLAC unless said otherwise: nothing opens a FLAC named .bin.
fn extension_for(mime: &str) -> &'static str {
    if mime.is_empty() {
        "flac"
    } else if mime.contains("mpeg") || mime.contains("mp3") {
        "mp3"
    } else if mime.contains("mp4") || mime.contains("m4a") || mime.contains("aac") {
        "m4a"
    } else if mime.contains("wav") {
        "wav"
    } else {
        "flac"
    }
}

static CACHE: Cache = Cache::new(Spec {
    name: "qobuzcache",
    subdir: DIR,
    art: "qobuz-art",
    max_bytes: MAX_BYTES,
    ext: extension_for,
    mimes: &["audio/flac", "audio/mpeg", "audio/mp4", "audio/wav"],
    prune_spares_queue: false,
    seconds_head: false,
    no_url: "qobuz_no_track_address",
    unreachable: "qobuz_cannot_reach_qobuz",
    thread_name: "qobuz download",
    clear_every: CLEAR_EVERY,
    protected_max: PROTECTED_MAX,
});

pub fn last_error() -> String {
    CACHE.last_error()
}

pub fn dir() -> String {
    CACHE.dir()
}

pub fn set_root(sd_root: &str) {
    CACHE.set_root(sd_root, abandon_all);
}

pub fn ready() -> bool {
    CACHE.ready()
}

pub fn path(track_id: i64, mime: &str) -> String {
    CACHE.path(track_id, mime)
}

pub fn has(track_id: i64, mime: &str) -> Option<String> {
    CACHE.has(track_id, mime)
}

pub fn find(track_id: i64) -> Option<String> {
    CACHE.find(track_id)
}

pub fn bytes() -> i64 {
    CACHE.bytes()
}

pub fn clear() {
    CACHE.clear();
}

pub fn set_protected(paths: &[String]) {
    CACHE.set_protected(paths);
}

pub fn note_played(path: &str) {
    CACHE.note_played(path);
}

pub fn clear_on_exit() {
    CACHE.clear_on_exit();
}

pub fn owns(path: &str) -> bool {
    CACHE.owns(path)
}

/// The file name is the id: "12345678.flac".
pub fn track_id(path: &str) -> i64 {
    CACHE.id_of(path)
}

/// Which Qobuz album "show album" opens (titles repeat across albums).
pub fn album_id(path: &str) -> Option<String> {
    if !owns(path) {
        return None;
    }
    cachecore::read_tag(path, "album_id")
}

pub fn set_slow_start_cb(cb: Option<fn(i32)>) {
    CACHE.set_slow_start_cb(cb);
}

pub fn wait_idle() {
    super::streamturn::wait_idle();
}

pub fn abandon_all() {
    CACHE.core.abandon();
}

pub fn downloading_id() -> i64 {
    CACHE.core.downloading_id()
}

pub fn set_network_wanted(wanted: bool) {
    CACHE.core.set_network_wanted(wanted);
}

pub fn network_wanted() -> bool {
    CACHE.core.network_wanted()
}

/// Blocks for the prebuffer: workers only.
pub fn start(track_id: i64, url: &str, mime: &str, duration_secs: i32) -> Option<String> {
    CACHE.start(track_id, url, mime, duration_secs)
}

/// The tags (one key=value per line) and "<track>.jpg" beside the file.
#[allow(clippy::too_many_arguments)]
pub fn write_sidecars(
    track_id: i64,
    mime: &str,
    title: &str,
    artist: &str,
    album: &str,
    album_id: &str,
    track_number: i32,
    cover_url: &str,
) {
    let p = path(track_id, mime);
    if p.is_empty() {
        return;
    }
    cachecore::write_tags(
        &p,
        &[
            ("title", title.to_string()),
            ("artist", artist.to_string()),
            ("album", album.to_string()),
            ("album_id", album_id.to_string()),
            ("track", track_number.to_string()),
        ],
    );
    if !cover_url.is_empty() {
        cachecore::fetch_cover_to(&p, cover_url, FETCH_TIMEOUT_SECS);
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn paths() {
        set_root("/card");
        assert_eq!(path(5, ""), "/card/.local/qobuz-cache/5.flac");
        assert_eq!(path(5, "audio/mpeg"), "/card/.local/qobuz-cache/5.mp3");
        assert_eq!(track_id("/card/.local/qobuz-cache/5.flac"), 5);
    }
}
