//! The podcast page's threads (podcastpage.c, "the worker", "waiting for an
//! episode to come down", "the feed addresses"): everything that talks to the
//! network blocks and cannot run on the GUI thread.
//!
//! One worker, one slot for the job to do. Results go back through
//! `gui::post` carrying their own data, so -- unlike the C, whose single result
//! buffer made the worker wait for the GUI to read it -- the worker never
//! waits on the GUI. What the C protected with that wait (a list drawn from an
//! array being rewritten) cannot happen; what it also gave, a way for the page
//! to tell that a result is on its way, is `busy()`.

use super::{feed_done, job_done, Job, Kind, FEEDS_MAX, FEED_MAX, FEED_STEP, LIMIT, QUEUE_MAX};
use crate::nowplaying::player;
use crate::shell::gui;
use crate::streaming::podcastcard::{self, Show};
use sonix_system::core::lang::tr;
use sonix_system::core::thread;
use sonix_system::decode::growfile;
use sonix_system::net::wifitransfer;
use sonix_system::playback::{device_state, playlist};
use sonix_system::streaming::podcast::{self, Episode, Feed};
use sonix_system::streaming::{podcastcache, podcaststate, podcastsubs, streamturn};
use std::sync::atomic::{AtomicBool, AtomicU32, Ordering};
use std::sync::{Condvar, Mutex, MutexGuard};
use std::time::Duration;

fn lock<T>(m: &Mutex<T>) -> MutexGuard<'_, T> {
    m.lock().unwrap_or_else(|e| e.into_inner())
}

/// What a job brought back.
pub(super) enum Payload {
    Nothing,
    /// A list of podcasts: what the catalogue sent before the discards, and
    /// the limit it was asked with (together they say whether it was full).
    Feeds { feeds: Vec<Feed>, raw: usize, want: usize },
    /// The podcasts on the card.
    Shows(Vec<Show>),
}

pub(super) struct Outcome {
    pub job: Job,
    /// Empty when it worked.
    pub error: String,
    pub payload: Payload,
}

/// A podcast's list, for its page (podcastcard).
pub(super) struct FeedAnswer {
    pub ticket: u32,
    pub episodes: Result<Vec<Episode>, String>,
    pub want: usize,
    /// As many came back as were asked for.
    pub full: bool,
    pub info: Option<Feed>,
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

/// Results posted to the GUI and not handled yet.
static POSTED: AtomicU32 = AtomicU32::new(0);

/// One job waits at a time. A podcast's page whose request is pushed out by
/// another job is told -- the ticket returned here -- so it asks again rather
/// than wait for nothing.
pub(super) fn submit(job: Job) -> Option<u32> {
    let mut s = lock(&JOBS);
    if !s.started {
        s.started = std::thread::Builder::new().name("podcast worker".into()).spawn(worker_main).is_ok();
    }
    let dropped = s.pending.as_ref().filter(|p| p.kind == Kind::Feed && job.kind != Kind::Feed).map(|p| p.ticket);
    s.pending = Some(job);
    JOB_READY.notify_one();
    dropped
}

/// A job is waiting, or a result is on its way to the GUI: the lists drawn on
/// the spot must not jump the queue, or the result would land on top of them.
pub(super) fn busy() -> bool {
    lock(&JOBS).pending.is_some() || POSTED.load(Ordering::SeqCst) > 0
}

/// The GUI has taken a result.
pub(super) fn taken() {
    // One per post, never more: it cannot go below zero.
    POSTED.fetch_sub(1, Ordering::SeqCst);
}

fn post(f: impl FnOnce() + Send + 'static) {
    POSTED.fetch_add(1, Ordering::SeqCst);
    if !gui::post(f) {
        taken();
        eprintln!("podcast: GUI queue full, a result was lost");
    }
}

fn worker_main() {
    thread::be_background(Some("podcast worker"));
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
        // A podcast's page: its own answer, which leaves the list on this
        // page as it is.
        if job.kind == Kind::Feed {
            let answer = run_feed_job(&job);
            post(move || feed_done(answer));
            continue;
        }
        let out = run_job(job);
        post(move || job_done(out));
    }
}

fn error_or(why: String) -> String {
    if why.is_empty() {
        tr("download_failed")
    } else {
        why
    }
}

