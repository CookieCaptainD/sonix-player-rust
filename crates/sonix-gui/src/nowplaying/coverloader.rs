//! Artwork loading off the UI thread (coverloader.c). A decode takes up to
//! seconds here, so requests go to a worker and the finished picture is
//! collected on a later tick. Lists ask by slot (one per row; asking a slot
//! for something new abandons what it waited for -- which is what scrolling
//! does); the player's cover, the "what is it" question and the screensaver
//! are jobs of their own, newest wins.

use super::cover::{self, CoverImage};
use sonix_system::core::thread;
use sonix_system::device::power;
use sonix_system::log_err;
use std::sync::{Condvar, Mutex, MutexGuard};

// Browser rows 0..9; index pages 12..23 (names) and 24..35 (tracks); search
// 36..59; audiobooks 60..71; one artist's records 72..83; the album carousel
// 84..89; an album's head 90; podcasts 91..102, the head 103, the episodes
// being listened to 104..107.
pub const SLOTS: usize = 108;
pub const SEARCH_BASE: usize = 36;
pub const SEARCH_COUNT: usize = 24;
pub const AUDIOBOOKS_BASE: usize = 60;
pub const COVERFLOW_BASE: usize = 84;
pub const ALBUM_HEAD: usize = 90;

/// `generation` makes abandoning safe: a result started under another
/// generation is thrown away.
#[derive(Default)]
struct Slot {
    path: String,
    size: i32,
    /// Above zero: made from the player's cover at this size (load_shared).
    share: (i32, i32),
    generation: u32,
    pending: bool,
    running: bool,
    /// A result is waiting; `image` None for "no artwork".
    done: bool,
    image: Option<CoverImage>,
}

/// One file, two pictures from one decode.
#[derive(Default)]
struct Dual {
    path: String,
    first: (i32, i32),
    second: (i32, i32),
    generation: u32,
    pending: bool,
    running: bool,
    done: bool,
    result: Option<(CoverImage, Option<CoverImage>)>,
}

#[derive(Default)]
struct IdJob {
    path: String,
    generation: u32,
    pending: bool,
    running: bool,
    done: bool,
    id: u64,
}

#[derive(Default)]
struct Prefetch {
    path: String,
    w: i32,
    h: i32,
    pending: bool,
}

#[derive(Default)]
struct State {
    slots: Vec<Slot>,
    player: Dual,
    saver: Dual,
    id: IdJob,
    prefetch: Prefetch,
    /// Only when the id thread could not start: the worker answers.
    id_on_worker: bool,
    started: bool,
}

static STATE: Mutex<Option<State>> = Mutex::new(None);
static WAKEUP: Condvar = Condvar::new();
static ID_WAKEUP: Condvar = Condvar::new();

fn lock() -> MutexGuard<'static, Option<State>> {
    let mut g = STATE.lock().unwrap_or_else(|e| e.into_inner());
    if g.is_none() {
        let mut s = State::default();
        s.slots.resize_with(SLOTS, Slot::default);
        *g = Some(s);
    }
    g
}

fn st<'a>(g: &'a mut MutexGuard<'static, Option<State>>) -> &'a mut State {
    g.as_mut().unwrap()
}

fn next_pending(s: &State) -> Option<usize> {
    s.slots.iter().position(|x| x.pending && !x.running)
}

fn id_waiting(s: &State) -> bool {
    s.id.pending && !s.id.running
}

#[derive(Clone, Copy)]
enum DualKind {
    Player,
    Saver,
}

fn dual(s: &mut State, k: DualKind) -> &mut Dual {
    match k {
        DualKind::Player => &mut s.player,
        DualKind::Saver => &mut s.saver,
    }
}

/// Runs one dual job, the lock dropped for the decode.
fn run_dual(mut g: MutexGuard<'static, Option<State>>, k: DualKind) {
    let j = dual(st(&mut g), k);
    let (path, (fw, fh), (sw, sh), gen) = (j.path.clone(), j.first, j.second, j.generation);
    j.pending = false;
    j.running = true;
    drop(g);
    let result = match k {
        DualKind::Player => cover::load_player_images(&path, fw, fh, sw, sh)
            .and_then(|(c, b)| c.map(|c| (c, b))),
        DualKind::Saver => cover::load_screensaver_images(&path, fw, fh, sw, sh).map(|(a, b)| (a, Some(b))),
    };
    let mut g = lock();
    let j = dual(st(&mut g), k);
    j.running = false;
    // Another picture asked for meanwhile: nobody wants this one.
    if j.generation == gen {
        j.done = true;
        j.result = result;
    }
}

