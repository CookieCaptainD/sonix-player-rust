//! The corner buttons and what they open -- the sort, the Favourites reverse,
//! the disc button, hand-ordering a playlist, the circle-play card -- and the
//! ellipsis menu on a track row.

use super::*;
use crate::library::playlistpage;
use crate::lv::{font, Event};
use crate::nowplaying::trackmenu;
use crate::settings::musicsettings;
use crate::shell::popover::{self, Item};
use crate::shell::theme::{STYLE_ACCENT_BG, STYLE_CARD, STYLE_CARD_PRESSED, STYLE_ICON, STYLE_TEXT};
use crate::shell::toast;
use sonix_system::library::library::playlists as listdb;
use sonix_system::library::playlists;
use sonix_system::playback::{device_state, playlist};

/// One of the small transparent glyph buttons that sit on the title row.
pub(super) fn corner_button(parent: Obj, glyph: &'static Icon, p: usize, cb: fn(usize)) -> Obj {
    let btn = Obj::button(parent);
    btn.size(CORNER_BUTTON_SIZE, CORNER_BUTTON_SIZE);
    btn.style_bg_opa(lv::OPA_TRANSP, 0);
    btn.style_border_width(0, 0);
    btn.style_shadow_width(0, 0);
    btn.style_pad_all(0, 0);
    btn.hidden(true);
    btn.on(LV_EVENT_CLICKED, move |_| cb(p));

    let image = Obj::image(btn);
    image.src(glyph);
    image.add_style(&STYLE_ICON, 0);
    image.style_image_recolor_opa(lv::OPA_COVER, 0);
    image.center();
    btn
}

fn rand_below(n: usize) -> usize {
    if n > 1 {
        unsafe { lv_rand(0, n as u32 - 1) as usize }
    } else {
        0
    }
}

// ---------------------------------------------------------------------------
// Reordering a playlist by hand
//
// A playlist is the one list whose order is the user's rather than the
// database's: it comes back ORDER BY idx, and idx is what a drag rewrites. So
// the corner button is a mode, not an action -- lit in the accent while on.
//
// While it is on, the ellipsis at the right of each row becomes the grip, and
// the grip is the handle: dragging it moves the entry, dragging anywhere else
// still scrolls the list. Without a handle, a list that reorders on a drag is
// a list that cannot be scrolled.
//
// What moves is written down as it happens, one entry per drop, so leaving
// the mode has nothing to commit and nothing is held half-reordered.
// ---------------------------------------------------------------------------

/// How close to the top or bottom edge a finger has to be before the list
/// starts moving under it, and how far it moves each time.
const REORDER_EDGE_PX: i32 = 70;
const REORDER_EDGE_STEP: i32 = 18;

/// Only one drag can be in flight: the panel, the entry being carried (by
/// position in the list), and where it would land if the finger lifted now.
#[derive(Clone, Copy)]
struct Drag {
    panel: usize,
    from: i32,
    to: i32,
}
static DRAG: Ui<Option<Drag>> = Ui::new(None);
static DROP_LINE: Ui<Option<Obj>> = Ui::new(None);

/// The reorder button's glyph: the accent while the list is being reordered,
/// ordinary ink the rest of the time. A hand-set colour is a snapshot, so the
/// theme refresh calls this too.
pub(super) fn reorder_icon_paint(p: usize) {
    let Some(glyph) = pw(p).and_then(|w| w.reorder_btn).and_then(|b| b.child(0)) else { return };
    let t = theme::theme();
    glyph.style_image_recolor(if pc(p).reordering { t.accent } else { t.text_primary }, 0);
}

/// The ellipsis or the grip, and whether a drag on it scrolls the list: a
/// press on a child walks up looking for something scrollable, and while the
/// grip is a handle it must not find the list.
fn row_apply_reorder_look(p: usize, i: usize) {
    let Some(m) = roww(p, i).and_then(|w| w.menu_btn) else { return };
    let reordering = pc(p).reordering;
    if let Some(glyph) = m.child(0) {
        glyph.src(if reordering { &ICON_GRIP } else { &ICON_ELLIPSIS_VERTICAL });
    }
    m.scroll_chain_ver(!reordering);
}