/// How many entries a list job asks for in all. The catalogue does not page
/// with an offset, so continuing a list is the same request with a higher
/// limit, and the whole list comes back each time.
pub(super) fn job_want(job: &Job) -> usize {
    let want = if job.want == 0 { LIMIT } else { job.want };
    want.min(if job.kind.plays() { FEED_MAX } else { FEEDS_MAX })
}

fn run_job(job: Job) -> Outcome {
    let want = job_want(&job);
    let mut error = String::new();
    let payload = match job.kind {
        Kind::Search | Kind::Trending => {
            let r = if job.kind == Kind::Search { podcast::search(&job.text, want) } else { podcast::trending(want) };
            match r {
                Some(feeds) => Payload::Feeds { feeds, raw: podcast::last_raw_count(), want },
                None => {
                    error = error_or(podcast::last_error());
                    Payload::Nothing
                }
            }
        }
        // No network: the list is on the card, all of it at once.
        Kind::Followed => {
            let feeds = podcastsubs::list();
            let raw = feeds.len();
            Payload::Feeds { feeds, raw, want: raw }
        }
        // Only when the page could not draw it on the spot (see show_card_now).
        Kind::Card => Payload::Shows(podcastcard::shows(podcastcard::MAX_SHOWS)),
        Kind::Play => {
            // The list the tap was made on, carried by the job: the episode
            // tapped and the ones after it are taken from there.
            let index = usize::try_from(job.index).ok().filter(|&i| job.episodes.get(i).is_some_and(|e| e.id == job.id));
            match index {
                None => error = tr("podcast_that_episode_is_gone"),
                Some(index) => {
                    *lock(&QUEUED) = job.episodes.clone();
                    if let Err(e) = play_queued_from(&job.episodes, index) {
                        error = e;
                    }
                }
            }
            Payload::Nothing
        }
        Kind::Resume => {
            if let Err(e) = run_resume(&job) {
                error = e;
            }
            Payload::Nothing
        }
        Kind::Feed | Kind::None => Payload::Nothing,
    };
    Outcome { job: Job { episodes: Vec::new(), ..job }, error, payload }
}

// An episode of the catalogue left halfway: its podcast's list first, so the
// episodes after this one follow it as they would from a tap; the one episode
// alone when it is older than the first step of the list, or the podcast is
// not known.
fn run_resume(job: &Job) -> Result<(), String> {
    let mut list = if job.feed > 0 { podcast::episodes(job.feed, FEED_STEP).unwrap_or_default() } else { Vec::new() };
    let mut index = list.iter().position(|e| e.id == job.id);
    if index.is_none() {
        let one = podcast::episode_in_feed(job.feed, job.id).ok_or_else(|| error_or(podcast::last_error()))?;
        list = vec![one];
        index = Some(0);
    }
    *lock(&QUEUED) = list.clone();
    play_queued_from(&list, index.unwrap_or(0))
}

// On the worker. The answer goes into the list the fetch thread knows, too:
// the episodes of the podcast being looked at are the likeliest to be asked
// for next.
fn run_feed_job(job: &Job) -> FeedAnswer {
    let want = if job.want == 0 { FEED_STEP } else { job.want }.min(FEED_MAX);
    let info = if job.with_info { podcast::feed(job.id) } else { None };
    let (episodes, full) = match podcast::episodes(job.id, want) {
        Some(list) => {
            let full = podcast::last_raw_count() >= want;
            *lock(&QUEUED) = list.clone();
            (Ok(list), full)
        }
        None => (Err(error_or(podcast::last_error())), false),
    };
    FeedAnswer { ticket: job.ticket, episodes, want, full, info }
}

// ---------------------------------------------------------------------------
// playing
// ---------------------------------------------------------------------------

/// The author and the artwork of the podcast being browsed. The author does
/// not arrive with the episodes -- the catalogue's episode list carries the
/// podcast's title and not its author -- but the sidecar files need it,
/// because that is where the player's star takes what it needs to follow the
/// podcast without asking the network. Set by the podcast's page
/// (`set_browsing`), read on the threads.
pub(super) static BROWSING: Mutex<(String, String)> = Mutex::new((String::new(), String::new()));

fn browsing() -> (String, String) {
    lock(&BROWSING).clone()
}

