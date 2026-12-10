//! The playlists page (playlistpage.c): the card's playlists, or, picking,
//! where a track or a set of tracks goes (an account's playlists for a
//! streamed track), the naming dialog, and the import of foreign .m3u files.
//! Rows are rebuilt on every visit: a card holds a handful of playlists.

use crate::library::medialist;
use crate::lv::{self, font, sys::*, Event, Obj, Ui, UiRef, SIZE_CONTENT};
use crate::lv::{OPA_30, OPA_COVER, OPA_TRANSP};
use crate::nowplaying::player;
use crate::screens;
use crate::shell::gui::{self, GuiConfig};
use crate::shell::icons::*;
use crate::shell::filterbar::{self, FilterBar};
use crate::shell::keyboard::{self, Accept, Keyboard};
use crate::shell::popover::{self, Item};
use sonix_system::library::textmatch::{self, Query};
use crate::shell::theme::{self, STYLE_CARD, STYLE_CARD_PRESSED, STYLE_ICON, STYLE_SCREEN, STYLE_TEXT, STYLE_TEXT_DIM};
use crate::shell::{confirm, settingsrow, switcher, toast};
use sonix_system::core::lang::{tr, trf};
use sonix_system::core::thread;
use sonix_system::library::library::{self, Filter, List};
use sonix_system::library::playlists::{self, Candidate, ImportResult, Location};
use sonix_system::streaming::{qobuzcache, qobuzsync, tidalcache, tidalsync};
use sonix_system::sync;
use std::sync::Mutex;

const ROW_HEIGHT: i32 = 88;
const ROW_GAP: i32 = 8;
const ROW_RADIUS: i32 = 12;
const PLAYLIST_NAME_MAX: usize = 200;
const FAV_CHUNK: usize = 64;
const IMPORT_MAX_CANDIDATES: usize = 24;
/// The mark on a row that would replace a playlist: amber on either card.
const IMPORT_ALERT_COLOUR: u32 = 0xE0A030;
const IMPORT_OVERWRITE_NAMED: usize = 6;

#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub enum Scope {
    Music,
    Podcast,
}

static SCOPE: UiRef<Scope> = UiRef::new(Scope::Music);
static CFG: UiRef<Option<GuiConfig>> = UiRef::new(None);
static LIST: Ui<Option<Obj>> = Ui::new(None);
static EMPTY: Ui<Option<Obj>> = Ui::new(None);
static TITLE: Ui<Option<Obj>> = Ui::new(None);
static IMPORT_BTN: Ui<Option<Obj>> = Ui::new(None);

/// Picking: what waits for a playlist. A streamed track's service id decides
/// which playlists are listed and where it is written: a local playlist of
/// cache paths would be dead within an afternoon.
#[derive(Default)]
struct Pending {
    picking: bool,
    track: String,
    qobuz_id: i64,
    tidal_id: i64,
    /// A set at once, from the library lists' selection: local files.
    many: Vec<String>,
    /// Podcast episode add mode.
    podcast: Option<sonix_system::streaming::podcast::Episode>,
    podcast_feed_title: String,
    podcast_feed_url: String,
    podcast_feed_image: String,
    podcast_local_path: String,
}
static PENDING: UiRef<Pending> =
    UiRef::new(Pending { picking: false, track: String::new(), qobuz_id: 0, tidal_id: 0, many: Vec::new(), podcast: None, podcast_feed_title: String::new(), podcast_feed_url: String::new(), podcast_feed_image: String::new(), podcast_local_path: String::new() });

fn pending<R>(f: impl FnOnce(&mut Pending) -> R) -> R {
    PENDING.with(f)
}

pub fn screen() -> Option<Obj> {
    screens::PLAYLISTPAGE.get()
}

// ---------------------------------------------------------------------------
// Sets of tracks: every track costs a read of its tags, seconds for a few
// albums, so a thread does it, one set at a time, under a card saying so.
// ---------------------------------------------------------------------------

static BATCH_LOCK: Mutex<()> = Mutex::new(());

fn spawn_batch(name: &'static str, work: impl FnOnce() + Send + 'static) -> bool {
    std::thread::Builder::new().name(name.into()).spawn(work).is_ok()
}

fn batch_done(added: usize, count: usize) {
    toast::busy_end();
    if added == count {
        toast::success("playlist_tracks_added");
    } else if added > 0 {
        toast::error("playlist_some_tracks_not_added");
    } else {
        gui::notify_popup("playlist_cannot_add_the_tracks");
    }
}

/// Adds `paths` to the playlist `name`, made if needed, on a thread.
pub fn add_tracks_to(name: &str, paths: Vec<String>) -> bool {
    if name.is_empty() || paths.is_empty() {
        return false;
    }
    if !playlists::exists(name) && !playlists::create(name) {
        return false;
    }
    batch_start(name.to_owned(), paths)
}

fn batch_start(name: String, paths: Vec<String>) -> bool {
    toast::busy("playlist_adding_tracks");
    let count = paths.len();
    let started = spawn_batch("playlistadd", move || {
        thread::be_low_priority(Some("playlistadd"));
        let added = {
            let _g = BATCH_LOCK.lock().unwrap_or_else(|e| e.into_inner());
            paths.iter().filter(|p| playlists::add_track(&name, p)).count()
        };
        gui::post(move || batch_done(added, count));
    });
    if !started {
        batch_done(0, count);
    }
    started
}

/// Stars a set the same way: a thread, chunks of one transaction each.
pub fn add_favourites(paths: &[String]) {
    if paths.is_empty() {
        return;
    }
    let paths = paths.to_vec();
    let count = paths.len();
    toast::busy("favourites_adding_tracks");
    let done = move |starred: usize| {
        toast::busy_end();
        if starred == count {
            toast::success("favourites_tracks_added");
        } else if starred > 0 {
            toast::error("favourites_some_tracks_not_added");
        } else {
            gui::notify_popup("favourites_cannot_add_the_tracks");
        }
    };
    let started = spawn_batch("favouritesadd", move || {
        thread::be_low_priority(Some("favouritesadd"));
        let starred = {
            let _g = BATCH_LOCK.lock().unwrap_or_else(|e| e.into_inner());
            paths
                .chunks(FAV_CHUNK)
                .map(|chunk| {
                    let rows: Vec<(String, String, String)> = chunk
                        .iter()
                        .map(|p| {
                            let (t, a) = playlists::track_names(p);
                            (p.clone(), t, a)
                        })
                        .collect();
                    library::fav_add_many(&rows)
                })
                .sum()
        };
        gui::post(move || done(starred));
    });
    if !started {
        done(0);
    }
}

