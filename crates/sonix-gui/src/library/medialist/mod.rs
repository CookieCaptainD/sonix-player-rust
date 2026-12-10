//! The library index pages (medialist.c): one screen for name lists (albums,
//! artists, album artists, genres), one for one artist's or one genre's
//! records, and one for track lists (all tracks, and the tracks of whatever
//! was tapped). A screen each rather than one reused, so the back chevron
//! walks artists -> that artist's albums -> the album's tracks and back out
//! again the way it should.
//!
//! Rows are a fixed pool windowed over the scroll position, the same technique
//! as the file browser, and the data is windowed with them: the page holds the
//! row ids the list is made of (four bytes each) and reads a bandful of actual
//! rows back as the viewport moves, so the library has no size ceiling.
//!
//! Split by subject: this file (settings, the panels, opening and stepping
//! back), `model` (reading rows, where a row sits), `rows` (the row pool,
//! artwork, the playing mark), `select` (selection mode), `index` (the A-Z
//! strip), `menus` (the corner buttons, reordering, the row menu) and `head`
//! (one album: its head, its discs, the page in the sleeve's colours).

mod head;
mod index;
mod menus;
mod model;
mod rows;
mod select;

use crate::lv::{self, sys::*, Obj, Style, Timer, Ui, UiRef};
use crate::nowplaying::cover::CoverImage;
use crate::nowplaying::{coverloader, player};
use crate::screens;
use crate::shell::filterbar::{self, FilterBar};
use crate::shell::gui::{self, GuiConfig};
use crate::shell::icons::*;
use crate::shell::theme::{self, STYLE_SCREEN};
use crate::shell::{settingsrow, switcher};
use sonix_system::core::config;
use sonix_system::core::lang::tr;
use sonix_system::library::library::{self, Filter, Index, List, Order, Row, INDEX_BUCKETS};

// ---------------------------------------------------------------------------
// Geometry and limits
// ---------------------------------------------------------------------------

// The exact geometry of the file browser's rows, so the two lists are twins.
const ROW_HEIGHT: i32 = 100;
const ROW_GAP: i32 = 8;
const ROW_PITCH: i32 = ROW_HEIGHT + ROW_GAP;
const ROW_RADIUS: i32 = 12;
const ROW_PAD: i32 = 14;
const THUMB_SIZE: i32 = 72;
const QUALITY_GAP: i32 = 4; // between a title and the badge under it
const ROW_POOL: usize = 12;

/// How many rows are held in RAM for a query-backed list: the twelve on
/// screen plus enough either side that a flick does not fetch on every frame.
const WINDOW_ROWS: usize = 48;

// The now-playing mark: a short rounded bar down the left edge of the row,
// INSIDE the row's left padding, so nothing on the row moves to make space.
const PLAYMARK_WIDTH: i32 = 6;
const PLAYMARK_HEIGHT: i32 = 52;
const PLAYMARK_INSET: i32 = 4; // from the row's left edge

// Where in the coverloader's slot table each pool lives (the browser owns
// 0..9; see coverloader.rs).
const SLOT_BASE_NAMES: usize = 12;
const SLOT_BASE_TRACKS: usize = 24;
const SLOT_BASE_ARTIST_ALBUMS: usize = 72;

/// A hard ceiling on how many rows are copied into RAM, for the one kind of
/// list that still copies them: a playlist handed in as an array of paths. A
/// query-backed list has no ceiling.
const MAX_ENTRIES: usize = 20000;

// The corner buttons on the title row. Four is the most that ever show at
// once: selection mode's queue, star-plus, list-plus and close.
const CORNER_BUTTON_SIZE: i32 = 56;
const CORNER_GAP: i32 = 4;
const CORNER_MAX_BUTTONS: i32 = 4;

// How often finished artwork is collected while any is pending.
const THUMB_POLL_MS: u32 = 150;
const HEAD_POLL_MS: u32 = 30;

/// The bin's red disc in selection mode.
const DELETE_FAB_SIZE: i32 = 72;

/// Inside a record of more than one disc, a heading above the first track of
/// each: "Disc 2". This is the height it adds above that track's row.
const DISC_HEAD_PITCH: i32 = 44;
/// The gap between a heading and the row under it.
const DISC_HEAD_BELOW: i32 = 12;
/// More changes of disc than this is not a box set but tags in disarray.
const DISC_HEAD_MAX: usize = 64;
/// An album with more tracks than this is somebody's "Unknown album" holding
/// half the card: it gets neither headings nor track numbers.
const ALBUM_PLACES_MAX: i32 = 3000;

// The head an album's page opens with in the alternative layout.
const HEAD_COVER_SIZE: i32 = 300;
const HEAD_GAP: i32 = 24; // between the head and the first row (or heading)
const HEAD_TITLE_LINES: i32 = 2;
// Shuffle, play and a track into the queue, under the year.
const HEAD_BTN_SIDE: i32 = 56;
const HEAD_PLAY_HEIGHT: i32 = 56;
const HEAD_PLAY_PAD: i32 = 40; // what the pill keeps either side of its word
const HEAD_BTN_GAP: i32 = 20;

// Behind selection mode's buttons, while the head's cover can be under them.
const SEL_BLUR_RADIUS: i32 = 18;
const SEL_BLUR_PAD: i32 = 6;

// The page in the sleeve's colour: one of the sleeve's colours, at the
// brightness of the sleeve as a whole pushed away from the middle, so the ink
// is never on a grey of its own colour.
const TINT_LIGHT_FROM: i32 = crate::nowplaying::cover::PAGE_LIGHT_FROM; // a sleeve this bright makes a light page
const TINT_LIGHT_MIN: i32 = 180;
const TINT_LIGHT_MAX: i32 = 225;
const TINT_DARK_MIN: i32 = 28;
const TINT_DARK_MAX: i32 = 90;
const TINT_SAT_MAX: i32 = 176; // the most saturation a page keeps, out of 256
/// The track number that takes the place of the cover in that layout.
const TRACKNO_WIDTH: i32 = 44;

/// A list a panel showed before the one on it now, kept for the step back.
const PANEL_BACK_DEPTH: usize = 6;

// ---------------------------------------------------------------------------
// "Show artist": which lists carry the artist under the title
// ---------------------------------------------------------------------------

pub const MEDIALIST_ARTIST_TRACKS: i32 = 1;
pub const MEDIALIST_ARTIST_ALBUMS: i32 = 2;
pub const MEDIALIST_ARTIST_GENRES: i32 = 4;
pub const MEDIALIST_ARTIST_FAVOURITES: i32 = 8;
pub const MEDIALIST_ARTIST_PLAYLISTS: i32 = 16;
pub const MEDIALIST_ARTIST_ALL: i32 = MEDIALIST_ARTIST_TRACKS
    | MEDIALIST_ARTIST_ALBUMS
    | MEDIALIST_ARTIST_GENRES
    | MEDIALIST_ARTIST_FAVOURITES
    | MEDIALIST_ARTIST_PLAYLISTS;

// ---------------------------------------------------------------------------
// The three panels
// ---------------------------------------------------------------------------

/// Name lists: where a walk starts.
const NAMES: usize = 0;
/// Track lists: always the last level.
const TRACKS: usize = 1;
/// One artist's (or genre's, or year's) records: the middle level, on a
/// screen of its own so it can sit between the artist list and an album.
const ALBUMS: usize = 2;
const PANELS: [usize; 3] = [NAMES, TRACKS, ALBUMS];

/// One pooled row's widgets.
#[derive(Clone, Copy)]
struct RowW {
    button: Obj,
    icon: Obj,
    number: Option<Obj>, // the track number in the album head layout; track rows only
    label: Obj,
    detail: Obj,           // the line under the title: the badge and the artist
    quality: Option<Obj>,  // ...the badge, on track rows
    artist: Obj,           // ...and the artist, where "Show artist" asks for it
    menu_btn: Option<Obj>, // the ellipsis on track rows
    chevron: Option<Obj>,  // the chevron on name rows
    check: Obj,            // the tick on a chosen row in selection mode
    playmark: Obj,         // the accent bar on the playing row
}

