//! `src/gui/streaming/podcastcard.c`: a podcast's page, the same for the two
//! places a podcast can come from:
//!
//!   * the card -- the Podcast folder, where Sonix keeps the episodes it
//!     downloads and where anybody can copy their own. One podcast per folder;
//!     files straight in the Podcast folder are one more podcast of their own.
//!     Works with no network at all;
//!   * the catalogue -- the episodes come from Podcast Index through the
//!     podcast page's worker (podcastpage), a step at a time as the list is
//!     scrolled.
//!
//! Two screens, one per source, so a podcast on the card can open the same
//! podcast in the catalogue and the back gesture returns to the first.

use crate::lv::{self, font, sys::*, Obj, Timer, Ui, UiRef};
use crate::lv::{OPA_60, OPA_COVER, OPA_TRANSP, RADIUS_CIRCLE, SIZE_CONTENT};
use crate::nowplaying::cover::{self, CoverImage};
use crate::nowplaying::{coverloader, player};
use crate::shell::gui::{self, GuiConfig};
use crate::shell::icons::*;
use crate::shell::popover::{self, Item};
use crate::shell::tabbar::Tabbar;
use crate::shell::theme::{self, theme, STYLE_ACCENT_BG, STYLE_CARD, STYLE_CARD_PRESSED, STYLE_ICON, STYLE_SCREEN, STYLE_TEXT, STYLE_TEXT_DIM};
use crate::shell::{confirm, pagetimer, settingsrow, spinner, switcher, toast};
use crate::library::playlistpage;
use crate::streaming::podcastpage;
use sonix_system::audio::player::Status;
use sonix_system::core::config;
use sonix_system::core::lang::{tr, trf};
use sonix_system::core::thread;
use sonix_system::library::metadata;
use sonix_system::playback::{device_state, playlist};
use sonix_system::streaming::podcast::Feed;
use sonix_system::streaming::podcaststate::{self, EpisodeState};
use sonix_system::streaming::{podcast, podcastcache, podcastdl, podcastsubs};
use std::cmp::Ordering as CmpOrdering;
use std::fs;
use std::path::Path;
use std::sync::atomic::{AtomicU32, Ordering};

pub const MAX_SHOWS: usize = 128;

// The coverloader slots the podcasts on the card use (see coverloader).
pub const SLOT_ROWS: usize = 91; // twelve, for the rows of the list
pub const SLOT_HERO: usize = 103; // the cover at the head of a podcast's page
pub const SLOT_LISTENING: usize = 104; // four, for the episodes being listened to

const CARD_MAX_EPISODES: usize = 400;
const FEED_MAX_EPISODES: usize = podcastpage::FEED_MAX;
const HERO_COVER: i32 = 112;

// Below this an episode has not really been started (see podcaststate).
const RESUME_MIN_SECONDS: f64 = 5.0;

const EP_ROW_HEIGHT: i32 = 96;
const EP_ROW_GAP: i32 = 10;
const EP_ROW_PITCH: i32 = EP_ROW_HEIGHT + EP_ROW_GAP;
const EP_ROW_POOL: usize = 10;
const STATUS_BOX: i32 = 30;
const SEL_FAB_SIZE: i32 = 72;
const GREEN: u32 = 0x57c26a;

/// A podcast on the card.
#[derive(Clone, Debug, Default, PartialEq)]
pub struct Show {
    /// The folder's name; "" for the files straight in Podcast.
    pub name: String,
    /// Absolute.
    pub folder: String,
    /// One of its episodes: the file the cover is looked up from.
    pub first: String,
    pub episodes: i32,
    /// Not heard to the end.
    pub unheard: i32,
    /// One or more never started.
    pub fresh: bool,
    /// Holds episodes Sonix downloaded (a .tags beside them).
    pub downloaded: bool,
    /// The catalogue's podcast those downloads belong to; 0 when none.
    pub feed_id: i64,
}

// ---------------------------------------------------------------------------
// what the card says about an episode
// ---------------------------------------------------------------------------

fn is_episode_name(name: &str) -> bool {
    !name.starts_with('.') && playlist::is_playable_file(name)
}

// Whether a directory entry is a regular file or a folder. The card's file
// system says so in the listing; only when it does not is the entry asked.
fn entry_is(kind: Option<fs::FileType>, path: &str, folder: bool) -> bool {
    match kind {
        Some(k) if k.is_file() => !folder,
        Some(k) if k.is_dir() => folder,
        _ => fs::metadata(path).is_ok_and(|m| if folder { m.is_dir() } else { m.is_file() }),
    }
}

fn is_sidecar_name(name: &str) -> bool {
    let n = name.len();
    !name.starts_with('.') && n > 5 && name.is_char_boundary(n - 5) && name[n - 5..].eq_ignore_ascii_case(".tags")
}

/// A date at the start of a file name -- "2026-10-05 Episode", "2026.10.05",
/// "20261005_" -- which is how podcast files copied by hand are usually named.
fn date_parts(name: &str) -> Option<(i32, i32, i32)> {
    let b = name.as_bytes();
    let digits = |s: &[u8]| -> Option<i32> {
        s.iter().all(u8::is_ascii_digit).then(|| s.iter().fold(0, |a, &c| a * 10 + (c - b'0') as i32))
    };
    let sep = |c: Option<&u8>| matches!(c, Some(b'-' | b'.' | b'_'));
    let y = digits(b.get(0..4)?)?;
    let mut p = 4;
    let separated = sep(b.get(p));
    if separated {
        p += 1;
    }
    let m = digits(b.get(p..p + 2)?)?;
    p += 2;
    if separated {
        if !sep(b.get(p)) {
            return None;
        }
        p += 1;
    }
    let d = digits(b.get(p..p + 2)?)?;
    ((1990..=2100).contains(&y) && (1..=12).contains(&m) && (1..=31).contains(&d)).then_some((y, m, d))
}

/// The date in a file name as local noon; 0 when there is none.
fn date_in_name(name: &str) -> i64 {
    let Some((y, m, d)) = date_parts(name) else { return 0 };
    let mut tm: libc::tm = unsafe { std::mem::zeroed() };
    tm.tm_year = y - 1900;
    tm.tm_mon = m - 1;
    tm.tm_mday = d;
    tm.tm_hour = 12;
    tm.tm_isdst = -1;
    (unsafe { libc::mktime(&mut tm) } as i64).max(0)
}

/// The file name without its folder, its extension or a leading date: the
/// title until the tags have been read.
fn name_title(path: &str) -> String {
    let mut name = path.rsplit('/').next().unwrap_or(path);
    if date_parts(name).is_some() {
        // The first eight bytes are digits and separators: ASCII.
        let rest = name[8..].trim_start_matches(|c: char| c == '-' || c == '.' || c == '_' || c.is_ascii_digit());
        let rest = rest.trim_start_matches([' ', '-', '_']);
        if !rest.is_empty() && !rest.starts_with('.') {
            name = rest;
        }
    }
    match name.rfind('.') {
        Some(dot) if dot > 0 => name[..dot].to_string(),
        _ => name.to_string(),
    }
}

fn casecmp(a: &str, b: &str) -> CmpOrdering {
    a.bytes().map(|c| c.to_ascii_lowercase()).cmp(b.bytes().map(|c| c.to_ascii_lowercase()))
}

// ---------------------------------------------------------------------------
// what has been heard: every row under a folder, read once per list
// ---------------------------------------------------------------------------

fn heard_read(folder: &str) -> Vec<EpisodeState> {
    let mut v: Vec<EpisodeState> = podcaststate::in_folder(folder).into_iter().filter(|s| !s.path.is_empty()).collect();
    v.sort_by(|a, b| a.path.cmp(&b.path));
    v
}

fn heard_find<'a>(heard: &'a [EpisodeState], path: &str) -> Option<&'a EpisodeState> {
    heard.binary_search_by(|s| s.path.as_str().cmp(path)).ok().map(|i| &heard[i])
}

// ---------------------------------------------------------------------------
// the podcasts on the card
// ---------------------------------------------------------------------------

fn count_file(path: &str, show: &mut Show, heard: &[EpisodeState]) {
    show.episodes += 1;
    if show.first.is_empty() {
        show.first = path.to_string();
    }
    let h = heard_find(heard, path);
    if !h.is_some_and(|h| h.played) {
        show.unheard += 1;
    }
    if h.is_none_or(|h| !h.played && h.position <= 0.0) {
        show.fresh = true;
    }
}

fn count_folder(folder: &str, show: &mut Show, heard: &[EpisodeState]) {
    let Ok(rd) = fs::read_dir(folder) else { return };
    // One pass over the listing: a download from Sonix has its ".tags" beside
    // it, and seeing that name is cheaper than asking after every file.
    let mut sidecar = String::new();
    for de in rd.flatten() {
        let name = de.file_name().to_string_lossy().into_owned();
        let path = format!("{folder}/{name}");
        if sidecar.is_empty() && is_sidecar_name(&name) {
            sidecar = path[..path.len() - 5].to_string();
            continue;
        }
        if !is_episode_name(&name) || !entry_is(de.file_type().ok(), &path, false) {
            continue;
        }
        count_file(&path, show, heard);
    }
    if !sidecar.is_empty() {
        show.downloaded = true;
        if let Some(id) = podcastcache::tag(&sidecar, "feed_id").and_then(|t| t.trim().parse().ok()) {
            show.feed_id = id;
        }
    }
}

fn show_cmp(x: &Show, y: &Show) -> CmpOrdering {
    // The loose files after every podcast.
    match (x.name.is_empty(), y.name.is_empty()) {
        (false, true) => CmpOrdering::Less,
        (true, false) => CmpOrdering::Greater,
        _ => casecmp(&x.name, &y.name),
    }
}

/// The podcasts on the card, alphabetically, the loose files last. Reads the
/// card: call when a list is about to be drawn, not on every frame.
pub fn shows(max: usize) -> Vec<Show> {
    let root = podcastdl::root();
    if max == 0 || root.is_empty() {
        return Vec::new();
    }
    let mut out = Vec::new();
    let mut loose = Show { folder: root.clone(), ..Default::default() };
    // The card's own Podcast folder, then the media sync's shows.
    for (n, dir) in [root.clone(), podcastdl::sync_root()].into_iter().enumerate() {
        let heard = heard_read(&dir);
        let Ok(rd) = fs::read_dir(&dir) else { continue };
        shows_in(rd, &dir, n == 0, &heard, &mut out, &mut loose, max);
    }
    if loose.episodes > 0 && out.len() < max {
        out.push(loose);
    }
    out.sort_by(show_cmp);
    out
}

