//! `playlist.c`: the playback queue.
//!
//! A queue is a list of paths (a folder, a playlist, a streaming album) or a
//! library list held as its [`Index`] handle, four bytes a track, with the
//! paths read back as needed; what "add to queue" puts on a library queue
//! is held as paths after the handle's rows.
//!
//! Playback order is a layer of its own: `order` is a permutation of the
//! entries and `pos` walks it. Shuffle deals it up front, so the queue page
//! shows what will really play.

use crate::core::config;
use crate::library::folderorder;
use crate::library::library::{state, Index, IndexSpec};
use std::sync::{Mutex, MutexGuard};

#[derive(Clone, Copy, Debug, PartialEq, Eq, Default)]
#[repr(i32)]
pub enum Mode {
    #[default]
    Normal = 0,
    RepeatAll,
    RepeatOne,
    /// Random order within the queue, once through.
    Shuffle,
    /// A new deal each round. Last so the saved numbers do not move.
    ShuffleRepeat,
    /// Play the current track, then stop.
    StopAfterTrack,
}

impl Mode {
    pub fn from_i32(v: i32) -> Mode {
        match v {
            1 => Mode::RepeatAll,
            2 => Mode::RepeatOne,
            3 => Mode::Shuffle,
            4 => Mode::ShuffleRepeat,
            5 => Mode::StopAfterTrack,
            _ => Mode::Normal,
        }
    }
}

const PATH_CACHE_SLOTS: usize = 8;
const CUE_CLAIM_MAX: usize = 8;
/// How far either side of playback a library queue looks for a track.
const LOCATE_RADIUS: usize = 512;
const FOLDER_WALK_MAX: usize = 4096;

#[derive(Default)]
struct Queue {
    /// Every entry of a path queue; on a library queue, what was added after.
    paths: Vec<String>,
    source: Option<Index>,
    ix_count: usize,
    entry_count: usize,
    cache: [(usize, u32, Option<String>); PATH_CACHE_SLOTS],
    cache_clock: u32,
    order: Vec<usize>,
    pos: usize,
    custom: bool,
    /// Podcast episodes: an order that is the content; no shuffle, no repeat.
    ordered: bool,
    mode: Mode,
    revision: u32,
    chain: Option<(usize, usize)>,
    album: String,
    persisted_album: String,
    card_root: String,
    rng: u64,
}

static Q: Mutex<Option<Queue>> = Mutex::new(None);