/// Which list entry a pooled row shows, and its artwork's progress.
#[derive(Clone, Copy)]
struct RowS {
    index: i32,
    thumb_requested: bool,
    thumb_settled: bool,
}

const ROW_IDLE: RowS = RowS { index: -1, thumb_requested: false, thumb_settled: false };

/// The widgets a panel is built with, once.
#[derive(Clone, Copy)]
struct PanelW {
    screen: Obj,
    title_label: Obj,
    list: Obj,  // the scrollable viewport
    body: Obj,  // fixed-height canvas the rows are placed on
    empty: Obj, // "nothing here" message
    corner: Obj,
    funnel_btn: Obj,          // the filter, on every list but a playlist's
    reverse_btn: Option<Obj>, // Favourites: the list reversed (newest first)
    play_btn: Obj,            // circle-play
    sort_btn: Obj,            // A-Z / Z-A, by date, by year
    sort_icon: Obj,
    album_btn: Option<Obj>,   // an artist's tracks grouped by record, and back
    reorder_btn: Option<Obj>, // playlists only: hand-order mode
    head_bar: Option<Obj>,    // behind the heading while the album head is under it
    sel_blur: Option<Obj>,    // behind the corner in selection mode, over the cover
    sel_queue_btn: Obj,
    sel_fav_btn: Obj,
    sel_add_btn: Obj,
    sel_unfav_btn: Obj,  // favourites only
    sel_unlist_btn: Obj, // a playlist only
    sel_close_btn: Obj,
    sel_delete_btn: Option<Obj>, // the red bin, on the lists of tracks
    index_bar: Obj,
    index_hint: Obj,
    index_hint_label: Obj,
}

/// The page in the sleeve's colours.
#[derive(Clone, Copy)]
struct Tint {
    bg: lv_color_t,      // the page
    ink: lv_color_t,     // what is written on it
    dim: lv_color_t,     // ...the quieter lines
    card: lv_color_t,    // a row
    pressed: lv_color_t, // a row under a finger
}

const TINT_NONE: Tint = Tint { bg: lv::BLACK, ink: lv::WHITE, dim: lv::WHITE, card: lv::BLACK, pressed: lv::BLACK };

/// A panel's plain values.
#[derive(Clone, Copy)]
struct PanelC {
    is_tracks: bool,
    slot_base: usize,
    kind: List,
    filter: Filter,
    // What the handle was opened with, to open it again.
    list_order: Order,
    list_desc: bool,
    index_wanted: bool, // whether this KIND of list has a strip at all
    from_paths: bool,   // filled by open_paths: not a query, cannot reorder
    count: i32,
    window_first: i32, // index of window[0]; -1 when nothing is cached
    saved_scroll: i32,
    reordering: bool,
    reorder_moved: bool,
    // One album: the head and the gap under it; 0 with no head.
    head_height: i32,
    head_title_top: i32, // where the head's title starts, from the top of the list
    head_titled: bool,   // the page heading shows the album's name
    head_cover_requested: bool,
    head_cover_settled: bool,
    tinted: bool,
    tint: Tint,
    // The A-Z strip: the row each slot jumps to, top to bottom.
    index_row: [i32; INDEX_BUCKETS],
    index_enabled: bool,
    index_desc: bool,
    index_wanted_at: u32,
    index_hint_at: u32,
    index_press: (i32, i32),
    index_engaged: bool,
    // Selection mode, and which usual corner buttons to bring back after it.
    selecting: bool,
    corner_shown: u32,
    corner_slots: i32,
    rows: [RowS; ROW_POOL],
}

const PANEL_C: PanelC = PanelC {
    is_tracks: false,
    slot_base: 0,
    kind: List::Tracks,
    filter: Filter::None,
    list_order: Order::Default,
    list_desc: false,
    index_wanted: false,
    from_paths: false,
    count: 0,
    window_first: -1,
    saved_scroll: 0,
    reordering: false,
    reorder_moved: false,
    head_height: 0,
    head_title_top: 0,
    head_titled: false,
    head_cover_requested: false,
    head_cover_settled: false,
    tinted: false,
    tint: TINT_NONE,
    index_row: [-1; INDEX_BUCKETS],
    index_enabled: false,
    index_desc: false,
    index_wanted_at: 0,
    index_hint_at: 0,
    index_press: (0, 0),
    index_engaged: false,
    selecting: false,
    corner_shown: 0,
    corner_slots: 0,
    rows: [ROW_IDLE; ROW_POOL],
};

/// One entry of a list handed in as paths.
#[derive(Clone)]
struct Entry {
    name: String,
    path: Option<String>,
}

/// A list a panel showed before the one on it now (see panel_back_guard).
#[derive(Clone)]
struct Step {
    kind: List,
    filter: Filter,
    value: String,
    title: String,
    scroll: i32,
    // Replaced from the player's own menu: the step back reopens the player
    // over it, as leaving any page opened from there does.
    from_player: bool,
}

/// A chosen row: where it was in the list, and what it stands for -- a
/// track's path, a playlist position ("#3"), or the name of an album.
#[derive(Clone)]
struct SelItem {
    index: i32,
    key: String,
}

/// The widgets an album's head is made of, built per album.
#[derive(Clone, Copy)]
struct HeadW {
    head: Obj,
    cover: Obj,
    title: Obj,
    artist: Option<Obj>,
    meta: Option<Obj>,
    buttons: [Obj; 3], // shuffle, play, a track into the queue
}

/// A panel's data. Never borrowed across a call into LVGL.
struct PanelD {
    // A list is either a query -- a handle over its row ids, with the rows
    // read back a windowful at a time -- or paths handed in, kept whole.
    ix: Option<Index>,
    window: Vec<Row>,
    entries: Vec<Entry>,
    // Paths handed in, all of them: `entries` are the ones the filter keeps.
    entries_all: Vec<Entry>,
    // What the filter holds; "" for the whole list.
    query: String,
    // Enough to reload the very same list under a different order.
    filter_value: String,
    // Inside one album: the artist it is credited to, so a track is only
    // credited when its own artist is someone else.
    album_artist: String,
    title: String,
    // The playlist this list came from, empty otherwise: it lets the ellipsis
    // offer to take a track out of the list rather than put it in another.
    playlist: String,
    // Which list is loaded (kind|filter|value), so reopening the same list
    // puts the user back where they were.
    signature: String,
    // The lists this one replaced on the same screen, newest last.
    back: Vec<Step>,
    sel: Vec<SelItem>,
    // One album: the first row of each disc, which disc it begins, and the
    // heading above it.
    disc_first: Vec<i32>,
    disc_no: Vec<u16>,
    disc_heads: Vec<Obj>,
    // Each row's track number in the head layout; None otherwise.
    track_no: Option<Vec<u16>>,
    head: Option<HeadW>,
    head_image: Option<CoverImage>,
    // The pooled rows' artwork and the file each picture (or request) is of.
    thumbs: Vec<Option<CoverImage>>,
    thumb_path: Vec<String>,
}

impl PanelD {
    const fn new() -> PanelD {
        PanelD {
            ix: None,
            window: Vec::new(),
            entries: Vec::new(),
            entries_all: Vec::new(),
            query: String::new(),
            filter_value: String::new(),
            album_artist: String::new(),
            title: String::new(),
            playlist: String::new(),
            signature: String::new(),
            back: Vec::new(),
            sel: Vec::new(),
            disc_first: Vec::new(),
            disc_no: Vec::new(),
            disc_heads: Vec::new(),
            track_no: None,
            head: None,
            head_image: None,
            thumbs: Vec::new(),
            thumb_path: Vec::new(),
        }
    }
}

static PW: [Ui<Option<PanelW>>; 3] = [Ui::new(None), Ui::new(None), Ui::new(None)];
static PC: [Ui<PanelC>; 3] = [Ui::new(PANEL_C), Ui::new(PANEL_C), Ui::new(PANEL_C)];
static PD: UiRef<[PanelD; 3]> = UiRef::new([PanelD::new(), PanelD::new(), PanelD::new()]);
static ROWS: UiRef<[Vec<RowW>; 3]> = UiRef::new([Vec::new(), Vec::new(), Vec::new()]);
static CFG: UiRef<Option<GuiConfig>> = UiRef::new(None);
static THUMB_TIMER: Ui<Option<Timer>> = Ui::new(None);
static STYLE_ROW: Style = Style::new();
static STYLES_READY: Ui<bool> = Ui::new(false);