fn shows_in(rd: fs::ReadDir, root: &str, own: bool, heard: &[EpisodeState], out: &mut Vec<Show>, loose: &mut Show, max: usize) {
    for de in rd.flatten() {
        if out.len() >= max {
            break;
        }
        let name = de.file_name().to_string_lossy().into_owned();
        if name.starts_with('.') || name.len() >= 256 {
            continue;
        }
        let path = format!("{root}/{name}");
        let kind = de.file_type().ok();
        if is_episode_name(&name) && entry_is(kind.clone(), &path, false) {
            if own {
                count_file(&path, loose, heard);
            }
            continue;
        }
        if !entry_is(kind, &path, true) {
            continue;
        }
        let mut show = Show { name, folder: path.clone(), ..Default::default() };
        count_folder(&path, &mut show, heard);
        if show.episodes > 0 {
            out.push(show);
        }
    }
}

/// The name a show is listed under: its folder's, or "Other episodes".
pub fn show_name(show: &Show) -> String {
    if show.name.is_empty() {
        tr("podcast_other_episodes")
    } else {
        show.name.clone()
    }
}

/// How many episodes the card holds for the podcast of this title: the folder
/// a download from the catalogue goes into. 0 when there is none.
pub fn count_for_title(title: &str) -> usize {
    let root = podcastdl::root();
    if title.is_empty() || root.is_empty() {
        return 0;
    }
    let folder = format!("{root}/{}", podcastdl::safe_name(title, "Podcast"));
    let Ok(rd) = fs::read_dir(folder) else { return 0 };
    rd.flatten().filter(|de| is_episode_name(&de.file_name().to_string_lossy())).count()
}

// ---------------------------------------------------------------------------
// the episode playing
// ---------------------------------------------------------------------------

static NOW: UiRef<(String, i64)> = UiRef::new((String::new(), 0));

/// The podcast episode loaded in the player, playing or paused: whether it is
/// playing. None when the player holds anything else, or nothing.
fn now_read() -> Option<bool> {
    let st = device_state::get();
    if st.live || st.status == Status::Stopped || !podcastcache::is_episode(&st.current_file) {
        NOW.with(|n| *n = (String::new(), 0));
        return None;
    }
    NOW.with(|n| {
        if n.0 != st.current_file {
            *n = (st.current_file.clone(), podcastcache::episode_id(&st.current_file));
        }
    });
    Some(st.status == Status::Playing)
}

/// Whether this episode -- by its file, or by its id in the catalogue -- is
/// the one in the player.
fn is_now(path: &str, episode_id: i64) -> bool {
    now_read().is_some() && NOW.with(|n| (!path.is_empty() && path == n.0) || (episode_id > 0 && episode_id == n.1))
}

// To the player, without starting the episode again: tapping the one already
// in it would otherwise take it back to the second last written down.
// `go_on` also lets a paused one carry on.
fn show_player(go_on: bool) {
    if go_on && now_read() == Some(false) {
        player::key_play_pause();
    }
    player::refresh_now_playing();
    player::sheet_open(true);
}

// ---------------------------------------------------------------------------
// one podcast's episodes
// ---------------------------------------------------------------------------

#[derive(Clone, Debug, Default, PartialEq)]
struct Ep {
    /// On the card: the file. "" for an episode of the catalogue.
    path: String,
    /// On the card: the title shown, which the titles thread fills in.
    title: String,
    /// Of the catalogue: its place in the worker's list; -1 on the card.
    item: i32,
    /// Of the catalogue: the episode's id.
    id: i64,
    when: i64,
    position: f64,
    duration: f64,
    played: bool,
    started: bool,
    touched: i64,
}

#[derive(Clone, Copy, PartialEq, Eq, Debug)]
enum Filter {
    Unheard = 0,
    All = 1,
    Heard = 2,
}

#[derive(Clone, Copy, PartialEq, Eq, Debug)]
enum Which {
    Card = 0,
    Feed = 1,
}

#[derive(Clone, Copy)]
struct RowW {
    button: Obj,
    dot: Obj,
    arc: Obj,
    check: Obj,
    title: Obj,
    detail: Obj,
    bar: Obj,
    menu_btn: Obj,
    mark: Obj, // the tick on a chosen row while choosing, where the three dots are
}

/// One of the two pages: the same widgets and the same rules, filled from the
/// card or from the catalogue.
#[derive(Clone, Copy)]
struct Widgets {
    screen: Obj,
    page_title: Obj,
    page: Obj,
    hero_cover: Obj,
    hero_author: Option<Obj>, // the catalogue's: who makes it
    hero_counts: Obj,         // how many episodes
    hero_left: Option<Obj>,   // the card's: how many, or how long, still to hear
    resume_btn: Obj,
    online_row: Option<Obj>, // the card's: the same podcast in the catalogue
    body: Obj,
    more_spinner: Option<Obj>, // the catalogue's: the next step coming
    loader: Option<Obj>,       // the catalogue's: the first step coming
    empty_label: Obj,
    corner_btn: Obj,
    corner_icon: Obj, // sort on the card, follow on the catalogue
    sel_close_btn: Obj,
    sel_action_btn: Obj,
    rows: [RowW; EP_ROW_POOL],
}

struct Data {
    episodes: Vec<Ep>,
    /// The episodes the filter lets through, in the order shown.
    shown: Vec<usize>,
    // Choosing several episodes: a long press on a row starts it, a tap then
    // chooses a row or lets it go, and letting go of the last one ends it. The
    // round button in the corner of the screen acts on them -- delete on the
    // card, download on the catalogue -- and the cross closes the mode.
    selecting: bool,
    chosen: Vec<bool>, // one per episode, by its place in `episodes`
    chosen_count: usize,
    filter: Filter,
    menu_shown: i32,
    states_seen: u32,
    /// "Resume listening": the episode of this podcast left halfway most
    /// recently.
    resume: Option<EpisodeState>,
    hero_image: Option<CoverImage>,
    hero_waiting: bool,
    /// Per pooled row: its place in `shown`; -1 for none, -2 to force a rebind.
    row_index: [i32; EP_ROW_POOL],
}

impl Data {
    const fn new() -> Data {
        Data {
            episodes: Vec::new(),
            shown: Vec::new(),
            selecting: false,
            chosen: Vec::new(),
            chosen_count: 0,
            filter: Filter::Unheard,
            menu_shown: -1,
            states_seen: 0,
            resume: None,
            hero_image: None,
            hero_waiting: false,
            row_index: [-1; EP_ROW_POOL],
        }
    }
}

static DATA: [UiRef<Data>; 2] = [UiRef::new(Data::new()), UiRef::new(Data::new())];
static WIDGETS: [Ui<Option<Widgets>>; 2] = [Ui::new(None), Ui::new(None)];
const NO_TABS: Tabbar = Tabbar { bar: None, tabs: Vec::new(), labels: Vec::new(), active: -1 };
static FILTERS: [UiRef<Tabbar>; 2] = [UiRef::new(NO_TABS), UiRef::new(NO_TABS)];

fn data<R>(p: Which, f: impl FnOnce(&mut Data) -> R) -> R {
    DATA[p as usize].with(f)
}

fn widgets(p: Which) -> Option<Widgets> {
    WIDGETS[p as usize].get()
}

// The podcast each page is showing.
static OPEN_SHOW: UiRef<Show> = UiRef::new(Show {
    name: String::new(),
    folder: String::new(),
    first: String::new(),
    episodes: 0,
    unheard: 0,
    fresh: false,
    downloaded: false,
    feed_id: 0,
});
static OPEN_FEED: UiRef<Feed> = UiRef::new(Feed {
    id: 0,
    title: String::new(),
    author: String::new(),
    image: String::new(),
    url: String::new(),
    episode_count: 0,
});

fn open_feed_copy() -> Feed {
    OPEN_FEED.with(|f| f.clone())
}

// The catalogue's side of the feed page: the request out, whether the list
// has been drawn, and whether there is more of it.
static FEED_TICKET: Ui<u32> = Ui::new(0);
static FEED_LOADING: Ui<bool> = Ui::new(false);
static FEED_LOADED: Ui<bool> = Ui::new(false);
static FEED_MORE: Ui<bool> = Ui::new(false);
static FEED_ERROR: UiRef<String> = UiRef::new(String::new());

// The page whose episode menu is open.
static MENU_PAGE: Ui<Option<Which>> = Ui::new(None);

// The titles come in from the tags on a thread of their own, a file at a
// time: reading four hundred files' tags before drawing anything would be
// seconds of a blank page. A reader still at work on an older list notices the
// generation has moved and stops at its next file.
static TITLES_GENERATION: AtomicU32 = AtomicU32::new(0);

static HERO_TIMER: Ui<Option<Timer>> = Ui::new(None);
static PADDING: Ui<i32> = Ui::new(0);

/// The order a show's episodes are listed in: newest first unless this is on.
/// [podcast] card_oldest_first.
pub fn oldest_first() -> bool {
    config::main().get_int("podcast", "card_oldest_first", 0) != 0
}

pub fn set_oldest_first(on: bool) {
    let mut c = config::main();
    c.set_int("podcast", "card_oldest_first", on as i64);
    c.save();
}

fn episode_title(p: Which, e: &Ep) -> String {
    match p {
        Which::Card => e.title.clone(),
        Which::Feed => podcastpage::feed_episode(e.item).map(|i| i.title).unwrap_or_default(),
    }
}

fn episode_cmp_new(a: &Ep, b: &Ep) -> CmpOrdering {
    b.when.cmp(&a.when).then_with(|| casecmp(&b.path, &a.path))
}

fn take_heard(e: &mut Ep, h: Option<&EpisodeState>) {
    e.position = h.map_or(0.0, |h| h.position);
    e.duration = h.map_or(0.0, |h| h.duration);
    e.played = h.is_some_and(|h| h.played);
    e.started = h.is_some_and(|h| h.position > 0.0 || h.played);
    e.touched = h.map_or(0, |h| h.touched);
}

fn mtime(md: &fs::Metadata) -> i64 {
    md.modified().ok().and_then(|t| t.duration_since(std::time::UNIX_EPOCH).ok()).map_or(0, |d| d.as_secs() as i64)
}

