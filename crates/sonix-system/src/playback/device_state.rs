//! `device_state.c`: what is playing and everything that starts, advances
//! or restores it. The now-playing snapshot, the queue mirrored on the card,
//! "remember track", album and folder chaining, records in random order,
//! scrubbing with a held key.

use super::{audiobook, playhistory, playlist};
use crate::audio::player::{self as audio, Status};
use crate::core::config;
use crate::library::library::{self as lib, collate, Filter, Index, IndexSpec, List, Order};
use crate::library::metadata::{self, Metadata};
use crate::streaming::{podcast, podcastcache, podcaststate, qobuzcache, radio, tidalcache};
use std::sync::{Mutex, MutexGuard};
use std::time::Instant;

const REMEMBER_PERIOD_MS: u32 = 10_000;

/// The running position's write: every 10 s, every few minutes while dark in
/// the power-saving mode (pause, track changes and power-off still write at
/// once).
fn remember_period_ms() -> u32 {
    if crate::device::saver::dark() {
        crate::device::saver::DARK_REMEMBER_MS
    } else {
        REMEMBER_PERIOD_MS
    }
}
const REMEMBER_MOVE_SECS: f64 = 1.0;
const REMEMBER_RESTORE_GRACE_MS: u32 = 8000;
const PREPARE_CB_MAX: usize = 4;
const RANDOM_ALBUM_HISTORY: usize = 16;
const RANDOM_ALBUM_TRIES: usize = 8;
const READAHEAD_LEAD_SECS: f64 = 20.0;
const READAHEAD_SETTLE_SECS: f64 = 3.0;

/// The now-playing snapshot. A live stream (radio) has no file, no
/// position and no length; its station is the title and what is on air
/// the artist.
#[derive(Clone, Debug, Default)]
pub struct State {
    pub status: Status,
    pub current_file: String,
    pub progress_current_secs: f64,
    pub progress_total_secs: f64,
    pub stream_sample_rate: i32,
    pub stream_channels: i32,
    pub metadata: Metadata,
    pub live: bool,
    pub live_cover: String,
    pub battery_percent: String,
    pub battery_charging: bool,
    pub volume: i64,
}

/// Decides whether a "remember track" sample is worth writing: a pure
/// function of this state, so a test can walk a session through it.
#[derive(Clone, Debug)]
pub struct Remember {
    file: String,
    status: Status,
    pos: f64,
    saved_ms: u32,
    have: bool,
    /// What the boot restore asked for; None when nothing is pending.
    restore_pos: Option<f64>,
    restore_ms: u32,
}

impl Default for Remember {
    fn default() -> Self {
        Remember { file: String::new(), status: Status::Stopped, pos: -1.0, saved_ms: 0, have: false, restore_pos: None, restore_ms: 0 }
    }
}

impl Remember {
    /// Updates itself when it says yes.
    pub fn should_write(&mut self, file: &str, status: Status, pos: f64, now: u32) -> bool {
        // Hold everything until the engine reports the restored position, or
        // the grace runs out.
        if let Some(r) = self.restore_pos {
            let arrived = pos >= r - REMEMBER_MOVE_SECS;
            let waited = now.wrapping_sub(self.restore_ms) > REMEMBER_RESTORE_GRACE_MS;
            if !arrived && !waited {
                return false;
            }
            self.restore_pos = None;
        }
        let same = self.have && self.file == file;
        let moved = (pos - self.pos).abs();
        let changed = !same || status != self.status;
        // A position that moved while not playing is a seek.
        let drifted = same && self.pos >= 0.0 && status != Status::Playing && moved >= REMEMBER_MOVE_SECS;
        let due = status == Status::Playing && now.wrapping_sub(self.saved_ms) >= remember_period_ms();
        if !changed && !drifted && !due {
            return false;
        }
        self.file = file.to_string();
        self.status = status;
        self.pos = pos;
        self.saved_ms = now;
        self.have = true;
        true
    }
}

#[derive(Default)]
struct Random {
    on: bool,
    filter: Option<Filter>,
    value: String,
    /// The records played, the one playing last.
    history: Vec<String>,
}

#[derive(Default)]
struct Ds {
    metadata: Metadata,
    metadata_file: String,
    remember: Remember,
    saved_queue_revision: u32,
    queue_ever_saved: bool,
    prepare_cbs: Vec<fn(&str) -> bool>,
    interrupted: Option<(String, f64)>,
    started_file: String,
    history_same_listen: bool,
    random: Random,
    readahead_asked: String,
    rng: u64,
}