// ---------------------------------------------------------------------------
// Rows
// ---------------------------------------------------------------------------

/// The playlist a list of tracks opens on; an empty one says so instead.
fn open_playlist(name: &str) {
    if playlists::count_tracks(name) <= 0 {
        gui::notify_popup("playlist_empty_playlist");
        return;
    }
    if SCOPE.with(|s| *s) == Scope::Podcast {
        crate::streaming::podcastplaylist::open(name);
        return;
    }
    medialist::open(name, List::Playlist, Filter::None, Some(name));
}

fn dragging() -> bool {
    player::sheet_drag_active() || switcher::back_drag_active()
}

fn row_clicked(name: &str) {
    if dragging() {
        return; // a swipe across the list
    }
    let (picking, many, track, pod) = pending(|p| {
        (p.picking, std::mem::take(&mut p.many), p.track.clone(), p.podcast.take().map(|ep| (ep, p.podcast_feed_title.clone(), p.podcast_feed_url.clone(), p.podcast_feed_image.clone(), p.podcast_local_path.clone())))
    });
    if !picking {
        open_playlist(name);
        return;
    }
    if let Some((ep, feed_title, feed_url, feed_image, local_path)) = pod {
        let local = if local_path.is_empty() { None } else { Some(local_path.as_str()) };
        if playlists::add_podcast_episode(name, &ep, &feed_title, &feed_url, &feed_image, local) {
            toast::success("playlist_track_added");
            switcher::back();
        } else {
            gui::notify_popup("playlist_cannot_add_the_track");
        }
        return;
    }
    if !many.is_empty() {
        batch_start(name.to_owned(), many);
        switcher::back();
        return;
    }
    if playlists::add_track(name, &track) {
        toast::success("playlist_track_added");
        switcher::back(); // straight back to where the track was tapped
    } else {
        gui::notify_popup("playlist_cannot_add_the_track");
    }
}

/// The playlist the ellipsis menu acts on, and the one being renamed.
static MENU_NAME: UiRef<String> = UiRef::new(String::new());
static RENAMING: UiRef<String> = UiRef::new(String::new());

fn menu_name() -> String {
    MENU_NAME.with(|m| m.clone())
}

fn menu_shown(e: Event, name: String) {
    e.stop_bubbling();
    if dragging() {
        return;
    }
    MENU_NAME.with(|m| *m = name);
    let items = [
        // The same dialog that names a new one, the current name in it.
        Item::new("rename", || {
            let n = menu_name();
            if !n.is_empty() {
                RENAMING.with(|r| *r = n.clone());
                name_layer_show(&n);
            }
        }),
        // A playlist is built by hand: deleting asks first.
        Item::new("delete", || {
            let n = menu_name();
            if n.is_empty() {
                return;
            }
            let message = trf("playlist_will_be_removed_its_backup_stays", &[&n]);
            confirm::show(
                Some("delete_the_playlist"),
                Some(&message),
                Some("delete"),
                Some(Box::new(|| {
                    let n = menu_name();
                    if !n.is_empty() {
                        if playlists::delete(&n) {
                            rebuild_rows();
                        } else {
                            gui::notify_popup("playlist_cannot_delete_the_playlist");
                        }
                    }
                    MENU_NAME.with(|m| m.clear());
                })),
            );
        }),
        // A .m3u in the Playlist folder, which Import reads back.
        Item::new("playlist_backup", || {
            let n = menu_name();
            if n.is_empty() {
                return;
            }
            if playlists::backup(&n).is_some() {
                toast::success("playlist_backed_up");
            } else {
                gui::notify_popup("playlist_cannot_write_the_backup");
            }
            MENU_NAME.with(|m| m.clear());
        }),
    ];
    popover::show(e.current_target(), &items);
}

/// What a row does: a playlist of the card, or one of an account. An account
/// playlist carries its own id (an index could slide as the mirror refreshes)
/// and no menu: it cannot be deleted from here.
enum RowKind {
    Local,
    Qobuz(i64),
    Tidal(String),
    /// A playlist of the media-sync proxy, by its place in [`SYNCED`].
    Synced(usize, bool),
}

// ---------------------------------------------------------------------------
// The media-sync proxy's playlists: read-only, from the card, smart ones
// evaluated again on the player. Played as a list of paths.
// ---------------------------------------------------------------------------

static SYNCED: UiRef<Vec<sync::playlists::Resolved>> = UiRef::new(Vec::new());

/// The list's paths and row names: every part of a book or a multi-part item
/// (a book in a playlist plays through), "Title (2/5)" for its parts.
pub fn synced_rows(p: &sync::playlists::Resolved) -> (Vec<String>, Vec<String>) {
    let mut paths = Vec::new();
    let mut names = Vec::new();
    for e in &p.entries {
        let n = e.files.len();
        for (i, f) in e.files.iter().enumerate() {
            paths.push(f.clone());
            names.push(if n > 1 { format!("{} ({}/{n})", e.title, i + 1) } else { e.title.clone() });
        }
    }
    (paths, names)
}

fn open_synced(index: usize) {
    let Some(p) = SYNCED.with(|s| s.get(index).cloned()) else { return };
    let (paths, names) = synced_rows(&p);
    if paths.is_empty() {
        gui::notify_popup("sync_playlist_nothing_here");
        return;
    }
    medialist::open_paths(&p.name, &paths, Some(&names), None, None);
}

fn synced_subtitle(p: &sync::playlists::Resolved) -> String {
    let n = p.entries.len() as i64;
    let count = trf(if n == 1 { "sync_playlist_item" } else { "sync_playlist_items" }, &[&n]);
    if p.smart {
        format!("{} · {count}", tr("sync_playlist_smart"))
    } else {
        count
    }
}

fn add_section_heading(list: Obj, key: &str) {
    let l = Obj::label(list);
    l.text(&tr(key));
    l.add_style(&STYLE_TEXT_DIM, 0);
    l.style_text_font(font::ui16(), 0);
    l.style_pad_top(10, 0);
    l.style_pad_left(4, 0);
}