/// The episodes in `folder`, newest first, with where each one stands from
/// `heard`. With `titles`, a title per episode from its file name.
fn folder_read(folder: &str, max: usize, heard: &[EpisodeState], titles: bool) -> Vec<Ep> {
    let Ok(rd) = fs::read_dir(folder) else { return Vec::new() };
    let mut out = Vec::new();
    for de in rd.flatten() {
        if out.len() >= max {
            break;
        }
        let name = de.file_name().to_string_lossy().into_owned();
        if !is_episode_name(&name) {
            continue;
        }
        let path = format!("{folder}/{name}");
        // The listing says what the entry is and a date in its name says when
        // it is from: only a file that leaves either open is asked.
        let mut when = date_in_name(&name);
        if !de.file_type().is_ok_and(|t| t.is_file()) || when <= 0 {
            let Ok(md) = fs::metadata(&path) else { continue };
            if !md.is_file() {
                continue;
            }
            if when <= 0 {
                when = mtime(&md);
            }
        }
        let mut e = Ep { item: -1, when, ..Default::default() };
        if titles {
            e.title = name_title(&path);
        }
        take_heard(&mut e, heard_find(heard, &path));
        e.path = path;
        out.push(e);
    }
    // Newest first; the other way round is the same array read backwards.
    out.sort_by(episode_cmp_new);
    out
}

/// The episode of the card page left halfway most recently.
fn card_find_resume(d: &mut Data) {
    d.resume = d
        .episodes
        .iter()
        .filter(|e| !e.played && e.position > RESUME_MIN_SECONDS)
        .fold(None::<&Ep>, |best, e| if best.is_none_or(|b| e.touched > b.touched) { Some(e) } else { best })
        .map(|e| EpisodeState {
            path: e.path.clone(),
            position: e.position,
            duration: e.duration,
            touched: e.touched,
            ..Default::default()
        });
}

fn card_read() {
    TITLES_GENERATION.fetch_add(1, Ordering::SeqCst);
    let folder = OPEN_SHOW.with(|s| s.folder.clone());
    let heard = heard_read(&folder);
    let episodes = folder_read(&folder, CARD_MAX_EPISODES, &heard, true);
    data(Which::Card, |d| {
        d.episodes = episodes;
        d.shown.clear();
        d.chosen.clear();
        card_find_resume(d);
    });
}

// Where an episode of the catalogue's list stands, and which was left halfway
// most recently -- also among those the list has not reached yet.
fn feed_state(d: &mut Data, state: &EpisodeState) {
    if state.episode_id <= 0 {
        return;
    }
    if !state.played
        && state.position > RESUME_MIN_SECONDS
        && d.resume.as_ref().is_none_or(|r| state.touched > r.touched)
    {
        d.resume = Some(state.clone());
    }
    if let Some(e) = d.episodes.iter_mut().find(|e| e.id == state.episode_id) {
        e.position = if state.played { 0.0 } else { state.position };
        if state.duration > 0.0 {
            e.duration = state.duration;
        }
        e.played = state.played;
        e.started = state.played || state.position > 0.0;
        e.touched = state.touched;
    }
}

fn feed_read_states() {
    let items: Vec<i32> = data(Which::Feed, |d| d.episodes.iter().map(|e| e.item).collect());
    let durations: Vec<f64> =
        items.iter().map(|&i| podcastpage::feed_episode(i).map_or(0.0, |x| x.duration_secs as f64)).collect();
    let states = podcaststate::for_feed(OPEN_FEED.with(|f| f.id));
    data(Which::Feed, |d| {
        d.resume = None;
        for (e, duration) in d.episodes.iter_mut().zip(durations) {
            e.position = 0.0;
            e.duration = duration;
            e.played = false;
            e.started = false;
            e.touched = 0;
        }
        for st in &states {
            feed_state(d, st);
        }
    });
}

// The list the catalogue has just answered with, in place of the one drawn.
fn feed_take_list() {
    let n = podcastpage::feed_count().min(FEED_MAX_EPISODES);
    let episodes: Vec<Ep> = (0..n as i32)
        .map(|i| {
            let item = podcastpage::feed_episode(i);
            Ep {
                item: i,
                id: item.as_ref().map_or(0, |x| x.id),
                when: item.as_ref().map_or(0, |x| x.published),
                ..Default::default()
            }
        })
        .collect();
    data(Which::Feed, |d| d.episodes = episodes);
    feed_read_states();
}

fn apply_filter(d: &mut Data, oldest: bool) {
    let n = d.episodes.len();
    let filter = d.filter;
    d.shown = (0..n)
        .map(|k| if oldest { n - 1 - k } else { k })
        .filter(|&i| {
            let played = d.episodes[i].played;
            !((filter == Filter::Unheard && played) || (filter == Filter::Heard && !played))
        })
        .collect();
}

fn titles_done(generation: u32, batch: Vec<(String, String)>) {
    if generation != TITLES_GENERATION.load(Ordering::SeqCst) {
        return;
    }
    data(Which::Card, |d| {
        for (path, title) in batch {
            if let Some(e) = d.episodes.iter_mut().find(|e| e.path == path) {
                e.title = title;
            }
        }
    });
    if screen().is_some_and(|s| s == lv::screen_active()) {
        // Same entries, new titles: every row is drawn again.
        rows_invalidate(Which::Card);
        window_update(Which::Card);
    }
}

fn titles_start() {
    let generation = TITLES_GENERATION.load(Ordering::SeqCst);
    // The order shown, so the rows on screen get their titles first.
    let jobs: Vec<(String, bool)> = data(Which::Card, |d| {
        let mut listed = vec![false; d.episodes.len()];
        let mut order: Vec<usize> = Vec::with_capacity(d.episodes.len());
        for &i in &d.shown {
            listed[i] = true;
            order.push(i);
        }
        order.extend((0..d.episodes.len()).filter(|&i| !listed[i]));
        order.into_iter().map(|i| (d.episodes[i].path.clone(), d.episodes[i].touched == 0)).collect()
    });
    let _ = std::thread::Builder::new().name("podcast titles".into()).spawn(move || {
        thread::be_background(Some("podcast titles"));
        let mut batch = Vec::new();
        for (i, (path, stateless)) in jobs.into_iter().enumerate() {
            if generation != TITLES_GENERATION.load(Ordering::SeqCst) {
                return;
            }
            // A download whose episode was played before it was saved: its
            // state still names the other file. Once it names this one the page
            // redraws.
            if stateless {
                podcaststate::downloaded(podcastcache::episode_id(&path), &path);
            }
            let title = podcastcache::tag(&path, "title").unwrap_or_else(|| metadata::read(&path).title);
            if !title.is_empty() {
                batch.push((path, title));
            }
            if i % 8 == 7 && !batch.is_empty() {
                let b = std::mem::take(&mut batch);
                gui::post(move || titles_done(generation, b));
            }
        }
        gui::post(move || titles_done(generation, batch));
    });
}

// ---------------------------------------------------------------------------
// formatting
// ---------------------------------------------------------------------------

fn format_date(when: i64) -> String {
    const MONTHS: [&str; 12] = [
        "podcast_january",
        "podcast_february",
        "podcast_march",
        "podcast_april",
        "podcast_may",
        "podcast_june",
        "podcast_july",
        "podcast_august",
        "podcast_september",
        "podcast_october",
        "podcast_november",
        "podcast_december",
    ];
    if when <= 0 {
        return String::new();
    }
    let t = when as libc::time_t;
    let mut tm: libc::tm = unsafe { std::mem::zeroed() };
    if unsafe { libc::localtime_r(&t, &mut tm) }.is_null() {
        return String::new();
    }
    format!("{} {} {}", tm.tm_mday, tr(MONTHS[tm.tm_mon.rem_euclid(12) as usize]), tm.tm_year + 1900)
}

fn format_minutes(seconds: f64) -> String {
    let minutes = (((seconds + 30.0) / 60.0) as i32).max(1);
    if minutes < 60 {
        format!("{minutes} min")
    } else {
        format!("{} h {:02} min", minutes / 60, minutes % 60)
    }
}

/// The line under an episode: its date, then its length, the time left or
/// that it has been heard.
fn episode_detail(e: &Ep) -> String {
    let when = format_date(e.when);
    let extra = if e.played {
        tr("podcast_heard")
    } else if e.position > 0.0 && e.duration > e.position {
        trf("podcast_minutes_left", &[&format_minutes(e.duration - e.position)])
    } else if e.duration > 0.0 {
        format_minutes(e.duration)
    } else {
        String::new()
    };
    if !when.is_empty() && !extra.is_empty() {
        format!("{when} \u{b7} {extra}")
    } else {
        format!("{when}{extra}")
    }
}

// ---------------------------------------------------------------------------
// the page
// ---------------------------------------------------------------------------

// While choosing, the three dots go and a chosen row has the tick in their
// place, as on the library lists.
fn row_paint_choice(p: Which, slot: usize) {
    let Some(w) = widgets(p) else { return };
    let row = w.rows[slot];
    let (on, selecting) = data(p, |d| {
        let i = d.row_index[slot];
        let on = d.selecting
            && i >= 0
            && d.shown.get(i as usize).is_some_and(|&k| d.chosen.get(k).copied().unwrap_or(false));
        (on, d.selecting)
    });
    if on {
        row.mark.style_image_recolor(theme().accent, 0);
    }
    row.mark.hidden(!on);
    row.menu_btn.hidden(selecting);
}

fn row_bind(p: Which, slot: usize, index: i32) {
    let Some(w) = widgets(p) else { return };
    let row = w.rows[slot];
    let bound = data(p, |d| {
        if d.row_index[slot] == index {
            return None;
        }
        d.row_index[slot] = index;
        Some(if index < 0 { None } else { d.shown.get(index as usize).map(|&k| d.episodes[k].clone()) })
    });
    let Some(e) = bound else { return };
    let Some(e) = e else {
        row.button.hidden(true);
        return;
    };
    row.button.hidden(false);
    row.button.y(index * EP_ROW_PITCH);
    row.title.text(&episode_title(p, &e));
    row.detail.text(&episode_detail(&e));

    let partial = !e.played && e.position > 0.0 && e.duration > 0.0;
    row.dot.hidden(e.started);
    row.arc.hidden(!partial);
    row.check.hidden(!e.played);
    row.bar.hidden(!partial);
    if partial {
        let permille = ((e.position * 1000.0 / e.duration) as i32).min(1000);
        unsafe { lv_arc_set_value(row.arc.raw(), (permille / 10) as _) };
        row.bar.bar_value(permille, false);
    }
    // A heard episode is quieter than one waiting.
    row.title.style_text_opa(if e.played { OPA_60 } else { OPA_COVER }, 0);
    row_paint_choice(p, slot);
}