static DS: Mutex<Option<Ds>> = Mutex::new(None);

struct Guard(MutexGuard<'static, Option<Ds>>);

impl std::ops::Deref for Guard {
    type Target = Ds;
    fn deref(&self) -> &Ds {
        self.0.as_ref().unwrap()
    }
}

impl std::ops::DerefMut for Guard {
    fn deref_mut(&mut self) -> &mut Ds {
        self.0.as_mut().unwrap()
    }
}

/// Never held across a call out of this file.
fn ds() -> Guard {
    let mut g = DS.lock().unwrap_or_else(|e| e.into_inner());
    if g.is_none() {
        *g = Some(Ds::default());
    }
    Guard(g)
}

fn now_ms() -> u32 {
    static START: std::sync::OnceLock<Instant> = std::sync::OnceLock::new();
    START.get_or_init(Instant::now).elapsed().as_millis() as u32
}

fn loaded_file() -> String {
    ds().metadata_file.clone()
}

fn split_folder(path: &str) -> (&str, &str) {
    match path.rfind('/') {
        Some(s) => (&path[..s], &path[s + 1..]),
        None => (path, path),
    }
}

#[cfg(target_os = "linux")]
fn dlna_owns(path: &str) -> bool {
    crate::remote::dlna::owns_path(path)
}
#[cfg(not(target_os = "linux"))]
fn dlna_owns(_: &str) -> bool {
    false
}

// ---------------------------------------------------------------------------
// the snapshot
// ---------------------------------------------------------------------------

/// A fresh snapshot of everything the interface shows.
pub fn get() -> State {
    let mut out = State::default();
    if radio::is_active() {
        // Connecting counts as playing: the button that stops it says so.
        let now = radio::get_now();
        out.live = true;
        out.status = if now.playing || now.connecting { Status::Playing } else { Status::Stopped };
        out.stream_sample_rate = now.sample_rate;
        out.stream_channels = now.channels;
        out.live_cover = now.cover_path.clone();
        out.metadata.title = now.station.clone();
        out.metadata.artist = if !now.error.is_empty() {
            now.error.clone()
        } else if !now.title.is_empty() {
            now.title.clone()
        } else if now.connecting {
            crate::core::lang::tr("connecting")
        } else {
            String::new()
        };
        out.metadata.has_tags = true;
    } else {
        out.status = audio::status();
        out.current_file = audio::current_file();
        (out.progress_current_secs, out.progress_total_secs) = audio::progress();
        if out.progress_total_secs > 0.0 {
            if let Some(s) = scrub_active() {
                out.progress_current_secs = s;
            }
        }
        let si = audio::stream_info();
        out.stream_sample_rate = si.sample_rate as i32;
        out.stream_channels = si.channels as i32;
        let d = ds();
        // A radio stopped local playback: the loaded track is still known.
        if out.current_file.is_empty() && !d.metadata_file.is_empty() {
            out.current_file = d.metadata_file.clone();
        }
        out.metadata = d.metadata.clone();
    }
    out.battery_percent = battery_percent();
    out.battery_charging = battery_charging();
    out.volume = crate::audio::alsa_controls::volume_percent() as i64;
    out
}

#[cfg(target_os = "linux")]
fn battery_percent() -> String {
    crate::device::system::read_battery_percent()
}
#[cfg(target_os = "linux")]
fn battery_charging() -> bool {
    crate::device::system::read_battery_charging()
}
#[cfg(not(target_os = "linux"))]
fn battery_percent() -> String {
    "!!".into()
}
#[cfg(not(target_os = "linux"))]
fn battery_charging() -> bool {
    false
}

/// The tags of the loaded track and the file they were read from.
pub fn loaded_metadata() -> (Metadata, String) {
    let d = ds();
    (d.metadata.clone(), d.metadata_file.clone())
}

// ---------------------------------------------------------------------------
// remember track
// ---------------------------------------------------------------------------

fn remember_enabled() -> bool {
    config::main().get_int("player", "remember_track", 0) != 0
}

/// A live stream has no position; a streaming cache file is gone next boot.
fn remember_worth_saving(s: &State) -> bool {
    !s.live && !s.current_file.is_empty() && !qobuzcache::owns(&s.current_file) && !tidalcache::owns(&s.current_file)
}

/// Told what the boot restore asked for.
pub fn remember_restored(path: &str, position: f64) {
    let t = now_ms();
    ds().remember = Remember { file: path.into(), status: Status::Paused, pos: position, saved_ms: t, have: true, restore_pos: Some(position), restore_ms: t };
}

/// From the player's poll; cheap when there is nothing to write.
pub fn remember_note() {
    if !remember_enabled() {
        return;
    }
    let s = get();
    if !remember_worth_saving(&s) {
        return;
    }
    let write = ds().remember.should_write(&s.current_file, s.status, s.progress_current_secs, now_ms());
    if write {
        lib::state::playback_state_save(&s.current_file, s.progress_current_secs);
    }
}

/// A book's (and an episode's) place written through on the way out.
fn flush_book_position(s: &State) {
    podcaststate::flush();
    if s.live || !audiobook::is_playing() || s.progress_current_secs <= 1.0 {
        return;
    }
    audiobook::note_position(s.progress_current_secs, s.progress_total_secs, true);
}

/// On the way out: the power menu and the automatic shutdown.
pub fn remember_flush() {
    let s = get();
    flush_book_position(&s);
    if !remember_enabled() || !remember_worth_saving(&s) {
        return;
    }
    {
        let mut d = ds();
        if d.remember.restore_pos.is_some_and(|r| s.progress_current_secs < r - REMEMBER_MOVE_SECS) {
            return;
        }
        d.remember = Remember { file: s.current_file.clone(), status: s.status, pos: s.progress_current_secs, saved_ms: now_ms(), have: true, restore_pos: None, restore_ms: 0 };
    }
    lib::state::playback_state_save(&s.current_file, s.progress_current_secs);
}

// ---------------------------------------------------------------------------
// the queue on the card
// ---------------------------------------------------------------------------

/// A library queue as its query, the position as stored, plus what was
/// added since with the slot each sits at.
fn queue_save_query_form(spec: &IndexSpec) {
    let extra = playlist::appended();
    let slots = playlist::appended_slots();
    let pairs: Vec<(String, i32)> = extra.into_iter().zip(slots).collect();
    lib::state::queue_save_query(Some(spec), playlist::current_entry() as i32, &pairs);
}

fn queue_persist() {
    let count = playlist::count();
    let Some(current) = playlist::current_index() else { return };
    if count == 0 {
        return;
    }
    let revision = playlist::revision();
    let (ever, saved) = {
        let d = ds();
        (d.queue_ever_saved, d.saved_queue_revision)
    };
    if ever && revision == saved {
        // Only the position moved.
        match playlist::library_spec() {
            Some(spec) => queue_save_query_form(&spec),
            None => lib::state::queue_save_index(current as i32),
        }
        return;
    }
    if let Some(spec) = playlist::library_spec() {
        queue_save_query_form(&spec);
        let mut d = ds();
        d.saved_queue_revision = revision;
        d.queue_ever_saved = true;
        return;
    }
    let mut list = Vec::with_capacity(count);
    for i in 0..count {
        let Some(p) = playlist::path_at(i) else { continue };
        // A streaming queue is not saved: its files will not be there.
        if qobuzcache::owns(&p) || tidalcache::owns(&p) {
            return;
        }
        list.push(p);
    }
    if !list.is_empty() {
        lib::state::queue_save(&list, current as i32, playlist::is_custom());
        let mut d = ds();
        d.saved_queue_revision = revision;
        d.queue_ever_saved = true;
    }
}

/// Something other than a track change moved the queue ("add to queue").
pub fn queue_changed() {
    queue_persist();
}

/// A callback that may say "not yet" for a file still downloading; all are
/// asked, the first no takes charge.
pub fn add_prepare_cb(cb: fn(&str) -> bool) {
    let mut d = ds();
    if d.prepare_cbs.len() < PREPARE_CB_MAX && !d.prepare_cbs.iter().any(|&c| c as usize == cb as usize) {
        d.prepare_cbs.push(cb);
    }
}

/// Before the storage under playback goes away: the next play carries on
/// from here.
pub fn note_storage_gone() {
    ds().interrupted = None;
    let s = get();
    flush_book_position(&s);
    if s.live || s.current_file.is_empty() || s.progress_current_secs <= 1.0 {
        return;
    }
    ds().interrupted = Some((s.current_file, s.progress_current_secs));
}

/// A book at the audiobook speed, an episode at the podcast speed, the
/// rest at 1.0.
fn apply_track_speed(file: &str) {
    audio::set_speed(if audiobook::is_playing() {
        audiobook::speed()
    } else if podcastcache::is_episode(file) {
        podcast::speed()
    } else {
        1.0
    });
}

/// A track started again where it already is has not been left.
fn history_leave_for(next: &str, position: f64) {
    let same = {
        let mut d = ds();
        let same = next == d.metadata_file && (position > 0.0 || d.history_same_listen);
        d.history_same_listen = false;
        same
    };
    if !same {
        playhistory::left();
    }
}

fn note_started(restored: bool) {
    let (file, title, artist) = {
        let mut d = ds();
        d.started_file = d.metadata_file.clone();
        (d.metadata_file.clone(), d.metadata.title.clone(), metadata::shown_artist(&d.metadata).to_string())
    };
    let kept_out = audiobook::is_playing() || podcastcache::is_episode(&file) || dlna_owns(&file);
    playhistory::started(&file, &title, &artist, kept_out, restored);
}

/// Where an episode starts when nobody said: where it was left.
fn podcast_resume(path: &str) -> Option<f64> {
    if !podcastcache::is_episode(path) || ds().started_file == path || crate::decode::growfile::is_growing(path) {
        return None;
    }
    let at = podcaststate::resume_point(path);
    if at > 0.0 {
        crate::log_err!("podcast: '{path}' picks up at {at:.0} s");
        Some(at)
    } else {
        None
    }
}

fn replaygain_tags(m: &Metadata) -> crate::audio::replaygain::Tags {
    crate::audio::replaygain::Tags {
        track: m.has_track_gain.then_some((m.track_gain_db as f64, m.track_peak as f64)),
        album: m.has_album_gain.then_some((m.album_gain_db as f64, m.album_peak as f64)),
    }
}

/// Reads the tags of `path` as the loaded track, and dresses the player
/// for it (book or not, replay gain, speed).
fn load_track(path: &str) {
    let m = metadata::read(path);
    {
        let mut d = ds();
        d.metadata_file = path.to_string();
        d.metadata = m.clone();
    }
    audiobook::track_changed(path);
    crate::audio::replaygain::load(Some(&replaygain_tags(&m)));
    apply_track_speed(path);
}

/// Starts `path` at `position` (below zero: the beginning) without touching
/// the queue.
fn load_and_play_at(path: &str, mut position: f64) {
    scrub_cancel();
    history_leave_for(path, position);
    // A file and a stream cannot both have the output.
    radio::clear();
    load_track(path);
    let cbs = ds().prepare_cbs.clone();
    for cb in cbs {
        if !cb(path) {
            queue_persist();
            return;
        }
    }
    if position <= 0.0 {
        position = podcast_resume(path).unwrap_or(-1.0);
    }
    if position > 0.0 {
        audio::play_at(path, position);
    } else {
        audio::play(path);
    }
    note_started(false);
    ds().interrupted = None;
    queue_persist();
}

fn load_and_play(path: &str) {
    load_and_play_at(path, -1.0);
}

/// Up paused at its beginning; the queue as it is.
fn load_paused(path: &str) {
    scrub_cancel();
    history_leave_for(path, -1.0);
    radio::clear();
    load_track(path);
    audio::play_paused(path, 0.0);
    note_started(false);
    audiobook::suppress_rewind_once();
    ds().interrupted = None;
    queue_persist();
}

/// Boot restore of "remember track": the folder queue, paused at `position`.
pub fn restore_file(path: &str, position: f64) {
    scrub_cancel();
    let (folder, name) = split_folder(path);
    playlist::load_folder(folder, Some(name));
    load_track(path);
    audio::play_paused(path, position);
    note_started(true);
    remember_restored(path, position);
    queue_persist();
}

fn restore_queue_album() {
    if let Some(album) = lib::state::queue_load_album() {
        playlist::set_album(&album);
        crate::log_err!("queue: the restored queue is the record \"{}\"", collate::album_title(&album));
    }
    playlist::note_album_restored();
}

fn restored_queue_loaded(position: f64) {
    let Some(path) = playlist::current_path() else { return };
    load_track(&path);
    {
        let mut d = ds();
        d.saved_queue_revision = playlist::revision();
        d.queue_ever_saved = true;
    }
    restore_queue_album();
    audio::play_paused(&path, position);
    note_started(true);
    remember_restored(&path, position);
}

/// Boot restore of a queue that was a library list; `extra` (path, slot)
/// sorted by slot, -1 for one saved before slots were.
pub fn restore_index(ix: Index, start: usize, extra: &[(String, i32)], path: &str, mut position: f64) {
    scrub_cancel();
    if !playlist::load_index(ix, start) {
        restore_file(path, position);
        return;
    }
    for (p, slot) in extra.iter().filter(|(p, _)| !p.is_empty()) {
        if *slot < 0 {
            playlist::insert_next(p);
        } else {
            playlist::insert_at(p, *slot as usize);
        }
    }
    // Not found: the saved offset is about another track.
    if !path.is_empty() && !playlist::locate(path) {
        position = 0.0;
    }
    if playlist::current_path().is_none() {
        restore_file(path, position);
        return;
    }
    restored_queue_loaded(position);
}

/// Boot restore with the list saved beside the track.
pub fn restore_list(list: &[String], start: usize, custom: bool, path: &str, position: f64) {
    scrub_cancel();
    if list.is_empty() {
        restore_file(path, position);
        return;
    }
    playlist::load_paths(list, start);
    // A folder queue before the reboot stays one.
    playlist::set_custom(custom);
    if !path.is_empty() {
        playlist::locate(path);
    }
    if playlist::current_path().is_none() {
        restore_file(path, position);
        return;
    }
    restored_queue_loaded(position);
}

/// An audiobook picked up where it was left; its folder is the queue.
pub fn play_file_at(path: &str, position: f64) {
    scrub_cancel();
    let (folder, name) = split_folder(path);
    playlist::load_folder(folder, Some(name));
    history_leave_for(path, position);
    radio::clear();
    load_track(path);
    audio::play_at(path, position);
    note_started(false);
    queue_persist();
}

/// A file from the browser: its folder becomes the queue.
pub fn play_file(path: &str) {
    let (folder, name) = split_folder(path);
    playlist::load_folder(folder, Some(name));
    load_and_play(path);
}

/// A library list as the queue (the handle is taken over).
pub fn play_index(ix: Index, start: usize) -> bool {
    if !playlist::load_index(ix, start) {
        return false;
    }
    let Some(path) = playlist::current_path() else { return false };
    load_and_play(&path);
    true
}

pub fn play_list(list: &[String], start: usize) {
    if list.is_empty() {
        return;
    }
    playlist::load_paths(list, start);
    if let Some(p) = playlist::current_path() {
        load_and_play(&p);
    }
}

pub fn play_list_ordered(list: &[String], start: usize) {
    play_list_ordered_at(list, start, -1.0);
}

/// A queue whose order is its content, starting `position` in.
pub fn play_list_ordered_at(list: &[String], start: usize, position: f64) {
    if list.is_empty() {
        return;
    }
    playlist::load_paths_ordered(list, start);
    // Chosen from a list: an episode picks up where it was left.
    ds().started_file.clear();
    if let Some(p) = playlist::current_path() {
        load_and_play_at(&p, position);
    }
}

/// The queue page's tap.
pub fn play_queue_index(index: usize) -> bool {
    if !playlist::set_current(index) {
        return false;
    }
    ds().started_file.clear();
    let Some(p) = playlist::current_path() else { return false };
    load_and_play(&p);
    true
}

// ---------------------------------------------------------------------------
// album and folder chaining
// ---------------------------------------------------------------------------

fn cfg_flag(key: &str) -> bool {
    config::main().get_int("player", key, 0) != 0
}

fn set_cfg_flag(key: &str, on: bool) {
    let mut c = config::main();
    c.set("player", key, if on { "1" } else { "0" });
    c.save();
}

pub fn album_chaining() -> bool {
    cfg_flag("album_chaining")
}
pub fn set_album_chaining(on: bool) {
    set_cfg_flag("album_chaining", on)
}
pub fn folder_chaining() -> bool {
    cfg_flag("folder_chaining")
}
pub fn set_folder_chaining(on: bool) {
    set_cfg_flag("folder_chaining", on)
}

/// The record `wanted` (an album value), on its first track going forward
/// and its last going back.
fn start_album(wanted: &str, forward: bool) -> bool {
    let mut tracks = Vec::new();
    lib::for_each_ordered(List::Tracks, Filter::Album, Some(wanted), Order::Default, |r| {
        if let Some(p) = r.path.as_ref().filter(|p| !p.is_empty()) {
            tracks.push(p.clone());
        }
        true
    });
    if tracks.is_empty() {
        return false;
    }
    let n = tracks.len();
    play_list(&tracks, if forward { 0 } else { n - 1 });
    playlist::set_album(wanted);
    crate::log_err!("album: {} \"{}\" ({n} tracks)", if forward { "on to" } else { "back to" }, collate::album_title(wanted));
    true
}

fn rand(d: &mut Ds) -> u64 {
    if d.rng == 0 {
        d.rng = std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH).map_or(1, |t| t.as_nanos() as u64) | 1;
    }
    let mut x = d.rng;
    x ^= x << 13;
    x ^= x >> 7;
    x ^= x << 17;
    d.rng = x;
    x
}

