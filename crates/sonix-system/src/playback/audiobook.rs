//! `audiobook.c`: the book playing now. Whether a track is a book is asked
//! of the index by its path (never a flag a route could forget), and the
//! chapters, parts and the remembered position are kept up to date here.

use crate::core::config;
use crate::library::audiobookdb;
use std::sync::atomic::{AtomicBool, AtomicU32, Ordering::SeqCst};
use std::sync::{Mutex, MutexGuard};

pub const SKIP_SHORT: i32 = 10;
pub const SKIP_LONG: i32 = 30;
pub const SKIP_HUGE: i32 = 60;
pub const SPEED_NORMAL: i32 = 1000;
/// Checkpoints while playing go to the background writer this often.
const SAVE_EVERY_SECONDS: i64 = 10;
/// Within this much of the end counts as finished: credits nobody hears.
const FINISHED_MARGIN: f64 = 45.0;

#[derive(Clone, Debug, PartialEq)]
pub struct Chapter {
    pub start: f64,
    pub title: String,
}

#[derive(Default)]
struct Current {
    path: String,
    /// The file itself, or the folder book's key.
    book: String,
    is_book: bool,
    chapters: Vec<Chapter>,
    /// (file, title) of a folder book.
    parts: Vec<(String, String)>,
    part_index: Option<usize>,
    last_save: i64,
    last_saved_position: Option<f64>,
    finished_marked: bool,
}

static CUR: Mutex<Option<Current>> = Mutex::new(None);
static SERIAL: AtomicU32 = AtomicU32::new(0);
static REWIND_SUPPRESSED: AtomicBool = AtomicBool::new(false);

fn cur() -> MutexGuard<'static, Option<Current>> {
    CUR.lock().unwrap_or_else(|e| e.into_inner())
}

fn now() -> i64 {
    std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH).map_or(0, |d| d.as_secs() as i64)
}

// ---------------------------------------------------------------------------
// settings, read from config at each use
// ---------------------------------------------------------------------------

fn get(key: &str, d: i64) -> i64 {
    config::main().get_int("audiobook", key, d)
}

fn set(key: &str, v: i64) {
    config::main().set("audiobook", key, &v.to_string());
}

fn clamp_skip(v: i64) -> i32 {
    match v as i32 {
        SKIP_LONG => SKIP_LONG,
        SKIP_HUGE => SKIP_HUGE,
        _ => SKIP_SHORT,
    }
}

pub fn skip_back() -> i32 {
    clamp_skip(get("skip_back", SKIP_SHORT as i64))
}
pub fn skip_forward() -> i32 {
    clamp_skip(get("skip_forward", SKIP_SHORT as i64))
}
pub fn set_skip_back(s: i32) {
    set("skip_back", clamp_skip(s as i64) as i64)
}
pub fn set_skip_forward(s: i32) {
    set("skip_forward", clamp_skip(s as i64) as i64)
}

/// Thousandths; 1000 is normal.
pub fn speed_permille() -> i32 {
    let v = get("speed", SPEED_NORMAL as i64);
    if (250..=4000).contains(&v) {
        v as i32
    } else {
        SPEED_NORMAL
    }
}
pub fn speed() -> f64 {
    speed_permille() as f64 / 1000.0
}
pub fn set_speed_permille(p: i32) {
    set("speed", if (250..=4000).contains(&p) { p as i64 } else { SPEED_NORMAL as i64 })
}
pub fn stop_at_chapter_end() -> bool {
    get("stop_chapter_end", 0) != 0
}
pub fn set_stop_at_chapter_end(on: bool) {
    set("stop_chapter_end", on as i64)
}
/// The progress bar stands for the chapter rather than the file.
pub fn duration_per_chapter() -> bool {
    get("duration_chapter", 0) != 0
}
pub fn set_duration_per_chapter(on: bool) {
    set("duration_chapter", on as i64)
}

