//! Cover art for the streaming-service lists (qobuzart.c).
//!
//! coverloader is not enough: it loads the image of a file already on the
//! card, while a Qobuz cover is a URL that has to be downloaded first. This is
//! the missing link: a thread that downloads and decodes, with coverloader's
//! slot shape -- a list has a fixed number of rows, each row is a slot, and
//! asking a slot for something new abandons what it was waiting for, which is
//! exactly what scrolling does.
//!
//! Downloaded images stay on the card in `.local/qobuz-art`, named by the MD5
//! of the URL, so looking at the same list a second time downloads nothing.
//! That directory is not cleared along with the cached tracks -- it is tens of
//! kilobytes in total, and refetching every time would waste far more.
//!
//! Tidal uses this too, despite the name: a URL goes in, an image comes out,
//! and the file is named by the URL's MD5, so two services cannot collide.
//!
//! The slots have one owner at a time: two pages use them, but only one is on
//! screen, so the slots are handed over rather than shared. Whoever requests a
//! cover becomes the owner and whatever the other page waited for is dropped;
//! the other page's `take` answers "finished", which is what it needs to stop
//! asking. `owner` is any stable pointer that differs between the pages -- the
//! address of a static does.

use crate::nowplaying::cover::{self, CoverImage, Fit};
use sonix_system::core::md5;
use sonix_system::core::thread;
use sonix_system::net::http;
use std::sync::{Condvar, Mutex, MutexGuard};

/// How many list rows may have a cover in flight: the rows that fit on
/// screen, plus margin for scrolling.
pub const SLOTS: usize = 12;
/// Cover URLs are long but not unbounded.
pub const URL_MAX: usize = 512;

const ART_DIR: &str = ".local/qobuz-art";
const ART_TIMEOUT_SECS: u32 = 15;
// Four megabytes, matching the player's own cover loader: podcasts routinely
// publish 3000x3000 covers, and a lower limit here would drop from the list an
// image the player still shows.
const ART_MAX_BYTES: usize = 4 * 1024 * 1024;

#[derive(Default)]
struct Slot {
    url: String,
    size: i32,
    /// Bumped by every request and every release.
    generation: u32,
    pending: bool,
    running: bool,
    done: bool,
    image: Option<CoverImage>,
}

impl Slot {
    /// Clears the slot, dropping any image it still holds.
    fn reset(&mut self) {
        self.generation = self.generation.wrapping_add(1);
        self.pending = false;
        self.done = false;
        self.image = None;
    }
}

struct State {
    slots: Vec<Slot>,
    art_dir: String,
    started: bool,
    /// Who owns the pool (an address, 0 for nobody). Without an owner each
    /// page would believe it held every slot: one page's rebuild would cancel
    /// the other's downloads, images would land on the wrong page's rows, and
    /// slots still in flight would never be collected.
    owner: usize,
}

static STATE: Mutex<Option<State>> = Mutex::new(None);
static WAKEUP: Condvar = Condvar::new();

fn lock() -> MutexGuard<'static, Option<State>> {
    let mut g = STATE.lock().unwrap_or_else(|e| e.into_inner());
    if g.is_none() {
        *g = Some(State { slots: (0..SLOTS).map(|_| Slot::default()).collect(), art_dir: String::new(), started: false, owner: 0 });
    }
    g
}

fn with<R>(f: impl FnOnce(&mut State) -> R) -> R {
    f(lock().as_mut().unwrap())
}

/// Where to keep the images. None or empty disables everything (no card, no
/// covers).
pub fn set_root(sd_root: Option<&str>) {
    with(|s| {
        s.art_dir = match sd_root {
            Some(r) if !r.is_empty() => format!("{r}/{ART_DIR}"),
            _ => String::new(),
        }
    });
}

/// The scaffold's entry points: no page of its own; init points the cache at
/// the card.
pub fn init(cfg: &crate::shell::gui::GuiConfig) {
    set_root(Some(&cfg.sd_root_path));
}
pub fn screen() -> Option<crate::lv::Obj> {
    None
}

/// The cache file is named after the MD5 of the URL. The name inside the URL
/// is no good: Qobuz reuses it across the sizes of the same album, and a URL
/// fragment is not a valid file name.
fn art_path(dir: &str, url: &str) -> Option<String> {
    if dir.is_empty() || url.is_empty() {
        return None;
    }
    Some(format!("{dir}/{}.img", md5::md5_hex(url.as_bytes())))
}

/// Downloads unless already cached. Written to a temporary and renamed: a
/// half-written image -- power loss, network drop -- would otherwise stay
/// there forever, rejected by the decoder on every load.
fn fetch(dir: &str, url: &str, path: &str) -> bool {
    if std::fs::metadata(path).map(|m| m.len() > 0).unwrap_or(false) {
        return true;
    }
    if std::fs::create_dir_all(dir).is_err() {
        return false;
    }
    let body = match http::get(url, ART_MAX_BYTES, ART_TIMEOUT_SECS) {
        Some(b) if !b.is_empty() => b,
        _ => {
            // Log the URL and the full reason: a missing cover looks the same
            // -- a grey note -- whether the network is down, the server said
            // 403, or the certificate failed to verify.
            let why = http::last_error().filter(|w| !w.is_empty()).unwrap_or_else(|| "no reason reported".into());
            eprintln!("art: '{url}' not downloaded: {why}");
            return false;
        }
    };
    let temp = format!("{path}.parte");
    if std::fs::write(&temp, &body).is_err() || std::fs::rename(&temp, path).is_err() {
        let _ = std::fs::remove_file(&temp);
        return false;
    }
    true
}