/// The accent rule that says where the entry would land, drawn on the body so
/// it scrolls with the rows.
fn drop_line_show(p: usize, before_index: i32) {
    let Some(w) = pw(p) else { return };
    let line = match DROP_LINE.get() {
        Some(l) => {
            if l.parent() != Some(w.body) {
                l.set_parent(w.body);
            }
            l
        }
        None => {
            let l = Obj::new_obj(w.body);
            l.ignore_layout(true);
            l.scrollable(false);
            l.clickable(false);
            l.style_border_width(0, 0);
            l.style_shadow_width(0, 0);
            l.style_pad_all(0, 0);
            l.add_style(&STYLE_ACCENT_BG, 0);
            l.style_radius(2, 0);
            DROP_LINE.set(Some(l));
            l
        }
    };
    line.size(w.body.get_width() - 2 * ROW_PAD, 4);
    line.pos(ROW_PAD, model::row_y(p, before_index) - ROW_GAP / 2 - 2);
    line.hidden(false);
    line.move_foreground();
}

fn drop_line_hide() {
    if let Some(l) = DROP_LINE.get() {
        l.hidden(true);
    }
}

/// Marks the row being carried. Runs over the pool, because the row for an
/// index moves as the list scrolls.
fn drag_mark_rows(p: usize) {
    let d = DRAG.get();
    let accent = theme::theme().accent;
    for i in 0..ROW_POOL {
        let Some(w) = roww(p, i) else { continue };
        let index = rs(p, i).index;
        let carried = d.is_some_and(|d| d.panel == p && index >= 0 && index == d.from);
        w.button.style_border_width(if carried { 2 } else { 0 }, 0);
        if carried {
            w.button.style_border_color(accent, 0);
            w.button.style_border_opa(lv::OPA_COVER, 0);
        }
    }
}

fn drag_end() {
    drop_line_hide();
    let Some(d) = DRAG.replace(None) else { return };
    let p = d.panel;
    drag_mark_rows(p);
    let name = pd(p, |x| x.playlist.clone());
    if d.from < 0 || d.to < 0 || d.from == d.to || name.is_empty() {
        return;
    }
    if !listdb::move_entry(&name, d.from as usize, d.to as usize) {
        toast::error("medialist_reorder_failed");
        return;
    }
    pc_mut(p, |c| c.reorder_moved = true);
    // The move bumped the playlist generation, so the handle is stale by
    // definition; forgetting the pool's indices makes every row rebind, the
    // ids under them having moved.
    pc_mut(p, |c| c.rows.iter_mut().for_each(|r| r.index = -1));
    rows::window_update(p);
    drag_mark_rows(p);
}

fn indev_point() -> Option<lv_point_t> {
    let indev = unsafe { lv_indev_active() };
    if indev.is_null() {
        return None;
    }
    let mut pt = lv_point_t::default();
    unsafe { lv_indev_get_point(indev, &mut pt) };
    Some(pt)
}