/// The player stopped it (chapter end, sleep timer): the next resume does
/// not wind back, or it would stop on the same boundary for ever.
pub fn suppress_rewind_once() {
    REWIND_SUPPRESSED.store(true, SeqCst);
}
pub fn take_rewind_suppression() -> bool {
    REWIND_SUPPRESSED.swap(false, SeqCst)
}
pub fn rewind_enabled() -> bool {
    get("rewind_on_resume", 0) != 0
}
pub fn set_rewind_enabled(on: bool) {
    set("rewind_on_resume", on as i64)
}
pub fn rewind_seconds() -> i32 {
    match get("rewind_seconds", 5) {
        v @ (3 | 5 | 7 | 10) => v as i32,
        _ => 5,
    }
}
pub fn set_rewind_seconds(s: i32) {
    set("rewind_seconds", s as i64)
}

// ---------------------------------------------------------------------------
// the book loaded
// ---------------------------------------------------------------------------

fn name_chapter(title: &str, index: usize) -> String {
    if title.is_empty() {
        crate::core::lang::tr("chapter_n").replacen("%d", &(index + 1).to_string(), 1)
    } else {
        title.to_string()
    }
}

/// Read once per book, not held open: an open file stops an unmount.
fn load_chapters(path: &str) -> Vec<Chapter> {
    let raw: Vec<(f64, String)> = match crate::decode::mp4::Mp4::open(path) {
        Some(m) => m.chapters().iter().map(|c| (c.start, c.title.clone())).collect(),
        None => {
            let id3 = crate::library::id3chap::read(path);
            if id3.is_empty() {
                crate::library::vorbischap::read(path).into_iter().map(|c| (c.start, c.title)).collect()
            } else {
                id3.into_iter().map(|c| (c.start, c.title)).collect()
            }
        }
    };
    raw.into_iter().enumerate().map(|(i, (start, t))| Chapter { start, title: name_chapter(&t, i) }).collect()
}

/// The loaded track changed; cheap for anything that is not a book.
pub fn track_changed(path: &str) {
    let mut g = cur();
    if !path.is_empty() && g.as_ref().is_some_and(|c| c.path == path) {
        return;
    }
    *g = None;
    SERIAL.fetch_add(1, SeqCst);
    if path.is_empty() {
        return;
    }
    let Some(book) = audiobookdb::book_for_file(path) else { return };
    let mut c = Current { path: path.into(), book: book.clone(), is_book: true, ..Default::default() };
    if book != path {
        c.parts = audiobookdb::parts(&book);
        c.part_index = c.parts.iter().position(|p| p.0 == path);
    }
    c.chapters = load_chapters(path);
    crate::log_info!("audiobook: {path} ({} chapters, part {} of {})", c.chapters.len(), c.part_index.map_or(0, |i| i + 1), c.parts.len());
    *g = Some(c);
}

pub fn is_playing() -> bool {
    cur().as_ref().is_some_and(|c| c.is_book)
}

pub fn current_path() -> String {
    cur().as_ref().map(|c| c.path.clone()).unwrap_or_default()
}

pub fn part_count() -> usize {
    cur().as_ref().map_or(0, |c| c.parts.len())
}

/// (title, file) of a part.
pub fn part(index: usize) -> Option<(String, String)> {
    cur().as_ref().and_then(|c| c.parts.get(index)).map(|(p, t)| (t.clone(), p.clone()))
}

pub fn part_current() -> Option<usize> {
    cur().as_ref().filter(|c| !c.parts.is_empty()).and_then(|c| c.part_index)
}

pub fn has_next_part() -> bool {
    cur().as_ref().is_some_and(|c| c.is_book && c.part_index.is_some_and(|i| i + 1 < c.parts.len()))
}

/// Where to start a book: the file and second it was left at, or its first
/// file from the beginning.
pub fn resume_point(book: &str) -> Option<(String, f64)> {
    if book.is_empty() {
        return None;
    }
    let saved = audiobookdb::get_position(book);
    if !audiobookdb::is_folder_book(book) {
        let secs = match &saved {
            Some((f, s)) if (f.is_empty() || f == book) && *s > 0.0 => *s,
            _ => 0.0,
        };
        return Some((book.to_string(), secs));
    }
    let parts = audiobookdb::parts(book);
    let first = parts.first()?.0.clone();
    match saved {
        Some((f, s)) if parts.iter().any(|p| p.0 == f) => Some((f, s.max(0.0))),
        _ => Some((first, 0.0)),
    }
}

