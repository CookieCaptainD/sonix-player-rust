//! The Qobuz pages (qobuzpage.c): the main one, sign-in, search, the Qobuz
//! settings and the results list (a single list, reused for tracks, albums,
//! artists and playlists).
//!
//! Everything that talks to the network BLOCKS, so none of it runs on the UI
//! thread: there is a single worker with a single slot for the job to do, and
//! results come back through gui::post. One slot rather than a queue: touching
//! a second entry while the first is still loading means the second is what
//! matters, and the first is dropped.

mod play;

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
use crate::streaming::qobuzart;
use sonix_system::core::lang::{tr, trf};
use sonix_system::streaming::qobuz::{self, Album, Artist, Playlist, Track};
use sonix_system::streaming::qobuzcache;
use sonix_system::streaming::qobuzsync::SYNC;
use std::sync::{Condvar, Mutex};

const PAGE_LIMIT: usize = 50;
// Four pages held, as for radio stations. Reaching the bottom asks for another
// fifty; past this cap the list really stops, on a device with 64 MB in total.
const MAX_HELD: usize = 4 * PAGE_LIMIT;
// Side of a row thumbnail, in pixels.
const ROW_THUMB: i32 = 60;
// The list's back history inside the page.
const HISTORY_DEPTH: usize = 8;
// Two hundred 60x60 thumbnails is 1.4 MB, so they are given back a while after
// the page is left. Not at once: tapping a row goes to the player and coming
// straight back is the ordinary way to use this page.
const ART_DROP_DELAY_MS: u32 = 20000;

#[derive(Clone, Copy, PartialEq, Eq, Debug, Default)]
enum Kind {
    #[default]
    None,
    Login,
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
        !matches!(self, Kind::None | Kind::Login | Kind::Play)
    }
    fn is_tracks(self) -> bool {
        matches!(self, Kind::SearchTracks | Kind::AlbumTracks | Kind::PlaylistTracks | Kind::FavTracks)
    }
    fn is_albums(self) -> bool {
        matches!(self, Kind::SearchAlbums | Kind::FavAlbums | Kind::ArtistAlbums | Kind::Featured)
    }
}

/// What the ellipsis of a row offers. Search results add to favourites, the
/// favourites lists remove, "My playlists" deletes.
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
enum RowMenu {
    None,
    TrackAdd,
    TrackRemove,
    AlbumAdd,
    AlbumRemove,
    PlaylistDelete,
}

fn row_menu_kind(kind: Kind) -> RowMenu {
    match kind {
        Kind::SearchTracks | Kind::AlbumTracks | Kind::PlaylistTracks => RowMenu::TrackAdd,
        Kind::FavTracks => RowMenu::TrackRemove,
        Kind::SearchAlbums | Kind::ArtistAlbums | Kind::Featured => RowMenu::AlbumAdd,
        Kind::FavAlbums => RowMenu::AlbumRemove,
        Kind::UserPlaylists => RowMenu::PlaylistDelete,
        _ => RowMenu::None,
    }
}

#[derive(Clone, Default, Debug)]
struct Job {
    kind: Kind,
    /// Search terms, a list's title, or the user name.
    text: String,
    /// The password.
    text2: String,
    /// An album identifier.
    id_text: String,
    id: i64,
    /// Which track playback starts from...
    index: usize,
    /// ...of these (a snapshot of the list).
    tracks: Vec<Track>,
    /// First entry of this page: 0 = a new list.
    offset: usize,
}

impl Job {
    fn new(kind: Kind) -> Job {
        Job { kind, ..Default::default() }
    }
    /// Re-reading the SAME list (after removing a favourite, say) is not a
    /// step forward. The whole job is compared, not just its kind, otherwise
    /// two albums in a row would not stack.
    fn same_list(&self, o: &Job) -> bool {
        self.kind == o.kind && self.id == o.id && self.id_text == o.id_text && self.text == o.text
    }
}

enum Payload {
    None,
    Tracks(Vec<Track>),
    Albums(Vec<Album>),
    Artists(Vec<Artist>),
    Playlists(Vec<Playlist>),
}

struct Outcome {
    kind: Kind,
    serial: u32,
    from: usize,
    payload: Payload,
    title: String,
    error: String,
}

/// The cover of one row.
#[derive(Default)]
struct RowArt {
    thumb: Option<Obj>,
    url: String,
    /// Boxed: the image descriptor LVGL points at lives inside, and must not
    /// move when the vector grows.
    image: Option<Box<CoverImage>>,
    /// This row asked for its cover and did not get one. The pass restarts
    /// every time a slot frees up, so without this one broken row would be
    /// asked for forever and keep a slot from the rows that can be served.
    failed: bool,
}

struct State {
    tracks: Vec<Track>,
    albums: Vec<Album>,
    artists: Vec<Artist>,
    playlists: Vec<Playlist>,
    /// What the held results are, and so what a row tap does.
    list_kind: Kind,
    /// The last page came back full, so there may be another; and one request
    /// at a time.
    page_more: bool,
    page_loading: bool,
    /// The page's own back history: every list lives on one reused screen, so
    /// the screen manager has nothing to stack.
    history: Vec<Job>,
    current: Option<Job>,
    /// The row the menu was opened on (the menu is modal: only one).
    menu_index: Option<usize>,
    rows: Vec<RowArt>,
    /// Which row holds each cover slot right now.
    slot_owner: [Option<usize>; qobuzart::SLOTS],
    search_kind: usize,
}

static ST: UiRef<State> = UiRef::new(State {
    tracks: Vec::new(),
    albums: Vec::new(),
    artists: Vec::new(),
    playlists: Vec::new(),
    list_kind: Kind::None,
    page_more: false,
    page_loading: false,
    history: Vec::new(),
    current: None,
    menu_index: None,
    rows: Vec::new(),
    slot_owner: [None; qobuzart::SLOTS],
    search_kind: 0,
});

impl State {
    fn count(&self) -> usize {
        match self.list_kind {
            k if k.is_tracks() => self.tracks.len(),
            k if k.is_albums() => self.albums.len(),
            Kind::SearchArtists => self.artists.len(),
            Kind::UserPlaylists => self.playlists.len(),
            _ => 0,
        }
    }
}

static SCREEN: Ui<Option<Obj>> = Ui::new(None);
static LIST: Ui<Option<Obj>> = Ui::new(None);
static SEARCH: Ui<Option<Obj>> = Ui::new(None);
static LOGIN: Ui<Option<Obj>> = Ui::new(None);
static SETTINGS: Ui<Option<Obj>> = Ui::new(None);