fn pw(p: usize) -> Option<PanelW> {
    PW[p].get()
}
fn set_pw(p: usize, f: impl FnOnce(&mut PanelW)) {
    if let Some(mut w) = PW[p].get() {
        f(&mut w);
        PW[p].set(Some(w));
    }
}
fn pc(p: usize) -> PanelC {
    PC[p].get()
}
fn pc_mut(p: usize, f: impl FnOnce(&mut PanelC)) {
    let mut c = PC[p].get();
    f(&mut c);
    PC[p].set(c);
}
/// The panel's data, for a closure that does not call LVGL.
fn pd<R>(p: usize, f: impl FnOnce(&mut PanelD) -> R) -> R {
    PD.with(|d| f(&mut d[p]))
}
fn roww(p: usize, i: usize) -> Option<RowW> {
    ROWS.with(|r| r[p].get(i).copied())
}
fn rs(p: usize, i: usize) -> RowS {
    pc(p).rows[i]
}
fn set_rs(p: usize, i: usize, f: impl FnOnce(&mut RowS)) {
    pc_mut(p, |c| f(&mut c.rows[i]));
}
fn cfg() -> GuiConfig {
    CFG.with(|c| c.clone()).unwrap_or(GuiConfig { screen_width: 480, screen_height: 720, padding: 12, top_bar_height: 48, sd_root_path: String::new() })
}
fn built(p: usize) -> bool {
    pw(p).is_some()
}
fn screen_of(p: usize) -> &'static screens::Screen {
    match p {
        NAMES => &screens::MEDIALIST,
        TRACKS => &screens::MEDIALIST_TRACKS,
        _ => &screens::MEDIALIST_ALBUMS,
    }
}
fn show_if(o: Option<Obj>, on: bool) {
    if let Some(o) = o {
        o.hidden(!on);
    }
}
/// The player's sheet, the page the queue and the "play" buttons go to.
fn switch_to_player() {
    if let Some(s) = screens::PLAYER.get() {
        switcher::switch_screen(s);
    }
}

// ---------------------------------------------------------------------------
// Settings
//
// Read on first use rather than in init(): the music settings page is built
// before it, so a switch built from these at init time would show the default
// rather than what the user chose, and then write that default back the first
// time it was touched.
// ---------------------------------------------------------------------------

/// Whether an artist opens as a list of their records. On by default: an
/// artist with a dozen albums is a dozen rows this way and four hundred the
/// other.
static ALBUM_VIEW: Ui<bool> = Ui::new(true);
/// Whether a track row wears its quality badge. Off by default: a library of
/// mp3s would wear the same badge all the way down.
static QUALITY_BADGES: Ui<bool> = Ui::new(false);
/// "Go to the current track". Off by default.
static GO_TO_CURRENT: Ui<bool> = Ui::new(false);
/// "Allow deleting tracks". Off by default.
static ALLOW_DELETE: Ui<bool> = Ui::new(false);
/// "Show artist", on the lists ARTIST_LISTS picks out (MEDIALIST_ARTIST_*
/// bits): off by default, with all of them picked so that switching it on
/// shows something at once.
static SHOW_ARTIST: Ui<bool> = Ui::new(false);
static ARTIST_LISTS: Ui<i32> = Ui::new(MEDIALIST_ARTIST_ALL);
/// "Alternative album view". Off by default.
static ALBUM_HEAD: Ui<bool> = Ui::new(false);
static VIEW_SETTINGS_LOADED: Ui<bool> = Ui::new(false);

fn conf_get(key: &str, fallback: i64) -> i64 {
    config::main().get_int("library", key, fallback)
}

fn conf_set(pairs: &[(&str, i64)]) {
    let mut c = config::main();
    for (k, v) in pairs {
        c.set_int("library", k, *v);
    }
    c.save();
}

fn load_view_settings() {
    if VIEW_SETTINGS_LOADED.replace(true) {
        return;
    }
    ALBUM_VIEW.set(conf_get("album_view", 1) != 0);
    QUALITY_BADGES.set(conf_get("quality_badges", 0) != 0);
    SHOW_ARTIST.set(conf_get("show_artist", 0) != 0);
    GO_TO_CURRENT.set(conf_get("go_to_current", 0) != 0);
    ALBUM_HEAD.set(conf_get("album_head", 0) != 0);
    ALLOW_DELETE.set(conf_get("allow_delete", 0) != 0);
    ARTIST_LISTS.set(conf_get("artist_lists", ARTIST_LISTS.get() as i64) as i32);
}

/// Whether tapping an artist or a genre opens its records or its tracks.
pub fn album_view() -> bool {
    load_view_settings();
    ALBUM_VIEW.get()
}

pub fn set_album_view(on: bool) {
    load_view_settings();
    ALBUM_VIEW.set(on);
    conf_set(&[("album_view", on as i64)]);
}

/// "Go to the current track": the five lists the Music page opens start at
/// the row of whatever is playing.
pub fn go_to_current() -> bool {
    load_view_settings();
    GO_TO_CURRENT.get()
}

pub fn set_go_to_current(on: bool) {
    load_view_settings();
    GO_TO_CURRENT.set(on);
    conf_set(&[("go_to_current", on as i64)]);
}

/// "Allow deleting tracks": the bin among the selection's buttons.
pub fn allow_delete() -> bool {
    load_view_settings();
    ALLOW_DELETE.get()
}

pub fn set_allow_delete(on: bool) {
    load_view_settings();
    ALLOW_DELETE.set(on);
    conf_set(&[("allow_delete", on as i64)]);
}

/// Whether a track row wears a badge saying what it is: lossy, CD, hi-res or
/// DSD.
pub fn quality_badges() -> bool {
    load_view_settings();
    QUALITY_BADGES.get()
}

pub fn set_quality_badges(on: bool) {
    load_view_settings();
    if QUALITY_BADGES.get() == on {
        return;
    }
    QUALITY_BADGES.set(on);
    conf_set(&[("quality_badges", on as i64)]);
    // The rows already bound were bound with the old answer, and row_bind()
    // leaves a row whose index has not moved alone: forgetting their indices
    // makes the switch show on the list behind the settings page.
    if !built(TRACKS) {
        return;
    }
    pc_mut(TRACKS, |c| c.rows.iter_mut().for_each(|r| r.index = -1));
    rows::window_update(TRACKS);
}

/// "Show artist": the artist under the title of each row, on the lists
/// `artist_lists()` picks out.
pub fn show_artist() -> bool {
    load_view_settings();
    SHOW_ARTIST.get()
}

pub fn artist_lists() -> i32 {
    load_view_settings();
    ARTIST_LISTS.get()
}

pub fn set_show_artist(on: bool, lists: i32) {
    load_view_settings();
    if SHOW_ARTIST.get() == on && ARTIST_LISTS.get() == lists {
        return;
    }
    SHOW_ARTIST.set(on);
    ARTIST_LISTS.set(lists);
    conf_set(&[("show_artist", on as i64), ("artist_lists", lists as i64)]);
    // As with the badges: the list behind the settings page shows the change.
    rows::rebind_all_panels();
}

/// "Alternative album view": an album's tracks open under a head with its
/// cover, and the rows carry track numbers instead of covers.
pub fn album_head() -> bool {
    load_view_settings();
    ALBUM_HEAD.get()
}

pub fn set_album_head(on: bool) {
    load_view_settings();
    if ALBUM_HEAD.get() == on {
        return;
    }
    ALBUM_HEAD.set(on);
    conf_set(&[("album_head", on as i64)]);
    head::album_head_changed(on);
}

// ---------------------------------------------------------------------------
// Ordering, remembered
//
// Per list kind, because "Z-A" is a decision about a particular list and not
// a mood: setting Albums to Z-A and finding Artists reversed too would be a
// surprise. Kept as bitmasks so each is one line of config rather than five.
// ---------------------------------------------------------------------------

