//! `src/system/streaming/tidalcache.c`: Tidal tracks to the card. Two
//! shapes: FILE (one socket, the shared cachecore engine, as Qobuz) and DASH
//! (one request per segment, unwrapped by mp4flac into a growing .flac).
//! The rest of the player sees the same growing file either way.

use super::cachecore::{self, Cache, Spec};
use super::tidal::{self, StreamKind, TrackStream};
use super::streamturn;
use crate::core::lang::tr;
use crate::decode::growfile;
use crate::library::mp4flac::{self, Mp4Flac};
use crate::net::http;

pub const DIR: &str = ".local/tidal-cache";
pub const MAX_BYTES: i64 = 1024 * 1024 * 1024;
pub const CLEAR_EVERY: u32 = 10;
pub const PROTECTED_MAX: usize = 64;
const FETCH_TIMEOUT_SECS: u32 = 20;
/// A segment is four seconds, a few hundred kilobytes.
const SEGMENT_LIMIT: usize = 8 * 1024 * 1024;
/// Segments in hand before playback starts.
const DASH_HEAD_SEGMENTS: i32 = 3;

fn extension_for(mime: &str) -> &'static str {
    if mime.is_empty() {
        "flac"
    } else if mime.contains("mpeg") || mime.contains("mp3") {
        "mp3"
    } else if mime.contains("flac") {
        "flac"
    } else if mime.contains("mp4") || mime.contains("m4a") || mime.contains("aac") {
        "m4a"
    } else {
        "flac"
    }
}

static CACHE: Cache = Cache::new(Spec {
    name: "tidalcache",
    subdir: DIR,
    art: "tidal-art",
    max_bytes: MAX_BYTES,
    ext: extension_for,
    mimes: &["audio/flac", "audio/mp4", "audio/mpeg"],
    prune_spares_queue: false,
    seconds_head: false,
    no_url: "tidal_no_track_address",
    unreachable: "tidal_cannot_reach_tidal",
    thread_name: "tidal download",
    clear_every: CLEAR_EVERY,
    protected_max: PROTECTED_MAX,
});

/// The codec before the container: a DASH "audio/mp4" with FLAC inside is a
/// .flac once unwrapped.
pub fn extension(stream: &TrackStream) -> &'static str {
    if stream.kind == StreamKind::Dash {
        return mp4flac::extension_for(&stream.codecs);
    }
    if stream.codecs.starts_with("flac") || stream.codecs.starts_with("fLaC") {
        return "flac";
    }
    extension_for(&stream.mime)
}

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

/// Every extension this cache may have used.
pub fn find(track_id: i64) -> Option<String> {
    ["flac", "m4a", "mp3"].iter().map(|e| CACHE.path_ext(track_id, e)).find(|p| Cache::have_file(p))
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

pub fn track_id(path: &str) -> i64 {
    CACHE.id_of(path)
}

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
    streamturn::wait_idle();
}

/// FILE: the socket is shaken loose; DASH: the next segment check notices.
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

// ---------------------------------------------------------------------------
// DASH
// ---------------------------------------------------------------------------

struct Dash {
    id: i64,
    path: String,
    marker: String,
    stream: TrackStream,
    unwrap: Mp4Flac<std::fs::File>,
    next: i64,
    generation: u32,
}

impl Dash {
    /// `count` segments, or to the end with 0. Ok(true): all arrived.
    fn pump(&mut self, count: i32) -> Result<bool, ()> {
        // In i64: two ints off the network can overflow.
        let last = self.stream.start_number as i64 + self.stream.segment_count as i64;
        let mut done_now = 0;
        while count == 0 || done_now < count {
            if self.next >= last {
                return Ok(true);
            }
            if CACHE.core.generation() != self.generation {
                return Err(());
            }
            let Some(url) = tidal::dash_segment_url(&self.stream, self.next as i32) else {
                crate::log_err!("tidalcache: cannot build segment {}", self.next);
                return Err(());
            };
            let Some(body) = http::get(&url, SEGMENT_LIMIT, FETCH_TIMEOUT_SECS) else {
                crate::log_err!("tidalcache: segment {} did not arrive", self.next);
                return Err(());
            };
            if body.is_empty() {
                // A silent gap in a file then marked complete.
                crate::log_err!("tidalcache: segment {} empty", self.next);
                return Err(());
            }
            if !self.unwrap.segment(&body) {
                return Err(());
            }
            growfile::progress(&self.path, self.unwrap.written);
            self.next += 1;
            done_now += 1;
        }
        Ok(false)
    }