pub(super) fn grip(p: usize, e: Event) {
    if !pc(p).reordering {
        return; // out of the mode this button is the ellipsis
    }
    e.stop_bubbling();
    let code = e.code();
    if code == LV_EVENT_RELEASED || code == LV_EVENT_PRESS_LOST {
        drag_end();
        return;
    }
    let Some(pt) = indev_point() else { return };
    if code == LV_EVENT_PRESSED {
        let button = e.current_target();
        let from = (0..ROW_POOL).find(|i| roww(p, *i).and_then(|w| w.menu_btn) == Some(button)).map_or(-1, |i| rs(p, i).index);
        if from < 0 || from >= pc(p).count {
            DRAG.set(None);
            return;
        }
        DRAG.set(Some(Drag { panel: p, from, to: from }));
        drag_mark_rows(p);
        return;
    }
    let Some(d) = DRAG.get().filter(|d| d.panel == p && d.from >= 0) else { return };
    if code != LV_EVENT_PRESSING {
        return;
    }
    let Some(w) = pw(p) else { return };
    // The list follows the finger when it reaches either end, so an entry
    // can be carried past the screenful it started on.
    let view = w.list.coords();
    let step = if pt.y < view.y1 + REORDER_EDGE_PX {
        -REORDER_EDGE_STEP
    } else if pt.y > view.y2 - REORDER_EDGE_PX {
        REORDER_EDGE_STEP
    } else {
        0
    };
    if step != 0 {
        let scroll = w.list.scroll_y();
        let limit = (model::body_height(p) - w.list.get_height()).max(0);
        let wanted = (scroll + step).clamp(0, limit);
        if wanted != scroll {
            w.list.scroll_to_y(wanted, false);
            rows::window_update(p);
            drag_mark_rows(p);
        }
    }
    // The entry the row being carried would take, from where the finger is.
    let to = model::row_at_y(p, pt.y - w.body.coords().y1);
    DRAG.set(Some(Drag { to, ..d }));
    drop_line_show(p, if to > d.from { to + 1 } else { to });
}

/// The corner button: on turns the mode on, on again turns it off. Every drop
/// was written when it happened, so the second press only says what changed.
pub(super) fn reorder_clicked(p: usize) {
    drag_end();
    let on = !pc(p).reordering;
    let moved = pc(p).reorder_moved;
    pc_mut(p, |c| {
        c.reordering = on;
        c.reorder_moved = false;
    });
    if !on && moved {
        toast::success("medialist_playlist_order_saved");
    }
    reorder_icon_paint(p);
    (0..ROW_POOL).for_each(|i| row_apply_reorder_look(p, i));
}

/// Leaves the mode without asking, for the routes that are not the button:
/// walking off the page, the list being reloaded under it.
pub(super) fn reorder_stop(p: usize) {
    drag_end();
    if !pc(p).reordering {
        return;
    }
    pc_mut(p, |c| {
        c.reordering = false;
        c.reorder_moved = false;
    });
    reorder_icon_paint(p);
    (0..ROW_POOL).for_each(|i| row_apply_reorder_look(p, i));
}

// ---------------------------------------------------------------------------
// The order of the list
// ---------------------------------------------------------------------------

/// Whether this panel's list runs by date rather than by name.
pub(super) fn sort_by_date(p: usize) -> bool {
    let c = pc(p);
    sort_can_date(c.kind, c.filter) && sort_is_added(c.kind)
}

/// Whether it runs by release year.
pub(super) fn sort_by_year(p: usize) -> bool {
    let c = pc(p);
    sort_can_year(c.kind, c.filter) && sort_is_year(c.kind)
}

/// Whether it runs by album artist, then release year.
pub(super) fn sort_by_artist(p: usize) -> bool {
    let c = pc(p);
    sort_can_artist(c.kind, c.filter) && sort_is_artist(c.kind)
}

/// The sort button's glyph says how the list runs now: by name, by date or by
/// year, and which way. By name and by date the arrow points the way the list
/// reads; the year glyphs have theirs the other way round.
pub(super) fn sort_icon_paint(p: usize) {
    let Some(w) = pw(p) else { return };
    let desc = sort_is_desc(pc(p).kind);
    let icon: &'static Icon = if sort_by_year(p) {
        if desc {
            &ICON_SORT_YEAR_DESC
        } else {
            &ICON_SORT_YEAR_ASC
        }
    } else if sort_by_date(p) {
        if desc {
            &ICON_SORT_DATE_NEW
        } else {
            &ICON_SORT_DATE_OLD
        }
    } else if desc {
        &ICON_SORT_ZA
    } else {
        &ICON_SORT_AZ
    };
    w.sort_icon.src(icon);
}