pub fn chapter_count() -> usize {
    cur().as_ref().map_or(0, |c| c.chapters.len())
}

pub fn chapter(index: usize) -> Option<Chapter> {
    cur().as_ref().and_then(|c| c.chapters.get(index).cloned())
}

/// The chapter containing `seconds`.
pub fn chapter_at(seconds: f64) -> Option<usize> {
    let g = cur();
    let c = g.as_ref()?;
    c.chapters.iter().take_while(|ch| ch.start <= seconds + 0.001).count().checked_sub(1)
}

pub fn serial() -> u32 {
    SERIAL.load(SeqCst)
}

/// Where this file's book was left, 0 when new, finished, not a book, or
/// left in another part.
pub fn saved_position(path: &str) -> f64 {
    let Some(book) = audiobookdb::book_for_file(path) else { return 0.0 };
    match audiobookdb::get_position(&book) {
        Some((f, s)) if f.is_empty() || f == path => s.max(0.0),
        _ => 0.0,
    }
}

/// How far playback has got. A book heard to the end goes onto the
/// Finished shelf and back to its start; `force` writes now.
pub fn note_position(mut seconds: f64, total: f64, mut force: bool) {
    let mut g = cur();
    let Some(c) = g.as_mut().filter(|c| c.is_book && seconds >= 0.0) else { return };
    let last_part = c.parts.is_empty() || c.part_index == Some(c.parts.len() - 1);
    let mut resume_file = c.path.clone();
    if last_part && total > FINISHED_MARGIN && seconds >= total - FINISHED_MARGIN {
        seconds = 0.0;
        force = true;
        if let Some(p) = c.parts.first() {
            resume_file = p.0.clone();
        }
        if !c.finished_marked {
            c.finished_marked = true;
            let done = c.book.clone();
            drop(g);
            audiobookdb::mark_finished(&done);
            crate::log_info!("audiobook: finished {done}");
            g = cur();
        }
    }
    let Some(c) = g.as_mut() else { return };
    let t = now();
    let due = force || c.last_save == 0 || t - c.last_save >= SAVE_EVERY_SECONDS;
    // A paused book being polled must not keep rewriting the same row.
    if !due || c.last_saved_position == Some(seconds) {
        return;
    }
    c.last_save = t;
    c.last_saved_position = Some(seconds);
    let book = c.book.clone();
    drop(g);
    if force {
        audiobookdb::save_position(&book, &resume_file, seconds);
    } else {
        audiobookdb::queue_position(&book, &resume_file, seconds);
    }
}

/// (book, file) loaded now.
pub fn current_book() -> Option<(String, String)> {
    cur().as_ref().filter(|c| c.is_book).map(|c| (c.book.clone(), c.path.clone()))
}

/// A bookmark's label: the chapter's title, else the part's.
pub fn place_label(seconds: f64) -> String {
    if let Some(ch) = chapter_at(seconds).and_then(chapter) {
        return ch.title;
    }
    cur().as_ref().and_then(|c| c.part_index.and_then(|i| c.parts.get(i))).map(|p| p.1.clone()).unwrap_or_default()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn settings_and_chapters() {
        assert_eq!(clamp_skip(30), 30);
        assert_eq!(clamp_skip(45), 10);
        *cur() = Some(Current { is_book: true, chapters: vec![Chapter { start: 0.0, title: "One".into() }, Chapter { start: 60.0, title: "Two".into() }], ..Default::default() });
        assert_eq!(chapter_at(59.9), Some(0));
        assert_eq!(chapter_at(60.0), Some(1));
        assert_eq!(place_label(61.0), "Two");
        *cur() = None;
        assert_eq!(chapter_at(1.0), None);
        assert!(!take_rewind_suppression());
        suppress_rewind_once();
        assert!(take_rewind_suppression() && !take_rewind_suppression());
    }
}