fn worker_main() {
    // Background priority like every other worker: a list thumbnail is not
    // worth a dropped UI frame.
    thread::be_background(Some("qobuz art"));
    let mut g = lock();
    loop {
        let s = g.as_mut().unwrap();
        let Some(index) = s.slots.iter().position(|sl| sl.pending && !sl.running) else {
            g = WAKEUP.wait(g).unwrap_or_else(|e| e.into_inner());
            continue;
        };
        let dir = s.art_dir.clone();
        let slot = &mut s.slots[index];
        let (url, size, generation) = (slot.url.clone(), slot.size, slot.generation);
        slot.pending = false;
        slot.running = true;
        drop(g);

        let mut image = None;
        if let Some(path) = art_path(&dir, &url) {
            if fetch(&dir, &url, &path) {
                image = cover::load_image_file(&path, size, size, Fit::Cover);
                if image.is_none() {
                    // Downloaded but undecodable is a different fault from
                    // never downloaded, and both look like the same grey square.
                    eprintln!("art: '{path}' downloaded but does not decode");
                }
            }
        }

        g = lock();
        let slot = &mut g.as_mut().unwrap().slots[index];
        slot.running = false;
        // A changed generation: the slot was reused while the fetch ran (the
        // list scrolled), so nobody wants this image any more.
        if slot.generation == generation {
            slot.done = true;
            slot.image = image;
        }
    }
}

/// Claims the pool for `owner`, clearing what the previous owner left.
fn take_pool(s: &mut State, owner: usize) {
    if s.owner == owner {
        return;
    }
    for sl in &mut s.slots {
        sl.reset();
        sl.url.clear();
    }
    s.owner = owner;
}

fn owner_id(owner: *const ()) -> usize {
    owner as usize
}

/// Requests the cover at `url`, square, `size` pixels, for `slot`. Returns
/// immediately; any earlier request on this slot is abandoned.
pub fn request(owner: *const (), slot: usize, url: &str, size: i32) {
    if slot >= SLOTS || url.is_empty() || size <= 0 {
        return;
    }
    let start = with(|s| {
        take_pool(s, owner_id(owner));
        let sl = &mut s.slots[slot];
        // Skip the fetch only if the same image is ready and still held here:
        // `take` hands the image over, so without that check reopening the
        // same list would find nothing left to hand over and the rows would
        // stay grey.
        if sl.done && sl.image.is_some() && sl.size == size && sl.url == url {
            return false;
        }
        sl.reset();
        sl.url = truncate(url, URL_MAX - 1).to_string();
        sl.size = size;
        sl.pending = true;
        let start = !s.started;
        s.started = true;
        start
    });
    if start {
        let spawned = std::thread::Builder::new().name("qobuz art".into()).spawn(worker_main).is_ok();
        if !spawned {
            with(|s| s.started = false);
        }
    }
    WAKEUP.notify_one();
}

fn truncate(s: &str, max: usize) -> &str {
    if s.len() <= max {
        return s;
    }
    let mut end = max;
    while !s.is_char_boundary(end) {
        end -= 1;
    }
    &s[..end]
}

/// Forgets the slot: anything in flight is abandoned and anything ready is
/// freed. Does nothing when the slots belong to someone else -- clearing them
/// would cancel their covers.
pub fn release(owner: *const (), slot: usize) {
    if slot >= SLOTS {
        return;
    }
    with(|s| {
        if s.owner == owner_id(owner) {
            s.slots[slot].reset();
            s.slots[slot].url.clear();
        }
    });
}

/// Collects a finished image: `(image, finished)`. None while the thread is
/// still working on it, and None when there was nothing to show; `finished`
/// says which, so the caller can stop asking. For a caller that no longer
/// owns the slots it is always (None, true): nothing will ever arrive.
pub fn take(owner: *const (), slot: usize) -> (Option<CoverImage>, bool) {
    if slot >= SLOTS {
        return (None, false);
    }
    with(|s| {
        if s.owner != owner_id(owner) {
            return (None, true);
        }
        let sl = &mut s.slots[slot];
        if !sl.done {
            return (None, false);
        }
        // Ownership passes to the caller: the slot no longer frees it.
        (sl.image.take(), true)
    })
}

/// Throws away the downloaded images. Goes with logging out: they were the
/// covers of what that account was listening to.
pub fn clear() {
    let dir = with(|s| {
        for sl in &mut s.slots {
            sl.reset();
            sl.url.clear();
        }
        s.owner = 0;
        s.art_dir.clone()
    });
    if dir.is_empty() {
        return;
    }
    let Ok(rd) = std::fs::read_dir(&dir) else { return };
    for e in rd.flatten() {
        if !e.file_name().to_string_lossy().starts_with('.') {
            let _ = std::fs::remove_file(e.path());
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn art_path_is_md5_of_url() {
        assert_eq!(art_path("", "http://x"), None);
        assert_eq!(art_path("/d", ""), None);
        let p = art_path("/d", "http://x/a.jpg").unwrap();
        assert!(p.starts_with("/d/") && p.ends_with(".img") && p.len() == 3 + 32 + 4);
    }

    #[test]
    fn pool_changes_owner() {
        static A: u8 = 0;
        static B: u8 = 0;
        let (a, b) = (&A as *const u8 as *const (), &B as *const u8 as *const ());
        set_root(None);
        // No root: the worker finds no path and reports nothing to show.
        request(a, 0, "http://example.invalid/x.jpg", 10);
        assert_eq!(take(b, 0).1, true, "not the owner: finished");
        release(b, 0);
        assert_eq!(with(|s| s.owner), a as usize, "a non-owner cannot release");
        clear();
        assert_eq!(with(|s| s.owner), 0);
    }
}