/// Reopens whatever this panel is showing, under whatever the ordering now
/// is. The signature is cleared first so the list comes back at the top:
/// after a re-sort the old scroll position points at nothing in particular.
fn reload_current(p: usize) {
    let c = pc(p);
    if c.from_paths {
        return;
    }
    let (title, value) = pd(p, |d| {
        d.signature.clear();
        (d.title.clone(), d.filter_value.clone())
    });
    REOPENING_RESORTED.set(true);
    open(&title, c.kind, c.filter, (!value.is_empty()).then_some(value.as_str()));
    REOPENING_RESORTED.set(false);
}

/// The ways a list can run, as the menu offers them.
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub(super) enum SortChoice {
    NameAz,
    NameZa,
    AddedNew,
    AddedOld,
    YearUp,
    YearDown,
    ArtistAz,
    ArtistZa,
}

/// The masks after `choice` on `kind`: each choice is a set of bits.
pub(super) fn masks_for_choice(m: SortMasks, kind: List, choice: SortChoice) -> SortMasks {
    use SortChoice::*;
    SortMasks {
        added: with_bit(m.added, kind, matches!(choice, AddedNew | AddedOld)),
        year: with_bit(m.year, kind, matches!(choice, YearUp | YearDown)),
        artist: with_bit(m.artist, kind, matches!(choice, ArtistAz | ArtistZa)),
        desc: with_bit(m.desc, kind, matches!(choice, NameZa | AddedNew | YearDown | ArtistZa)),
    }
}

/// Which choice the masks are on now, for the menu's tick.
pub(super) fn current_choice(m: SortMasks, kind: List, filter: Filter) -> SortChoice {
    let desc = m.desc & bit(kind) != 0;
    if sort_can_artist(kind, filter) && m.artist & bit(kind) != 0 {
        if desc { SortChoice::ArtistZa } else { SortChoice::ArtistAz }
    } else if sort_can_year(kind, filter) && m.year & bit(kind) != 0 {
        if desc {
            SortChoice::YearDown
        } else {
            SortChoice::YearUp
        }
    } else if sort_can_date(kind, filter) && m.added & bit(kind) != 0 {
        if desc {
            SortChoice::AddedNew
        } else {
            SortChoice::AddedOld
        }
    } else if desc {
        SortChoice::NameZa
    } else {
        SortChoice::NameAz
    }
}

fn sort_picked(p: usize, choice: SortChoice) {
    let m = masks_for_choice(masks(), pc(p).kind, choice);
    set_masks(m);
    reload_current(p);
}

pub(super) fn sort_clicked(p: usize) {
    let Some(w) = pw(p) else { return };
    let c = pc(p);
    // A name list has one other way to run, so the button just flips to it:
    // a menu with two entries would be a slower way of doing the same.
    if !sort_can_date(c.kind, c.filter) {
        sort_set_desc(c.kind, !sort_is_desc(c.kind));
        reload_current(p);
        return;
    }
    let current = current_choice(masks(), c.kind, c.filter);
    let mut items: Vec<Item> = Vec::new();
    // Album-artist choices first when available.
    if sort_can_artist(c.kind, c.filter) {
        for (choice, label) in [
            (SortChoice::ArtistAz, "medialist_sort_artist_az"),
            (SortChoice::ArtistZa, "medialist_sort_artist_za"),
        ] {
            items.push(Item::new(label, move || sort_picked(p, choice)).checked(choice == current));
        }
    }
    for (choice, label) in [
        (SortChoice::NameAz, "medialist_sort_name_az"),
        (SortChoice::NameZa, "medialist_sort_name_za"),
        (SortChoice::AddedNew, "medialist_sort_added_new"),
        (SortChoice::AddedOld, "medialist_sort_added_old"),
    ] {
        items.push(Item::new(label, move || sort_picked(p, choice)).checked(choice == current));
    }
    if sort_can_year(c.kind, c.filter) {
        for (choice, label) in [
            (SortChoice::YearUp, "medialist_sort_year_up"),
            (SortChoice::YearDown, "medialist_sort_year_down"),
        ] {
            items.push(Item::new(label, move || sort_picked(p, choice)).checked(choice == current));
        }
    }
    popover::show(w.sort_btn, &items);
}