fn rows_invalidate(p: Which) {
    data(p, |d| d.row_index = [-2; EP_ROW_POOL]);
}

// The next step of the catalogue's list, once the scroll nears its end.
fn feed_maybe_more(p: Which) {
    if p != Which::Feed || !FEED_MORE.get() || FEED_LOADING.get() || feed_screen() != Some(lv::screen_active()) {
        return;
    }
    if player::sheet_drag_active() || switcher::back_drag_active() {
        return;
    }
    let Some(w) = widgets(p) else { return };
    if w.page.scroll_bottom() > w.page.get_height() {
        return;
    }
    feed_request(podcastpage::feed_want() + podcastpage::FEED_STEP, false);
}

fn window_update(p: Which) {
    let Some(w) = widgets(p) else { return };
    let scroll = (w.page.scroll_y() - w.body.get_y()).max(0);
    let shown = data(p, |d| d.shown.len() as i32);
    let pool = EP_ROW_POOL as i32;
    let mut first = scroll / EP_ROW_PITCH - 1;
    if first + pool > shown {
        first = shown - pool;
    }
    let first = first.max(0);
    for i in 0..pool {
        let index = first + i;
        row_bind(p, (index % pool) as usize, if index < shown { index } else { -1 });
    }
}

fn count_heard(d: &Data, heard_ones: bool) -> usize {
    d.episodes.iter().filter(|e| e.played == heard_ones).count()
}

fn paint_pills(p: Which) {
    const TAGS: [&str; 3] = ["podcast_filter_unheard", "podcast_filter_all", "podcast_filter_heard"];
    let (counts, filter) = data(p, |d| ([count_heard(d, false), d.episodes.len(), count_heard(d, true)], d.filter));
    let mut tabs = FILTERS[p as usize].with(std::mem::take);
    for (i, tag) in TAGS.iter().enumerate().take(tabs.tabs.len()) {
        // The catalogue's list arrives a step at a time: a count would be the
        // count of what has arrived so far.
        let text = if p == Which::Feed { tr(tag) } else { format!("{} {}", tr(tag), counts[i]) };
        tabs.set_text(i as i32, &text);
    }
    tabs.set_active(filter as i32);
    FILTERS[p as usize].with(|t| *t = tabs);
}

fn episodes_text(n: usize) -> String {
    if n == 1 {
        tr("podcast_one_episode")
    } else {
        trf("podcast_episodes_2", &[&n])
    }
}

fn refresh_counts_card(w: &Widgets) {
    let (count, unheard, waiting, all_known) = data(Which::Card, |d| {
        let mut waiting = 0.0;
        let mut all_known = true;
        for e in d.episodes.iter().filter(|e| !e.played) {
            if e.duration > 0.0 {
                waiting += e.duration - e.position;
            } else {
                all_known = false;
            }
        }
        (d.episodes.len(), count_heard(d, false), waiting, all_known)
    });
    w.hero_counts.text(&episodes_text(count));
    // Under it, what is still to hear: how long when every length is known,
    // how many otherwise.
    let more = if unheard > 0 && all_known && waiting > 0.0 {
        trf("podcast_to_hear_time", &[&format_minutes(waiting)])
    } else if unheard > 0 {
        trf("podcast_to_hear_count", &[&unheard])
    } else {
        String::new()
    };
    if let Some(left) = w.hero_left {
        left.text(&more);
        left.hidden(more.is_empty());
    }
}

fn refresh_counts_feed(w: &Widgets) {
    let count = data(Which::Feed, |d| d.episodes.len());
    let total = (OPEN_FEED.with(|f| f.episode_count).max(0) as usize).max(count);
    w.hero_counts.text(&if total == 0 { String::new() } else { episodes_text(total) });
}

fn refresh_hero(p: Which) {
    let Some(w) = widgets(p) else { return };
    if p == Which::Feed {
        refresh_counts_feed(&w);
        if let Some(author) = w.hero_author {
            let text = OPEN_FEED.with(|f| f.author.clone());
            author.text(&text);
            author.hidden(text.is_empty());
        }
    } else {
        refresh_counts_card(&w);
        let online = OPEN_SHOW.with(|s| s.feed_id) > 0 && podcast::configured();
        if let Some(row) = w.online_row {
            row.hidden(!online);
        }
    }
    w.resume_btn.hidden(data(p, |d| d.resume.is_none()));
}

fn refresh_corner(p: Which) {
    let Some(w) = widgets(p) else { return };
    if p == Which::Feed {
        let id = OPEN_FEED.with(|f| f.id);
        let followed = id > 0 && podcastsubs::is_followed(id);
        w.corner_icon.src(if followed { &*ICON_STAR_FILLED } else { &*ICON_STAR });
    } else {
        w.corner_icon.src(if oldest_first() { &*ICON_SORT_DATE_OLD } else { &*ICON_SORT_DATE_NEW });
    }
}

fn refill(p: Which, keep_scroll: bool) {
    let Some(w) = widgets(p) else { return };
    let oldest = p == Which::Card && oldest_first();
    let (count, shown, filter) = data(p, |d| {
        apply_filter(d, oldest);
        (d.episodes.len(), d.shown.len(), d.filter)
    });
    paint_pills(p);
    refresh_hero(p);
    rows_invalidate(p);
    w.body.height(if shown > 0 { shown as i32 * EP_ROW_PITCH } else { 1 });

    let loading = FEED_LOADING.get();
    let empty = if p == Which::Feed && count == 0 {
        let error = FEED_ERROR.with(|e| e.clone());
        if loading {
            None
        } else if !error.is_empty() {
            Some(error)
        } else if FEED_LOADED.get() {
            Some(tr("nothing_to_show"))
        } else {
            None
        }
    } else if shown == 0 {
        Some(tr(if filter == Filter::Heard { "podcast_none_heard" } else { "podcast_all_heard" }))
    } else {
        None
    };
    if let Some(text) = &empty {
        w.empty_label.text(text);
    }
    w.empty_label.hidden(empty.is_none());
    if let (Some(loader), Some(more)) = (w.loader, w.more_spinner) {
        loader.hidden(!(loading && count == 0));
        more.hidden(!(loading && count > 0));
    }

    if !keep_scroll {
        w.page.scroll_to_y(0, false);
    }
    w.page.update_layout();
    window_update(p);
    refresh_corner(p);
}

// ---------------------------------------------------------------------------
// the cover at the head
// ---------------------------------------------------------------------------

fn hero_placeholder(cover: Obj) {
    cover.src(&*ICON_PODCAST_LIST);
    cover.add_style(&STYLE_ICON, 0);
    cover.style_image_recolor_opa(OPA_COVER, 0);
}

fn hero_show(p: Which, image: CoverImage) {
    let Some(w) = widgets(p) else { return };
    // Off the old pixels before they go.
    hero_placeholder(w.hero_cover);
    let dsc = data(p, |d| d.hero_image.insert(image).image().raw().cast());
    w.hero_cover.remove_style(Some(&STYLE_ICON), 0);
    w.hero_cover.style_image_recolor_opa(OPA_TRANSP, 0);
    w.hero_cover.src_raw(dsc);
}

fn hero_clear(p: Which) {
    if let Some(w) = widgets(p) {
        hero_placeholder(w.hero_cover);
    }
    data(p, |d| {
        d.hero_image = None;
        d.hero_waiting = false;
    });
}

fn hero_poll(timer: Timer) {
    let mut waiting = false;
    for p in [Which::Card, Which::Feed] {
        if !data(p, |d| d.hero_waiting) {
            continue;
        }
        let taken = if p == Which::Card { coverloader::take(SLOT_HERO) } else { podcastpage::hero_take() };
        match taken {
            Some(Some(image)) => {
                hero_show(p, image);
                data(p, |d| d.hero_waiting = false);
            }
            Some(None) => data(p, |d| d.hero_waiting = false),
            None => {}
        }
        waiting |= data(p, |d| d.hero_waiting);
    }
    if !waiting {
        timer.pause();
    }
}

fn hero_wake() {
    if let Some(t) = HERO_TIMER.get() {
        t.resume();
    }
}

fn card_hero_load() {
    hero_clear(Which::Card);
    coverloader::release(SLOT_HERO);
    let first = OPEN_SHOW.with(|s| s.first.clone());
    if first.is_empty() {
        return;
    }
    // The thumbnail already made costs a small read; only a first visit waits
    // for the decoder.
    if let Some(image) = cover::thumb_cached(&first, HERO_COVER) {
        hero_show(Which::Card, image);
        return;
    }
    coverloader::request(SLOT_HERO, &first, HERO_COVER);
    data(Which::Card, |d| d.hero_waiting = true);
    hero_wake();
}

fn feed_hero_load() {
    hero_clear(Which::Feed);
    podcastpage::hero_release();
    let image = OPEN_FEED.with(|f| f.image.clone());
    if image.is_empty() {
        return;
    }
    podcastpage::hero_request(&image, HERO_COVER);
    data(Which::Feed, |d| d.hero_waiting = true);
    hero_wake();
}

// ---------------------------------------------------------------------------
// playing
// ---------------------------------------------------------------------------

fn play_paths(paths: Vec<String>) {
    if paths.is_empty() {
        return;
    }
    device_state::play_list_ordered(&paths, 0);
    player::refresh_now_playing();
    player::sheet_open(true);
}

fn drags_active() -> bool {
    switcher::back_drag_active() || player::sheet_drag_active()
}

// From the row tapped, on down the list as it is shown.
fn row_clicked(p: Which, slot: usize) {
    if drags_active() {
        return;
    }
    if data(p, |d| d.selecting) {
        selection_toggle(p, slot);
        return;
    }
    let tapped = data(p, |d| {
        let index = d.row_index[slot];
        let k = *d.shown.get(usize::try_from(index).ok()?)?;
        Some((index as usize, d.episodes[k].clone()))
    });
    let Some((index, ep)) = tapped else { return };
    if is_now(&ep.path, ep.id) {
        show_player(false);
        return;
    }
    if p == Which::Feed {
        podcastpage::feed_play(ep.item);
        return;
    }
    let paths = data(p, |d| d.shown[index..].iter().map(|&k| d.episodes[k].path.clone()).collect());
    play_paths(paths);
}