fn add_row(list: Obj, name: &str, subtitle: &str, kind: RowKind) {
    let row = Obj::button(list);
    row.size(lv::pct(100), ROW_HEIGHT);
    row.add_style(&STYLE_CARD, 0);
    row.add_style(&STYLE_CARD_PRESSED, LV_STATE_PRESSED);
    row.style_radius(ROW_RADIUS, 0);
    row.style_border_width(0, 0);
    row.style_shadow_width(0, 0);
    row.style_pad_hor(16, 0);
    row.style_pad_ver(10, 0);
    row.style_pad_column(14, 0);
    row.flex_flow(LV_FLEX_FLOW_ROW);
    row.flex_align(LV_FLEX_ALIGN_START, LV_FLEX_ALIGN_CENTER, LV_FLEX_ALIGN_CENTER);
    row.event_bubble(true); // the player sheet drags from here too
    let local = matches!(kind, RowKind::Local);
    let smart = matches!(kind, RowKind::Synced(_, true));
    match kind {
        RowKind::Synced(i, _) => row.on(LV_EVENT_CLICKED, move |_| {
            if !dragging() {
                open_synced(i);
            }
        }),
        RowKind::Local => {
            let n = name.to_owned();
            row.on(LV_EVENT_CLICKED, move |_| row_clicked(&n));
        }
        RowKind::Qobuz(id) => row.on(LV_EVENT_CLICKED, move |_| {
            let track = pending(|p| p.qobuz_id);
            if !dragging() && id > 0 && track > 0 {
                qobuzsync::SYNC.playlist_add(id, track, Some(sync_done()));
            }
        }),
        RowKind::Tidal(id) => row.on(LV_EVENT_CLICKED, move |_| {
            let track = pending(|p| p.tidal_id);
            if !dragging() && !id.is_empty() && track > 0 {
                tidalsync::SYNC.playlist_add(id.clone(), track, Some(sync_done()));
            }
        }),
    }

    let icon = Obj::image(row);
    icon.src(&*ICON_LIST_MUSIC);
    icon.add_style(&STYLE_ICON, 0);
    icon.style_image_recolor_opa(OPA_COVER, 0);
    if smart {
        icon.style_image_recolor(theme::theme().accent, 0); // the smart ones stand out
    }

    let texts = Obj::new_obj(row);
    texts.flex_grow(1);
    texts.height(lv::pct(100));
    texts.style_bg_opa(OPA_TRANSP, 0);
    texts.style_border_width(0, 0);
    texts.style_pad_all(0, 0);
    texts.scrollable(false);
    texts.event_bubble(true);
    texts.flex_flow(LV_FLEX_FLOW_COLUMN);
    texts.flex_align(LV_FLEX_ALIGN_CENTER, LV_FLEX_ALIGN_START, LV_FLEX_ALIGN_START);

    let nl = Obj::label(texts);
    nl.text(name);
    nl.long_mode(LV_LABEL_LONG_MODE_DOTS);
    nl.width(lv::pct(100));
    nl.height(font::ui24().line_height()); // one line, then dots
    nl.add_style(&STYLE_TEXT, 0);
    nl.style_text_font(font::ui24(), 0);
    if !subtitle.is_empty() {
        let s = Obj::label(texts);
        s.text(subtitle);
        s.add_style(&STYLE_TEXT_DIM, 0);
        s.style_text_font(font::ui16(), 0);
    }
    if !local {
        return;
    }

    // The ellipsis on the right edge, as on every track row.
    let mb = Obj::button(row);
    mb.size(44, 44);
    mb.style_bg_opa(OPA_TRANSP, 0);
    mb.style_border_width(0, 0);
    mb.style_shadow_width(0, 0);
    mb.style_pad_all(0, 0);
    let n = name.to_owned();
    mb.on(LV_EVENT_CLICKED, move |e| menu_shown(e, n.clone()));
    let dots = Obj::image(mb);
    dots.src(&*ICON_ELLIPSIS_VERTICAL);
    dots.add_style(&STYLE_ICON, 0);
    dots.style_image_recolor_opa(OPA_COVER, 0);
    dots.center();
}

fn tracks_subtitle(n: i64) -> String {
    trf(if n == 1 { "playlist_track_2" } else { "playlist_tracks" }, &[&n])
}

/// A service write's outcome, on the GUI thread. The fallback names the
/// service actually written to.
fn sync_done() -> qobuzsync::Done {
    let tidal = pending(|p| p.tidal_id > 0);
    Box::new(move |ok, err| {
        let msg = if ok {
            String::new()
        } else {
            err.filter(|e| !e.is_empty()).unwrap_or_else(|| tr(if tidal { "tidal_change_refused" } else { "qobuz_change_refused" }))
        };
        gui::post(move || {
            if !msg.is_empty() {
                gui::popup_show(&msg);
                return;
            }
            toast::success("playlist_track_added");
            switcher::back();
        });
    })
}

/// The account mirror arrived: redraw if it is still what is shown.
fn qobuz_playlists_changed() {
    gui::post(|| {
        if pending(|p| p.picking && p.qobuz_id > 0) {
            rebuild_rows();
        }
    });
}

fn tidal_playlists_changed() {
    gui::post(|| {
        if pending(|p| p.picking && p.tidal_id > 0) {
            rebuild_rows();
        }
    });
}

/// The revision the rows were counted at: a track taken out from inside a
/// playlist changes a number here, and the chevron back does not reopen.
static ROWS_REVISION: Ui<u32> = Ui::new(0);