/// Which lists are reversed, which run by date added, which by release year.
/// A list is by year or by date or by name, never two of them; the direction
/// bit says which way.
#[derive(Clone, Copy, Default, Debug, PartialEq, Eq)]
struct SortMasks {
    desc: u32,
    added: u32,
    year: u32,
    artist: u32,
}

static SORT_DESC: Ui<u32> = Ui::new(0);
static SORT_ADDED: Ui<u32> = Ui::new(0);
static SORT_YEAR: Ui<u32> = Ui::new(0);
static SORT_ARTIST: Ui<u32> = Ui::new(0);
/// The disc button on an artist's own lists: on, an artist opened as a track
/// list opens as their records instead.
static ARTIST_RECORDS: Ui<bool> = Ui::new(false);
/// Favourites reversed: the most recently starred track on top.
static FAV_REVERSED: Ui<bool> = Ui::new(false);

fn masks() -> SortMasks {
    SortMasks { desc: SORT_DESC.get(), added: SORT_ADDED.get(), year: SORT_YEAR.get(), artist: SORT_ARTIST.get() }
}

fn bit(kind: List) -> u32 {
    1u32 << (kind as u32)
}

fn with_bit(mask: u32, kind: List, on: bool) -> u32 {
    if on {
        mask | bit(kind)
    } else {
        mask & !bit(kind)
    }
}

fn sort_is_desc(kind: List) -> bool {
    SORT_DESC.get() & bit(kind) != 0
}
fn sort_is_added(kind: List) -> bool {
    SORT_ADDED.get() & bit(kind) != 0
}
fn sort_is_year(kind: List) -> bool {
    SORT_YEAR.get() & bit(kind) != 0
}
fn sort_is_artist(kind: List) -> bool {
    SORT_ARTIST.get() & bit(kind) != 0
}

fn sort_set_desc(kind: List, desc: bool) {
    SORT_DESC.set(with_bit(SORT_DESC.get(), kind, desc));
    conf_set(&[("sort_desc", SORT_DESC.get() as i64)]);
}
/// All four at once, as the sort menu picks them.
fn set_masks(m: SortMasks) {
    SORT_DESC.set(m.desc);
    SORT_ADDED.set(m.added);
    SORT_YEAR.set(m.year);
    SORT_ARTIST.set(m.artist);
    conf_set(&[
        ("sort_added", m.added as i64),
        ("sort_year", m.year as i64),
        ("sort_artist", m.artist as i64),
        ("sort_desc", m.desc as i64),
    ]);
}

/// The lists that can run by date as well as by name: every track, every
/// record, every artist and every album artist -- the last three by their
/// newest file. Genres have no date worth going by, and a list inside one
/// album or one artist is short enough, and ordered by disc, that a date there
/// would only scramble it.
fn sort_can_date(kind: List, filter: Filter) -> bool {
    matches!(kind, List::Tracks | List::Albums | List::Artists | List::AlbumArtists) && filter == Filter::None
}

/// The lists that can run by release year: every track and every record. An
/// artist has no year of their own.
fn sort_can_year(kind: List, filter: Filter) -> bool {
    matches!(kind, List::Tracks | List::Albums) && filter == Filter::None
}

/// Albums can run by album artist, then release year. Unfiltered albums only.
fn sort_can_artist(kind: List, filter: Filter) -> bool {
    kind == List::Albums && filter == Filter::None
}

/// The order a list is opened with, and whether the handle reads it
/// backwards. Z-A and newest first are the ascending list read backwards; by
/// year the database runs it either way itself, so the rows without a year
/// stay at the end in both.
fn order_for(m: SortMasks, kind: List, filter: Filter) -> (Order, bool) {
    let reversed = m.desc & bit(kind) != 0;
    if sort_can_artist(kind, filter) && m.artist & bit(kind) != 0 {
        (if reversed { Order::ArtistYearDesc } else { Order::ArtistYear }, false)
    } else if sort_can_year(kind, filter) && m.year & bit(kind) != 0 {
        (if reversed { Order::YearDesc } else { Order::Year }, false)
    } else if sort_can_date(kind, filter) && m.added & bit(kind) != 0 {
        (Order::Added, reversed)
    } else {
        (Order::Default, reversed)
    }
}

/// The four flat alphabetical lists, whose direction the user picks.
fn list_sortable(kind: List, filter: Filter) -> bool {
    (kind == List::Tracks && filter == Filter::None)
        || (kind == List::Albums && filter == Filter::None)
        || kind == List::Artists
        || kind == List::AlbumArtists
}

/// How the player's own list of `kind` narrowed by `filter` is ordered right
/// now: what SonixLink follows, so a list on the phone reads in the same order
/// and a track tapped there gets the same queue as here.
pub fn list_order(kind: List, filter: Filter) -> (Order, bool) {
    let (order, desc) = order_for(masks(), kind, filter);
    (order, (list_sortable(kind, filter) && desc) || (kind == List::Favourites && FAV_REVERSED.get()))
}

/// The ordering choices as bits, for the phone to order its own lists by:
/// bit `kind` of `desc_mask` set is that list reversed, of `added_mask` that
/// list by date added.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct SortPrefs {
    pub desc_mask: u32,
    pub added_mask: u32,
    pub artist_by_album: bool,
    pub favourites_reversed: bool,
}

pub fn sort_prefs() -> SortPrefs {
    sort_prefs_of(masks(), FAV_REVERSED.get())
}

fn sort_prefs_of(m: SortMasks, fav_reversed: bool) -> SortPrefs {
    SortPrefs {
        // The app knows names and dates, not years/artist-year: a list the
        // player runs by year or by album artist is described to it as A-Z
        // rather than as a direction it would apply to the names.
        desc_mask: m.desc & !m.year & !m.artist,
        added_mask: m.added,
        // An artist's tracks always run by title now; their records are a
        // page of their own.
        artist_by_album: false,
        favourites_reversed: fav_reversed,
    }
}

// ---------------------------------------------------------------------------
// Stepping back on one screen
// ---------------------------------------------------------------------------

/// Set while a list is reopened by the step back: it is not a step forward,
/// and it comes back where it was scrolled to (STEP_BACK_SCROLL).
static OPENING_STEP_BACK: Ui<bool> = Ui::new(false);
static STEP_BACK_SCROLL: Ui<i32> = Ui::new(-1);
/// What the last open() did to the screen it opened on, for
/// step_back_to_player(): the panel whose list it stacked, or the panel it
/// left showing the same list it already showed.
static LAST_STACKED: Ui<Option<usize>> = Ui::new(None);
static LAST_UNCHANGED: Ui<Option<usize>> = Ui::new(None);
/// Set while the disc button swaps an artist's tracks for their records or
/// back: the new page takes the old one's place instead of going on top.
static OPEN_REPLACING: Ui<bool> = Ui::new(false);
/// Set while a list is reopened under a new ordering: it comes back at the
/// top, not on what is playing.
static REOPENING_RESORTED: Ui<bool> = Ui::new(false);

fn panel_push_step(p: usize) {
    let Some(w) = pw(p) else { return };
    let scroll = w.list.scroll_y();
    let c = pc(p);
    pd(p, |d| {
        if d.back.len() == PANEL_BACK_DEPTH {
            // The oldest goes: past this many the way back is the page before.
            d.back.remove(0);
        }
        d.back.push(Step { kind: c.kind, filter: c.filter, value: d.filter_value.clone(), title: d.title.clone(), scroll, from_player: false });
    });
}

/// Called by open() before the panel takes the new list. A different list
/// opened on the screen already showing stacks the one it replaces; one opened
/// from another screen starts the panel's steps afresh, since the switcher's
/// history is what leads back there. Re-reading the same list, a re-sort and
/// the disc button's swap are not steps.
fn panel_note_step(p: usize, signature: &str) {
    LAST_STACKED.set(None);
    LAST_UNCHANGED.set(None);
    if OPENING_STEP_BACK.get() || OPEN_REPLACING.get() || REOPENING_RESORTED.get() {
        return;
    }
    let Some(w) = pw(p) else { return };
    if lv::screen_active() != w.screen {
        pd(p, |d| d.back.clear());
        return;
    }
    let (empty, same) = pd(p, |d| (d.signature.is_empty(), d.signature == signature));
    if pc(p).from_paths || empty {
        return;
    }
    if same {
        LAST_UNCHANGED.set(Some(p));
        return;
    }
    panel_push_step(p);
    LAST_STACKED.set(Some(p));
}

