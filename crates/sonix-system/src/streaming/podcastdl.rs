//! `src/system/streaming/podcastdl.c`: episodes kept on the card for good,
//! <card>/Podcast/<podcast>/<episode>.<ext>, with cover.jpg/png beside them,
//! the publication date as mtime and a podcastcache-style sidecar. One at a
//! time, written under a hidden ".<name>.part" and renamed when complete.

use super::podcast::Episode;
use super::podcaststate;
use crate::net::http;
use std::io::Write;
use std::sync::atomic::{AtomicBool, Ordering::Relaxed};
use std::sync::Mutex;

pub const FOLDER: &str = "Podcast";
const TIMEOUT_SECS: u32 = 20;
const CHUNK: usize = 32768;
/// Bytes of a file or folder name, before the extension.
const NAME_MAX: usize = 150;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum State {
    Idle,
    Running,
    Done,
    Failed,
    Cancelled,
}

struct Shared {
    state: State,
    done: i64,
    total: i64,
    active: Option<http::Waker>,
}

static S: Mutex<Shared> = Mutex::new(Shared { state: State::Idle, done: 0, total: 0, active: None });
static CANCEL: AtomicBool = AtomicBool::new(false);

fn st() -> std::sync::MutexGuard<'static, Shared> {
    S.lock().unwrap_or_else(|e| e.into_inner())
}

/// <card>/Podcast, or "" with no card.
pub fn root() -> String {
    crate::device::sd_root().map(|sd| format!("{sd}/{FOLDER}")).unwrap_or_default()
}

/// The media sync's episodes: `<card>/Sync/Podcasts`, one folder per show.
pub fn sync_root() -> String {
    let s = crate::library::library::scan::SYNC_FOLDER;
    let p = crate::library::library::scan::SYNC_NOT_MUSIC[1];
    crate::device::sd_root().map(|sd| format!("{sd}/{s}/{p}")).unwrap_or_default()
}