fn rebuild_rows() {
    ROWS_REVISION.set(library::revision(List::Playlist));
    let list = LIST.obj();
    list.clean();

    // "New playlist" first in both modes: the only way to the first one.
    let nr = Obj::button(list);
    nr.size(lv::pct(100), ROW_HEIGHT);
    nr.add_style(&STYLE_CARD, 0);
    nr.add_style(&STYLE_CARD_PRESSED, LV_STATE_PRESSED);
    nr.style_radius(ROW_RADIUS, 0);
    nr.style_border_width(0, 0);
    nr.style_shadow_width(0, 0);
    nr.style_pad_hor(16, 0);
    nr.style_pad_column(14, 0);
    nr.flex_flow(LV_FLEX_FLOW_ROW);
    nr.flex_align(LV_FLEX_ALIGN_START, LV_FLEX_ALIGN_CENTER, LV_FLEX_ALIGN_CENTER);
    nr.event_bubble(true);
    nr.on(LV_EVENT_CLICKED, |_| {
        if !dragging() {
            RENAMING.with(|r| r.clear());
            name_layer_show("");
        }
    });
    let accent = theme::theme().accent;
    let ni = Obj::image(nr);
    ni.src(&*ICON_PLUS);
    ni.add_style(&STYLE_ICON, 0);
    ni.style_image_recolor(accent, 0);
    ni.style_image_recolor_opa(OPA_COVER, 0);
    let nl = Obj::label(nr);
    nl.text(&tr("playlist_new_playlist"));
    nl.add_style(&STYLE_TEXT, 0);
    nl.style_text_font(font::ui24(), 0);
    nl.style_text_color(accent, 0);

    let (picking, q, t) = pending(|p| (p.picking, p.qobuz_id, p.tidal_id));
    let scope = SCOPE.with(|s| *s);
    // The filter narrows the playlists by name; "New playlist" always stays.
    let query = Query::new(&QUERY.with(|q| q.clone()));
    let mut count = 0;
    if picking && scope == Scope::Podcast {
        let all = playlists::names_by_kind(sonix_system::library::library::playlists::Kind::Podcast);
        for k in textmatch::filter_staged(&all, &query, |n| n.as_str()).0 {
            let name = &all[k];
            add_row(list, name, &tracks_subtitle(playlists::count_tracks(name)), RowKind::Local);
            count += 1;
        }
    } else if picking && q > 0 {
        let all = qobuzsync::SYNC.playlists();
        for k in textmatch::filter_staged(&all, &query, |p| p.name.as_str()).0 {
            let p = &all[k];
            add_row(list, &p.name, &tracks_subtitle(p.track_count as i64), RowKind::Qobuz(p.id));
            count += 1;
        }
        // Not here yet: asked for, and this runs again when it is.
        if !qobuzsync::SYNC.playlists_known() {
            qobuzsync::SYNC.playlists_refresh(Some(qobuz_playlists_changed));
        }
    } else if picking && t > 0 {
        let all = tidalsync::SYNC.playlists();
        for k in textmatch::filter_staged(&all, &query, |p| p.name.as_str()).0 {
            let p = &all[k];
            add_row(list, &p.name, &tracks_subtitle(p.track_count as i64), RowKind::Tidal(p.id.clone()));
            count += 1;
        }
        if !tidalsync::SYNC.playlists_known() {
            tidalsync::SYNC.playlists_refresh(Some(tidal_playlists_changed));
        }
    } else {
        let all = match scope {
            Scope::Music => playlists::names_by_kind(sonix_system::library::library::playlists::Kind::Music),
            Scope::Podcast => playlists::names_by_kind(sonix_system::library::library::playlists::Kind::Podcast),
        };
        for k in textmatch::filter_staged(&all, &query, |n| n.as_str()).0 {
            let name = &all[k];
            add_row(list, name, &tracks_subtitle(playlists::count_tracks(name)), RowKind::Local);
            count += 1;
        }
    }
    // The proxy's playlists below the card's own; not offered while picking:
    // they are the server's to change.
    let synced = if picking || scope == Scope::Podcast { Vec::new() } else { sync::offline_playlists() };
    let shown = textmatch::filter_staged(&synced, &query, |p| p.name.as_str()).0;
    if !shown.is_empty() {
        add_section_heading(list, "sync_playlists_section");
        for k in shown {
            let p = &synced[k];
            add_row(list, &p.name, &synced_subtitle(p), RowKind::Synced(k, p.smart));
            count += 1;
        }
    }
    SYNCED.with(|s| *s = synced);
    let empty = EMPTY.obj();
    empty.text(&tr(if query.is_empty() { "playlist_empty_note" } else { "no_results" }));
    empty.hidden(count > 0);
}

// ---------------------------------------------------------------------------
// The filter
// ---------------------------------------------------------------------------

static QUERY: UiRef<String> = UiRef::new(String::new());
static FILTER: Ui<Option<FilterBar>> = Ui::new(None);

fn filter_changed(_: usize, query: &str) {
    QUERY.with(|q| *q = query.to_owned());
    rebuild_rows();
}

fn filter_layout(_: usize) {
    let (Some(fb), Some(cfg)) = (FILTER.get(), CFG.with(|c| c.clone())) else { return };
    let (y, h) = filterbar::list_area(fb, settingsrow::content_top(&cfg), cfg.screen_height);
    let list = LIST.obj();
    list.y(y);
    list.height(h);
}

// ---------------------------------------------------------------------------
// Import: a foreign playlist read once, every entry resolved, written back
// in the player's own form. On a worker: the resolving is the card walk the
// page refuses to do while the user waits.
// ---------------------------------------------------------------------------

static IMPORT_LAYER: Ui<Option<Obj>> = Ui::new(None);
static IMPORT_HEADING: Ui<Option<Obj>> = Ui::new(None);
static IMPORT_BODY: Ui<Option<Obj>> = Ui::new(None);
static IMPORT_ACTION: Ui<Option<Obj>> = Ui::new(None);
static IMPORT_ACTION_LABEL: Ui<Option<Obj>> = Ui::new(None);

struct Import {
    candidates: Vec<Candidate>,
    selected: Vec<bool>,
    ticks: Vec<Option<Obj>>,
    running: bool,
    /// Bumped when the dialog goes: an old worker's report has nowhere to go.
    generation: u32,
}
static IMPORT: UiRef<Import> =
    UiRef::new(Import { candidates: Vec::new(), selected: Vec::new(), ticks: Vec::new(), running: false, generation: 0 });

fn import<R>(f: impl FnOnce(&mut Import) -> R) -> R {
    IMPORT.with(f)
}

/// The heading takes the title's place and size; a translation too long for
/// 32 px steps down rather than being cut.
fn import_heading_set(key: &str) {
    let h = IMPORT_HEADING.obj();
    let text = tr(key);
    let width = h.get_style_width(LV_PART_MAIN);
    h.text(&text);
    let steps = [font::ui32(), font::ui28(), font::ui26(), font::ui24()];
    for (i, f) in steps.iter().enumerate() {
        let mut size = lv_point_t { x: 0, y: 0 };
        lv::with_cstr(&text, |t| unsafe { lv_text_get_size(&mut size, t, f.0, 0, 0, 100_000, LV_TEXT_FLAG_NONE) });
        if size.x <= width || i + 1 == steps.len() {
            h.style_text_font(*f, 0);
            h.height(f.line_height());
            break;
        }
    }
}

fn report_line(parent: Obj, text: &str, f: lv::Font, dim: bool) -> Obj {
    let l = Obj::label(parent);
    l.text(text);
    l.long_mode(LV_LABEL_LONG_MODE_WRAP);
    l.width(lv::pct(100));
    l.add_style(if dim { &STYLE_TEXT_DIM } else { &STYLE_TEXT }, 0);
    l.style_text_font(f, 0);
    l
}