fn panel_on_screen() -> Option<usize> {
    let active = lv::screen_active();
    PANELS.into_iter().find(|p| pw(*p).is_some_and(|w| w.screen == active))
}

/// Whether the step back stays on this screen; the swipe-back asks before it
/// draws what is underneath.
fn panel_back_peek() -> bool {
    panel_on_screen().is_some_and(|p| pd(p, |d| !d.back.is_empty())) && library::is_open()
}

/// The chevron on a list screen: the list this one replaced comes back first,
/// where it was scrolled to; only with none left does the page go.
fn panel_back_guard() -> bool {
    let Some(p) = panel_on_screen() else { return false };
    if pd(p, |d| d.back.is_empty()) {
        return false;
    }
    if !library::is_open() {
        pd(p, |d| d.back.clear()); // nothing can be reopened without the card
        return false;
    }
    let Some(step) = pd(p, |d| d.back.pop()) else { return false };
    OPENING_STEP_BACK.set(true);
    STEP_BACK_SCROLL.set(step.scroll);
    open(&step.title, step.kind, step.filter, (!step.value.is_empty()).then_some(step.value.as_str()));
    OPENING_STEP_BACK.set(false);
    STEP_BACK_SCROLL.set(-1);
    if step.from_player {
        player::sheet_open(false);
    }
    true
}

/// For the player's menu, right after its open(): true when the list opened on
/// the page already under the player -- in place of another list, or over the
/// same one. The step back then reopens what was there with the player over
/// it, so the caller must not also ask the switcher to return to the player.
pub fn step_back_to_player() -> bool {
    let mut stacked = LAST_STACKED.replace(None);
    let unchanged = LAST_UNCHANGED.replace(None);
    let active = lv::screen_active();
    // The list asked for was already the one on the page under the player:
    // the step back is to that same list, with the player over it.
    if let Some(u) = unchanged.filter(|u| pw(*u).is_some_and(|w| w.screen == active)) {
        panel_push_step(u);
        stacked = Some(u);
    }
    let Some(s) = stacked else { return false };
    if pd(s, |d| d.back.is_empty()) || !pw(s).is_some_and(|w| w.screen == active) {
        return false;
    }
    pd(s, |d| {
        if let Some(last) = d.back.last_mut() {
            last.from_player = true;
        }
    });
    true
}

// ---------------------------------------------------------------------------
// Opening
// ---------------------------------------------------------------------------

/// Loads the list and switches to the right screen. For List::Tracks the
/// filter narrows to one album/artist/genre (Filter::None = all); for the
/// name kinds both filter arguments are ignored.
///
/// A different list opened on the screen already showing -- "Show album"
/// from Favourites, say -- takes the place of the one there, and the chevron
/// brings that one back, where it was scrolled to, before it leaves the page.
pub fn open(title: &str, kind: List, filter: Filter, value: Option<&str>) {
    LAST_STACKED.set(None);
    LAST_UNCHANGED.set(None);

    // Nothing to open without the card: every list here would come up empty,
    // and "scan the library" across it tells the user to do the one thing
    // that cannot work right now.
    if !library::is_open() {
        gui::notify_no_card();
        return;
    }

    // Which of the three screens this list belongs on. Tracks are always the
    // last level; an album list narrowed to one artist or genre is the middle
    // one; everything else is where a walk starts.
    let tracks_like = matches!(kind, List::Tracks | List::Favourites | List::Playlist | List::MostPlayed);
    let artist_albums = kind == List::Albums && matches!(filter, Filter::Artist | Filter::AlbumArtist | Filter::Genre | Filter::Year);
    let p = if tracks_like {
        TRACKS
    } else if artist_albums {
        ALBUMS
    } else {
        NAMES
    };
    let Some(w) = pw(p) else { return };
    let value_s = value.unwrap_or("");

    let signature = format!("{}|{}|{}", kind as i32, filter as i32, value_s);
    panel_note_step(p, &signature);

    // Callers hand an album's value in as its title as well; the heading
    // shows the name.
    let title_shown = library::album_title(title).to_owned();
    let album_artist =
        if kind == List::Tracks && filter == Filter::Album { library::album_artist(value_s).unwrap_or_default() } else { String::new() };
    pc_mut(p, |c| {
        c.kind = kind;
        c.filter = filter;
        c.from_paths = false;
    });
    // Coming back to the very list that was open before? Then put the user
    // back where they left it instead of at the top.
    let same_list = pd(p, |d| {
        // A playlist is a query like any other, and its value is its name --
        // which is also what the ellipsis needs to offer taking a track out.
        d.playlist = if kind == List::Playlist { value_s.to_owned() } else { String::new() };
        d.filter_value = value_s.to_owned();
        d.title = title_shown.clone();
        d.album_artist = album_artist;
        let same = d.signature == signature;
        d.signature = signature;
        same
    });
    w.title_label.text(&title_shown);

    // Which of the corner buttons this list has a use for: an artist's own
    // tracks and records get the disc button that swaps one for the other;
    // the four flat alphabetical lists get the direction switch; Favourites
    // gets its reverse.
    let artist_tracks = kind == List::Tracks && matches!(filter, Filter::Artist | Filter::AlbumArtist);
    let artist_records_page = artist_albums && matches!(filter, Filter::Artist | Filter::AlbumArtist);
    let sortable =
        (kind == List::Tracks && filter == Filter::None) || (kind == List::Albums && !artist_albums) || kind == List::Artists || kind == List::AlbumArtists;
    let want_album = artist_tracks || artist_records_page;
    // The circle-play menu wherever "play all of this" is a question worth
    // asking; not on the name lists, where a row is not a set of tracks.
    let mut want_play = artist_albums
        || (kind == List::Albums && filter == Filter::None)
        || matches!(kind, List::Favourites | List::Playlist | List::MostPlayed)
        || (kind == List::Tracks && matches!(filter, Filter::None | Filter::Artist | Filter::AlbumArtist | Filter::Album));
    // One album under the head: the head's own buttons are the menu's
    // choices, so the corner does not offer them a second time.
    if album_head() && kind == List::Tracks && filter == Filter::Album {
        want_play = false;
    }
    let want_sort = sortable;
    let want_reverse = kind == List::Favourites;
    // A playlist is the only list whose order belongs to the user.
    let want_reorder = kind == List::Playlist;

    // Whatever this panel was showing before, it is not showing it now.
    menus::reorder_stop(p);
    select::selection_stop(p);

    // The same list in another order keeps what the filter holds; any other
    // list starts whole.
    let want_filter = filter_allowed(kind, if kind == List::Playlist { value_s } else { "" });
    if !(REOPENING_RESORTED.get() && same_list && want_filter) {
        filter_reset(p, want_filter);
    }
    let query = pd(p, |d| d.query.clone());

    show_if(w.reorder_btn, want_reorder);
    show_if(w.album_btn, want_album);
    show_if(Some(w.play_btn), want_play);
    show_if(Some(w.sort_btn), want_sort);
    show_if(w.reverse_btn, want_reverse);

    // The heading stops where the corner shelf starts, and the shelf is a
    // different width on every one of these lists.
    let corner_buttons =
        want_filter as i32 + want_album as i32 + want_play as i32 + want_sort as i32 + want_reverse as i32 + want_reorder as i32;
    pc_mut(p, |c| c.corner_slots = corner_buttons);
    settingsrow::title_corner_slots(Some(w.title_label), &cfg(), corner_buttons);

    let t = theme::theme();
    if let Some(glyph) = w.album_btn.and_then(|b| b.child(0)) {
        // Lit in the accent on the records: the button is a state.
        glyph.style_image_recolor(if artist_albums { t.accent } else { t.text_primary }, 0);
    }
    if let Some(glyph) = w.reverse_btn.and_then(|b| b.child(0)) {
        glyph.style_image_recolor(if FAV_REVERSED.get() { t.accent } else { t.text_primary }, 0);
    }
    let by_date = menus::sort_by_date(p) || menus::sort_by_year(p) || menus::sort_by_artist(p);
    menus::sort_icon_paint(p);
    w.corner.move_foreground();

    // Every pool row lets go of its artwork before the list under it goes.
    for i in 0..ROW_POOL {
        rows::row_drop_thumb(p, i);
        set_rs(p, i, |r| r.index = -2); // force a rebind (indices may look unchanged)
    }
    model::model_clear(p);
    let (order, sort_desc) = order_for(masks(), kind, filter);
    // Z-A is the same list read backwards: the collation has done the hard
    // part, and reading it backwards is exactly "the other way round". The
    // favourites come oldest-starred first; reversed, the newest is on top.
    let desc = (sortable && sort_desc) || (kind == List::Favourites && FAV_REVERSED.get());

    // Most played starts out empty for a reason of its own: nothing has been
    // listened to long enough yet. Its note is wrapped inside the page, since
    // a translation can run wider than the screen.
    let most_played = kind == List::MostPlayed;
    w.empty.text(&tr(if most_played { "medialist_most_played_empty" } else { "library_empty_note" }));
    w.empty.width(if most_played { lv::pct(90) } else { lv::SIZE_CONTENT });

    let ix = Index::open_matching(kind, filter, value, order, desc, &query).map(|(ix, _)| ix);
    let count = ix.as_ref().map_or(0, |i| i.count() as i32);
    if !query.is_empty() {
        w.empty.text(&tr("no_results"));
    }
    pd(p, |d| d.ix = ix);
    pc_mut(p, |c| {
        c.from_paths = false;
        c.list_order = order;
        c.list_desc = desc;
        c.count = count;
    });

    // One album: the head, when it is on, and the disc headings.
    head::album_extras_clear(p);
    head::album_extras_build(p);

    w.body.height(model::body_height(p));
    w.empty.hidden(count != 0);

    // The A-Z strip, on the long flat lists. The others are either short or
    // not filed by letter at all, and a strip on those would point at rows
    // that are not where it says.
    let index_wanted = !by_date
        && ((kind == List::Tracks && filter == Filter::None) || (kind == List::Albums && !artist_albums) || kind == List::Artists || kind == List::AlbumArtists);
    pc_mut(p, |c| c.index_wanted = index_wanted);
    index::index_rebuild(p, index_wanted, sortable && sort_is_desc(kind));

    // The list's real height before anything is worked out from it: until its
    // screen has been shown nothing has laid it out.
    w.list.update_layout();
    let view_height = w.list.get_height();

    // The same list resumes at its old scroll position; a different one
    // starts at the top -- unless it opens on what is playing.
    let mut target = if same_list { pc(p).saved_scroll } else { 0 };
    if let Some(current) = model::current_row(p) {
        // In the middle of the screen, so the rows around it show where in
        // the list it is.
        target = (model::row_y(p, current) - (view_height - ROW_HEIGHT) / 2).max(0);
    }
    // The step back: where the list was left, playing track or not.
    if OPENING_STEP_BACK.get() && STEP_BACK_SCROLL.get() >= 0 {
        target = STEP_BACK_SCROLL.get();
    }
    let max_scroll = model::body_height(p) - view_height;
    if target > max_scroll {
        target = max_scroll.max(0);
    }
    w.list.scroll_to_y(target, false);
    pc_mut(p, |c| c.saved_scroll = target);
    head::head_follow(p);
    rows::window_update(p);

    if OPEN_REPLACING.get() {
        switcher::switch_screen_no_history(w.screen);
    } else {
        switcher::switch_screen(w.screen);
    }
}