/// The same mapping as podcastcache's.
fn extension_for(mime: &str) -> &'static str {
    if mime.is_empty() {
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

/// A name the card accepts: FAT's forbidden characters gone, ':' as '-',
/// capped on a UTF-8 boundary, no leading or trailing dots and spaces.
pub fn safe_name(title: &str, fallback: &str) -> String {
    let src = title.as_bytes();
    let mut out: Vec<u8> = Vec::new();
    for (i, &c) in src.iter().enumerate() {
        if out.len() >= NAME_MAX {
            break;
        }
        if c < 0x20 || b"/\\*?\"<>|".contains(&c) {
            continue;
        }
        if c == b':' {
            // "Part 1: The start" -> "Part 1 - The start".
            if src.get(i + 1) == Some(&b' ') && out.len() + 2 <= NAME_MAX {
                out.push(b' ');
            }
            out.push(b'-');
            continue;
        }
        out.push(c);
    }
    // A cut inside a multi-byte character leaves its lead bytes behind.
    if out.len() == NAME_MAX {
        while out.last().is_some_and(|b| b & 0xC0 == 0x80) {
            out.pop();
        }
        if out.last().is_some_and(|b| b & 0x80 != 0) {
            out.pop();
        }
    }
    let s = String::from_utf8_lossy(&out).into_owned();
    let s = s.trim_end_matches([' ', '.']).trim_start_matches([' ', '.']);
    if s.is_empty() {
        fallback.to_string()
    } else {
        s.to_string()
    }
}

fn folder_of(feed_title: &str) -> Option<String> {
    let base = root();
    (!base.is_empty()).then(|| format!("{base}/{}", safe_name(feed_title, "Podcast")))
}

/// Where the episode is saved; None with no card.
pub fn path(episode: &Episode, feed_title: &str) -> Option<String> {
    let folder = folder_of(if feed_title.is_empty() { &episode.feed_title } else { feed_title })?;
    let name = safe_name(&episode.title, &episode.id.to_string());
    Some(format!("{folder}/{name}.{}", extension_for(&episode.mime)))
}

pub fn exists(episode: &Episode, feed_title: &str) -> bool {
    path(episode, feed_title).is_some_and(|p| std::fs::metadata(p).is_ok_and(|m| m.len() > 0))
}

/// Inside the Podcast folder (case ignored, as FAT does).
pub fn owns(path: &str) -> bool {
    let base = root();
    let n = base.len();
    n > 0 && path.len() > n && path.as_bytes()[..n].eq_ignore_ascii_case(base.as_bytes()) && path.as_bytes()[n] == b'/'
}

fn set_state(s: State) {
    st().state = s;
}

/// The podcast's artwork once per folder, named by what the bytes are.
fn fetch_cover(folder: &str, url: &str) {
    if url.is_empty() {
        return;
    }
    let (jpg, png) = (format!("{folder}/cover.jpg"), format!("{folder}/cover.png"));
    if std::path::Path::new(&jpg).exists() || std::path::Path::new(&png).exists() {
        return;
    }
    let Some(body) = http::get(url, 8 * 1024 * 1024, TIMEOUT_SECS).filter(|b| b.len() >= 8) else { return };
    let dest = if body.starts_with(&[0xFF, 0xD8]) {
        jpg
    } else if body.starts_with(b"\x89PNG") {
        png
    } else {
        return;
    };
    if std::fs::write(&dest, &body).is_err() {
        let _ = std::fs::remove_file(&dest);
    }
}

struct Job {
    episode: Episode,
    feed_title: String,
    feed_author: String,
    folder: String,
    path: String,
    part: String,
    image: String,
}

fn download_body(job: &Job) -> bool {
    let Some(mut stream) = http::Stream::open(&job.episode.enclosure, TIMEOUT_SECS) else {
        crate::log_err!("podcastdl: {} does not open", job.episode.enclosure);
        return false;
    };
    let total = stream.content_length.max(0);
    {
        let mut s = st();
        s.total = total;
        s.active = stream.waker();
    }
    let mut ok = false;
    let mut done = 0i64;
    if !CANCEL.load(Relaxed) {
        if let Ok(mut f) = std::fs::File::create(&job.part) {
            ok = true;
            let mut buf = vec![0u8; CHUNK];
            while !CANCEL.load(Relaxed) {
                let n = stream.read(&mut buf);
                if n < 0 {
                    ok = false;
                    break;
                }
                if n == 0 {
                    break;
                }
                if let Err(e) = f.write_all(&buf[..n as usize]) {
                    crate::log_err!("podcastdl: write failed: {e}");
                    ok = false;
                    break;
                }
                done += n as i64;
                st().done = done;
            }
            if CANCEL.load(Relaxed) || done == 0 || (total > 0 && done != total) {
                ok = false;
            }
        }
    }
    st().active = None;
    ok
}

#[cfg(unix)]
fn set_mtime(path: &str, secs: i64) {
    let Ok(c) = std::ffi::CString::new(path) else { return };
    let t = libc::utimbuf { actime: secs as libc::time_t, modtime: secs as libc::time_t };
    unsafe { libc::utime(c.as_ptr(), &t) };
}

#[cfg(not(unix))]
fn set_mtime(_: &str, _: i64) {}

#[cfg(unix)]
fn sync() {
    unsafe { libc::sync() };
}

#[cfg(not(unix))]
fn sync() {}

fn download_main(job: Job) {
    crate::core::thread::be_low_priority(Some("podcast save"));
    let mut ok = !CANCEL.load(Relaxed) && download_body(&job);
    if ok {
        if let Err(e) = std::fs::rename(&job.part, &job.path) {
            crate::log_err!("podcastdl: rename to {} failed: {e}", job.path);
            ok = false;
        }
    }
    if !ok {
        let _ = std::fs::remove_file(&job.part);
        let _ = std::fs::remove_dir(&job.folder); // only when this was all it held
    } else {
        let e = &job.episode;
        if e.published > 0 {
            set_mtime(&job.path, e.published);
        }
        super::cachecore::write_tags(
            &job.path,
            &[
                ("title", e.title.clone()),
                ("artist", job.feed_title.clone()),
                ("album", job.feed_title.clone()),
                ("feed_id", e.feed_id.to_string()),
                ("feed_author", job.feed_author.clone()),
                ("feed_image", job.image.clone()),
                ("cover_url", e.image.clone()),
                ("episode_id", e.id.to_string()),
            ],
        );
        podcaststate::downloaded(e.id, &job.path);
        fetch_cover(&job.folder, &job.image);
        podcaststate::enforce_show_policies(e.feed_id);
    }
    sync();
    let cancelled = CANCEL.load(Relaxed);
    crate::log_info!(
        "podcastdl: {} {}",
        job.path,
        if ok { "complete" } else if cancelled { "cancelled" } else { "failed" }
    );
    set_state(if ok {
        State::Done
    } else if cancelled {
        State::Cancelled
    } else {
        State::Failed
    });
}

/// Starts saving the episode; false (nothing started) when one runs, there
/// is no card, or the folder cannot be made.
pub fn start(episode: &Episode, feed_title: &str, feed_author: &str, feed_image: &str) -> bool {
    if episode.enclosure.is_empty() || st().state == State::Running {
        return false;
    }
    let title = if feed_title.is_empty() { episode.feed_title.clone() } else { feed_title.to_string() };
    let (Some(folder), Some(path)) = (folder_of(&title), path(episode, &title)) else { return false };
    let _ = std::fs::create_dir(root());
    let _ = std::fs::create_dir(&folder);
    if !std::path::Path::new(&folder).is_dir() {
        crate::log_err!("podcastdl: cannot make {folder}");
        return false;
    }
    let name = path.rsplit('/').next().unwrap_or(&path);
    let part = format!("{folder}/.{name}.part");
    let job = Job {
        episode: episode.clone(),
        feed_title: title,
        feed_author: feed_author.to_string(),
        folder,
        path,
        part,
        image: if feed_image.is_empty() { episode.image.clone() } else { feed_image.to_string() },
    };
    {
        let mut s = st();
        s.state = State::Running;
        s.done = 0;
        s.total = 0;
    }
    CANCEL.store(false, Relaxed);
    let spawned = std::thread::Builder::new()
        .name("podcast save".into())
        .stack_size(256 * 1024)
        .spawn(move || download_main(job));
    if spawned.is_err() {
        set_state(State::Failed);
        return false;
    }
    true
}

/// Stops it; a read blocked on a stalled socket is shaken loose.
pub fn cancel() {
    CANCEL.store(true, Relaxed);
    if let Some(w) = &st().active {
        w.wake();
    }
}

/// The state, the bytes written and the announced size (0 unknown).
pub fn state() -> (State, i64, i64) {
    let s = st();
    (s.state, s.done, s.total)
}

/// Back to idle once a finished download was reported.
pub fn acknowledge() {
    let mut s = st();
    if s.state != State::Running {
        s.state = State::Idle;
    }
}

pub fn busy() -> bool {
    st().state == State::Running
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn names() {
        assert_eq!(safe_name("Part 1: The start", "x"), "Part 1 - The start");
        assert_eq!(safe_name("12:30 \"live\"?", "x"), "12-30 live");
        assert_eq!(safe_name(" ..dots.. ", "fallback"), "dots");
        assert_eq!(safe_name("///", "fallback"), "fallback");
        let long = "é".repeat(100); // 200 bytes
        let cut = safe_name(&long, "x");
        assert!(cut.len() <= NAME_MAX && cut.chars().all(|c| c == 'é'));
    }
}