/// Favourites reversed: the most recently starred track on top. The button
/// flips it, and carries the accent while on, being a state.
pub(super) fn reverse_clicked(p: usize) {
    FAV_REVERSED.set(!FAV_REVERSED.get());
    conf_set(&[("fav_reversed", FAV_REVERSED.get() as i64)]);
    reload_current(p);
}

/// The disc button: an artist's tracks swapped for their records, or back,
/// the new page in the old one's place.
pub(super) fn album_order_clicked(p: usize) {
    let c = pc(p);
    if c.from_paths {
        return;
    }
    let to_records = c.kind == List::Tracks;
    ARTIST_RECORDS.set(to_records);
    conf_set(&[("artist_records", to_records as i64)]);
    let (title, value) = pd(p, |d| (d.title.clone(), d.filter_value.clone()));
    OPEN_REPLACING.set(true);
    open(&title, if to_records { List::Albums } else { List::Tracks }, c.filter, Some(&value));
    OPEN_REPLACING.set(false);
}

// ---------------------------------------------------------------------------
// Starting the whole list
//
// The corner button opens a small card in the middle of the screen rather
// than doing one thing: there are several sensible ways to start an artist
// and no reason to choose one for the user. All of them build the same queue
// -- the list's tracks, records gathered and each in its running order --
// and differ in where playback starts and how it goes on.
//
// Album chaining keeps working through this: the queue is stamped with the
// list's last record, so the next record in the library follows it.
// ---------------------------------------------------------------------------

/// The card, one per screen (built on first use), and its "albums in random
/// order" row, which comes and goes.
static PLAY_MENU: Ui<[Option<(Obj, Obj)>; 3]> = Ui::new([None; 3]);
static PLAY_MENU_PANEL: Ui<Option<usize>> = Ui::new(None);

pub(super) fn play_menu_hide() {
    if let Some(p) = PLAY_MENU_PANEL.replace(None) {
        if let Some((menu, _)) = PLAY_MENU.get()[p] {
            menu.hidden(true);
        }
    }
}

/// The tracks the menu plays, as a handle: a list of tracks is those tracks
/// in the order on screen; a list of records is their tracks, gathered by
/// record and each in its running order. None when there is nothing to play,
/// which includes a list of paths (menu_paths below serves that).
fn menu_tracks_open(p: usize) -> Option<Index> {
    let c = pc(p);
    if c.from_paths {
        return None;
    }
    // The handle the queue is built from has to be the current one: a stale
    // one hands out a clone that is stale too.
    rows::window_update(p);
    let c = pc(p);
    let ix = match c.kind {
        List::Tracks | List::Favourites | List::Playlist | List::MostPlayed => pd(p, |d| d.ix.clone()),
        List::Albums => {
            let value = pd(p, |d| d.filter_value.clone());
            Index::open(List::Tracks, c.filter, (!value.is_empty()).then_some(value.as_str()), Order::Album, false)
        }
        _ => None,
    };
    ix.filter(|ix| ix.count() > 0)
}

/// The record the queue ends on, for album chaining to carry on from: the
/// last row of the album list being looked at. Cleared when the list is not
/// one of records, so a leftover name cannot send the chaining off after the
/// wrong one.
fn stamp_last_album(p: usize) {
    let c = pc(p);
    // One album's tracks end on that album, as they do when a row is tapped.
    if c.kind == List::Tracks && c.filter == Filter::Album && !c.from_paths {
        playlist::set_album(&pd(p, |d| d.filter_value.clone()));
        return;
    }
    if c.kind == List::Albums && c.count > 0 {
        if let Some((name, _)) = model::row_at(p, c.count - 1).filter(|(n, _)| !n.is_empty()) {
            playlist::set_album(&name);
            return;
        }
    }
    playlist::set_album("");
}