/// Answers the question waiting in the id job; without the lock held.
fn answer_id() {
    let (path, gen) = {
        let mut g = lock();
        let s = st(&mut g);
        if !id_waiting(s) {
            return;
        }
        s.id.pending = false;
        s.id.running = true;
        (s.id.path.clone(), s.id.generation)
    };
    let id = cover::source_id(&path);
    let mut g = lock();
    let s = st(&mut g);
    s.id.running = false;
    if s.id.generation == gen {
        s.id.id = id;
        s.id.done = true;
    }
}

fn worker() {
    // Below the interface; how far below depends on whether anybody looks:
    // with the screen off the one thing to race is playback, and over
    // Bluetooth a late block is a lost one.
    thread::be_low_priority(Some("coverloader"));
    loop {
        thread::set_background_level(power::screen_is_on());
        let mut g = lock();
        loop {
            let s = st(&mut g);
            let any = next_pending(s).is_some()
                || (s.id_on_worker && id_waiting(s))
                || (s.player.pending && !s.player.running)
                || (s.saver.pending && !s.saver.running)
                || s.prefetch.pending;
            if any {
                break;
            }
            g = WAKEUP.wait(g).unwrap_or_else(|e| e.into_inner());
        }
        let s = st(&mut g);
        // First, when it is the worker's: the question that can spare the rest.
        if s.id_on_worker && id_waiting(s) {
            drop(g);
            answer_id();
            continue;
        }
        // The picture the user is looking at goes before any thumbnail.
        if s.player.pending && !s.player.running {
            run_dual(g, DualKind::Player);
            continue;
        }
        let index = next_pending(s);
        if index.is_none() && s.saver.pending && !s.saver.running {
            run_dual(g, DualKind::Saver); // a picture for a screen that is off
            continue;
        }
        if index.is_none() && s.prefetch.pending {
            // Last of all: a guess at what comes next.
            let (path, w, h) = (s.prefetch.path.clone(), s.prefetch.w, s.prefetch.h);
            s.prefetch.pending = false;
            drop(g);
            cover::prefetch_player(&path, w, h);
            continue;
        }
        let Some(i) = index else { continue };
        let slot = &mut s.slots[i];
        let (path, size, share, gen) = (slot.path.clone(), slot.size, slot.share, slot.generation);
        slot.pending = false;
        slot.running = true;
        drop(g);
        let image = if share.0 > 0 {
            cover::load_shared(&path, share.0, share.1, size)
        } else {
            cover::thumb_load(&path, false, size)
        };
        let mut g = lock();
        let slot = &mut st(&mut g).slots[i];
        slot.running = false;
        // The row moved on during the decode: nobody wants this.
        if slot.generation == gen {
            slot.done = true;
            slot.image = image;
        }
    }
}

/// The player's "what is it" questions only, so none waits behind a decode.
fn id_worker() {
    thread::be_low_priority(Some("coverid"));
    loop {
        thread::set_background_level(power::screen_is_on());
        let mut g = lock();
        while !id_waiting(st(&mut g)) {
            g = ID_WAKEUP.wait(g).unwrap_or_else(|e| e.into_inner());
        }
        drop(g);
        answer_id();
    }
}

/// Starts the workers; safe to call more than once.
pub fn start() {
    {
        let mut g = lock();
        let s = st(&mut g);
        if s.started {
            return;
        }
        s.started = true;
    }
    if std::thread::Builder::new().name("coverloader".into()).spawn(worker).is_err() {
        log_err!("coverloader: could not start the worker; artwork will not load");
        st(&mut lock()).started = false;
        return;
    }
    if std::thread::Builder::new().name("coverid".into()).spawn(id_worker).is_err() {
        log_err!("coverloader: could not start the id thread; the worker answers instead");
        st(&mut lock()).id_on_worker = true;
        WAKEUP.notify_all(); // a question may be waiting already
    }
}

fn discard(slot: &mut Slot) {
    slot.generation = slot.generation.wrapping_add(1);
    slot.pending = false;
    slot.done = false;
    slot.image = None;
}

fn request_slot(i: usize, path: &str, size: i32, share: (i32, i32)) {
    if i >= SLOTS {
        return;
    }
    let mut g = lock();
    let slot = &mut st(&mut g).slots[i];
    discard(slot);
    slot.path = path.to_owned();
    slot.size = size;
    slot.share = share;
    slot.pending = true;
    WAKEUP.notify_all();
}