fn random_recent(r: &Random, album: &str, how_far: usize) -> bool {
    r.history.iter().rev().take(how_far).any(|h| collate::album_same(h, album))
}

fn random_push(album: &str) {
    let mut d = ds();
    if d.random.history.len() == RANDOM_ALBUM_HISTORY {
        d.random.history.remove(0);
    }
    d.random.history.push(album.to_string());
}

/// A record of the list at random: never `avoid`, nor (when the list is
/// long enough) one of the last few played.
fn random_pick(avoid: &str) -> Option<String> {
    let (filter, value) = {
        let d = ds();
        (d.random.filter.unwrap_or(Filter::None), d.random.value.clone())
    };
    let ix = Index::open(List::Albums, filter, (!value.is_empty()).then_some(value.as_str()), Order::Default, false)?;
    let count = ix.count();
    if count == 0 {
        return None;
    }
    let keep_out = (count / 2).min(RANDOM_ALBUM_HISTORY);
    let at = |i: usize| ix.window(i, 1).pop().map(|r| r.name).unwrap_or_default();
    let avoided = |n: &str| !avoid.is_empty() && collate::album_same(n, avoid);
    for _ in 0..RANDOM_ALBUM_TRIES {
        let i = {
            let mut d = ds();
            (rand(&mut d) % count as u64) as usize
        };
        let name = at(i);
        if name.is_empty() {
            continue;
        }
        let recent = random_recent(&ds().random, &name, keep_out);
        if count == 1 || (!avoided(&name) && !recent) {
            return Some(name);
        }
    }
    if count > 1 {
        return (0..count).map(at).find(|n| !n.is_empty() && !avoided(n));
    }
    None
}