/// Downloads an episode and writes its sidecars; the local path.
fn fetch_episode(e: &Episode) -> Option<String> {
    let path = podcastcache::start(e.id, &e.enclosure, &e.mime, e.duration_secs)?;
    let (author, image) = browsing();
    let image = if image.is_empty() { e.image.clone() } else { image };
    podcastcache::write_sidecars(e.id, &e.mime, &e.title, &e.feed_title, e.feed_id, &author, &image, &e.image, true);
    Some(path)
}

/// How many bytes must be down before a seek to `resume` of `duration`
/// seconds in a file of `total` bytes is safe: a little past the proportional
/// point, because the bitrate is never quite even.
pub(super) fn bytes_needed(total: i64, resume: f64, duration: f64) -> f64 {
    total as f64 * (resume / duration) * 1.02 + 65536.0
}

// Waits, on the worker, until the point an episode was left at has come down:
// a seek past what has arrived is refused rather than waited for, so starting
// a growing file in the middle needs the bytes there first. Gives up -- and
// the episode starts from the top -- after two minutes, when the server did
// not say how long the file is, or when another job has been asked for.
fn wait_for_resume_point(path: &str, resume: f64, duration: f64) -> f64 {
    if resume <= 0.0 || !growfile::is_growing(path) {
        return resume;
    }
    let mut reached = 0.0;
    for _ in 0..600 {
        let Some((done, total)) = growfile::registry().span(path) else {
            // Finished meanwhile, or no length announced.
            reached = if growfile::is_growing(path) { 0.0 } else { resume };
            break;
        };
        if duration <= 0.0 {
            break;
        }
        if done as f64 >= bytes_needed(total, resume, duration) {
            reached = resume;
            break;
        }
        if lock(&JOBS).pending.is_some() {
            break;
        }
        std::thread::sleep(Duration::from_millis(200));
    }
    if reached <= 0.0 {
        eprintln!("podcast: '{path}' did not come down as far as {resume:.0} s, starting it from the top");
    }
    reached
}

fn play_started() {
    player::refresh_now_playing();
    player::sheet_open(true);
}

/// Downloads `list[index]`, queues it and the ones after it, and starts it --
/// from where it was left, if it was. The error text when the download cannot
/// start.
fn play_queued_from(list: &[Episode], index: usize) -> Result<(), String> {
    // Drop whatever was coming down: this is the user's order, not a fetch
    // ahead.
    streamturn::abandon_all();
    podcastcache::set_network_wanted(true);

    let first = &list[index];
    let path = fetch_episode(first).ok_or_else(|| error_or(podcastcache::last_error()))?;

    // Where it was left, by its id: the same whether it was streamed or kept.
    let mut resume = 0.0;
    if let Some(st) = podcaststate::get_episode(first.id).filter(|s| !s.played && s.position > 5.0) {
        let duration = if st.duration > 0.0 { st.duration } else { first.duration_secs as f64 };
        resume = wait_for_resume_point(&path, st.position - 3.0, duration);
    }

    // The queue: this episode and the ones AFTER it in the list, that is,
    // going back in time. The others are not downloaded now -- they come down
    // when their turn arrives (see prepare_track).
    let (author, image) = browsing();
    let paths: Vec<String> = list[index..]
        .iter()
        .take(QUEUE_MAX)
        .enumerate()
        .map(|(k, q)| {
            if k == 0 {
                return path.clone();
            }
            podcastcache::find(q.id).unwrap_or_else(|| {
                // The tags for the whole queue at once: text files of a few
                // dozen bytes, and without them the Queue page would show the
                // file name, which is the id, for every episode not yet
                // downloaded. Not the cover: that is fetched at its turn.
                podcastcache::write_sidecars(q.id, &q.mime, &q.title, &q.feed_title, q.feed_id, &author, &image, &q.image, false);
                podcastcache::path(q.id, &q.mime)
            })
        })
        .collect();

    // Ordered: a podcast queue already has its order, newest first going
    // back. The plain call would shuffle it whenever the play mode is random.
    device_state::play_list_ordered_at(&paths, 0, if resume > 0.0 { resume } else { -1.0 });
    gui::post(play_started);
    Ok(())
}

// ---------------------------------------------------------------------------
// waiting for an episode to come down
//
// Much simpler than on Qobuz and Tidal: nothing is fetched ahead -- an episode
// is sixty megabytes and runs an hour. There is one request at a time, and it
// is always "the episode needed NOW".
// ---------------------------------------------------------------------------