static HOME: Ui<Option<Obj>> = Ui::new(None);
static CORNER: Ui<[Option<Obj>; 2]> = Ui::new([None; 2]); // settings, search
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
static USER_FIELD: Ui<Option<Obj>> = Ui::new(None);
static PASSWORD_FIELD: Ui<Option<Obj>> = Ui::new(None);
static EYE_ICON: Ui<Option<Obj>> = Ui::new(None);
static LOGIN_KB: Ui<Option<Keyboard>> = Ui::new(None);
static QUALITY_PILLS: Ui<[Option<Obj>; 4]> = Ui::new([None; 4]);

/// The token that claims the cover slots: only its address matters.
static ART_OWNER: u8 = 0;
fn art_owner() -> *const () {
    (&ART_OWNER as *const u8).cast()
}

/// The main page, for the streaming grid.
pub fn screen() -> Option<Obj> {
    SCREEN.get()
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

fn on_list_screen() -> bool {
    list_screen() == Some(lv::screen_active())
}

fn dragging() -> bool {
    switcher::back_drag_active() || player::sheet_drag_active()
}

// ---------------------------------------------------------------------------
// the worker
// ---------------------------------------------------------------------------

struct Slot {
    pending: Option<Job>,
    /// Bumped by every submit: a late result for an older list is dropped.
    serial: u32,
    started: bool,
}

static JOB: Mutex<Slot> = Mutex::new(Slot { pending: None, serial: 0, started: false });
static JOB_READY: Condvar = Condvar::new();

fn submit(job: Job) {
    let spawn = {
        let mut s = JOB.lock().unwrap_or_else(|e| e.into_inner());
        s.pending = Some(job);
        s.serial = s.serial.wrapping_add(1);
        !std::mem::replace(&mut s.started, true)
    };
    if spawn && std::thread::Builder::new().name("qobuz".into()).spawn(worker_main).is_err() {
        JOB.lock().unwrap_or_else(|e| e.into_inner()).started = false;
    }
    JOB_READY.notify_one();
}

fn current_serial() -> u32 {
    JOB.lock().unwrap_or_else(|e| e.into_inner()).serial
}

/// At most `max` characters: a title is a line, not a paragraph.
fn clip(s: &str, max: usize) -> String {
    s.chars().take(max).collect()
}

fn worker_main() {
    loop {
        let (job, serial) = {
            let mut s = JOB.lock().unwrap_or_else(|e| e.into_inner());
            loop {
                if let Some(j) = s.pending.take() {
                    break (j, s.serial);
                }
                s = JOB_READY.wait(s).unwrap_or_else(|e| e.into_inner());
            }
        };
        let outcome = run_job(job, serial);
        gui::post(move || job_done(outcome));
    }
}

fn run_job(job: Job, serial: u32) -> Outcome {
    // Where this page starts: 0 is a new list, anything higher continues it.
    let off = if job.offset < MAX_HELD { job.offset } else { 0 };
    let want = (MAX_HELD - off).min(PAGE_LIMIT);
    let named = clip(&job.text, 150);
    let mut out = Outcome { kind: job.kind, serial, from: off, payload: Payload::None, title: String::new(), error: String::new() };

    fn wrap<T>(v: Option<Vec<T>>, f: fn(Vec<T>) -> Payload) -> Option<Payload> {
        v.map(f)
    }
    let (payload, title) = match job.kind {
        Kind::Login => {
            if !qobuz::login(&job.text, &job.text2) {
                out.error = qobuz::last_error();
            }
            return out;
        }
        Kind::Play => {
            out.error = play::do_play(&job.tracks, job.index).unwrap_or_default();
            return out;
        }
        Kind::None => return out,
        Kind::SearchTracks => (wrap(qobuz::search_tracks(&job.text, off, want), Payload::Tracks), named),
        Kind::SearchAlbums => (wrap(qobuz::search_albums(&job.text, off, want), Payload::Albums), named),
        Kind::SearchArtists => (wrap(qobuz::search_artists(&job.text, off, want), Payload::Artists), named),
        Kind::AlbumTracks => (wrap(qobuz::album_tracks(&job.id_text, off, want), Payload::Tracks), named),
        Kind::ArtistAlbums => (wrap(qobuz::artist_albums(job.id, off, want), Payload::Albums), named),
        Kind::PlaylistTracks => (wrap(qobuz::playlist_tracks(job.id, off, want), Payload::Tracks), named),
        Kind::FavTracks => (wrap(qobuz::favorite_tracks(off, want), Payload::Tracks), tr("favourite_tracks")),
        Kind::FavAlbums => (wrap(qobuz::favorite_albums(off, want), Payload::Albums), tr("favourite_albums")),
        Kind::UserPlaylists => (wrap(qobuz::user_playlists(off, want), Payload::Playlists), tr("my_playlists")),
        Kind::Featured => (wrap(qobuz::featured_albums("new-releases", off, want), Payload::Albums), tr("new_releases")),
    };
    match payload {
        Some(p) => out.payload = p,
        None => out.error = qobuz::last_error(),
    }
    out.title = title;
    out
}

/// Appends `got` to `held` (or replaces it, for a new list), keeping at most
/// MAX_HELD. Returns how many arrived.
fn merge<T>(held: &mut Vec<T>, mut got: Vec<T>, from: usize) -> usize {
    held.truncate(from);
    got.truncate(MAX_HELD.saturating_sub(held.len()));
    let n = got.len();
    held.append(&mut got);
    n
}

/// What comes back from the worker, on the UI thread.
fn job_done(o: Outcome) {
    // A list for a request that no longer matters: another list has been
    // asked for since. (Playback and sign-in results always count.)
    if o.kind.is_list() && o.serial != current_serial() {
        ST.with(|s| s.page_loading = false);
        return;
    }
    busy_hide();
    if !o.error.is_empty() {
        gui::notify_popup(&o.error);
        ST.with(|s| s.page_loading = false);
        return;
    }
    match o.kind {
        Kind::Login => {
            rebuild_home();
            switch_to(screen());
            toast::success("signed_in");
        }
        // Nothing: the worker opened the player the instant the music started,
        // and reopening it now would tear away whatever page is open since.
        Kind::Play | Kind::None => {}
        kind => {
            let from = o.from;
            let got = ST.with(|s| {
                s.list_kind = kind;
                match o.payload {
                    Payload::Tracks(v) => merge(&mut s.tracks, v, from),
                    Payload::Albums(v) => merge(&mut s.albums, v, from),
                    Payload::Artists(v) => merge(&mut s.artists, v, from),
                    Payload::Playlists(v) => merge(&mut s.playlists, v, from),
                    Payload::None => 0,
                }
            });
            fill_list(from, &o.title);
            // A full last page probably means there is another; a short one
            // means the list really ended.
            ST.with(|s| {
                s.page_loading = false;
                s.page_more = got == PAGE_LIMIT && s.count() < MAX_HELD;
            });
            if !on_list_screen() && from == 0 {
                switch_to(list_screen());
            }
        }
    }
}

// The busy veil: a spinner, no text -- understood without reading. Only for
// requests that lead to a list, because it blocks touching a second entry
// while the first is still arriving. Playback does not raise it: the track
// starts while still downloading, so there is no wait to show.
fn busy_show() {
    if let Some(b) = BUSY.get() {
        b.hidden(false);
        b.move_foreground();
    }
}

fn busy_hide() {
    if let Some(b) = BUSY.get() {
        b.hidden(true);
    }
}

fn build_busy_layer() {
    let layer = Obj::new_obj(lv::layer_sys());
    layer.size(lv::pct(100), lv::pct(100));
    layer.pos(0, 0);
    layer.style_bg_color(lv::hex(0), 0);
    layer.style_bg_opa(OPA_50, 0);
    layer.style_border_width(0, 0);
    layer.style_radius(0, 0);
    layer.scrollable(false);
    layer.hidden(true);
    layer.flex_flow(LV_FLEX_FLOW_COLUMN);
    layer.flex_align(LV_FLEX_ALIGN_CENTER, LV_FLEX_ALIGN_CENTER, LV_FLEX_ALIGN_CENTER);
    // White rather than the theme colour: under it is 50% black over any page.
    let spin = spinner::create(layer, &ICON_LOADER_BIG);
    spin.style_image_recolor(lv::hex(0xFFFFFF), 0);
    spin.style_image_recolor_opa(OPA_COVER, 0);
    BUSY.set(Some(layer));
}

// ---------------------------------------------------------------------------
// going back, and running jobs
// ---------------------------------------------------------------------------

/// Peek for the back-swipe guard: is there a step to consume in the page?
fn list_back_has_step() -> bool {
    ST.with(|s| !s.history.is_empty())
}

fn list_back_guard() -> bool {
    let previous = ST.with(|s| {
        let p = s.history.pop();
        // Re-submitted without stacking: this IS the step back.
        s.current = p.clone();
        s.page_more = false;
        s.page_loading = false;
        p
    });
    let Some(previous) = previous else { return false }; // leave the page
    busy_show();
    submit(previous);
    true
}

fn run(job: Job) {
    if job.kind.is_list() {
        let on_list = on_list_screen();
        ST.with(|s| {
            // A list opened from a list: the previous one is remembered, or the
            // step back would skip it.
            match &s.current {
                Some(cur) if on_list && !cur.same_list(&job) && s.history.len() < HISTORY_DEPTH => {
                    let c = cur.clone();
                    s.history.push(c);
                }
                _ if !on_list => s.history.clear(), // entering from outside
                _ => {}
            }
            s.current = Some(job.clone());
            // A new list: the old one's pagination must not fire meanwhile.
            s.page_more = false;
            s.page_loading = false;
        });
    }
    if job.kind != Kind::Play {
        busy_show();
    }
    submit(job);
}

// Another page when scrolling nears the bottom. No veil and no history entry:
// it is the SAME list continuing, and the rows there stay usable meanwhile.
fn maybe_load_more() {
    if !on_list_screen() || dragging() {
        return;
    }
    let Some(c) = LIST_CONTAINER.get() else { return };
    // Within a screen of the bottom is close enough: the request takes a
    // moment, and reaching the last row to find the list stops is what this
    // replaces.
    if c.scroll_bottom() > c.get_height() {
        return;
    }
    let job = ST.with(|s| {
        let cur = s.current.as_ref().filter(|j| j.kind.is_list())?;
        if s.page_loading || !s.page_more {
            return None;
        }
        s.page_loading = true;
        Some(Job { offset: s.count(), ..cur.clone() })
    });
    if let Some(j) = job {
        submit(j);
    }
}

// Re-reads the list on screen: after removing a favourite or deleting a
// playlist, what is displayed is no longer true.
fn reload_current_list() {
    let kind = ST.with(|s| s.list_kind);
    if matches!(kind, Kind::FavTracks | Kind::FavAlbums | Kind::UserPlaylists) {
        run(Job::new(kind));
    }
}

// ---------------------------------------------------------------------------
// the per-row menu
// ---------------------------------------------------------------------------

/// What a favourites change reports: an error, or (when `reload`) the list
/// re-read, or (when `added`) a short toast -- the list on screen does not
/// change when adding, so without a word nothing would appear to happen.
fn sync_done(reload: bool, added: bool) -> Box<dyn FnOnce(bool, Option<String>) + Send> {
    Box::new(move |ok, error| {
        gui::post(move || {
            if !ok {
                let e = error.filter(|e| !e.is_empty()).unwrap_or_else(|| tr("qobuz_change_refused"));
                gui::notify_popup(&e);
            } else if added {
                toast::success("added_to_favourites");
            } else if reload {
                reload_current_list();
            }
        });
    })
}

fn menu_track() -> Option<Track> {
    ST.with(|s| s.menu_index.and_then(|i| s.tracks.get(i).cloned()))
}
fn menu_album() -> Option<Album> {
    ST.with(|s| s.menu_index.and_then(|i| s.albums.get(i).cloned()))
}

fn do_track_add() {
    if let Some(t) = menu_track() {
        SYNC.favorite_toggle(t.id, true, Some(sync_done(false, true)));
    }
}

fn do_album_add() {
    if let Some(a) = menu_album() {
        SYNC.album_favorite(&a.id_text, true, Some(sync_done(false, true)));
    }
}

// The destructive ones ask first: an accidental tap on the ellipsis must not
// delete a playlist.
fn ask_track_remove() {
    let Some(t) = menu_track() else { return };
    let msg = trf("will_no_longer_be_one_of", &[&t.title]);
    confirm::show(
        Some("remove_from_favourites_2"),
        Some(&msg),
        Some("remove"),
        Some(Box::new(move || SYNC.favorite_toggle(t.id, false, Some(sync_done(true, false))))),
    );
}

fn ask_album_remove() {
    let Some(a) = menu_album() else { return };
    let msg = trf("will_no_longer_be_one_of_2", &[&a.title]);
    confirm::show(
        Some("remove_from_favourites_2"),
        Some(&msg),
        Some("remove"),
        Some(Box::new(move || SYNC.album_favorite(&a.id_text, false, Some(sync_done(true, false))))),
    );
}

fn ask_playlist_delete() {
    let Some(p) = ST.with(|s| s.menu_index.and_then(|i| s.playlists.get(i).cloned())) else { return };
    let msg = trf("qobuz_will_be_deleted_from_your_qobuz", &[&p.name]);
    confirm::show(
        Some("delete_the_playlist"),
        Some(&msg),
        Some("delete"),
        Some(Box::new(move || SYNC.playlist_remove(p.id, Some(sync_done(true, false))))),
    );
}

fn row_menu(index: usize, anchor: Obj) {
    if dragging() {
        return;
    }
    let (kind, track_id) = ST.with(|s| {
        if index >= s.count() {
            return (RowMenu::None, 0);
        }
        s.menu_index = Some(index);
        (row_menu_kind(s.list_kind), s.tracks.get(index).map_or(0, |t| t.id))
    });
    let item = match kind {
        // A track already among the favourites is offered for removal instead.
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

// ---------------------------------------------------------------------------
// row covers
//
// The loader has twelve slots and a list far more rows, so slots are a shared
// pool, not assigned seats: they go to the rows currently visible and move to
// new ones as the list scrolls.
// ---------------------------------------------------------------------------

fn art_wake() {
    if let Some(t) = ART_TIMER.get() {
        t.resume();
    }
}

fn art_release_all() {
    ST.with(|s| {
        for (slot, owner) in s.slot_owner.iter_mut().enumerate() {
            qobuzart::release(art_owner(), slot);
            *owner = None;
        }
    });
}

/// Hands free slots to the rows in `near` (visible, or close enough that slow
/// scrolling finds them ready) that still want a cover. Returns the requests
/// to send as (slot, url).
fn art_assign(s: &mut State, near: &[usize]) -> Vec<(usize, String)> {
    let mut out = Vec::new();
    for &row in near {
        let Some(r) = s.rows.get(row) else { continue };
        if r.thumb.is_none() || r.image.is_some() || r.failed || r.url.is_empty() {
            continue;
        }
        if s.slot_owner.contains(&Some(row)) {
            continue; // already queued
        }
        let Some(free) = s.slot_owner.iter().position(|o| o.is_none()) else { break }; // all busy: next pass
        s.slot_owner[free] = Some(row);
        out.push((free, r.url.clone()));
    }
    out
}

/// Requests covers for the visible rows, plus half a screen above and below.
/// Called on fill and on every scroll.
fn art_request_visible() {
    let Some(c) = LIST_CONTAINER.get() else { return };
    let top = c.scroll_y();
    let height = c.get_height();
    let margin = height / 2;
    let n = (c.child_count() as usize).min(MAX_HELD);
    let near: Vec<usize> = (0..n)
        .filter(|&i| {
            let Some(w) = c.child(i as i32) else { return false };
            let (y, h) = (w.get_y(), w.get_height());
            // Too far off screen to be worth a request?
            !(y + h < top - margin || y > top + height + margin)
        })
        .collect();
    let requests = ST.with(|s| art_assign(s, &near));
    if !requests.is_empty() {
        art_wake();
    }
    for (slot, url) in requests {
        qobuzart::request(art_owner(), slot, &url, ROW_THUMB);
    }
}

fn thumb_placeholder(t: Obj) {
    t.src(&ICON_MUSIC2);
    t.add_style(&STYLE_ICON, 0);
    t.style_image_recolor_opa(OPA_COVER, 0);
    t.style_clip_corner(false, 0);
    t.style_radius(0, 0);
}

// Finished thumbnails are collected here: the thread works, the list draws,
// and whatever is ready shows up on the next pass.
fn art_poll(timer: Timer) {
    let owners = ST.with(|s| s.slot_owner);
    if owners.iter().all(Option::is_none) {
        timer.pause(); // nothing in flight: art_wake() restarts it
        return;
    }
    let mut freed = false;
    for (slot, owner) in owners.iter().enumerate() {
        let Some(row) = *owner else { continue };
        let (image, finished) = qobuzart::take(art_owner(), slot);
        let shown = ST.with(|s| {
            let Some(r) = s.rows.get_mut(row) else {
                s.slot_owner[slot] = None;
                return None;
            };
            let Some(image) = image else {
                if finished {
                    r.failed = true; // never requested again
                    s.slot_owner[slot] = None;
                    freed = true;
                }
                return None;
            };
            // The old pixels go as the new ones arrive: nothing draws between.
            let dsc = r.image.insert(Box::new(image)).image().raw();
            s.slot_owner[slot] = None;
            freed = true;
            r.thumb.map(|t| (t, dsc))
        });
        if let Some((t, dsc)) = shown {
            // The grey note was recoloured by the theme; a real cover keeps
            // its own colours, or it turns into a flat square.
            t.remove_style(Some(&STYLE_ICON), 0);
            t.style_image_recolor_opa(OPA_TRANSP, 0);
            t.style_radius(6, 0);
            t.style_clip_corner(true, 0);
            t.src_raw(dsc.cast());
        }
    }
    // A slot just freed must be handed out at once: there are more rows than
    // slots, and without this the rest would only be asked for on the next
    // scroll -- or never, if the last scroll came while every slot was busy.
    if freed {
        art_request_visible();
    }
}

// Gives the decoded thumbnails back without taking the list apart: coming
// back must find the list where it was left, so every widget goes back to the
// grey note first. `failed` is kept: a cover that would not download still
// will not.
fn art_drop_pictures() {
    art_release_all();
    let thumbs: Vec<Obj> = ST.with(|s| s.rows.iter().filter(|r| r.image.is_some()).filter_map(|r| r.thumb).collect());
    for t in thumbs {
        thumb_placeholder(t);
    }
    ST.with(|s| s.rows.iter_mut().for_each(|r| r.image = None));
}

fn list_loaded() {
    if let Some(t) = ART_DROP_TIMER.get() {
        t.pause(); // back before the wait ran out
    }
    let Some(c) = LIST_CONTAINER.get() else { return };
    // Whatever was given back while away is asked for again; free when nothing
    // was dropped, since every row still holding its picture is skipped.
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

// ---------------------------------------------------------------------------
// the result list
// ---------------------------------------------------------------------------

/// "3:42"; nothing for an unknown length.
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

struct RowData {
    name: String,
    detail: String,
    cover: String,
    dimmed: bool,
}

fn row_data(s: &State, i: usize) -> Option<RowData> {
    let k = s.list_kind;
    if k.is_tracks() {
        let t = s.tracks.get(i)?;
        return Some(RowData { name: t.title.clone(), detail: track_detail(t), cover: t.cover.clone(), dimmed: !t.streamable });
    }
    if k.is_albums() {
        let a = s.albums.get(i)?;
        return Some(RowData { name: a.title.clone(), detail: album_detail(a), cover: a.cover.clone(), dimmed: false });
    }
    match k {
        Kind::SearchArtists => {
            let a = s.artists.get(i)?;
            let detail = if a.album_count > 0 { format!("{} album", a.album_count) } else { String::new() };
            Some(RowData { name: a.name.clone(), detail, cover: a.image.clone(), dimmed: false })
        }
        Kind::UserPlaylists => {
            let p = s.playlists.get(i)?;
            Some(RowData { name: p.name.clone(), detail: format!("{} \u{b7} {}", p.owner, p.track_count), cover: p.image.clone(), dimmed: false })
        }
        _ => None,
    }
}

// One list row: name on top, detail below, the ellipsis on the right where the
// list offers something. The two labels are a flex column, each exactly one
// line high: that is what makes the dots the only outcome for text too long,
// instead of wrapping over the subtitle.
fn make_row(container: Obj, d: &RowData, menu: bool, index: usize) -> Option<Obj> {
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
    // Gestures (back, the player sheet) often start on a row, and a button
    // keeps the press to itself: without this neither drag works here.
    row.event_bubble(true);
    row.on(LV_EVENT_CLICKED, move |_| row_clicked(index));

    // The cover starts as the grey note and becomes the real image once the
    // thread has downloaded it: the list is readable without the network.
    let thumb = (!d.cover.is_empty()).then(|| {
        let t = Obj::image(row);
        t.size(ROW_THUMB, ROW_THUMB);
        t.inner_align(LV_IMAGE_ALIGN_CENTER);
        t.src(&ICON_MUSIC2);
        t.add_style(&STYLE_ICON, 0);
        t.style_image_recolor_opa(OPA_COVER, 0);
        t.event_bubble(true);
        t
    });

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
    label.text(&d.name);
    label.long_mode(LV_LABEL_LONG_MODE_DOTS);
    label.width(lv::pct(100));
    label.height(font::ui22().line_height());
    label.add_style(&STYLE_TEXT, 0);
    label.style_text_font(font::ui22(), 0);
    // A track the subscription does not cover stays, visibly unplayable:
    // hiding it would leave an unexplained gap in the album.
    if d.dimmed {
        label.style_text_color(theme::theme().text_secondary, 0);
    }
    if !d.detail.is_empty() {
        let sub = Obj::label(texts);
        sub.text(&d.detail);
        sub.long_mode(LV_LABEL_LONG_MODE_DOTS);
        sub.width(lv::pct(100));
        sub.height(font::ui18().line_height());
        sub.add_style(&STYLE_TEXT_DIM, 0);
        sub.style_text_font(font::ui18(), 0);
    }

    if menu {
        let b = Obj::button(row);
        b.size(44, 44);
        b.style_bg_opa(OPA_TRANSP, 0);
        b.style_border_width(0, 0);
        b.style_shadow_width(0, 0);
        b.style_pad_all(0, 0);
        b.on(LV_EVENT_CLICKED, move |e| {
            e.stop_bubbling(); // the tap is the menu's, not the row's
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

/// `from` is the first row to create: 0 rebuilds everything, a higher value
/// APPENDS at the bottom without touching the rest, which keeps the scroll
/// position steady when the next page arrives.
fn fill_list(from: usize, title: &str) {
    let Some(container) = LIST_CONTAINER.get() else { return };
    if from == 0 {
        // The pointers are forgotten BEFORE the rows go, or the cover pass
        // writes to dead objects.
        art_release_all();
        ST.with(|s| s.rows.clear());
        container.clean();
    }
    let (rows, menu, count) = ST.with(|s| {
        let rows: Vec<RowData> = (from..s.count()).filter_map(|i| row_data(s, i)).collect();
        (rows, row_menu_kind(s.list_kind) != RowMenu::None, s.count())
    });
    let mut art = Vec::with_capacity(rows.len());
    for (k, d) in rows.iter().enumerate() {
        let thumb = make_row(container, d, menu, from + k);
        art.push(RowArt { thumb, url: if thumb.is_some() { d.cover.clone() } else { String::new() }, ..Default::default() });
    }
    ST.with(|s| {
        s.rows.truncate(from);
        s.rows.extend(art);
    });
    // After the rows exist and LVGL has laid them out: this reads coordinates.
    container.update_layout();
    art_request_visible();

    if let Some(e) = LIST_EMPTY.get() {
        e.hidden(count != 0);
    }
    if let Some(t) = LIST_TITLE.get() {
        t.text(title);
    }
}

fn row_clicked(index: usize) {
    // A gesture that ends over a row is not a tap on it: events bubble, so
    // the click that closes a drag arrives here too.
    if dragging() {
        return;
    }
    let job = ST.with(|s| {
        if index >= s.count() {
            return None;
        }
        let k = s.list_kind;
        if k.is_tracks() {
            return Some(Job { kind: Kind::Play, index, tracks: s.tracks.clone(), ..Default::default() });
        }
        if k.is_albums() {
            let a = &s.albums[index];
            return Some(Job { kind: Kind::AlbumTracks, id_text: a.id_text.clone(), text: a.title.clone(), ..Default::default() });
        }
        match k {
            Kind::SearchArtists => {
                let a = &s.artists[index];
                Some(Job { kind: Kind::ArtistAlbums, id: a.id, text: a.name.clone(), ..Default::default() })
            }
            Kind::UserPlaylists => {
                let p = &s.playlists[index];
                Some(Job { kind: Kind::PlaylistTracks, id: p.id, text: p.name.clone(), ..Default::default() })
            }
            _ => None,
        }
    });
    if let Some(j) = job {
        run(j);
    }
}

fn build_list_page(screen: Obj, cfg: &GuiConfig) {
    screen.on(LV_EVENT_SCREEN_LOADED, |_| list_loaded());
    screen.on(LV_EVENT_SCREEN_UNLOADED, |_| list_unloaded());
    let container = settingsrow::page(screen, cfg, "qobuz");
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
    // The leftward drag that pulls in the player sheet, as on every other
    // browsable page.
    player::sheet_attach_drag(screen, true);
    player::sheet_attach_drag(container, true);
}

// ---------------------------------------------------------------------------
// search
// ---------------------------------------------------------------------------

fn pill_paint(pill: Option<Obj>, on: bool) {
    let Some(p) = pill else { return };
    let t = theme::theme();
    p.style_bg_color(if on { t.accent } else { t.surface_pressed }, 0);
    if let Some(l) = p.child(0) {
        l.style_text_color(if on { lv::hex(0xFFFFFF) } else { t.text_primary }, 0);
    }
}

fn paint_search_pills() {
    let on = ST.with(|s| s.search_kind);
    for (i, p) in SEARCH_PILLS.get().into_iter().enumerate() {
        pill_paint(p, i == on);
    }
}

/// The x shows only when there is something to clear.
fn refresh_search_clear() {
    let (Some(b), Some(f)) = (SEARCH_CLEAR.get(), SEARCH_FIELD.get()) else { return };
    b.hidden(f.ta_get_text().is_empty());
}

fn search_reset() {
    let Some(f) = SEARCH_FIELD.get() else { return };
    f.ta_text("");
    if let Some(kb) = SEARCH_KB.get() {
        keyboard::reset(kb);
    }
    f.add_state(LV_STATE_FOCUSED);
    f.send_event(LV_EVENT_FOCUSED, std::ptr::null_mut());
    refresh_search_clear();
}

fn search_kind(index: usize) -> Kind {
    match index {
        1 => Kind::SearchAlbums,
        2 => Kind::SearchArtists,
        _ => Kind::SearchTracks,
    }
}

fn search_accept() {
    let Some(f) = SEARCH_FIELD.get() else { return };
    let text = f.ta_get_text();
    if text.is_empty() {
        return;
    }
    let kind = search_kind(ST.with(|s| s.search_kind));
    run(Job { kind, text, ..Default::default() });
}

fn field(parent: Obj, cfg: &GuiConfig, placeholder: &str, y: i32) -> Obj {
    let f = Obj::textarea(parent);
    f.ta_one_line(true);
    f.ta_placeholder(&tr(placeholder));
    f.size(cfg.screen_width - 2 * cfg.padding, 62);
    f.scrollbar_mode(LV_SCROLLBAR_MODE_OFF);
    f.align(LV_ALIGN_TOP_LEFT, cfg.padding, y);
    f.add_style(&STYLE_CARD, 0);
    f.style_radius(12, 0);
    f.style_border_width(0, 0);
    f.style_shadow_width(0, 0);
    f.style_pad_all(14, 0);
    f.style_text_font(font::ui24(), 0);
    keyboard::style_caret(f);
    f
}

/// The transparent 56 px button that sits at a field's right edge (the
/// search's x, the password's eye).
fn edge_button(parent: Obj, cfg: &GuiConfig, y: i32, glyph: &'static Icon) -> (Obj, Obj) {
    let b = Obj::button(parent);
    b.size(56, 56);
    b.align(LV_ALIGN_TOP_RIGHT, -cfg.padding - 4, y);
    b.style_bg_opa(OPA_TRANSP, 0);
    b.style_shadow_width(0, 0);
    b.style_border_width(0, 0);
    b.style_pad_all(0, 0);
    let icon = Obj::image(b);
    icon.src(glyph);
    icon.add_style(&STYLE_ICON, 0);
    icon.center();
    (b, icon)
}

fn build_search_page(screen: Obj, cfg: &GuiConfig) {
    screen.add_style(&STYLE_SCREEN, 0);
    settingsrow::title(screen, cfg, "qobuz_search_qobuz");
    let top = settingsrow::content_top(cfg);

    let f = field(screen, cfg, "artist_album_or_track", top);
    f.on(LV_EVENT_VALUE_CHANGED, |_| refresh_search_clear());
    // Room for the x, so a long query does not run underneath.
    f.style_pad_right(60, 0);
    SEARCH_FIELD.set(Some(f));

    // The x on the right edge, as in the local search: clears the query with
    // one tap. Hidden while the field is empty.
    let (clear, icon) = edge_button(screen, cfg, top + (62 - 56) / 2, &ICON_CLEAR);
    icon.style_image_opa(OPA_70, 0);
    clear.hidden(true);
    clear.on(LV_EVENT_CLICKED, |_| search_reset());
    SEARCH_CLEAR.set(Some(clear));

    const KINDS: [&str; 3] = ["tracks_2", "albums", "artists"];
    let mut pills = [None; 3];
    for (i, key) in KINDS.iter().enumerate() {
        let pill = Obj::button(screen);
        pill.size(140, 52);
        pill.style_radius(RADIUS_CIRCLE, 0);
        pill.style_shadow_width(0, 0);
        pill.style_border_width(0, 0);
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

    SEARCH_KB.set(Some(keyboard::create(screen, cfg.screen_width, 316, f, Accept::Text("ok"), search_accept)));
    switcher::attach_back_gesture(Some(screen));
    theme::register_refresh(paint_search_pills);
}

// ---------------------------------------------------------------------------
// sign in
// ---------------------------------------------------------------------------

fn password_eye_refresh() {
    let (Some(p), Some(eye)) = (PASSWORD_FIELD.get(), EYE_ICON.get()) else { return };
    eye.src(if p.ta_get_password_mode() { &ICON_EYE } else { &ICON_EYE_OFF });
    // The tight kerning applies only while the dots are shown.
    keyboard::refresh_password(p);
}

/// The keyboard writes into one of the two fields: the last one touched.
fn focus_field(f: Obj) {
    let (Some(user), Some(pass), Some(kb)) = (USER_FIELD.get(), PASSWORD_FIELD.get(), LOGIN_KB.get()) else { return };
    let other = if f == user { pass } else { user };
    keyboard::set_field(kb, f);
    f.add_state(LV_STATE_FOCUSED);
    other.remove_state(LV_STATE_FOCUSED);
    // And the caret, on here and off there: LVGL blinks every textarea's caret
    // from creation, and two carets were visible at once.
    keyboard::show_caret(f, true);
    keyboard::show_caret(other, false);
}

fn login_accept() {
    let (Some(user), Some(pass)) = (USER_FIELD.get(), PASSWORD_FIELD.get()) else { return };
    let (u, p) = (user.ta_get_text(), pass.ta_get_text());
    if u.is_empty() || p.is_empty() {
        gui::notify_popup("credentials_required");
        return;
    }
    run(Job { kind: Kind::Login, text: u, text2: p, ..Default::default() });
    // The password does not stay in the field a second longer than needed.
    pass.ta_text("");
}

fn build_login_page(screen: Obj, cfg: &GuiConfig) {
    screen.add_style(&STYLE_SCREEN, 0);
    settingsrow::title(screen, cfg, "qobuz_sign_in_to_qobuz");
    let top = settingsrow::content_top(cfg);

    let user = field(screen, cfg, "qobuz_username_or_email", top);
    let pass = field(screen, cfg, "password", top + 78);
    for f in [user, pass] {
        f.on(LV_EVENT_CLICKED, move |_| focus_field(f));
    }
    // Dots from the first keystroke, and the eye to reveal the whole of it:
    // zero show time means a character is never readable, not for an instant.
    keyboard::style_password(pass, 0);
    pass.style_pad_right(60, 0);
    USER_FIELD.set(Some(user));
    PASSWORD_FIELD.set(Some(pass));

    let (eye, icon) = edge_button(screen, cfg, top + 78 + 3, &ICON_EYE);
    eye.on(LV_EVENT_CLICKED, move |_| {
        pass.ta_password_mode(!pass.ta_get_password_mode());
        password_eye_refresh();
    });
    EYE_ICON.set(Some(icon));
    password_eye_refresh();

    let note = Obj::label(screen);
    note.long_mode(LV_LABEL_LONG_MODE_WRAP);
    note.width(cfg.screen_width - 2 * cfg.padding);
    note.align(LV_ALIGN_TOP_LEFT, cfg.padding, top + 156);
    note.add_style(&STYLE_TEXT_DIM, 0);
    note.style_text_font(font::ui18(), 0);
    note.text(&tr("qobuz_login_note"));

    LOGIN_KB.set(Some(keyboard::create(screen, cfg.screen_width, 316, user, Accept::Text("ok"), login_accept)));
    switcher::attach_back_gesture(Some(screen));
}

fn open_login() {
    let (Some(user), Some(pass)) = (USER_FIELD.get(), PASSWORD_FIELD.get()) else { return };
    user.ta_text("");
    pass.ta_text("");
    pass.ta_password_mode(true);
    password_eye_refresh();
    if let Some(kb) = LOGIN_KB.get() {
        keyboard::reset(kb);
    }
    focus_field(user);
    switch_to(LOGIN.get());
}

// ---------------------------------------------------------------------------
// Qobuz settings: what is done once a year -- quality as pills, like every
// other multiple choice here, and sign-out as a row.
// ---------------------------------------------------------------------------

const QUALITY_VALUES: [i32; 4] = [qobuz::FORMAT_MP3, qobuz::FORMAT_CD, qobuz::FORMAT_HIRES96, qobuz::FORMAT_HIRES192];
// Full names rather than shorthand: "24/192" alone does not say a FLAC is
// behind it. Through tr(): the decimal separator is locale-dependent.
const QUALITY_NAMES: [&str; 4] = ["qobuz_mp3_320_kbps", "qobuz_flac_16_44_1", "qobuz_flac_24_96", "qobuz_flac_24_192"];

fn quality_refresh() {
    let current = qobuz::format();
    for (i, p) in QUALITY_PILLS.get().into_iter().enumerate() {
        pill_paint(p, QUALITY_VALUES[i] == current);
    }
}

fn do_logout() {
    qobuz::logout();
    // The remembered favourites and playlists belonged to that account, and
    // so did the downloaded tracks and the covers of its lists.
    SYNC.forget();
    qobuzcache::clear();
    qobuzart::clear();
    rebuild_home();
    toast::success("signed_out");
}

fn build_settings_page(screen: Obj, cfg: &GuiConfig) {
    let container = settingsrow::page(screen, cfg, "qobuz_settings");

    // A card with the name on top and the four pills below, like "DSD output"
    // on the Music page.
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
    for (i, key) in QUALITY_NAMES.iter().enumerate() {
        let b = Obj::button(row);
        b.size(SIZE_CONTENT, 56);
        b.style_pad_hor(22, 0);
        b.style_radius(RADIUS_CIRCLE, 0);
        b.style_shadow_width(0, 0);
        b.style_border_width(0, 0);
        let value = QUALITY_VALUES[i];
        b.on(LV_EVENT_CLICKED, move |_| {
            if switcher::back_drag_active() {
                return;
            }
            qobuz::set_format(value);
            quality_refresh();
        });
        let label = Obj::label(b);
        label.text(&tr(key));
        label.style_text_font(font::ui22(), 0);
        label.center();
        pills[i] = Some(b);
    }
    QUALITY_PILLS.set(pills);

    // Only the question. The downloaded tracks do go away, but they are
    // transient files the user never put there: mentioning them would make
    // them weigh a decision that is not theirs.
    settingsrow::action(container, "leave", |_| {
        let msg = trf("sign_out_confirm_note", &[&qobuz::display_name()]);
        confirm::show(Some("qobuz_sign_out_of_qobuz"), Some(&msg), Some("leave"), Some(Box::new(do_logout)));
    });

    quality_refresh();
    theme::register_refresh(quality_refresh);
    switcher::attach_back_gesture(Some(screen));
}

// ---------------------------------------------------------------------------
// the main page
// ---------------------------------------------------------------------------

// Whether the network is up. Every list comes from the server, and with no
// address each request ends in a generic error that does not say the one
// thing the user needs to know.
fn wifi_is_connected() -> bool {
    #[cfg(target_arch = "mips")]
    {
        use sonix_system::net::wifi;
        let s = wifi::status();
        s.state == wifi::State::Connected && !s.ip.is_empty()
    }
    // The simulator has a network but no wlan0: without this the page would
    // not be testable.
    #[cfg(not(target_arch = "mips"))]
    true
}

/// The gear and the magnifier appear only once signed in: before that there
/// is nothing to configure and nothing to search.
fn update_corner_buttons() {
    let visible = qobuz::configured() && qobuz::logged_in();
    for b in CORNER.get().into_iter().flatten() {
        b.hidden(!visible);
    }
}

fn note(parent: Obj, key: &str, dim: bool, size: i32) -> Obj {
    let n = Obj::label(parent);
    n.long_mode(LV_LABEL_LONG_MODE_WRAP);
    n.width(lv::pct(100));
    n.add_style(if dim { &STYLE_TEXT_DIM } else { &STYLE_TEXT }, 0);
    n.style_text_font(if size == 20 { font::ui20() } else { font::ui22() }, 0);
    n.text(&tr(key));
    n
}

fn rebuild_home() {
    let Some(home) = HOME.get() else { return };
    home.clean();
    update_corner_buttons();

    if !qobuz::configured() {
        note(home, "api_keys_unavailable", true, 20);
        return;
    }
    // The network before the sign-in: signing in is a conversation with
    // Qobuz's servers, so with no network that row could only fail. The notice
    // is the Wi-Fi transfer page's, with the row to where it is fixed.
    if !wifi_is_connected() {
        let n = note(home, "enable_wi_fi_first", false, 22); // an instruction
        n.style_text_align(LV_TEXT_ALIGN_CENTER, 0);
        n.style_pad_hor(4, 0);
        n.style_pad_top(14, 0);
        let (row, _) = settingsrow::add(home, "wi_fi_settings", false, |_| switch_to(screens::WIFISETTINGS.get()));
        row.style_margin_top(16, 0);
        return;
    }
    if !qobuz::logged_in() {
        settingsrow::add(home, "sign_in", false, |_| open_login());
        return;
    }
    // No "Search" row: it is the magnifier in the corner, as everywhere.
    for (key, kind) in [
        ("favourite_tracks", Kind::FavTracks),
        ("favourite_albums", Kind::FavAlbums),
        ("my_playlists", Kind::UserPlaylists),
        ("new_releases", Kind::Featured),
    ] {
        settingsrow::add(home, key, false, move |_| run(Job::new(kind)));
    }
}

fn sd_root() -> String {
    sonix_system::device::sd_root().unwrap_or_default()
}

fn home_loaded() {
    // The card may have come or gone since, and without one there is nowhere
    // to download to.
    let root = sonix_system::device::sd_root();
    qobuzcache::set_root(root.as_deref().unwrap_or(""));
    qobuzart::set_root(root.as_deref());
    // Rebuilt on every open: the network, the sign-in and the app keys can all
    // change while the user is elsewhere.
    rebuild_home();
}

/// Opens the track list of a Qobuz album from outside: the player's "show
/// album" when what plays came from Qobuz. False when it cannot be done (not
/// signed in, missing id).
pub fn open_album(id: &str, title: &str) -> bool {
    if id.is_empty() || !qobuz::logged_in() {
        return false;
    }
    let text = if title.is_empty() { tr("qobuz") } else { title.to_string() };
    run(Job { kind: Kind::AlbumTracks, id_text: id.to_string(), text, ..Default::default() });
    true
}

/// The Music page's corner button: 56 px, transparent, top right, stepped
/// leftwards one slot at a time.
fn corner_button(screen: Obj, cfg: &GuiConfig, slot: i32, glyph: &'static Icon, cb: fn()) -> Obj {
    let b = Obj::button(screen);
    b.size(56, 56);
    b.style_bg_opa(OPA_TRANSP, 0);
    b.style_border_width(0, 0);
    b.style_shadow_width(0, 0);
    b.style_pad_all(0, 0);
    b.align(LV_ALIGN_TOP_RIGHT, -cfg.padding - slot * (56 + 6), cfg.padding + cfg.top_bar_height);
    let icon = Obj::image(b);
    icon.src(glyph);
    icon.add_style(&STYLE_ICON, 0);
    icon.center();
    b.on(LV_EVENT_CLICKED, move |_| cb());
    b
}

pub fn init(cfg: &GuiConfig) {
    let [main, list, search, login, settings] = [&SCREEN, &LIST, &SEARCH, &LOGIN, &SETTINGS].map(|s| {
        let o = s.get().unwrap_or_else(Obj::screen);
        s.set(Some(o));
        o
    });

    let home = settingsrow::page(main, cfg, "qobuz");
    HOME.set(Some(home));
    // The title must be told the corner is taken, or its text runs under it.
    settingsrow::title_corner_slots(settingsrow::page_title(main), cfg, 2);
    CORNER.set([
        Some(corner_button(main, cfg, 0, &ICON_MUSIC_SETTINGS, || {
            quality_refresh();
            switch_to(SETTINGS.get());
        })),
        Some(corner_button(main, cfg, 1, &ICON_SEARCH, || {
            search_reset();
            switch_to(SEARCH.get());
        })),
    ]);

    build_list_page(list, cfg);
    build_search_page(search, cfg);
    build_settings_page(settings, cfg);
    build_login_page(login, cfg);
    build_busy_layer();
    play::init();

    // The queue watchdog: one second is enough -- this is about tracks.
    Timer::new(1000, |_| play::queue_watch());
    // Created paused: the first cover request starts it.
    let t = Timer::new(120, art_poll);
    t.pause();
    ART_TIMER.set(Some(t));
    let d = Timer::new(ART_DROP_DELAY_MS, |t| {
        t.pause();
        art_drop_pictures();
        // And back to the kernel, not merely the arena: a thumbnail is well
        // under the mmap threshold, so freeing alone leaves the heap holding it.
        #[cfg(target_env = "gnu")]
        unsafe {
            libc::malloc_trim(0);
        }
    });
    d.pause();
    ART_DROP_TIMER.set(Some(d));

    let root = sd_root();
    qobuzart::set_root(Some(&root).filter(|r| !r.is_empty()).map(String::as_str));
    qobuzcache::set_root(&root);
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
    fn qobuz_details_and_paging() {
        assert_eq!(duration_text(222), "3:42");
        assert_eq!(duration_text(0), "");
        let t = Track { artist: "A".into(), streamable: true, hires: true, sample_rate: 96000, bit_depth: 24, duration: 61, ..Default::default() };
        assert_eq!(track_detail(&t), "A \u{b7} 24 bit 96 kHz \u{b7} 1:01");
        let mut held = vec![1, 2, 3];
        assert_eq!(merge(&mut held, vec![9; 60], 2), 60);
        assert_eq!(held.len(), 62);
        assert_eq!(merge(&mut held, vec![7], 0), 1);
        assert_eq!(held, [7]);
        assert_eq!(play::path_stem("/c/123.flac"), "/c/123.");
        assert!(Job::new(Kind::FavTracks).same_list(&Job::new(Kind::FavTracks)));
        assert_eq!(row_menu_kind(Kind::FavAlbums), RowMenu::AlbumRemove);
    }

    #[test]
    fn qobuz_art_slots_go_to_rows_wanting_covers() {
        let mut s = State {
            tracks: Vec::new(),
            albums: Vec::new(),
            artists: Vec::new(),
            playlists: Vec::new(),
            list_kind: Kind::None,
            page_more: false,
            page_loading: false,
            history: Vec::new(),
            current: None,
            menu_index: None,
            rows: Vec::new(),
            slot_owner: [None; qobuzart::SLOTS],
            search_kind: 0,
        };
        // Thumb handles are never touched by art_assign, only their presence.
        let fake = Obj::from_raw(std::ptr::NonNull::dangling().as_ptr()).unwrap();
        for i in 0..20 {
            s.rows.push(RowArt { thumb: Some(fake), url: format!("u{i}"), failed: i == 1, ..Default::default() });
        }
        let near: Vec<usize> = (0..20).collect();
        let got = art_assign(&mut s, &near);
        assert_eq!(got.len(), qobuzart::SLOTS);
        assert_eq!(got[1].1, "u2"); // the failed row is skipped
        assert!(art_assign(&mut s, &near).is_empty()); // all busy
    }

    #[test]
    fn qobuz_pages_build_and_load() {
        with_lvgl(|| {
            let cfg = GuiConfig { screen_width: W, screen_height: H, padding: 12, top_bar_height: 48, sd_root_path: "/tmp".into() };
            screens::create_all();
            confirm::init(&cfg);
            popover::init();
            init(&cfg);
            for s in [screen(), list_screen(), SEARCH.get(), LOGIN.get(), SETTINGS.get()].into_iter().flatten() {
                s.send_event(LV_EVENT_SCREEN_LOADED, std::ptr::null_mut());
            }
            assert!(!open_album("", "x"));
        });
    }
}