/// One record of an album list at random; "albums back to back" then
/// follows it with another of the same list.
pub fn play_random_album(filter: Filter, value: Option<&str>) -> bool {
    {
        let mut d = ds();
        d.random = Random { on: false, filter: Some(filter), value: value.unwrap_or("").to_string(), history: Vec::new() };
    }
    let Some(album) = random_pick(&playlist::album()) else { return false };
    if !start_album(&album, true) {
        return false;
    }
    random_push(&album);
    ds().random.on = true;
    true
}

/// Another at random going forward, the one before going back; false when
/// the queue is not one of those records.
fn random_beside(current: &str, forward: bool) -> bool {
    {
        let mut d = ds();
        let last_ok = d.random.history.last().is_some_and(|h| collate::album_same(h, current));
        if !d.random.on || !last_ok {
            d.random.on = false;
            return false;
        }
    }
    let back = {
        let mut d = ds();
        if !forward && d.random.history.len() >= 2 {
            d.random.history.pop();
            d.random.history.last().cloned()
        } else {
            None
        }
    };
    if let Some(b) = back {
        return start_album(&b, false);
    }
    let Some(album) = random_pick(current) else { return false };
    if !start_album(&album, forward) {
        return false;
    }
    if !forward {
        ds().random.history.clear();
    }
    random_push(&album);
    true
}