/// Plays an episode that is on the card, with the episodes after it in its
/// folder queued behind it, from where it was left. False when the file is not
/// there (an episode streamed into a cache that has since been emptied).
pub fn play(state: &EpisodeState) -> bool {
    if state.path.is_empty() || !Path::new(&state.path).exists() {
        return false;
    }
    if is_now(&state.path, state.episode_id) {
        show_player(true);
        return true;
    }
    if !podcastdl::owns(&state.path) {
        // In the cache: no folder to follow, only the episode itself.
        play_paths(vec![state.path.clone()]);
        return true;
    }
    // Its folder from it onwards, oldest first: what follows it is what comes
    // after it in the podcast.
    let Some(slash) = state.path.rfind('/') else { return false };
    let folder = &state.path[..slash];
    let heard = heard_read(folder);
    let episodes = folder_read(folder, CARD_MAX_EPISODES, &heard, false);
    let mut paths = Vec::new();
    let mut reached = false;
    for e in episodes.into_iter().rev() {
        reached |= e.path == state.path;
        if reached && (paths.is_empty() || !e.played) {
            paths.push(e.path);
        }
    }
    if paths.is_empty() {
        paths.push(state.path.clone());
    }
    play_paths(paths);
    true
}

// "Resume listening": the episode of this podcast left halfway most recently,
// from where it was left.
fn resume_clicked(p: Which) {
    if drags_active() {
        return;
    }
    let Some(st) = data(p, |d| d.resume.clone()) else { return };
    if is_now(&st.path, st.episode_id) {
        show_player(true);
        return;
    }
    if p == Which::Card {
        if !play(&st) {
            toast::error("podcast_that_episode_is_gone");
        }
        return;
    }
    // Kept on the card: from there, with the network or without.
    if !st.path.is_empty() && podcastdl::owns(&st.path) && Path::new(&st.path).exists() && play(&st) {
        return;
    }
    // In the list drawn: as a tap on its row, with the episodes after it.
    if let Some(item) = data(p, |d| d.episodes.iter().find(|e| e.id == st.episode_id).map(|e| e.item)) {
        podcastpage::feed_play(item);
        return;
    }
    podcastpage::resume(&st);
}

// ---------------------------------------------------------------------------
// an episode's menu
// ---------------------------------------------------------------------------

fn menu_episode() -> Option<(Which, Ep)> {
    let p = MENU_PAGE.get()?;
    let e = data(p, |d| {
        let k = *d.shown.get(usize::try_from(d.menu_shown).ok()?)?;
        Some(d.episodes[k].clone())
    })?;
    Some((p, e))
}

fn mark(heard_now: bool) {
    let Some((p, e)) = menu_episode() else { return };
    if p == Which::Feed {
        let Some(item) = podcastpage::feed_episode(e.item) else { return };
        let image = OPEN_FEED.with(|f| f.image.clone());
        podcaststate::set_played_episode(&item, &image, heard_now);
    } else {
        podcaststate::set_played(&e.path, heard_now);
    }
    let revision = podcaststate::revision();
    data(p, |d| {
        if let Some(&k) = usize::try_from(d.menu_shown).ok().and_then(|i| d.shown.get(i)) {
            let e = &mut d.episodes[k];
            e.played = heard_now;
            if heard_now {
                e.position = 0.0;
            }
            e.started |= heard_now;
        }
        d.states_seen = revision;
    });
    if p == Which::Feed {
        feed_read_states();
    } else {
        data(p, card_find_resume);
    }
    refill(p, true);
}

fn play_next() {
    let Some((p, e)) = menu_episode() else { return };
    let ok = if p == Which::Feed { podcastpage::feed_play_next(e.item) } else { playlist::insert_next(&e.path) };
    if ok {
        device_state::queue_changed();
        toast::success("added_to_the_queue");
    } else {
        toast::error("playlist_cannot_add_the_tracks");
    }
}

fn download() {
    let Some((p, e)) = menu_episode() else { return };
    if p == Which::Feed {
        podcastpage::feed_download(e.item, &OPEN_FEED.with(|f| f.title.clone()));
    }
}

fn remove_folder_if_empty(folder: &str) {
    if folder == podcastdl::root() {
        return; // the Podcast folder itself stays
    }
    let Ok(rd) = fs::read_dir(folder) else { return };
    if rd.flatten().any(|de| is_episode_name(&de.file_name().to_string_lossy())) {
        return;
    }
    let _ = fs::remove_file(format!("{folder}/cover.jpg"));
    let _ = fs::remove_file(format!("{folder}/cover.png"));
    let _ = fs::remove_dir(folder);
}

/// An episode's file and what Sonix keeps beside it; false when the file
/// itself would not go.
fn delete_episode_file(path: &str) -> bool {
    if fs::remove_file(path).is_err() {
        return false;
    }
    let _ = fs::remove_file(format!("{path}.tags"));
    let _ = fs::remove_file(format!("{path}.jpg"));
    podcaststate::forget(path);
    sonix_system::sync::on_deleted(path);
    true
}

// Nothing left on this page: back to the section, dropping this page from the
// history.
fn return_to_section() {
    if let Some(s) = podcastpage::screen() {
        switcher::switch_screen_return_to(s);
    }
}

fn after_delete() {
    unsafe { libc::sync() };
    remove_folder_if_empty(&OPEN_SHOW.with(|s| s.folder.clone()));
    data(Which::Card, |d| d.menu_shown = -1);
    card_read();
    if data(Which::Card, |d| d.episodes.is_empty()) {
        return_to_section();
        return;
    }
    refill(Which::Card, true);
    titles_start();
}

fn delete_confirmed() {
    let Some((p, e)) = menu_episode() else { return };
    if p == Which::Feed {
        return;
    }
    if !delete_episode_file(&e.path) {
        toast::error("card_write_failed");
        return;
    }
    after_delete();
}

fn delete() {
    let Some((_, e)) = menu_episode() else { return };
    confirm::show(Some("podcast_delete_from_card"), Some(&e.title), Some("delete"), Some(Box::new(delete_confirmed)));
}

fn add_to_playlist() {
    let Some((p, e)) = menu_episode() else { return };
    if p == Which::Feed {
        let Some(item) = podcastpage::feed_episode(e.item) else {
            toast::error("playlist_cannot_add_the_track");
            return;
        };
        let (feed_title, feed_url, feed_image) = OPEN_FEED.with(|f| (f.title.clone(), f.url.clone(), f.image.clone()));
        playlistpage::add_podcast_episode(&item, &feed_title, &feed_url, &feed_image, None);
        if let Some(s) = playlistpage::screen() { switcher::set_player_return(Some(s)); }
        return;
    }

    // Local/card episode: build a best-effort podcast entry.
    let mut ep = podcast::Episode::default();
    ep.id = e.id;
    ep.title = e.title.clone();
    if let Some(st) = podcaststate::get(&e.path) {
        if ep.id <= 0 { ep.id = st.episode_id; }
        ep.feed_id = st.feed_id;
        if ep.title.is_empty() { ep.title = st.title; }
        ep.feed_title = st.show;
        ep.image = st.image;
    }
    if ep.id <= 0 { ep.id = podcastcache::episode_id(&e.path); }
    if ep.feed_id <= 0 { ep.feed_id = podcastcache::feed_id(&e.path).unwrap_or(0); }
    if ep.title.is_empty() { ep.title = name_title(&e.path); }
    if ep.enclosure.is_empty() {
        // no direct tag API here; leave empty and rely on local path
    }
    let feed_title = ep.feed_title.clone();
    let feed_image = ep.image.clone();
    if ep.id <= 0 && ep.feed_id <= 0 && ep.enclosure.is_empty() && e.path.is_empty() {
        toast::error("playlist_cannot_add_the_track");
        return;
    }
    playlistpage::add_podcast_episode(&ep, &feed_title, "", &feed_image, Some(&e.path));
    if let Some(s) = playlistpage::screen() { switcher::set_player_return(Some(s)); }
}

fn open_menu(p: Which, anchor: Obj, index: i32) {
    MENU_PAGE.set(Some(p));
    data(p, |d| d.menu_shown = index);
    let Some((_, e)) = menu_episode() else { return };
    let items = [
        if e.played {
            Item::new("podcast_mark_unheard", || mark(false))
        } else {
            Item::new("podcast_mark_heard", || mark(true))
        },
        Item::new("podcast_play_next", play_next),
        Item::new("add_to_playlist", add_to_playlist),
        if p == Which::Feed {
            Item::new("podcast_download", download)
        } else {
            Item::new("podcast_delete_from_card_short", delete)
        },
    ];
    popover::show(anchor, &items);
}

// ---------------------------------------------------------------------------
// choosing several episodes
// ---------------------------------------------------------------------------

fn selection_show(p: Which) {
    let Some(w) = widgets(p) else { return };
    let selecting = data(p, |d| d.selecting);
    w.corner_btn.hidden(selecting);
    w.sel_close_btn.hidden(!selecting);
    w.sel_action_btn.hidden(!selecting);
    if selecting {
        w.sel_action_btn.move_foreground();
    }
    // Room under the last row while the round button is up, so that row can
    // be scrolled clear of it.
    let pad = PADDING.get();
    w.page.style_pad_bottom(if selecting { pad + SEL_FAB_SIZE + 12 } else { pad }, 0);
    rows_invalidate(p);
    window_update(p);
}

fn selection_stop(p: Which) {
    let was = data(p, |d| {
        let was = d.selecting;
        d.selecting = false;
        d.chosen.iter_mut().for_each(|c| *c = false);
        d.chosen_count = 0;
        was
    });
    if was {
        selection_show(p);
    }
}

fn selection_start(p: Which) {
    let started = data(p, |d| {
        if d.selecting {
            return false;
        }
        d.chosen = vec![false; d.episodes.len()];
        d.chosen_count = 0;
        d.selecting = true;
        true
    });
    if started {
        selection_show(p);
    }
}

// Chooses the row, or lets it go. Letting go of the last one leaves the mode.
fn selection_toggle(p: Which, slot: usize) {
    let emptied = data(p, |d| {
        let index = usize::try_from(d.row_index[slot]).ok()?;
        if !d.selecting {
            return None;
        }
        let i = *d.shown.get(index)?;
        d.chosen.resize(d.episodes.len(), false);
        d.chosen[i] = !d.chosen[i];
        if d.chosen[i] {
            d.chosen_count += 1;
        } else {
            d.chosen_count = d.chosen_count.saturating_sub(1);
        }
        Some(d.chosen_count == 0)
    });
    match emptied {
        Some(true) => selection_stop(p),
        Some(false) => row_paint_choice(p, slot),
        None => {}
    }
}