/// Opens one artist the way their disc button was last left: the records, or
/// the tracks strung out. What the search opens an artist with.
pub fn open_artist(name: &str) {
    if name.is_empty() {
        return;
    }
    open(name, if ARTIST_RECORDS.get() { List::Albums } else { List::Tracks }, Filter::Artist, Some(name));
}

/// The same track list, filled from an explicit set of paths rather than
/// from the index: a playlist's contents. There is no query behind it, so
/// this is the one list still held whole in RAM.
///
/// An empty or missing name is the file name; `artists` is accepted for the
/// C signature's sake and not shown (a list of paths has no artist column).
/// `playlist` is the playlist the list came from, which makes the ellipsis
/// offer to take a track out of the list rather than add it to another one.
pub fn open_paths(title: &str, paths: &[String], names: Option<&[String]>, artists: Option<&[String]>, playlist: Option<&str>) {
    let _ = artists;
    let p = TRACKS;
    let Some(w) = pw(p) else { return };
    select::selection_stop(p);
    pc_mut(p, |c| {
        c.kind = List::Tracks;
        c.filter = Filter::None;
        c.from_paths = true;
    });
    pd(p, |d| {
        d.playlist = playlist.unwrap_or("").to_owned();
        // Never "the same list" as a database one: the contents can change
        // under a playlist between visits, so always start at the top.
        d.signature = format!("paths|{title}");
    });

    // No album head and no disc headings on a list handed in.
    head::album_extras_clear(p);
    w.title_label.text(title);

    // A list handed in has an order of its own, so the buttons that reorder
    // the list stay away. circle-play orders the queue, not the list.
    show_if(Some(w.play_btn), true);
    show_if(Some(w.sort_btn), false);
    show_if(w.album_btn, false);
    show_if(w.reverse_btn, false);
    let want_filter = filter_allowed(List::Tracks, playlist.unwrap_or(""));
    filter_reset(p, want_filter);
    let slots = 1 + want_filter as i32;
    pc_mut(p, |c| c.corner_slots = slots);
    settingsrow::title_corner_slots(Some(w.title_label), &cfg(), slots);

    for i in 0..ROW_POOL {
        rows::row_drop_thumb(p, i);
        set_rs(p, i, |r| r.index = -2);
    }
    model::model_clear(p);
    let no_name = tr("medialist_no_name");
    let entries: Vec<Entry> = paths
        .iter()
        .enumerate()
        .filter(|(_, path)| !path.is_empty())
        .take(MAX_ENTRIES)
        .map(|(i, path)| {
            let name = names.and_then(|n| n.get(i)).filter(|n| !n.is_empty()).cloned();
            let name = name.unwrap_or_else(|| path.rsplit('/').next().unwrap_or(path).to_owned());
            Entry { name: if name.is_empty() { no_name.clone() } else { name }, path: Some(path.clone()) }
        })
        .collect();
    let count = entries.len() as i32;
    pd(p, |d| {
        d.entries_all = entries.clone();
        d.entries = entries;
    });
    pc_mut(p, |c| c.count = count);

    w.body.height(model::body_height(p));
    w.empty.text(&tr("library_empty_note"));
    w.empty.width(lv::SIZE_CONTENT);
    w.empty.hidden(count != 0);

    // No A-Z strip on a playlist: its order is the one the user put it in.
    pc_mut(p, |c| c.index_wanted = false);
    index::index_rebuild(p, false, false);

    w.list.scroll_to_y(0, false);
    pc_mut(p, |c| c.saved_scroll = 0);
    rows::window_update(p);
    switcher::switch_screen(w.screen);
}

/// A playlist was renamed while its track list was still open behind the
/// playlists page: the list would go on writing to a file that no longer
/// exists, so it is told the new name.
pub fn playlist_renamed(old: &str, new: &str) {
    let p = TRACKS;
    if new.is_empty() || pd(p, |d| d.playlist != old) {
        return;
    }
    let c = pc(p);
    pd(p, |d| {
        d.playlist = new.to_owned();
        // The name is also the query: a rename that stopped at the heading
        // would leave the panel asking for a table that is no longer there.
        if c.kind == List::Playlist {
            d.filter_value = new.to_owned();
            d.title = new.to_owned();
            d.signature = format!("{}|{}|{}", c.kind as i32, c.filter as i32, new);
        }
    });
    // The heading is the playlist's name here, and the list is still on
    // screen behind the page the rename was typed on.
    if let Some(w) = pw(p) {
        w.title_label.text(new);
    }
}