struct Guard(MutexGuard<'static, Option<Queue>>);

impl std::ops::Deref for Guard {
    type Target = Queue;
    fn deref(&self) -> &Queue {
        self.0.as_ref().unwrap()
    }
}

impl std::ops::DerefMut for Guard {
    fn deref_mut(&mut self) -> &mut Queue {
        self.0.as_mut().unwrap()
    }
}

fn q() -> Guard {
    let mut g = Q.lock().unwrap_or_else(|e| e.into_inner());
    if g.is_none() {
        *g = Some(Queue::default());
    }
    Guard(g)
}

/// What a desktop leaves on a card: "._" resource forks and the rest.
pub fn is_junk_name(name: &str) -> bool {
    if name.is_empty() || name.starts_with("._") {
        return true;
    }
    const JUNK: &[&str] = &[".DS_Store", "__MACOSX", ".Spotlight-V100", ".Trashes", ".fseventsd", "$RECYCLE.BIN", "System Volume Information"];
    JUNK.iter().any(|j| j.eq_ignore_ascii_case(name))
}

/// By extension, the queue's own rule.
pub fn is_playable_file(name: &str) -> bool {
    const EXTS: [&str; 17] = [".wav", ".mp3", ".flac", ".ogg", ".m4b", ".m4a", ".alac", ".aac", ".dsf", ".dff", ".aif", ".aiff", ".aifc", ".caf", ".opus", ".wv", ".ape"];
    let base = name.rsplit('/').next().unwrap_or(name);
    !is_junk_name(base) && EXTS.iter().any(|e| crate::core::utils::has_extension(name, e))
}

fn cmp_ci(a: &str, b: &str) -> std::cmp::Ordering {
    a.bytes().map(|c| c.to_ascii_lowercase()).cmp(b.bytes().map(|c| c.to_ascii_lowercase()))
}

impl Queue {
    fn appended(&self) -> usize {
        self.entry_count.saturating_sub(self.ix_count)
    }

    fn shuffling(&self) -> bool {
        matches!(self.mode, Mode::Shuffle | Mode::ShuffleRepeat) && !self.ordered
    }

    fn rand(&mut self) -> u64 {
        if self.rng == 0 {
            let t = std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH).map_or(1, |d| d.as_nanos() as u64);
            self.rng = t | 1;
        }
        let mut x = self.rng;
        x ^= x << 13;
        x ^= x >> 7;
        x ^= x << 17;
        self.rng = x;
        x
    }

    fn cache_clear(&mut self) {
        for c in &mut self.cache {
            c.2 = None;
        }
    }

    /// One entry's path in storage order.
    fn entry_path(&mut self, entry: usize) -> Option<String> {
        if entry >= self.entry_count {
            return None;
        }
        if entry >= self.ix_count {
            return self.paths.get(entry - self.ix_count).cloned();
        }
        let mut oldest = 0;
        for i in 0..PATH_CACHE_SLOTS {
            if self.cache[i].2.is_some() && self.cache[i].0 == entry {
                self.cache_clock += 1;
                self.cache[i].1 = self.cache_clock;
                return self.cache[i].2.clone();
            }
            if self.cache[i].2.is_none() {
                oldest = i;
            } else if self.cache[oldest].2.is_some() && self.cache[i].1 < self.cache[oldest].1 {
                oldest = i;
            }
        }
        let path = self.source.as_ref()?.window(entry, 1).pop()?.path.filter(|p| !p.is_empty())?;
        self.cache_clock += 1;
        self.cache[oldest] = (entry, self.cache_clock, Some(path.clone()));
        Some(path)
    }

    fn persist_album(&mut self) {
        if self.persisted_album != self.album {
            self.persisted_album = self.album.clone();
            state::queue_save_album(Some(&self.album));
        }
    }

    fn clear(&mut self) {
        self.paths.clear();
        self.order.clear();
        self.source = None;
        self.ix_count = 0;
        self.cache_clear();
        self.entry_count = 0;
        self.pos = 0;
        self.custom = false;
        self.ordered = false;
        self.chain = None;
        self.album.clear();
        self.persist_album();
        self.revision = self.revision.wrapping_add(1);
    }

    fn push(&mut self, path: &str) {
        self.paths.push(path.to_string());
        self.entry_count += 1;
    }

    fn order_identity(&mut self, start: usize) {
        self.order = (0..self.entry_count).collect();
        self.pos = if start < self.entry_count { start } else { 0 };
        self.revision = self.revision.wrapping_add(1);
    }

    fn deal(&mut self) {
        self.order = (0..self.entry_count).collect();
        for i in (1..self.entry_count).rev() {
            let j = (self.rand() % (i as u64 + 1)) as usize;
            self.order.swap(i, j);
        }
    }

    /// Dealt over the whole queue, the entry started from at the front.
    fn shuffle_from(&mut self, current: usize) {
        if self.entry_count == 0 {
            return;
        }
        self.deal();
        if let Some(i) = self.order.iter().position(|&e| e == current) {
            self.order.swap(0, i);
        }
        self.pos = 0;
        self.revision = self.revision.wrapping_add(1);
    }

    /// A fresh deal for the round starting.
    fn shuffle_round(&mut self) {
        if self.entry_count == 0 {
            return;
        }
        self.deal();
        self.pos = 0;
        self.revision = self.revision.wrapping_add(1);
    }

    /// Only what is ahead is dealt; the history stays.
    fn shuffle_upcoming(&mut self) {
        if self.order.is_empty() || self.entry_count < 3 || self.pos + 2 >= self.entry_count {
            return;
        }
        for i in (self.pos + 2..self.entry_count).rev() {
            let span = (i - self.pos) as u64;
            let j = self.pos + 1 + (self.rand() % span) as usize;
            self.order.swap(i, j);
        }
        self.revision = self.revision.wrapping_add(1);
    }

    /// A library queue built on row ids goes stale when the table under it
    /// is rewritten: the query runs again and playback keeps its place by
    /// path.
    fn refresh_stale_source(&mut self) {
        let Some(spec) = self.source.as_ref().filter(|s| s.stale()).map(|s| s.spec.clone()) else { return };
        let playing = if self.order.is_empty() { None } else { self.entry_path(self.order[self.pos]) };
        let fresh = Index::open_matching(spec.kind, spec.filter, Some(&spec.value), spec.order, spec.desc, &spec.query).map(|(f, _)| f).filter(|f| f.count() > 0);
        let Some(fresh) = fresh else {
            // Better an empty queue than one that answers with other tracks.
            self.clear();
            return;
        };
        let mut start = playing.as_deref().and_then(|p| fresh.find_path(p));
        if start.is_none() && playing.is_none() && !self.order.is_empty() && self.order[self.pos] < fresh.count() {
            start = Some(self.order[self.pos]);
        }
        let appended = self.appended();
        self.ix_count = fresh.count();
        self.source = Some(fresh);
        self.entry_count = self.ix_count + appended;
        self.cache_clear();
        let s = start.unwrap_or(0);
        self.order_identity(s);
        if self.shuffling() {
            self.shuffle_from(s);
        }
        self.revision = self.revision.wrapping_add(1);
    }

    fn path_at(&mut self, index: usize) -> Option<String> {
        self.refresh_stale_source();
        if index >= self.entry_count || self.order.is_empty() {
            return None;
        }
        let e = self.order[index];
        self.entry_path(e)
    }

    fn current_path(&mut self) -> Option<String> {
        let p = self.pos;
        self.path_at(p)
    }

    /// The queue as paths in playing order, without the entries `gone`
    /// marks (by storage index), playback on the track it was on.
    fn rebuild_as_paths(&mut self, gone: &[bool]) -> bool {
        let total = self.entry_count;
        let mut stored: Vec<String> = Vec::with_capacity(total);
        if self.ix_count > 0 {
            let rows = self.source.as_ref().map(|s| s.window(0, self.ix_count)).unwrap_or_default();
            if rows.len() != self.ix_count {
                return false;
            }
            stored.extend(rows.into_iter().map(|r| r.path.unwrap_or_default()));
        }
        stored.extend(self.paths.iter().cloned());
        let old_order = self.order.clone();
        let old_pos = self.pos;
        let was_ordered = self.ordered;
        let album = self.album.clone();
        self.clear();
        let mut kept_at = vec![usize::MAX; total];
        let mut kept = 0;
        for (i, p) in stored.iter().enumerate() {
            if gone[i] || p.is_empty() {
                continue; // a row of the library gone meanwhile comes back blank
            }
            self.push(p);
            kept_at[i] = kept;
            kept += 1;
        }
        self.custom = true;
        self.ordered = was_ordered;
        self.order_identity(0);
        let mut at = 0;
        for (i, &entry) in old_order.iter().enumerate() {
            if gone[entry] || kept_at[entry] == usize::MAX {
                continue;
            }
            if i == old_pos {
                self.pos = at;
            }
            self.order[at] = kept_at[entry];
            at += 1;
        }
        self.revision = self.revision.wrapping_add(1);
        self.album = album;
        self.persist_album();
        true
    }

    fn insert_at_order(&mut self, path: &str, at: usize) -> usize {
        self.push(path);
        let entry = self.entry_count - 1;
        let at = at.min(self.entry_count - 1);
        self.order.insert(at, entry);
        at
    }
}

