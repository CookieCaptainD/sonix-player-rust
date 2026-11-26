//! Tidal, front end (tidalpage.c): the main page, login, search, settings
//! and the results list (a single list, reused for tracks, albums, artists
//! and playlists).
//!
//! Shaped like the Qobuz page. Three things differ: login is a code typed
//! elsewhere rather than a password; playlists are identified by UUID; and a
//! track's address is a manifest (file or segments), see `worker`.

mod worker;

use crate::lv::{self, font, sys::*, Obj, Timer, Ui, UiRef, OPA_50, OPA_70, OPA_COVER, OPA_TRANSP, RADIUS_CIRCLE, SIZE_CONTENT};
use crate::nowplaying::cover::CoverImage;
use crate::nowplaying::player;
use crate::screens;
use crate::shell::gui::{self, GuiConfig};
use crate::shell::icons::*;
use crate::shell::keyboard::{self, Accept, Keyboard};
use crate::shell::popover::{self, Item};
use crate::shell::theme::{self, STYLE_CARD, STYLE_CARD_PRESSED, STYLE_ICON, STYLE_SCREEN, STYLE_TEXT, STYLE_TEXT_DIM};
use crate::shell::{confirm, settingsrow, spinner, switcher, toast};
use crate::streaming::qobuzart::{self, SLOTS};
use sonix_system::core::lang::{tr, trf};
use sonix_system::playback::device_state;
use sonix_system::streaming::tidal::{self, Album, Artist, Login, LoginState, Playlist, Track};
use sonix_system::streaming::tidalcache;
use sonix_system::streaming::tidalsync::{self, SYNC};
use worker::{Outcome, Payload};

pub use worker::prepare_track;

const PAGE_LIMIT: usize = 50;
/// Cap on held entries: four pages, like the radio stations. Past it the list
/// really stops: every entry is memory on a device with 64 MB in total.
const MAX_HELD: usize = 4 * PAGE_LIMIT;
/// Side length of a row thumbnail.
const ROW_THUMB: i32 = 60;
/// 200 rows of 60x60 is 1.4 MB, so the pictures are given back a while after
/// the page is left -- not at once: tapping a track and coming straight back
/// is the ordinary way to use this page.
const ART_DROP_DELAY_MS: u32 = 20000;
const LIST_HISTORY_DEPTH: usize = 8;
/// 200 px: readable by a camera from half a metre, leaving room for the code.
const LOGIN_QR_SIZE: i32 = 200;
/// The quiet zone: without it many readers will not lock onto the code.
const LOGIN_QR_QUIET: i32 = 10;

/// The showcases Tidal offers, with the short name tidal.rs expects.
const FEATURED_TYPES: [&str; 3] = ["new", "top", "recommended"];
const FEATURED_NAMES: [&str; 3] = ["new_releases", "tidal_most_streamed", "tidal_recommended_for_you"];
const QUALITY_VALUES: [i32; 4] = [tidal::QUALITY_LOW, tidal::QUALITY_HIGH, tidal::QUALITY_LOSSLESS, tidal::QUALITY_HIRES];
/// The perceived quality first, then the format: "High" alone does not tell
/// it from "Hi-res", and "AAC 320" alone does not say it is lossy.
const QUALITY_NAMES: [&str; 4] = ["tidal_low_aac_96", "tidal_high_aac_320", "tidal_cd_flac_16_44", "tidal_hi_res_flac_24"];

#[derive(Clone, Copy, PartialEq, Eq, Debug, Default)]
enum Kind {
    #[default]
    None,
    LoginBegin,
    LoginPoll,
    SearchTracks,
    SearchAlbums,
    SearchArtists,
    AlbumTracks,
    ArtistAlbums,
    PlaylistTracks,
    FavTracks,
    FavAlbums,
    UserPlaylists,
    Featured,
    Play,
}

impl Kind {
    fn is_list(self) -> bool {
        !matches!(self, Kind::Play | Kind::LoginBegin | Kind::LoginPoll | Kind::None)
    }
    fn family(self) -> Family {
        match self {
            Kind::SearchTracks | Kind::AlbumTracks | Kind::PlaylistTracks | Kind::FavTracks => Family::Tracks,
            Kind::SearchAlbums | Kind::FavAlbums | Kind::ArtistAlbums | Kind::Featured => Family::Albums,
            Kind::SearchArtists => Family::Artists,
            Kind::UserPlaylists => Family::Playlists,
            _ => Family::None,
        }
    }
    /// What the three dots offer on a row of this list.
    fn row_menu(self) -> RowMenu {
        match self {
            Kind::SearchTracks | Kind::AlbumTracks | Kind::PlaylistTracks => RowMenu::TrackAdd,
            Kind::FavTracks => RowMenu::TrackRemove,
            Kind::SearchAlbums | Kind::ArtistAlbums | Kind::Featured => RowMenu::AlbumAdd,
            Kind::FavAlbums => RowMenu::AlbumRemove,
            Kind::UserPlaylists => RowMenu::PlaylistDelete,
            _ => RowMenu::None,
        }
    }
}

#[derive(Clone, Copy, PartialEq, Eq, Debug)]
enum Family {
    None,
    Tracks,
    Albums,
    Artists,
    Playlists,
}

#[derive(Clone, Copy, PartialEq, Eq, Debug)]
enum RowMenu {
    None,
    TrackAdd,
    TrackRemove,
    AlbumAdd,
    AlbumRemove,
    PlaylistDelete,
}

#[derive(Clone, Default, Debug)]
struct Job {
    kind: Kind,
    /// Search terms, or the title the list will carry.
    text: String,
    /// Which showcase, for the featured lists.
    text2: String,
    /// Album or playlist id: both are text, and a job never concerns both.
    id_text: String,
    /// Artists only.
    id: i64,
    /// Which track playback starts from; which showcase for the featured lists.
    index: usize,
    /// Which entry this page starts at: 0 = new list.
    offset: usize,
    /// Playback: the list the track was tapped in.
    tracks: Vec<Track>,
    /// Login polls: the code being waited for.
    login: Option<Login>,
}

impl Job {
    fn new(kind: Kind) -> Job {
        Job { kind, ..Default::default() }
    }
    /// Re-reading the same list is not a step forward. The whole job is
    /// compared, not only the kind, or two albums in a row would not stack.
    fn same_list(&self, o: &Job) -> bool {
        self.kind == o.kind && self.id == o.id && self.id_text == o.id_text && self.text == o.text
    }
}

#[derive(Default)]
struct Row {
    thumb: Option<Obj>,
    url: String,
    image: Option<CoverImage>,
    /// Asked for its cover and did not get one: never asked again, or one
    /// broken row would hold a slot forever.
    failed: bool,
}

struct State {
    tracks: Vec<Track>,
    albums: Vec<Album>,
    artists: Vec<Artist>,
    playlists: Vec<Playlist>,
    /// What the list currently shows, so a tap on a row knows what to do.
    list_kind: Kind,
    /// Pagination: the last page came back full, and one request at a time.
    page_more: bool,
    page_loading: bool,
    /// The row the menu was opened on (the menu is modal).
    menu_index: Option<usize>,
    rows: Vec<Row>,
    /// Which row owns each art slot: a shared pool handed to visible rows.
    slot_owner: [Option<usize>; SLOTS],
    // The list history: all lists live on one reused screen, so the switcher
    // has nothing to stack and the page keeps its own.
    history: Vec<Job>,
    current: Option<Job>,
    /// The list job in flight and whether it goes back. The history moves
    /// when the result arrives, not when the request starts: a request that
    /// fails leaves the previous list on screen and is not a step.
    inflight: Option<(Job, bool)>,
    login: Option<Login>,
    login_elapsed: i32,
    /// The page is open and the flow is running.
    login_active: bool,
    /// A poll is in flight: never two at once.
    login_polling: bool,
    login_timer: Option<Timer>,
    search_kind: usize,
    /// Showcases this visit found empty: not offered again until the next
    /// return to the main page (a dropped packet must not cost a row forever).
    featured_hidden: [bool; 3],
}

