//! `src/system/streaming/podcastcache.c`: episodes downloaded to the card
//! and played like any file, the third twin of qobuzcache and tidalcache (the
//! shared engine is cachecore::Cache). An episode has a direct URL; the
//! sidecar keeps the podcast id. 2 GB ceiling, pruned by last listen,
//! sparing the queue.

use super::cachecore::{self, Cache, Spec};
use super::podcastdl;

pub const DIR: &str = ".local/podcast-cache";
pub const MAX_BYTES: i64 = 2048 * 1024 * 1024;
pub const CLEAR_EVERY: u32 = 10;
pub const PROTECTED_MAX: usize = 64;
const FETCH_TIMEOUT_SECS: u32 = 20;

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

static CACHE: Cache = Cache::new(Spec {
    name: "podcastcache",
    subdir: DIR,
    art: "podcast-art",
    max_bytes: MAX_BYTES,
    ext: extension_for,
    mimes: &["audio/mpeg", "audio/mp4", "audio/opus", "audio/wav", "audio/flac"],
    prune_spares_queue: true,
    seconds_head: true,
    no_url: "podcast_this_episode_has_no_download_address",
    unreachable: "podcast_cannot_reach_the_podcast_server",
    thread_name: "podcast download",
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

pub fn path(episode_id: i64, mime: &str) -> String {
    CACHE.path(episode_id, mime)
}

pub fn has(episode_id: i64, mime: &str) -> Option<String> {
    CACHE.has(episode_id, mime)
}

pub fn find(episode_id: i64) -> Option<String> {
    CACHE.find(episode_id)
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

/// Any episode on the card: this cache or the Podcast folder.
pub fn is_episode(path: &str) -> bool {
    owns(path) || podcastdl::owns(path)
}

pub fn feed_id(path: &str) -> Option<i64> {
    tag(path, "feed_id").and_then(|t| crate::core::utils::strtoll(&t)).filter(|id| *id > 0)
}

pub fn tag(path: &str, key: &str) -> Option<String> {
    if !is_episode(path) {
        return None;
    }
    cachecore::read_tag(path, key)
}

/// The file name here ("12345678.mp3"), the sidecar for a kept one.
pub fn episode_id(path: &str) -> i64 {
    if podcastdl::owns(path) {
        return cachecore::read_tag(path, "episode_id").and_then(|t| crate::core::utils::strtoll(&t)).unwrap_or(0);
    }
    CACHE.id_of(path)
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
pub fn start(episode_id: i64, url: &str, mime: &str, duration_secs: i32) -> Option<String> {
    CACHE.start(episode_id, url, mime, duration_secs)
}

/// The podcast name as both artist and album; the cover fetched now only
/// when asked (the queue writes sixty sidecars at once).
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
