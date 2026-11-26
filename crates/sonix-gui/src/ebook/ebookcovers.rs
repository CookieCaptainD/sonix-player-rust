//! Covers, fetched behind the page, and only the ones being looked at.
//!
//! A cover is inside the book, which means opening the book to see it -- the
//! ZIP directory, container.xml and the OPF, for a picture. Thirty books is a
//! second or two of black screen if done while a page is built, so the page
//! goes up at once and this fills the pictures in behind. And only the ones on
//! screen: the page says which, the worker does those, in that order.
//!
//! The thread is detached and never waited for: joining it on leaving the page
//! would block the interface until it finished whatever book it was in.
//!
//! Nothing the worker touches belongs to the page. What ties them together is a
//! generation number: [`stop`] moves it on, and a worker or a result from a
//! page that is gone finds a number that no longer matches and drops what it
//! was carrying.

use std::sync::atomic::{AtomicU32, Ordering};
use std::sync::{Arc, Condvar, Mutex};

use crate::lv::{Obj, UiRef};
use crate::nowplaying::cover::{self, CoverImage, Fit};
use crate::shell::gui::{self, GuiConfig};

/// Called on the UI thread, once per book. `cover` is `None` when the book has
/// none; keep it or drop it. `title` is what the book calls itself, or the file
/// name when it does not say.
pub type ReadyCb = fn(index: usize, title: &str, cover: Option<CoverImage>);

struct Want {
    from: i32,
    to: i32,
    stopping: bool,
    /// One per book: asked for and finished with.
    done: Vec<bool>,
}

struct Job {
    gen: u32,
    dir: String,
    files: Vec<String>,
    box_w: i32,
    box_h: i32,
    cb: ReadyCb,
    /// What the page wants now, and the condition the worker sleeps on when
    /// there is nothing to do -- rather than waking to find the same empty list.
    want: Mutex<Want>,
    wake: Condvar,
}

/// Bumped by every start and every stop.
static GEN: AtomicU32 = AtomicU32::new(1);

/// The job the current run belongs to. Only the UI thread touches this.
static CURRENT: UiRef<Option<Arc<Job>>> = UiRef::new(None);

fn gen() -> u32 {
    GEN.load(Ordering::Relaxed)
}

/// The first book in the wanted range not yet done, if any.
fn first_wanted(w: &mut Want) -> Option<usize> {
    let from = w.from.max(0);
    let to = w.to.min(w.done.len() as i32 - 1);
    for i in from..=to {
        let i = i as usize;
        if !w.done[i] {
            w.done[i] = true;
            return Some(i);
        }
    }
    None
}

/// Waits for the next book to read; `None` when the run is over.
fn next_index(job: &Job) -> Option<usize> {
    let mut w = job.want.lock().unwrap_or_else(|e| e.into_inner());
    loop {
        if w.stopping || job.gen != gen() {
            return None;
        }
        if let Some(i) = first_wanted(&mut w) {
            return Some(i);
        }
        w = job.wake.wait(w).unwrap_or_else(|e| e.into_inner());
    }
}

fn read_one(job: &Job, index: usize) -> (Option<CoverImage>, String) {
    let path = format!("{}/{}", job.dir, job.files[index]);
    // The cache first: a book seen before is one read, not a ZIP opened and a
    // picture decoded.
    if let Some(hit) = cover::book_cached(&path, job.box_w, job.box_h) {
        return hit;
    }
    match sonix_system::ebook::peek_cover(&path) {
        Some((bytes, title)) if !bytes.is_empty() => {
            // Decoded straight to the size it is drawn at.
            let img = cover::load_image_memory(&bytes, job.box_w, job.box_h, Fit::Cover);
            // A decode that failed is not cached: the budget it ran into is a
            // share of the memory free now, and a minute later it may decode.
            if let Some(img) = &img {
                cover::book_store(&path, job.box_w, job.box_h, Some(img), &title);
            }
            (img, title)
        }
        Some((_, title)) => {
            // The book opened and has no cover. An empty title as well is a
            // book that may not have opened at all, and is asked again.
            if !title.is_empty() {
                cover::book_store(&path, job.box_w, job.box_h, None, &title);
            }
            (None, title)
        }
        None => (None, String::new()),
    }
}

fn worker(job: Arc<Job>) {
    sonix_system::core::thread::be_background(Some("ebookcovers"));
    while let Some(index) = next_index(&job) {
        let (img, title) = read_one(&job, index);
        let title = if title.is_empty() { job.files[index].clone() } else { title };
        if job.gen != gen() {
            // The page went away while this book was being read.
            continue;
        }
        let (g, cb) = (job.gen, job.cb);
        // A full queue drops the closure, and the picture with it.
        gui::post(move || {
            if g == gen() {
                cb(index, &title, img);
            }
        });
    }
}