/// The record either side of `album` by name, wrapping round.
fn play_album_beside(album: &str, forward: bool) -> bool {
    let (mut first, mut last) = (String::new(), String::new());
    let (mut prev, mut next) = (None, None);
    let mut seen = false;
    lib::for_each(List::Albums, Filter::None, None, |r| {
        let name = &r.name;
        if first.is_empty() {
            first = name.clone();
        }
        if seen && next.is_none() {
            next = Some(name.clone());
        } else if !seen && collate::album_same(name, album) && !last.is_empty() {
            prev = Some(last.clone());
        }
        if collate::album_same(name, album) {
            seen = true;
        }
        last = name.clone();
        true
    });
    let wanted = if forward {
        next.or_else(|| (!first.is_empty() && !collate::album_same(&first, album)).then_some(first))
    } else {
        prev.or_else(|| (!last.is_empty() && !collate::album_same(&last, album)).then_some(last))
    };
    wanted.filter(|w| !w.is_empty()).is_some_and(|w| start_album(&w, forward))
}

/// The folder either side of the one the queue was built from.
fn play_folder_beside(file: &str, forward: bool) -> bool {
    let root = playlist::card_root();
    if root.is_empty() || file.is_empty() {
        return false;
    }
    let Some(s) = file.rfind('/') else { return false };
    let folder = &file[..s];
    let wanted = if forward { playlist::next_folder(&root, folder) } else { playlist::prev_folder(&root, folder) };
    let Some(wanted) = wanted else { return false };
    playlist::load_folder(&wanted, None);
    if !forward && playlist::count() > 0 {
        playlist::set_current(playlist::count() - 1);
    }
    let Some(p) = playlist::current_path() else { return false };
    load_and_play(&p);
    crate::log_err!("folder: {} \"{wanted}\"", if forward { "on to" } else { "back to" });
    true
}

