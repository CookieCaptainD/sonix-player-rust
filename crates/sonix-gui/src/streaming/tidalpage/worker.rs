//! The Tidal page's threads (tidalpage.c, "the worker", "playback",
//! "prefetch"): everything that talks to the network blocks and cannot run on
//! the GUI thread.
//!
//! One worker, one slot for the job to do: if a second entry is tapped while
//! the first is still loading, the second is the one that matters. Results go
//! back through `gui::post` carrying their own data, so -- unlike the C, whose
//! single result buffer made the worker wait for the GUI to read it -- a fast
//! login poll can never overwrite a result the GUI has not read yet.

use super::{job_done, Job, Kind, MAX_HELD, PAGE_LIMIT};
use crate::nowplaying::player;
use crate::shell::gui;
use sonix_system::core::lang::{tr, trf};
use sonix_system::core::thread;
use sonix_system::decode::growfile;
use sonix_system::net::wifitransfer;
use sonix_system::playback::{device_state, playlist};
use sonix_system::streaming::tidal::{self, Album, Artist, LoginState, Playlist, Track};
use sonix_system::streaming::{streamturn, tidalcache};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Condvar, Mutex, MutexGuard};
use std::time::{Duration, Instant};

/// What a job brought back.
pub(super) enum Payload {
    Nothing,
    Tracks(Vec<Track>),
    Albums(Vec<Album>),
    Artists(Vec<Artist>),
    Playlists(Vec<Playlist>),
    Login(tidal::Login),
    Poll(LoginState),
}

pub(super) struct Outcome {
    pub job: Job,
    /// Empty when it worked.
    pub error: String,
    pub title: String,
    pub payload: Payload,
    /// The showcase (0..3) that came back empty.
    pub featured_gone: Option<usize>,
}

fn lock<T>(m: &Mutex<T>) -> MutexGuard<'_, T> {
    m.lock().unwrap_or_else(|e| e.into_inner())
}

// ---------------------------------------------------------------------------
// the worker
// ---------------------------------------------------------------------------

struct JobSlot {
    pending: Option<Job>,
    started: bool,
}

static JOBS: Mutex<JobSlot> = Mutex::new(JobSlot { pending: None, started: false });
static JOB_READY: Condvar = Condvar::new();

pub(super) fn submit(job: Job) {
    let mut s = lock(&JOBS);
    if !s.started {
        s.started = std::thread::Builder::new().name("tidal".into()).spawn(worker_main).is_ok();
    }
    s.pending = Some(job);
    JOB_READY.notify_one();
}

fn worker_main() {
    loop {
        let job = {
            let mut s = lock(&JOBS);
            loop {
                if let Some(j) = s.pending.take() {
                    break j;
                }
                s = JOB_READY.wait(s).unwrap_or_else(|e| e.into_inner());
            }
        };
        let out = run_job(job);
        if !gui::post(move || job_done(out)) {
            eprintln!("tidal: GUI queue full, a result was lost");
        }
    }
}

/// `Some(list)` or the error, as text.
fn listed<T>(r: Option<Vec<T>>, error: &mut String) -> Vec<T> {
    r.unwrap_or_else(|| {
        *error = tidal::last_error();
        if error.is_empty() {
            *error = tr("download_failed");
        }
        Vec::new()
    })
}

/// How many entries the page at `offset` may ask for.
pub(super) fn page_want(offset: usize) -> usize {
    MAX_HELD.saturating_sub(offset).min(PAGE_LIMIT)
}