static ST: UiRef<State> = UiRef::new(State {
    tracks: Vec::new(),
    albums: Vec::new(),
    artists: Vec::new(),
    playlists: Vec::new(),
    list_kind: Kind::None,
    page_more: false,
    page_loading: false,
    menu_index: None,
    rows: Vec::new(),
    slot_owner: [None; SLOTS],
    history: Vec::new(),
    current: None,
    inflight: None,
    login: None,
    login_elapsed: 0,
    login_active: false,
    login_polling: false,
    login_timer: None,
    search_kind: 0,
    featured_hidden: [false; 3],
});

impl State {
    fn count(&self) -> usize {
        match self.list_kind.family() {
            Family::Tracks => self.tracks.len(),
            Family::Albums => self.albums.len(),
            Family::Artists => self.artists.len(),
            Family::Playlists => self.playlists.len(),
            Family::None => 0,
        }
    }
}

static TIDAL: Ui<Option<Obj>> = Ui::new(None);
static LIST: Ui<Option<Obj>> = Ui::new(None);
static SEARCH: Ui<Option<Obj>> = Ui::new(None);
static LOGIN: Ui<Option<Obj>> = Ui::new(None);
static SETTINGS: Ui<Option<Obj>> = Ui::new(None);

static BUSY: Ui<Option<Obj>> = Ui::new(None);
static LIST_CONTAINER: Ui<Option<Obj>> = Ui::new(None);
static LIST_TITLE: Ui<Option<Obj>> = Ui::new(None);
static LIST_EMPTY: Ui<Option<Obj>> = Ui::new(None);
static ART_TIMER: Ui<Option<Timer>> = Ui::new(None);
static ART_DROP_TIMER: Ui<Option<Timer>> = Ui::new(None);
static SEARCH_FIELD: Ui<Option<Obj>> = Ui::new(None);
static SEARCH_CLEAR: Ui<Option<Obj>> = Ui::new(None);
static SEARCH_KB: Ui<Option<Keyboard>> = Ui::new(None);
static SEARCH_PILLS: Ui<[Option<Obj>; 3]> = Ui::new([None; 3]);
static LOGIN_HINT: Ui<Option<Obj>> = Ui::new(None);
static LOGIN_QR: Ui<Option<Obj>> = Ui::new(None);
static LOGIN_URL: Ui<Option<Obj>> = Ui::new(None);
static LOGIN_CODE: Ui<Option<Obj>> = Ui::new(None);
static LOGIN_SPIN: Ui<Option<Obj>> = Ui::new(None);
static LOGIN_MESSAGE: Ui<Option<Obj>> = Ui::new(None);
static LOGIN_RETRY: Ui<Option<Obj>> = Ui::new(None);
static HOME: Ui<Option<Obj>> = Ui::new(None);
static SETTINGS_BTN: Ui<Option<Obj>> = Ui::new(None);
static SEARCH_BTN: Ui<Option<Obj>> = Ui::new(None);
static QUALITY_PILLS: Ui<[Option<Obj>; 4]> = Ui::new([None; 4]);

/// The token claiming the art slots for this page: only its address matters.
static ART_OWNER: u8 = 0;
fn art_owner() -> *const () {
    (&raw const ART_OWNER).cast()
}

/// The main page, for the streaming grid.
pub fn screen() -> Option<Obj> {
    TIDAL.get()
}
/// The list page, for callers that need to know where back leads.
pub fn list_screen() -> Option<Obj> {
    LIST.get()
}

fn switch_to(s: Option<Obj>) {
    if let Some(s) = s {
        switcher::switch_screen(s);
    }
}

fn set_hidden(o: Option<Obj>, hidden: bool) {
    if let Some(o) = o {
        o.hidden(hidden);
    }
}

fn set_text(o: Option<Obj>, text: &str) {
    if let Some(o) = o {
        o.text(text);
    }
}