// ---------------------------------------------------------------------------
// loading
// ---------------------------------------------------------------------------

/// A folder's cue sheets as tracks, and the file names they claim.
fn folder_cues(q: &mut Queue, folder: &str) -> Vec<String> {
    let mut claimed = Vec::new();
    let Ok(rd) = std::fs::read_dir(folder) else { return claimed };
    for e in rd.flatten() {
        let name = e.file_name().to_string_lossy().into_owned();
        if name.starts_with('.') || !crate::library::cue::is_sheet(&name) {
            continue;
        }
        let sheet_path = format!("{folder}/{name}");
        let Some(sheet) = crate::library::cue::parse(&sheet_path).filter(|s| !s.split) else { continue };
        for t in &sheet.tracks {
            q.push(&crate::library::cue::virtual_path(&sheet_path, t.number));
        }
        if claimed.len() < CUE_CLAIM_MAX {
            claimed.push(sheet.audio_path.rsplit('/').next().unwrap_or(&sheet.audio_path).to_string());
        }
    }
    claimed
}

/// The browser's order: record places, a sheet's tracks in record order,
/// then names. No file is opened (this can run on the interface thread).
fn sort_folder(q: &mut Queue, folder: &str) {
    if q.paths.len() < 2 {
        return;
    }
    let names: Vec<String> = q.paths.iter().map(|p| p.rsplit('/').next().unwrap_or(p).to_string()).collect();
    let places = folderorder::places(folder, &names, false);
    let mut placed: Vec<(String, folderorder::Place)> = std::mem::take(&mut q.paths).into_iter().zip(places).collect();
    placed.sort_by(|a, b| folderorder::cmp(&a.1, &b.1).then_with(|| crate::library::cue::order_tracks(&a.0, &b.0).unwrap_or_else(|| cmp_ci(&a.0, &b.0))));
    q.paths = placed.into_iter().map(|p| p.0).collect();
}

