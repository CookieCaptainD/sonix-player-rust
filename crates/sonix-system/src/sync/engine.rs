//! One sync run once the network is there: events up, the delta down and
//! applied (cursor stored only after a page is applied), removals, then the
//! files. Every step can stop anywhere and pick up next time.

use super::download::{self, DlError, Target};
use super::events::{EventKind, EventLog};
use super::model::{self, Change, Item, Kind, Op, PlaylistSet, Progress};
use super::platform::{Applied, Changed, Platform};
use super::store::{self, LocalFile, LocalProgress, LocalStat, Record, State};
use super::transport::{NetError, Transport};
use crate::streaming::podcastdl::safe_name;
use std::collections::{BTreeMap, BTreeSet};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, Ordering::Relaxed};
use std::sync::{Mutex, MutexGuard};

pub const PAGE_LIMIT: u32 = 200;
pub const EVENT_BATCH: usize = 100;
/// Positions noted while playing go up at most this often.
pub const PROGRESS_EVERY_MS: i64 = 60_000;

/// Everything shared between the sync thread and the player's hooks.
pub struct Core {
    pub dir: Option<store::Dir>,
    pub state: State,
    pub events: EventLog,
    pub progress: BTreeMap<String, LocalProgress>,
    /// path -> (item id, position in its file list).
    pub index: BTreeMap<String, (String, usize)>,
    /// item -> when its last progress event was queued (ms).
    pub last_progress_event: BTreeMap<String, i64>,
    pub last_started: Option<(String, i64)>,
    /// The proxy's playlists for offline use (playlists.json).
    pub playlists: PlaylistSet,
    /// Plays the player counted itself (stats.json).
    pub stats: BTreeMap<String, LocalStat>,
    /// The state changed without being written (files deleted one by one
    /// on the player): written when things are quiet.
    pub dirty: bool,
}

impl Core {
    pub fn new(dir: Option<store::Dir>, epoch: &str) -> Core {
        let (state, progress, events, playlists, stats) = match &dir {
            Some(d) => (d.load_state(), d.load_progress(), EventLog::open(Some(d.0.join(super::events::FILE)), epoch), d.load_playlists(), d.load_stats()),
            None => (State::default(), BTreeMap::new(), EventLog::open(None, epoch), PlaylistSet::default(), BTreeMap::new()),
        };
        let mut c = Core { dir, state, events, progress, index: BTreeMap::new(), last_progress_event: BTreeMap::new(), last_started: None, playlists, stats, dirty: false };
        c.rebuild_index();
        c
    }

    /// The playlists with their files on the card, smart ones evaluated again.
    pub fn resolved_playlists(&self, now_ms: i64) -> Vec<super::playlists::Resolved> {
        super::playlists::resolve(&self.playlists, &self.state, &self.progress, &self.stats, now_ms)
    }

    pub fn rebuild_index(&mut self) {
        self.index.clear();
        for r in self.state.items.values() {
            for (i, f) in r.files.iter().enumerate() {
                self.index.insert(f.path.clone(), (r.id.clone(), i));
            }
        }
    }

    pub fn save_state(&mut self) -> bool {
        let ok = self.dir.as_ref().is_none_or(|d| d.save_state(&self.state));
        self.dirty = !ok;
        ok
    }

    /// Writes what `dirty` holds back.
    pub fn flush(&mut self) {
        if self.dirty {
            self.save_state();
        }
    }

    pub fn save_progress(&self) {
        if let Some(d) = &self.dir {
            d.save_progress(&self.progress);
        }
    }

    pub fn lookup(&self, path: &str) -> Option<(&Record, usize)> {
        let (id, i) = self.index.get(path)?;
        Some((self.state.items.get(id)?, *i))
    }
}

/// Where synced files go on the card: everything below `<card>/Sync`, kept
/// apart from the user's own files, the only place the sync deletes from
/// (besides what an older version of it put elsewhere, see
/// [`State::legacy`]).
#[derive(Clone, Debug)]
pub struct Layout {
    pub root: PathBuf,
    /// `<card>/Sync`.
    pub sync: PathBuf,
}

/// Below the card's root.
pub const SYNC_FOLDER: &str = crate::library::library::scan::SYNC_FOLDER;
pub const MUSIC_DIR: &str = "Music";
pub const AUDIOBOOKS_DIR: &str = "Audiobooks";
pub const PODCASTS_DIR: &str = "Podcasts";

/// `[<provider_id>-<file_id>]`: `file_id` is the item id, with `-<index>`
/// for an item of several files.
pub fn file_tag(item: &Item, index: u32) -> String {
    let file_id = if item.files.len() > 1 { format!("{}-{index}", item.id) } else { item.id.clone() };
    let tag: String = if item.provider_id.is_empty() { file_id } else { format!("{}-{file_id}", item.provider_id) };
    // The tag goes into a file name as it is: nothing a card cannot hold.
    let tag: String = tag.chars().map(|c| if c.is_control() || "/\\:*?\"<>|".contains(c) { '_' } else { c }).collect();
    format!("[{tag}]")
}