fn run_job(job: Job) -> Outcome {
    let off = if job.offset >= MAX_HELD { 0 } else { job.offset };
    let want = page_want(off);
    let mut error = String::new();
    let mut featured_gone = None;
    let title = match job.kind {
        Kind::FavTracks => tr("favourite_tracks"),
        Kind::FavAlbums => tr("favourite_albums"),
        Kind::UserPlaylists => tr("my_playlists"),
        _ => job.text.chars().take(150).collect(),
    };
    let payload = match job.kind {
        Kind::LoginBegin => match tidal::login_begin() {
            Some(l) => Payload::Login(l),
            None => {
                error = tidal::last_error();
                Payload::Nothing
            }
        },
        Kind::LoginPoll => {
            let state = job.login.as_ref().map_or(LoginState::Error, tidal::login_poll);
            // Only this thread knows why: last_error() is per thread.
            if state == LoginState::Error {
                error = tidal::last_error();
            }
            Payload::Poll(state)
        }
        Kind::SearchTracks => Payload::Tracks(listed(tidal::search_tracks(&job.text, off, want), &mut error)),
        Kind::SearchAlbums => Payload::Albums(listed(tidal::search_albums(&job.text, off, want), &mut error)),
        Kind::SearchArtists => Payload::Artists(listed(tidal::search_artists(&job.text, off, want), &mut error)),
        Kind::AlbumTracks => Payload::Tracks(listed(tidal::album_tracks(&job.id_text, off, want), &mut error)),
        Kind::ArtistAlbums => Payload::Albums(listed(tidal::artist_albums(job.id, off, want), &mut error)),
        // The only list requested by text: Tidal playlists are UUIDs.
        Kind::PlaylistTracks => Payload::Tracks(listed(tidal::playlist_tracks(&job.id_text, off, want), &mut error)),
        Kind::FavTracks => Payload::Tracks(listed(tidal::favorite_tracks(off, want), &mut error)),
        Kind::FavAlbums => Payload::Albums(listed(tidal::favorite_albums(off, want), &mut error)),
        Kind::UserPlaylists => Payload::Playlists(listed(tidal::user_playlists(off, want), &mut error)),
        Kind::Featured => {
            // The showcase is the only request that can fail without anything
            // being wrong: its endpoint is no longer confirmed by anyone (see
            // tidal.rs). No error is shown -- the row simply goes.
            let albums = tidal::featured_albums(&job.text2, off, want).unwrap_or_default();
            if albums.is_empty() {
                featured_gone = Some(job.index);
            }
            Payload::Albums(albums)
        }
        Kind::Play => {
            error = do_play(&job.tracks, job.index);
            Payload::Nothing
        }
        Kind::None => Payload::Nothing,
    };
    Outcome { job: Job { offset: off, tracks: Vec::new(), ..job }, error, title, payload, featured_gone }
}

// ---------------------------------------------------------------------------
// playback
//
// The tapped track downloads and starts on its own. The ones after it in the
// same list download while it plays and queue up as they arrive, so an album
// plays straight through without waiting for the whole thing.
// ---------------------------------------------------------------------------

/// How many tracks to prefetch. Two, not four: a hi-res track runs to about
/// 190 MB, and four ahead fills the cache for a queue nobody may listen to.
const PREFETCH_AHEAD: usize = 2;
const PREFETCH_RETRY: Duration = Duration::from_millis(4000);

/// Playback stopped on a track that was not there yet: when the file arrives,
/// it resumes from where it stopped. Atomic: set from whatever thread
/// device_state asks on.
static WAITING: AtomicBool = AtomicBool::new(false);

/// The whole queued list: what the prefetch thread and on-demand fetches look
/// tracks up in, by id -- with shuffle on the queue has its own order.
static QUEUED: Mutex<Vec<Track>> = Mutex::new(Vec::new());

/// The network is slower than the track: say so instead of a frozen screen.
pub(super) fn on_slow_start(seconds: i32) {
    gui::notify_popup(&trf("stream_slow_connection", &[&seconds]));
}

fn resume_if_waiting() {
    if !WAITING.load(Ordering::Relaxed) {
        return;
    }
    // The Wi-Fi transfer is a file server on the card this track was just
    // written to. Nothing starts playing under it.
    if wifitransfer::enabled() {
        return;
    }
    let Some(index) = playlist::current_index() else { return };
    let Some(path) = playlist::path_at(index) else { return };
    if tidalcache::owns(&path) && !track_is_playable(&path) {
        // A different track arrived. Logged: when the resume does not fire,
        // this is the place to look.
        eprintln!("tidal: something arrived but the queue is waiting for '{path}', which is not ready");
        return;
    }
    WAITING.store(false, Ordering::Relaxed);
    eprintln!("tidal: restarting the queue from slot {index} ('{path}')");
    device_state::play_queue_index(index);
    player::refresh_now_playing();
}