/// Every playable file in `folder`, in the browser's order, `selected` (a
/// bare name) current. A folder queue: it may be rebuilt from the disk.
pub fn load_folder(folder: &str, selected: Option<&str>) {
    let mut q = q();
    q.clear();
    let claimed = folder_cues(&mut q, folder);
    let Ok(rd) = std::fs::read_dir(folder) else { return };
    for e in rd {
        let Ok(e) = e else {
            crate::log_err!("playlist: readdir stopped after {} entries in '{folder}'", q.entry_count);
            break;
        };
        let name = e.file_name().to_string_lossy().into_owned();
        if !is_playable_file(&name) || claimed.iter().any(|c| *c == name) {
            continue;
        }
        q.push(&format!("{folder}/{name}"));
    }
    sort_folder(&mut q, folder);
    let start = selected.and_then(|s| q.paths.iter().position(|p| p.rsplit('/').next() == Some(s))).unwrap_or(0);
    q.order_identity(start);
    if q.shuffling() {
        q.shuffle_from(start);
    }
}

/// A custom queue from full paths: never replaced behind the user's back.
pub fn load_paths(list: &[String], start: usize) {
    let mut q = q();
    load_paths_locked(&mut q, list, start);
}

fn load_paths_locked(q: &mut Queue, list: &[String], start: usize) {
    q.clear();
    for p in list.iter().filter(|p| !p.is_empty()) {
        q.push(p);
    }
    q.custom = true;
    let s = if start < q.entry_count { start } else { 0 };
    q.order_identity(s);
    if q.shuffling() {
        q.shuffle_from(s);
    }
}

/// A queue whose order is its meaning (podcast episodes).
pub fn load_paths_ordered(list: &[String], start: usize) {
    let mut q = q();
    load_paths_locked(&mut q, list, start);
    q.ordered = true;
    let s = if start < q.entry_count { start } else { 0 };
    q.order_identity(s);
}

/// A library list as the queue; the handle is taken over.
pub fn load_index(ix: Index, start: usize) -> bool {
    let count = ix.count();
    if count == 0 {
        return false;
    }
    let mut q = q();
    q.clear();
    q.source = Some(ix);
    q.ix_count = count;
    q.entry_count = count;
    q.custom = true;
    let s = if start < count { start } else { 0 };
    q.order_identity(s);
    if q.shuffling() {
        q.shuffle_from(s);
    }
    q.revision = q.revision.wrapping_add(1);
    true
}

/// "Add to queue" right after the track playing; several in a row keep the
/// order they were chosen in until playback moves on.
pub fn insert_next(path: &str) -> bool {
    if path.is_empty() {
        return false;
    }
    let mut q = q();
    if q.entry_count == 0 || q.order.is_empty() {
        q.push(path);
        q.custom = true;
        q.order_identity(0);
        q.chain = None;
        return true;
    }
    let pos = q.pos;
    let slot = match q.chain {
        Some((from, slot)) if from == pos && slot > pos && slot < q.entry_count => slot + 1,
        _ => pos + 1,
    };
    let at = q.insert_at_order(path, slot);
    q.chain = Some((pos, at));
    q.custom = true;
    q.revision = q.revision.wrapping_add(1);
    true
}

/// At a slot of the caller's choosing (a saved queue put back): playback
/// stays on its track, and the chain breaks.
pub fn insert_at(path: &str, slot: usize) -> bool {
    if path.is_empty() {
        return false;
    }
    let mut q = q();
    if q.entry_count == 0 || q.order.is_empty() {
        q.push(path);
        q.custom = true;
        q.order_identity(0);
        q.chain = None;
        return true;
    }
    let at = q.insert_at_order(path, slot);
    if at <= q.pos {
        q.pos += 1;
    }
    q.chain = None;
    q.custom = true;
    q.revision = q.revision.wrapping_add(1);
    true
}

pub fn enqueue_at_end() -> bool {
    config::main().get_int("player", "queue_add_end", 0) != 0
}

pub fn set_enqueue_at_end(at_end: bool) {
    let mut c = config::main();
    c.set("player", "queue_add_end", if at_end { "1" } else { "0" });
    c.save();
}

