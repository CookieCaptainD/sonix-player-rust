//! Podcasts, up front (podcastpage.c).
//!
//! The same shape as the Qobuz and Tidal pages, deliberately: opening all
//! three must not mean learning three interfaces. The same ground rule holds --
//! everything that talks to the network blocks, so it runs on the worker
//! (`worker`) and the results come back through `gui::post`.
//!
//! Three things differ here, and every odd choice follows from them:
//!
//!   * there is no sign-in. Podcast Index is an open catalogue: search and
//!     read, that is all, and "my podcasts" is a list kept on the card
//!     (podcastsubs) rather than something living on the service;
//!   * nothing is fetched ahead. An episode is sixty megabytes and runs an
//!     hour: fetching ahead would fill the card with material that may never
//!     be heard. What is needed is fetched when it is needed;
//!   * episodes come newest first, which is the order to see them in but not
//!     to hear them in, so the queue built from a tap holds the chosen episode
//!     and the ones AFTER it in the list, that is, going back in time.
//!
//! ONE screen for the section: the followed podcasts, the ones on the card and
//! the chart are three ways of looking at the same thing, like the
//! audiobooks' All / Recent / Finished, so they are tabs over one list.

mod download;
mod settings;
mod worker;

use crate::lv::{self, font, sys::*, Obj, Timer, Ui, UiRef};
use crate::lv::{OPA_50, OPA_60, OPA_70, OPA_COVER, OPA_TRANSP, RADIUS_CIRCLE, SIZE_CONTENT};
use crate::nowplaying::cover::{self, CoverImage};
use crate::nowplaying::{coverloader, player};
use crate::screens;
use crate::shell::gui::{self, GuiConfig};
use crate::shell::icons::*;
use crate::library::search;
use crate::shell::filterbar::{self, FilterBar};
use crate::shell::gridpage;
use crate::shell::keyboard::{self, Accept, Keyboard};
use crate::shell::popover::{self, Item};
use crate::shell::tabbar::Tabbar;
use sonix_system::library::textmatch::{self, Query};
use crate::shell::theme::{self, theme, STYLE_ACCENT_BG, STYLE_CARD, STYLE_CARD_PRESSED, STYLE_ICON, STYLE_SCREEN, STYLE_TEXT, STYLE_TEXT_DIM};
use crate::shell::{pagetimer, settingsrow, spinner, switcher, toast};
use crate::streaming::podcastcard::{self, Show, SLOT_LISTENING, SLOT_ROWS};
use crate::streaming::{podcastopml, qobuzart};
use sonix_system::audio::player::Status;
use sonix_system::core::lang::{tr, trf};
use sonix_system::decode::growfile;
use sonix_system::playback::{device_state, playlist};
use sonix_system::streaming::podcast::{self, Episode, Feed};
use sonix_system::streaming::podcaststate::{self, EpisodeState};
use sonix_system::streaming::{podcastcache, podcastdl, podcastsubs};
use std::ffi::c_void;
use std::path::Path;
use worker::{FeedAnswer, Outcome, Payload};

/// The most a podcast's list holds (the catalogue's own maximum per request),
/// and the step it grows by as its page is scrolled.
pub const FEED_MAX: usize = 1000;
pub const FEED_STEP: usize = 100;

/// One page of search results or chart. The catalogue has no offset, so
/// "another page" means asking for the same list with a higher limit.
const LIMIT: usize = podcast::PAGE_LIMIT;
/// Search results and the chart stop at four pages, like the radio stations.
const FEEDS_MAX: usize = 4 * LIMIT;
/// The longest queue a tapped episode builds: it and the ones after it.
const QUEUE_MAX: usize = 4 * LIMIT;

const ROW_THUMB: i32 = 60;
// The rows are a pool of twelve sliding over the data, as in the file browser:
// a widget tree per entry -- up to two hundred and forty of them -- makes the
// list crawl, because scrolling costs time in proportion to the children.
// Uniform pitch is what makes it work: entry n sits at n * ROW_PITCH.
const ROW_HEIGHT: i32 = 88;
const ROW_GAP: i32 = 12;
const ROW_PITCH: i32 = ROW_HEIGHT + ROW_GAP;
const ROW_POOL: usize = 12;

// The last of the loader's slots is the cover at the head of a podcast's page
// (podcastcard); the rows share the others.
const ROW_ART_SLOTS: usize = qobuzart::SLOTS - 1;
const HERO_ART_SLOT: usize = qobuzart::SLOTS - 1;

/// Two hundred and forty rows of 60x60 is 1.7 MB, so the pictures are given
/// back a while after the page is left -- not at once: tapping an episode and
/// coming straight back is the ordinary way to use this page.
const ART_DROP_DELAY_MS: u32 = 20000;
const LIST_HISTORY_DEPTH: usize = 8;

/// "Now listening" (the first) and "Continue listening" above the list.
const LISTEN_ROWS: usize = 4;
const LISTEN_ROW_HEIGHT: i32 = 96;
/// Between that block and the rows: wider than the gap between two rows, so
/// the list of podcasts reads as starting there.
const TOP_BLOCK_GAP: i32 = ROW_GAP + 18;

const TAB_FOLLOWED: i32 = 0;
const TAB_CARD: i32 = 1;
const TAB_TRENDING: i32 = 2;

#[derive(Clone, Copy, PartialEq, Eq, Debug, Default)]
enum Kind {
    #[default]
    None,
    /// Search podcasts by name.
    Search,
    /// The current chart.
    Trending,
    /// One podcast's episodes, for its page (podcastcard).
    Feed,
    /// The followed podcasts, which live on the card.
    Followed,
    /// Download an episode and start it.
    Play,
    /// The podcasts in the card's Podcast folder.
    Card,
    /// An episode of the catalogue left halfway: its podcast's list, then play.
    Resume,
}

impl Kind {
    fn is_list(self) -> bool {
        !matches!(self, Kind::Play | Kind::Resume | Kind::Feed | Kind::None)
    }
    /// The jobs that start playback rather than draw a list.
    fn plays(self) -> bool {
        matches!(self, Kind::Play | Kind::Resume)
    }
    /// The three dots are where following a podcast of the catalogue is
    /// chosen; the podcasts on the card have none.
    fn has_row_menu(self) -> bool {
        matches!(self, Kind::Search | Kind::Trending | Kind::Followed)
    }
    /// The lists the tabs name.
    fn is_home(self) -> bool {
        matches!(self, Kind::Followed | Kind::Trending | Kind::Card)
    }
}

#[derive(Clone, Default, Debug)]
struct Job {
    kind: Kind,
    /// The query, or the title the list will carry.
    text: String,
    /// The podcast's or the episode's id.
    id: i64,
    /// Play: which episode of `episodes`.
    index: i32,
    /// Feed: the request's number, which its answer carries back.
    ticket: u32,
    /// Feed: whether to ask the podcast's own record too.
    with_info: bool,
    /// Resume: the episode's podcast.
    feed: i64,
    /// How many entries in all; 0 means one page.
    want: usize,
    /// The SAME list continuing rather than a new one. Set only by the paging
    /// at the bottom of the list, never inferred from `want`: a list can open
    /// asking for more than one page.
    more: bool,
    /// Play: the list the tap was made on.
    episodes: Vec<Episode>,
}

impl Job {
    fn new(kind: Kind) -> Job {
        Job { kind, ..Default::default() }
    }
    fn same_list(&self, o: &Job) -> bool {
        self.kind == o.kind && self.id == o.id && self.text == o.text
    }
}

/// Everything about an entry's cover, indexed by the entry and not by the
/// widget drawing it this second.
#[derive(Default)]
struct Art {
    url: String,
    /// Boxed: LVGL keeps a pointer to the descriptor.
    image: Option<Box<CoverImage>>,
    /// The entry whose picture this one shows (itself when it owns it).
    /// Every episode of a podcast carries the same artwork, so the first row
    /// to get a picture lends it to every other row with the same address
    /// rather than hundreds of identical downloads and decodes.
    source: Option<usize>,
    /// Asked for and not got: never asked again, or one broken address would
    /// keep the loader busy for ever and the good covers would never arrive.
    failed: bool,
}

#[derive(Default)]
struct Listen {
    image: Option<Box<CoverImage>>,
    /// The file the picture is of; "" for none.
    cover_path: String,
    cover_waiting: bool,
    state: EpisodeState,
}

struct Inflight {
    job: Job,
    /// A back step consumes a rung instead of adding one.
    back: bool,
    /// A tab: the stack restarts from there.
    root: bool,
}

struct St {
    feeds: Vec<Feed>,
    shows: Vec<Show>,
    /// How many episodes the card holds for each followed podcast.
    followed_on_card: Vec<usize>,
    title: String,
    /// What is drawn right now: whatever answers a tap looks at this, not at
    /// what the worker is doing.
    list_kind: Kind,
    list_count: usize,
    /// The limit the list on screen was asked with.
    result_want: usize,
    // Paging: the last request came back full, so there may be more -- and
    // one request at a time.
    page_more: bool,
    page_loading: bool,
    art: Vec<Art>,
    slot_owner: [Option<usize>; ROW_ART_SLOTS],
    /// The covers of the podcasts on the card come from the card, through the
    /// cover loader: pooled row i asks with slot SLOT_ROWS + i for this entry.
    card_slot: [Option<usize>; ROW_POOL],
    /// The entry each pooled widget draws: -1 for none, -2 to force a rebind
    /// (the list reloaded underneath it to the same length).
    row_index: [i32; ROW_POOL],
    // The list history. Every list lives on ONE screen, so the switcher has
    // nothing to stack and the page keeps its own. A step is committed only
    // once its result has arrived: committed at request time it would leave
    // the history pointing at a page nobody ever saw.
    history: Vec<Job>,
    current: Option<Job>,
    inflight: Option<Inflight>,
    menu_row: Option<usize>,
    /// Without a network, or without the keys: only the card is left.
    offline: bool,
    /// The network state the page is drawn for, so the watcher can tell a
    /// change from a poll that found nothing new.
    note_network_up: bool,
    states_seen: u32,
    // A podcast's list, for its page: the last answer, its limit, whether the
    // catalogue may have more, and the number of the latest request.
    feed: Vec<Episode>,
    feed_want: usize,
    feed_more: bool,
    feed_ticket: u32,
    listen: Vec<Listen>,
    /// The episode the first listening row shows: "" while it is hidden.
    listen_now_path: String,
    now_id_path: String,
    now_id: i64,
    backfill_done: bool,
}

static ST: UiRef<St> = UiRef::new(St {
    feeds: Vec::new(),
    shows: Vec::new(),
    followed_on_card: Vec::new(),
    title: String::new(),
    list_kind: Kind::None,
    list_count: 0,
    result_want: 0,
    page_more: false,
    page_loading: false,
    art: Vec::new(),
    slot_owner: [None; ROW_ART_SLOTS],
    card_slot: [None; ROW_POOL],
    row_index: [-1; ROW_POOL],
    history: Vec::new(),
    current: None,
    inflight: None,
    menu_row: None,
    offline: false,
    note_network_up: false,
    states_seen: 0,
    feed: Vec::new(),
    feed_want: 0,
    feed_more: false,
    feed_ticket: 0,
    listen: Vec::new(),
    listen_now_path: String::new(),
    now_id_path: String::new(),
    now_id: 0,
    backfill_done: false,
});

#[derive(Clone, Copy)]
struct RowW {
    button: Obj,
    thumb: Obj,
    title: Obj,
    detail: Obj,
    menu_btn: Obj,
    /// On the cover of a podcast on the card: where it came from.
    badge: Obj,
    badge_icon: Obj,
}

#[derive(Clone, Copy)]
struct ListenW {
    button: Obj,
    thumb: Obj,
    title: Obj,
    detail: Obj,
    bar: Obj,
    /// Play, or pause on the episode in the player.
    action: Obj,
    action_icon: Obj,
}

#[derive(Clone, Copy)]
struct W {
    screen: Obj,
    list_title: Obj,
    pill_row: Obj,
    offline_banner: Obj,
    offline_label: Obj,
    list_container: Obj,
    /// The object the rows are positioned inside: as tall as the whole list,
    /// so the container has something to scroll.
    list_body: Obj,
    top_block: Obj,
    now_header: Obj,
    continue_header: Obj,
    /// What the "on the card" tab shows when the Podcast folder is empty.
    card_empty: Obj,
    list_empty: Obj,
    /// The notice that takes the list's place when the section cannot work.
    note_label: Obj,
    note_wifi_row: Obj,
    rows: [RowW; ROW_POOL],
    listen: [ListenW; LISTEN_ROWS],
}