/// One card per playlist: its name, what became of its entries, and the
/// names of the ones not found.
fn report_add(body: Obj, name: &str, got: Option<&ImportResult>) {
    let card = Obj::new_obj(body);
    card.size(lv::pct(100), SIZE_CONTENT);
    card.add_style(&STYLE_CARD, 0);
    card.style_radius(ROW_RADIUS, 0);
    card.style_border_width(0, 0);
    card.style_shadow_width(0, 0);
    card.style_pad_hor(16, 0);
    card.style_pad_ver(14, 0);
    card.style_pad_row(6, 0);
    card.flex_flow(LV_FLEX_FLOW_COLUMN);
    card.scrollable(false);
    card.clickable(false);
    let Some(got) = got else {
        report_line(card, name, font::ui28(), false);
        report_line(card, &tr("playlist_import_nothing_usable"), font::ui22(), true);
        return;
    };
    report_line(card, &got.name, font::ui28(), false);
    report_line(card, &trf("playlist_found_d_missing_d", &[&got.found, &got.missing]), font::ui24(), false);
    if got.by_name > 0 {
        report_line(card, &trf("playlist_d_found_again_by_file_name", &[&got.by_name]), font::ui22(), true);
    }
    if got.missing > 0 {
        report_line(card, &tr("playlist_not_found_2"), font::ui22(), true);
        for m in &got.missing_names {
            report_line(card, m, font::ui20(), true).style_pad_left(14, 0);
        }
        if got.missing > got.missing_names.len() {
            let more = trf("playlist_not_listed_d", &[&(got.missing - got.missing_names.len())]);
            report_line(card, &more, font::ui20(), true).style_pad_left(14, 0);
        }
    }
}

fn import_body_clear() -> Obj {
    let body = IMPORT_BODY.obj();
    body.clean();
    import(|i| i.ticks.iter_mut().for_each(|t| *t = None));
    body
}

fn import_finished(generation: u32, results: Vec<(String, Option<ImportResult>)>) {
    let current = import(|i| {
        i.running = false;
        i.generation == generation
    });
    if current && IMPORT_LAYER.get().is_some_and(|l| !l.is_hidden()) {
        let body = import_body_clear();
        for (name, got) in &results {
            report_add(body, name, got.as_ref());
        }
        body.scroll_to_y(0, false);
        import_heading_set("playlist_import_finished");
        IMPORT_ACTION_LABEL.obj().text(&tr("ok"));
        IMPORT_ACTION.obj().hidden(false);
    }
    if results.iter().any(|(_, g)| g.is_some()) {
        rebuild_rows(); // playlists it did not have a moment ago
    }
}

fn tick_paint(index: usize) {
    let (tick, on) = import(|i| (i.ticks.get(index).copied().flatten(), i.selected.get(index).copied().unwrap_or(false)));
    let Some(tick) = tick.filter(|t| gui::obj_alive(t.raw())) else { return };
    let t = theme::theme();
    tick.style_image_recolor(if on { t.accent } else { t.text_secondary }, 0);
    tick.style_image_opa(if on { OPA_COVER } else { OPA_30 }, 0);
}

/// False when nothing was started: nothing ticked, or no thread.
fn import_start() -> bool {
    let (jobs, generation): (Vec<(String, String)>, u32) = import(|i| {
        (
            i.candidates.iter().zip(&i.selected).filter(|(_, s)| **s).map(|(c, _)| (c.path.clone(), c.name.clone())).collect(),
            i.generation,
        )
    });
    if jobs.is_empty() {
        gui::notify_popup("playlist_choose_at_least_one_playlist");
        return false;
    }
    let spawned = std::thread::Builder::new().name("plimport".into()).spawn(move || {
        thread::be_background(Some("plimport"));
        // Always replacing: a file under a taken name is that playlist's new
        // version, also when an earlier file of this import just took it.
        let results: Vec<(String, Option<ImportResult>)> =
            jobs.into_iter().map(|(path, name)| (name, playlists::import(&path, true))).collect();
        gui::post(move || import_finished(generation, results));
    });
    if spawned.is_err() {
        gui::notify_popup("playlist_cannot_import_the_playlists");
        return false;
    }
    import(|i| i.running = true);
    // The waiting state: the rows go, the worker has its copy of the choice.
    let body = import_body_clear();
    let l = report_line(body, &tr("playlist_importing_please_wait"), font::ui24(), true);
    l.long_mode(LV_LABEL_LONG_MODE_WRAP);
    IMPORT_ACTION.obj().hidden(true);
    true
}

/// Ticked playlists whose names are taken are named before anything is
/// replaced. True when the question is asked.
fn import_confirm_overwrite() -> bool {
    let taken: Vec<String> =
        import(|i| i.candidates.iter().zip(&i.selected).filter(|(c, s)| **s && c.exists).map(|(c, _)| c.name.clone()).collect());
    if taken.is_empty() {
        return false;
    }
    let mut names = String::new();
    for n in taken.iter().take(IMPORT_OVERWRITE_NAMED) {
        names.push('\n');
        names.extend(n.chars().take(60));
    }
    if taken.len() > IMPORT_OVERWRITE_NAMED {
        names.push_str("\n...");
    }
    let message = tr("playlist_overwrite_note") + &names;
    confirm::show(
        Some("playlist_overwrite_title"),
        Some(&message),
        Some("playlist_overwrite"),
        Some(Box::new(|| {
            let ok = import(|i| !i.running && !i.candidates.is_empty()) && IMPORT_LAYER.get().is_some_and(|l| !l.is_hidden());
            if ok && import_start() {
                import(|i| i.candidates.clear());
            }
        })),
    );
    true
}

/// The same button starts the import while there are rows, and closes the
/// report after.
fn import_action() {
    if dragging() || import(|i| i.running) {
        return;
    }
    if import(|i| !i.candidates.is_empty()) {
        if !import_confirm_overwrite() && import_start() {
            import(|i| i.candidates.clear()); // the next press closes
        }
        return;
    }
    import_layer_hide();
}

fn import_layer_hide() {
    if let Some(l) = IMPORT_LAYER.get() {
        l.hidden(true);
    }
    if let Some(s) = screen() {
        switcher::back_btn_hide_on_screen(s, false);
    }
    import(|i| {
        i.generation = i.generation.wrapping_add(1);
        i.candidates.clear();
        i.ticks.clear();
    });
}

fn location_tag(l: Location) -> &'static str {
    match l {
        Location::SdRoot => "playlist_in_the_root_of_the_card",
        Location::Playlist => "playlist_in_the_playlist_folder",
        Location::PlaylistData => "playlist_in_the_playlist_data_folder",
    }
}