/// The episodes that are known: what the address of the one the queue asks
/// for is found from. Filled when a podcast's list arrives, and from the list
/// a tap was made on.
static QUEUED: Mutex<Vec<Episode>> = Mutex::new(Vec::new());

struct Fetch {
    want_id: i64,
    /// Its podcast, from the sidecar: what a catalogue request by id needs.
    want_feed: i64,
    started: bool,
}

static FETCH: Mutex<Fetch> = Mutex::new(Fetch { want_id: 0, want_feed: 0, started: false });
static FETCH_READY: Condvar = Condvar::new();

/// Playback stopped on an episode that was not there yet: it restarts when
/// the file arrives. Atomic: device_state asks from its own thread.
static WAITING: AtomicBool = AtomicBool::new(false);

pub(super) fn fetch_start_thread() {
    let mut f = lock(&FETCH);
    if !f.started {
        f.started = std::thread::Builder::new().name("podcast fetch".into()).spawn(fetch_main).is_ok();
    }
}

fn episode_is_playable(path: &str) -> bool {
    let id = podcastcache::episode_id(path);
    if podcastcache::find(id).is_some() {
        return true;
    }
    // Or it is coming down right now: the decoder can read a growing file.
    // Two questions and not one: the comparison by path and the one by id can
    // disagree, and the id cannot be wrong.
    growfile::is_growing(path) || (id != 0 && podcastcache::downloading_id() == id)
}

fn resume_if_waiting() {
    if !WAITING.load(Ordering::Relaxed) {
        return;
    }
    // The Wi-Fi transfer is a file server running as root on the card this
    // episode was just written to. Nothing starts playing under it.
    if wifitransfer::enabled() {
        return;
    }
    let Some(index) = playlist::current_index() else { return };
    let Some(path) = playlist::path_at(index) else { return };
    if podcastcache::owns(&path) && !episode_is_playable(&path) {
        eprintln!("podcast: something arrived but the queue is waiting for '{path}', which is not ready");
        return;
    }
    WAITING.store(false, Ordering::Relaxed);
    eprintln!("podcast: restarting the queue from slot {index}");
    device_state::play_queue_index(index);
    player::refresh_now_playing();
}

/// "Can this file be played right now?", asked by device_state an instant
/// before a file is started, from any thread.
pub fn prepare_track(path: &str) -> bool {
    if !podcastcache::owns(path) {
        WAITING.store(false, Ordering::Relaxed);
        return true; // not a podcast episode
    }
    if episode_is_playable(path) {
        WAITING.store(false, Ordering::Relaxed);
        return true;
    }
    eprintln!("podcast: '{path}' not ready (id={}): stopping and requesting it", podcastcache::episode_id(path));
    // Stop what was playing FIRST: the previous file is still coming down and
    // is exactly what prefetch_urgent is about to abandon. Pulled out from
    // under the audio thread it reports "track finished", and the queue
    // advances by itself onto another missing episode.
    podcastcache::set_network_wanted(true);
    WAITING.store(true, Ordering::Relaxed);
    device_state::stop();
    prefetch_urgent(path);
    gui::notify_popup("downloading");
    false
}

/// The extensionless stem of a path, dot kept: "<dir>/12345678.".
pub(super) fn path_stem(path: &str) -> &str {
    match path.rfind('.') {
        Some(dot) => &path[..=dot],
        None => path,
    }
}

fn prefetch_urgent(wanted_path: &str) {
    let wanted = podcastcache::episode_id(wanted_path);
    if wanted == 0 {
        return;
    }
    // Is this one already coming down? Asked both ways, and if so it is NOT
    // abandoned: throwing away a wait already under way means starting from
    // zero and never reaching the end.
    let stem = path_stem(wanted_path);
    let already_ours = (!stem.is_empty() && growfile::prefix_is_growing(stem)) || podcastcache::downloading_id() == wanted;
    if !already_ours {
        streamturn::abandon_all();
    }
    podcastcache::set_network_wanted(true);
    let feed = podcastcache::feed_id(wanted_path).unwrap_or(0);
    let mut f = lock(&FETCH);
    f.want_id = wanted;
    f.want_feed = feed;
    FETCH_READY.notify_all();
}