/// The record beside this one if records chain, else the folder beside it.
fn chain_beside(forward: bool) -> bool {
    let album = playlist::album();
    if !album.is_empty() && album_chaining() && (random_beside(&album, forward) || play_album_beside(&album, forward)) {
        return true;
    }
    folder_chaining() && !playlist::is_custom() && play_folder_beside(&loaded_file(), forward)
}

/// Re-anchors the queue on the track actually loaded.
fn resync_to_current() {
    let file = loaded_file();
    if file.is_empty() || playlist::current_path().as_deref() == Some(file.as_str()) {
        return;
    }
    // A custom queue is never replaced by the folder of what plays.
    if playlist::is_custom() {
        playlist::locate(&file);
        return;
    }
    let (folder, name) = split_folder(&file);
    playlist::load_folder(folder, Some(name));
}

/// The track ended on its own: the next one by the mode, a record or folder
/// beyond when chaining, None to stop.
pub fn advance_auto() -> Option<String> {
    if radio::is_active() {
        return None;
    }
    // A book ends where it ends; a folder book goes on into its next file.
    if audiobook::is_playing() {
        if !audiobook::has_next_part() {
            return None;
        }
        let next = playlist::advance_auto()?;
        if audiobook::stop_at_chapter_end() {
            load_paused(&next);
        } else {
            load_and_play(&next);
        }
        return Some(next);
    }
    resync_to_current();
    // Asked before advancing: repeat modes wrap or reshuffle, so the
    // queue does not end for them (and chaining must not steal them).
    let mode = playlist::mode();
    let repeats = matches!(mode, playlist::Mode::RepeatOne | playlist::Mode::RepeatAll | playlist::Mode::ShuffleRepeat);
    if playlist::at_end() && !repeats && chain_beside(true) {
        return playlist::current_path().or_else(|| Some(String::new()));
    }
    let Some(path) = playlist::advance_auto() else {
        playhistory::left();
        return None;
    };
    load_and_play(&path);
    Some(path)
}