static WIDGETS: Ui<Option<W>> = Ui::new(None);
static TABS: UiRef<Tabbar> = UiRef::new(Tabbar { bar: None, tabs: Vec::new(), labels: Vec::new(), active: -1 });
static CFG: UiRef<Option<GuiConfig>> = UiRef::new(None);
static SEARCH_SCREEN: Ui<Option<Obj>> = Ui::new(None);
static SEARCH_BTN: Ui<Option<Obj>> = Ui::new(None);
static SETTINGS_BTN: Ui<Option<Obj>> = Ui::new(None);
static SEARCH_FIELD: Ui<Option<Obj>> = Ui::new(None);
static SEARCH_CLEAR: Ui<Option<Obj>> = Ui::new(None);
static SEARCH_KB: Ui<Option<Keyboard>> = Ui::new(None);
static BUSY: Ui<Option<(Obj, Obj)>> = Ui::new(None);
static ART_TIMER: Ui<Option<Timer>> = Ui::new(None);
static ART_DROP_TIMER: Ui<Option<Timer>> = Ui::new(None);

/// The token claiming the art slots for this page: only its address counts.
static ART_OWNER: u8 = 0;
fn art_owner() -> *const () {
    (&raw const ART_OWNER).cast()
}

fn w() -> Option<W> {
    WIDGETS.get()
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

fn bare(parent: Obj) -> Obj {
    let o = Obj::new_obj(parent);
    o.remove_style_all();
    o.scrollable(false);
    o.event_bubble(true);
    o
}

// ---------------------------------------------------------------------------
// pure text
// ---------------------------------------------------------------------------

/// "1 h 12 min", "43 min", "" when the catalogue does not say.
fn format_duration(seconds: i32) -> String {
    if seconds <= 0 {
        return String::new();
    }
    let minutes = ((seconds + 30) / 60).max(1);
    if minutes < 60 {
        format!("{minutes} min")
    } else {
        format!("{} h {:02} min", minutes / 60, minutes % 60)
    }
}

/// The line under a podcast of the card: what it holds.
fn card_detail(show: &Show) -> String {
    let total = if show.episodes == 1 { tr("podcast_one_episode") } else { trf("podcast_episodes_2", &[&show.episodes]) };
    if show.unheard == 0 {
        format!("{} \u{b7} {total}", tr("podcast_all_heard_short"))
    } else {
        let waiting = trf("podcast_to_hear_count", &[&show.unheard]);
        format!("{}{waiting} \u{b7} {total}", if show.fresh { "\u{2022} " } else { "" })
    }
}

/// The line under a podcast of the catalogue: its author and episode count,
/// and for a followed one how many of its episodes are on the card.
fn feed_detail(f: &Feed, on_card: usize) -> String {
    let mut out = if f.episode_count > 0 && !f.author.is_empty() {
        trf("podcast_episodes", &[&f.author, &f.episode_count])
    } else if f.episode_count > 0 {
        trf("podcast_episodes_2", &[&f.episode_count])
    } else {
        f.author.clone()
    };
    if on_card > 0 {
        if !out.is_empty() {
            out.push_str(" \u{b7} ");
        }
        out.push_str(&trf("podcast_on_card_count", &[&on_card]));
    }
    out
}

/// Whether the catalogue may have more after a list that came back with `raw`
/// entries (before the discards) for a limit of `want`.
fn page_may_have_more(kind: Kind, raw: usize, want: usize, count: usize) -> bool {
    kind != Kind::Followed && raw >= want && count < FEEDS_MAX
}

// ---------------------------------------------------------------------------
// the waiting veil
// ---------------------------------------------------------------------------

/// With the words under the spinner for an episode coming down: a spinner
/// alone over a list that is still there reads as "the page is stuck". A list
/// needs no words -- the list being replaced is what is looked at anyway.
fn busy_show(with_text: bool) {
    let Some((layer, label)) = BUSY.get() else { return };
    label.hidden(!with_text);
    layer.hidden(false);
    layer.move_foreground();
}

fn busy_hide() {
    if let Some((layer, _)) = BUSY.get() {
        layer.hidden(true);
    }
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
    let spin = spinner::create(b, &ICON_LOADER_BIG);
    spin.style_image_recolor(lv::WHITE, 0);
    spin.style_image_recolor_opa(OPA_COVER, 0);
    let label = Obj::label(b);
    label.text(&tr("loading"));
    label.style_text_color(lv::WHITE, 0);
    label.style_text_font(font::ui22(), 0);
    label.style_margin_top(16, 0);
    label.hidden(true);
    BUSY.set(Some((b, label)));
}

// ---------------------------------------------------------------------------
// the row covers
//
// The loader has twelve slots and there can be sixty rows: they go to the
// rows that are visible and change hands as the list scrolls. The loader is
// Qobuz's, which names its images after the MD5 of the address, so two
// services cannot tread on each other.
// ---------------------------------------------------------------------------

fn art_wake() {
    if let Some(t) = ART_TIMER.get() {
        t.resume();
    }
}

fn art_release_slot(slot: usize) {
    if slot >= ROW_ART_SLOTS {
        return;
    }
    qobuzart::release(art_owner(), slot);
    ST.with(|s| s.slot_owner[slot] = None);
}

fn card_art_release(pool: usize) {
    if ST.with(|s| s.card_slot[pool].take()).is_some() {
        coverloader::release(SLOT_ROWS + pool);
    }
}

fn art_any_pending() -> bool {
    ST.with(|s| {
        s.slot_owner.iter().any(Option::is_some)
            || s.card_slot.iter().any(Option::is_some)
            || s.listen.iter().any(|l| l.cover_waiting)
    })
}

/// The pooled widget drawing this entry right now; None off screen. Twelve
/// comparisons, cheaper than keeping a map up to date.
fn thumb_showing(index: usize) -> Option<Obj> {
    let w = w()?;
    let pool = ST.with(|s| s.row_index.iter().position(|&i| i == index as i32))?;
    Some(w.rows[pool].thumb)
}

/// The descriptor of the picture entry `index` shows, if any.
fn picture_of(index: i32) -> Option<*const c_void> {
    let i = usize::try_from(index).ok()?;
    ST.with(|s| {
        let owner = s.art.get(i)?.source?;
        s.art.get(owner)?.image.as_ref().map(|im| im.image().raw().cast())
    })
}

/// The picture, or the microphone when there is none, on one pooled widget.
fn paint_thumb(thumb: Obj, index: i32) {
    if let Some(dsc) = picture_of(index) {
        thumb.remove_style(Some(&STYLE_ICON), 0);
        thumb.style_image_recolor_opa(OPA_TRANSP, 0);
        thumb.style_radius(6, 0);
        thumb.style_clip_corner(true, 0);
        thumb.src_raw(dsc);
        return;
    }
    // The microphone, not the musical note: a podcast row without a cover is
    // not a track.
    thumb.src(&ICON_PODCAST_LIST);
    thumb.add_style(&STYLE_ICON, 0);
    thumb.style_image_recolor_opa(OPA_COVER, 0);
    thumb.style_clip_corner(false, 0);
    thumb.style_radius(0, 0);
}

/// Records that the picture of `owner` is the one for `row`, and draws it if
/// that row is on screen. The two are the same row fresh out of the decoder.
fn show_cover(row: usize, owner: usize) {
    if row != owner {
        // It may already have asked for a copy of its own; that copy is now
        // pointless and the slot is worth more to a row that has nothing.
        let slots: Vec<usize> = ST.with(|s| (0..ROW_ART_SLOTS).filter(|&k| s.slot_owner[k] == Some(row)).collect());
        for slot in slots {
            art_release_slot(slot);
        }
    }
    ST.with(|s| {
        if let Some(a) = s.art.get_mut(row) {
            a.source = Some(owner);
        }
    });
    if let Some(t) = thumb_showing(row) {
        paint_thumb(t, row as i32);
    }
}

/// The row that owns a picture of this address; None when nobody has it yet.
fn cover_owner_for(s: &St, url: &str) -> Option<usize> {
    if url.is_empty() {
        return None;
    }
    s.art.iter().enumerate().position(|(i, a)| a.source == Some(i) && a.url == url)
}

/// A picture has just arrived: every row waiting for the same address gets
/// it now, the ones off screen included -- handing over a pointer costs
/// nothing and stops them from ever asking.
fn lend_cover(owner: usize) {
    let rows: Vec<usize> = ST.with(|s| {
        let url = s.art[owner].url.clone();
        (0..s.list_count.min(s.art.len())).filter(|&r| r != owner && s.art[r].source.is_none() && s.art[r].url == url).collect()
    });
    for row in rows {
        show_cover(row, owner);
    }
}

/// And the same for a failure: an address that would not download will not
/// for the other rows either.
fn fail_cover(owner: usize) {
    ST.with(|s| {
        let Some(url) = s.art.get(owner).map(|a| a.url.clone()) else { return };
        s.art[owner].failed = true;
        for a in s.art.iter_mut() {
            if a.source.is_none() && !a.url.is_empty() && a.url == url {
                a.failed = true;
            }
        }
    });
}

fn art_poll(timer: Timer) {
    if !art_any_pending() {
        timer.pause(); // nothing in flight: art_wake() starts it again
        return;
    }
    let mut freed = false;
    for slot in 0..ROW_ART_SLOTS {
        let Some(row) = ST.with(|s| s.slot_owner[slot]) else { continue };
        let (image, finished) = qobuzart::take(art_owner(), slot);
        let Some(image) = image else {
            if finished {
                // Failed: this address is never requested again.
                fail_cover(row);
                ST.with(|s| s.slot_owner[slot] = None);
                freed = true;
            }
            continue;
        };
        let kept = ST.with(|s| {
            s.slot_owner[slot] = None;
            let a = s.art.get_mut(row)?;
            a.image = Some(Box::new(image));
            Some(())
        });
        if kept.is_some() {
            show_cover(row, row);
            lend_cover(row);
        }
        freed = true;
    }

    // The covers of the podcasts on the card.
    for pool in 0..ROW_POOL {
        let Some(row) = ST.with(|s| s.card_slot[pool]) else { continue };
        let Some(got) = coverloader::take(SLOT_ROWS + pool) else { continue };
        ST.with(|s| s.card_slot[pool] = None);
        freed = true;
        let Some(image) = got else {
            ST.with(|s| {
                if let Some(a) = s.art.get_mut(row) {
                    a.failed = true;
                }
            });
            continue;
        };
        let wanted = ST.with(|s| {
            let ok = s.list_kind == Kind::Card && row < s.list_count && s.art.get(row).is_some_and(|a| a.source.is_none());
            if ok {
                s.art[row].image = Some(Box::new(image));
                s.art[row].source = Some(row);
            }
            ok
        });
        if wanted {
            if let Some(t) = thumb_showing(row) {
                paint_thumb(t, row as i32);
            }
        }
    }

    listen_art_poll();

    // A slot that frees up goes straight back out: there are more rows than
    // slots, and without this pass the rest would only be asked for on the
    // next scroll -- never, if the last scroll came while every slot was busy.
    if freed {
        art_request_visible();
    }
}

/// The covers wanted right now are the rows that exist: the pool IS the
/// visible band.
fn card_art_request_visible() {
    let Some(w) = w() else { return };
    for pool in 0..ROW_POOL {
        let wanted = ST.with(|s| {
            let row = usize::try_from(s.row_index[pool]).ok().filter(|&r| r < s.list_count)?;
            let a = s.art.get(row)?;
            if a.source.is_some() || a.failed || s.card_slot[pool] == Some(row) {
                return None;
            }
            Some((row, s.shows.get(row)?.first.clone()))
        });
        let Some((row, first)) = wanted else { continue };
        card_art_release(pool);
        if first.is_empty() {
            ST.with(|s| s.art[row].failed = true);
            continue;
        }
        // A thumbnail made before costs a small read; only a podcast seen for
        // the first time waits for the decoder.
        if let Some(image) = cover::thumb_cached(&first, ROW_THUMB) {
            ST.with(|s| {
                s.art[row].image = Some(Box::new(image));
                s.art[row].source = Some(row);
            });
            paint_thumb(w.rows[pool].thumb, row as i32);
            continue;
        }
        coverloader::request(SLOT_ROWS + pool, &first, ROW_THUMB);
        ST.with(|s| s.card_slot[pool] = Some(row));
        art_wake();
    }
}

fn art_request_visible() {
    if ST.with(|s| s.list_kind) == Kind::Card {
        card_art_request_visible();
        return;
    }
    for pool in 0..ROW_POOL {
        let wanted = ST.with(|s| {
            let row = usize::try_from(s.row_index[pool]).ok().filter(|&r| r < s.list_count)?;
            let a = s.art.get(row)?;
            if a.source.is_some() || a.failed || a.url.is_empty() {
                return None;
            }
            Some((row, cover_owner_for(s, &a.url), s.slot_owner.contains(&Some(row))))
        });
        let Some((row, owner, queued)) = wanted else { continue };
        // Already downloaded for another row of the same podcast: handed over
        // rather than a slot, a download and a decode spent on a copy.
        if let Some(owner) = owner {
            show_cover(row, owner);
            continue;
        }
        if queued {
            continue;
        }
        let Some((slot, url)) = ST.with(|s| {
            let slot = s.slot_owner.iter().position(Option::is_none)?;
            s.slot_owner[slot] = Some(row);
            Some((slot, s.art[row].url.clone()))
        }) else {
            return; // all busy: the rest when one frees up
        };
        art_wake();
        qobuzart::request(art_owner(), slot, &url, ROW_THUMB);
    }
}

/// Puts entry `index` on pooled widget `pool`, or hides it when there is no
/// entry. Nothing is created here: the widgets only change what they say and
/// where they sit.
fn row_bind(pool: usize, index: i32) {
    let Some(w) = w() else { return };
    let row = w.rows[pool];
    let Some(leaving) = ST.with(|s| (s.row_index[pool] != index).then_some(s.row_index[pool])) else { return };

    // The slot this widget's old entry was waiting on: letting it run would
    // fill a cover nobody is looking at while a visible row waits.
    if let Ok(leaving) = usize::try_from(leaving) {
        let slots: Vec<usize> = ST.with(|s| {
            if s.art.get(leaving).is_some_and(|a| a.source.is_some()) {
                return Vec::new();
            }
            (0..ROW_ART_SLOTS).filter(|&k| s.slot_owner[k] == Some(leaving)).collect()
        });
        for slot in slots {
            art_release_slot(slot);
        }
    }
    if ST.with(|s| s.card_slot[pool].is_some_and(|e| e as i32 != index)) {
        card_art_release(pool);
    }

    let bound = ST.with(|s| {
        s.row_index[pool] = index;
        let i = usize::try_from(index).ok().filter(|&i| i < s.list_count)?;
        let card = s.list_kind == Kind::Card;
        let (title, detail, badge) = if card {
            let show = s.shows.get(i)?;
            (podcastcard::show_name(show), card_detail(show), Some(show.downloaded))
        } else {
            let f = s.feeds.get(i)?;
            let on_card = if s.list_kind == Kind::Followed { s.followed_on_card.get(i).copied().unwrap_or(0) } else { 0 };
            (f.title.clone(), feed_detail(f, on_card), None)
        };
        Some((title, detail, badge, s.list_kind.has_row_menu()))
    });
    let Some((title, detail, badge, menu)) = bound else {
        row.button.hidden(true);
        return;
    };
    row.button.hidden(false);
    row.button.y(index * ROW_PITCH);
    row.title.text(&title);
    // Where a podcast on the card came from: downloaded here, or copied in.
    if let Some(downloaded) = badge {
        row.badge_icon.src(if downloaded { &ICON_DOWNLOAD_BADGE } else { &ICON_SD_CARD_BADGE });
    }
    row.badge.hidden(badge.is_none());
    if !detail.is_empty() {
        row.detail.text(&detail);
    }
    row.detail.hidden(detail.is_empty());
    // The three dots belong to a podcast, not an episode, and the same pool
    // serves every list: built on every row, shown where they offer something.
    row.menu_btn.hidden(!menu);
    paint_thumb(row.thumb, index);
}

/// Slides the pool to wherever the list has been scrolled to.
fn window_update() {
    let Some(w) = w() else { return };
    // From the top of the rows, under whatever sits above them.
    let scroll = (w.list_container.scroll_y() - w.list_body.get_y()).max(0);
    let count = ST.with(|s| s.list_count) as i32;
    let pool = ROW_POOL as i32;
    // One row of overdraw above, so a row arriving from the top is already
    // drawn rather than appearing as the gap reaches it.
    let mut first = scroll / ROW_PITCH - 1;
    if first + pool > count {
        first = count - pool;
    }
    let first = first.max(0);
    // Entry n is always on widget n % ROW_POOL, which makes a one-row slide
    // rebind one widget instead of all twelve.
    for i in 0..pool {
        let index = first + i;
        row_bind((index % pool) as usize, if index < count { index } else { -1 });
    }
    art_request_visible();
}

fn art_forget_rows() {
    for slot in 0..ROW_ART_SLOTS {
        art_release_slot(slot);
    }
    for pool in 0..ROW_POOL {
        card_art_release(pool);
    }
    // Nothing may still point at the pixels about to go: the widgets stay
    // alive across a list change, so they go back on the microphone first.
    if let Some(w) = w() {
        for r in &w.rows {
            r.button.hidden(true);
            paint_thumb(r.thumb, -1);
        }
    }
    ST.with(|s| {
        s.row_index = [-1; ROW_POOL];
        s.art.clear();
    });
}

/// Gives the decoded thumbnails back without taking the list apart: coming
/// back finds the list where it was left and only the pictures are fetched
/// again. `failed` stays: a cover that would not download still will not.
fn art_drop_pictures() {
    for slot in 0..ROW_ART_SLOTS {
        art_release_slot(slot);
    }
    for pool in 0..ROW_POOL {
        card_art_release(pool);
    }
    let images: Vec<Box<CoverImage>> = ST.with(|s| {
        s.art.iter_mut().filter_map(|a| {
            a.source = None;
            a.image.take()
        })
        .collect()
    });
    // Back to the microphone before the freed pixels can be drawn.
    if let Some(w) = w() {
        let indices = ST.with(|s| s.row_index);
        for (pool, r) in w.rows.iter().enumerate() {
            paint_thumb(r.thumb, indices[pool]);
        }
    }
    drop(images);
    // And back to the kernel, not merely the arena: a thumbnail is well under
    // the mmap threshold, so freeing them alone leaves the heap holding it.
    #[cfg(target_env = "gnu")]
    unsafe {
        libc::malloc_trim(0);
    }
}

fn list_loaded() {
    if let Some(t) = ART_DROP_TIMER.get() {
        t.pause(); // back before the wait ran out
    }
    // Whatever was given back while away is asked for again; free when
    // nothing was dropped.
    art_wake();
    window_update();
}

fn list_unloaded() {
    if let Some(t) = ART_DROP_TIMER.get() {
        t.reset();
        t.resume();
    }
}

// ---------------------------------------------------------------------------
// the rows
// ---------------------------------------------------------------------------

// The twelve rows, built once. Everything that can differ between one entry
// and the next is created here and shown or hidden at bind time: a recycled
// widget cannot grow a subtitle it was not born with.
fn build_row(pool: usize, body: Obj, width: i32) -> RowW {
    let button = Obj::button(body);
    button.size(width, ROW_HEIGHT);
    button.x(0);
    button.add_style(&STYLE_CARD, 0);
    button.add_style(&STYLE_CARD_PRESSED, LV_STATE_PRESSED);
    button.style_radius(12, 0);
    button.style_border_width(0, 0);
    button.style_shadow_width(0, 0);
    button.style_pad_hor(16, 0);
    button.style_pad_ver(0, 0);
    button.style_pad_column(8, 0);
    button.scrollable(false);
    button.hidden(true);
    button.flex_flow(LV_FLEX_FLOW_ROW);
    button.flex_align(LV_FLEX_ALIGN_START, LV_FLEX_ALIGN_CENTER, LV_FLEX_ALIGN_CENTER);
    // Gestures (back, and pulling the player in) often start on a row, and a
    // button keeps the press to itself.
    button.event_bubble(true);
    button.on(LV_EVENT_CLICKED, move |_| row_clicked(pool));

    // Always there, even without an address: a row without it would have its
    // text against the edge, out of line with every other row.
    let thumb = Obj::image(button);
    thumb.size(ROW_THUMB, ROW_THUMB);
    thumb.inner_align(LV_IMAGE_ALIGN_CENTER);
    thumb.event_bubble(true);
    paint_thumb(thumb, -1);

    // Over the cover's corner, out of the row's layout.
    let badge = Obj::new_obj(button);
    badge.remove_style_all();
    badge.ignore_layout(true);
    badge.size(24, 24);
    badge.style_radius(RADIUS_CIRCLE, 0);
    badge.style_bg_opa(OPA_COVER, 0);
    badge.style_bg_color(theme().screen_bg, 0);
    badge.pos(ROW_THUMB - 10, (ROW_HEIGHT + ROW_THUMB) / 2 - 18);
    badge.event_bubble(true);
    badge.hidden(true);
    let badge_icon = Obj::image(badge);
    badge_icon.src(&ICON_SD_CARD_BADGE);
    badge_icon.add_style(&STYLE_ICON, 0);
    badge_icon.center();
    badge_icon.event_bubble(true);

    let texts = Obj::new_obj(button);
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

    let menu_btn = plain_button(button, 44);
    menu_btn.hidden(true);
    menu_btn.on(LV_EVENT_CLICKED, move |e| row_menu(pool, e.current_target()));
    let dots = Obj::image(menu_btn);
    dots.src(&ICON_ELLIPSIS_VERTICAL);
    dots.add_style(&STYLE_ICON, 0);
    dots.style_image_recolor_opa(OPA_COVER, 0);
    dots.center();

    RowW { button, thumb, title, detail, menu_btn, badge, badge_icon }
}

/// `from` is the first NEW entry: 0 is a different list, a higher value is
/// another page of the same one. No widget is created or destroyed either way
/// -- the list is only as long as the body object says, and the pool slides.
fn fill_list(from: usize) {
    let Some(w) = w() else { return };
    filter_drop();
    if from == 0 {
        art_forget_rows();
    }
    let (kind, count, titles) = ST.with(|s| {
        s.list_count = if s.list_kind == Kind::Card { s.shows.len() } else { s.feeds.len() };
        s.art.resize_with(s.list_count, Art::default);
        // The addresses of every entry, on screen or not: the lending looks
        // for a row that already holds an address, usually one nobody sees.
        if s.list_kind != Kind::Card {
            for i in from..s.list_count {
                s.art[i].url = s.feeds[i].image.clone();
            }
        }
        // The entries under the pool have changed even where their numbers
        // have not: a search returning as many as the last would otherwise
        // leave every row saying what it said before.
        s.row_index = [-2; ROW_POOL];
        let titles: Vec<String> =
            if s.list_kind == Kind::Followed { s.feeds.iter().map(|f| f.title.clone()).collect() } else { Vec::new() };
        (s.list_kind, s.list_count, titles)
    });
    if kind == Kind::Followed {
        let on_card: Vec<usize> = titles.iter().map(|t| podcastcard::count_for_title(t)).collect();
        ST.with(|s| s.followed_on_card = on_card);
    }
    w.list_body.height(if count > 0 { count as i32 * ROW_PITCH } else { ROW_PITCH });
    if from == 0 {
        w.list_container.scroll_to_y(0, false);
    }
    window_update();

    // The tabs only on the three lists they name; there the title says
    // "Podcasts", because the lit tab already says which one is on screen.
    // Elsewhere it says what is on screen: the query.
    let home = kind.is_home();
    w.pill_row.hidden(!home);
    if let Some(r) = SEARCH_ROW.get() {
        r.hidden(!home);
    }
    // The magnifier and the gear belong to the SECTION, not to what is inside
    // it: on search results they go with the tabs.
    refresh_corner_buttons();
    refresh_section_tabs();
    w.list_title.text(&if home { tr("podcasts") } else { ST.with(|s| s.title.clone()) });

    if count == 0 && kind != Kind::Card {
        // The hint lives in the empty notice: it appears only to someone
        // whose list really is empty, rather than as a subtitle over a full one.
        w.list_empty.text(&tr(if kind == Kind::Followed { "podcast_none_followed" } else { "nothing_to_show" }));
        w.list_empty.hidden(false);
    } else {
        w.list_empty.hidden(true);
    }
    refresh_card_empty();
    refresh_listening();

    // A result can land after a notice took the page over -- the request was
    // on the wire when the Wi-Fi went. Filled anyway, so the page is whole
    // once the notice goes, but out of sight under it.
    if !w.note_label.is_hidden() {
        w.pill_row.hidden(true);
        w.list_container.hidden(true);
        w.list_empty.hidden(true);
    }
}

// ---------------------------------------------------------------------------
// the filter: the list on screen narrowed by name, in memory
// ---------------------------------------------------------------------------

static SEARCH_ROW: Ui<Option<Obj>> = Ui::new(None);
static FILTER: Ui<Option<FilterBar>> = Ui::new(None);
static FILTER_BTN: Ui<Option<Obj>> = Ui::new(None);
/// The list as it came, while the filter narrows it: (podcasts, shows,
/// whether paging could go on).
static UNFILTERED: UiRef<Option<(Vec<Feed>, Vec<Show>, bool)>> = UiRef::new(None);
/// The filter's own refill, which must not undo the filter.
static FILTERING: Ui<bool> = Ui::new(false);

fn filter_changed(_: usize, query: &str) {
    let q = Query::new(query);
    let backup = UNFILTERED.with(|u| u.take());
    let (feeds, shows, more) = backup.unwrap_or_else(|| ST.with(|s| (s.feeds.clone(), s.shows.clone(), s.page_more)));
    if q.is_empty() {
        ST.with(|s| {
            s.feeds = feeds;
            s.shows = shows;
            s.page_more = more;
        });
    } else {
        let kept_feeds: Vec<Feed> = textmatch::filter_staged(&feeds, &q, |f| f.title.as_str()).0.into_iter().map(|k| feeds[k].clone()).collect();
        let names: Vec<String> = shows.iter().map(podcastcard::show_name).collect();
        let kept_shows: Vec<Show> = textmatch::filter_staged(&names, &q, |n| n.as_str()).0.into_iter().map(|k| shows[k].clone()).collect();
        ST.with(|s| {
            s.feeds = kept_feeds;
            s.shows = kept_shows;
            // No paging while narrowed: a page would land in the short list.
            s.page_more = false;
        });
        UNFILTERED.with(|u| *u = Some((feeds, shows, more)));
    }
    FILTERING.set(true);
    fill_list(0);
    FILTERING.set(false);
}

/// The column (search field, tabs, list) gives the bar and the keys room.
fn filter_layout(_: usize) {
    let (Some(fb), Some(cfg), Some(w)) = (FILTER.get(), CFG.with(|c| c.clone()), w()) else { return };
    let (y, h) = filterbar::list_area(fb, settingsrow::content_top(&cfg), cfg.screen_height);
    if let Some(column) = w.list_container.parent() {
        column.y(y);
        column.height(h);
    }
    window_update();
}

/// Another list arrived: the filter of the one before goes with it.
fn filter_drop() {
    if FILTERING.get() {
        return;
    }
    UNFILTERED.with(|u| *u = None);
    if let Some(fb) = FILTER.get().filter(|fb| filterbar::is_shown(*fb)) {
        filterbar::reset(fb);
        filter_layout(0);
    }
}

// ---------------------------------------------------------------------------
// the list history (as tidalpage)
// ---------------------------------------------------------------------------

fn list_nav_drop() {
    ST.with(|s| s.inflight = None);
}

fn list_nav_commit() {
    let active = lv::screen_active();
    let inside = screen() == Some(active) || SEARCH_SCREEN.get() == Some(active);
    ST.with(|s| {
        let Some(Inflight { job, back, root }) = s.inflight.take() else { return };
        let job = Job { want: 0, more: false, episodes: Vec::new(), ..job };
        if back {
            s.history.pop();
        } else if root || !inside {
            // A tab is the section's root, not a step into something: going
            // from "Followed" to "Trending" and back must leave the section.
            // Entering from outside restarts the stack too -- but the search
            // screen is not outside: it is a keyboard over this page, and its
            // results are a step INSIDE the list being looked at.
            s.history.clear();
        } else if s.current.as_ref().is_some_and(|c| c.same_list(&job)) {
            return; // the same list reloaded is not a step forward
        } else if let Some(c) = s.current.take() {
            if s.history.len() < LIST_HISTORY_DEPTH {
                s.history.push(c);
            }
        }
        s.current = Some(job);
    });
}

/// The guard's peek, for the back swipe: is there a rung inside the page? It
/// moves nothing -- it only keeps another page from being drawn under the
/// finger.
fn list_back_has_step() -> bool {
    ST.with(|s| !s.history.is_empty())
}

fn list_back_guard() -> bool {
    let previous = ST.with(|s| {
        let prev = s.history.last().cloned();
        if prev.is_none() {
            s.current = None; // the stack is empty: leave the page
        }
        prev
    });
    let Some(previous) = previous else { return false };
    // The card's podcasts are drawn on the spot, not by the worker.
    if previous.kind == Kind::Card && show_card_now() {
        return true;
    }
    // Only peeked at: the stack shortens once the result has arrived.
    ST.with(|s| {
        s.inflight = Some(Inflight { job: previous.clone(), back: true, root: false });
        s.page_more = false;
        s.page_loading = false;
    });
    if previous.kind != Kind::Followed {
        busy_show(false);
    }
    submit(previous);
    true
}

// ---------------------------------------------------------------------------
// starting a job, and its result
// ---------------------------------------------------------------------------

fn submit(job: Job) {
    if let Some(ticket) = worker::submit(job) {
        podcastcard::feed_loaded(ticket, -1, None, None);
    }
}

fn run_ex(job: Job, root: bool) {
    if job.kind.is_list() {
        // A new list is starting: the old one's paging must not fire while it
        // is awaited.
        ST.with(|s| {
            s.inflight = Some(Inflight { job: job.clone(), back: false, root });
            s.page_more = false;
            s.page_loading = false;
        });
    }
    // No veil for the followed list: it is on the card and back at once, and
    // a veil that comes and goes in one frame is only a black flash. The veil
    // DOES cover the wait before an episode starts, with words, until the
    // result says playback has begun: a timed toast would leave before the
    // download it is about.
    if job.kind != Kind::Followed {
        busy_show(job.kind.plays());
    }
    submit(job);
}

fn run(job: Job) {
    run_ex(job, false);
}

// A higher limit when the scroll comes near the bottom: the same request again
// asking for one more page. No veil and no history -- the SAME list continuing,
// and the rows already there stay usable meanwhile.
fn maybe_load_more() {
    let Some(w) = w() else { return };
    if screen() != Some(lv::screen_active()) || gesture_active() {
        return;
    }
    // Within one screen of the bottom: the request takes a moment, and finding
    // the list stops at its last row is exactly what this replaces.
    if w.list_container.scroll_bottom() > w.list_container.get_height() {
        return;
    }
    let job = ST.with(|s| {
        if s.page_loading || !s.page_more {
            return None;
        }
        let cur = s.current.as_ref().filter(|j| j.kind.is_list() && !matches!(j.kind, Kind::Followed | Kind::Card))?;
        s.page_loading = true;
        // From the LIMIT asked last time, not the cleaned-up count: the
        // discards must not shift the step of the next request.
        Some(Job { want: s.result_want + LIMIT, more: true, ..cur.clone() })
    });
    if let Some(job) = job {
        submit(job);
    }
}

fn job_failed(error: &str) {
    list_nav_drop();
    gui::popup_show(error);
    ST.with(|s| s.page_loading = false);
    refresh_notes();
}

fn job_done(out: Outcome) {
    worker::taken();
    busy_hide();
    if !out.error.is_empty() {
        // What was on screen stays there, and so does the history.
        job_failed(&out.error);
        return;
    }
    let job = out.job;
    if job.kind.plays() {
        return;
    }
    // A page that comes back for a list no longer on screen is dropped.
    if job.more && !ST.with(|s| s.current.as_ref().is_some_and(|c| c.same_list(&job))) {
        ST.with(|s| s.page_loading = false);
        return;
    }
    let from = ST.with(|s| {
        let held = if s.list_kind == Kind::Card { s.shows.len() } else { s.feeds.len() };
        let mut from = if job.more { held } else { 0 };
        s.list_kind = job.kind;
        match out.payload {
            Payload::Feeds { feeds, raw, want } => {
                // Asked again with a higher limit, the chart can come back
                // SHORTER: redraw from where the list really ends.
                from = from.min(feeds.len());
                s.page_more = page_may_have_more(job.kind, raw, want, feeds.len());
                s.result_want = want;
                s.feeds = feeds;
            }
            Payload::Shows(shows) => {
                from = 0;
                s.page_more = false;
                s.shows = shows;
            }
            Payload::Nothing => s.page_more = false,
        }
        if !job.more {
            s.title = job.text.clone();
        }
        s.page_loading = false;
        from
    });
    fill_list(from);
    list_nav_commit();

    // The page only changes if the viewer is still where it expects: a result
    // arriving after they went elsewhere must not pull the list up. The search
    // screen counts as inside the section -- its results are what was asked.
    if SEARCH_SCREEN.get() == Some(lv::screen_active()) {
        if let Some(s) = screen() {
            switcher::switch_screen(s);
        }
    }
}

// ---------------------------------------------------------------------------
// a podcast's list, for its page (podcastcard)
// ---------------------------------------------------------------------------

fn feed_done(a: FeedAnswer) {
    worker::taken();
    // Only the latest request's: an older one is about a podcast no longer
    // open, or an earlier step of the same list.
    let latest = ST.with(|s| a.ticket == s.feed_ticket);
    if !latest {
        return;
    }
    match a.episodes {
        Ok(episodes) => {
            let n = episodes.len();
            ST.with(|s| {
                s.feed = episodes;
                s.feed_want = a.want;
                s.feed_more = a.full && n < FEED_MAX;
            });
            podcastcard::feed_loaded(a.ticket, n as i32, None, a.info.as_ref());
        }
        Err(error) => podcastcard::feed_loaded(a.ticket, -1, Some(&error), a.info.as_ref()),
    }
}

/// Asks for the first `want` episodes of a podcast -- the same request with a
/// higher limit is the next step of the same list. `with_info` asks for the
/// podcast's own record too. The answer comes to `podcastcard::feed_loaded`
/// with the number returned here.
pub fn feed_load(feed_id: i64, want: usize, with_info: bool) -> u32 {
    let ticket = ST.with(|s| {
        s.feed_ticket = s.feed_ticket.wrapping_add(1).max(1);
        s.feed_ticket
    });
    submit(Job { kind: Kind::Feed, id: feed_id, want, with_info, ticket, ..Default::default() });
    ticket
}

/// The list of the last answer.
pub fn feed_count() -> usize {
    ST.with(|s| s.feed.len())
}

pub fn feed_episode(index: i32) -> Option<Episode> {
    let i = usize::try_from(index).ok()?;
    ST.with(|s| s.feed.get(i).cloned())
}

/// The limit the last answer was asked with.
pub fn feed_want() -> usize {
    ST.with(|s| s.feed_want)
}

/// Whether the catalogue may have more.
pub fn feed_more() -> bool {
    ST.with(|s| s.feed_more)
}

/// The podcast the sidecar files are written for when its episodes are played
/// or kept: what the player's star follows it with.
pub fn set_browsing(feed: &Feed) {
    *worker::BROWSING.lock().unwrap_or_else(|e| e.into_inner()) = (feed.author.clone(), feed.image.clone());
}

/// Plays episode `index` of the list, with the ones after it queued. No toast:
/// the veil carries the words, and goes when the episode actually starts.
pub fn feed_play(index: i32) {
    let job = ST.with(|s| {
        let i = usize::try_from(index).ok().filter(|&i| i < s.feed.len())?;
        Some(Job { kind: Kind::Play, index, id: s.feed[i].id, episodes: s.feed.clone(), ..Default::default() })
    });
    if let Some(job) = job {
        run(job);
    }
}

/// Puts episode `index` after the one playing. False when it cannot.
pub fn feed_play_next(index: i32) -> bool {
    let Some(e) = feed_episode(index) else { return false };
    // Kept on the card, or already in the cache: that file. Otherwise the
    // cache's name for it, with the tags written now, and the episode comes
    // down when its turn arrives (prepare_track).
    let kept = podcastdl::path(&e, &e.feed_title).filter(|p| Path::new(p).exists());
    let path = kept.or_else(|| podcastcache::find(e.id)).unwrap_or_else(|| {
        let (author, image) = worker::BROWSING.lock().unwrap_or_else(|e| e.into_inner()).clone();
        podcastcache::write_sidecars(e.id, &e.mime, &e.title, &e.feed_title, e.feed_id, &author, &image, &e.image, false);
        podcastcache::path(e.id, &e.mime)
    });
    !path.is_empty() && playlist::insert_next(&path)
}

/// Keeps episode `index` on the card, in the folder named after `feed_title`,
/// with the card that follows the download.
pub fn feed_download(index: i32, feed_title: &str) {
    feed_download_many(&[index], feed_title);
}

/// The same for several episodes, one after the other behind the same card.
/// Those already on the card are left out.
pub fn feed_download_many(indices: &[i32], feed_title: &str) {
    let episodes: Vec<Episode> = ST.with(|s| {
        indices.iter().filter_map(|&i| usize::try_from(i).ok().and_then(|i| s.feed.get(i)).cloned()).collect()
    });
    download::start(episodes, feed_title);
}

/// An episode of the catalogue left halfway that is not in the list drawn:
/// its podcast's list is asked for, and it plays with the ones after it.
pub fn resume(state: &EpisodeState) {
    if state.episode_id <= 0 {
        return;
    }
    if ST.with(|s| s.offline) {
        toast::error("enable_wi_fi_first");
        return;
    }
    run(Job { kind: Kind::Resume, id: state.episode_id, feed: state.feed_id, ..Default::default() });
}

/// The cover at the head of a podcast's page, from its address.
pub fn hero_request(url: &str, size: i32) {
    if !url.is_empty() {
        qobuzart::request(art_owner(), HERO_ART_SLOT, url, size);
    }
}

/// None while it is coming; Some(None) when it failed.
pub fn hero_take() -> Option<Option<CoverImage>> {
    match qobuzart::take(art_owner(), HERO_ART_SLOT) {
        (Some(image), _) => Some(Some(image)),
        (None, true) => Some(None),
        (None, false) => None,
    }
}

pub fn hero_release() {
    qobuzart::release(art_owner(), HERO_ART_SLOT);
}

// ---------------------------------------------------------------------------
// tapping a row, and its three dots: follow, or stop
// ---------------------------------------------------------------------------

fn row_clicked(pool: usize) {
    if gesture_active() {
        return;
    }
    // The entry is looked up now: the widget that is entry 3 one moment is
    // entry 51 the next.
    let target = ST.with(|s| {
        let i = usize::try_from(s.row_index[pool]).ok().filter(|&i| i < s.list_count)?;
        Some(if s.list_kind == Kind::Card { Err(s.shows.get(i)?.clone()) } else { Ok(s.feeds.get(i)?.clone()) })
    });
    match target {
        Some(Err(show)) => podcastcard::open(&show),
        // A podcast: its page, with its record as the list has it.
        Some(Ok(feed)) => podcastcard::open_feed(&feed),
        None => {}
    }
}

fn menu_feed() -> Option<Feed> {
    ST.with(|s| s.menu_row.filter(|&i| i < s.list_count).and_then(|i| s.feeds.get(i).cloned()))
}

fn follow() {
    if let Some(f) = menu_feed() {
        podcastsubs::follow(&f);
        gui::notify_popup(&tr("podcast_now_following"));
    }
}

fn unfollow() {
    let Some(f) = menu_feed() else { return };
    podcastsubs::unfollow(f.id);
    gui::notify_popup(&tr("podcast_no_longer_following"));
    // If the followed list itself is on screen, the row goes at once: leaving
    // it would mean a list that is no longer true.
    if ST.with(|s| s.list_kind) == Kind::Followed {
        ST.with(|s| s.feeds = podcastsubs::list());
        fill_list(0);
    }
}

fn show_keep_limit_menu(feed_id: i64, anchor: Obj) {
    let settings = podcastsubs::settings(feed_id);
    let make = |limit: i32, label: &str| {
        let mut s = settings;
        s.keep_limit = limit;
        Item::new(label, move || {
            podcastsubs::set_settings(feed_id, s);
        })
        .checked(settings.keep_limit == limit)
    };
    popover::show(
        anchor,
        &[
            make(0, "Keep at most: Off"),
            make(5, "Keep at most: 5"),
            make(10, "Keep at most: 10"),
            make(20, "Keep at most: 20"),
        ],
    );
}

fn row_menu(pool: usize, anchor: Obj) {
    let feed = ST.with(|s| {
        let i = usize::try_from(s.row_index[pool]).ok().filter(|&i| i < s.list_count)?;
        s.menu_row = Some(i);
        s.feeds.get(i).cloned()
    });
    let Some(feed) = feed else { return };
    if !podcastsubs::is_followed(feed.id) {
        popover::show(anchor, &[Item::new("podcast_follow", follow)]);
        return;
    }
    let settings = podcastsubs::settings(feed.id);
    let id = feed.id;
    let keep_label = match settings.keep_limit {
        5 => "Keep at most: 5",
        10 => "Keep at most: 10",
        20 => "Keep at most: 20",
        _ => "Keep at most: Off",
    };
    let mut auto_s = settings;
    auto_s.auto_download = !auto_s.auto_download;
    let mut del_s = settings;
    del_s.delete_played = !del_s.delete_played;
    popover::show(
        anchor,
        &[
            Item::new("Auto-download new episodes", move || {
                podcastsubs::set_settings(id, auto_s);
            })
            .checked(settings.auto_download),
            Item::new("Delete after heard", move || {
                podcastsubs::set_settings(id, del_s);
            })
            .checked(settings.delete_played),
            Item::new(keep_label, move || show_keep_limit_menu(id, anchor)),
            Item::new("podcast_unfollow", unfollow),
        ],
    );
}

// ---------------------------------------------------------------------------
// the tabs and the corner buttons
// ---------------------------------------------------------------------------

fn refresh_section_tabs() {
    let active = match ST.with(|s| s.list_kind) {
        Kind::Followed => TAB_FOLLOWED,
        Kind::Card => TAB_CARD,
        Kind::Trending => TAB_TRENDING,
        _ => -1,
    };
    let mut tabs = TABS.with(std::mem::take);
    tabs.set_active(active);
    TABS.with(|t| *t = tabs);
}

fn tabs_enable(enabled: bool) {
    let mut tabs = TABS.with(std::mem::take);
    tabs.set_enabled(TAB_FOLLOWED, enabled);
    tabs.set_enabled(TAB_TRENDING, enabled);
    TABS.with(|t| *t = tabs);
}

// The corner buttons' visibility has a single owner, because two owners of
// one flag means whichever runs last wins. The magnifier needs the keys, a
// network and a home view. The gear needs none of that and stays up over the
// notices too: the settings apply to the episodes on the card as well.
fn refresh_corner_buttons() {
    let kind = ST.with(|s| s.list_kind);
    let home = kind.is_home() || kind == Kind::None;
    let online = podcast::configured() && network_up();
    let search = online && home;
    let local = home || !online;
    // The funnel on any list, left of whichever of the other two show.
    let filter = kind != Kind::None;
    if let (Some(w), Some(cfg)) = (w(), CFG.with(|c| c.clone())) {
        // The heading gets the width the buttons are not using.
        settingsrow::title_corner_slots(Some(w.list_title), &cfg, search as i32 + local as i32 + filter as i32);
        if let Some(b) = FILTER_BTN.get() {
            b.hidden(!filter);
            b.x(-cfg.padding - (search as i32 + local as i32) * (56 + 6));
        }
    }
    if let Some(b) = SEARCH_BTN.get() {
        b.hidden(!search);
    }
    if let Some(b) = SETTINGS_BTN.get() {
        b.hidden(!local);
    }
}

// The colours set by hand, again after a theme change: without it the lit tab
// keeps the previous accent.
fn refresh_pills() {
    refresh_section_tabs();
    if let Some(w) = w() {
        for l in &w.listen {
            l.bar.style_bg_color(theme().accent, LV_PART_INDICATOR);
        }
    }
}

fn pill_clicked(kind: Kind) {
    if !gesture_active() {
        run_home_view(kind);
    }
}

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

// ---------------------------------------------------------------------------
// "Now listening" and "Continue listening"
// ---------------------------------------------------------------------------

fn listen_home() -> bool {
    let kind = ST.with(|s| s.list_kind);
    matches!(kind, Kind::Followed | Kind::Card) && w().is_none_or(|w| w.note_label.is_hidden())
}

fn listen_thumb(k: usize, pictured: bool) {
    let Some(w) = w() else { return };
    let thumb = w.listen[k].thumb;
    let dsc = if pictured { ST.with(|s| s.listen[k].image.as_ref().map(|im| im.image().raw().cast::<c_void>())) } else { None };
    if let Some(dsc) = dsc {
        thumb.remove_style(Some(&STYLE_ICON), 0);
        thumb.style_image_recolor_opa(OPA_TRANSP, 0);
        thumb.style_radius(6, 0);
        thumb.style_clip_corner(true, 0);
        thumb.src_raw(dsc);
    } else {
        thumb.src(&ICON_PODCAST_LIST);
        thumb.add_style(&STYLE_ICON, 0);
        thumb.style_image_recolor_opa(OPA_COVER, 0);
        thumb.style_clip_corner(false, 0);
    }
}

/// The picture of row `k`: the cover of the file at `path`, or the microphone
/// when there is no file to take it from.
fn listen_cover(k: usize, path: Option<&str>) {
    let want = path.filter(|p| !p.is_empty() && Path::new(p).exists() && !growfile::is_growing(p)).unwrap_or("");
    if ST.with(|s| s.listen[k].cover_path == want) {
        return;
    }
    coverloader::release(SLOT_LISTENING + k);
    listen_thumb(k, false);
    let old = ST.with(|s| {
        let l = &mut s.listen[k];
        l.cover_waiting = false;
        l.cover_path = want.to_string();
        l.image.take()
    });
    drop(old);
    if want.is_empty() {
        return;
    }
    if let Some(image) = cover::thumb_cached(want, ROW_THUMB) {
        ST.with(|s| s.listen[k].image = Some(Box::new(image)));
        listen_thumb(k, true);
        return;
    }
    coverloader::request(SLOT_LISTENING + k, want, ROW_THUMB);
    ST.with(|s| s.listen[k].cover_waiting = true);
    art_wake();
}

fn listen_art_poll() {
    for k in 0..LISTEN_ROWS {
        if !ST.with(|s| s.listen.get(k).is_some_and(|l| l.cover_waiting)) {
            continue;
        }
        match coverloader::take(SLOT_LISTENING + k) {
            Some(Some(image)) => {
                listen_thumb(k, false);
                let old = ST.with(|s| {
                    s.listen[k].cover_waiting = false;
                    s.listen[k].image.replace(Box::new(image))
                });
                drop(old);
                listen_thumb(k, true);
            }
            Some(None) => ST.with(|s| s.listen[k].cover_waiting = false),
            None => {}
        }
    }
}

/// The detail line of a listening row: the podcast and how much is left.
fn listen_detail(show: &str, position: f64, duration: f64) -> String {
    let left = if duration > position { format_duration((duration - position) as i32) } else { String::new() };
    if left.is_empty() {
        return show.to_string();
    }
    let rest = trf("podcast_minutes_left", &[&left]);
    let show: String = show.chars().take(160).collect();
    if show.is_empty() {
        rest
    } else {
        format!("{show} \u{b7} {rest}")
    }
}

fn listen_fill(row: ListenW, title: &str, show: &str, position: f64, duration: f64) {
    row.title.text(title);
    row.detail.text(&listen_detail(show, position, duration));
    let permille = if duration > 0.0 { ((position * 1000.0 / duration) as i32).min(1000) } else { 0 };
    row.bar.bar_value(permille, false);
}

/// The list's rows start under the block above them, whatever it holds.
fn place_list_body() {
    let Some(w) = w() else { return };
    let any = !w.now_header.is_hidden() || !w.continue_header.is_hidden() || !w.card_empty.is_hidden();
    w.top_block.hidden(!any);
    let mut y = 0;
    if any {
        w.top_block.update_layout();
        y = w.top_block.get_height() + TOP_BLOCK_GAP;
    }
    if w.list_body.get_y() != y {
        w.list_body.y(y);
        window_update();
    }
    // The empty notice sits under whatever is above the list.
    w.list_container.update_layout();
    w.list_empty.align_to(w.list_container, LV_ALIGN_TOP_MID, 0, y + 60);
}

fn is_playing_episode(st: &device_state::State) -> bool {
    !st.live && st.status != Status::Stopped && podcastcache::is_episode(&st.current_file)
}

fn refresh_listening() {
    let Some(w) = w() else { return };
    let home = listen_home();
    let now = device_state::get();
    let playing_one = home && is_playing_episode(&now);
    if playing_one {
        let known = podcaststate::get(&now.current_file).filter(|k| !k.title.is_empty());
        let (title, show) = match known {
            Some(k) => (k.title, k.show),
            None => (now.metadata.title.clone(), now.metadata.album.clone()),
        };
        ST.with(|s| {
            if s.now_id_path != now.current_file {
                s.now_id_path = now.current_file.clone();
                s.now_id = podcastcache::episode_id(&now.current_file);
            }
            s.listen[0].state = EpisodeState { title: title.clone(), show: show.clone(), ..Default::default() };
            s.listen_now_path = now.current_file.clone();
        });
        listen_fill(w.listen[0], &title, &show, now.progress_current_secs, now.progress_total_secs);
        w.listen[0].action_icon.src(if now.status == Status::Playing { &ICON_PAUSE_SMALL } else { &ICON_PLAY_SMALL });
        listen_cover(0, Some(&now.current_file));
    } else {
        ST.with(|s| s.listen_now_path.clear());
        listen_cover(0, None);
    }
    w.now_header.hidden(!playing_one);
    w.listen[0].button.hidden(!playing_one);

    let mut shown = 0;
    if home {
        let (offline, now_id) = ST.with(|s| (s.offline, s.now_id));
        for st in podcaststate::in_progress(LISTEN_ROWS * 2) {
            if shown >= LISTEN_ROWS - 1 {
                break;
            }
            // The episode in the player is the row above.
            if playing_one && ((!st.path.is_empty() && st.path == now.current_file) || (now_id > 0 && st.episode_id == now_id)) {
                continue;
            }
            let on_card = !st.path.is_empty() && Path::new(&st.path).exists() && !growfile::is_growing(&st.path);
            let reachable = st.episode_id > 0 && !offline;
            if !on_card && !reachable {
                continue;
            }
            let k = 1 + shown;
            listen_fill(w.listen[k], &st.title, &st.show, st.position, st.duration);
            listen_cover(k, if on_card { Some(&st.path) } else { None });
            w.listen[k].button.hidden(false);
            ST.with(|s| s.listen[k].state = st);
            shown += 1;
        }
    }
    for k in 1 + shown..LISTEN_ROWS {
        w.listen[k].button.hidden(true);
        listen_cover(k, None);
    }
    w.continue_header.hidden(shown == 0);
    place_list_body();
}

// Once a second: how far the episode in the player has got, and whether it is
// playing. Anything more -- another episode, or none -- draws the block again.
fn listen_tick() {
    let Some(w) = w() else { return };
    let now = device_state::get();
    let playing_one = listen_home() && is_playing_episode(&now);
    let shown = ST.with(|s| s.listen_now_path.clone());
    if (if playing_one { now.current_file.as_str() } else { "" }) != shown {
        refresh_listening();
        return;
    }
    if !playing_one {
        return;
    }
    let (title, show) = ST.with(|s| (s.listen[0].state.title.clone(), s.listen[0].state.show.clone()));
    listen_fill(w.listen[0], &title, &show, now.progress_current_secs, now.progress_total_secs);
    w.listen[0].action_icon.src(if now.status == Status::Playing { &ICON_PAUSE_SMALL } else { &ICON_PLAY_SMALL });
}

fn continue_play(st: &EpisodeState) {
    // An episode of the catalogue goes back through its podcast's list when
    // the network allows, so the episodes after it follow it; a file on the
    // card, or anything without the network, plays from where it is.
    let kept = !st.path.is_empty() && podcastdl::owns(&st.path);
    if st.episode_id > 0 && !ST.with(|s| s.offline) && !kept {
        *worker::BROWSING.lock().unwrap_or_else(|e| e.into_inner()) = (String::new(), st.image.clone());
        resume(st);
        return;
    }
    if !podcastcard::play(st) {
        toast::error("podcast_that_episode_is_gone");
    }
}

fn listen_row_clicked(k: usize, target: Obj) {
    if gesture_active() {
        return;
    }
    let Some(w) = w() else { return };
    // The round button on the row answers for itself.
    if target == w.listen[k].action || target == w.listen[k].action_icon {
        return;
    }
    if k == 0 {
        player::refresh_now_playing();
        player::sheet_open(true);
        return;
    }
    let st = ST.with(|s| s.listen[k].state.clone());
    continue_play(&st);
}

fn listen_action_clicked(k: usize) {
    if gesture_active() {
        return;
    }
    if k == 0 {
        player::key_play_pause();
        listen_tick();
        return;
    }
    let st = ST.with(|s| s.listen[k].state.clone());
    continue_play(&st);
}

fn make_header(parent: Obj, key: &str) -> Obj {
    let label = Obj::label(parent);
    label.text(&tr(key));
    label.add_style(&STYLE_TEXT, 0);
    label.style_text_font(font::ui22_bold(), 0);
    label.hidden(true);
    label
}

fn build_listen_row(k: usize, parent: Obj) -> ListenW {
    let button = Obj::button(parent);
    button.size(lv::pct(100), LISTEN_ROW_HEIGHT);
    button.add_style(&STYLE_CARD, 0);
    button.add_style(&STYLE_CARD_PRESSED, LV_STATE_PRESSED);
    button.style_radius(12, 0);
    button.style_border_width(0, 0);
    button.style_shadow_width(0, 0);
    button.style_pad_hor(14, 0);
    button.style_pad_column(12, 0);
    button.scrollable(false);
    button.flex_flow(LV_FLEX_FLOW_ROW);
    button.flex_align(LV_FLEX_ALIGN_START, LV_FLEX_ALIGN_CENTER, LV_FLEX_ALIGN_CENTER);
    button.event_bubble(true);
    button.on(LV_EVENT_CLICKED, move |e| listen_row_clicked(k, e.target()));

    let thumb = Obj::image(button);
    thumb.size(ROW_THUMB, ROW_THUMB);
    thumb.inner_align(LV_IMAGE_ALIGN_CENTER);
    thumb.event_bubble(true);
    thumb.src(&ICON_PODCAST_LIST);
    thumb.add_style(&STYLE_ICON, 0);
    thumb.style_image_recolor_opa(OPA_COVER, 0);

    let texts = bare(button);
    texts.flex_grow(1);
    texts.height(SIZE_CONTENT);
    texts.style_pad_row(5, 0);
    texts.flex_flow(LV_FLEX_FLOW_COLUMN);

    let title = Obj::label(texts);
    title.long_mode(LV_LABEL_LONG_MODE_DOTS);
    title.width(lv::pct(100));
    title.height(font::ui20().line_height());
    title.add_style(&STYLE_TEXT, 0);
    title.style_text_font(font::ui20(), 0);

    let detail = Obj::label(texts);
    detail.long_mode(LV_LABEL_LONG_MODE_DOTS);
    detail.width(lv::pct(100));
    detail.height(font::ui16().line_height());
    detail.add_style(&STYLE_TEXT_DIM, 0);
    detail.style_text_font(font::ui16(), 0);

    let bar = Obj::bar(texts);
    bar.size(lv::pct(100), 5);
    bar.bar_range(0, 1000);
    bar.style_bg_color(theme().surface_pressed, LV_PART_MAIN);
    bar.style_bg_opa(OPA_COVER, LV_PART_MAIN);
    bar.style_bg_color(theme().accent, LV_PART_INDICATOR);
    bar.style_radius(RADIUS_CIRCLE, LV_PART_MAIN);
    bar.style_radius(RADIUS_CIRCLE, LV_PART_INDICATOR);
    bar.event_bubble(true);

    // Bubbling, so a swipe that starts on it still reaches the page.
    let action = Obj::button(button);
    action.remove_style_all();
    action.size(52, 52);
    action.style_radius(RADIUS_CIRCLE, 0);
    action.add_style(&STYLE_ACCENT_BG, 0);
    action.style_bg_opa(OPA_COVER, 0);
    action.event_bubble(true);
    action.on(LV_EVENT_CLICKED, move |_| listen_action_clicked(k));
    let action_icon = Obj::image(action);
    action_icon.src(&ICON_PLAY_SMALL);
    action_icon.style_image_recolor(lv::WHITE, 0);
    action_icon.style_image_recolor_opa(OPA_COVER, 0);
    action_icon.center();
    action_icon.event_bubble(true);

    button.hidden(true);
    ListenW { button, thumb, title, detail, bar, action, action_icon }
}

fn build_card_empty(parent: Obj) -> Obj {
    let card_empty = bare(parent);
    card_empty.size(lv::pct(100), SIZE_CONTENT);
    card_empty.style_pad_row(10, 0);
    card_empty.flex_flow(LV_FLEX_FLOW_COLUMN);
    card_empty.flex_align(LV_FLEX_ALIGN_START, LV_FLEX_ALIGN_CENTER, LV_FLEX_ALIGN_CENTER);

    let icon = Obj::image(card_empty);
    icon.src(&ICON_FOLDER_OPEN);
    icon.add_style(&STYLE_ICON, 0);
    icon.style_image_opa(OPA_60, 0);
    icon.event_bubble(true);

    let title = Obj::label(card_empty);
    title.text(&tr("podcast_card_empty_title"));
    title.add_style(&STYLE_TEXT, 0);
    title.style_text_font(font::ui22(), 0);

    let text = Obj::label(card_empty);
    text.text(&tr("podcast_card_empty_text"));
    text.long_mode(LV_LABEL_LONG_MODE_WRAP);
    text.width(lv::pct(100));
    text.style_text_align(LV_TEXT_ALIGN_CENTER, 0);
    text.add_style(&STYLE_TEXT_DIM, 0);
    text.style_text_font(font::ui18(), 0);

    // What a filled folder looks like.
    let tree = Obj::new_obj(card_empty);
    tree.size(lv::pct(100), SIZE_CONTENT);
    tree.add_style(&STYLE_CARD, 0);
    tree.style_radius(12, 0);
    tree.style_border_width(0, 0);
    tree.style_shadow_width(0, 0);
    tree.style_pad_all(14, 0);
    tree.scrollable(false);
    tree.event_bubble(true);
    let tree_text = Obj::label(tree);
    tree_text.text(&format!(
        "{}/\n    {}/\n        cover.jpg\n        2026-10-05 {}.mp3",
        podcastdl::FOLDER,
        tr("podcast_tree_show"),
        tr("podcast_tree_episode")
    ));
    tree_text.add_style(&STYLE_TEXT, 0);
    tree_text.style_text_font(font::ui18(), 0);
    tree_text.style_text_line_space(4, 0);

    card_empty.hidden(true);
    card_empty
}

/// The empty card's explanation, in the list's place: only on that tab, and
/// only while the Podcast folder holds nothing.
fn refresh_card_empty() {
    let Some(w) = w() else { return };
    let show = ST.with(|s| s.list_kind == Kind::Card && s.list_count == 0) && w.note_label.is_hidden();
    w.card_empty.hidden(!show);
}

/// The line about the network, and which tabs can be used: the two that need
/// the network are greyed without it.
fn refresh_offline() {
    let Some(w) = w() else { return };
    let offline = ST.with(|s| s.offline);
    if offline {
        w.offline_label.text(&tr(if podcast::configured() { "podcast_offline_no_wifi" } else { "podcast_offline_no_keys" }));
    }
    w.offline_banner.hidden(!offline);
    tabs_enable(!offline);
    refresh_pills();
}

fn offline_banner_clicked() {
    if podcast::configured() && !network_up() {
        open_wifi_settings();
    }
}

fn open_wifi_settings() {
    if let Some(s) = screens::WIFISETTINGS.get() {
        switcher::switch_screen(s);
    }
}

fn build_offline_banner(column: Obj, cfg: &GuiConfig) -> (Obj, Obj) {
    let banner = Obj::button(column);
    banner.width(cfg.screen_width - 2 * cfg.padding);
    banner.height(SIZE_CONTENT);
    unsafe { lv_obj_set_style_margin_left(banner.raw(), cfg.padding, 0) };
    banner.add_style(&STYLE_CARD, 0);
    banner.style_radius(12, 0);
    banner.style_border_width(0, 0);
    banner.style_shadow_width(0, 0);
    banner.style_pad_all(12, 0);
    banner.style_pad_column(12, 0);
    banner.scrollable(false);
    banner.flex_flow(LV_FLEX_FLOW_ROW);
    banner.flex_align(LV_FLEX_ALIGN_START, LV_FLEX_ALIGN_CENTER, LV_FLEX_ALIGN_CENTER);
    banner.event_bubble(true);
    banner.on(LV_EVENT_CLICKED, |_| offline_banner_clicked());

    let icon = Obj::image(banner);
    icon.src(&ICON_WIFI_OFF);
    icon.add_style(&STYLE_ICON, 0);
    icon.event_bubble(true);

    let label = Obj::label(banner);
    label.long_mode(LV_LABEL_LONG_MODE_WRAP);
    label.flex_grow(1);
    label.add_style(&STYLE_TEXT_DIM, 0);
    label.style_text_font(font::ui18(), 0);
    label.text("");
    banner.hidden(true);
    (banner, label)
}

// ---------------------------------------------------------------------------
// the page: tabs on top, list below
// ---------------------------------------------------------------------------

fn build_page(cfg: &GuiConfig) -> W {
    let screen = Obj::screen();
    screen.on(LV_EVENT_SCREEN_LOADED, |_| list_loaded());
    screen.on(LV_EVENT_SCREEN_UNLOADED, |_| list_unloaded());
    screen.add_style(&STYLE_SCREEN, 0);

    // The title follows what is on screen: "Podcasts" on the three home lists,
    // the query on a search.
    let list_title = settingsrow::title(screen, cfg, "podcasts");
    settingsrow::title_corner_slots(Some(list_title), cfg, 2);
    let content_top = settingsrow::content_top(cfg);

    // The column: the tabs and the list, one above the other. Not
    // settingsrow::page(), which gives a single container.
    let column = Obj::new_obj(screen);
    column.size(lv::pct(100), cfg.screen_height - content_top);
    column.align(LV_ALIGN_TOP_LEFT, 0, content_top);
    column.style_bg_opa(OPA_TRANSP, 0);
    column.style_border_width(0, 0);
    column.style_radius(0, 0);
    column.style_pad_all(0, 0);
    column.style_pad_gap(12, 0);
    column.scrollable(false);
    column.flex_flow(LV_FLEX_FLOW_COLUMN);
    column.flex_align(LV_FLEX_ALIGN_START, LV_FLEX_ALIGN_START, LV_FLEX_ALIGN_START);

    // The section's search over what is followed and what is on the card;
    // the catalogue's own search stays behind the magnifier.
    let search_row = bare(column);
    search_row.size(lv::pct(100), SIZE_CONTENT);
    search_row.style_pad_hor(cfg.padding, 0);
    gridpage::search_field(search_row, "search_podcasts", || search::open_in(search::Domain::Podcasts));
    SEARCH_ROW.set(Some(search_row));

    let pill_row = Obj::new_obj(column);
    pill_row.size(lv::pct(100), SIZE_CONTENT);
    pill_row.style_bg_opa(OPA_TRANSP, 0);
    pill_row.style_border_width(0, 0);
    pill_row.style_pad_ver(0, 0);
    pill_row.style_pad_hor(cfg.padding, 0);
    pill_row.scrollable(false);
    // Presses that miss a tab belong to the column below, which carries the
    // swipe back and the player sheet.
    pill_row.event_bubble(true);

    let mut tabs = TABS.with(std::mem::take);
    tabs.create(pill_row);
    for (key, kind) in [("podcast_pill_followed", Kind::Followed), ("podcast_pill_card", Kind::Card), ("podcast_pill_trending", Kind::Trending)] {
        if let Some(tab) = tabs.add(key, None) {
            tab.on(LV_EVENT_CLICKED, move |_| pill_clicked(kind));
        }
    }
    TABS.with(|t| *t = tabs);

    let (offline_banner, offline_label) = build_offline_banner(column, cfg);

    let list_container = Obj::new_obj(column);
    list_container.width(lv::pct(100));
    list_container.flex_grow(1);
    list_container.style_bg_opa(OPA_TRANSP, 0);
    list_container.style_border_width(0, 0);
    list_container.style_radius(0, 0);
    list_container.style_pad_hor(cfg.padding, 0);
    list_container.style_pad_ver(0, 0);
    list_container.scroll_dir(LV_DIR_VER);

    // The body: no layout, no background, exactly as tall as the whole list.
    // The rows are placed inside it by hand -- flex and y() cannot both decide
    // where a row goes.
    let row_width = cfg.screen_width - 2 * cfg.padding;
    let list_body = Obj::new_obj(list_container);
    list_body.width(row_width);
    list_body.height(ROW_PITCH);
    list_body.pos(0, 0);
    list_body.style_bg_opa(OPA_TRANSP, 0);
    list_body.style_border_width(0, 0);
    list_body.style_pad_all(0, 0);
    list_body.scrollable(false);
    // Presses go row -> body -> container; without this they stop here and
    // the swipes never see a gesture that began on a row.
    list_body.event_bubble(true);
    let rows: Vec<RowW> = (0..ROW_POOL).map(|pool| build_row(pool, list_body, row_width)).collect();
    let rows: [RowW; ROW_POOL] = rows.try_into().unwrap_or_else(|_| unreachable!());

    // Above the rows, scrolling with them: the episodes being listened to, and
    // what to do with an empty Podcast folder.
    let top_block = bare(list_container);
    top_block.size(row_width, SIZE_CONTENT);
    top_block.pos(0, 0);
    top_block.style_pad_row(10, 0);
    top_block.flex_flow(LV_FLEX_FLOW_COLUMN);
    let now_header = make_header(top_block, "podcast_now_listening");
    let first = build_listen_row(0, top_block);
    let continue_header = make_header(top_block, "podcast_continue_listening");
    let mut listen = vec![first];
    listen.extend((1..LISTEN_ROWS).map(|k| build_listen_row(k, top_block)));
    let listen: [ListenW; LISTEN_ROWS] = listen.try_into().unwrap_or_else(|_| unreachable!());
    top_block.hidden(true);
    let card_empty = build_card_empty(top_block);

    // On the screen and not in the container: in the middle of the page,
    // which inside the body would mean positioning it against a height that
    // changes with a list that, here, has no entries.
    let list_empty = Obj::label(screen);
    list_empty.text(&tr("nothing_to_show"));
    list_empty.long_mode(LV_LABEL_LONG_MODE_WRAP);
    list_empty.width(cfg.screen_width - 4 * cfg.padding);
    list_empty.style_text_align(LV_TEXT_ALIGN_CENTER, 0);
    list_empty.add_style(&STYLE_TEXT_DIM, 0);
    list_empty.style_text_font(font::ui24(), 0);
    list_empty.align(LV_ALIGN_TOP_MID, 0, content_top + 140);
    list_empty.hidden(true);

    // The same spot, for when the section cannot work at all.
    let note_label = Obj::label(screen);
    note_label.text("");
    note_label.long_mode(LV_LABEL_LONG_MODE_WRAP);
    note_label.width(cfg.screen_width - 2 * cfg.padding);
    note_label.add_style(&STYLE_TEXT_DIM, 0);
    note_label.style_text_font(font::ui22(), 0);
    note_label.style_text_align(LV_TEXT_ALIGN_CENTER, 0);
    note_label.align(LV_ALIGN_TOP_LEFT, cfg.padding, content_top + 14);
    note_label.hidden(true);

    // The "Wi-Fi settings" row under the network notice, as on the transfer
    // page; show_note puts it under the notice.
    let (note_wifi_row, _) = settingsrow::add(screen, "wi_fi_settings", false, |_| open_wifi_settings());
    note_wifi_row.width(cfg.screen_width - 2 * cfg.padding);
    note_wifi_row.hidden(true);

    list_container.on(LV_EVENT_SCROLL, |_| {
        window_update();
        maybe_load_more();
    });
    switcher::attach_back_gesture(Some(screen));
    switcher::attach_back_gesture(Some(list_container));
    // The column covers the whole page and is clickable, as every LVGL object
    // is: without its own handlers it swallows both gestures, and with the
    // notice up the swipe back would do nothing at all.
    switcher::attach_back_gesture(Some(column));
    player::sheet_attach_drag(column, true);
    switcher::set_back_guard(Some(screen), list_back_guard);
    switcher::set_back_guard_peek(Some(screen), list_back_has_step);
    player::sheet_attach_drag(screen, true);
    player::sheet_attach_drag(list_container, true);

    W {
        screen,
        list_title,
        pill_row,
        offline_banner,
        offline_label,
        list_container,
        list_body,
        top_block,
        now_header,
        continue_header,
        card_empty,
        list_empty,
        note_label,
        note_wifi_row,
        rows,
        listen,
    }
}

// ---------------------------------------------------------------------------
// the search
// ---------------------------------------------------------------------------

fn refresh_search_clear() {
    if let (Some(f), Some(x)) = (SEARCH_FIELD.get(), SEARCH_CLEAR.get()) {
        x.hidden(f.ta_get_text().is_empty());
    }
}

fn search_clear() {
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
    run(Job { kind: Kind::Search, text: text.chars().take(150).collect(), ..Default::default() });
}

// Tidal's, line for line: search in this player has one shape -- the 62-high
// field, the x on its right edge, the 316-high keyboard below. No type tabs:
// there is one thing only to search for here.
fn build_search_page(cfg: &GuiConfig) -> Obj {
    let screen = Obj::screen();
    screen.add_style(&STYLE_SCREEN, 0);
    settingsrow::title(screen, cfg, "podcast_search_for_a_podcast");
    let top = settingsrow::content_top(cfg);

    let field = Obj::textarea(screen);
    field.ta_one_line(true);
    field.ta_placeholder(&tr("podcast_name_or_address"));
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

    let clear = plain_button(screen, 56);
    clear.align(LV_ALIGN_TOP_RIGHT, -cfg.padding - 4, top + (62 - 56) / 2);
    clear.hidden(true);
    clear.on(LV_EVENT_CLICKED, |_| search_clear());
    let icon = Obj::image(clear);
    icon.src(&ICON_CLEAR);
    icon.add_style(&STYLE_ICON, 0);
    icon.style_image_opa(OPA_70, 0);
    icon.center();
    SEARCH_CLEAR.set(Some(clear));

    SEARCH_KB.set(Some(keyboard::create(screen, cfg.screen_width, 316, field, Accept::Text("ok"), search_accept)));
    switcher::attach_back_gesture(Some(screen));
    screen
}

// ---------------------------------------------------------------------------
// the tabs, and the page state
// ---------------------------------------------------------------------------

// The followed podcasts do NOT go through the worker: they are in memory, and
// queueing them means a veil that flashes and a screen change when the result
// comes back -- at every entry into the section. Not done while a result is
// on its way, though: it would land on top.
fn show_followed_now() -> bool {
    if worker::busy() || ST.with(|s| s.inflight.is_some()) {
        return false;
    }
    let feeds = podcastsubs::list();
    ST.with(|s| {
        s.feeds = feeds;
        s.list_kind = Kind::Followed;
        s.title = tr("podcast_my_podcasts");
    });
    fill_list(0);
    // The section's root: the list stack restarts here.
    ST.with(|s| {
        s.current = Some(Job { kind: Kind::Followed, text: s.title.clone(), ..Default::default() });
        s.history.clear();
    });
    true
}

/// The podcasts on the card, the same way: read from the card here and now.
fn show_card_now() -> bool {
    if worker::busy() || ST.with(|s| s.inflight.is_some()) {
        return false;
    }
    let shows = podcastcard::shows(podcastcard::MAX_SHOWS);
    ST.with(|s| {
        s.shows = shows;
        s.list_kind = Kind::Card;
        s.title = tr("podcast_pill_card");
    });
    fill_list(0);
    ST.with(|s| {
        s.current = Some(Job { kind: Kind::Card, text: s.title.clone(), ..Default::default() });
        s.history.clear();
    });
    true
}

fn run_home_view(kind: Kind) {
    let text = match kind {
        Kind::Followed if show_followed_now() => return,
        Kind::Card if show_card_now() => return,
        Kind::Followed => tr("podcast_my_podcasts"),
        Kind::Card => tr("podcast_pill_card"),
        Kind::Trending => tr("podcast_trending"),
        _ => return,
    };
    run_ex(Job { text, ..Job::new(kind) }, true); // a tab is the root
}

fn network_up() -> bool {
    #[cfg(target_arch = "mips")]
    {
        use sonix_system::net::wifi;
        let s = wifi::status();
        s.state == wifi::State::Connected && !s.ip.is_empty()
    }
    // The simulator runs on a machine with a network and no wlan0.
    #[cfg(not(target_arch = "mips"))]
    true
}

/// Shows the notice (a key) in place of everything else, or takes it away.
fn show_note(key: Option<&str>) {
    let Some(w) = w() else { return };
    let Some(key) = key else {
        w.note_label.hidden(true);
        w.note_wifi_row.hidden(true);
        w.list_container.hidden(false);
        return;
    };
    let wifi_note = key == "enable_wi_fi_first";
    w.note_label.text(&tr(key));
    // The Wi-Fi notice is an instruction, in the normal text colour; the
    // others stay quiet.
    if wifi_note {
        w.note_label.style_text_color(theme().text_primary, 0);
    } else {
        w.note_label.remove_local_prop(lv::prop::TEXT_COLOR, 0);
    }
    w.note_label.hidden(false);
    for o in [w.pill_row, w.list_container, w.list_empty, w.offline_banner, w.card_empty] {
        o.hidden(true);
    }
    // The network notice brings the "Wi-Fi settings" row: it says what is
    // missing AND where it is fixed.
    if wifi_note {
        w.note_wifi_row.hidden(false);
        w.note_label.update_layout();
        w.note_wifi_row.align_to(w.note_label, LV_ALIGN_OUT_BOTTOM_MID, 0, 16);
    } else {
        w.note_wifi_row.hidden(true);
    }
}

// Only the notices and the corner buttons: it starts nothing. Also called on
// the return of a failed job, where starting one would be an endless loop.
fn refresh_notes() -> bool {
    if w().is_none() {
        return false;
    }
    let up = network_up();
    // Without the keys or the network the catalogue is out of reach, but the
    // podcasts on the card are not: the page stays, on those, with a line.
    ST.with(|s| {
        s.note_network_up = up;
        s.offline = !podcast::configured() || !up;
    });
    refresh_corner_buttons();
    // Without a card there is nothing at all: even an episode streamed from
    // the catalogue is written to the card first.
    if !gui::card_available() {
        show_note(Some("sd_card_missing"));
        return false;
    }
    show_note(None);
    refresh_offline();
    true
}

fn refresh_page_state() {
    if !refresh_notes() {
        return;
    }
    if ST.with(|s| s.offline) {
        run_home_view(Kind::Card);
        return;
    }
    backfill_start();
    let current = ST.with(|s| s.current.as_ref().map(|c| c.kind));
    match current {
        // First entry: the followed list, which asks nothing of the network.
        None => run_home_view(Kind::Followed),
        // Re-entering rereads it: a podcast may have been followed or
        // unfollowed from the player's star meanwhile.
        Some(k @ (Kind::Followed | Kind::Card)) => run_home_view(k),
        // A list from the catalogue still on screen: only what has been heard
        // meanwhile changes.
        Some(_) => refresh_listening(),
    }
}

fn page_loaded() {
    let revision = podcaststate::revision();
    ST.with(|s| s.states_seen = revision);
    refresh_page_state();
}

// What has been heard changes under the page while the player sits over it as
// a sheet, and closing the sheet does not load the page again: the states are
// followed once a second instead, while the page is in sight.
fn states_follow() {
    if screen() != Some(lv::screen_active()) || player::sheet_is_open() {
        return;
    }
    let now = podcaststate::revision();
    if ST.with(|s| std::mem::replace(&mut s.states_seen, now)) == now {
        listen_tick();
        return;
    }
    let on_card = ST.with(|s| s.list_kind == Kind::Card && s.current.as_ref().is_some_and(|c| c.kind == Kind::Card));
    if on_card {
        // The same podcasts with new counts keep their rows, pictures and
        // scroll; anything else is drawn again.
        let fresh = podcastcard::shows(podcastcard::MAX_SHOWS);
        let same = ST.with(|s| {
            let same = fresh.len() == s.list_count && fresh.iter().zip(&s.shows).all(|(a, b)| a.folder == b.folder);
            if same {
                s.shows = fresh;
                s.row_index = [-2; ROW_POOL];
            }
            same
        });
        if same {
            window_update();
        } else {
            show_card_now();
        }
    }
    refresh_listening();
}

// The Wi-Fi can come up while the page is open: followed once a second, as
// the radio hub does, or the notice would stay until the section is re-entered.
fn wifi_watch() {
    if screen() != Some(lv::screen_active()) {
        return;
    }
    states_follow();
    if network_up() == ST.with(|s| s.note_network_up) {
        return;
    }
    let was_offline = ST.with(|s| s.offline);
    if !refresh_notes() {
        return;
    }
    let offline = ST.with(|s| s.offline);
    if offline && !was_offline {
        // The network went: the card is what is left.
        run_home_view(Kind::Card);
    } else if !offline && was_offline {
        // Back: the catalogue's tabs work again, and the card stays until
        // another is picked.
        refresh_listening();
        sonix_system::streaming::podcastauto::on_wifi_connect();
    }
}

// ---------------------------------------------------------------------------
// the feed addresses and episode counts of followed podcasts
// ---------------------------------------------------------------------------

fn backfill_start() {
    let go = ST.with(|s| {
        let go = !s.backfill_done && !s.offline;
        s.backfill_done |= go;
        go
    });
    if go {
        worker::backfill_start(podcastsubs::missing_details(podcastsubs::MAX), backfill_finished);
    }
}

// The followed list on screen takes the counts and authors in at the end, all
// at once and in place: the rows keep their covers and the scroll.
fn backfill_finished() {
    if ST.with(|s| s.list_kind != Kind::Followed || s.inflight.is_some()) || worker::busy() {
        return;
    }
    let subs = podcastsubs::list();
    ST.with(|s| {
        for f in s.feeds.iter_mut() {
            if let Some(k) = subs.iter().find(|k| k.id == f.id) {
                f.episode_count = k.episode_count;
                f.author = k.author.clone();
            }
        }
        s.row_index = [-2; ROW_POOL];
    });
    window_update();
}

// ---------------------------------------------------------------------------
// from outside
// ---------------------------------------------------------------------------

/// The section's screen, for the streaming grid. Also where leaving the
/// player returns to after a podcast was opened from there.
pub fn screen() -> Option<Obj> {
    w().map(|w| w.screen)
}

/// The podcast settings page, which holds the podcast sleep timer: what the
/// control centre's sleep button for podcasts opens on a long press.
pub fn settings_screen() -> Option<Obj> {
    settings::screen()
}

/// Back to the section on the followed podcasts: where the OPML import ends.
pub fn open_followed() {
    let Some(s) = screen() else { return };
    switcher::switch_screen_return_to(s);
    if !ST.with(|s| s.offline) {
        run_home_view(Kind::Followed);
    }
}

/// Opens a podcast's page from its id: "show podcast" in the track menu,
/// which read it from the sidecar of the episode playing. False when it cannot
/// be done (section disabled).
pub fn open_feed(id: i64, title: &str) -> bool {
    if id <= 0 || !podcast::configured() {
        return false;
    }
    // Only the id and the name are known: the page asks for the rest.
    let title = if title.is_empty() { tr("podcasts") } else { title.to_string() };
    podcastcard::open_feed(&Feed { id, title, ..Default::default() });
    true
}

pub fn init(cfg: &GuiConfig) {
    if w().is_some() {
        return;
    }
    CFG.with(|c| *c = Some(cfg.clone()));
    ST.with(|s| s.listen.resize_with(LISTEN_ROWS, Listen::default));
    let page = build_page(cfg);
    WIDGETS.set(Some(page));
    refresh_pills();
    theme::register_refresh(refresh_pills);

    // Counted from the edge leftwards: the gear against it, the magnifier
    // beside it.
    SETTINGS_BTN.set(Some(corner_button(page.screen, cfg, 0, &ICON_MUSIC_SETTINGS, || {
        if let Some(s) = settings::screen() {
            switcher::switch_screen(s);
        }
    })));
    SEARCH_BTN.set(Some(corner_button(page.screen, cfg, 1, &ICON_SEARCH, || {
        if let Some(s) = SEARCH_SCREEN.get() {
            switcher::switch_screen(s);
        }
    })));

    let funnel = corner_button(page.screen, cfg, 2, filterbar::icon_funnel(), || {
        if let Some(fb) = FILTER.get() {
            filterbar::toggle(fb);
        }
    });
    FILTER_BTN.set(Some(funnel));
    FILTER.set(Some(filterbar::create(page.screen, cfg, Some(funnel), 0, filter_changed, filter_layout)));
    page.screen.on(LV_EVENT_SCREEN_UNLOADED, |_| {
        if let Some(fb) = FILTER.get() {
            filterbar::hide_keyboard(fb);
        }
    });
    refresh_corner_buttons();

    SEARCH_SCREEN.set(Some(build_search_page(cfg)));
    settings::build(cfg);
    podcastcard::init(cfg);
    podcastopml::init(cfg);
    download::build(cfg);
    build_busy_layer();
    podcastcache::set_slow_start_cb(None);

    device_state::add_prepare_cb(worker::prepare_track);
    worker::fetch_start_thread();

    Timer::new(1000, |_| worker::queue_watch());
    pagetimer::bind(Timer::new(1000, |_| wifi_watch()), page.screen, None);
    let drop = Timer::new(ART_DROP_DELAY_MS, |t| {
        t.pause();
        art_drop_pictures();
    });
    drop.pause();
    ART_DROP_TIMER.set(Some(drop));
    let art = Timer::new(120, art_poll);
    art.pause();
    ART_TIMER.set(Some(art));

    let root = sonix_system::device::sd_root();
    qobuzart::set_root(root.as_deref());
    podcastcache::set_root(root.as_deref().unwrap_or(""));
    podcastsubs::set_root(root.as_deref().unwrap_or(""));

    // Notices only: the first list is asked for when the page really opens,
    // not at startup -- the card may not have been read yet, nor the Wi-Fi up.
    refresh_notes();
    page.screen.on(LV_EVENT_SCREEN_LOADED, |_| page_loaded());
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::testutil::{with_lvgl, H, W as WIDTH};

    #[test]
    fn kinds_and_jobs() {
        assert!(Kind::Search.is_list() && Kind::Card.is_list() && !Kind::Feed.is_list() && !Kind::Play.is_list());
        assert!(Kind::Resume.plays() && !Kind::Trending.plays());
        assert!(Kind::Followed.has_row_menu() && !Kind::Card.has_row_menu());
        assert!(Kind::Card.is_home() && !Kind::Search.is_home());
        let a = Job { kind: Kind::Search, text: "x".into(), ..Default::default() };
        assert!(a.same_list(&Job { want: 120, more: true, ..a.clone() }));
        assert!(!a.same_list(&Job { text: "y".into(), ..a.clone() }));
        assert_eq!(worker::job_want(&Job::new(Kind::Trending)), LIMIT);
        assert_eq!(worker::job_want(&Job { want: 10_000, ..Job::new(Kind::Search) }), FEEDS_MAX);
        assert_eq!(worker::job_want(&Job { want: 10_000, ..Job::new(Kind::Play) }), FEED_MAX);
    }

    #[test]
    fn texts_and_paging() {
        assert_eq!(format_duration(0), "");
        assert_eq!(format_duration(10), "1 min");
        assert_eq!(format_duration(43 * 60), "43 min");
        assert_eq!(format_duration(72 * 60), "1 h 12 min");
        assert!(page_may_have_more(Kind::Trending, LIMIT, LIMIT, LIMIT - 2));
        assert!(!page_may_have_more(Kind::Trending, LIMIT - 1, LIMIT, LIMIT - 1));
        assert!(!page_may_have_more(Kind::Followed, 99, 99, 99));
        assert!(!page_may_have_more(Kind::Search, FEEDS_MAX, FEEDS_MAX, FEEDS_MAX));
        let f = Feed { author: "A".into(), ..Default::default() };
        assert_eq!(feed_detail(&f, 0), "A");
        assert!(!feed_detail(&Feed::default(), 2).is_empty());
        assert_eq!(listen_detail("Show", 10.0, 5.0), "Show");
        assert!(listen_detail("Show", 0.0, 600.0).starts_with("Show \u{b7} "));
        assert_eq!(worker::path_stem("/c/12.mp3"), "/c/12.");
        assert!((worker::bytes_needed(1000, 50.0, 100.0) - (510.0 + 65536.0)).abs() < 1e-6);
    }

    #[test]
    fn smoke() {
        with_lvgl(|| {
            let cfg = GuiConfig { screen_width: WIDTH, screen_height: H, padding: 12, top_bar_height: 48, sd_root_path: "/tmp".into() };
            screens::create_all();
            crate::shell::confirm::init(&cfg);
            crate::shell::popover::init();
            init(&cfg);
            let s = screen().expect("built");
            s.send_event(LV_EVENT_SCREEN_LOADED, std::ptr::null_mut());
            assert!(settings_screen().is_some());
            // A list drawn from canned results, with no cover address: no network.
            ST.with(|s| {
                s.list_kind = Kind::Search;
                s.feeds = vec![Feed { id: 1, title: "x".into(), ..Default::default() }; 30];
                s.title = "q".into();
            });
            fill_list(0);
            assert_eq!(ST.with(|s| s.list_count), 30);
            art_drop_pictures();
            art_forget_rows();
        });
    }
}