/// Re-reads what is playing and moves the accent mark to whichever rows now
/// carry it. Called from the player whenever the track changes.
pub fn notify_now_playing() {
    // Before the pages exist (the boot-time restore refreshes the player
    // before the GUI is finished) there is nothing to mark.
    if !built(NAMES) {
        return;
    }
    rows::np_cache_refresh();
    rows::panel_refresh_playmarks(NAMES);
    rows::panel_refresh_playmarks(TRACKS);
}

/// The list on screen brought up to date with the index, for a page that
/// comes back into view without being loaded again: the player sheet sliding
/// off it. Nothing happens when no list is on screen.
pub fn refresh_visible() {
    if let Some(p) = panel_on_screen() {
        rows::window_update(p);
    }
}

// ---------------------------------------------------------------------------
// Construction
// ---------------------------------------------------------------------------

fn init_styles() {
    if STYLES_READY.replace(true) {
        return;
    }
    // The browser's row geometry, verbatim.
    STYLE_ROW.init();
    unsafe {
        let s = STYLE_ROW.raw();
        lv_style_set_border_width(s, 0);
        lv_style_set_radius(s, ROW_RADIUS);
        lv_style_set_shadow_width(s, 0);
        lv_style_set_pad_all(s, ROW_PAD);
        lv_style_set_pad_column(s, ROW_PAD);
    }
}

/// Coming back to a list through the back chevron. The library can have been
/// rescanned, or the card taken out and put back, while the page sat on the
/// stack: without this the rows keep their labels and every tap is dead
/// until the user scrolls.
fn screen_loaded(p: usize) {
    rows::window_update(p);
}

/// Walking off the page leaves the modes. Otherwise the panel comes back to
/// another list still in one -- with a playlist name that is no longer the
/// list on screen, the one way a drop could be written to the wrong playlist.
fn screen_unloaded(p: usize) {
    menus::reorder_stop(p);
    select::selection_stop(p);
    rows::panel_abandon_thumbs(p);
}

/// Rounds the blur behind selection mode's buttons to the pill's corners.
///
/// LVGL 9.6 hands the backdrop blur the corner radius of a rectangle
/// descriptor it has not filled in yet, so the blur comes out square and its
/// corners show past the pill's. The blur task is put right as it is added.
fn sel_blur_round(e: lv::Event) {
    unsafe {
        let blur = lv_draw_task_get_blur_dsc(lv_event_get_draw_task(e.0));
        if !blur.is_null() {
            (*blur).corner_radius = lv_obj_get_style_radius(e.current_target().raw(), LV_PART_MAIN);
        }
    }
}

// ---------------------------------------------------------------------------
// The filter: the funnel narrows the list on screen as it is typed into
// ---------------------------------------------------------------------------

static FILTERS: Ui<[Option<FilterBar>; 3]> = Ui::new([None; 3]);

fn filter_bar(p: usize) -> Option<FilterBar> {
    FILTERS.get()[p]
}

fn filter_clicked(p: usize) {
    if let Some(fb) = filter_bar(p) {
        filterbar::toggle(fb);
    }
}

fn filter_changed(p: usize, query: &str) {
    pd(p, |d| d.query = query.to_owned());
    model::panel_apply_filter(p);
}

/// The list gives the bar and the keys their room.
fn filter_layout(p: usize) {
    let (Some(fb), Some(w)) = (filter_bar(p), pw(p)) else { return };
    let c = cfg();
    let (y, h) = filterbar::list_area(fb, settingsrow::content_top(&c), c.screen_height);
    w.list.y(y);
    w.list.height(h);
    rows::window_update(p);
}

/// A list that positions are kept by (a playlist's) is never filtered: a
/// narrowed list would hand its own positions to a removal or a move.
fn filter_allowed(kind: List, playlist: &str) -> bool {
    kind != List::Playlist && playlist.is_empty()
}

/// The filter closed and forgotten, the funnel there or not, before another
/// list fills the panel.
fn filter_reset(p: usize, allowed: bool) {
    pd(p, |d| d.query.clear());
    if let Some(fb) = filter_bar(p) {
        filterbar::reset(fb);
        filter_layout(p);
    }
    if let Some(w) = pw(p) {
        show_if(Some(w.funnel_btn), allowed);
    }
}