/// The playable paths of a list handed in as an array.
fn menu_paths(p: usize) -> Vec<String> {
    if !pc(p).from_paths {
        return Vec::new();
    }
    pd(p, |d| d.entries.iter().filter_map(|e| e.path.clone()).collect())
}

pub(super) fn play_artist(p: usize, shuffled: bool) {
    // Mode first: with shuffle already on, the queue deals its random order
    // as it is loaded. Which shuffle is the "Continuous shuffle" option.
    let shuffle_mode = if musicsettings::endless_shuffle() { playlist::Mode::ShuffleRepeat } else { playlist::Mode::Shuffle };
    playlist::set_mode(if shuffled { shuffle_mode } else { playlist::Mode::Normal });

    if pc(p).from_paths {
        let paths = menu_paths(p);
        if paths.is_empty() {
            return;
        }
        let start = if shuffled { rand_below(paths.len()) } else { 0 };
        device_state::play_list(&paths, start);
    } else {
        let Some(ix) = menu_tracks_open(p) else { return };
        let start = if shuffled { rand_below(ix.count()) } else { 0 };
        if !device_state::play_index(ix, start) {
            return;
        }
    }
    stamp_last_album(p);
    player::refresh_now_playing();
    switch_to_player();
}

/// One of the list's tracks, chosen at random, put after what is playing.
/// Reads the one row it needs out of the handle rather than the whole list.
pub(super) fn queue_random_track(p: usize) {
    let path = if pc(p).from_paths {
        let paths = menu_paths(p);
        if paths.is_empty() {
            return;
        }
        paths[rand_below(paths.len())].clone()
    } else {
        let Some(ix) = menu_tracks_open(p) else { return };
        let pick = rand_below(ix.count());
        ix.window(pick, 1).into_iter().next().and_then(|r| r.path).unwrap_or_default()
    };
    if !path.is_empty() && playlist::enqueue(&path) {
        device_state::queue_changed();
        // Said in full: "added to the queue" alone, after a button beside
        // Play under an album's cover, reads as the whole album added.
        toast::success("medialist_random_track_queued");
    }
}

/// One of the records on screen at random, its tracks in order, and the
/// records after it at random too. In order, whatever the mode was.
fn play_random_album(p: usize) {
    let c = pc(p);
    if c.kind != List::Albums {
        return;
    }
    playlist::set_mode(playlist::Mode::Normal);
    let value = pd(p, |d| d.filter_value.clone());
    if !device_state::play_random_album(c.filter, (!value.is_empty()).then_some(value.as_str())) {
        return;
    }
    player::refresh_now_playing();
    switch_to_player();
}

fn play_menu_pick(f: fn(usize)) {
    let p = PLAY_MENU_PANEL.get();
    play_menu_hide();
    if let Some(p) = p {
        f(p);
    }
}

fn play_menu_row(parent: Obj, text: &str, f: fn(usize)) -> Obj {
    let row = Obj::button(parent);
    row.size(lv::pct(100), 76);
    row.add_style(&STYLE_CARD, 0);
    row.add_style(&STYLE_CARD_PRESSED, LV_STATE_PRESSED);
    row.style_radius(12, 0);
    row.style_border_width(0, 0);
    row.style_shadow_width(0, 0);
    row.style_pad_hor(16, 0);
    row.scrollable(false);
    row.on(LV_EVENT_CLICKED, move |_| play_menu_pick(f));

    let label = Obj::label(row);
    label.text(&tr(text));
    label.long_mode(LV_LABEL_LONG_MODE_WRAP);
    label.width(lv::pct(100));
    label.style_text_align(LV_TEXT_ALIGN_CENTER, 0);
    label.add_style(&STYLE_TEXT, 0);
    label.style_text_font(font::ui22(), 0);
    label.center();
    row
}