fn track_is_playable(path: &str) -> bool {
    let id = tidalcache::track_id(path);
    // Fully downloaded, under this name or another container: the manifest
    // decides the container, only seen at play time.
    if id != 0 && tidalcache::find(id).is_some() {
        return true;
    }
    // Or downloading right now: the decoder reads a growing file. Two
    // questions (growfile by path, the cache by id); a disagreement is logged.
    let growing = growfile::is_growing(path);
    let downloading = id != 0 && tidalcache::downloading_id() == id;
    if growing != downloading {
        eprintln!("tidal: '{path}' -- growfile says {growing}, the cache says {downloading}: THEY DISAGREE");
    }
    growing || downloading
}

/// "Can this file be played right now?", for device_state. Called from any
/// thread, so everything on screen goes through gui::post.
pub fn prepare_track(path: &str) -> bool {
    if !tidalcache::owns(path) {
        WAITING.store(false, Ordering::Relaxed);
        return true; // not a Tidal file
    }
    // If Qobuz refuses first this is not called at all, so the flag is also
    // cleared by queue_watch, which runs regardless.
    if track_is_playable(path) {
        WAITING.store(false, Ordering::Relaxed);
        return true;
    }
    eprintln!(
        "tidal: '{path}' not ready (id={}, downloading={}): stopping and requesting it",
        tidalcache::track_id(path),
        tidalcache::downloading_id()
    );
    tidalcache::set_network_wanted(true);
    WAITING.store(true, Ordering::Relaxed);
    // Stop first, and not out of politeness: the previous track may be reading
    // a file prefetch_urgent() is about to abandon, which reads as "track
    // finished", advances onto another missing track, and loops.
    device_state::stop();
    prefetch_urgent(path);
    gui::notify_popup("downloading");
    false
}

fn cover_ready(path: String) {
    // The cover arrives with the track, possibly an instant after the player
    // looked for one.
    if device_state::get().current_file == path {
        player::refresh_now_playing();
    }
}

/// The error text, empty when playback started.
fn do_play(tracks: &[Track], index: usize) -> String {
    let Some(track) = tracks.get(index) else { return String::new() };
    if !track.streamable {
        return tr("stream_not_in_subscription");
    }
    // Whatever was downloading for another track: the bandwidth is this one's.
    streamturn::abandon_all();

    let Some(stream) = tidal::track_stream(track.id) else {
        let why = tidal::last_error();
        return if why.is_empty() { tr("download_failed") } else { why };
    };
    let Some(path) = tidalcache::start(track.id, &stream, track.duration) else {
        // The cache knows what went wrong (no card, no network, card full).
        let why = tidalcache::last_error();
        return if why.is_empty() { tr("download_failed") } else { why };
    };
    let mime = stream.mime.clone();
    drop(stream);
    tidalcache::note_played(&path);
    // Tags before playback starts: that is when device_state reads them.
    let tags = |t: &Track, mime: &str, cover: &str| {
        tidalcache::write_sidecars(t.id, mime, &t.title, &t.artist, &t.album, &t.album_id, t.track_number, cover)
    };
    tags(track, &mime, "");

    // The whole list goes in the queue, not only what has downloaded: every
    // path is known up front (id plus the extension the chosen quality
    // implies), the files land underneath, and a missing one is asked for when
    // playback reaches it. Where the track already exists under another
    // container, the real name is used.
    let expected = tidal::expected_mime();
    let mut paths = Vec::new();
    let mut queued = Vec::new();
    let mut start = 0;
    for (i, t) in tracks.iter().enumerate() {
        if !t.streamable || queued.len() >= MAX_HELD {
            continue; // unplayable: keep it out of the queue
        }
        if i == index {
            start = queued.len();
            paths.push(path.clone());
        } else {
            paths.push(tidalcache::find(t.id).unwrap_or_else(|| tidalcache::path(t.id, expected)));
        }
        queued.push(t.clone());
    }
    if queued.is_empty() {
        return String::new();
    }
    // Tags for the whole queue right away (tiny text files, no covers), or the
    // Queue page shows track ids for everything not yet downloaded.
    for (i, t) in queued.iter().enumerate() {
        if i != start {
            tags(t, expected, "");
        }
    }
    *lock(&QUEUED) = queued;
    device_state::play_list(&paths, start);

    // The cover now, with the music already playing, and before the player
    // opens so the image is there when it appears.
    tags(track, &mime, &track.cover);
    gui::post(|| {
        player::refresh_now_playing();
        player::sheet_open(true);
    });
    prefetch_kick();
    String::new()
}