/// The name on the card of file `f` of `item`: the proxy's `file_name` when
/// it sent one, else number and title; the tag always before the extension.
pub fn file_name(item: &Item, f: &model::RemoteFile) -> String {
    let tag = file_tag(item, f.index);
    let good_ext = |s: &str| {
        let s = s.trim_start_matches('.').to_ascii_lowercase();
        (!s.is_empty() && s.len() <= 5 && s.bytes().all(|b| b.is_ascii_alphanumeric())).then_some(s)
    };
    let suffix_ext = f.suffix.as_deref().and_then(good_ext);
    let (base, ext) = match f.file_name.as_deref().map(str::trim).filter(|s| !s.is_empty()) {
        Some(name) => {
            let name = name.rsplit(['/', '\\']).next().unwrap_or(name);
            let (stem, ext) = match name.rsplit_once('.') {
                Some((s, e)) if good_ext(e).is_some() => (s, good_ext(e)),
                _ => (name, None),
            };
            (stem.replace(&tag, "").trim().to_string(), ext.or(suffix_ext))
        }
        None => {
            let n = item.files.len();
            let num = match (item.kind, item.disc_no, item.track_no) {
                _ if n > 1 => format!("{:03} ", f.index + 1),
                (Kind::Track, Some(d), Some(t)) if d > 1 => format!("{d}-{t:02} "),
                (Kind::Track, _, Some(t)) => format!("{t:02} "),
                _ => String::new(),
            };
            (format!("{num}{}", item.title), suffix_ext)
        }
    };
    let base = safe_name(&base, &item.id);
    format!("{base} {tag}.{}", ext.unwrap_or_else(|| "mp3".into()))
}

impl Layout {
    pub fn new(root: &str) -> Layout {
        let root = PathBuf::from(root);
        Layout { sync: root.join(SYNC_FOLDER), root }
    }

    pub fn top(&self, kind: Kind) -> PathBuf {
        self.sync.join(match kind {
            Kind::Track => MUSIC_DIR,
            Kind::Audiobook => AUDIOBOOKS_DIR,
            Kind::PodcastEpisode => PODCASTS_DIR,
        })
    }

    /// Where each file of `item` goes: Sync/Music/<artist>/<album>/,
    /// Sync/Audiobooks/<author>/<title>/, Sync/Podcasts/<show>/. The tag
    /// in the name makes it unique: no "(2)", nothing of the user's is taken.
    pub fn paths(&self, item: &Item) -> Vec<PathBuf> {
        let dir = match item.kind {
            Kind::Track => {
                let artist = safe_name(item.album_artist.as_deref().or(item.artist.as_deref()).unwrap_or(""), "Unknown artist");
                let dir = self.top(Kind::Track).join(artist);
                match &item.album {
                    Some(album) => dir.join(safe_name(album, "Unknown album")),
                    None => dir,
                }
            }
            Kind::Audiobook => {
                let author = safe_name(item.author.as_deref().or(item.artist.as_deref()).unwrap_or(""), "Unknown author");
                self.top(Kind::Audiobook).join(author).join(safe_name(&item.title, &item.id))
            }
            Kind::PodcastEpisode => self.top(Kind::PodcastEpisode).join(safe_name(item.album.as_deref().unwrap_or(""), "Podcast")),
        };
        item.files.iter().map(|f| dir.join(file_name(item, f))).collect()
    }

    /// Where emptied folders stop being removed: the kind's folder below
    /// Sync, or for a file of the old layout the card's top folder it is in.
    pub fn prune_stop(&self, path: &Path) -> PathBuf {
        let Ok(rest) = path.strip_prefix(&self.root) else { return path.parent().unwrap_or(path).to_path_buf() };
        let mut parts = rest.components();
        let Some(first) = parts.next() else { return self.root.clone() };
        let top = self.root.join(first);
        if top == self.sync {
            if let Some(second) = parts.next() {
                return top.join(second);
            }
        }
        top
    }

    /// Which index a removed file concerns.
    pub fn changed_for_path(&self, path: &Path) -> Changed {
        let stop = self.prune_stop(path);
        let name = stop.file_name().map(|n| n.to_string_lossy().into_owned()).unwrap_or_default();
        let is = |a: &str| name.eq_ignore_ascii_case(a);
        if is(AUDIOBOOKS_DIR) {
            Layout::changed_for(Kind::Audiobook)
        } else if is(PODCASTS_DIR) || is(crate::streaming::podcastdl::FOLDER) {
            Layout::changed_for(Kind::PodcastEpisode)
        } else {
            Layout::changed_for(Kind::Track)
        }
    }

    fn changed_for(kind: Kind) -> Changed {
        Changed { music: kind == Kind::Track, audiobooks: kind == Kind::Audiobook, podcasts: kind == Kind::PodcastEpisode }
    }
}

#[derive(Clone, Debug)]
pub struct Settings {
    pub verify_hash: bool,
    /// The player's own cap; the proxy's is applied too.
    pub budget_bytes: Option<u64>,
    pub keep_free_bytes: u64,
    /// Below this, not charging: stop.
    pub critical_battery: i32,
    /// A provider's own sync button: only its files are fetched (removals
    /// of every provider still apply).
    pub only_provider: Option<String>,
}