    /// The header alone is not a track: nothing past it, no completion.
    fn end(self, mut ok: bool) {
        CACHE.core.clear_active(self.id);
        let done = self.unwrap.written;
        if ok && done <= self.unwrap.header_bytes {
            crate::log_err!("tidalcache: {} brought no samples", self.id);
            ok = false;
        }
        if done == 0 {
            ok = false;
        }
        drop(self.unwrap);
        growfile::finish(&self.path, ok);
        if ok {
            let _ = std::fs::remove_file(&self.marker);
            crate::log_info!("tidalcache: {} complete ({} KB)", self.id, done / 1024);
        } else {
            crate::log_info!("tidalcache: {} not completed", self.id);
        }
        streamturn::release();
    }
}

/// Fails before anything is open: the turn and the id go back here.
fn give_back(id: i64) -> Option<String> {
    CACHE.core.clear_active(id);
    streamturn::release();
    None
}

fn start_dash(id: i64, path: String, stream: &TrackStream, generation: u32) -> Option<String> {
    // The init segment carries the STREAMINFO: without it there is no FLAC.
    let Some(init) = http::get(&stream.init_url, SEGMENT_LIMIT, FETCH_TIMEOUT_SECS) else {
        let why = http::last_error().unwrap_or_default();
        CACHE.set_err(&if why.is_empty() { tr("tidal_cannot_reach_tidal") } else { why });
        return give_back(id);
    };
    // No Content-Length: estimated high (2 MB a segment), never prune(0).
    CACHE.core.prune_ex(&CACHE.dir(), MAX_BYTES, stream.segment_count as i64 * 2 * 1024 * 1024, false);
    let marker = cachecore::marker_path(&path);
    let _ = std::fs::File::create(&marker);
    let file = match std::fs::File::create(&path) {
        Ok(f) => f,
        Err(e) => {
            crate::log_err!("tidalcache: {path} does not open for writing: {e}");
            CACHE.set_err(&tr(if e.raw_os_error() == Some(28) { "card_full" } else { "card_write_failed" }));
            return give_back(id);
        }
    };
    let Some(unwrap) = Mp4Flac::begin(file, &stream.codecs, &init) else {
        CACHE.set_err(&tr("tidal_format_unsupported"));
        return give_back(id);
    };
    growfile::announce(&path, 0); // the total emerges as the file grows
    let mut d = Dash { id, path: path.clone(), marker, stream: stream.clone(), unwrap, next: stream.start_number as i64, generation };
    growfile::progress(&d.path, d.unwrap.written);

    let head = DASH_HEAD_SEGMENTS.min(stream.segment_count);
    let t0 = std::time::Instant::now();
    let finished = match d.pump(head) {
        Ok(f) => f,
        Err(()) => {
            CACHE.set_err(&tr(if CACHE.core.generation() != d.generation {
                "download_cancelled"
            } else {
                "download_interrupted"
            }));
            d.end(false);
            return None;
        }
    };
    if !finished {
        let elapsed = t0.elapsed().as_secs_f64();
        if elapsed >= 2.0 {
            if let Some(cb) = CACHE.slow_start_cb() {
                cb(elapsed as i32);
            }
        }
    }
    if finished {
        d.end(true); // short: all here
        return Some(path);
    }
    let started = d.unwrap.written;
    let spawned = std::thread::Builder::new().name("tidal download".into()).spawn(move || {
        crate::core::thread::be_background(Some("tidal download"));
        let ok = d.pump(0);
        d.end(ok == Ok(true));
    });
    if spawned.is_err() {
        CACHE.set_err(&tr("cannot_start_the_download"));
        growfile::finish(&path, false);
        return give_back(id);
    }
    crate::log_info!("tidalcache: {id} starts at {} KB (segments)", started / 1024);
    Some(path)
}