fn import_add_candidate_row(body: Obj, index: usize, c: &Candidate) {
    let row = Obj::button(body);
    row.size(lv::pct(100), ROW_HEIGHT);
    row.add_style(&STYLE_CARD, 0);
    row.add_style(&STYLE_CARD_PRESSED, LV_STATE_PRESSED);
    row.style_radius(ROW_RADIUS, 0);
    row.style_border_width(0, 0);
    row.style_shadow_width(0, 0);
    row.style_pad_hor(16, 0);
    row.style_pad_ver(10, 0);
    row.style_pad_column(14, 0);
    row.flex_flow(LV_FLEX_FLOW_ROW);
    row.flex_align(LV_FLEX_ALIGN_START, LV_FLEX_ALIGN_CENTER, LV_FLEX_ALIGN_CENTER);
    row.on(LV_EVENT_CLICKED, move |_| {
        if dragging() {
            return;
        }
        import(|i| {
            if let Some(s) = i.selected.get_mut(index) {
                *s = !*s;
            }
        });
        tick_paint(index);
    });

    let tick = Obj::image(row);
    tick.src(&*ICON_CHECK);
    tick.add_style(&STYLE_ICON, 0);
    tick.style_image_recolor_opa(OPA_COVER, 0);
    import(|i| i.ticks[index] = Some(tick));
    tick_paint(index);

    let texts = Obj::new_obj(row);
    texts.flex_grow(1);
    texts.height(lv::pct(100));
    texts.style_bg_opa(OPA_TRANSP, 0);
    texts.style_border_width(0, 0);
    texts.style_pad_all(0, 0);
    texts.scrollable(false);
    texts.clickable(false);
    texts.flex_flow(LV_FLEX_FLOW_COLUMN);
    texts.flex_align(LV_FLEX_ALIGN_CENTER, LV_FLEX_ALIGN_START, LV_FLEX_ALIGN_START);
    let name = Obj::label(texts);
    name.text(&c.name);
    name.long_mode(LV_LABEL_LONG_MODE_DOTS);
    name.width(lv::pct(100));
    name.height(font::ui24().line_height());
    name.add_style(&STYLE_TEXT, 0);
    name.style_text_font(font::ui24(), 0);
    let where_ = Obj::label(texts);
    where_.text(&tr(location_tag(c.location)));
    where_.add_style(&STYLE_TEXT_DIM, 0);
    where_.style_text_font(font::ui16(), 0);

    // A playlist by this name is there, and importing replaces it.
    if c.exists {
        let alert = Obj::image(row);
        alert.src(&*ICON_PLAYLIST_OVERWRITE_ALERT);
        alert.style_image_recolor(lv::hex(IMPORT_ALERT_COLOUR), 0);
        alert.style_image_recolor_opa(OPA_COVER, 0);
    }
}

fn import_open() {
    if dragging() || import(|i| i.running) {
        return;
    }
    let candidates = playlists::importable(IMPORT_MAX_CANDIDATES);
    if candidates.is_empty() {
        gui::notify_popup("playlist_no_playlists_to_import");
        return;
    }
    // Everything found, except what would replace a playlist: that waits to
    // be asked for.
    let selected = candidates.iter().map(|c| !c.exists).collect();
    let n = candidates.len();
    import(|i| {
        i.candidates = candidates.clone();
        i.selected = selected;
        i.ticks = vec![None; n];
    });
    let body = import_body_clear();
    for (k, c) in candidates.iter().enumerate() {
        import_add_candidate_row(body, k, c);
    }
    import_heading_set("playlist_import_playlists");
    IMPORT_ACTION_LABEL.obj().text(&tr("playlist_import"));
    IMPORT_ACTION.obj().hidden(false);
    let layer = IMPORT_LAYER.obj();
    layer.hidden(false);
    layer.move_foreground();
    body.scroll_to_y(0, false);
    if let Some(s) = screen() {
        switcher::back_btn_hide_on_screen(s, true);
    }
}

// ---------------------------------------------------------------------------
// The naming dialog
// ---------------------------------------------------------------------------

static NAME_LAYER: Ui<Option<Obj>> = Ui::new(None);
static NAME_FIELD: Ui<Option<Obj>> = Ui::new(None);
static NAME_KEYBOARD: Ui<Option<Keyboard>> = Ui::new(None);

/// Also forgets the playlist being renamed, or the next "New playlist" would
/// be a rename.
fn name_layer_hide() {
    if let Some(l) = NAME_LAYER.get() {
        l.hidden(true);
    }
    RENAMING.with(|r| r.clear());
}

fn name_layer_show(initial: &str) {
    let field = NAME_FIELD.obj();
    field.ta_text(initial);
    if let Some(kb) = NAME_KEYBOARD.get() {
        keyboard::reset(kb);
    }
    // Nothing focuses the field (the keyboard types into it), so the caret's
    // blink is started by hand.
    field.add_state(LV_STATE_FOCUSED);
    field.send_event(LV_EVENT_FOCUSED, std::ptr::null_mut());
    let l = NAME_LAYER.obj();
    l.hidden(false);
    // Over the filter's field and keys, which were made after it.
    l.move_foreground();
    l.move_foreground();
}