/// "Add to queue" where the setting puts it.
pub fn enqueue(path: &str) -> bool {
    if enqueue_at_end() {
        insert_at(path, usize::MAX)
    } else {
        insert_next(path)
    }
}

/// Positions (playing order) out; the one playing stays.
pub fn remove(indices: &[usize]) -> bool {
    let mut q = q();
    if q.order.is_empty() || q.entry_count == 0 {
        return false;
    }
    q.refresh_stale_source();
    let mut gone = vec![false; q.entry_count];
    let mut removed = 0;
    for &at in indices {
        if at >= q.entry_count || at == q.pos || gone[q.order[at]] {
            continue;
        }
        gone[q.order[at]] = true;
        removed += 1;
    }
    removed > 0 && q.rebuild_as_paths(&gone)
}

/// Moves a position; playback stays on its track. False when the list
/// under the queue changed meanwhile.
pub fn move_entry(from: usize, to: usize) -> bool {
    let mut q = q();
    if q.order.is_empty() || from >= q.entry_count || to >= q.entry_count || from == to {
        return false;
    }
    let seen = q.revision;
    q.refresh_stale_source();
    if q.revision != seen {
        return false;
    }
    if q.ix_count > 0 {
        let before = q.entry_count;
        let none = vec![false; before];
        if !q.rebuild_as_paths(&none) || q.entry_count != before {
            return false;
        }
    }
    let entry = q.order.remove(from);
    q.order.insert(to, entry);
    let pos = q.pos;
    q.pos = if pos == from {
        to
    } else if from < pos && to >= pos {
        pos - 1
    } else if from > pos && to <= pos {
        pos + 1
    } else {
        pos
    };
    q.chain = None;
    q.custom = true;
    q.revision = q.revision.wrapping_add(1);
    true
}

pub fn is_custom() -> bool {
    q().custom
}

pub fn set_custom(custom: bool) {
    q().custom = custom;
}

pub fn revision() -> u32 {
    q().revision
}

pub fn at_end() -> bool {
    let q = q();
    q.entry_count == 0 || q.pos + 1 >= q.entry_count
}

pub fn set_album(album: &str) {
    let mut q = q();
    q.album = album.to_string();
    q.persist_album();
}

pub fn album() -> String {
    q().album.clone()
}

/// The label came off the card: not a change to write down again.
pub fn note_album_restored() {
    let mut q = q();
    q.persisted_album = q.album.clone();
}

pub fn is_library_backed() -> bool {
    q().source.is_some()
}

/// The query behind a library queue.
pub fn library_spec() -> Option<IndexSpec> {
    q().source.as_ref().map(|s| s.spec.clone())
}

/// Where playback is, as a storage index.
pub fn current_entry() -> usize {
    let q = q();
    if q.order.is_empty() {
        0
    } else {
        q.order[q.pos]
    }
}

pub fn appended() -> Vec<String> {
    let q = q();
    let n = q.appended();
    q.paths[..n.min(q.paths.len())].to_vec()
}

/// Where each appended entry sits in the playing order, in one walk.
pub fn appended_slots() -> Vec<i32> {
    let q = q();
    let mut slots = vec![-1; q.appended()];
    for (s, &entry) in q.order.iter().enumerate() {
        if entry >= q.ix_count && entry - q.ix_count < slots.len() {
            slots[entry - q.ix_count] = s as i32;
        }
    }
    slots
}

/// Points playback at `path` if the queue holds it; on a library queue only
/// near where playback is.
pub fn locate(path: &str) -> bool {
    let mut q = q();
    if path.is_empty() || q.order.is_empty() {
        return false;
    }
    if q.source.is_none() {
        if let Some(i) = (0..q.entry_count).find(|&i| q.paths.get(q.order[i]).is_some_and(|p| p == path)) {
            q.pos = i;
            return true;
        }
        return false;
    }
    for step in 0..=LOCATE_RADIUS {
        let mut cands = Vec::with_capacity(2);
        if q.pos + step < q.entry_count {
            cands.push(q.pos + step);
        }
        if step > 0 && q.pos >= step {
            cands.push(q.pos - step);
        }
        if cands.is_empty() {
            break;
        }
        for c in cands {
            let e = q.order[c];
            if q.entry_path(e).as_deref() == Some(path) {
                q.pos = c;
                return true;
            }
        }
    }
    false
}

pub fn clear() {
    q().clear();
}

pub fn count() -> usize {
    q().entry_count
}

pub fn current_index() -> Option<usize> {
    let q = q();
    (q.entry_count > 0).then_some(q.pos)
}

