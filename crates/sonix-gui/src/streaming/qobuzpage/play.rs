//! Qobuz playback (qobuzpage.c, second half): starting a list, prefetching the
//! tracks after the one playing on a thread of its own, and the once-a-second
//! queue watchdog that tells that thread what is missing next.
//!
//! The tapped track downloads and starts by itself. The ones after it, in the
//! same list, download while it plays and are queued as they arrive: an album
//! plays straight through without waiting for the whole thing to land before
//! the first note.

use crate::nowplaying::player;
use crate::shell::gui;
use sonix_system::core::lang::{tr, trf};
use sonix_system::core::thread;
use sonix_system::decode::growfile;
use sonix_system::log_err;
use sonix_system::net::wifitransfer;
use sonix_system::playback::{device_state, playlist};
use sonix_system::streaming::qobuz::{self, Track};
use sonix_system::streaming::{qobuzcache, streamturn};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Condvar, Mutex, MutexGuard};
use std::time::{Duration, Instant};

use super::MAX_HELD;

// How many tracks to prefetch. Two and not four: a hi-res track is around
// 190 MB, and prefetching four fills the cache (and the card) for a queue
// nobody may listen to.
const PREFETCH_AHEAD: usize = 2;

// A track that just failed is not retried at once: the watchdog would re-queue
// it every second and the thread would knock on Qobuz sixty times a minute to
// hear the same answer.
const PREFETCH_RETRY: Duration = Duration::from_millis(4000);

/// Set when playback stopped on a track that had not arrived yet: when the
/// file lands, it resumes from where it stopped. Written from whatever thread
/// device_state calls the prepare hook on.
static WAITING_FOR_TRACK: AtomicBool = AtomicBool::new(false);

struct Prefetch {
    /// Which queued track must be downloaded now, as a Qobuz IDENTIFIER (0 =
    /// nothing to do). The identifier and not the position: with shuffle on
    /// the queue has an order of its own, and position N of the queue is not
    /// position N of the list it came from.
    want_id: i64,
    started: bool,
    /// The last track that did NOT download, and when it was tried.
    failed_id: i64,
    failed_at: Option<Instant>,
    /// The whole queued list: what the prefetch thread and the on-demand
    /// requests look a track's title, duration and cover up in.
    queued: Vec<Track>,
}

static PF: Mutex<Prefetch> =
    Mutex::new(Prefetch { want_id: 0, started: false, failed_id: 0, failed_at: None, queued: Vec::new() });
static PF_READY: Condvar = Condvar::new();

fn pf() -> MutexGuard<'static, Prefetch> {
    PF.lock().unwrap_or_else(|e| e.into_inner())
}

/// Registers the hooks playback needs: the prepare hook and the slow-start
/// notice.
pub fn init() {
    qobuzcache::set_slow_start_cb(Some(on_slow_start));
    device_state::add_prepare_cb(prepare_hook);
}

// Says the network is slower than the track and a large chunk has to arrive
// before playback can start, rather than leaving the screen frozen. A popup
// that goes away on its own, not a veil: the rest stays usable meanwhile.
fn on_slow_start(seconds: i32) {
    gui::notify_popup(&trf("stream_slow_connection", &[&seconds]));
}

fn resume_if_waiting() {
    if !WAITING_FOR_TRACK.load(Ordering::Relaxed) {
        return;
    }
    // The Wi-Fi transfer is a file server running as root on the card this
    // track was just written to. Nothing starts playing under it.
    if wifitransfer::enabled() {
        return;
    }
    let Some(index) = playlist::current_index() else { return };
    let Some(path) = playlist::path_at(index) else { return };
    if qobuzcache::owns(&path) && !track_is_playable(&path) {
        // A different track arrived, not this one. Logged: when the resume
        // does not fire, this is the place to look.
        log_err!("qobuz: something arrived but the queue is waiting for '{path}', which is not ready");
        return;
    }
    WAITING_FOR_TRACK.store(false, Ordering::Relaxed);
    log_err!("qobuz: restarting the queue from slot {index} ('{path}')");
    device_state::play_queue_index(index);
    player::refresh_now_playing();
}