fn gesture_active() -> bool {
    switcher::back_drag_active() || player::sheet_drag_active()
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

fn pill_button(parent: Obj) -> Obj {
    let b = Obj::button(parent);
    b.style_radius(RADIUS_CIRCLE, 0);
    b.style_shadow_width(0, 0);
    b.style_border_width(0, 0);
    b
}

/// A pill's colours: accent and white when chosen.
fn paint_pill(pill: Option<Obj>, on: bool) {
    let Some(p) = pill else { return };
    let t = theme::theme();
    p.style_bg_color(if on { t.accent } else { t.surface_pressed }, 0);
    if let Some(l) = p.child(0) {
        l.style_text_color(if on { lv::WHITE } else { t.text_primary }, 0);
    }
}

// ---------------------------------------------------------------------------
// pure text
// ---------------------------------------------------------------------------

/// "3:42"; empty for an unknown length.
fn duration_text(seconds: i32) -> String {
    if seconds <= 0 {
        return String::new();
    }
    format!("{}:{:02}", seconds / 60, seconds % 60)
}

fn track_detail(t: &Track) -> String {
    if !t.streamable {
        format!("{} \u{b7} {}", t.artist, tr("not_included"))
    } else if t.hires && t.sample_rate > 0 {
        format!("{} \u{b7} {} bit {} kHz \u{b7} {}", t.artist, t.bit_depth, t.sample_rate / 1000, duration_text(t.duration))
    } else {
        format!("{} \u{b7} {}", t.artist, duration_text(t.duration))
    }
}

fn album_detail(a: &Album) -> String {
    if a.released.is_empty() {
        a.artist.clone()
    } else {
        format!("{} \u{b7} {}", a.artist, a.released)
    }
}

fn artist_detail(a: &Artist) -> String {
    if a.album_count > 0 {
        format!("{} album", a.album_count)
    } else {
        String::new()
    }
}

fn playlist_detail(p: &Playlist) -> String {
    format!("{} \u{b7} {}", p.owner, p.track_count)
}

/// Whether another page may follow the one just received.
fn more_after(received: usize, total: usize) -> bool {
    received == PAGE_LIMIT && total < MAX_HELD
}

// ---------------------------------------------------------------------------
// the busy veil
//
// Only for requests that lead to a list: it stops a second entry being tapped
// while the first arrives. Neither playback nor login raises it; login has its
// own spinner, which the veil would hide. A spinner, no text: needs no
// translation.
// ---------------------------------------------------------------------------

fn busy_show() {
    if let Some(b) = BUSY.get() {
        b.hidden(false);
        b.move_foreground();
    }
}

fn busy_hide() {
    set_hidden(BUSY.get(), true);
}

fn build_busy_layer() {
    let b = Obj::new_obj(lv::layer_sys());
    b.size(lv::pct(100), lv::pct(100));
    b.pos(0, 0);
    b.style_bg_color(lv::BLACK, 0);
    b.style_bg_opa(OPA_50, 0);
    b.style_border_width(0, 0);
    b.style_radius(0, 0);
    b.scrollable(false);
    b.hidden(true);
    b.flex_flow(LV_FLEX_FLOW_COLUMN);
    b.flex_align(LV_FLEX_ALIGN_CENTER, LV_FLEX_ALIGN_CENTER, LV_FLEX_ALIGN_CENTER);
    // White, not the theme colour: the veil is 50% black over any page.
    let spin = spinner::create(b, &ICON_LOADER_BIG);
    spin.style_image_recolor(lv::WHITE, 0);
    spin.style_image_recolor_opa(OPA_COVER, 0);
    BUSY.set(Some(b));
}

// ---------------------------------------------------------------------------
// jobs and their results
// ---------------------------------------------------------------------------

fn run(job: Job) {
    if job.kind.is_list() {
        // The previous list is remembered when the new one is visible, not now;
        // and the old list's pagination must not fire while waiting.
        ST.with(|s| {
            s.inflight = Some((job.clone(), false));
            s.page_more = false;
            s.page_loading = false;
        });
        busy_show();
    }
    worker::submit(job);
}

fn job_done(out: Outcome) {
    busy_hide();
    let kind = out.job.kind;
    if !out.error.is_empty() {
        // Login has its own page to report on: a popup would leave the
        // spinner turning on a code that will never come.
        if matches!(kind, Kind::LoginBegin | Kind::LoginPoll) {
            ST.with(|s| s.login_polling = false);
            login_failed(&out.error);
            return;
        }
        // The previous list stays on screen, so the history stays as it was.
        ST.with(|s| {
            if kind.is_list() {
                s.inflight = None;
            }
            s.page_loading = false;
        });
        gui::popup_show(&out.error);
        return;
    }
    match out.payload {
        Payload::Login(l) => login_code_arrived(l),
        Payload::Poll(state) => login_poll_result(state),
        // Playback: the worker already opened the player when the music
        // started; this runs later and must not tear away another page.
        Payload::Nothing => {}
        payload => {
            if let Some(slot) = out.featured_gone {
                // A showcase that does not answer disappears from the main
                // page rather than opening an empty list.
                ST.with(|s| s.inflight = None);
                featured_gone(slot);
                return;
            }
            let from = out.job.offset;
            let (received, total) = ST.with(|s| {
                fn put<T>(v: &mut Vec<T>, from: usize, new: Vec<T>) -> usize {
                    let n = new.len();
                    v.truncate(from);
                    v.extend(new);
                    n
                }
                if from == 0 {
                    s.tracks.clear();
                    s.albums.clear();
                    s.artists.clear();
                    s.playlists.clear();
                }
                s.list_kind = kind;
                let n = match payload {
                    Payload::Tracks(v) => put(&mut s.tracks, from, v),
                    Payload::Albums(v) => put(&mut s.albums, from, v),
                    Payload::Artists(v) => put(&mut s.artists, from, v),
                    Payload::Playlists(v) => put(&mut s.playlists, from, v),
                    _ => 0,
                };
                (n, s.count())
            });
            fill_list(from, &out.title);
            ST.with(|s| {
                s.page_loading = false;
                s.page_more = more_after(received, total);
            });
            // Before the switch: entering from outside is told by which
            // screen is active, as it was before the change.
            list_nav_commit();
            if from == 0 && list_screen() != Some(lv::screen_active()) {
                switch_to(list_screen());
            }
        }
    }
}

// ---------------------------------------------------------------------------
// going back
// ---------------------------------------------------------------------------

/// The list has been drawn: now, and only now, the history moves.
fn list_nav_commit() {
    let on_list = list_screen() == Some(lv::screen_active());
    ST.with(|s| {
        let Some((job, back)) = s.inflight.take() else { return };
        if back {
            // The step had only been peeked at: consumed now its list is back.
            s.history.pop();
        } else {
            let same = s.current.as_ref().is_some_and(|c| c.same_list(&job));
            if on_list {
                if let Some(c) = s.current.take() {
                    if !same && s.history.len() < LIST_HISTORY_DEPTH {
                        s.history.push(c);
                    }
                }
            } else {
                s.history.clear(); // entering from outside: the history restarts
            }
        }
        s.current = Some(Job { offset: 0, ..job });
    });
}

/// Preview for the back swipe: moves nothing.
fn list_back_has_step() -> bool {
    ST.with(|s| !s.history.is_empty())
}

fn list_back_guard() -> bool {
    let previous = ST.with(|s| {
        let Some(prev) = s.history.last().cloned() else {
            s.current = None;
            return None; // nothing underneath: leave the page
        };
        // Only peeked at: list_nav_commit() consumes it once that list is
        // back, so a failed reload does not lose the step.
        s.inflight = Some((prev.clone(), true));
        s.page_more = false;
        s.page_loading = false;
        Some(prev)
    });
    let Some(prev) = previous else { return false };
    busy_show();
    worker::submit(prev);
    true
}

/// Another page when the scroll nears the bottom. No veil and no history: the
/// same list continuing, and the existing rows stay usable meanwhile.
fn maybe_load_more() {
    let Some(c) = LIST_CONTAINER.get() else { return };
    if list_screen() != Some(lv::screen_active()) || gesture_active() {
        return;
    }
    // Less than one screen from the bottom: the request takes a moment.
    if c.scroll_bottom() > c.get_height() {
        return;
    }
    let job = ST.with(|s| {
        if s.page_loading || !s.page_more {
            return None;
        }
        let cur = s.current.as_ref().filter(|j| j.kind.is_list())?;
        s.page_loading = true;
        Some(Job { offset: s.count(), ..cur.clone() })
    });
    if let Some(job) = job {
        worker::submit(job);
    }
}

// ---------------------------------------------------------------------------
// the result list and its covers
// ---------------------------------------------------------------------------

fn thumb_placeholder(t: Obj) {
    t.src(&ICON_MUSIC2);
    t.add_style(&STYLE_ICON, 0);
    t.style_image_recolor_opa(OPA_COVER, 0);
    t.style_clip_corner(false, 0);
    t.style_radius(0, 0);
}

fn art_wake() {
    if let Some(t) = ART_TIMER.get() {
        t.resume();
    }
}

fn art_release_all() {
    for slot in 0..SLOTS {
        qobuzart::release(art_owner(), slot);
    }
    ST.with(|s| s.slot_owner = [None; SLOTS]);
}

/// Covers arrive on qobuzart's thread; collected here. The timer pauses
/// itself when nothing is in flight.
fn art_poll(timer: Timer) {
    if ST.with(|s| s.slot_owner.iter().all(Option::is_none)) {
        timer.pause(); // art_wake() resumes it
        return;
    }
    let mut freed = false;
    for slot in 0..SLOTS {
        let Some((row, thumb)) = ST.with(|s| {
            let row = s.slot_owner[slot]?;
            Some((row, s.rows.get(row)?.thumb?))
        }) else {
            continue;
        };
        let (image, finished) = qobuzart::take(art_owner(), slot);
        let Some(image) = image else {
            if finished {
                ST.with(|s| {
                    s.rows[row].failed = true;
                    s.slot_owner[slot] = None;
                });
                freed = true;
            }
            continue;
        };
        // The grey note was recoloured by the theme; a real cover must keep
        // its own colours or it becomes a solid square.
        thumb.remove_style(Some(&STYLE_ICON), 0);
        thumb.style_image_recolor_opa(OPA_TRANSP, 0);
        thumb.style_radius(6, 0);
        thumb.style_clip_corner(true, 0);
        let dsc = ST.with(|s| {
            s.slot_owner[slot] = None;
            s.rows[row].image.insert(image).image().raw()
        });
        thumb.src_raw(dsc.cast());
        freed = true;
    }
    // A freed slot is handed out again at once: there are more rows than
    // slots, and without this the rest would wait for the next scroll.
    if freed {
        art_request_visible();
    }
}

/// Requests covers for the visible rows plus half a screen above and below.
fn art_request_visible() {
    let Some(c) = LIST_CONTAINER.get() else { return };
    let top = c.scroll_y();
    let height = c.get_height();
    let margin = height / 2;
    let n = (c.child_count() as usize).min(MAX_HELD);
    for row in 0..n {
        let wanted = ST.with(|s| {
            let r = s.rows.get(row)?;
            let queued = s.slot_owner.contains(&Some(row));
            (r.thumb.is_some() && r.image.is_none() && !r.failed && !r.url.is_empty() && !queued).then_some(())
        });
        if wanted.is_none() {
            continue;
        }
        let Some(w) = c.child(row as i32) else { continue };
        let (y, h) = (w.get_y(), w.get_height());
        if y + h < top - margin || y > top + height + margin {
            continue; // too far away to be worth a request
        }
        let Some((slot, url)) = ST.with(|s| {
            let slot = s.slot_owner.iter().position(Option::is_none)?;
            s.slot_owner[slot] = Some(row);
            Some((slot, s.rows[row].url.clone()))
        }) else {
            return; // all busy: the rest on the next pass
        };
        art_wake();
        qobuzart::request(art_owner(), slot, &url, ROW_THUMB);
    }
}

/// Before the rows all go at once: the thumbnail pass must not write to dead
/// objects.
fn art_forget_rows() {
    art_release_all();
    ST.with(|s| s.rows.clear());
}

/// Gives the decoded thumbnails back without taking the list apart: every
/// widget goes back to the grey note first. `failed` stays: a cover that
/// would not download still will not.
fn art_drop_pictures() {
    art_release_all();
    let thumbs: Vec<Obj> = ST.with(|s| s.rows.iter().filter(|r| r.image.is_some()).filter_map(|r| r.thumb).collect());
    for t in thumbs {
        thumb_placeholder(t);
    }
    ST.with(|s| s.rows.iter_mut().for_each(|r| r.image = None));
    // Back to the kernel, not merely the arena: thumbnails are well under the
    // mmap threshold, so freeing them alone leaves the heap holding the space.
    #[cfg(target_env = "gnu")]
    unsafe {
        libc::malloc_trim(0);
    }
}

fn list_loaded() {
    if let Some(t) = ART_DROP_TIMER.get() {
        t.pause(); // back before the wait ran out
    }
    let Some(c) = LIST_CONTAINER.get() else { return };
    // Whatever was given back while away is asked for again.
    art_wake();
    c.update_layout();
    art_request_visible();
}

fn list_unloaded() {
    if let Some(t) = ART_DROP_TIMER.get() {
        t.reset();
        t.resume();
    }
}

/// A list row: name on top, detail below, the three dots where the list
/// offers something. Each label is exactly one line high, which forces an
/// ellipsis instead of wrapping over the subtitle.
fn make_row(container: Obj, index: usize, name: &str, detail: &str, cover: &str, dimmed: bool, menu: bool) -> Option<Obj> {
    let row = Obj::button(container);
    row.size(lv::pct(100), 88);
    row.add_style(&STYLE_CARD, 0);
    row.add_style(&STYLE_CARD_PRESSED, LV_STATE_PRESSED);
    row.style_radius(12, 0);
    row.style_border_width(0, 0);
    row.style_shadow_width(0, 0);
    row.style_pad_hor(16, 0);
    row.style_pad_ver(0, 0);
    row.style_pad_column(8, 0);
    row.scrollable(false);
    row.flex_flow(LV_FLEX_FLOW_ROW);
    row.flex_align(LV_FLEX_ALIGN_START, LV_FLEX_ALIGN_CENTER, LV_FLEX_ALIGN_CENTER);
    // The gestures (back, pulling in the player) often start on a row, and a
    // button keeps the press to itself otherwise.
    row.event_bubble(true);
    row.on(LV_EVENT_CLICKED, move |_| row_clicked(index));

    // Starts as the grey note and becomes the cover once downloaded, so the
    // list is readable at once.
    let mut thumb = None;
    if !cover.is_empty() && index < MAX_HELD {
        let t = Obj::image(row);
        t.size(ROW_THUMB, ROW_THUMB);
        t.inner_align(LV_IMAGE_ALIGN_CENTER);
        t.src(&ICON_MUSIC2);
        t.add_style(&STYLE_ICON, 0);
        t.style_image_recolor_opa(OPA_COVER, 0);
        t.event_bubble(true);
        thumb = Some(t);
    }

    let texts = Obj::new_obj(row);
    texts.flex_grow(1);
    texts.height(SIZE_CONTENT);
    texts.style_bg_opa(OPA_TRANSP, 0);
    texts.style_border_width(0, 0);
    texts.style_pad_all(0, 0);
    texts.style_pad_row(6, 0);
    texts.scrollable(false);
    texts.event_bubble(true);
    texts.flex_flow(LV_FLEX_FLOW_COLUMN);
    texts.flex_align(LV_FLEX_ALIGN_CENTER, LV_FLEX_ALIGN_START, LV_FLEX_ALIGN_START);

    let label = Obj::label(texts);
    label.text(name);
    label.long_mode(LV_LABEL_LONG_MODE_DOTS);
    label.width(lv::pct(100));
    label.height(font::ui22().line_height());
    label.add_style(&STYLE_TEXT, 0);
    label.style_text_font(font::ui22(), 0);
    // A track the subscription does not cover stays but reads as unplayable:
    // hiding it would leave an unexplained gap in the album.
    if dimmed {
        label.style_text_color(theme::theme().text_secondary, 0);
    }

    if !detail.is_empty() {
        let sub = Obj::label(texts);
        sub.text(detail);
        sub.long_mode(LV_LABEL_LONG_MODE_DOTS);
        sub.width(lv::pct(100));
        sub.height(font::ui18().line_height());
        sub.add_style(&STYLE_TEXT_DIM, 0);
        sub.style_text_font(font::ui18(), 0);
    }

    if menu {
        let b = plain_button(row, 44);
        b.on(LV_EVENT_CLICKED, move |e| {
            e.stop_bubbling(); // the tap belongs to the menu, not the row
            row_menu(index, e.current_target());
        });
        let dots = Obj::image(b);
        dots.src(&ICON_ELLIPSIS_VERTICAL);
        dots.add_style(&STYLE_ICON, 0);
        dots.style_image_recolor_opa(OPA_COVER, 0);
        dots.center();
    }
    thumb
}

/// `from` is the first row to create: 0 rebuilds everything, more appends at
/// the bottom, which keeps the scroll position steady when a page arrives.
fn fill_list(from: usize, title: &str) {
    let Some(container) = LIST_CONTAINER.get() else { return };
    if from == 0 {
        art_forget_rows();
        container.clean();
    }
    let (entries, menu, count) = ST.with(|s| {
        let e: Vec<(String, String, String, bool)> = match s.list_kind.family() {
            Family::Tracks => {
                s.tracks.iter().skip(from).map(|t| (t.title.clone(), track_detail(t), t.cover.clone(), !t.streamable)).collect()
            }
            Family::Albums => s.albums.iter().skip(from).map(|a| (a.title.clone(), album_detail(a), a.cover.clone(), false)).collect(),
            Family::Artists => {
                s.artists.iter().skip(from).map(|a| (a.name.clone(), artist_detail(a), a.image.clone(), false)).collect()
            }
            Family::Playlists => {
                s.playlists.iter().skip(from).map(|p| (p.name.clone(), playlist_detail(p), p.image.clone(), false)).collect()
            }
            Family::None => Vec::new(),
        };
        (e, s.list_kind.row_menu() != RowMenu::None, s.count())
    });
    for (k, (name, detail, cover, dimmed)) in entries.into_iter().enumerate() {
        let i = from + k;
        let thumb = make_row(container, i, &name, &detail, &cover, dimmed, menu);
        ST.with(|s| {
            s.rows.resize_with(i + 1, Row::default);
            s.rows[i] = Row { thumb, url: if thumb.is_some() { cover } else { String::new() }, image: None, failed: false };
        });
    }
    // Covers for the visible rows: once LVGL has laid them out.
    container.update_layout();
    art_request_visible();
    set_hidden(LIST_EMPTY.get(), count != 0);
    set_text(LIST_TITLE.get(), title);
}

fn row_clicked(index: usize) {
    // A gesture that ends over a row is not a tap on it.
    if gesture_active() {
        return;
    }
    let job = ST.with(|s| {
        if index >= s.count() {
            return None;
        }
        let mut job = Job::default();
        match s.list_kind.family() {
            Family::Tracks => {
                job.kind = Kind::Play;
                job.index = index;
                job.tracks = s.tracks.clone();
            }
            Family::Albums => {
                job.kind = Kind::AlbumTracks;
                job.id_text = s.albums[index].id_text.clone();
                job.text = s.albums[index].title.clone();
            }
            Family::Artists => {
                job.kind = Kind::ArtistAlbums;
                job.id = s.artists[index].id;
                job.text = s.artists[index].name.clone();
            }
            Family::Playlists => {
                job.kind = Kind::PlaylistTracks;
                job.id_text = s.playlists[index].id.clone();
                job.text = s.playlists[index].name.clone();
            }
            Family::None => return None,
        }
        Some(job)
    });
    if let Some(job) = job {
        run(job);
    }
}

// ---------------------------------------------------------------------------
// the per-row menu
//
// Search results add to favourites, the favourites list removes, "My
// playlists" deletes; the two irreversible ones ask first.
// ---------------------------------------------------------------------------

/// What the menu row points at: (track id, album id, playlist id, its name).
fn menu_target() -> Option<(i64, String, String, String)> {
    ST.with(|s| {
        let i = s.menu_index.filter(|&i| i < s.count())?;
        Some(match s.list_kind.family() {
            Family::Tracks => (s.tracks[i].id, String::new(), String::new(), s.tracks[i].title.clone()),
            Family::Albums => (0, s.albums[i].id_text.clone(), String::new(), s.albums[i].title.clone()),
            Family::Playlists => (0, String::new(), s.playlists[i].id.clone(), s.playlists[i].name.clone()),
            _ => return None,
        })
    })
}

fn refusal(ok: bool, error: Option<String>) -> String {
    if ok {
        String::new()
    } else {
        error.filter(|e| !e.is_empty()).unwrap_or_else(|| tr("tidal_change_refused"))
    }
}

/// After a removal the list on screen is no longer true: read it again.
fn changed_done(ok: bool, error: Option<String>) {
    let msg = refusal(ok, error);
    gui::post(move || {
        if !msg.is_empty() {
            gui::popup_show(&msg);
            return;
        }
        let kind = ST.with(|s| s.list_kind);
        if matches!(kind, Kind::FavTracks | Kind::FavAlbums | Kind::UserPlaylists) {
            run(Job::new(kind));
        }
    });
}

/// Adding does not change the list on screen, so a word says it worked.
fn added_done(ok: bool, error: Option<String>) {
    let msg = refusal(ok, error);
    gui::post(move || {
        if msg.is_empty() {
            toast::success("added_to_favourites");
        } else {
            gui::popup_show(&msg);
        }
    });
}

fn do_track_add() {
    if let Some((id, ..)) = menu_target() {
        SYNC.favorite_toggle(id, true, Some(Box::new(added_done)));
    }
}

fn do_album_add() {
    if let Some((_, album, ..)) = menu_target() {
        SYNC.album_favorite(&album, true, Some(Box::new(added_done)));
    }
}

fn ask_track_remove() {
    let Some((id, _, _, name)) = menu_target() else { return };
    let msg = trf("will_no_longer_be_one_of", &[&name]);
    confirm::show(
        Some("remove_from_favourites_2"),
        Some(&msg),
        Some("remove"),
        Some(Box::new(move || SYNC.favorite_toggle(id, false, Some(Box::new(changed_done))))),
    );
}

fn ask_album_remove() {
    let Some((_, album, _, name)) = menu_target() else { return };
    let msg = trf("will_no_longer_be_one_of_2", &[&name]);
    confirm::show(
        Some("remove_from_favourites_2"),
        Some(&msg),
        Some("remove"),
        Some(Box::new(move || SYNC.album_favorite(&album, false, Some(Box::new(changed_done))))),
    );
}

fn ask_playlist_delete() {
    let Some((_, _, playlist, name)) = menu_target() else { return };
    let msg = trf("tidal_delete_playlist_confirm_note", &[&name]);
    confirm::show(
        Some("delete_the_playlist"),
        Some(&msg),
        Some("delete"),
        Some(Box::new(move || tidalsync::playlist_remove(&playlist, Some(Box::new(changed_done))))),
    );
}

fn row_menu(index: usize, anchor: Obj) {
    if gesture_active() {
        return;
    }
    let Some((kind, track_id)) = ST.with(|s| {
        if index >= s.count() {
            return None;
        }
        s.menu_index = Some(index);
        let id = if s.list_kind.family() == Family::Tracks { s.tracks[index].id } else { 0 };
        Some((s.list_kind.row_menu(), id))
    }) else {
        return;
    };
    let item = match kind {
        // A track already in favourites is offered for removal instead.
        RowMenu::TrackAdd if SYNC.is_favorite(track_id) => Item::new("remove_from_favourites", ask_track_remove),
        RowMenu::TrackAdd => Item::new("medialist_add_to_favourites", do_track_add),
        RowMenu::TrackRemove => Item::new("remove_from_favourites", ask_track_remove),
        RowMenu::AlbumAdd => Item::new("medialist_add_to_favourites", do_album_add),
        RowMenu::AlbumRemove => Item::new("remove_from_favourites", ask_album_remove),
        RowMenu::PlaylistDelete => Item::new("delete_playlist", ask_playlist_delete),
        RowMenu::None => return,
    };
    popover::show(anchor, &[item]);
}

fn build_list_page(screen: Obj, cfg: &GuiConfig) {
    screen.on(LV_EVENT_SCREEN_LOADED, |_| list_loaded());
    screen.on(LV_EVENT_SCREEN_UNLOADED, |_| list_unloaded());
    let container = settingsrow::page(screen, cfg, "tidal");
    LIST_CONTAINER.set(Some(container));
    LIST_TITLE.set(settingsrow::page_title(screen));

    let empty = Obj::label(screen);
    empty.text(&tr("no_results"));
    empty.style_text_align(LV_TEXT_ALIGN_CENTER, 0);
    empty.add_style(&STYLE_TEXT_DIM, 0);
    empty.style_text_font(font::ui24(), 0);
    empty.align(LV_ALIGN_TOP_MID, 0, settingsrow::content_top(cfg) + 100);
    empty.hidden(true);
    LIST_EMPTY.set(Some(empty));

    container.on(LV_EVENT_SCROLL, |_| {
        art_request_visible();
        maybe_load_more();
    });
    switcher::attach_back_gesture(Some(screen));
    switcher::set_back_guard(Some(screen), list_back_guard);
    switcher::set_back_guard_peek(Some(screen), list_back_has_step);
    player::sheet_attach_drag(screen, true);
    player::sheet_attach_drag(container, true);
}

// ---------------------------------------------------------------------------
// search
// ---------------------------------------------------------------------------

fn paint_search_pills() {
    let kind = ST.with(|s| s.search_kind);
    for (i, p) in SEARCH_PILLS.get().into_iter().enumerate() {
        paint_pill(p, i == kind);
    }
}

/// The x is only visible when there is something to clear.
fn refresh_search_clear() {
    if let (Some(f), Some(x)) = (SEARCH_FIELD.get(), SEARCH_CLEAR.get()) {
        x.hidden(f.ta_get_text().is_empty());
    }
}

fn search_reset_field() {
    let Some(f) = SEARCH_FIELD.get() else { return };
    f.ta_text("");
    if let Some(kb) = SEARCH_KB.get() {
        keyboard::reset(kb);
    }
    f.add_state(LV_STATE_FOCUSED);
    f.send_event(LV_EVENT_FOCUSED, std::ptr::null_mut());
    refresh_search_clear();
}

fn search_accept() {
    let Some(f) = SEARCH_FIELD.get() else { return };
    let text = f.ta_get_text();
    if text.is_empty() {
        return;
    }
    let kind = match ST.with(|s| s.search_kind) {
        1 => Kind::SearchAlbums,
        2 => Kind::SearchArtists,
        _ => Kind::SearchTracks,
    };
    run(Job { kind, text: text.to_string(), ..Default::default() });
}

fn open_search() {
    search_reset_field();
    switch_to(SEARCH.get());
}

fn build_search_page(screen: Obj, cfg: &GuiConfig) {
    screen.add_style(&STYLE_SCREEN, 0);
    settingsrow::title(screen, cfg, "tidal_search_tidal");
    let top = settingsrow::content_top(cfg);

    let field = Obj::textarea(screen);
    field.ta_one_line(true);
    field.ta_placeholder(&tr("artist_album_or_track"));
    field.size(cfg.screen_width - 2 * cfg.padding, 62);
    field.scrollbar_mode(LV_SCROLLBAR_MODE_OFF);
    field.align(LV_ALIGN_TOP_LEFT, cfg.padding, top);
    field.add_style(&STYLE_CARD, 0);
    field.style_radius(12, 0);
    field.style_border_width(0, 0);
    field.style_shadow_width(0, 0);
    field.style_pad_all(14, 0);
    // Room for the x, so a long query does not run underneath.
    field.style_pad_right(60, 0);
    field.style_text_font(font::ui24(), 0);
    keyboard::style_caret(field);
    field.on(LV_EVENT_VALUE_CHANGED, |_| refresh_search_clear());
    SEARCH_FIELD.set(Some(field));

    // The x on the right of the field, as in local search.
    let clear = plain_button(screen, 56);
    clear.align(LV_ALIGN_TOP_RIGHT, -cfg.padding - 4, top + (62 - 56) / 2);
    clear.hidden(true);
    clear.on(LV_EVENT_CLICKED, |_| search_reset_field());
    let icon = Obj::image(clear);
    icon.src(&ICON_CLEAR);
    icon.add_style(&STYLE_ICON, 0);
    icon.style_image_opa(OPA_70, 0);
    icon.center();
    SEARCH_CLEAR.set(Some(clear));

    let mut pills = [None; 3];
    for (i, key) in ["tracks_2", "albums", "artists"].into_iter().enumerate() {
        let pill = pill_button(screen);
        pill.size(140, 52);
        pill.align(LV_ALIGN_TOP_LEFT, cfg.padding + i as i32 * 150, top + 78);
        pill.on(LV_EVENT_CLICKED, move |_| {
            ST.with(|s| s.search_kind = i);
            paint_search_pills();
        });
        let label = Obj::label(pill);
        label.text(&tr(key));
        label.style_text_font(font::ui20(), 0);
        label.center();
        pills[i] = Some(pill);
    }
    SEARCH_PILLS.set(pills);
    paint_search_pills();

    SEARCH_KB.set(Some(keyboard::create(screen, cfg.screen_width, 316, field, Accept::Text("ok"), search_accept)));
    switcher::attach_back_gesture(Some(screen));
    theme::register_refresh(paint_search_pills);
}

// ---------------------------------------------------------------------------
// login
//
// Nothing is typed here: Tidal closed direct login for third-party programs,
// leaving the device-code flow. The player shows a code (and a QR), the user
// enters it on a phone, and Tidal is polled meanwhile -- by the worker, one
// poll at a time, paced by a GUI timer rather than a sleep loop that would
// hold the worker for minutes. Polling stops when the page is left.
// ---------------------------------------------------------------------------

fn login_stop() {
    let timer = ST.with(|s| {
        s.login_active = false;
        s.login_polling = false;
        s.login_timer.take()
    });
    if let Some(t) = timer {
        t.delete();
    }
}

/// The flow ended without signing in: say so, and offer a new code -- on an
/// expired code that is what nine users in ten want.
fn login_ended(message: &str) {
    login_stop();
    set_text(LOGIN_HINT.get(), "");
    set_text(LOGIN_MESSAGE.get(), &if message.is_empty() { tr("tidal_sign_in_failed") } else { message.to_string() });
    for o in [LOGIN_QR.get(), LOGIN_URL.get(), LOGIN_CODE.get(), LOGIN_SPIN.get()] {
        set_hidden(o, true);
    }
    set_hidden(LOGIN_MESSAGE.get(), false);
    set_hidden(LOGIN_RETRY.get(), false);
}

fn login_failed(why: &str) {
    if ST.with(|s| s.login_active) {
        login_ended(why);
    }
}

fn login_poll_result(state: LoginState) {
    let active = ST.with(|s| {
        s.login_polling = false;
        s.login_active
    });
    // Success counts even if the page stopped waiting: the tokens are written,
    // and "code expired" to someone who typed in time would be a lie.
    if !active && state != LoginState::Ok {
        return;
    }
    match state {
        LoginState::Pending => {}
        LoginState::Ok => {
            login_stop();
            rebuild_home();
            if LOGIN.get() == Some(lv::screen_active()) {
                switch_to(screen());
            }
            toast::success("signed_in");
        }
        LoginState::Expired => login_ended(&tr("tidal_the_code_has_expired")),
        LoginState::Error => login_ended(""),
    }
}

fn login_tick() {
    let job = ST.with(|s| {
        if !s.login_active {
            return Err(false);
        }
        s.login_elapsed += 1;
        let login = s.login.as_ref().ok_or(false)?;
        // Past its lifetime Tidal no longer knows the code.
        if login.expires_secs > 0 && s.login_elapsed >= login.expires_secs {
            return Err(true);
        }
        let interval = if login.interval_secs > 0 { login.interval_secs } else { 2 };
        if s.login_elapsed % interval != 0 || s.login_polling {
            return Err(false);
        }
        let job = Job { kind: Kind::LoginPoll, login: Some(login.clone()), ..Default::default() };
        s.login_polling = true;
        Ok(job)
    });
    match job {
        Ok(j) => run(j),
        Err(true) => login_ended(&tr("tidal_the_code_has_expired")),
        Err(false) => {}
    }
}

fn login_code_arrived(login: Login) {
    if !ST.with(|s| s.login_active) {
        return;
    }
    set_text(LOGIN_CODE.get(), &login.user_code);
    set_hidden(LOGIN_CODE.get(), false);
    // The QR first: if it generates, the wording says scan, not type.
    let url = &login.verification_url;
    let qr_ok = LOGIN_QR.get().is_some_and(|qr| {
        !url.is_empty() && unsafe { lv_qrcode_update(qr.raw(), url.as_ptr().cast(), url.len() as u32) } == LV_RESULT_OK
    });
    set_hidden(LOGIN_QR.get(), !qr_ok);
    set_hidden(LOGIN_URL.get(), qr_ok);
    if qr_ok {
        set_text(LOGIN_HINT.get(), &tr("tidal_login_qr_note"));
    } else {
        set_text(LOGIN_HINT.get(), &tr("tidal_login_address_note"));
        set_text(LOGIN_URL.get(), url);
    }
    set_hidden(LOGIN_SPIN.get(), false);
    set_hidden(LOGIN_MESSAGE.get(), true);
    set_hidden(LOGIN_RETRY.get(), true);

    let need_timer = ST.with(|s| {
        s.login = Some(login);
        s.login_elapsed = 0;
        s.login_timer.is_none()
    });
    if need_timer {
        let t = Timer::new(1000, |_| login_tick());
        ST.with(|s| s.login_timer = Some(t));
    }
}

fn login_start() {
    login_stop();
    ST.with(|s| {
        s.login_active = true;
        s.login_elapsed = 0;
        s.login = None;
    });
    set_text(LOGIN_HINT.get(), &tr("tidal_asking_code"));
    set_text(LOGIN_URL.get(), "");
    set_text(LOGIN_CODE.get(), "");
    set_hidden(LOGIN_URL.get(), true);
    set_hidden(LOGIN_CODE.get(), true);
    set_hidden(LOGIN_SPIN.get(), false);
    set_hidden(LOGIN_MESSAGE.get(), true);
    set_hidden(LOGIN_RETRY.get(), true);
    run(Job::new(Kind::LoginBegin));
}

fn open_login() {
    switch_to(LOGIN.get());
    login_start();
}

fn paint_login() {
    let t = theme::theme();
    if let Some(u) = LOGIN_URL.get() {
        u.style_text_color(t.accent, 0);
    }
    if let Some(c) = LOGIN_CODE.get() {
        c.style_text_color(t.text_primary, 0);
    }
    if let Some(r) = LOGIN_RETRY.get() {
        r.style_bg_color(t.accent, 0);
        if let Some(l) = r.child(0) {
            l.style_text_color(lv::WHITE, 0);
        }
    }
}

fn wrapped_label(parent: Obj, f: lv::Font) -> Obj {
    let l = Obj::label(parent);
    l.long_mode(LV_LABEL_LONG_MODE_WRAP);
    l.width(lv::pct(100));
    l.style_text_align(LV_TEXT_ALIGN_CENTER, 0);
    l.style_text_font(f, 0);
    l.text("");
    l
}

fn build_login_page(screen: Obj, cfg: &GuiConfig) {
    screen.add_style(&STYLE_SCREEN, 0);
    settingsrow::title(screen, cfg, "tidal_sign_in_to_tidal");
    let top = settingsrow::content_top(cfg);

    // One centred column, readable from a distance with a phone in hand.
    let bx = Obj::new_obj(screen);
    bx.size(cfg.screen_width - 2 * cfg.padding, SIZE_CONTENT);
    bx.align(LV_ALIGN_TOP_MID, 0, top + 20);
    bx.style_bg_opa(OPA_TRANSP, 0);
    bx.style_border_width(0, 0);
    bx.style_pad_all(0, 0);
    bx.style_pad_row(22, 0);
    bx.scrollable(false);
    bx.flex_flow(LV_FLEX_FLOW_COLUMN);
    bx.flex_align(LV_FLEX_ALIGN_START, LV_FLEX_ALIGN_CENTER, LV_FLEX_ALIGN_CENTER);

    let hint = wrapped_label(bx, font::ui20());
    hint.add_style(&STYLE_TEXT, 0);
    LOGIN_HINT.set(Some(hint));

    // The QR encodes the URL that already carries the code. Fixed black on
    // white, not theme colours: it is an optical target.
    let qr = Obj::from_raw(unsafe { lv_qrcode_create(bx.raw()) });
    if let Some(qr) = qr {
        unsafe {
            lv_qrcode_set_size(qr.raw(), LOGIN_QR_SIZE);
            lv_qrcode_set_dark_color(qr.raw(), lv::BLACK);
            lv_qrcode_set_light_color(qr.raw(), lv::WHITE);
        }
        qr.style_border_color(lv::WHITE, 0);
        qr.style_border_width(LOGIN_QR_QUIET, 0);
        qr.style_bg_color(lv::WHITE, 0);
        qr.style_bg_opa(OPA_COVER, 0);
    }
    LOGIN_QR.set(qr);

    // The written URL, only when the QR could not be generated: a refusing
    // library must not be a dead end.
    let url = wrapped_label(bx, font::ui26());
    LOGIN_URL.set(Some(url));

    // The code, bold on one line: clipped, not wrapped (five letters broken in
    // half are worse), spaced so neighbours are not confused while copying.
    let code = Obj::label(bx);
    code.long_mode(LV_LABEL_LONG_MODE_CLIP);
    code.style_text_font(font::ui36_bold(), 0);
    code.style_text_letter_space(5, 0);
    code.text("");
    LOGIN_CODE.set(Some(code));

    let spin = spinner::create(bx, &ICON_LOADER_BIG);
    LOGIN_SPIN.set(Some(spin));

    let message = wrapped_label(bx, font::ui20());
    message.add_style(&STYLE_TEXT_DIM, 0);
    LOGIN_MESSAGE.set(Some(message));

    let retry = pill_button(bx);
    retry.size(SIZE_CONTENT, 56);
    retry.style_pad_hor(22, 0);
    retry.on(LV_EVENT_CLICKED, |_| {
        if !switcher::back_drag_active() {
            login_start();
        }
    });
    let rl = Obj::label(retry);
    rl.text(&tr("tidal_ask_for_a_new_code"));
    rl.style_text_font(font::ui20(), 0);
    rl.center();
    LOGIN_RETRY.set(Some(retry));

    for o in [url, code, spin, message, retry] {
        o.hidden(true);
    }

    let note = Obj::label(screen);
    note.long_mode(LV_LABEL_LONG_MODE_WRAP);
    note.width(cfg.screen_width - 2 * cfg.padding);
    note.align(LV_ALIGN_BOTTOM_MID, 0, -cfg.padding - 10);
    note.style_text_align(LV_TEXT_ALIGN_CENTER, 0);
    note.add_style(&STYLE_TEXT_DIM, 0);
    note.style_text_font(font::ui18(), 0);
    note.text(&tr("tidal_login_privacy_note"));

    paint_login();
    theme::register_refresh(paint_login);
    // However the page is left, the polling stops.
    screen.on(LV_EVENT_SCREEN_UNLOADED, |_| login_stop());
    switcher::attach_back_gesture(Some(screen));
}

// ---------------------------------------------------------------------------
// Tidal settings: quality as pills, sign-out as a row
// ---------------------------------------------------------------------------

fn quality_refresh() {
    let current = tidal::quality();
    for (i, p) in QUALITY_PILLS.get().into_iter().enumerate() {
        paint_pill(p, QUALITY_VALUES[i] == current);
    }
}

fn do_logout() {
    tidal::logout();
    // That account's favourites and playlists would be lies under another.
    SYNC.forget();
    // And its downloaded tracks are of no use to anyone. Not the covers: that
    // directory is shared with Qobuz.
    tidalcache::clear();
    rebuild_home();
    toast::success("signed_out");
}

fn ask_logout() {
    // Just the question: the downloaded tracks go too, but they are transient
    // files the user never put there.
    let msg = trf("sign_out_confirm_note", &[&tidal::display_name()]);
    confirm::show(Some("tidal_sign_out_of_tidal"), Some(&msg), Some("leave"), Some(Box::new(do_logout)));
}

fn build_settings_page(screen: Obj, cfg: &GuiConfig) {
    let container = settingsrow::page(screen, cfg, "tidal_settings");

    // Name on top, four pills below, like "Replay gain" on the Music page.
    let card = Obj::new_obj(container);
    card.width(lv::pct(100));
    card.height(SIZE_CONTENT);
    card.add_style(&STYLE_CARD, 0);
    card.style_radius(12, 0);
    card.style_border_width(0, 0);
    card.style_shadow_width(0, 0);
    card.style_pad_all(20, 0);
    card.style_pad_row(18, 0);
    card.scrollable(false);
    card.event_bubble(true);
    card.flex_flow(LV_FLEX_FLOW_COLUMN);
    card.flex_align(LV_FLEX_ALIGN_START, LV_FLEX_ALIGN_START, LV_FLEX_ALIGN_START);

    let name = Obj::label(card);
    name.text(&tr("audio_quality"));
    name.add_style(&STYLE_TEXT, 0);
    name.style_text_font(font::ui24(), 0);

    let row = Obj::new_obj(card);
    row.size(lv::pct(100), SIZE_CONTENT);
    row.style_bg_opa(OPA_TRANSP, 0);
    row.style_border_width(0, 0);
    row.style_pad_all(0, 0);
    row.style_pad_gap(12, 0);
    row.scrollable(false);
    row.event_bubble(true);
    row.flex_flow(LV_FLEX_FLOW_ROW_WRAP);
    row.flex_align(LV_FLEX_ALIGN_START, LV_FLEX_ALIGN_CENTER, LV_FLEX_ALIGN_START);

    let mut pills = [None; 4];
    for (i, p) in pills.iter_mut().enumerate() {
        let b = pill_button(row);
        b.size(SIZE_CONTENT, 56);
        b.style_pad_hor(22, 0);
        b.on(LV_EVENT_CLICKED, move |_| {
            if !switcher::back_drag_active() {
                tidal::set_quality(QUALITY_VALUES[i]);
                quality_refresh();
            }
        });
        let label = Obj::label(b);
        label.text(&tr(QUALITY_NAMES[i]));
        label.style_text_font(font::ui22(), 0);
        label.center();
        *p = Some(b);
    }
    QUALITY_PILLS.set(pills);

    settingsrow::action(container, "leave", |_| ask_logout());
    quality_refresh();
    theme::register_refresh(quality_refresh);
    switcher::attach_back_gesture(Some(screen));
}

// ---------------------------------------------------------------------------
// the main page
// ---------------------------------------------------------------------------

/// The gear and the magnifier: only when signed in, or there is nothing to
/// configure or search.
fn update_corner_buttons() {
    let visible = tidal::configured() && tidal::logged_in();
    set_hidden(SETTINGS_BTN.get(), !visible);
    set_hidden(SEARCH_BTN.get(), !visible);
}

/// The Music page's corner button: 56 px, stepped leftwards from the right.
fn corner_button(screen: Obj, cfg: &GuiConfig, slot: i32, glyph: &'static Icon, cb: fn()) -> Obj {
    let button = plain_button(screen, 56);
    button.align(LV_ALIGN_TOP_RIGHT, -cfg.padding - slot * (56 + 6), cfg.padding + cfg.top_bar_height);
    let icon = Obj::image(button);
    icon.src(glyph);
    icon.add_style(&STYLE_ICON, 0);
    icon.center();
    button.on(LV_EVENT_CLICKED, move |_| cb());
    button
}

fn featured_job(slot: usize) {
    run(Job {
        kind: Kind::Featured,
        index: slot,
        text2: FEATURED_TYPES[slot].into(),
        text: tr(FEATURED_NAMES[slot]),
        ..Default::default()
    });
}

/// The row goes and nothing else happens: the showcases are a bonus, and an
/// apology where a row of covers should be is worse than one row fewer.
fn featured_gone(slot: usize) {
    if slot < 3 {
        ST.with(|s| s.featured_hidden[slot] = true);
        rebuild_home();
    }
}

fn wifi_is_connected() -> bool {
    #[cfg(target_arch = "mips")]
    {
        use sonix_system::net::wifi;
        let s = wifi::status();
        s.state == wifi::State::Connected && !s.ip.is_empty()
    }
    // The simulator has a network but no wlan0 to ask about.
    #[cfg(not(target_arch = "mips"))]
    true
}

fn rebuild_home() {
    let Some(home) = HOME.get() else { return };
    home.clean();
    update_corner_buttons();

    if !tidal::configured() {
        let note = Obj::label(home);
        note.long_mode(LV_LABEL_LONG_MODE_WRAP);
        note.width(lv::pct(100));
        note.add_style(&STYLE_TEXT_DIM, 0);
        note.style_text_font(font::ui20(), 0);
        note.text(&tr("api_keys_unavailable"));
        return;
    }
    // The network before the login: signing in is a conversation with Tidal's
    // servers, so without a network the notice says what is really missing.
    if !wifi_is_connected() {
        let note = Obj::label(home);
        note.long_mode(LV_LABEL_LONG_MODE_WRAP);
        note.width(lv::pct(100));
        note.add_style(&STYLE_TEXT, 0); // normal colour: it is an instruction
        note.style_text_font(font::ui22(), 0);
        note.style_text_align(LV_TEXT_ALIGN_CENTER, 0);
        note.style_pad_hor(4, 0);
        note.style_pad_top(14, 0);
        note.text(&tr("enable_wi_fi_first"));
        let (row, _) = settingsrow::add(home, "wi_fi_settings", false, |_| switch_to(screens::WIFISETTINGS.get()));
        row.style_margin_top(16, 0);
        return;
    }
    if !tidal::logged_in() {
        settingsrow::add(home, "sign_in", false, |_| open_login());
        return;
    }
    // No "Search" row: it is the magnifier in the corner.
    for (key, kind) in
        [("favourite_tracks", Kind::FavTracks), ("favourite_albums", Kind::FavAlbums), ("my_playlists", Kind::UserPlaylists)]
    {
        settingsrow::add(home, key, false, move |_| run(Job::new(kind)));
    }
    let hidden = ST.with(|s| s.featured_hidden);
    for slot in (0..3).filter(|&i| !hidden[i]) {
        settingsrow::add(home, FEATURED_NAMES[slot], false, move |_| featured_job(slot));
    }
}

fn set_roots() {
    // The card may have come or gone; without one there is nowhere to
    // download to.
    let root = sonix_system::device::sd_root();
    tidalcache::set_root(root.as_deref().unwrap_or(""));
    qobuzart::set_root(root.as_deref());
}

fn home_loaded() {
    set_roots();
    // Every showcase is tried again: last time may have been a one-second
    // disconnection.
    ST.with(|s| s.featured_hidden = [false; 3]);
    // Rebuilt on every visit: the network, the keys and the login (a Tidal
    // token lasts a week and its refresh may have failed) can all change.
    rebuild_home();
}

/// Opens the track list of a Tidal album from outside: the player's "show
/// album" for a Tidal track. False when it cannot be done (not logged in,
/// missing id).
pub fn open_album(id: &str, title: &str) -> bool {
    if id.is_empty() || !tidal::logged_in() {
        return false;
    }
    let text = if title.is_empty() { tr("tidal") } else { title.to_string() };
    run(Job { kind: Kind::AlbumTracks, id_text: id.into(), text, ..Default::default() });
    true
}

pub fn init(cfg: &GuiConfig) {
    let make = |s: &Ui<Option<Obj>>| {
        let o = s.get().unwrap_or_else(Obj::screen);
        s.set(Some(o));
        o
    };
    let (main, list, search, login, settings) = (make(&TIDAL), make(&LIST), make(&SEARCH), make(&LOGIN), make(&SETTINGS));

    let home = settingsrow::page(main, cfg, "tidal");
    HOME.set(Some(home));
    // Two buttons top right: the title must know the corner is taken.
    settingsrow::title_corner_slots(settingsrow::page_title(main), cfg, 2);
    SETTINGS_BTN.set(Some(corner_button(main, cfg, 0, &ICON_MUSIC_SETTINGS, || {
        quality_refresh();
        switch_to(SETTINGS.get());
    })));
    SEARCH_BTN.set(Some(corner_button(main, cfg, 1, &ICON_SEARCH, open_search)));

    build_list_page(list, cfg);
    build_search_page(search, cfg);
    build_settings_page(settings, cfg);
    build_login_page(login, cfg);
    build_busy_layer();
    tidalcache::set_slow_start_cb(Some(worker::on_slow_start));

    // Added, not set: Qobuz sits alongside. A non-Tidal path answers at once.
    device_state::add_prepare_cb(prepare_track);

    // The queue watchdog: tracks, not frames, so once a second is enough.
    Timer::new(1000, |_| worker::queue_watch());
    // Created paused: the first cover request resumes it.
    let art = Timer::new(120, art_poll);
    art.pause();
    ART_TIMER.set(Some(art));
    let drop = Timer::new(ART_DROP_DELAY_MS, |t| {
        t.pause();
        art_drop_pictures();
    });
    drop.pause();
    ART_DROP_TIMER.set(Some(drop));

    set_roots();
    rebuild_home();

    main.on(LV_EVENT_SCREEN_LOADED, |_| home_loaded());
    switcher::attach_back_gesture(Some(main));
    player::sheet_attach_drag(main, true);
    player::sheet_attach_drag(home, true);
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::testutil::{with_lvgl, H, W};

    #[test]
    fn tidal_details() {
        assert_eq!(duration_text(222), "3:42");
        assert_eq!(duration_text(0), "");
        let t = Track { artist: "A".into(), duration: 61, streamable: true, ..Default::default() };
        assert_eq!(track_detail(&t), "A \u{b7} 1:01");
        let h = Track { hires: true, sample_rate: 96000, bit_depth: 24, ..t.clone() };
        assert_eq!(track_detail(&h), "A \u{b7} 24 bit 96 kHz \u{b7} 1:01");
        let a = Album { artist: "B".into(), released: "2001".into(), ..Default::default() };
        assert_eq!(album_detail(&a), "B \u{b7} 2001");
        assert_eq!(artist_detail(&Artist::default()), "");
        assert_eq!(worker::path_stem("/c/12.flac"), "/c/12.");
        assert_eq!(worker::page_want(180), 20);
        assert!(more_after(PAGE_LIMIT, 100) && !more_after(PAGE_LIMIT, MAX_HELD) && !more_after(3, 3));
    }

    #[test]
    fn tidal_kinds() {
        assert_eq!(Kind::Featured.family(), Family::Albums);
        assert_eq!(Kind::FavTracks.row_menu(), RowMenu::TrackRemove);
        assert!(!Kind::Play.is_list() && Kind::UserPlaylists.is_list());
        let a = Job { kind: Kind::AlbumTracks, id_text: "1".into(), ..Default::default() };
        let b = Job { offset: 50, ..a.clone() };
        assert!(a.same_list(&b));
        assert!(!a.same_list(&Job { id_text: "2".into(), ..a.clone() }));
    }

    #[test]
    fn tidal_pages_build_and_load() {
        with_lvgl(|| {
            let cfg = GuiConfig { screen_width: W, screen_height: H, padding: 12, top_bar_height: 48, sd_root_path: "/tmp".into() };
            screens::create_all();
            crate::shell::confirm::init(&cfg);
            crate::shell::popover::init();
            init(&cfg);
            for s in [screen(), list_screen(), SEARCH.get(), SETTINGS.get()].into_iter().flatten() {
                s.send_event(LV_EVENT_SCREEN_LOADED, std::ptr::null_mut());
            }
            // A list drawn from canned results; no cover URL, so no network.
            ST.with(|s| {
                s.list_kind = Kind::SearchTracks;
                s.tracks = vec![Track { title: "x".into(), streamable: true, ..Default::default() }];
            });
            fill_list(0, "t");
            assert_eq!(LIST_CONTAINER.get().map(|c| c.child_count()), Some(1));
            art_drop_pictures();
            art_forget_rows();
        });
    }
}