pub fn path_at(index: usize) -> Option<String> {
    q().path_at(index)
}

pub fn set_current(index: usize) -> bool {
    let mut q = q();
    if index >= q.entry_count {
        return false;
    }
    q.pos = index;
    true
}

pub fn current_path() -> Option<String> {
    q().current_path()
}

/// A track finished: the next one by the mode, None to stop.
pub fn advance_auto() -> Option<String> {
    let mut q = q();
    if q.entry_count == 0 {
        return None;
    }
    if q.ordered {
        if q.pos + 1 >= q.entry_count {
            return None;
        }
        q.pos += 1;
        return q.current_path();
    }
    match q.mode {
        Mode::RepeatOne => {}
        Mode::RepeatAll => q.pos = (q.pos + 1) % q.entry_count,
        Mode::ShuffleRepeat => {
            if q.pos + 1 >= q.entry_count {
                q.shuffle_round();
            } else {
                q.pos += 1;
            }
        }
        Mode::StopAfterTrack => {
            return None;
        }
        Mode::Shuffle | Mode::Normal => {
            if q.pos + 1 >= q.entry_count {
                return None;
            }
            q.pos += 1;
        }
    }
    q.current_path()
}

/// What advance_auto would move to, without moving.
pub fn peek_auto() -> Option<String> {
    let mut q = q();
    if q.entry_count == 0 {
        return None;
    }
    let next = if q.ordered {
        if q.pos + 1 >= q.entry_count {
            return None;
        }
        q.pos + 1
    } else {
        match q.mode {
            Mode::RepeatOne => q.pos,
            Mode::RepeatAll => (q.pos + 1) % q.entry_count,
            Mode::StopAfterTrack => return None,
            _ => {
                if q.pos + 1 >= q.entry_count {
                    return None;
                }
                q.pos + 1
            }
        }
    };
    q.path_at(next)
}

/// The next key: past the end of a deal, a new deal.
pub fn next() -> Option<String> {
    let mut q = q();
    if q.entry_count == 0 {
        return None;
    }
    if q.shuffling() && q.pos + 1 >= q.entry_count {
        q.shuffle_round();
    } else {
        q.pos = (q.pos + 1) % q.entry_count;
    }
    q.current_path()
}

pub fn prev() -> Option<String> {
    let mut q = q();
    if q.entry_count == 0 {
        return None;
    }
    q.pos = (q.pos + q.entry_count - 1) % q.entry_count;
    q.current_path()
}

fn apply_mode_change(q: &mut Queue, old: Mode) {
    if q.entry_count == 0 || q.mode == old || q.ordered {
        return;
    }
    let shuffling = matches!(q.mode, Mode::Shuffle | Mode::ShuffleRepeat);
    let was = matches!(old, Mode::Shuffle | Mode::ShuffleRepeat);
    if shuffling && !was {
        q.shuffle_upcoming();
    } else if was && !shuffling {
        let current = if q.order.is_empty() { 0 } else { q.order[q.pos] };
        q.order_identity(current);
    }
}

fn mode_save(mode: Mode) {
    let mut c = config::main();
    c.set("player", "playback_mode", &(mode as i32).to_string());
    c.save();
}

pub fn set_mode(mode: Mode) {
    let mut q = q();
    let old = q.mode;
    q.mode = mode;
    apply_mode_change(&mut q, old);
    drop(q);
    mode_save(mode);
}

pub fn mode() -> Mode {
    q().mode
}

/// Normal, repeat all, repeat one, shuffle, shuffle repeat, round again.
pub fn cycle_mode() -> Mode {
    let mut q = q();
    let old = q.mode;
    q.mode = match old {
        Mode::Normal => Mode::RepeatAll,
        Mode::RepeatAll => Mode::RepeatOne,
        Mode::RepeatOne => Mode::Shuffle,
        Mode::Shuffle => Mode::ShuffleRepeat,
        Mode::ShuffleRepeat => Mode::StopAfterTrack,
        Mode::StopAfterTrack => Mode::Normal,
    };
    apply_mode_change(&mut q, old);
    let m = q.mode;
    drop(q);
    mode_save(m);
    m
}

// ---------------------------------------------------------------------------
// walking the card, folder after folder ("play by folder")
//
// Depth first, a folder's own files AFTER its subfolders: an artist's
// albums, then the artist's loose singles, then the next artist. Found by
// reading the parent and descending one chain of first subfolders, so a
// card of ten thousand folders costs what one of ten does.
// ---------------------------------------------------------------------------