fn fetch_main() {
    thread::be_background(Some("podcast fetch"));
    loop {
        let (id, feed) = {
            let mut f = lock(&FETCH);
            while f.want_id == 0 {
                f = FETCH_READY.wait(f).unwrap_or_else(|e| e.into_inner());
            }
            (f.want_id, f.want_feed)
        };
        let clear_if = |id: i64| {
            let mut f = lock(&FETCH);
            if f.want_id == id {
                f.want_id = 0;
            }
        };

        // Not known does not mean lost: the queue outlives the last list
        // looked at -- opening another podcast, or a queue resumed after a
        // shutdown, is enough for the episode coming up not to be in it -- and
        // one catalogue request by id settles it.
        let known = lock(&QUEUED).iter().find(|e| e.id == id).cloned();
        let episode = match known {
            Some(e) => e,
            None => {
                eprintln!("podcast: {id} is not in the list we know, asking the catalogue");
                match podcast::episode_in_feed(feed, id) {
                    Some(e) => e,
                    None => {
                        eprintln!("podcast: {id} not found there either: {}", podcast::last_error());
                        clear_if(id);
                        continue;
                    }
                }
            }
        };

        podcastcache::wait_idle();
        // The request may have changed while waiting for a turn.
        if lock(&FETCH).want_id != id {
            continue;
        }

        let ok = fetch_episode(&episode).is_some();
        if !ok {
            eprintln!("podcast: {id} does not download: {}", podcastcache::last_error());
        }
        let superseded = {
            let mut f = lock(&FETCH);
            if f.want_id == id {
                f.want_id = 0;
            }
            f.want_id != 0 && f.want_id != id
        };
        if ok && !superseded {
            gui::post(resume_if_waiting);
        }
    }
}

/// Once a second, on the GUI thread: protects from pruning the episodes the
/// queue still has ahead, and clears the waiting flag when the queue has moved
/// on to something that is not a podcast.
pub(super) fn queue_watch() {
    // A library queue holds no cache files, and walking it would be a
    // database read per entry, once a second, for nothing. The bookkeeping
    // below still runs: a download in flight keeps the radio awake either way.
    let library_queue = playlist::is_library_backed();
    if library_queue {
        podcastcache::set_protected(&[]);
        WAITING.store(false, Ordering::Relaxed);
    }
    let count = playlist::count();
    let current = playlist::current_index();
    if !library_queue {
        let protected: Vec<String> = current
            .map(|c| (c..count).filter_map(playlist::path_at).take(podcastcache::PROTECTED_MAX).collect())
            .unwrap_or_default();
        podcastcache::set_protected(&protected);
    }

    if WAITING.load(Ordering::Relaxed) {
        let still = current.and_then(playlist::path_at).is_some_and(|p| podcastcache::owns(&p));
        if !still {
            WAITING.store(false, Ordering::Relaxed);
        }
    }

    // Nothing further is asked of the network while the Wi-Fi transfer is on:
    // the episode would land on a card a server outside this process is
    // writing. The queued files stay protected above either way.
    let downloading = {
        let mut f = lock(&FETCH);
        if wifitransfer::enabled() {
            WAITING.store(false, Ordering::Relaxed);
            f.want_id = 0;
        }
        f.want_id != 0
    };
    podcastcache::set_network_wanted(downloading || WAITING.load(Ordering::Relaxed));
}

// ---------------------------------------------------------------------------
// the feed addresses and episode counts of followed podcasts
//
// Asked of the catalogue once per run, in the background, the first time the
// page opens with a network: one request per podcast missing either. The
// player's star follows with neither, and a list kept before they were has
// none at all.
// ---------------------------------------------------------------------------

pub(super) fn backfill_start(ids: Vec<i64>, finished: fn()) {
    if ids.is_empty() {
        return;
    }
    let _ = std::thread::Builder::new().name("podcast urls".into()).spawn(move || {
        thread::be_background(Some("podcast urls"));
        let mut any = false;
        for id in ids {
            let Some(mut feed) = podcast::feed(id) else { continue };
            if feed.url.is_empty() && feed.episode_count <= 0 {
                continue;
            }
            feed.id = id;
            any |= gui::post(move || podcastsubs::update(&feed));
        }
        if any {
            gui::post(finished);
        }
    });
}