/// Downloads either shape and returns the path once enough is in hand.
pub fn start(track_id: i64, stream: &TrackStream, duration_secs: i32) -> Option<String> {
    CACHE.set_err("");
    if !ready() {
        crate::log_err!("tidalcache: no card to write to");
        CACHE.set_err(&tr("download_no_card"));
        return None;
    }
    match stream.kind {
        StreamKind::File if stream.url.is_empty() => {
            CACHE.set_err(&tr("tidal_no_track_address"));
            return None;
        }
        StreamKind::Dash if stream.init_url.is_empty() || stream.segment_count <= 0 => {
            CACHE.set_err(&tr("tidal_manifest_incomplete"));
            return None;
        }
        _ => {}
    }
    let path = CACHE.path_ext(track_id, extension(stream));
    if stream.kind == StreamKind::File {
        return CACHE.start_path(track_id, &path, &stream.url, duration_secs);
    }
    if Cache::have_file(&path) {
        return Some(path);
    }
    if !cachecore::ensure_dir(&dir(), "tidalcache") {
        CACHE.set_err(&tr("cache_folder_failed"));
        return None;
    }
    // Already downloading and playing: restarting would truncate it.
    if growfile::is_growing(&path) {
        return Some(path);
    }
    // One at a time, shared with every service; not abandoned from here.
    streamturn::acquire();
    // After the wait, or a change during it would cancel this at once.
    let generation = CACHE.core.generation();
    CACHE.core.set_active_id(track_id);
    start_dash(track_id, path, stream, generation)
}

/// The tags, with the cover's size so a changed setting re-fetches it.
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
    let want_px = tidal::cover_px();
    let same_size = cachecore::read_tag(&p, "cover_px").and_then(|t| t.parse::<i32>().ok()) == Some(want_px);
    cachecore::write_tags(
        &p,
        &[
            ("title", title.to_string()),
            ("artist", artist.to_string()),
            ("album", album.to_string()),
            ("album_id", album_id.to_string()),
            ("track", track_number.to_string()),
            ("cover_px", want_px.to_string()),
        ],
    );
    if cover_url.is_empty() {
        return;
    }
    let cover = cachecore::cover_path(&p);
    if same_size && std::fs::metadata(&cover).is_ok_and(|m| m.len() > 0) {
        return; // fetched already, at this size
    }
    match http::get(cover_url, 4 * 1024 * 1024, FETCH_TIMEOUT_SECS) {
        Some(body) => {
            let _ = std::fs::write(&cover, body);
        }
        None => crate::log_err!(
            "tidalcache: cover '{cover_url}' not downloaded: {}",
            http::last_error().unwrap_or_else(|| "no reason given".into())
        ),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn extensions() {
        let dash = TrackStream { kind: StreamKind::Dash, mime: "audio/mp4".into(), codecs: "flac".into(), ..Default::default() };
        assert_eq!(extension(&dash), "flac");
        let aac = TrackStream { kind: StreamKind::Dash, codecs: "mp4a.40.2".into(), ..Default::default() };
        assert_eq!(extension(&aac), "m4a");
        let file = TrackStream { kind: StreamKind::File, mime: "audio/mp4".into(), codecs: "fLaC".into(), ..Default::default() };
        assert_eq!(extension(&file), "flac");
        set_root("/card");
        assert_eq!(path(3, "audio/mp4"), "/card/.local/tidal-cache/3.m4a");
    }
}