// ---------------------------------------------------------------------------
// prefetch, on its own thread
//
// Not on the worker that serves taps: prefetching waits its turn among the
// downloads, which on a real network is minutes, and taps must still work.
// ---------------------------------------------------------------------------

struct Prefetch {
    /// Which queued track to download now, as a Tidal id; 0 = nothing. An id,
    /// not a position: shuffle reorders the queue.
    want_id: i64,
    started: bool,
    /// The last track that failed and when: not retried at once, or the
    /// watchdog would hammer Tidal every second for the same answer.
    failed_id: i64,
    failed_at: Option<Instant>,
}

static PF: Mutex<Prefetch> = Mutex::new(Prefetch { want_id: 0, started: false, failed_id: 0, failed_at: None });
static PF_READY: Condvar = Condvar::new();

fn prefetch_kick() {
    let mut p = lock(&PF);
    if !p.started {
        p.started = std::thread::Builder::new().name("tidal prefetch".into()).spawn(prefetch_main).is_ok();
    }
    PF_READY.notify_all();
}

/// The extensionless stem of a cache path, dot kept: "<dir>/12345678.".
pub(super) fn path_stem(path: &str) -> &str {
    match path.rfind('.') {
        Some(dot) => &path[..=dot],
        None => path,
    }
}

/// The track needed right now (prev pressed, or the queue reached one never
/// prefetched): the thread is asked at once and the running download is
/// abandoned -- unless it is already this very track, the most expensive
/// mistake here, since it would restart from zero every time.
fn prefetch_urgent(wanted_path: &str) {
    let wanted = tidalcache::track_id(wanted_path);
    if wanted == 0 {
        return;
    }
    let stem = path_stem(wanted_path);
    let already_ours = (!stem.is_empty() && growfile::prefix_is_growing(stem)) || tidalcache::downloading_id() == wanted;
    if already_ours {
        eprintln!("tidal: {wanted} is already downloading, not dropping it");
    } else {
        streamturn::abandon_all();
    }
    tidalcache::set_network_wanted(true);
    lock(&PF).want_id = wanted;
    prefetch_kick();
}

/// Manifest, download and sidecars of one queued track while another plays.
fn prefetch_one(track: &Track) -> bool {
    let Some(stream) = tidal::track_stream(track.id) else { return false };
    // The manifest costs real network time, and inside that window a next may
    // have asked for another track. A download started after that abandon
    // could no longer be stopped.
    let superseded = {
        let p = lock(&PF);
        p.want_id != 0 && p.want_id != track.id
    };
    if superseded {
        eprintln!("tidal: {} no longer needed, not even starting it", track.id);
        return false;
    }
    let Some(path) = tidalcache::start(track.id, &stream, track.duration) else { return false };
    // The real name against the one the queue guessed: if they differ the
    // queue points at a file that does not exist.
    let guessed = tidalcache::path(track.id, tidal::expected_mime());
    if guessed != path {
        eprintln!("tidal: WARNING real name '{path}' but the queue expects '{guessed}'");
    }
    // The manifest's real MIME type: a FLAC stitched from segments has no tags
    // of its own and these sidecars are all the player reads.
    tidalcache::write_sidecars(
        track.id,
        &stream.mime,
        &track.title,
        &track.artist,
        &track.album,
        &track.album_id,
        track.track_number,
        &track.cover,
    );
    tidalcache::note_played(&path);
    gui::post(move || cover_ready(path));
    true
}

