//! `playhistory.c`: what is playing, written into the history when it is
//! left (and only once it actually played, for a track that waited paused).

use std::sync::Mutex;

#[derive(Default)]
struct Live {
    /// To be written down when it is left.
    pending: bool,
    /// To become pending once it plays.
    waiting: bool,
    path: String,
    title: String,
    artist: String,
}

static LIVE: Mutex<Option<Live>> = Mutex::new(None);

/// A track started (`waiting`: loaded paused). `kept_out` tracks are never
/// written down.
pub fn started(path: &str, title: &str, artist: &str, kept_out: bool, waiting: bool) {
    let counts = !path.is_empty() && !kept_out;
    // The library's title first, as the lists show it; looked up before
    // the lock, it is a query.
    let shown = if counts { crate::library::library::track_title(path) } else { None }.unwrap_or_else(|| title.to_string());
    *LIVE.lock().unwrap_or_else(|e| e.into_inner()) = Some(Live { pending: counts && !waiting, waiting: counts && waiting, path: path.into(), title: shown, artist: artist.into() });
}

pub fn resumed() {
    if let Some(l) = LIVE.lock().unwrap_or_else(|e| e.into_inner()).as_mut() {
        if l.waiting {
            l.waiting = false;
            l.pending = true;
        }
    }
}

pub fn left() {
    let (path, title, artist) = {
        let mut g = LIVE.lock().unwrap_or_else(|e| e.into_inner());
        let Some(l) = g.as_mut() else { return };
        let pending = l.pending;
        l.pending = false;
        l.waiting = false;
        if !pending {
            return;
        }
        (l.path.clone(), l.title.clone(), l.artist.clone())
    };
    // A time not known is not written down as 1970.
    let when = if crate::device::clock::is_set() { std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH).map_or(0, |d| d.as_secs() as i64) } else { 0 };
    crate::library::library::history_add(&path, &title, &artist, when);
}