/// True when the file can already be played: fully downloaded, or growing
/// right now. When false the caller stops playback, which resumes on its own
/// once the track has landed (see resume_if_waiting).
fn track_is_playable(path: &str) -> bool {
    let id = qobuzcache::track_id(path);
    // Fully downloaded, under this name or under another container.
    if let Some(found) = qobuzcache::find(id) {
        if found != path && std::fs::metadata(path).is_err() {
            // The queue may know a guessed name that differs from the real one.
            let _ = std::fs::hard_link(&found, path);
        }
        return std::fs::metadata(path).is_ok_and(|m| m.len() > 0);
    }
    // Or downloading RIGHT NOW: the decoder reads a growing file. Two
    // questions, not one -- growfile compares paths, the cache compares the
    // identifier -- and a disagreement is logged.
    let growing = growfile::is_growing(path);
    let downloading = id != 0 && qobuzcache::downloading_id() == id;
    if growing != downloading {
        log_err!("qobuz: '{path}' -- growfile says {growing}, the cache says {downloading}: THEY DISAGREE");
    }
    growing || downloading
}

// device_state calls this from whatever thread it is on: the UI thread when a
// finger picked the track, but also the page's WORKER when do_play started the
// queue. So the "downloading" notice goes through gui::post (notify_popup).
fn prepare_hook(path: &str) -> bool {
    if !qobuzcache::owns(path) {
        WAITING_FOR_TRACK.store(false, Ordering::Relaxed);
        return true; // not a Qobuz file
    }
    if track_is_playable(path) {
        WAITING_FOR_TRACK.store(false, Ordering::Relaxed);
        return true;
    }
    // The reason in full: when this decision is wrong the player spins in
    // circles, and without this line the device logs cost days.
    log_err!(
        "qobuz: '{path}' not ready (id={}, downloading={}): stopping and requesting it",
        qobuzcache::track_id(path),
        qobuzcache::downloading_id()
    );
    // Whatever was playing is stopped FIRST: the previous track may be reading
    // a file prefetch_urgent() is about to abandon, and pulling it out from
    // under the audio thread makes it report "track finished", the queue
    // advances onto another missing track, and the loop starts over. And the
    // network is wanted before playback stops, or the Wi-Fi idle parking takes
    // the radio down in the gap.
    qobuzcache::set_network_wanted(true);
    WAITING_FOR_TRACK.store(true, Ordering::Relaxed);
    device_state::stop();
    prefetch_urgent(path);
    gui::notify_popup("downloading");
    false
}

/// "<folder>/12345678." from "<folder>/12345678.flac": Qobuz may send another
/// container than the expected one, and then the file downloading for this
/// track is named differently.
pub(super) fn path_stem(path: &str) -> &str {
    match path.rfind('.') {
        Some(dot) => &path[..=dot],
        None => path,
    }
}

// The track needed NOW: prev was pressed, or the queue reached one that was
// not prefetched. The thread is asked immediately instead of at the next
// watchdog tick, and the running download is abandoned -- unless it already is
// the wanted track: abandoning that one restarts it from zero every time and
// it never finishes.
fn prefetch_urgent(wanted_path: &str) {
    let wanted = qobuzcache::track_id(wanted_path);
    if wanted == 0 {
        return; // not a cache track: nothing to download
    }
    let stem = path_stem(wanted_path);
    let already_ours =
        (!stem.is_empty() && growfile::prefix_is_growing(stem)) || qobuzcache::downloading_id() == wanted;
    if !already_ours {
        streamturn::abandon_all();
    } else {
        log_err!("qobuz: {wanted} is already downloading, not dropping it");
    }
    qobuzcache::set_network_wanted(true);
    pf().want_id = wanted;
    PF_READY.notify_all();
}

/// Prefetches one track of the list while another plays: signed URL, download
/// and the sidecar files, so that everything is ready when its turn comes.
fn prepare_track(track: &Track) -> Option<String> {
    let file = qobuz::track_url(track.id)?;
    // getFileUrl costs hundreds of milliseconds, and in that window a "next"
    // may have abandoned everything and asked for another track. A download
    // that STARTS after that abandon can no longer be stopped by anyone and
    // holds the single download slot for a whole file.
    let superseded = {
        let p = pf();
        p.want_id != 0 && p.want_id != track.id
    };
    if superseded {
        log_err!("qobuz: {} no longer needed, not even starting it", track.id);
        return None;
    }
    let path = qobuzcache::start(track.id, &file.url, &file.mime, track.duration)?;
    // The REAL name against the one the queue guessed: if they differ the
    // queue points at a file that does not exist.
    let guessed = qobuzcache::path(track.id, qobuz::expected_mime());
    if guessed != path {
        log_err!("qobuz: WARNING real name '{path}' but the queue expects '{guessed}'");
    }
    qobuzcache::write_sidecars(
        track.id,
        &file.mime,
        &track.title,
        &track.artist,
        &track.album,
        &track.album_id,
        track.track_number,
        &track.cover,
    );
    // Prefetched tracks take card space too, which the cleanup keeps in check.
    qobuzcache::note_played(&path);
    // The cover arrives with the track, possibly an instant after the player
    // looked for one: if it is the track playing, the player is told.
    let p = path.clone();
    gui::post(move || {
        if device_state::get().current_file == p {
            player::refresh_now_playing();
        }
    });
    Some(path)
}