/// In the last seconds of a track, with gapless on, the next one is read
/// off the card ahead of time.
pub fn read_ahead(position: f64, total: f64) {
    if !audio::gapless() || radio::is_active() || total <= 0.0 || position < READAHEAD_SETTLE_SECS || total - position > READAHEAD_LEAD_SECS {
        return;
    }
    if audiobook::is_playing() && !audiobook::has_next_part() {
        return;
    }
    if playlist::at_end() && playlist::mode() != playlist::Mode::RepeatOne {
        return;
    }
    let Some(next) = playlist::peek_auto() else { return };
    {
        let mut d = ds();
        if next == d.metadata_file || next == d.readahead_asked {
            return;
        }
        d.readahead_asked = next.clone();
    }
    crate::audio::readahead::file(&next);
}

pub fn next() -> Option<String> {
    resync_to_current();
    if playlist::at_end() && chain_beside(true) {
        return playlist::current_path().or_else(|| Some(String::new()));
    }
    let path = playlist::next()?;
    load_and_play(&path);
    Some(path)
}

pub fn prev() -> Option<String> {
    resync_to_current();
    if playlist::current_index().unwrap_or(0) == 0 && chain_beside(false) {
        return playlist::current_path().or_else(|| Some(String::new()));
    }
    let path = playlist::prev()?;
    load_and_play(&path);
    Some(path)
}

pub fn take_completion() -> bool {
    audio::take_completion()
}