fn name_accept() {
    // Trailing spaces make a file name that looks the same and is not.
    let typed = NAME_FIELD.obj().ta_get_text();
    let name: String = typed.chars().take(PLAYLIST_NAME_MAX).collect::<String>().trim_end_matches(' ').to_owned();
    if name.is_empty() {
        gui::notify_popup("name_required");
        return;
    }

    // A rename acts on a playlist that exists; nothing below applies to it.
    let renaming = RENAMING.with(|r| r.clone());
    if !renaming.is_empty() {
        // A change of capitalisation is the same file on the card: let it
        // through, rename() knows whether the name is really someone else's.
        if !renaming.eq_ignore_ascii_case(&name) && playlists::exists(&name) {
            gui::notify_popup("playlist_name_taken");
            return;
        }
        if !playlists::rename(&renaming, &name) {
            gui::notify_popup("playlist_cannot_rename_the_playlist");
            return;
        }
        // A track list left open on it still names it the old way.
        medialist::playlist_renamed(&renaming, &name);
        name_layer_hide();
        rebuild_rows();
        return;
    }

    let (picking, q, t) = pending(|p| (p.picking, p.qobuz_id, p.tidal_id));
    // An account playlist is made with the track in it, in one call.
    if picking && q > 0 {
        name_layer_hide();
        qobuzsync::SYNC.playlist_create_with(&name, q, Some(sync_done()));
        return;
    }
    if picking && t > 0 {
        name_layer_hide();
        tidalsync::SYNC.playlist_create_with(&name, t, Some(sync_done()));
        return;
    }
    if playlists::exists(&name) {
        gui::notify_popup("playlist_name_taken");
        return;
    }
    let scope = SCOPE.with(|s| *s);
    let kind = match scope { Scope::Music => sonix_system::library::library::playlists::Kind::Music, Scope::Podcast => sonix_system::library::library::playlists::Kind::Podcast };
    if !playlists::create_kind(&name, kind) {
        gui::notify_popup("playlist_cannot_create_the_playlist");
        return;
    }
    name_layer_hide();

    let (many, track, pod) = pending(|p| (std::mem::take(&mut p.many), p.track.clone(), p.podcast.take().map(|ep| (ep, p.podcast_feed_title.clone(), p.podcast_feed_url.clone(), p.podcast_feed_image.clone(), p.podcast_local_path.clone()))));
    if picking {
        if let Some((ep, feed_title, feed_url, feed_image, local_path)) = pod {
            let local = if local_path.is_empty() { None } else { Some(local_path.as_str()) };
            if playlists::add_podcast_episode(&name, &ep, &feed_title, &feed_url, &feed_image, local) {
                toast::success("playlist_track_added");
                switcher::back();
                return;
            }
            gui::notify_popup("playlist_cannot_add_the_track");
        }
    }
    if picking && !many.is_empty() {
        batch_start(name, many);
        switcher::back();
        return;
    }
    if picking && !track.is_empty() {
        if playlists::add_track(&name, &track) {
            toast::success("playlist_track_added");
            switcher::back();
            return;
        }
        gui::notify_popup("playlist_cannot_add_the_track");
    }
    rebuild_rows();
}

// ---------------------------------------------------------------------------
// Opening
// ---------------------------------------------------------------------------

fn show(title_key: &str, import_hidden: bool) {
    TITLE.obj().text(&tr(title_key));
    name_layer_hide();
    import_layer_hide();
    // Choosing where a track goes is not somewhere to import from.
    IMPORT_BTN.obj().hidden(import_hidden);
    // Every opening starts with all of them.
    QUERY.with(|q| q.clear());
    if let Some(fb) = FILTER.get() {
        filterbar::reset(fb);
        filter_layout(0);
    }
    rebuild_rows();
    if let Some(s) = screen() {
        switcher::switch_screen(s);
    }
}

pub fn open() { open_scope(Scope::Music); }

pub fn open_scope(scope: Scope) {
    SCOPE.with(|s| *s = scope);
    pending(|p| *p = Pending::default());
    show("playlists", false);
}

/// Picks a playlist for one track. The title says where it will be written:
/// an account or the card.
pub fn add_track(path: &str) { add_track_scope(path, Scope::Music); }

pub fn add_track_scope(path: &str, scope: Scope) {
    if path.is_empty() {
        return;
    }
    SCOPE.with(|s| *s = scope);
    if scope == Scope::Podcast {
        toast::error("playlist_cannot_add_the_track");
        return;
    }
    let (q, t) = (qobuzcache::track_id(path), tidalcache::track_id(path));
    pending(|p| *p = Pending { picking: true, track: path.to_owned(), qobuz_id: q, tidal_id: t, many: Vec::new(), ..Default::default() });
    let title = if q > 0 {
        "playlist_qobuz_playlist"
    } else if t > 0 {
        "playlist_tidal_playlist"
    } else {
        "playlist_add_to_playlist_2"
    };
    show(title, true);
}

pub fn add_podcast_episode(ep: &sonix_system::streaming::podcast::Episode, feed_title: &str, feed_url: &str, feed_image: &str, local_path: Option<&str>) {
    SCOPE.with(|s| *s = Scope::Podcast);
    pending(|p| *p = Pending {
        picking: true,
        podcast: Some(ep.clone()),
        podcast_feed_title: feed_title.to_string(),
        podcast_feed_url: feed_url.to_string(),
        podcast_feed_image: feed_image.to_string(),
        podcast_local_path: local_path.unwrap_or("").to_string(),
        ..Default::default()
    });
    show("playlist_add_to_playlist_2", true);
}

/// Picks a playlist for a set of local tracks.
pub fn add_tracks(paths: &[String]) {
    if paths.is_empty() {
        pending(|p| p.many.clear());
        return;
    }
    SCOPE.with(|s| *s = Scope::Music);
    pending(|p| *p = Pending { picking: true, many: paths.to_vec(), ..Default::default() });
    show("playlist_add_to_playlist_2", true);
}

fn corner_icon_button(parent: Obj, cfg: &GuiConfig, glyph: &'static Icon, cb: fn()) -> Obj {
    let b = Obj::button(parent);
    b.size(56, 56);
    b.align(LV_ALIGN_TOP_RIGHT, -cfg.padding, cfg.padding + cfg.top_bar_height);
    b.style_bg_opa(OPA_TRANSP, 0);
    b.style_border_width(0, 0);
    b.style_shadow_width(0, 0);
    b.style_pad_all(0, 0);
    b.on(LV_EVENT_CLICKED, move |_| cb());
    let i = Obj::image(b);
    i.src(&**glyph);
    i.add_style(&STYLE_ICON, 0);
    i.center();
    b
}

fn full_layer(screen: Obj, cfg: &GuiConfig) -> Obj {
    let l = Obj::new_obj(screen);
    l.size(cfg.screen_width, cfg.screen_height);
    l.align(LV_ALIGN_TOP_LEFT, 0, 0);
    l.add_style(&STYLE_SCREEN, 0);
    l.style_bg_opa(OPA_COVER, 0);
    l.bare();
    l.hidden(true);
    l
}

fn scroll_column(parent: Obj, w: i32, h: i32, top: i32, cfg: &GuiConfig) -> Obj {
    let c = Obj::new_obj(parent);
    c.size(w, h);
    c.align(LV_ALIGN_TOP_LEFT, 0, top);
    c.style_bg_opa(OPA_TRANSP, 0);
    c.style_border_width(0, 0);
    c.style_radius(0, 0);
    c.style_pad_hor(cfg.padding, 0);
    c.style_pad_gap(ROW_GAP, 0);
    c.scroll_dir(LV_DIR_VER);
    c.scrollbar_mode(LV_SCROLLBAR_MODE_AUTO);
    c.flex_flow(LV_FLEX_FLOW_COLUMN);
    c
}