/// Starts `tracks[index]` and queues the whole list behind it. Runs on the
/// page's worker; returns the error to show, if any.
pub(super) fn do_play(tracks: &[Track], index: usize) -> Option<String> {
    let track = tracks.get(index)?;
    if !track.streamable {
        return Some(tr("stream_not_in_subscription"));
    }
    // Whatever was downloading for another track: the bandwidth is this one's.
    streamturn::abandon_all();

    let or_generic = |why: String| if why.is_empty() { tr("download_failed") } else { why };
    let Some(file) = qobuz::track_url(track.id) else {
        return Some(or_generic(qobuz::last_error()));
    };
    // The cache says what went wrong (no card, no network, card full); the
    // generic message only when even it does not know.
    let Some(path) = qobuzcache::start(track.id, &file.url, &file.mime, track.duration) else {
        return Some(or_generic(qobuzcache::last_error()));
    };
    qobuzcache::note_played(&path);
    // Tags BEFORE playback starts: that is when device_state reads them.
    let sidecars = |t: &Track, mime: &str, cover: &str| {
        qobuzcache::write_sidecars(t.id, mime, &t.title, &t.artist, &t.album, &t.album_id, t.track_number, cover)
    };
    sidecars(track, &file.mime, "");

    // The queue is the WHOLE list, not only what has downloaded: a file name
    // is the identifier plus the extension the chosen quality gives, so every
    // path is known before Qobuz is asked, and the files land underneath.
    let expected = qobuz::expected_mime();
    let mut paths = Vec::new();
    let mut queued = Vec::new();
    let mut start = 0;
    for (i, t) in tracks.iter().enumerate().take(MAX_HELD) {
        if !t.streamable {
            continue; // unplayable: not queued
        }
        if i == index {
            start = queued.len();
            // Queued under its REAL name, which with an unexpected container
            // may differ from the predicted one.
            paths.push(path.clone());
        } else {
            paths.push(qobuzcache::path(t.id, expected));
            // Tags for the rest at once: a few dozen bytes each, and without
            // them the Queue page shows track identifiers as titles.
            sidecars(t, expected, "");
        }
        queued.push(t.clone());
    }
    if queued.is_empty() {
        return None;
    }
    pf().queued = queued;
    device_state::play_list(&paths, start);

    // The cover last, with the music already playing, but before the player
    // opens so the image is there when it appears.
    sidecars(track, &file.mime, &track.cover);
    // The player opens as soon as the music starts, not at the end of the
    // job: the prefetch after it can take minutes.
    gui::post(|| {
        player::refresh_now_playing();
        player::sheet_open(true);
    });
    prefetch_start();
    None
}

fn prefetch_start() {
    let spawn = {
        let mut p = pf();
        !std::mem::replace(&mut p.started, true)
    };
    if spawn && std::thread::Builder::new().name("qobuz prefetch".into()).spawn(prefetch_main).is_err() {
        pf().started = false;
    }
    PF_READY.notify_all();
}