fn build_panel(p: usize, screen: Obj, cfg: &GuiConfig, is_tracks: bool, slot_base: usize) {
    pc_mut(p, |c| {
        *c = PANEL_C;
        c.is_tracks = is_tracks;
        c.slot_base = slot_base;
    });
    pd(p, |d| {
        d.thumbs = (0..ROW_POOL).map(|_| None).collect();
        d.thumb_path = vec![String::new(); ROW_POOL];
    });

    screen.add_style(&STYLE_SCREEN, 0);
    screen.on(LV_EVENT_SCREEN_LOADED, move |_| screen_loaded(p));
    let title_label = settingsrow::title(screen, cfg, "");

    let content_top = settingsrow::content_top(cfg);
    let width = cfg.screen_width - 2 * cfg.padding;

    // Full-width viewport with the rows inset by the padding, exactly like
    // the browser: the scrollbar sits out in the margin, beside the rows.
    let list = Obj::new_obj(screen);
    list.size(cfg.screen_width, cfg.screen_height - content_top);
    list.align(LV_ALIGN_TOP_LEFT, 0, content_top);
    list.style_bg_opa(lv::OPA_TRANSP, 0);
    list.style_border_width(0, 0);
    list.style_radius(0, 0);
    list.style_pad_hor(cfg.padding, 0);
    list.style_pad_ver(0, 0);
    list.scroll_dir(LV_DIR_VER);
    list.scrollbar_mode(LV_SCROLLBAR_MODE_AUTO);
    list.on(LV_EVENT_SCROLL, move |_| rows::scrolled(p));

    // The bar behind the heading row for an album under its head (see
    // head_follow). Only the track lists have albums.
    let head_bar = is_tracks.then(|| {
        let b = Obj::new_obj(screen);
        b.remove_style_all();
        b.add_style(&STYLE_SCREEN, 0);
        b.style_bg_opa(lv::OPA_COVER, 0);
        b.size(cfg.screen_width, content_top - cfg.top_bar_height);
        b.align(LV_ALIGN_TOP_LEFT, 0, cfg.top_bar_height);
        b.scrollable(false);
        // It takes the presses on it, so a row passing under the heading is
        // not tapped through it; the page's own gestures still start there.
        b.clickable(true);
        player::sheet_attach_drag(b, true);
        switcher::attach_back_gesture(Some(b));
        b.hidden(true);
        b
    });

    // What selection mode's buttons stand on over an album's cover (see
    // head_bar_update): the size of the four of them, a little more round.
    let sel_blur = is_tracks.then(|| {
        let shelf = CORNER_MAX_BUTTONS * CORNER_BUTTON_SIZE + (CORNER_MAX_BUTTONS - 1) * CORNER_GAP;
        let b = Obj::new_obj(screen);
        b.remove_style_all();
        b.add_style(&STYLE_SCREEN, 0);
        b.style_bg_opa(lv::OPA_40, 0);
        b.style_radius(lv::RADIUS_CIRCLE, 0);
        unsafe {
            lv_obj_set_send_draw_task_events(b.raw(), true);
            lv_obj_set_style_blur_radius(b.raw(), SEL_BLUR_RADIUS, 0);
            lv_obj_set_style_blur_backdrop(b.raw(), true, 0);
            lv_obj_set_style_blur_quality(b.raw(), LV_BLUR_QUALITY_SPEED, 0);
        }
        b.on(LV_EVENT_DRAW_TASK_ADDED, sel_blur_round);
        b.size(shelf + 2 * SEL_BLUR_PAD, CORNER_BUTTON_SIZE + 2 * SEL_BLUR_PAD);
        b.align(LV_ALIGN_TOP_RIGHT, -cfg.padding + SEL_BLUR_PAD, cfg.padding + cfg.top_bar_height - SEL_BLUR_PAD);
        b.scrollable(false);
        b.clickable(false);
        b.hidden(true);
        b
    });

    let body = Obj::new_obj(list);
    body.width(width);
    body.height(ROW_PITCH);
    body.pos(0, 0);
    body.style_bg_opa(lv::OPA_TRANSP, 0);
    body.style_border_width(0, 0);
    body.style_pad_all(0, 0);
    body.scrollable(false);
    // Row presses bubble row -> body -> list; without this they stop here and
    // the swipe gestures never see a press that began on a row.
    body.event_bubble(true);

    // The corner strip on the title row's right: a flex row, so whichever
    // buttons show lay themselves out.
    let corner = Obj::new_obj(screen);
    corner.remove_style_all();
    // A fixed width, not LV_SIZE_CONTENT: hiding a flex child takes it out of
    // the layout, so a content-sized box is one button wide and the second
    // button of a pair lands outside its own parent and is never drawn.
    corner.size(CORNER_MAX_BUTTONS * CORNER_BUTTON_SIZE + (CORNER_MAX_BUTTONS - 1) * CORNER_GAP, 56);
    corner.clickable(false); // it is a shelf, not a control
    corner.align(LV_ALIGN_TOP_RIGHT, -cfg.padding, cfg.padding + cfg.top_bar_height);
    corner.scrollable(false);
    corner.flex_flow(LV_FLEX_FLOW_ROW);
    corner.flex_align(LV_FLEX_ALIGN_END, LV_FLEX_ALIGN_CENTER, LV_FLEX_ALIGN_CENTER);
    corner.style_pad_column(CORNER_GAP, 0);

    // The flex row lays the buttons out in the order they are made, left to
    // right: the filter, the album grouping, hand-ordering, circle-play, the
    // Favourites reverse, the sort.
    let funnel_btn = menus::corner_button(corner, filterbar::icon_funnel(), p, filter_clicked);
    let album_btn = is_tracks.then(|| menus::corner_button(corner, &ICON_ALBUM_CORNER, p, menus::album_order_clicked));
    let reorder_btn = is_tracks.then(|| menus::corner_button(corner, &ICON_REORDER, p, menus::reorder_clicked));
    let play_btn = menus::corner_button(corner, &ICON_CIRCLE_PLAY, p, menus::play_menu_clicked);
    let reverse_btn = is_tracks.then(|| menus::corner_button(corner, &ICON_ARROW_DOWN_UP, p, menus::reverse_clicked));
    let sort_btn = menus::corner_button(corner, &ICON_SORT_AZ, p, menus::sort_clicked);
    let sort_icon = sort_btn.child(0).expect("corner button glyph");

    // Selection mode's buttons, last so that they sit at the right edge;
    // sel_buttons_show() picks four of them.
    let sel_queue_btn = menus::corner_button(corner, &ICON_LIST_QUEUE, p, select::sel_queue);
    let sel_fav_btn = menus::corner_button(corner, &ICON_STAR_PLUS, p, select::sel_fav);
    let sel_add_btn = menus::corner_button(corner, &ICON_LIST_PLUS, p, select::sel_add);
    let sel_unfav_btn = menus::corner_button(corner, &ICON_STAR_X, p, select::sel_remove_ask);
    let sel_unlist_btn = menus::corner_button(corner, &ICON_LIST_X, p, select::sel_remove_ask);
    let sel_close_btn = menus::corner_button(corner, &ICON_CLOSE, p, select::selection_stop);

    // The bin, a red disc in the bottom right corner rather than one more
    // button in the corner above: it is the one choice here that cannot be
    // taken back, and it stands apart from the others for it. Tracks only.
    let sel_delete_btn = is_tracks.then(|| {
        let b = Obj::button(screen);
        b.size(DELETE_FAB_SIZE, DELETE_FAB_SIZE);
        b.style_radius(lv::RADIUS_CIRCLE, 0);
        b.style_bg_color(lv::rgb(224, 27, 36), 0); // Adwaita red
        b.style_bg_color(lv::rgb(192, 28, 40), LV_STATE_PRESSED);
        b.style_bg_opa(lv::OPA_COVER, 0);
        b.style_border_width(0, 0);
        b.style_shadow_width(0, 0);
        b.style_pad_all(0, 0);
        b.align(LV_ALIGN_BOTTOM_RIGHT, -cfg.padding - 6, -cfg.padding - 6);
        b.on(LV_EVENT_CLICKED, move |_| select::sel_delete(p));
        let bin = Obj::image(b);
        bin.src(&ICON_TRASH);
        bin.style_image_recolor(lv::WHITE, 0);
        bin.style_image_recolor_opa(lv::OPA_COVER, 0);
        bin.center();
        b.hidden(true);
        b
    });

    let empty = Obj::label(list);
    empty.text(&tr("library_empty_note"));
    empty.style_text_align(LV_TEXT_ALIGN_CENTER, 0);
    empty.add_style(&theme::STYLE_TEXT_DIM, 0);
    empty.style_text_font(lv::font::ui24(), 0);
    empty.align(LV_ALIGN_TOP_MID, 0, 120);
    empty.hidden(true);

    let pool: Vec<RowW> = (0..ROW_POOL).map(|_| rows::build_row(p, body, width, is_tracks)).collect();
    ROWS.with(|r| r[p] = pool);

    screen.on(LV_EVENT_SCREEN_UNLOADED, move |_| screen_unloaded(p));

    // The player sheet can be pulled in from the list, like everywhere else,
    // and the swipe-back drag can start on it too.
    player::sheet_attach_drag(list, true);
    switcher::attach_back_gesture(Some(list));

    // Last, so both sit above the rows they cover.
    let (index_bar, index_hint, index_hint_label) = index::index_build(p, screen, cfg);

    // The filter's field and keys, over everything else on the page.
    let mut f = FILTERS.get();
    f[p] = Some(filterbar::create(screen, cfg, Some(funnel_btn), p, filter_changed, filter_layout));
    FILTERS.set(f);

    PW[p].set(Some(PanelW {
        screen,
        title_label,
        list,
        body,
        empty,
        corner,
        funnel_btn,
        reverse_btn,
        play_btn,
        sort_btn,
        sort_icon,
        album_btn,
        reorder_btn,
        head_bar,
        sel_blur,
        sel_queue_btn,
        sel_fav_btn,
        sel_add_btn,
        sel_unfav_btn,
        sel_unlist_btn,
        sel_close_btn,
        sel_delete_btn,
        index_bar,
        index_hint,
        index_hint_label,
    }));
}

pub fn init(cfg: &GuiConfig) {
    init_styles();
    coverloader::start();

    SORT_DESC.set(conf_get("sort_desc", 0) as u32);
    SORT_ADDED.set(conf_get("sort_added", 0) as u32);
    SORT_YEAR.set(conf_get("sort_year", 0) as u32);
    SORT_ARTIST.set(conf_get("sort_artist", 0) as u32);
    ARTIST_RECORDS.set(conf_get("artist_records", 0) != 0);
    load_view_settings();
    FAV_REVERSED.set(conf_get("fav_reversed", 0) != 0);
    CFG.with(|c| *c = Some(cfg.clone()));

    let slot_bases = [SLOT_BASE_NAMES, SLOT_BASE_TRACKS, SLOT_BASE_ARTIST_ALBUMS];
    for p in PANELS {
        let s = screen_of(p);
        let screen = s.get().unwrap_or_else(|| {
            let o = Obj::screen();
            s.set(Some(o));
            o
        });
        build_panel(p, screen, cfg, p == TRACKS, slot_bases[p]);
        switcher::set_back_guard(Some(screen), panel_back_guard);
        switcher::set_back_guard_peek(Some(screen), panel_back_peek);
    }
    // The records of one artist carry the disc button too, lit, to go back
    // to the tracks; leftmost, as on the track list.
    if let Some(w) = pw(ALBUMS) {
        let b = menus::corner_button(w.corner, &ICON_ALBUM_CORNER, ALBUMS, menus::album_order_clicked);
        b.move_to_index(0);
        set_pw(ALBUMS, |w| w.album_btn = Some(b));
    }

    if THUMB_TIMER.get().is_none() {
        let t = Timer::new(THUMB_POLL_MS, |t| rows::thumb_timer_tick(t));
        t.pause();
        THUMB_TIMER.set(Some(t));
    }
    index::timer_start_once();
    theme::register_refresh(index::theme_refresh);
    theme::register_refresh(head::theme_refresh);
}

#[cfg(test)]
mod tests;