pub fn set_card_root(root: &str) {
    q().card_root = root.to_string();
}

pub fn card_root() -> String {
    q().card_root.clone()
}

/// The subfolders of `dir` by name, junk left out.
fn subdirs_of(dir: &str, max: usize) -> Vec<String> {
    let mut out = Vec::new();
    let Ok(rd) = std::fs::read_dir(dir) else { return out };
    for e in rd.flatten() {
        if out.len() >= max {
            break;
        }
        let name = e.file_name().to_string_lossy().into_owned();
        if name.starts_with('.') || is_junk_name(&name) {
            continue;
        }
        let full = format!("{dir}/{name}");
        if full.len() >= 768 || !std::fs::metadata(&full).is_ok_and(|m| m.is_dir()) {
            continue;
        }
        out.push(name);
    }
    out.sort_by(|a, b| cmp_ci(a, b));
    out
}

fn folder_has_tracks(dir: &str) -> bool {
    std::fs::read_dir(dir).is_ok_and(|rd| rd.flatten().any(|e| is_playable_file(&e.file_name().to_string_lossy())))
}

/// The deepest first subfolder: the walk's first stop inside `dir`.
fn descend_to_first(dir: &mut String) {
    for _ in 0..16 {
        let Some(first) = subdirs_of(dir, 64).into_iter().next() else { return };
        if dir.len() + 1 + first.len() >= 512 {
            return;
        }
        dir.push('/');
        dir.push_str(&first);
    }
}

fn split_parent(dir: &str) -> Option<(&str, &str)> {
    let s = dir.rfind('/').filter(|&s| s > 0)?;
    Some((&dir[..s], &dir[s + 1..]))
}

/// The stop after `dir`; None once `dir` is the root, the last stop.
fn walk_step(root: &str, dir: &str) -> Option<String> {
    if dir == root {
        return None;
    }
    let (parent, name) = split_parent(dir)?;
    let names = subdirs_of(parent, 256);
    match names.iter().position(|n| n == name) {
        Some(at) if at + 1 < names.len() => {
            let mut out = format!("{parent}/{}", names[at + 1]);
            if out.len() >= 512 {
                return None;
            }
            descend_to_first(&mut out);
            Some(out)
        }
        _ => (parent.len() < 512).then(|| parent.to_string()),
    }
}

/// The stop before `dir`: its last subfolder, else the previous sibling of
/// it or of the nearest ancestor that has one.
fn walk_step_back(root: &str, dir: &str) -> Option<String> {
    if let Some(last) = subdirs_of(dir, 256).pop() {
        let out = format!("{dir}/{last}");
        return (out.len() < 512).then_some(out);
    }
    let mut at = dir.to_string();
    for _ in 0..16 {
        if at == root {
            break;
        }
        let (parent, name) = split_parent(&at)?;
        let names = subdirs_of(parent, 256);
        if let Some(i) = names.iter().position(|n| n == name).filter(|&i| i > 0) {
            let out = format!("{parent}/{}", names[i - 1]);
            return (out.len() < 512).then_some(out);
        }
        at = parent.to_string();
    }
    None
}

fn under_root(root: &str, folder: &str) -> bool {
    !root.is_empty() && !folder.is_empty() && folder.strip_prefix(root).is_some_and(|r| r.is_empty() || r.starts_with('/'))
}

/// The folder after `folder` that holds a track, round to the first; None
/// when it is the only one, or not under `root`.
pub fn next_folder(root: &str, folder: &str) -> Option<String> {
    if !under_root(root, folder) {
        return None;
    }
    let mut at = folder.to_string();
    for _ in 0..FOLDER_WALK_MAX {
        let next = walk_step(root, &at).unwrap_or_else(|| {
            let mut first = root.to_string();
            descend_to_first(&mut first);
            first
        });
        if next == folder {
            return None;
        }
        if folder_has_tracks(&next) {
            return Some(next);
        }
        at = next;
    }
    crate::log_err!("playlist: {FOLDER_WALK_MAX} folders after '{folder}' and none of them holds a track");
    None
}

/// The other direction, round to the root (the last stop).
pub fn prev_folder(root: &str, folder: &str) -> Option<String> {
    if !under_root(root, folder) {
        return None;
    }
    let mut at = folder.to_string();
    for _ in 0..FOLDER_WALK_MAX {
        let prev = walk_step_back(root, &at).unwrap_or_else(|| root.to_string());
        if prev == folder {
            return None;
        }
        if folder_has_tracks(&prev) {
            return Some(prev);
        }
        at = prev;
    }
    crate::log_err!("playlist: {FOLDER_WALK_MAX} folders before '{folder}' and none of them holds a track");
    None
}