/// The queue watchdog, once a second on the UI thread -- the only one that
/// knows where playback is. It tells the cache which files it must not evict
/// (the ones still to play), and tells the thread which track to download
/// now: the first missing one from the current track to two ahead, which is
/// exactly the one playback waits for when it got there first.
pub(super) fn queue_watch() {
    // A library queue holds no cache files; walking it would be a database
    // read per entry once a second. The bookkeeping still runs: the flag
    // keeping Wi-Fi awake is only ever lowered here.
    let library_queue = playlist::is_library_backed();
    if library_queue {
        qobuzcache::set_protected(&[]);
        WAITING_FOR_TRACK.store(false, Ordering::Relaxed);
    }
    // Nothing is asked of the network while the Wi-Fi transfer is on: the
    // track would land on a card a server outside this process is writing.
    let transfer_on = wifitransfer::enabled();
    if transfer_on {
        WAITING_FOR_TRACK.store(false, Ordering::Relaxed);
    }

    let count = playlist::count();
    let current = playlist::current_index();
    if !library_queue {
        let protect: Vec<String> = match current {
            Some(c) => (c..count).filter_map(playlist::path_at).take(qobuzcache::PROTECTED_MAX).collect(),
            None => Vec::new(),
        };
        qobuzcache::set_protected(&protect);
    }

    // The identifier is read from the PATH the queue gives for a position: the
    // queue knows its own order, shuffle included.
    let mut want_id = 0;
    let have_queue = !pf().queued.is_empty();
    if let (false, false, Some(c), true) = (library_queue, transfer_on, current, have_queue) {
        for i in c..=(c + PREFETCH_AHEAD).min(count.saturating_sub(1)) {
            let Some(path) = playlist::path_at(i) else { continue };
            if !qobuzcache::owns(&path) {
                continue;
            }
            let id = qobuzcache::track_id(&path);
            if id != 0 && qobuzcache::find(id).is_none() {
                want_id = id;
                break;
            }
        }
    }
    {
        let mut p = pf();
        if p.want_id != want_id {
            p.want_id = want_id;
            PF_READY.notify_all();
        }
    }

    // The wait only holds while the queue points at a Qobuz track; otherwise
    // nothing would ever consume the flag and Wi-Fi would stay awake.
    if WAITING_FOR_TRACK.load(Ordering::Relaxed) {
        if let Some(wanted) = playlist::current_index().and_then(playlist::path_at) {
            if !qobuzcache::owns(&wanted) {
                WAITING_FOR_TRACK.store(false, Ordering::Relaxed);
            }
        }
    }
    // The only place that lowers the flag keeping Wi-Fi awake; those raising
    // it do so immediately so as not to leave a second-long gap.
    qobuzcache::set_network_wanted(want_id != 0 || WAITING_FOR_TRACK.load(Ordering::Relaxed));
}

// Not on the worker that serves taps: prefetching sits in wait_idle for the
// whole download, minutes on a real network, and tapping would do nothing
// meanwhile. This thread checks the wanted id before each step and gives up
// as soon as another track is started.
fn prefetch_main() {
    thread::be_background(Some("qobuz prefetch"));
    loop {
        let (id, recently_failed, track) = {
            let mut p = pf();
            while p.want_id == 0 {
                p = PF_READY.wait(p).unwrap_or_else(|e| e.into_inner());
            }
            let id = p.want_id;
            let recent = id == p.failed_id && p.failed_at.is_some_and(|t| t.elapsed() < PREFETCH_RETRY);
            // From identifier to track by SEARCHING the queued list, never by
            // trusting a position.
            (id, recent, p.queued.iter().find(|t| t.id == id).cloned())
        };
        if recently_failed {
            std::thread::sleep(Duration::from_millis(300));
            continue;
        }
        let Some(track) = track else {
            // Not in the queue being played: wait for the watchdog rather than
            // download for the previous queue.
            log_err!("qobuz: {id} is not in the list we know, not downloading it");
            let mut p = pf();
            p.failed_id = id;
            p.failed_at = Some(Instant::now());
            if p.want_id == id {
                p.want_id = 0;
            }
            continue;
        };

        qobuzcache::wait_idle();
        // The request may have changed while waiting for the slot: prev was
        // pressed and another track is needed now.
        if pf().want_id != id {
            continue;
        }

        let ok = prepare_track(&track).is_some();
        let superseded = {
            let mut p = pf();
            if !ok {
                p.failed_id = id;
                p.failed_at = Some(Instant::now());
            } else if p.failed_id == id {
                p.failed_id = 0;
            }
            // Served either way: the watchdog recomputes on its next pass.
            if p.want_id == id {
                p.want_id = 0;
            }
            p.want_id != 0 && p.want_id != id
        };
        if !ok {
            log_err!("qobuz: {id} does not download: {}", qobuzcache::last_error());
        }
        // If the request changed while THE DOWNLOAD was starting, what was just
        // started is a zombie nobody else knows of. Only the Qobuz download is
        // dropped: another service may be downloading what plays right now.
        if ok && superseded && qobuzcache::downloading_id() == id {
            log_err!("qobuz: {id} had started but is no longer needed, dropping it");
            qobuzcache::abandon_all();
        }
        if ok && !superseded {
            gui::post(resume_if_waiting);
        }
    }
}