impl Default for Settings {
    fn default() -> Self {
        Settings { verify_hash: true, budget_bytes: None, keep_free_bytes: 200 * 1024 * 1024, critical_battery: 15, only_provider: None }
    }
}

#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct Summary {
    pub added: u32,
    pub updated: u32,
    pub removed: u32,
    pub files: u32,
    pub bytes: u64,
    pub failed: u32,
    pub skipped_space: u32,
    pub deferred: u32,
    pub events_sent: u32,
    pub pending_files: u32,
    pub changed: Changed,
    /// New playlists from the proxy.
    pub playlists_changed: bool,
    /// Files of the old layout moved into the Sync folder.
    pub migrated: u32,
    /// What `POST /v1/sync` could not resolve (provider unreachable...).
    pub resolve_errors: u32,
    /// The provider is locked on the proxy until its owner signs in (409).
    pub provider_locked: bool,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum RunError {
    /// 401: the token was revoked; pairing again is needed.
    Unauthorized,
    Network,
    Cancelled,
    LowBattery,
    Server(i32),
    Protocol,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Phase {
    Events,
    Changes,
    Downloads,
}

pub struct Engine<'a> {
    pub tr: &'a dyn Transport,
    pub p: &'a dyn Platform,
    pub core: &'a Mutex<Core>,
    pub layout: &'a Layout,
    pub cfg: &'a Settings,
    pub cancel: &'a AtomicBool,
    pub report: &'a dyn Fn(Phase, u32, u32),
}

fn net(e: NetError) -> RunError {
    match e {
        NetError::Stopped => RunError::Cancelled,
        _ => RunError::Network,
    }
}

fn status_error(status: i32) -> RunError {
    if status == 401 {
        RunError::Unauthorized
    } else {
        RunError::Server(status)
    }
}

/// The proxy's position is taken over only when it is newer than what the
/// player itself last heard; a stale one never undoes "finished".
pub fn adopt_remote(local: Option<&LocalProgress>, remote: &Progress) -> bool {
    local.is_none_or(|l| remote.updated_at_ms > l.at_ms)
}

fn remove_quiet(path: &Path) {
    let _ = std::fs::remove_file(path);
    let part = download::part_path(path);
    let _ = std::fs::remove_file(&part);
    let mut etag = part.into_os_string();
    etag.push(".etag");
    let _ = std::fs::remove_file(etag);
}

/// Empty folders (or holding only a cover) go, up to the kind's top folder.
fn prune_dirs(from: &Path, stop: &Path) {
    let mut dir = from.to_path_buf();
    while dir.starts_with(stop) && dir != stop {
        let names: Vec<String> = match std::fs::read_dir(&dir) {
            Ok(rd) => rd.filter_map(|e| e.ok()).map(|e| e.file_name().to_string_lossy().into_owned()).collect(),
            Err(_) => return,
        };
        if names.iter().any(|n| !n.eq_ignore_ascii_case("cover.jpg")) {
            return;
        }
        for n in &names {
            let _ = std::fs::remove_file(dir.join(n));
        }
        if std::fs::remove_dir(&dir).is_err() {
            return;
        }
        let Some(up) = dir.parent() else { return };
        dir = up.to_path_buf();
    }
}