/// Stops the run `token` named, and only that one: LVGL sends the new screen
/// its SCREEN_LOADED before the old one its SCREEN_UNLOADED, and the page on
/// the way out must not cancel the covers of the one on the way in. Returns at
/// once; the worker stops between books.
pub fn stop(token: u32) {
    if token != gen() {
        return;
    }
    GEN.fetch_add(1, Ordering::Relaxed);
    if let Some(job) = CURRENT.with(Option::take) {
        // Woken as well as told, or a sleeping worker would wait forever.
        job.want.lock().unwrap_or_else(|e| e.into_inner()).stopping = true;
        job.wake.notify_one();
    }
}

/// Asks for the covers of `from..=to`, soonest first. Cheap and idempotent:
/// call it on every scroll.
pub fn want(token: u32, from: i32, to: i32) {
    if token != gen() || to < from {
        return;
    }
    let Some(job) = CURRENT.with(|c| c.clone()) else { return };
    {
        let mut w = job.want.lock().unwrap_or_else(|e| e.into_inner());
        w.from = from;
        w.to = to;
    }
    job.wake.notify_one();
}

/// The first and last of `spans` (top, bottom) within `margin` of `view`.
fn visible_range(view: (i32, i32), spans: impl Iterator<Item = Option<(i32, i32)>>, margin: i32) -> Option<(i32, i32)> {
    let mut range = None;
    for (i, s) in spans.enumerate() {
        let Some((y1, y2)) = s else { continue };
        if y2 < view.0 - margin || y1 > view.1 + margin {
            continue;
        }
        let i = i as i32;
        range = Some(range.map_or((i, i), |(f, _)| (f, i)));
    }
    range
}

/// [`want`], worked out from the objects: whichever of `items` falls inside
/// `view`, or within `margin` pixels of it so the next screenful is ready
/// before it is reached. Shared by the shelf and the bookmarks list.
pub fn want_visible(token: u32, view: Obj, items: &[Option<Obj>], margin: i32) {
    if items.is_empty() {
        return;
    }
    // Without a layout every object is at its starting place and the answer
    // is "the first one, always".
    view.update_layout();
    let v = view.coords();
    let spans = items.iter().map(|o| o.map(|o| {
        let a = o.coords();
        (a.y1, a.y2)
    }));
    if let Some((first, last)) = visible_range((v.y1, v.y2), spans, margin) {
        want(token, first, last);
    }
}

/// Registers `files` inside `dir` and returns the token for this run. Nothing
/// is read until something is asked for (see [`want`]). Replaces any run
/// already going.
pub fn start(dir: &str, files: &[String], box_w: i32, box_h: i32, cb: ReadyCb) -> u32 {
    stop(gen()); // whatever was running belongs to a page that has moved on
    if files.is_empty() {
        return gen();
    }
    let job = Arc::new(Job {
        gen: gen(),
        dir: dir.to_string(),
        files: files.to_vec(),
        box_w,
        box_h,
        cb,
        // Nothing wanted yet: the page says what is on screen once laid out.
        want: Mutex::new(Want { from: 0, to: -1, stopping: false, done: vec![false; files.len()] }),
        wake: Condvar::new(),
    });
    let theirs = job.clone();
    // Detached: the handle is dropped and nobody joins it.
    if std::thread::Builder::new().name("ebookcovers".into()).spawn(move || worker(theirs)).is_err() {
        return gen();
    }
    CURRENT.with(|c| *c = Some(job));
    gen()
}

/// A helper, no page.
pub fn screen() -> Option<Obj> {
    None
}

pub fn init(_cfg: &GuiConfig) {}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn wanted_order_and_clamp() {
        let mut w = Want { from: -3, to: 10, stopping: false, done: vec![false, true, false] };
        assert_eq!(first_wanted(&mut w), Some(0));
        assert_eq!(first_wanted(&mut w), Some(2));
        assert_eq!(first_wanted(&mut w), None);
    }

    #[test]
    fn visible() {
        let spans = [Some((0, 50)), Some((60, 110)), None, Some((300, 350)), Some((900, 950))];
        assert_eq!(visible_range((0, 200), spans.into_iter(), 120), Some((0, 3)));
        assert_eq!(visible_range((0, 200), spans.into_iter(), 0), Some((0, 1)));
        assert_eq!(visible_range((2000, 2100), spans.into_iter(), 0), None);
    }

    #[test]
    fn stale_token_is_ignored() {
        crate::testutil::with_lvgl(|| {
            let t = start("/nonexistent", &[], 10, 10, |_, _, _| {});
            stop(t.wrapping_sub(1));
            assert_eq!(gen(), t);
            stop(t);
            assert_ne!(gen(), t);
        });
    }
}