fn delete_many_confirmed(paths: &[String]) {
    let deleted = paths.iter().filter(|p| delete_episode_file(p)).count();
    if deleted == 0 {
        toast::error("card_write_failed");
        return;
    }
    after_delete();
}

fn sel_action(p: Which) {
    let chosen: Option<Vec<(i32, String)>> = data(p, |d| {
        (d.selecting && d.chosen_count > 0).then(|| {
            d.episodes.iter().zip(&d.chosen).filter(|(_, &c)| c).map(|(e, _)| (e.item, e.path.clone())).collect()
        })
    });
    let Some(chosen) = chosen else { return };
    selection_stop(p);
    if p == Which::Feed {
        let items: Vec<i32> = chosen.iter().map(|c| c.0).collect();
        if !items.is_empty() {
            podcastpage::feed_download_many(&items, &OPEN_FEED.with(|f| f.title.clone()));
        }
        return;
    }
    // The chosen files, kept between the question and the answer: the
    // selection is gone by then.
    let paths: Vec<String> = chosen.into_iter().map(|c| c.1).filter(|s| !s.is_empty()).collect();
    if paths.is_empty() {
        return;
    }
    let message = episodes_text(paths.len());
    confirm::show(
        Some("podcast_delete_episodes_question"),
        Some(&message),
        Some("delete"),
        Some(Box::new(move || delete_many_confirmed(&paths))),
    );
}

fn row_long(p: Which, slot: usize) {
    if drags_active() {
        return;
    }
    // The lift that ends this press would otherwise arrive as a click and
    // start the episode.
    let indev = unsafe { lv_indev_active() };
    if !indev.is_null() {
        unsafe { lv_indev_wait_release(indev) };
    }
    let valid = data(p, |d| usize::try_from(d.row_index[slot]).is_ok_and(|i| i < d.shown.len()));
    if !valid {
        return;
    }
    selection_start(p);
    let chosen = data(p, |d| {
        let i = d.shown[d.row_index[slot] as usize];
        d.chosen.get(i).copied().unwrap_or(false)
    });
    if !chosen {
        selection_toggle(p, slot);
    }
}

// ---------------------------------------------------------------------------
// the catalogue's list
// ---------------------------------------------------------------------------

fn feed_request(want: usize, with_info: bool) {
    let id = OPEN_FEED.with(|f| f.id);
    FEED_TICKET.set(podcastpage::feed_load(id, want, with_info));
    FEED_LOADING.set(true);
    FEED_ERROR.with(|e| e.clear());
    if let Some(w) = widgets(Which::Feed) {
        let count = data(Which::Feed, |d| d.episodes.len());
        if let (Some(loader), Some(more)) = (w.loader, w.more_spinner) {
            loader.hidden(count > 0);
            more.hidden(count == 0);
        }
        w.empty_label.hidden(true);
    }
}

fn needs_info(f: &Feed) -> bool {
    f.author.is_empty() || f.image.is_empty() || f.episode_count <= 0
}

/// The catalogue's answer to the request the feed page made, on the GUI
/// thread: how many episodes, or -1 with the reason. `info` is the podcast's
/// own record when it was asked for.
pub fn feed_loaded(ticket: u32, count: i32, error: Option<&str>, info: Option<&Feed>) {
    if ticket != FEED_TICKET.get() {
        return; // an answer about another podcast, or an older step
    }
    let p = Which::Feed;
    FEED_LOADING.set(false);
    if count < 0 {
        if let Some(error) = error.filter(|e| !e.is_empty()) {
            FEED_ERROR.with(|e| *e = error.to_string());
            if data(p, |d| !d.episodes.is_empty()) && feed_screen() == Some(lv::screen_active()) {
                toast::error(error);
            }
        }
        // Without a reason the request was dropped for another job: asked
        // again when the page is next opened.
        refill(p, true);
        return;
    }
    if let Some(info) = info {
        let (new_title, new_image) = OPEN_FEED.with(|f| {
            if f.author.is_empty() {
                f.author = info.author.clone();
            }
            if f.url.is_empty() {
                f.url = info.url.clone();
            }
            if info.episode_count > 0 {
                f.episode_count = info.episode_count;
            }
            let new_title = f.title.is_empty() && !info.title.is_empty();
            if new_title {
                f.title = info.title.clone();
            }
            let new_image = f.image.is_empty() && !info.image.is_empty();
            if new_image {
                f.image = info.image.clone();
            }
            (new_title, new_image)
        });
        let feed = open_feed_copy();
        // A followed podcast's row in the list says the same.
        podcastsubs::update(&feed);
        if new_title {
            if let Some(w) = widgets(p) {
                w.page_title.text(&feed.title);
            }
        }
        if new_image {
            feed_hero_load();
        }
        podcastpage::set_browsing(&feed);
    }
    let first = !FEED_LOADED.get();
    FEED_LOADED.set(true);
    FEED_MORE.set(podcastpage::feed_more());
    feed_take_list();
    let revision = podcaststate::revision();
    data(p, |d| d.states_seen = revision);
    refill(p, !first);
}

/// Opens the page of a podcast of the catalogue. `feed` needs its id;
/// whatever else it lacks (artwork, author) is asked of the catalogue.
pub fn open_feed(feed: &Feed) {
    if feed.id <= 0 {
        return;
    }
    let Some(w) = widgets(Which::Feed) else { return };
    let p = Which::Feed;
    let open_id = OPEN_FEED.with(|f| f.id);
    if feed.id != open_id || (!FEED_LOADED.get() && !FEED_LOADING.get()) {
        let same = feed.id == open_id;
        OPEN_FEED.with(|f| *f = feed.clone());
        if !same {
            selection_stop(p);
            data(p, |d| {
                d.episodes.clear();
                d.shown.clear();
                d.filter = Filter::All;
                d.menu_shown = -1;
                d.resume = None;
            });
            FEED_LOADED.set(false);
            FEED_MORE.set(false);
            feed_hero_load();
        }
        w.page_title.text(&if feed.title.is_empty() { tr("podcasts") } else { feed.title.clone() });
        podcastpage::set_browsing(feed);
        feed_request(podcastpage::FEED_STEP, needs_info(feed));
        refill(p, false);
    } else {
        // The same podcast again: whatever this record knows that the page
        // does not.
        let new_image = OPEN_FEED.with(|f| {
            if f.author.is_empty() && !feed.author.is_empty() {
                f.author = feed.author.clone();
            }
            let new_image = f.image.is_empty() && !feed.image.is_empty();
            if new_image {
                f.image = feed.image.clone();
            }
            if feed.episode_count > 0 {
                f.episode_count = feed.episode_count;
            }
            new_image
        });
        if new_image {
            feed_hero_load();
        }
        podcastpage::set_browsing(&open_feed_copy());
        // Opened again, from its top.
        w.page.scroll_to_y(0, false);
        window_update(p);
    }
    switcher::switch_screen(w.screen);
}

// ---------------------------------------------------------------------------
// building
// ---------------------------------------------------------------------------

fn filter_clicked(p: Which, filter: Filter) {
    if switcher::back_drag_active() {
        return;
    }
    data(p, |d| d.filter = filter);
    refill(p, false);
    if p == Which::Card {
        titles_start();
    }
}

fn corner_clicked(p: Which) {
    if switcher::back_drag_active() {
        return;
    }
    if p == Which::Card {
        set_oldest_first(!oldest_first());
        refill(p, false);
        return;
    }
    let feed = open_feed_copy();
    if feed.id <= 0 {
        return;
    }
    if podcastsubs::is_followed(feed.id) {
        podcastsubs::unfollow(feed.id);
        gui::notify_popup(&tr("podcast_no_longer_following"));
    } else {
        podcastsubs::follow(&feed);
        gui::notify_popup(&tr("podcast_now_following"));
    }
    refresh_corner(p);
}

fn online_clicked() {
    let show = OPEN_SHOW.with(|s| s.clone());
    if show.feed_id <= 0 {
        return;
    }
    open_feed(&Feed { id: show.feed_id, title: show_name(&show), ..Default::default() });
}

fn plain_button(parent: Obj, size: i32) -> Obj {
    let b = Obj::button(parent);
    b.size(size, size);
    b.style_bg_opa(OPA_TRANSP, 0);
    b.style_border_width(0, 0);
    b.style_shadow_width(0, 0);
    b.style_pad_all(0, 0);
    b
}

fn bare(parent: Obj) -> Obj {
    let o = Obj::new_obj(parent);
    o.remove_style_all();
    o.scrollable(false);
    o.event_bubble(true);
    o
}