pub fn init(cfg: &GuiConfig) {
    CFG.with(|c| *c = Some(cfg.clone()));
    let screen = screens::PLAYLISTPAGE.get().unwrap_or_else(|| {
        let s = Obj::screen();
        screens::PLAYLISTPAGE.set(Some(s));
        s
    });
    screen.add_style(&STYLE_SCREEN, 0);
    TITLE.set(Some(settingsrow::title(screen, cfg, "playlists")));
    let top = settingsrow::content_top(cfg);

    let list = scroll_column(screen, cfg.screen_width, cfg.screen_height - top, top, cfg);
    list.style_pad_bottom(12, 0);
    list.event_bubble(true);
    LIST.set(Some(list));

    let empty = Obj::label(screen);
    empty.text(&tr("playlist_empty_note"));
    empty.style_text_align(LV_TEXT_ALIGN_CENTER, 0);
    empty.add_style(&STYLE_TEXT_DIM, 0);
    empty.style_text_font(font::ui24(), 0);
    empty.align(LV_ALIGN_TOP_MID, 0, top + 140);
    empty.hidden(true);
    EMPTY.set(Some(empty));

    // The naming dialog, the field at the top, the keyboard below.
    let nl = full_layer(screen, cfg);
    NAME_LAYER.set(Some(nl));
    let heading = Obj::label(nl);
    heading.text(&tr("playlist_name"));
    heading.add_style(&STYLE_TEXT, 0);
    heading.style_text_font(font::ui24(), 0);
    // Clear of the floating back chevron, as every page title.
    heading.align(LV_ALIGN_TOP_LEFT, cfg.padding + 56 + 14, cfg.padding + cfg.top_bar_height + 10);
    corner_icon_button(nl, cfg, &ICON_CLOSE, name_layer_hide);
    let field = Obj::textarea(nl);
    field.ta_one_line(true);
    field.ta_max_length(PLAYLIST_NAME_MAX as u32);
    field.ta_placeholder(&tr("name"));
    field.size(cfg.screen_width - 2 * cfg.padding, 62);
    field.scrollbar_mode(LV_SCROLLBAR_MODE_OFF);
    field.align(LV_ALIGN_TOP_LEFT, cfg.padding, cfg.padding + cfg.top_bar_height + 60);
    field.add_style(&STYLE_CARD, 0);
    field.style_radius(12, 0);
    field.style_border_width(0, 0);
    field.style_shadow_width(0, 0);
    field.style_pad_all(14, 0);
    field.style_text_font(font::ui24(), 0);
    keyboard::style_caret(field);
    NAME_FIELD.set(Some(field));
    NAME_KEYBOARD.set(Some(keyboard::create(nl, cfg.screen_width, 316, field, Accept::Text("ok"), name_accept)));

    // The import button in the title row's corner.
    let ib = corner_icon_button(screen, cfg, &ICON_IMPORT, import_open);
    ib.child(0).inspect(|g| g.style_image_recolor_opa(OPA_COVER, 0));
    IMPORT_BTN.set(Some(ib));
    // The filter to its left.
    let funnel = corner_icon_button(screen, cfg, filterbar::icon_funnel(), || {
        if let Some(fb) = FILTER.get() {
            filterbar::toggle(fb);
        }
    });
    funnel.x(-cfg.padding - (56 + 6));
    funnel.child(0).inspect(|g| g.style_image_recolor_opa(OPA_COVER, 0));
    FILTER.set(Some(filterbar::create(screen, cfg, Some(funnel), 0, filter_changed, filter_layout)));
    settingsrow::title_corner_slots(TITLE.get(), cfg, 2);

    // The import dialog. No chevron while it is up: the heading starts at the
    // margin and stops short of the close button.
    let il = full_layer(screen, cfg);
    IMPORT_LAYER.set(Some(il));
    let ih = Obj::label(il);
    ih.add_style(&STYLE_TEXT, 0);
    ih.long_mode(LV_LABEL_LONG_MODE_DOTS);
    ih.width(cfg.screen_width - 2 * cfg.padding - 56 - 14);
    ih.align(LV_ALIGN_TOP_LEFT, cfg.padding, cfg.padding + cfg.top_bar_height + 10);
    IMPORT_HEADING.set(Some(ih));
    import_heading_set("playlist_import_playlists");
    corner_icon_button(il, cfg, &ICON_CLOSE, || {
        if !import(|i| i.running) {
            import_layer_hide(); // a worker holding the card is not left mid-write
        }
    });
    // The button on the bottom edge; the list has what is left.
    let action = Obj::button(il);
    action.size(cfg.screen_width - 2 * cfg.padding, 62);
    action.align(LV_ALIGN_BOTTOM_MID, 0, -cfg.padding);
    action.style_bg_color(theme::theme().accent, 0);
    action.style_border_width(0, 0);
    action.style_shadow_width(0, 0);
    action.style_radius(12, 0);
    action.on(LV_EVENT_CLICKED, |_| import_action());
    IMPORT_ACTION.set(Some(action));
    let al = Obj::label(action);
    al.text(&tr("playlist_import"));
    al.style_text_font(font::ui24(), 0);
    al.style_text_color(lv::WHITE, 0);
    al.center();
    IMPORT_ACTION_LABEL.set(Some(al));
    let ibody = scroll_column(il, cfg.screen_width, cfg.screen_height - top - 62 - 2 * cfg.padding, top, cfg);
    ibody.style_pad_ver(4, 0);
    IMPORT_BODY.set(Some(ibody));

    screen.on(LV_EVENT_SCREEN_LOADED, |_| {
        if ROWS_REVISION.get() != library::revision(List::Playlist) {
            rebuild_rows();
        }
    });
    switcher::attach_back_gesture(Some(screen));
    player::sheet_attach_drag(screen, true);
}

#[cfg(test)]
mod tests {
    use super::synced_rows;
    use sonix_system::sync::model::Kind;
    use sonix_system::sync::playlists::{Entry, Resolved};

    #[test]
    fn a_synced_playlist_plays_every_part_of_a_book() {
        let e = |id: &str, kind, title: &str, files: &[&str]| Entry { item_id: id.into(), kind, title: title.into(), files: files.iter().map(|f| f.to_string()).collect() };
        let p = Resolved {
            subscription_id: "sub".into(),
            name: "Mix".into(),
            smart: true,
            reevaluated: true,
            entries: vec![e("a", Kind::Track, "Song", &["/s/a.flac"]), e("b", Kind::Audiobook, "Book", &["/s/1.mp3", "/s/2.mp3"])],
            left_out: 0,
        };
        let (paths, names) = synced_rows(&p);
        assert_eq!(paths, ["/s/a.flac", "/s/1.mp3", "/s/2.mp3"]);
        assert_eq!(names, ["Song", "Book (1/2)", "Book (2/2)"]);
    }
}