impl Engine<'_> {
    fn lock(&self) -> MutexGuard<'_, Core> {
        self.core.lock().unwrap_or_else(|e| e.into_inner())
    }

    fn check_stop(&self) -> Result<(), RunError> {
        if self.cancel.load(Relaxed) {
            return Err(RunError::Cancelled);
        }
        if self.battery_critical() {
            return Err(RunError::LowBattery);
        }
        Ok(())
    }

    fn battery_critical(&self) -> bool {
        !self.p.charging() && self.p.battery_percent().is_some_and(|b| b < self.cfg.critical_battery)
    }

    pub fn run(&self, sum: &mut Summary) -> Result<(), RunError> {
        self.lock().flush();
        self.upload_events(sum)?;
        let hint = self.request_sync(sum)?;
        let server_budget = self.server_budget()?;
        self.deferred_deletes(sum);
        let version = self.changes(sum)?.or(hint);
        self.playlists(version.as_deref(), sum)?;
        self.apply_progress();
        self.downloads(sum, server_budget)?;
        self.apply_progress();
        Ok(())
    }

    /// Batches until the queue is empty. A batch the proxy refuses as a
    /// whole (4xx) is halved until the one bad event is found; that one is
    /// dropped, so it cannot hold up the sync for good.
    pub fn upload_events(&self, sum: &mut Summary) -> Result<(), RunError> {
        let total = self.lock().events.len() as u32;
        let mut size = EVENT_BATCH;
        loop {
            self.check_stop()?;
            let batch = self.lock().events.batch(size).to_vec();
            if batch.is_empty() {
                return Ok(());
            }
            (self.report)(Phase::Events, sum.events_sent, total);
            let r = self.tr.post("/v1/events", &EventLog::body(&batch)).map_err(net)?;
            let refused = (400..500).contains(&r.status) && !matches!(r.status, 401 | 408 | 429);
            if refused && batch.len() > 1 {
                size = (batch.len() / 2).max(1);
                continue;
            }
            if refused {
                crate::log_err!("sync: the proxy refuses event {} ({}): dropped", batch[0].id, r.status);
                self.lock().events.ack(&[batch[0].id.clone()]);
                continue;
            }
            if !r.ok() {
                return Err(status_error(r.status));
            }
            let res = model::parse_ingest(&r.body).ok_or(RunError::Protocol)?;
            let n = self.lock().events.ack(&res.done);
            if n == 0 {
                return Err(RunError::Protocol); // no progress: do not loop
            }
            sum.events_sent += n as u32;
            size = (size * 2).min(EVENT_BATCH);
        }
    }

    /// `POST /v1/sync`: the proxy resolves the selection (all, or the one
    /// provider) now. Its playlists version, if it sent one. A proxy
    /// without the call (404), a locked provider (409) or a failure upstream
    /// does not end the run: the delta still brings what is there.
    pub fn request_sync(&self, sum: &mut Summary) -> Result<Option<String>, RunError> {
        self.check_stop()?;
        let body = super::remote::sync_body(self.cfg.only_provider.as_deref());
        let r = self.tr.post("/v1/sync", &body).map_err(net)?;
        match r.status {
            401 => Err(RunError::Unauthorized),
            409 => {
                crate::log_info!("sync: the provider is locked on the proxy");
                sum.provider_locked = true;
                Ok(None)
            }
            _ if r.ok() => {
                let reply = model::parse_sync_reply(&r.body).unwrap_or_default();
                for e in &reply.errors {
                    crate::log_info!("sync: the proxy could not resolve: {e}");
                }
                sum.resolve_errors += reply.errors.len() as u32;
                Ok(reply.playlists_version)
            }
            s => {
                crate::log_info!("sync: POST /v1/sync answered {s}");
                Ok(None)
            }
        }
    }

    fn server_budget(&self) -> Result<Option<u64>, RunError> {
        match self.tr.get("/v1/device", "") {
            Ok(r) if r.status == 401 => Err(RunError::Unauthorized),
            Ok(r) if r.ok() => Ok(model::parse_device_budget(&r.body).flatten()),
            Ok(_) => Ok(None),
            Err(e) => Err(net(e)),
        }
    }

    /// Removals put off while the file was playing.
    pub fn deferred_deletes(&self, sum: &mut Summary) {
        let playing = self.p.playing_file();
        let mut c = self.lock();
        let before = c.state.deferred_deletes.len();
        let mut keep = Vec::new();
        for path in std::mem::take(&mut c.state.deferred_deletes) {
            if playing.as_deref() == Some(path.as_str()) {
                keep.push(path);
                continue;
            }
            let p = Path::new(&path);
            remove_quiet(p);
            if let Some(d) = p.parent() {
                prune_dirs(d, &self.layout.prune_stop(p));
            }
            sum.changed.merge(self.layout.changed_for_path(p));
        }
        c.state.deferred_deletes = keep;
        if c.state.deferred_deletes.len() != before {
            c.save_state();
        }
    }

    /// `GET /v1/playlists` when the delta said they changed. A proxy without
    /// playlists (no version in the delta, or a 404) leaves them alone; a
    /// failure here is logged and tried again next time, not the run's end.
    pub fn playlists(&self, version: Option<&str>, sum: &mut Summary) -> Result<(), RunError> {
        let Some(version) = version else { return Ok(()) };
        if self.lock().playlists.version == version {
            return Ok(());
        }
        self.check_stop()?;
        let r = self.tr.get("/v1/playlists", "").map_err(net)?;
        if r.status == 401 {
            return Err(RunError::Unauthorized);
        }
        if !r.ok() {
            crate::log_info!("sync: /v1/playlists answered {}", r.status);
            return Ok(());
        }
        let Some(mut set) = model::parse_playlists(&r.body) else {
            crate::log_err!("sync: /v1/playlists unreadable");
            return Ok(());
        };
        // The version the delta named: a newer one in the reply comes round
        // again with the next delta.
        if set.version.is_empty() {
            set.version = version.to_string();
        }
        let mut c = self.lock();
        let saved = c.dir.as_ref().is_none_or(|d| d.save_playlists(&set));
        crate::log_info!("sync: {} playlists (version {})", set.playlists.len(), set.version);
        c.playlists = set;
        if !saved {
            c.playlists.version.clear(); // fetched again next time
        }
        sum.playlists_changed = true;
        Ok(())
    }

    /// The delta loop; a reset starts again from 0 and drops what the full
    /// list no longer has. The playlists' version the last page carried.
    ///
    /// A full list (reset, new address, or items but no cursor) keeps the
    /// stored cursor at 0 until its last page: stopped halfway, the next run
    /// reads it again from the start, so nothing the proxy dropped stays.
    pub fn changes(&self, sum: &mut Summary) -> Result<Option<String>, RunError> {
        let (mut since, mut reset) = {
            let c = self.lock();
            let full = c.state.reconcile || (c.state.cursor == 0 && !c.state.items.is_empty());
            (if full { 0 } else { c.state.cursor }, full)
        };
        if reset {
            crate::log_info!("sync: reading the full list from the proxy");
        }
        let mut seen: BTreeSet<String> = BTreeSet::new();
        let mut pages = 0u32;
        let mut version = None;
        let mut last_cursor;
        loop {
            self.check_stop()?;
            (self.report)(Phase::Changes, pages, 0);
            let r = self.tr.get(&format!("/v1/changes?since={since}&limit={PAGE_LIMIT}"), "").map_err(net)?;
            if !r.ok() {
                return Err(status_error(r.status));
            }
            let page = model::parse_changes(&r.body).ok_or(RunError::Protocol)?;
            if page.playlists_version.is_some() {
                version = page.playlists_version.clone();
            }
            if page.reset && !reset {
                crate::log_info!("sync: the proxy does not know cursor {since}: full reconcile");
                reset = true;
                if since != 0 {
                    since = 0;
                    continue;
                }
            }
            {
                let playing = self.p.playing_file();
                let mut c = self.lock();
                for ch in &page.changes {
                    if reset {
                        seen.insert(ch.item_id.clone());
                    }
                    self.apply_change(&mut c, ch, playing.as_deref(), sum);
                }
                if reset {
                    c.state.reconcile = true;
                    c.state.cursor = 0;
                } else {
                    c.state.cursor = page.cursor;
                }
                c.rebuild_index();
                c.save_state();
            }
            pages += 1;
            last_cursor = page.cursor;
            if !page.has_more || page.cursor == since {
                break;
            }
            since = page.cursor;
        }
        if reset {
            let playing = self.p.playing_file();
            let mut c = self.lock();
            let gone: Vec<String> = c.state.items.keys().filter(|id| !seen.contains(*id)).cloned().collect();
            for id in gone {
                self.remove_item(&mut c, &id, playing.as_deref(), sum);
            }
            c.state.cursor = last_cursor;
            c.state.reconcile = false;
            self.drop_legacy(&mut c, playing.as_deref(), sum);
            c.rebuild_index();
            c.save_state();
        }
        Ok(version)
    }

    fn apply_change(&self, c: &mut Core, ch: &Change, playing: Option<&str>, sum: &mut Summary) {
        match (&ch.op, &ch.item) {
            (Op::Remove, _) => self.remove_item(c, &ch.item_id, playing, sum),
            (_, Some(item)) => self.upsert(c, item, playing, sum),
            _ => {}
        }
    }

    fn delete_or_defer(&self, c: &mut Core, path: &str, kind: Kind, playing: Option<&str>, sum: &mut Summary) {
        if playing == Some(path) {
            crate::log_info!("sync: {path} is playing; removed later");
            if !c.state.deferred_deletes.iter().any(|p| p == path) {
                c.state.deferred_deletes.push(path.to_string());
            }
            sum.deferred += 1;
            return;
        }
        let p = Path::new(path);
        remove_quiet(p);
        if let Some(d) = p.parent() {
            prune_dirs(d, &self.layout.prune_stop(p));
        }
        sum.changed.merge(Layout::changed_for(kind));
    }

    /// The full list is through: what the old layout left and the proxy did
    /// not deliver again goes (an adopted file is only forgotten).
    fn drop_legacy(&self, c: &mut Core, playing: Option<&str>, sum: &mut Summary) {
        let legacy = std::mem::take(&mut c.state.legacy);
        if legacy.is_empty() {
            return;
        }
        let mut n = 0;
        for rec in legacy.into_values() {
            for f in rec.files.iter().filter(|f| !f.adopted) {
                self.delete_or_defer(c, &f.path, rec.kind, playing, sum);
                n += 1;
            }
            if !c.state.items.contains_key(&rec.id) {
                c.progress.remove(&rec.id);
                c.stats.remove(&rec.id);
            }
        }
        crate::log_info!("sync: {n} files of the old layout removed");
    }

    /// A file of the old layout with the bytes `f` wants is moved to `to`
    /// instead of being fetched again. True when it was.
    fn migrate_legacy(&self, c: &mut Core, item_id: &str, f: &model::RemoteFile, to: &Path, playing: Option<&str>) -> bool {
        let Some(rec) = c.state.legacy.get_mut(item_id) else { return false };
        let Some(pos) = rec.files.iter().position(|o| {
            o.index == f.index
                && o.done
                && !o.adopted
                && playing != Some(o.path.as_str())
                && matches!((o.size, f.size), (Some(a), Some(b)) if a == b)
                && !matches!((&o.sha256, &f.sha256), (Some(a), Some(b)) if a != b)
        }) else {
            return false;
        };
        let from = PathBuf::from(&rec.files[pos].path);
        if !std::fs::metadata(&from).is_ok_and(|m| m.is_file() && Some(m.len()) == f.size) {
            return false;
        }
        if let Some(d) = to.parent() {
            let _ = std::fs::create_dir_all(d);
        }
        if std::fs::rename(&from, to).is_err() {
            return false;
        }
        rec.files.remove(pos);
        if rec.files.is_empty() {
            c.state.legacy.remove(item_id);
        }
        if let Some(d) = from.parent() {
            // A cover the old layout fetched moves along when nothing else is left.
            let cover = d.join("cover.jpg");
            if let (true, Some(td)) = (cover.exists(), to.parent()) {
                if !td.join("cover.jpg").exists() && std::fs::read_dir(d).is_ok_and(|rd| rd.flatten().all(|e| e.file_name().eq_ignore_ascii_case("cover.jpg"))) {
                    let _ = std::fs::rename(&cover, td.join("cover.jpg"));
                }
            }
            prune_dirs(d, &self.layout.prune_stop(&from));
        }
        true
    }

    fn remove_item(&self, c: &mut Core, id: &str, playing: Option<&str>, sum: &mut Summary) {
        let Some(rec) = c.state.items.remove(id) else { return };
        for f in rec.files.iter().filter(|f| !f.adopted) {
            self.delete_or_defer(c, &f.path, rec.kind, playing, sum);
        }
        c.progress.remove(id);
        c.stats.remove(id);
        sum.removed += 1;
    }

    fn upsert(&self, c: &mut Core, item: &Item, playing: Option<&str>, sum: &mut Summary) {
        let wanted = self.layout.paths(item);
        let mut drop_paths: Vec<String> = Vec::new();
        let existing = c.state.items.get(&item.id).cloned();
        let mut files: Vec<LocalFile> = Vec::new();
        for (f, want) in item.files.iter().zip(&wanted) {
            let old = existing.as_ref().and_then(|r| r.files.iter().find(|o| o.index == f.index));
            // A hash the proxy no longer knows: the file was rewritten upstream (e.g.
            // retagged to the same size) and its new bytes are not fetched yet.
            let differs = |o: &LocalFile| o.size != f.size || matches!((&o.sha256, &f.sha256), (Some(a), Some(b)) if a != b) || (o.sha256.is_some() && f.sha256.is_none());
            match old {
                // Its name stays, even when the title changed upstream.
                Some(o) if !o.adopted => {
                    let differs = differs(o);
                    files.push(LocalFile {
                        index: f.index,
                        path: o.path.clone(),
                        size: f.size,
                        sha256: f.sha256.clone().or_else(|| if differs { None } else { o.sha256.clone() }),
                        duration_ms: f.duration_ms,
                        done: o.done && !differs,
                        adopted: false,
                    });
                }
                _ => {
                    let moved = self.migrate_legacy(c, &item.id, f, want, playing);
                    if moved {
                        sum.migrated += 1;
                        sum.changed.merge(Layout::changed_for(item.kind));
                    }
                    let path = want.to_string_lossy().into_owned();
                    files.push(LocalFile { index: f.index, path, size: f.size, sha256: f.sha256.clone(), duration_ms: f.duration_ms, done: moved, adopted: false });
                }
            }
        }
        if let Some(r) = &existing {
            for o in &r.files {
                if !o.adopted && !files.iter().any(|n| n.index == o.index && n.path == o.path) {
                    drop_paths.push(o.path.clone());
                }
            }
        }
        for p in drop_paths {
            self.delete_or_defer(c, &p, item.kind, playing, sum);
        }
        let remote_progress = match (item.kind, item.progress) {
            (Kind::Track, _) | (_, None) => existing.as_ref().and_then(|r| r.remote_progress),
            (_, Some(rp)) => {
                if adopt_remote(c.progress.get(&item.id), &rp) {
                    Some(rp)
                } else {
                    existing.as_ref().and_then(|r| r.remote_progress)
                }
            }
        };
        if existing.is_some() {
            sum.updated += 1;
        } else {
            sum.added += 1;
        }
        if files.iter().any(|f| f.done) && existing.is_none() {
            sum.changed.merge(Layout::changed_for(item.kind));
        }
        c.state.items.insert(
            item.id.clone(),
            Record {
                id: item.id.clone(),
                kind: item.kind,
                provider_id: item.provider_id.clone(),
                title: item.title.clone(),
                has_cover: item.has_cover,
                files,
                remote_progress,
                meta: Some(item.meta.clone()),
            },
        );
    }

    /// Positions from the proxy into the player's own stores.
    pub fn apply_progress(&self) {
        let pending: Vec<Record> = self.lock().state.items.values().filter(|r| r.remote_progress.is_some()).cloned().collect();
        if pending.is_empty() {
            return;
        }
        let mut done: Vec<(String, Progress)> = Vec::new();
        for r in &pending {
            let rp = r.remote_progress.unwrap();
            // Files not on the card yet: nothing to set a position in.
            if r.kind != Kind::Track && !r.files.iter().all(|f| f.done) {
                continue;
            }
            match self.p.apply_progress(r, &rp) {
                Applied::Done | Applied::Ignored => done.push((r.id.clone(), rp)),
                Applied::Later => {}
            }
        }
        if done.is_empty() {
            return;
        }
        let mut c = self.lock();
        for (id, rp) in done {
            // A position the player heard since: the newer one stays.
            if c.progress.get(&id).is_some_and(|l| l.at_ms >= rp.updated_at_ms) {
                if let Some(r) = c.state.items.get_mut(&id) {
                    r.remote_progress = None;
                }
                continue;
            }
            c.progress.insert(id.clone(), LocalProgress { position_ms: rp.position_ms, finished: rp.finished, at_ms: rp.updated_at_ms });
            if let Some(r) = c.state.items.get_mut(&id) {
                r.remote_progress = None;
            }
        }
        c.save_state();
        c.save_progress();
    }

    /// The files not on the card yet, within the budgets and the free space.
    /// The state is written every few files and at the end, not after each.
    pub fn downloads(&self, sum: &mut Summary, server_budget: Option<u64>) -> Result<(), RunError> {
        let mut unsaved = 0u32;
        let r = self.downloads_inner(sum, server_budget, &mut unsaved);
        if unsaved > 0 {
            self.lock().save_state();
        }
        r
    }

    /// Files marked complete that are gone from the card or no longer the
    /// right size (removed or damaged over USB) are fetched again.
    fn check_done_files(&self) {
        let mut c = self.lock();
        let mut changed = false;
        for r in c.state.items.values_mut() {
            for f in r.files.iter_mut().filter(|f| f.done) {
                let ok = std::fs::metadata(&f.path).is_ok_and(|m| m.is_file() && f.size.is_none_or(|s| s == m.len()));
                if !ok {
                    crate::log_info!("sync: {} is missing or changed: fetched again", f.path);
                    f.done = false;
                    changed = true;
                }
            }
        }
        if changed {
            c.save_state();
        }
    }

    fn downloads_inner(&self, sum: &mut Summary, server_budget: Option<u64>, unsaved: &mut u32) -> Result<(), RunError> {
        const SAVE_EVERY_FILES: u32 = 10;
        const SAVE_EVERY_SECS: u64 = 30;
        self.check_done_files();
        let mut last_save = std::time::Instant::now();
        let queue: Vec<(String, usize)> = {
            let c = self.lock();
            let only = self.cfg.only_provider.as_deref();
            c.state
                .items
                .values()
                .filter(|r| only.is_none_or(|p| r.provider_id == p))
                .flat_map(|r| r.files.iter().enumerate().filter(|(_, f)| !f.done).map(|(i, _)| (r.id.clone(), i)))
                .collect()
        };
        let total = queue.len() as u32;
        let budget = match (self.cfg.budget_bytes, server_budget) {
            (Some(a), Some(b)) => Some(a.min(b)),
            (a, b) => a.or(b),
        };
        let mut items_touched: BTreeSet<String> = BTreeSet::new();
        for (n, (id, i)) in queue.iter().enumerate() {
            self.check_stop()?;
            (self.report)(Phase::Downloads, n as u32, total);
            let (lf, kind, done_bytes) = {
                let c = self.lock();
                let Some(r) = c.state.items.get(id) else { continue };
                let Some(lf) = r.files.get(*i).cloned() else { continue };
                let done_bytes: u64 = c.state.items.values().flat_map(|r| r.files.iter()).filter(|f| f.done).filter_map(|f| f.size).sum();
                (lf, r.kind, done_bytes)
            };
            if self.p.playing_file().as_deref() == Some(lf.path.as_str()) {
                sum.deferred += 1; // a new version of what is playing: later
                sum.pending_files += 1;
                continue;
            }
            let size = lf.size.unwrap_or(0);
            let dir = Path::new(&lf.path).parent().map(|d| d.to_path_buf()).unwrap_or_default();
            let free = self.p.free_bytes(&self.layout.root.to_string_lossy());
            if budget.is_some_and(|b| done_bytes + size > b) || free.is_some_and(|f| f < size + self.cfg.keep_free_bytes) {
                sum.skipped_space += 1;
                sum.pending_files += 1;
                continue;
            }
            let url = format!("/v1/items/{id}/files/{}", lf.index);
            let target = Target { url_path: &url, final_path: Path::new(&lf.path), size: lf.size, sha256: lf.sha256.as_deref(), verify_hash: self.cfg.verify_hash };
            let _ = std::fs::create_dir_all(&dir);
            // Fetched in a run whose state was not written yet (power lost):
            // the same bytes are there already.
            let there = lf.size.is_some_and(|s| std::fs::metadata(&lf.path).is_ok_and(|m| m.is_file() && m.len() == s))
                && lf.sha256.as_deref().is_some_and(|h| download::same_hash(Path::new(&lf.path), h));
            let fetched = if there { Ok(0) } else { download::fetch(self.tr, &target, &|| !self.cancel.load(Relaxed) && !self.battery_critical()) };
            match fetched {
                Ok(bytes) => {
                    if !there {
                        sum.files += 1;
                    }
                    sum.bytes += bytes;
                    sum.changed.merge(Layout::changed_for(kind));
                    items_touched.insert(id.clone());
                    let mut c = self.lock();
                    if let Some(f) = c.state.items.get_mut(id).and_then(|r| r.files.get_mut(*i)) {
                        f.done = true;
                        if f.size.is_none() {
                            f.size = std::fs::metadata(&f.path).ok().map(|m| m.len());
                        }
                    }
                    *unsaved += 1;
                    if *unsaved >= SAVE_EVERY_FILES || last_save.elapsed().as_secs() >= SAVE_EVERY_SECS {
                        c.save_state();
                        *unsaved = 0;
                        last_save = std::time::Instant::now();
                    }
                }
                Err(DlError::Stopped) => return Err(if self.cancel.load(Relaxed) { RunError::Cancelled } else { RunError::LowBattery }),
                Err(DlError::Network) => return Err(RunError::Network),
                Err(DlError::Status(401)) => return Err(RunError::Unauthorized),
                Err(e) => {
                    crate::log_err!("sync: {url} -> {}: {e:?}", lf.path);
                    sum.failed += 1;
                    sum.pending_files += 1;
                }
            }
        }
        for id in items_touched {
            self.cover(&id);
        }
        Ok(())
    }

    /// cover.jpg beside a complete item, once per folder.
    fn cover(&self, id: &str) {
        let (dir, ok) = {
            let c = self.lock();
            let Some(r) = c.state.items.get(id) else { return };
            (r.dir(), r.has_cover && r.files.iter().all(|f| f.done))
        };
        let Some(dir) = dir.filter(|_| ok) else { return };
        let cover = Path::new(&dir).join("cover.jpg");
        if cover.exists() {
            return;
        }
        let url = format!("/v1/items/{id}/cover");
        let t = Target { url_path: &url, final_path: &cover, size: None, sha256: None, verify_hash: false };
        if let Err(e) = download::fetch(self.tr, &t, &|| !self.cancel.load(Relaxed)) {
            crate::log_info!("sync: no cover for {id}: {e:?}");
        }
    }
}