fn build_row(p: Which, slot: usize, body: Obj, width: i32) -> RowW {
    let button = Obj::button(body);
    button.size(width, EP_ROW_HEIGHT);
    button.add_style(&STYLE_CARD, 0);
    button.add_style(&STYLE_CARD_PRESSED, LV_STATE_PRESSED);
    button.style_radius(12, 0);
    button.style_border_width(0, 0);
    button.style_shadow_width(0, 0);
    button.style_pad_left(12, 0);
    button.style_pad_right(4, 0);
    button.style_pad_ver(0, 0);
    button.style_pad_column(10, 0);
    button.scrollable(false);
    button.hidden(true);
    button.flex_flow(LV_FLEX_FLOW_ROW);
    button.flex_align(LV_FLEX_ALIGN_START, LV_FLEX_ALIGN_CENTER, LV_FLEX_ALIGN_CENTER);
    button.event_bubble(true);
    button.on(LV_EVENT_CLICKED, move |_| row_clicked(p, slot));
    button.on(LV_EVENT_LONG_PRESSED, move |_| row_long(p, slot));

    // Where the episode stands: a dot never started, a ring part heard, a tick
    // heard to the end.
    let status = bare(button);
    status.size(STATUS_BOX, STATUS_BOX);

    let dot = bare(status);
    dot.size(12, 12);
    dot.style_radius(RADIUS_CIRCLE, 0);
    dot.style_bg_opa(OPA_COVER, 0);
    dot.style_bg_color(theme().accent, 0);
    dot.center();

    let arc = Obj::arc(status);
    arc.size(24, 24);
    arc.center();
    unsafe {
        lv_arc_set_rotation(arc.raw(), 270 as _);
        lv_arc_set_bg_angles(arc.raw(), 0 as _, 360 as _);
        lv_arc_set_range(arc.raw(), 0 as _, 100 as _);
    }
    arc.remove_style(None, LV_PART_KNOB);
    arc.style_arc_width(4, LV_PART_MAIN);
    arc.style_arc_width(4, LV_PART_INDICATOR);
    arc.style_arc_color(theme().surface_pressed, LV_PART_MAIN);
    arc.style_arc_color(theme().accent, LV_PART_INDICATOR);
    arc.style_pad_all(0, 0);
    arc.clickable(false);
    arc.event_bubble(true);

    let check = Obj::image(status);
    check.src(&*ICON_CHECK_SMALL);
    check.style_image_recolor(lv::hex(GREEN), 0);
    check.style_image_recolor_opa(OPA_COVER, 0);
    check.center();
    check.event_bubble(true);

    let texts = bare(button);
    texts.flex_grow(1);
    texts.height(SIZE_CONTENT);
    texts.style_pad_row(6, 0);
    texts.flex_flow(LV_FLEX_FLOW_COLUMN);

    let title = Obj::label(texts);
    title.long_mode(LV_LABEL_LONG_MODE_DOTS);
    title.width(lv::pct(100));
    title.height(font::ui22().line_height());
    title.add_style(&STYLE_TEXT, 0);
    title.style_text_font(font::ui22(), 0);

    let detail = Obj::label(texts);
    detail.long_mode(LV_LABEL_LONG_MODE_DOTS);
    detail.width(lv::pct(100));
    detail.height(font::ui18().line_height());
    detail.add_style(&STYLE_TEXT_DIM, 0);
    detail.style_text_font(font::ui18(), 0);

    let bar = Obj::bar(texts);
    bar.size(lv::pct(100), 5);
    bar.bar_range(0, 1000);
    bar.style_bg_color(theme().surface_pressed, LV_PART_MAIN);
    bar.style_bg_opa(OPA_COVER, LV_PART_MAIN);
    bar.style_bg_color(theme().accent, LV_PART_INDICATOR);
    bar.style_radius(RADIUS_CIRCLE, LV_PART_MAIN);
    bar.style_radius(RADIUS_CIRCLE, LV_PART_INDICATOR);
    bar.event_bubble(true);

    let menu_btn = plain_button(button, 44);
    menu_btn.on(LV_EVENT_CLICKED, move |_| {
        let index = data(p, |d| d.row_index[slot]);
        if let Some(btn) = widgets(p).map(|w| w.rows[slot].menu_btn) {
            open_menu(p, btn, index);
        }
    });
    let dots = Obj::image(menu_btn);
    dots.src(&*ICON_ELLIPSIS_VERTICAL);
    dots.add_style(&STYLE_ICON, 0);
    dots.style_image_recolor_opa(OPA_COVER, 0);
    dots.center();

    let mark = Obj::image(button);
    mark.src(&*ICON_CHECK);
    mark.add_style(&STYLE_ICON, 0);
    mark.style_image_recolor_opa(OPA_COVER, 0);
    unsafe { lv_obj_set_style_margin_right(mark.raw(), 6, 0) };
    mark.clickable(false);
    mark.event_bubble(true);
    mark.hidden(true);

    RowW { button, dot, arc, check, title, detail, bar, menu_btn, mark }
}

// The colours set by hand, again after a theme or accent change.
fn repaint() {
    let t = theme();
    for p in [Which::Card, Which::Feed] {
        let Some(w) = widgets(p) else { continue };
        for r in &w.rows {
            r.dot.style_bg_color(t.accent, 0);
            r.arc.style_arc_color(t.surface_pressed, LV_PART_MAIN);
            r.arc.style_arc_color(t.accent, LV_PART_INDICATOR);
            r.bar.style_bg_color(t.surface_pressed, LV_PART_MAIN);
            r.bar.style_bg_color(t.accent, LV_PART_INDICATOR);
        }
        w.resume_btn.style_bg_color(t.accent, 0);
        paint_pills(p);
    }
}

// The states again, after the player has moved one: the list itself, its
// order and its titles stay as they are.
fn states_refresh(p: Which) {
    let revision = podcaststate::revision();
    data(p, |d| d.states_seen = revision);
    if p == Which::Feed {
        feed_read_states();
    } else {
        let heard = heard_read(&OPEN_SHOW.with(|s| s.folder.clone()));
        data(p, |d| {
            for e in d.episodes.iter_mut() {
                let h = heard_find(&heard, &e.path);
                take_heard(e, h);
            }
            card_find_resume(d);
        });
    }
    refill(p, true);
}

// Once a second while a page is in sight: the player sits over it as a sheet,
// and closing the sheet does not load the page again.
fn states_watch() {
    let active = lv::screen_active();
    let p = if screen() == Some(active) {
        Which::Card
    } else if feed_screen() == Some(active) {
        Which::Feed
    } else {
        return;
    };
    if player::sheet_is_open() || data(p, |d| d.episodes.is_empty()) {
        return;
    }
    if podcaststate::revision() != data(p, |d| d.states_seen) {
        states_refresh(p);
    }
}

fn card_loaded() {
    let p = Which::Card;
    selection_stop(p);
    let revision = podcaststate::revision();
    data(p, |d| d.states_seen = revision);
    // Read again on every visit: an episode heard in the player meanwhile has
    // moved on.
    card_read();
    if data(p, |d| d.episodes.is_empty()) {
        return_to_section();
        return;
    }
    refill(p, true);
    titles_start();
}

fn card_unloaded() {
    selection_stop(Which::Card);
    TITLES_GENERATION.fetch_add(1, Ordering::SeqCst);
}

fn feed_loaded_screen() {
    let p = Which::Feed;
    let feed = open_feed_copy();
    if !FEED_LOADED.get() && !FEED_LOADING.get() && feed.id > 0 {
        feed_request(podcastpage::FEED_STEP, needs_info(&feed));
        refill(p, false);
        return;
    }
    if data(p, |d| !d.episodes.is_empty()) {
        states_refresh(p);
    } else {
        refresh_corner(p);
    }
}

/// Opens a show's page.
pub fn open(show: &Show) {
    let Some(w) = widgets(Which::Card) else { return };
    let p = Which::Card;
    let (same, same_first) = OPEN_SHOW.with(|s| (s.folder == show.folder, s.first == show.first));
    if !same {
        data(p, |d| d.filter = Filter::Unheard);
        w.page.scroll_to_y(0, false);
    }
    let same_cover = same && same_first && data(p, |d| d.hero_image.is_some());
    OPEN_SHOW.with(|s| *s = show.clone());
    w.page_title.text(&show_name(show));
    if !same_cover {
        card_hero_load();
    }
    switcher::switch_screen(w.screen);
}