/// Built once per screen, the shape the Gearboy pause menu uses.
fn play_menu_build(p: usize, screen: Obj) -> (Obj, Obj) {
    let menu = Obj::new_obj(screen);
    menu.remove_style_all();
    menu.size(lv::pct(100), lv::pct(100));
    menu.style_bg_color(lv::BLACK, 0);
    menu.style_bg_opa(lv::OPA_60, 0);
    menu.clickable(true);
    menu.scrollable(false);
    menu.hidden(true);
    menu.on(LV_EVENT_CLICKED, |_| play_menu_hide());

    let card = Obj::new_obj(menu);
    card.size(380, lv::SIZE_CONTENT);
    card.center();
    card.add_style(&STYLE_SCREEN, 0);
    card.style_bg_opa(lv::OPA_COVER, 0);
    card.style_radius(18, 0);
    card.style_border_width(0, 0);
    card.style_shadow_width(0, 0);
    card.style_pad_all(16, 0);
    card.style_pad_gap(10, 0);
    card.scrollable(false);
    card.flex_flow(LV_FLEX_FLOW_COLUMN);
    card.flex_align(LV_FLEX_ALIGN_CENTER, LV_FLEX_ALIGN_CENTER, LV_FLEX_ALIGN_CENTER);

    play_menu_row(card, "medialist_play_in_random_order", |p| play_artist(p, true));
    play_menu_row(card, "medialist_play_in_sequence", |p| play_artist(p, false));
    let random_album = play_menu_row(card, "medialist_play_albums_in_random_order", play_random_album);
    play_menu_row(card, "medialist_queue_random_track", queue_random_track);
    let built = (menu, random_album);
    let mut all = PLAY_MENU.get();
    all[p] = Some(built);
    PLAY_MENU.set(all);
    built
}

pub(super) fn play_menu_clicked(p: usize) {
    let c = pc(p);
    let Some(w) = pw(p) else { return };
    if c.count <= 0 {
        return;
    }
    let (menu, random_album) = PLAY_MENU.get()[p].unwrap_or_else(|| play_menu_build(p, w.screen));
    // Records in random order only where there are records to choose
    // between, and only with the option that plays one record after another:
    // without it the choice would be one record at random and then silence.
    let random_albums = c.kind == List::Albums && !c.from_paths && c.count >= 2 && device_state::album_chaining();
    random_album.hidden(!random_albums);
    PLAY_MENU_PANEL.set(Some(p));
    menu.hidden(false);
    menu.move_foreground();
}

// ---------------------------------------------------------------------------
// The ellipsis menu on a track row
// ---------------------------------------------------------------------------

/// The row the menu was opened on: its track, and where it was, so an action
/// that removes what the row stands for can take the row away with it.
#[derive(Clone, Default)]
struct RowMenu {
    path: String,
    name: String,
    panel: Option<usize>,
    index: i32,
    /// "Show album": the record this track came off, looked up when the menu
    /// opens rather than carried on every row.
    album: String,
}
static MENU: UiRef<Option<RowMenu>> = UiRef::new(None);

fn menu() -> RowMenu {
    MENU.with(|m| m.clone()).unwrap_or_default()
}

/// The row goes now, not at the next visit -- only when the list is one whose
/// membership the action just changed. The index was taken when the popover
/// opened and a list can reload underneath one, so the row is checked to
/// still stand for the same track before it is dropped.
fn menu_drop_row_if_listed() {
    let m = menu();
    if let Some(p) = m.panel {
        // The list may have been rebuilt under the open popover -- unstarring
        // is itself one of the things that rebuilds it.
        model::panel_refresh_stale(p);
        if m.index >= 0 && m.index < pc(p).count && model::row_path(p, m.index).as_deref() == Some(m.path.as_str()) {
            rows::model_remove(p, m.index);
        }
    }
    MENU.with(|x| {
        if let Some(x) = x.as_mut() {
            x.panel = None;
            x.index = -1;
        }
    });
}