/// The artwork of `path` at `size` for `slot`; an earlier request on it is
/// abandoned.
pub fn request(slot: usize, path: &str, size: i32) {
    request_slot(slot, path, size, (0, 0));
}

/// Made from the player's cover at pw x ph and scaled to `size`: an album's
/// head, which fills the player's table as it goes.
pub fn request_shared(slot: usize, path: &str, size: i32, pw: i32, ph: i32) {
    request_slot(slot, path, size, (pw, ph));
}

/// Anything pending abandoned, anything decoded freed.
pub fn release(slot: usize) {
    if slot < SLOTS {
        discard(&mut st(&mut lock()).slots[slot]);
    }
}

/// None while the worker is busy; Some(None) when it finished without
/// artwork, so a caller can stop asking.
pub fn take(slot: usize) -> Option<Option<CoverImage>> {
    if slot >= SLOTS {
        return None;
    }
    let mut g = lock();
    let s = &mut st(&mut g).slots[slot];
    if !s.done {
        return None;
    }
    // Handed over: the slot keeps nothing.
    s.done = false;
    Some(s.image.take())
}

fn dual_request(k: DualKind, path: &str, first: (i32, i32), second: (i32, i32)) {
    let mut g = lock();
    let j = dual(st(&mut g), k);
    j.generation = j.generation.wrapping_add(1);
    j.done = false;
    j.result = None;
    j.path = path.to_owned();
    j.first = first;
    j.second = second;
    j.pending = true;
    WAKEUP.notify_all();
}

/// None while busy; Some(None) when finished without artwork.
fn dual_take(k: DualKind) -> Option<Option<(CoverImage, Option<CoverImage>)>> {
    let mut g = lock();
    let j = dual(st(&mut g), k);
    if !j.done {
        return None;
    }
    j.done = false;
    Some(j.result.take())
}

/// The playing track's cover (cw x ch) and blurred backdrop (bw x bh).
pub fn request_player(path: &str, cw: i32, ch: i32, bw: i32, bh: i32) {
    dual_request(DualKind::Player, path, (cw, ch), (bw, bh));
}

/// The pair; the backdrop can be missing even when the cover is not.
pub fn take_player() -> Option<Option<(CoverImage, Option<CoverImage>)>> {
    dual_take(DualKind::Player)
}

/// Only WHAT the artwork is, without decoding: a track whose picture is the
/// one already up costs this and nothing else.
pub fn request_player_id(path: &str) {
    let mut g = lock();
    let s = st(&mut g);
    s.id.generation = s.id.generation.wrapping_add(1);
    s.id.done = false;
    s.id.id = 0;
    s.id.path = path.to_owned();
    s.id.pending = true;
    if s.id_on_worker {
        WAKEUP.notify_all();
    } else {
        ID_WAKEUP.notify_all();
    }
}

/// Some(id) once, when answered; 0 for no artwork at all.
pub fn take_player_id() -> Option<u64> {
    let mut g = lock();
    let s = st(&mut g);
    if !s.id.done {
        return None;
    }
    s.id.done = false;
    Some(s.id.id)
}

/// The likely next track's cover made and kept; lowest priority, a newer
/// request replaces one not started.
pub fn prefetch_player(path: &str, w: i32, h: i32) {
    if path.is_empty() || w <= 0 || h <= 0 {
        return;
    }
    let mut g = lock();
    let s = st(&mut g);
    s.prefetch = Prefetch { path: path.to_owned(), w, h, pending: true };
    WAKEUP.notify_all();
}

/// The screensaver's picture at w x h and its blurred strip, asked for while
/// the screen is dark so the wake is a pointer swap.
pub fn request_screensaver(path: &str, w: i32, h: i32, sw: i32, sh: i32) {
    dual_request(DualKind::Saver, path, (w, h), (sw, sh));
}

pub fn take_screensaver() -> Option<Option<(CoverImage, CoverImage)>> {
    dual_take(DualKind::Saver).map(|r| r.and_then(|(a, b)| b.map(|b| (a, b))))
}

pub fn release_screensaver() {
    let mut g = lock();
    let j = &mut st(&mut g).saver;
    j.generation = j.generation.wrapping_add(1);
    j.pending = false;
    j.done = false;
    j.result = None;
}