fn build_page(p: Which, cfg: &GuiConfig) -> Widgets {
    let feed = p == Which::Feed;
    let screen = Obj::screen();
    screen.add_style(&STYLE_SCREEN, 0);
    let page_title = settingsrow::title(screen, cfg, "podcasts");
    settingsrow::title_corner_slots(Some(page_title), cfg, 1);

    // Sort on the card; follow on the catalogue.
    let corner_btn = plain_button(screen, 56);
    corner_btn.align(LV_ALIGN_TOP_RIGHT, -cfg.padding, cfg.padding + cfg.top_bar_height);
    corner_btn.on(LV_EVENT_CLICKED, move |_| corner_clicked(p));
    let corner_icon = Obj::image(corner_btn);
    corner_icon.src(if feed { &*ICON_STAR } else { &*ICON_SORT_DATE_NEW });
    corner_icon.add_style(&STYLE_ICON, 0);
    corner_icon.center();

    // In the same place while choosing: the cross that ends it.
    let sel_close_btn = plain_button(screen, 56);
    sel_close_btn.align(LV_ALIGN_TOP_RIGHT, -cfg.padding, cfg.padding + cfg.top_bar_height);
    sel_close_btn.on(LV_EVENT_CLICKED, move |_| selection_stop(p));
    let close_icon = Obj::image(sel_close_btn);
    close_icon.src(&*ICON_CLOSE);
    close_icon.add_style(&STYLE_ICON, 0);
    close_icon.style_image_recolor_opa(OPA_COVER, 0);
    close_icon.center();
    sel_close_btn.hidden(true);

    let top = settingsrow::content_top(cfg);
    let width = cfg.screen_width - 2 * cfg.padding;

    let page = Obj::new_obj(screen);
    page.size(lv::pct(100), cfg.screen_height - top);
    page.align(LV_ALIGN_TOP_LEFT, 0, top);
    page.style_bg_opa(OPA_TRANSP, 0);
    page.style_border_width(0, 0);
    page.style_radius(0, 0);
    page.style_pad_hor(cfg.padding, 0);
    page.style_pad_top(0, 0);
    page.style_pad_bottom(cfg.padding, 0);
    page.style_pad_gap(14, 0);
    page.scroll_dir(LV_DIR_VER);
    page.flex_flow(LV_FLEX_FLOW_COLUMN);
    page.on(LV_EVENT_SCROLL, move |_| {
        window_update(p);
        feed_maybe_more(p);
    });

    // The cover, and what the podcast holds.
    let hero = bare(page);
    hero.size(width, HERO_COVER);
    hero.style_pad_column(16, 0);
    hero.flex_flow(LV_FLEX_FLOW_ROW);
    hero.flex_align(LV_FLEX_ALIGN_START, LV_FLEX_ALIGN_CENTER, LV_FLEX_ALIGN_CENTER);

    let hero_cover = Obj::image(hero);
    hero_cover.size(HERO_COVER, HERO_COVER);
    hero_cover.inner_align(LV_IMAGE_ALIGN_CENTER);
    hero_cover.style_radius(10, 0);
    hero_cover.style_clip_corner(true, 0);
    hero_cover.event_bubble(true);
    hero_placeholder(hero_cover);

    let texts = bare(hero);
    texts.flex_grow(1);
    texts.height(SIZE_CONTENT);
    texts.style_pad_row(8, 0);
    texts.flex_flow(LV_FLEX_FLOW_COLUMN);

    let hero_author = feed.then(|| {
        let a = Obj::label(texts);
        a.long_mode(LV_LABEL_LONG_MODE_DOTS);
        a.width(lv::pct(100));
        a.style_max_height(2 * font::ui18().line_height(), 0);
        a.add_style(&STYLE_TEXT_DIM, 0);
        a.style_text_font(font::ui18(), 0);
        a.text("");
        a
    });

    let hero_counts = Obj::label(texts);
    hero_counts.long_mode(LV_LABEL_LONG_MODE_WRAP);
    hero_counts.width(lv::pct(100));
    hero_counts.add_style(&STYLE_TEXT, 0);
    hero_counts.style_text_font(font::ui20(), 0);
    hero_counts.text("");

    let hero_left = (!feed).then(|| {
        let l = Obj::label(texts);
        l.long_mode(LV_LABEL_LONG_MODE_WRAP);
        l.width(lv::pct(100));
        l.add_style(&STYLE_TEXT, 0);
        l.style_text_font(font::ui20(), 0);
        l.text("");
        l.hidden(true);
        l
    });

    // The big button: the episode left halfway most recently.
    let resume_btn = Obj::button(page);
    resume_btn.size(width, 56);
    resume_btn.style_radius(RADIUS_CIRCLE, 0);
    resume_btn.style_shadow_width(0, 0);
    resume_btn.style_border_width(0, 0);
    resume_btn.style_bg_color(theme().accent, 0);
    resume_btn.style_pad_column(8, 0);
    resume_btn.flex_flow(LV_FLEX_FLOW_ROW);
    resume_btn.flex_align(LV_FLEX_ALIGN_CENTER, LV_FLEX_ALIGN_CENTER, LV_FLEX_ALIGN_CENTER);
    resume_btn.on(LV_EVENT_CLICKED, move |_| resume_clicked(p));
    let play_icon = Obj::image(resume_btn);
    play_icon.src(&*ICON_PLAY_SMALL);
    play_icon.style_image_recolor(lv::WHITE, 0);
    play_icon.style_image_recolor_opa(OPA_COVER, 0);
    let play_label = Obj::label(resume_btn);
    play_label.text(&tr("podcast_resume_listening"));
    play_label.style_text_font(font::ui22(), 0);
    play_label.style_text_color(lv::WHITE, 0);
    resume_btn.hidden(true);

    // The same podcast in the catalogue, when its downloads say which it is.
    let online_row = (!feed).then(|| {
        let (row, _) = settingsrow::add(page, "podcast_all_episodes_online", false, |_| online_clicked());
        row.width(width);
        row.hidden(true);
        row
    });

    let mut tabs = FILTERS[p as usize].with(std::mem::take);
    let bar = tabs.create(page);
    bar.width(width);
    for (tag, filter) in
        [("podcast_filter_unheard", Filter::Unheard), ("podcast_filter_all", Filter::All), ("podcast_filter_heard", Filter::Heard)]
    {
        if let Some(tab) = tabs.add(tag, None) {
            tab.on(LV_EVENT_CLICKED, move |_| filter_clicked(p, filter));
        }
    }
    FILTERS[p as usize].with(|t| *t = tabs);

    // The rows slide over this, which is exactly as tall as the list.
    let body = bare(page);
    body.size(width, 1);
    let rows: Vec<RowW> = (0..EP_ROW_POOL).map(|slot| build_row(p, slot, body, width)).collect();
    let rows: [RowW; EP_ROW_POOL] = rows.try_into().unwrap_or_else(|_| unreachable!());

    let (more_spinner, loader) = if feed {
        // Under the rows, in the middle.
        let more = bare(page);
        more.size(width, SIZE_CONTENT);
        more.flex_flow(LV_FLEX_FLOW_ROW);
        more.flex_align(LV_FLEX_ALIGN_CENTER, LV_FLEX_ALIGN_CENTER, LV_FLEX_ALIGN_CENTER);
        spinner::create(more, &ICON_LOADER_SMALL);
        more.hidden(true);

        let loader = spinner::create(screen, &ICON_LOADER_BIG);
        loader.align(LV_ALIGN_TOP_MID, 0, top + HERO_COVER + 180);
        loader.hidden(true);
        (Some(more), Some(loader))
    } else {
        (None, None)
    };

    let empty_label = Obj::label(page);
    empty_label.long_mode(LV_LABEL_LONG_MODE_WRAP);
    empty_label.width(width);
    empty_label.style_text_align(LV_TEXT_ALIGN_CENTER, 0);
    empty_label.add_style(&STYLE_TEXT_DIM, 0);
    empty_label.style_text_font(font::ui22(), 0);
    empty_label.hidden(true);

    // What acts on the chosen episodes, a disc in the bottom right corner as
    // on the library lists: red for deleting them from the card, the accent
    // for downloading them.
    let sel_action_btn = Obj::button(screen);
    sel_action_btn.size(SEL_FAB_SIZE, SEL_FAB_SIZE);
    sel_action_btn.style_radius(RADIUS_CIRCLE, 0);
    if feed {
        sel_action_btn.add_style(&STYLE_ACCENT_BG, 0);
    } else {
        sel_action_btn.style_bg_color(lv::rgb(224, 27, 36), 0);
        sel_action_btn.style_bg_color(lv::rgb(192, 28, 40), LV_STATE_PRESSED);
    }
    sel_action_btn.style_bg_opa(OPA_COVER, 0);
    sel_action_btn.style_border_width(0, 0);
    sel_action_btn.style_shadow_width(0, 0);
    sel_action_btn.style_pad_all(0, 0);
    sel_action_btn.align(LV_ALIGN_BOTTOM_RIGHT, -cfg.padding - 6, -cfg.padding - 6);
    sel_action_btn.on(LV_EVENT_CLICKED, move |_| sel_action(p));
    let action_icon = Obj::image(sel_action_btn);
    action_icon.src(if feed { &*ICON_DOWNLOAD } else { &*ICON_TRASH });
    action_icon.style_image_recolor(lv::WHITE, 0);
    action_icon.style_image_recolor_opa(OPA_COVER, 0);
    action_icon.center();
    sel_action_btn.hidden(true);

    switcher::attach_back_gesture(Some(screen));
    switcher::attach_back_gesture(Some(page));
    player::sheet_attach_drag(page, true);
    player::sheet_attach_drag(screen, true);

    Widgets {
        screen,
        page_title,
        page,
        hero_cover,
        hero_author,
        hero_counts,
        hero_left,
        resume_btn,
        online_row,
        body,
        more_spinner,
        loader,
        empty_label,
        corner_btn,
        corner_icon,
        sel_close_btn,
        sel_action_btn,
        rows,
    }
}

/// The card's page.
pub fn screen() -> Option<Obj> {
    widgets(Which::Card).map(|w| w.screen)
}

/// The catalogue's page.
pub fn feed_screen() -> Option<Obj> {
    widgets(Which::Feed).map(|w| w.screen)
}

pub fn init(cfg: &GuiConfig) {
    PADDING.set(cfg.padding);
    let card = build_page(Which::Card, cfg);
    WIDGETS[Which::Card as usize].set(Some(card));
    card.screen.on(LV_EVENT_SCREEN_LOADED, |_| card_loaded());
    card.screen.on(LV_EVENT_SCREEN_UNLOADED, |_| card_unloaded());

    let feed = build_page(Which::Feed, cfg);
    WIDGETS[Which::Feed as usize].set(Some(feed));
    feed.screen.on(LV_EVENT_SCREEN_LOADED, |_| feed_loaded_screen());
    feed.screen.on(LV_EVENT_SCREEN_UNLOADED, |_| selection_stop(Which::Feed));

    theme::register_refresh(repaint);
    pagetimer::bind(Timer::new(1000, |_| states_watch()), card.screen, Some(feed.screen));
    let hero = Timer::new(100, hero_poll);
    hero.pause();
    HERO_TIMER.set(Some(hero));
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn dates_and_titles() {
        assert_eq!(date_parts("2026-10-05 Episode.mp3"), Some((2026, 10, 5)));
        assert_eq!(date_parts("20261005_x.mp3"), Some((2026, 10, 5)));
        assert_eq!(date_parts("2026-1005 x"), None);
        assert_eq!(date_parts("1890-10-05"), None);
        assert_eq!(date_parts("Episode 1.mp3"), None);
        assert_eq!(name_title("/sd/Podcast/Show/2026-10-05 - The Title.mp3"), "The Title");
        assert_eq!(name_title("/sd/Podcast/Show/Plain name.ogg"), "Plain name");
        assert!(is_sidecar_name("a.mp3.TAGS"));
        assert!(!is_sidecar_name(".tags"));
    }

    #[test]
    fn minutes_and_order() {
        assert_eq!(format_minutes(10.0), "1 min");
        assert_eq!(format_minutes(45.0 * 60.0), "45 min");
        assert_eq!(format_minutes(125.0 * 60.0), "2 h 05 min");
        let mut v = vec![
            Ep { path: "a".into(), when: 1, ..Default::default() },
            Ep { path: "b".into(), when: 3, ..Default::default() },
            Ep { path: "c".into(), when: 1, ..Default::default() },
        ];
        v.sort_by(episode_cmp_new);
        assert_eq!(v.iter().map(|e| e.path.as_str()).collect::<Vec<_>>(), ["b", "c", "a"]);
        let mut shows = vec![
            Show { name: String::new(), ..Default::default() },
            Show { name: "beta".into(), ..Default::default() },
            Show { name: "Alpha".into(), ..Default::default() },
        ];
        shows.sort_by(show_cmp);
        assert_eq!(shows.iter().map(|s| s.name.as_str()).collect::<Vec<_>>(), ["Alpha", "beta", ""]);
    }

    #[test]
    fn filter_and_resume() {
        let mut d = Data::new();
        d.episodes = vec![
            Ep { path: "a".into(), played: true, ..Default::default() },
            Ep { path: "b".into(), position: 30.0, touched: 5, ..Default::default() },
            Ep { path: "c".into(), position: 60.0, touched: 9, ..Default::default() },
        ];
        d.filter = Filter::Unheard;
        apply_filter(&mut d, false);
        assert_eq!(d.shown, [1, 2]);
        d.filter = Filter::All;
        apply_filter(&mut d, true);
        assert_eq!(d.shown, [2, 1, 0]);
        card_find_resume(&mut d);
        assert_eq!(d.resume.map(|r| r.path), Some("c".to_string()));
    }

    #[test]
    fn smoke() {
        crate::testutil::with_lvgl(|| {
            let cfg = GuiConfig { screen_width: 480, screen_height: 800, padding: 16, top_bar_height: 40, sd_root_path: String::new() };
            init(&cfg);
            assert!(screen().is_some());
            // The card's page with no card goes back, which needs the shell:
            // the catalogue's page instead.
            let f = feed_screen().expect("built");
            f.send_event(LV_EVENT_SCREEN_LOADED, std::ptr::null_mut());
            refill(Which::Card, false);
            refill(Which::Feed, false);
        });
    }
}