/// Play/pause, answering the intended state at once. A live stream stops
/// rather than pauses; a stopped track starts again (or carries on where
/// the card was pulled).
pub fn toggle_play_pause() -> Status {
    if radio::is_active() {
        if radio::is_connecting() {
            return Status::Playing;
        }
        if radio::is_playing() {
            radio::stop();
            return Status::Stopped;
        }
        radio::resume();
        return Status::Playing;
    }
    match audio::status() {
        Status::Playing => {
            audio::pause();
            Status::Paused
        }
        Status::Paused => {
            // Rewind after pause, on a book.
            if audiobook::is_playing() && audiobook::rewind_enabled() && !audiobook::take_rewind_suppression() {
                let (current, _) = audio::progress();
                audio::seek((current - audiobook::rewind_seconds() as f64).max(0.0));
            }
            playhistory::resumed();
            audio::resume();
            Status::Playing
        }
        _ => {
            let (file, interrupted) = {
                let d = ds();
                (d.metadata_file.clone(), d.interrupted.clone())
            };
            if file.is_empty() {
                return Status::Stopped;
            }
            let resume = interrupted.filter(|(f, p)| *p > 0.0 && *f == file).map_or(-1.0, |(_, p)| p);
            load_and_play_at(&file, resume);
            Status::Playing
        }
    }
}

// ---------------------------------------------------------------------------
// scrubbing: a held key moves a number, and one seek happens on release
// ---------------------------------------------------------------------------

struct Scrub {
    active: bool,
    target: f64,
    file: String,
}

static SCRUB: Mutex<Scrub> = Mutex::new(Scrub { active: false, target: 0.0, file: String::new() });

fn scrub() -> MutexGuard<'static, Scrub> {
    SCRUB.lock().unwrap_or_else(|e| e.into_inner())
}

fn scrub_cancel() {
    scrub().active = false;
}

/// The position an open scrub has run to.
pub fn scrub_active() -> Option<f64> {
    let s = scrub();
    s.active.then_some(s.target)
}

pub fn scrub_by(delta: f64) {
    let (current, total) = audio::progress();
    if total <= 0.0 {
        return;
    }
    let file = loaded_file();
    let mut s = scrub();
    if !s.active {
        s.active = true;
        s.target = current;
        s.file = file;
    }
    // A whisker short of the end, so the next track does not start.
    s.target = (s.target + delta).min(total - 1.0).max(0.0);
}

/// The one seek, on the track the position was counted on.
pub fn scrub_commit() {
    let (was, target, file) = {
        let mut s = scrub();
        let r = (s.active, s.target, s.file.clone());
        s.active = false;
        r
    };
    if was && file == loaded_file() {
        seek(target);
    }
}

pub fn seek(seconds: f64) {
    scrub_cancel();
    let file = loaded_file();
    if audio::status() == Status::Stopped && !file.is_empty() {
        ds().history_same_listen = true;
        load_and_play(&file);
    }
    audio::seek(seconds);
}

pub fn stop() {
    audio::stop();
}

pub fn set_volume(raw: i64) {
    crate::audio::alsa_controls::set_volume(raw);
}

pub fn change_volume(amount: i64) {
    crate::audio::alsa_controls::change_volume(amount);
}

pub fn volume_percent() -> i32 {
    crate::audio::alsa_controls::volume_percent()
}

pub fn change_volume_percent(delta: i32) {
    crate::audio::alsa_controls::change_volume_percent(delta);
}

pub fn refresh_battery() {
    #[cfg(target_os = "linux")]
    crate::device::system::sync_from_sysfs();
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn remember_rules() {
        let mut r = Remember::default();
        assert!(r.should_write("/a", Status::Playing, 1.0, 0));
        assert!(!r.should_write("/a", Status::Playing, 5.0, 5000));
        assert!(r.should_write("/a", Status::Playing, 11.0, 10_000));
        assert!(r.should_write("/a", Status::Paused, 11.0, 10_100));
        // A seek while paused is written.
        assert!(r.should_write("/a", Status::Paused, 40.0, 10_200));
        assert!(!r.should_write("/a", Status::Paused, 40.2, 10_300));
        // The restore latch holds a zero until the position arrives.
        r = Remember { file: "/b".into(), status: Status::Paused, pos: 90.0, saved_ms: 0, have: true, restore_pos: Some(90.0), restore_ms: 0 };
        assert!(!r.should_write("/b", Status::Paused, 0.0, 100));
        assert!(!r.should_write("/b", Status::Paused, 89.5, 200));
        assert!(r.restore_pos.is_none());
        r.restore_pos = Some(90.0);
        assert!(r.should_write("/b", Status::Paused, 0.0, 9000));
    }

    #[test]
    fn scrub_clamps() {
        {
            let mut s = scrub();
            s.active = true;
            s.target = 5.0;
        }
        assert_eq!(scrub_active(), Some(5.0));
        scrub_cancel();
        assert_eq!(scrub_active(), None);
    }
}