fn prefetch_main() {
    thread::be_background(Some("tidal prefetch"));
    loop {
        let id = {
            let mut p = lock(&PF);
            while p.want_id == 0 {
                p = PF_READY.wait(p).unwrap_or_else(|e| e.into_inner());
            }
            let recent_failure = p.failed_id == p.want_id && p.failed_at.is_some_and(|t| t.elapsed() < PREFETCH_RETRY);
            if recent_failure {
                drop(p);
                std::thread::sleep(Duration::from_millis(300));
                continue;
            }
            p.want_id
        };

        let track = lock(&QUEUED).iter().find(|t| t.id == id).cloned();
        let Some(track) = track else {
            // Not in the queue being played: wait for the watchdog rather than
            // download for the previous queue.
            eprintln!("tidal: {id} is not in the list we know, not downloading it");
            let mut p = lock(&PF);
            p.failed_id = id;
            p.failed_at = Some(Instant::now());
            if p.want_id == id {
                p.want_id = 0;
            }
            continue;
        };

        tidalcache::wait_idle();
        // Prev may have been pressed while waiting for a turn.
        if lock(&PF).want_id != id {
            continue;
        }

        let ok = prefetch_one(&track);
        let superseded = {
            let mut p = lock(&PF);
            if !ok {
                eprintln!("tidal: {id} does not download: {}", tidalcache::last_error());
                p.failed_id = id;
                p.failed_at = Some(Instant::now());
            } else if p.failed_id == id {
                p.failed_id = 0;
            }
            // Done either way: the watchdog recomputes on its next pass.
            if p.want_id == id {
                p.want_id = 0;
            }
            p.want_id != 0 && p.want_id != id
        };
        // A download that started just as the request changed is a zombie
        // only this place knows about. Tidal's own only: another service may
        // be downloading what is playing right now.
        if ok && superseded && tidalcache::downloading_id() == id {
            eprintln!("tidal: {id} had started but is no longer needed, dropping it");
            tidalcache::abandon_all();
        }
        if ok && !superseded {
            gui::post(resume_if_waiting);
        }
    }
}

/// The queue watchdog, once a second on the GUI thread, the only one that
/// knows where playback is: protects the queued files from the cache's
/// cleanup, and tells the prefetch thread the first missing track between
/// the playing one and the two after it.
pub(super) fn queue_watch() {
    // A library queue holds no cache files; walking it would be a database
    // read per entry every second. The waiting flag is still lowered here.
    let library_queue = playlist::is_library_backed();
    if library_queue {
        tidalcache::set_protected(&[]);
        WAITING.store(false, Ordering::Relaxed);
    }
    // Nothing is fetched while the Wi-Fi transfer runs a server on the card.
    let transfer_on = wifitransfer::enabled();
    if transfer_on {
        WAITING.store(false, Ordering::Relaxed);
    }

    let count = playlist::count();
    let current = playlist::current_index();
    if !library_queue {
        let protected: Vec<String> = current
            .map(|c| (c..count).filter_map(playlist::path_at).take(tidalcache::PROTECTED_MAX).collect())
            .unwrap_or_default();
        tidalcache::set_protected(&protected);
    }

    // The id is read from the queue's own path for each position: the queue
    // knows its order, shuffle included.
    let mut want_id = 0;
    let have_queue = !lock(&QUEUED).is_empty();
    if let (false, false, Some(cur), true) = (library_queue, transfer_on, current, have_queue) {
        for i in cur..=(cur + PREFETCH_AHEAD).min(count.saturating_sub(1)) {
            let Some(path) = playlist::path_at(i) else { continue };
            if !tidalcache::owns(&path) {
                continue;
            }
            let id = tidalcache::track_id(&path);
            if id != 0 && tidalcache::find(id).is_none() {
                want_id = id;
                break;
            }
        }
    }

    {
        let mut p = lock(&PF);
        if p.want_id != want_id {
            p.want_id = want_id;
            PF_READY.notify_all();
        }
    }

    // "Waiting" only holds while the queue waits on a Tidal file; the queue is
    // asked, not current_file, which still names the previous track right
    // after a stop.
    if WAITING.load(Ordering::Relaxed) {
        let other = current.and_then(playlist::path_at).is_some_and(|p| !tidalcache::owns(&p));
        if other {
            WAITING.store(false, Ordering::Relaxed);
        }
    }
    tidalcache::set_network_wanted(want_id != 0 || WAITING.load(Ordering::Relaxed));
}