fn menu_playlist_remove() {
    let m = menu();
    let Some(p) = m.panel else { return };
    let name = pd(p, |d| d.playlist.clone());
    if name.is_empty() || m.path.is_empty() {
        return;
    }
    if playlists::remove_track(&name, &m.path) {
        toast::success("medialist_track_removed");
        menu_drop_row_if_listed();
    } else {
        gui::notify_popup("medialist_remove_failed");
    }
}

fn menu_fav() {
    let m = menu();
    if m.path.is_empty() {
        return;
    }
    // No notification -- the change itself is the feedback.
    let was_favourite = library::fav_contains(&m.path);
    library::fav_toggle(&m.path, &m.name, "");
    // Taken out of the favourites while looking at the favourites: the row is
    // about to stand for something no longer in the list, so it goes.
    if was_favourite && m.panel.is_some_and(|p| pc(p).kind == List::Favourites) {
        menu_drop_row_if_listed();
    }
}

fn menu_playlist() {
    let m = menu();
    if !m.path.is_empty() {
        playlistpage::add_track(&m.path);
    }
}

/// "Add to queue": where the setting puts it, and the queue on disk written
/// now -- a track queued and then a power-off would otherwise be a track the
/// next boot has never heard of.
fn menu_queue() {
    let m = menu();
    if !m.path.is_empty() && playlist::enqueue(&m.path) {
        device_state::queue_changed();
        toast::success("added_to_the_queue");
    }
}

fn menu_details() {
    let m = menu();
    if !m.path.is_empty() {
        trackmenu::details_open(&m.path);
    }
}

fn menu_album() {
    let m = menu();
    if !m.album.is_empty() {
        open(&m.album, List::Tracks, Filter::Album, Some(&m.album));
    }
}

pub(super) fn menu_btn_clicked(p: usize, e: Event) {
    e.stop_bubbling();
    if pc(p).reordering {
        // The drag handle in reorder mode: a press and a lift without any
        // movement is still a click, and the menu would open over the list
        // being arranged.
        return;
    }
    let button = e.current_target();
    let index = (0..ROW_POOL).find(|i| roww(p, *i).and_then(|w| w.menu_btn) == Some(button)).map_or(-1, |i| rs(p, i).index);
    let Some((name, Some(path))) = model::row_at(p, index) else { return };
    let album = library::track_album_value(&path).unwrap_or_default();
    let (filter, value, playlist) = (pc(p).filter, pd(p, |d| d.filter_value.clone()), pd(p, |d| d.playlist.clone()));
    let fav = library::fav_contains(&path);
    MENU.with(|m| *m = Some(RowMenu { path, name, panel: Some(p), index, album: album.clone() }));

    // The two "add to" lines stay next to each other; "Show album" goes with
    // "Details", both ways of finding out more rather than doing something.
    let mut items = vec![
        Item::new(if fav { "remove_from_favourites" } else { "medialist_add_to_favourites" }, menu_fav),
        Item::new("add_to_queue", menu_queue),
    ];
    // Inside a playlist the useful action is the opposite one: the track is
    // already here, so offering to file it elsewhere is the wrong way round.
    if !playlist.is_empty() {
        items.push(Item::new("medialist_remove_from_playlist", menu_playlist_remove));
    } else {
        items.push(Item::new("add_to_playlist", menu_playlist));
    }
    // Only when there is an album to show, and not when this list already IS
    // that album.
    if !album.is_empty() && !(filter == Filter::Album && library::album_same(&value, &album)) {
        items.push(Item::new("show_album", menu_album));
    }
    items.push(Item::new("details", menu_details));
    popover::show(button, &items);
}