// ---------------------------------------------------------------------------
// what the player tells the sync while it plays
// ---------------------------------------------------------------------------

impl Core {
    /// A new play of a synced file: play_started, once per item and minute.
    pub fn note_started(&mut self, path: &str, now_ms: i64, mono_ms: i64) {
        let Some((r, _)) = self.lookup(path) else { return };
        let id = r.id.clone();
        if self.last_started.as_ref().is_some_and(|(i, t)| *i == id && mono_ms - t < 60_000) {
            return;
        }
        self.last_started = Some((id.clone(), mono_ms));
        self.events.append(EventKind::PlayStarted, &id, now_ms);
    }

    /// A counted play of a track (the Last.fm rule).
    pub fn note_counted(&mut self, path: &str, now_ms: i64) {
        let Some((r, _)) = self.lookup(path) else { return };
        if r.kind == Kind::Track {
            let id = r.id.clone();
            let server = r.meta.as_ref().map_or(0, |m| m.play_count);
            self.events.append(EventKind::PlayFinished, &id, now_ms);
            self.count_play(&id, server, now_ms);
        }
    }

    /// The player's own play count of an item, for the smart playlists.
    fn count_play(&mut self, id: &str, server: i64, now_ms: i64) {
        let s = self.stats.entry(id.to_string()).or_insert(LocalStat { base: server, plays: 0, last_played_ms: 0 });
        // The proxy caught up with what was counted: start again from its count.
        if server >= s.base + s.plays {
            *s = LocalStat { base: server, plays: 0, last_played_ms: s.last_played_ms };
        }
        s.plays += 1;
        s.last_played_ms = s.last_played_ms.max(now_ms);
        if let Some(d) = &self.dir {
            d.save_stats(&self.stats);
        }
    }