#[cfg(test)]
pub(crate) static TEST_LOCK: Mutex<()> = Mutex::new(());

#[cfg(test)]
mod tests {
    use super::*;

    fn lock() -> MutexGuard<'static, ()> {
        TEST_LOCK.lock().unwrap_or_else(|e| e.into_inner())
    }

    #[test]
    fn queue_modes_and_inserts() {
        let _g = lock();
        let list: Vec<String> = (0..5).map(|i| format!("/m/{i}.flac")).collect();
        { q().mode = Mode::Normal; }
        load_paths(&list, 2);
        assert_eq!(current_path().as_deref(), Some("/m/2.flac"));
        assert!(insert_next("/x/a.flac") && insert_next("/x/b.flac"));
        assert_eq!(path_at(3).as_deref(), Some("/x/a.flac"));
        assert_eq!(path_at(4).as_deref(), Some("/x/b.flac"));
        assert!(insert_at("/x/front.flac", 0));
        assert_eq!(current_path().as_deref(), Some("/m/2.flac"));
        assert_eq!(appended_slots().len(), 8);
        assert!(move_entry(0, 7));
        assert_eq!(path_at(7).as_deref(), Some("/x/front.flac"));
        assert_eq!(current_path().as_deref(), Some("/m/2.flac"));
        assert!(remove(&[0, current_index().unwrap()]));
        assert_eq!(count(), 7);
        assert!(locate("/m/4.flac"));
        assert_eq!(current_path().as_deref(), Some("/m/4.flac"));
        { q().mode = Mode::RepeatOne; }
        assert_eq!(peek_auto().as_deref(), Some("/m/4.flac"));
        { q().mode = Mode::Normal; }
        load_paths_ordered(&list, 4);
        assert_eq!(advance_auto(), None);
        assert_eq!(prev().as_deref(), Some("/m/3.flac"));
        // A shuffle deal is a permutation starting from the chosen entry.
        { q().mode = Mode::Shuffle; }
        load_paths(&list, 3);
        assert_eq!(current_path().as_deref(), Some("/m/3.flac"));
        let mut seen: Vec<String> = (0..5).filter_map(path_at).collect();
        seen.sort();
        assert_eq!(seen, list);
        { q().mode = Mode::Normal; }
        clear();
        assert_eq!(count(), 0);
        assert!(is_playable_file("/a/b.M4B") && !is_playable_file("/a/._b.flac") && !is_playable_file("x.mp4"));
    }

    #[test]
    fn folder_walk() {
        let _g = lock();
        let root = std::env::temp_dir().join(format!("sonix-walk-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&root);
        let r = root.to_string_lossy().into_owned();
        for d in ["Artist/Album 1", "Artist/Album 2", "Artist 2/Album A"] {
            std::fs::create_dir_all(format!("{r}/{d}")).unwrap();
        }
        for f in ["Artist/Album 1/1.flac", "Artist/Album 2/1.flac", "Artist/single.mp3", "Artist 2/Album A/1.flac", "Artist 2/Album A/2.flac"] {
            std::fs::write(format!("{r}/{f}"), b"x").unwrap();
        }
        assert_eq!(next_folder(&r, &format!("{r}/Artist/Album 1")), Some(format!("{r}/Artist/Album 2")));
        assert_eq!(next_folder(&r, &format!("{r}/Artist/Album 2")), Some(format!("{r}/Artist")));
        assert_eq!(next_folder(&r, &format!("{r}/Artist")), Some(format!("{r}/Artist 2/Album A")));
        assert_eq!(next_folder(&r, &format!("{r}/Artist 2/Album A")), Some(format!("{r}/Artist/Album 1")));
        assert_eq!(prev_folder(&r, &format!("{r}/Artist 2/Album A")), Some(format!("{r}/Artist")));
        assert_eq!(prev_folder(&r, &format!("{r}/Artist")), Some(format!("{r}/Artist/Album 2")));
        assert_eq!(next_folder(&r, "/elsewhere"), None);
        load_folder(&format!("{r}/Artist 2/Album A"), Some("2.flac"));
        assert_eq!(current_path(), Some(format!("{r}/Artist 2/Album A/2.flac")));
        assert!(!is_custom());
        clear();
        let _ = std::fs::remove_dir_all(&root);
    }
}