    /// Where a book or episode is: `seconds` into `path`; `finished` once
    /// heard to the end. Queued every minute, at once on `force` (pause,
    /// stop) and when it is finished.
    pub fn note_position(&mut self, path: &str, seconds: f64, finished: bool, force: bool, now_ms: i64, mono_ms: i64) {
        let Some((r, i)) = self.lookup(path) else { return };
        if r.kind == Kind::Track {
            return;
        }
        let id = r.id.clone();
        let durations: Vec<Option<i64>> = r.files.iter().map(|f| f.duration_ms).collect();
        let position_ms = if finished { 0 } else { super::platform::book_position(&durations, i, seconds) };
        let was = self.progress.get(&id).copied();
        let newly_finished = finished && !was.is_some_and(|w| w.finished);
        if was.is_some_and(|w| w.finished == finished && (w.position_ms - position_ms).abs() < 1000) && !newly_finished {
            return;
        }
        let due = force || newly_finished || self.last_progress_event.get(&id).is_none_or(|t| mono_ms - t >= PROGRESS_EVERY_MS);
        if !due {
            return;
        }
        self.last_progress_event.insert(id.clone(), mono_ms);
        self.progress.insert(id.clone(), LocalProgress { position_ms, finished, at_ms: now_ms });
        self.events.append(EventKind::Progress { position_ms, finished }, &id, now_ms);
        if newly_finished {
            self.events.append(EventKind::PlayFinished, &id, now_ms);
        }
        self.save_progress();
    }

    /// The user deleted a synced file on the player: the proxy excludes it
    /// from its subscriptions; the item leaves the local state.
    pub fn note_deleted(&mut self, path: &str, now_ms: i64) {
        let Some((r, _)) = self.lookup(path) else { return };
        let id = r.id.clone();
        if let Some(rec) = self.state.items.remove(&id) {
            for f in rec.files.iter().filter(|f| f.path != path && !f.adopted) {
                remove_quiet(Path::new(&f.path));
            }
        }
        self.progress.remove(&id);
        self.events.append(EventKind::RemovedLocally, &id, now_ms);
        self.rebuild_index();
        // A folder deleted file by file: written once things are quiet (or
        // with the next sync), not once per file.
        self.dirty = true;
    }
}
