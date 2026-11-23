//! The search page (search.c). The query is typed in full and run by the
//! keyboard's search key; its hits come back as three lists (tracks, albums,
//! artists), each whole, with a pill per list. A list holds row ids, not rows,
//! and a pool of rows follows the scroll, as on the library lists.

use crate::library::{medialist, playlistpage};
use crate::lv::{self, font, sys::*, Obj, Timer, Ui, UiRef, RADIUS_CIRCLE, SIZE_CONTENT};
use crate::lv::{OPA_60, OPA_70, OPA_COVER, OPA_TRANSP};
use crate::nowplaying::cover::CoverImage;
use crate::nowplaying::{coverloader, player};
use crate::screens;
use crate::shell::gui::{self, GuiConfig};
use crate::shell::icons::*;
use crate::shell::keyboard::{self, Accept, Keyboard};
use crate::shell::popover::{self, Item};
use crate::shell::theme::{self, STYLE_CARD, STYLE_CARD_PRESSED, STYLE_ICON, STYLE_SCREEN, STYLE_TEXT, STYLE_TEXT_DIM};
use crate::shell::{settingsrow, switcher, toast};
use sonix_system::core::lang::tr;
use sonix_system::library::library::{self, Filter, Index, List, Order, Row};
use sonix_system::library::playlists;
use sonix_system::playback::{device_state, playlist};

const THUMB: i32 = 56;
const ROW_H: i32 = 76;
const ROW_GAP: i32 = 8;
const PITCH: i32 = ROW_H + ROW_GAP;
const THUMB_POLL_MS: u32 = 200;
const PILLS_H: i32 = 56;
const PILLS_GAP: i32 = 10;
/// Rows on screen on the tallest panel, plus one beyond each edge.
const POOL: usize = 12;
const KEYBOARD_H: i32 = 316; // honest fingertip-sized keys
/// Coming straight back from the player must not cost a dozen decodes.
const ART_DROP_DELAY_MS: u32 = 20000;
/// The popover holds at most six rows.
const MENU_PLAYLISTS_MAX: usize = 6;

#[derive(Clone, Copy, PartialEq, Eq, Debug)]
enum Cat {
    Tracks = 0,
    Albums,
    Artists,
}
const CATS: [Cat; 3] = [Cat::Tracks, Cat::Albums, Cat::Artists];

impl Cat {
    fn kind(self) -> List {
        match self {
            Cat::Tracks => List::Tracks,
            Cat::Albums => List::Albums,
            Cat::Artists => List::Artists,
        }
    }
    fn label(self) -> &'static str {
        match self {
            Cat::Tracks => "search_tracks_2",
            Cat::Albums => "albums",
            Cat::Artists => "artists",
        }
    }
}

#[derive(Clone, Copy)]
struct RowW {
    button: Obj,
    icon: Obj,
    title: Obj,
    subtitle: Obj,
    chevron: Obj,
}

/// A bound row: the hit, its name (a title, an album's value, an artist) and
/// path (a track's file, an album's first track), and its artwork's state.
#[derive(Clone, Default)]
struct RowS {
    index: i32,
    name: String,
    path: String,
    glyph: Option<&'static Icon>,
    requested: bool,
    settled: bool,
}

static ROW_W: Ui<[Option<RowW>; POOL]> = Ui::new([None; POOL]);
static ROW_S: UiRef<Vec<RowS>> = UiRef::new(Vec::new());
static IMAGES: UiRef<Vec<Option<CoverImage>>> = UiRef::new(Vec::new());

fn rs(i: usize) -> RowS {
    ROW_S.with(|r| r[i].clone())
}

static FIELD: Ui<Option<Obj>> = Ui::new(None);
static CLEAR_BTN: Ui<Option<Obj>> = Ui::new(None);
static KEYBOARD: Ui<Option<Keyboard>> = Ui::new(None);
static PILLS: Ui<Option<Obj>> = Ui::new(None);
static PILL: Ui<[Option<(Obj, Obj, Obj)>; 3]> = Ui::new([None; 3]); // button, name, count
static RESULTS: Ui<Option<Obj>> = Ui::new(None);
static BODY: Ui<Option<Obj>> = Ui::new(None);
static EMPTY: Ui<Option<Obj>> = Ui::new(None);
static RESULTS_TOP: Ui<i32> = Ui::new(0);
static SCREEN_H: Ui<i32> = Ui::new(0);
static THUMB_TIMER: Ui<Option<Timer>> = Ui::new(None);
static ART_DROP_TIMER: Ui<Option<Timer>> = Ui::new(None);

/// The query the results answer, and each category's hits.
static SEARCHED: UiRef<String> = UiRef::new(String::new());
static CAT_IX: UiRef<[Option<Index>; 3]> = UiRef::new([None, None, None]);
static CAT_COUNT: Ui<[i32; 3]> = Ui::new([0; 3]);
static CAT_SCROLL: Ui<[i32; 3]> = Ui::new([0; 3]);
static CURRENT: Ui<Cat> = Ui::new(Cat::Tracks);

fn searched() -> String {
    SEARCHED.with(|s| s.clone())
}
fn results() -> Obj {
    RESULTS.obj()
}

// ---------------------------------------------------------------------------
// Artwork, through slot SEARCH_BASE + the row's place in the pool
// ---------------------------------------------------------------------------

fn slot(i: usize) -> usize {
    coverloader::SEARCH_BASE + i
}

fn row_drop_art(i: usize) {
    coverloader::release(slot(i));
    let had = IMAGES.with(|im| im[i].take().is_some());
    if had {
        if let Some(w) = ROW_W.get()[i] {
            let glyph = rs(i).glyph.unwrap_or(&ICON_MUSIC2);
            w.icon.src(&**glyph);
            w.icon.style_image_recolor_opa(OPA_COVER, 0);
        }
    }
    ROW_S.with(|r| {
        r[i].requested = false;
        r[i].settled = false;
    });
}

fn thumbs_update() {
    let mut pending = false;
    for i in 0..POOL {
        let s = rs(i);
        if s.index < 0 || s.settled || s.path.is_empty() || CURRENT.get() == Cat::Artists {
            continue;
        }
        if !s.requested {
            coverloader::request(slot(i), &s.path, THUMB);
            ROW_S.with(|r| r[i].requested = true);
        }
        match coverloader::take(slot(i)) {
            Some(Some(img)) => {
                ROW_S.with(|r| r[i].settled = true);
                if let Some(w) = ROW_W.get()[i] {
                    // Album art is not tinted the way the glyphs are.
                    let dsc = IMAGES.with(|im| im[i].insert(img).image().raw().cast());
                    w.icon.src_raw(dsc);
                    w.icon.style_image_recolor_opa(OPA_TRANSP, 0);
                }
            }
            Some(None) => ROW_S.with(|r| r[i].settled = true), // no artwork
            None => pending = true,
        }
    }
    if pending {
        if let Some(t) = THUMB_TIMER.get() {
            t.resume();
        }
    }
}

// ---------------------------------------------------------------------------
// The menu a track hit opens on a long press
// ---------------------------------------------------------------------------

#[derive(Default)]
struct Menu {
    path: String,
    name: String,
    anchor: Option<Obj>,
    /// The playlists holding the track, gathered as the menu opens.
    playlists: Vec<String>,
}
static MENU: UiRef<Menu> = UiRef::new(Menu { path: String::new(), name: String::new(), anchor: None, playlists: Vec::new() });

fn menu_remove_from(playlist: &str) {
    let path = MENU.with(|m| m.path.clone());
    if playlists::remove_track(playlist, &path) {
        toast::success("medialist_track_removed");
    } else {
        gui::notify_popup("medialist_remove_failed");
    }
}

/// The second menu, naming the playlists: built on the next pass, since the
/// first runs inside the click of a row the popover is about to delete.
fn remove_menu_show() {
    let (anchor, lists) = MENU.with(|m| (m.anchor, m.playlists.clone()));
    let Some(anchor) = anchor.filter(|a| gui::obj_alive(a.raw())) else { return };
    if lists.is_empty() {
        return;
    }
    let items: Vec<Item> = lists
        .into_iter()
        .map(|name| {
            let n = name.clone();
            Item::new(&name, move || menu_remove_from(&n))
        })
        .collect();
    popover::show(anchor, &items);
}

fn track_long_pressed(i: usize) {
    if player::sheet_drag_active() || switcher::back_drag_active() {
        return;
    }
    let s = rs(i);
    let Some(w) = ROW_W.get()[i] else { return };
    if CURRENT.get() != Cat::Tracks || s.index < 0 || s.path.is_empty() {
        return;
    }
    // The lift would otherwise arrive as a click and start the track.
    let indev = unsafe { lv_indev_active() };
    if !indev.is_null() {
        unsafe { lv_indev_wait_release(indev) };
    }
    let lists: Vec<String> =
        playlists::names().into_iter().filter(|n| playlists::has_track(n, &s.path)).take(MENU_PLAYLISTS_MAX).collect();
    let in_lists = lists.len();
    MENU.with(|m| *m = Menu { path: s.path.clone(), name: s.name.clone(), anchor: Some(w.button), playlists: lists });

    let fav = library::fav_contains(&s.path);
    let mut items = vec![
        Item::new(if fav { "remove_from_favourites" } else { "medialist_add_to_favourites" }, || {
            let (p, n) = MENU.with(|m| (m.path.clone(), m.name.clone()));
            if !p.is_empty() {
                library::fav_toggle(&p, &n, "");
            }
        }),
        // Written down now, so a power-off does not lose the addition.
        Item::new("add_to_queue", || {
            let p = MENU.with(|m| m.path.clone());
            if !p.is_empty() && playlist::enqueue(&p) {
                device_state::queue_changed();
                toast::success("added_to_the_queue");
            }
        }),
        Item::new("add_to_playlist", || {
            let p = MENU.with(|m| m.path.clone());
            if !p.is_empty() {
                playlistpage::add_track(&p);
            }
        }),
    ];
    if in_lists > 0 {
        // One playlist: it leaves that one. Several: a second menu names them.
        items.push(Item::new("medialist_remove_from_playlist", || {
            let lists = MENU.with(|m| m.playlists.clone());
            match lists.len() {
                1 => menu_remove_from(&lists[0]),
                n if n > 1 => lv::async_call(remove_menu_show),
                _ => {}
            }
        }));
    }
    popover::show(w.button, &items);
}

// ---------------------------------------------------------------------------
// The list
// ---------------------------------------------------------------------------

fn row_bind(i: usize, index: i32, hit: &Row) {
    row_drop_art(i);
    let Some(w) = ROW_W.get()[i] else { return };
    let cat = CURRENT.get();
    // An artist row never carries artwork: the glyph is the final image.
    let (glyph, path): (&'static Icon, String) = match cat {
        Cat::Tracks => (&ICON_MUSIC2, hit.path.clone().unwrap_or_default()),
        Cat::Albums => (&ICON_ALBUM, hit.path.clone().unwrap_or_default()),
        Cat::Artists => (&ICON_ARTIST, String::new()),
    };
    ROW_S.with(|r| r[i] = RowS { index, name: hit.name.clone(), path, glyph: Some(glyph), requested: false, settled: false });
    w.icon.src(&**glyph);
    w.icon.style_image_recolor_opa(OPA_COVER, 0);
    // An album comes named by its value (name and key).
    w.title.text(library::album_title(&hit.name));
    // Who it is by: a track's artist, an album's artist.
    match hit.artist.as_deref().filter(|a| cat != Cat::Artists && !a.is_empty()) {
        Some(a) => {
            w.subtitle.text(a);
            w.subtitle.hidden(false);
        }
        None => w.subtitle.hidden(true),
    }
    w.chevron.hidden(cat == Cat::Tracks);
    w.button.y(index * PITCH);
    w.button.hidden(false);
}

fn row_unbind(i: usize) {
    row_drop_art(i);
    ROW_S.with(|r| r[i] = RowS { index: -1, ..Default::default() });
    if let Some(w) = ROW_W.get()[i] {
        w.button.hidden(true);
    }
}

/// Binds the pool to the hits under the scroll position; a row keeps its hit
/// while it stays in the window.
fn window_update() {
    let cat = CURRENT.get() as usize;
    let count = CAT_COUNT.get()[cat];
    if count <= 0 || CAT_IX.with(|c| c[cat].is_none()) {
        (0..POOL).for_each(row_unbind);
        return;
    }
    let first = (results().scroll_y() / PITCH - 1).min(count - POOL as i32).max(0);
    let last = (first + POOL as i32).min(count);
    let wanted = (first..last).any(|ix| rs(ix as usize % POOL).index != ix);
    if wanted {
        let (hits, stale) = CAT_IX.with(|c| {
            let ix = c[cat].as_ref().expect("checked above");
            (ix.window(first as usize, (last - first) as usize), ix.stale())
        });
        if hits.len() < (last - first) as usize {
            // A handle from before a rescan: asked for again, kept in place.
            if stale {
                run_search(&searched(), true);
            }
            return;
        }
        for ix in first..last {
            let i = ix as usize % POOL;
            if rs(i).index != ix {
                row_bind(i, ix, &hits[(ix - first) as usize]);
            }
        }
    }
    for i in 0..POOL {
        let idx = rs(i).index;
        if idx >= 0 && (idx < first || idx >= last) {
            row_unbind(i);
        }
    }
    if let Some(t) = THUMB_TIMER.get() {
        t.resume();
    }
}

fn row_clicked(i: usize) {
    if player::sheet_drag_active() || switcher::back_drag_active() {
        return;
    }
    let s = rs(i);
    if s.index < 0 {
        return;
    }
    match CURRENT.get() {
        Cat::Tracks => {
            // The queue is the whole list of hits.
            let ix = CAT_IX.with(|c| c[Cat::Tracks as usize].clone());
            if ix.as_ref().is_some_and(|ix| ix.stale()) {
                run_search(&searched(), true);
                return;
            }
            if ix.is_some_and(|ix| device_state::play_index(ix, s.index as usize)) {
                player::refresh_now_playing();
            } else if !s.path.is_empty() {
                player::play_file(&s.path);
            }
            if let Some(p) = screens::PLAYER.get() {
                switcher::switch_screen(p);
            }
        }
        Cat::Albums => {
            if !s.name.is_empty() {
                medialist::open(&s.name, List::Tracks, Filter::Album, Some(&s.name));
            }
        }
        Cat::Artists => medialist::open_artist(&s.name),
    }
}

fn row_create(body: Obj, i: usize) -> RowW {
    let button = Obj::button(body);
    button.size(lv::pct(100), ROW_H);
    button.add_style(&STYLE_CARD, 0);
    button.add_style(&STYLE_CARD_PRESSED, LV_STATE_PRESSED);
    button.style_radius(12, 0);
    button.style_border_width(0, 0);
    button.style_shadow_width(0, 0);
    button.style_pad_hor(16, 0);
    button.event_bubble(true);
    button.flex_flow(LV_FLEX_FLOW_ROW);
    button.flex_align(LV_FLEX_ALIGN_START, LV_FLEX_ALIGN_CENTER, LV_FLEX_ALIGN_CENTER);
    button.style_pad_column(12, 0);
    button.on(LV_EVENT_CLICKED, move |_| row_clicked(i));
    button.on(LV_EVENT_LONG_PRESSED, move |_| track_long_pressed(i));
    button.hidden(true);

    let icon = Obj::image(button);
    icon.add_style(&STYLE_ICON, 0);
    icon.style_image_recolor_opa(OPA_COVER, 0);
    icon.size(THUMB, THUMB);
    icon.inner_align(LV_IMAGE_ALIGN_CENTER);
    icon.style_radius(8, 0);
    icon.style_clip_corner(true, 0);

    let texts = Obj::new_obj(button);
    texts.flex_grow(1);
    texts.height(SIZE_CONTENT);
    texts.style_bg_opa(OPA_TRANSP, 0);
    texts.style_border_width(0, 0);
    texts.style_pad_all(0, 0);
    texts.style_pad_row(2, 0);
    texts.scrollable(false);
    texts.clickable(false);
    texts.flex_flow(LV_FLEX_FLOW_COLUMN);

    let line = |f: lv::Font, dim: bool| {
        let l = Obj::label(texts);
        l.long_mode(LV_LABEL_LONG_MODE_DOTS);
        l.width(lv::pct(100));
        l.height(f.line_height());
        l.add_style(if dim { &STYLE_TEXT_DIM } else { &STYLE_TEXT }, 0);
        l.style_text_font(f, 0);
        l
    };
    let title = line(font::ui24(), false);
    let subtitle = line(font::ui18(), true);

    let chevron = Obj::image(button);
    chevron.src(&*ICON_CHEVRON_RIGHT);
    chevron.add_style(&STYLE_ICON, 0);
    chevron.style_image_opa(OPA_60, 0);
    RowW { button, icon, title, subtitle, chevron }
}

// ---------------------------------------------------------------------------
// The categories
// ---------------------------------------------------------------------------

fn pills_paint() {
    let t = theme::theme();
    let cur = CURRENT.get();
    for (k, p) in PILL.get().iter().enumerate() {
        let Some((btn, name, count)) = p else { continue };
        let on = CATS[k] == cur;
        btn.style_bg_color(if on { t.accent } else { t.surface_pressed }, 0);
        name.style_text_color(if on { lv::WHITE } else { t.text_primary }, 0);
        count.style_text_color(if on { lv::WHITE } else { t.text_secondary }, 0);
    }
}

/// One category's hits, at the place that list was left.
fn show_category(cat: Cat) {
    CURRENT.set(cat);
    pills_paint();
    (0..POOL).for_each(row_unbind);
    let count = CAT_COUNT.get()[cat as usize];
    BODY.obj().height(if count > 0 { count * PITCH - ROW_GAP } else { 0 });
    let r = results();
    r.update_layout();
    r.scroll_to_y(CAT_SCROLL.get()[cat as usize], false);
    window_update();
}

fn pill_clicked(cat: Cat) {
    if player::sheet_drag_active() || switcher::back_drag_active() {
        return;
    }
    let cur = CURRENT.get();
    if cat == cur || CAT_COUNT.get()[cat as usize] <= 0 {
        return;
    }
    let mut s = CAT_SCROLL.get();
    s[cur as usize] = results().scroll_y();
    CAT_SCROLL.set(s);
    show_category(cat);
}

fn pill_create(pills: Obj, cat: Cat) -> (Obj, Obj, Obj) {
    let b = Obj::button(pills);
    b.height(PILLS_H);
    b.flex_grow(1);
    b.style_radius(RADIUS_CIRCLE, 0);
    b.style_shadow_width(0, 0);
    b.style_border_width(0, 0);
    b.style_pad_hor(8, 0);
    b.style_pad_ver(4, 0);
    b.style_pad_row(0, 0);
    b.flex_flow(LV_FLEX_FLOW_COLUMN);
    b.flex_align(LV_FLEX_ALIGN_CENTER, LV_FLEX_ALIGN_CENTER, LV_FLEX_ALIGN_CENTER);
    b.on(LV_EVENT_CLICKED, move |_| pill_clicked(cat));
    // The name over the count: two short lines fit every language.
    let name = Obj::label(b);
    name.text(&tr(cat.label()));
    name.long_mode(LV_LABEL_LONG_MODE_DOTS);
    name.style_max_width(lv::pct(100), 0);
    name.style_text_font(font::ui20(), 0);
    let count = Obj::label(b);
    count.style_text_font(font::ui16(), 0);
    (b, name, count)
}

// ---------------------------------------------------------------------------
// Running the query
// ---------------------------------------------------------------------------

fn results_clear() {
    (0..POOL).for_each(row_unbind);
    CAT_IX.with(|c| *c = [None, None, None]);
    CAT_COUNT.set([0; 3]);
    CAT_SCROLL.set([0; 3]);
    SEARCHED.with(|s| s.clear());
    BODY.obj().height(0);
    PILLS.obj().hidden(true);
    results().hidden(true);
    EMPTY.obj().hidden(true);
}

/// All three lists. `keep_place`: the same query again because the library
/// changed under it, the category and scroll positions kept.
fn run_search(query: &str, keep_place: bool) {
    let wanted = query.to_owned();
    let scroll = CAT_SCROLL.get();
    let was = CURRENT.get();
    results_clear();
    if wanted.is_empty() {
        return;
    }
    if !library::is_open() {
        gui::notify_no_card();
        return;
    }
    SEARCHED.with(|s| *s = wanted.clone());
    let mut counts = [0; 3];
    let mut ixs = [None, None, None];
    for cat in CATS {
        let ix = Index::open(cat.kind(), Filter::Search, Some(&wanted), Order::Default, false);
        let k = cat as usize;
        counts[k] = ix.as_ref().map_or(0, |i| i.count() as i32);
        ixs[k] = ix;
        if let Some((btn, _, count)) = PILL.get()[k] {
            count.text(&counts[k].to_string());
            // A category with nothing in it has no pill.
            btn.hidden(counts[k] == 0);
        }
    }
    CAT_IX.with(|c| *c = ixs);
    CAT_COUNT.set(counts);
    if keep_place {
        CAT_SCROLL.set(scroll);
    }
    if counts.iter().sum::<i32>() == 0 {
        EMPTY.obj().hidden(false);
        return;
    }
    // The category last looked at, while it has hits; else the first that has.
    let cat = if counts[was as usize] > 0 { was } else { CATS.into_iter().find(|c| counts[*c as usize] > 0).unwrap_or(Cat::Tracks) };
    PILLS.obj().hidden(false);
    results().hidden(false);
    show_category(cat);
}

fn refresh_clear_button() {
    if let (Some(b), Some(f)) = (CLEAR_BTN.get(), FIELD.get()) {
        b.hidden(f.ta_get_text().is_empty());
    }
}

/// The results area stops where the keyboard starts and grows when it goes.
fn layout_results() {
    let kb_visible = KEYBOARD.get().is_some_and(keyboard::is_visible);
    let top = RESULTS_TOP.get() + PILLS_H + PILLS_GAP;
    let height = (SCREEN_H.get() - top - if kb_visible { KEYBOARD_H } else { 0 }).max(60);
    results().height(height);
    window_update();
}

fn keyboard_show(visible: bool) {
    if let Some(kb) = KEYBOARD.get() {
        keyboard::set_visible(kb, visible);
    }
    layout_results();
}

fn screen_loaded() {
    if let Some(t) = ART_DROP_TIMER.get() {
        t.pause(); // back before the wait ran out
    }
    // Back from a hit the results are still there; nothing there is a page to
    // type in.
    if searched().is_empty() {
        keyboard_show(true);
        return;
    }
    let stale = CAT_IX.with(|c| c.iter().flatten().any(|i| i.stale()));
    if stale {
        let mut s = CAT_SCROLL.get();
        s[CURRENT.get() as usize] = results().scroll_y();
        CAT_SCROLL.set(s);
        run_search(&searched(), true);
        return;
    }
    window_update();
    thumbs_update(); // whatever was dropped is asked for again
}

pub fn open() {
    if let Some(s) = screens::SEARCH.get() {
        switcher::switch_screen(s);
    }
}

pub fn init(cfg: &GuiConfig) {
    let screen = screens::SEARCH.get().unwrap_or_else(|| {
        let s = Obj::screen();
        screens::SEARCH.set(Some(s));
        s
    });
    screen.add_style(&STYLE_SCREEN, 0);
    settingsrow::title(screen, cfg, "search_2");

    let top = settingsrow::content_top(cfg);
    SCREEN_H.set(cfg.screen_height);
    RESULTS_TOP.set(top + 62 + 10);
    ROW_S.with(|r| *r = vec![RowS { index: -1, ..Default::default() }; POOL]);
    IMAGES.with(|im| *im = (0..POOL).map(|_| None).collect());

    let field = Obj::textarea(screen);
    field.ta_one_line(true);
    field.ta_placeholder(&tr("search"));
    // Tall enough for the 24 px line and its padding, or it bobs on each key.
    field.size(cfg.screen_width - 2 * cfg.padding, 62);
    field.scrollbar_mode(LV_SCROLLBAR_MODE_OFF);
    field.align(LV_ALIGN_TOP_LEFT, cfg.padding, top);
    field.add_style(&STYLE_CARD, 0);
    field.style_radius(12, 0);
    field.style_border_width(0, 0);
    field.style_shadow_width(0, 0);
    field.style_pad_all(14, 0);
    field.style_text_font(font::ui24(), 0);
    // The results answer the query they were run with.
    field.on(LV_EVENT_VALUE_CHANGED, |_| {
        refresh_clear_button();
        let text = FIELD.obj().ta_get_text();
        let s = searched();
        if !s.is_empty() && text != s {
            results_clear();
        }
    });
    field.on(LV_EVENT_CLICKED, |_| keyboard_show(true));
    keyboard::style_caret(field);
    FIELD.set(Some(field));

    // Wipes the query and the results; hidden while the field is empty.
    let clear = Obj::button(screen);
    clear.size(56, 56);
    clear.align(LV_ALIGN_TOP_RIGHT, -cfg.padding - 4, top + (62 - 56) / 2);
    clear.style_bg_opa(OPA_TRANSP, 0);
    clear.style_shadow_width(0, 0);
    clear.style_border_width(0, 0);
    clear.style_pad_all(0, 0);
    clear.hidden(true);
    clear.on(LV_EVENT_CLICKED, |_| {
        FIELD.obj().ta_text("");
        results_clear();
        refresh_clear_button();
        keyboard_show(true); // ready for the next query
    });
    let ci = Obj::image(clear);
    ci.src(&*ICON_CLEAR);
    ci.add_style(&STYLE_ICON, 0);
    ci.style_image_opa(OPA_70, 0);
    ci.center();
    CLEAR_BTN.set(Some(clear));
    // Room for it, so a long query never runs under the x.
    field.style_pad_right(60, 0);

    let pills = Obj::new_obj(screen);
    pills.size(cfg.screen_width - 2 * cfg.padding, PILLS_H);
    pills.align(LV_ALIGN_TOP_LEFT, cfg.padding, RESULTS_TOP.get());
    pills.style_bg_opa(OPA_TRANSP, 0);
    pills.style_border_width(0, 0);
    pills.style_pad_all(0, 0);
    pills.style_pad_column(10, 0);
    pills.scrollable(false);
    pills.event_bubble(true);
    pills.flex_flow(LV_FLEX_FLOW_ROW);
    PILL.set(CATS.map(|c| Some(pill_create(pills, c))));
    pills.hidden(true);
    PILLS.set(Some(pills));
    pills_paint();

    let r = Obj::new_obj(screen);
    r.width(cfg.screen_width);
    r.align(LV_ALIGN_TOP_LEFT, 0, RESULTS_TOP.get() + PILLS_H + PILLS_GAP);
    r.style_bg_opa(OPA_TRANSP, 0);
    r.style_border_width(0, 0);
    r.style_radius(0, 0);
    r.style_pad_hor(cfg.padding, 0);
    r.style_pad_ver(0, 0);
    r.style_pad_bottom(12, 0);
    r.scroll_dir(LV_DIR_VER);
    r.scrollbar_mode(LV_SCROLLBAR_MODE_AUTO);
    r.event_bubble(true);
    r.on(LV_EVENT_SCROLL, |_| window_update());
    r.hidden(true);
    RESULTS.set(Some(r));

    // Rows placed by hand on a body as tall as the whole list.
    let body = Obj::new_obj(r);
    body.size(lv::pct(100), 0);
    body.style_bg_opa(OPA_TRANSP, 0);
    body.style_border_width(0, 0);
    body.style_radius(0, 0);
    body.style_pad_all(0, 0);
    body.scrollable(false);
    body.event_bubble(true);
    BODY.set(Some(body));
    let mut rows = [None; POOL];
    for (i, w) in rows.iter_mut().enumerate() {
        *w = Some(row_create(body, i));
    }
    ROW_W.set(rows);

    let empty = Obj::label(screen);
    empty.text(&tr("no_results"));
    empty.add_style(&STYLE_TEXT_DIM, 0);
    empty.style_text_font(font::ui24(), 0);
    empty.align(LV_ALIGN_TOP_LEFT, cfg.padding, RESULTS_TOP.get() + 16);
    empty.hidden(true);
    EMPTY.set(Some(empty));

    // The search key runs the query and hands the page to the results.
    KEYBOARD.set(Some(keyboard::create(screen, cfg.screen_width, KEYBOARD_H, field, Accept::Icon(&ICON_SEARCH), || {
        run_search(&FIELD.obj().ta_get_text(), false);
        keyboard_show(false);
    })));
    layout_results();

    let t = Timer::new(THUMB_POLL_MS, |t| {
        t.pause(); // thumbs_update turns it back on while work remains
        if screens::SEARCH.get() == Some(lv::screen_active()) {
            thumbs_update();
        }
    });
    t.pause();
    THUMB_TIMER.set(Some(t));
    // After the wait the pictures go, and back to the kernel.
    let d = Timer::new(ART_DROP_DELAY_MS, |t| {
        t.pause();
        (0..POOL).for_each(row_drop_art);
        if let Some(t) = THUMB_TIMER.get() {
            t.pause();
        }
        #[cfg(target_env = "gnu")]
        unsafe {
            libc::malloc_trim(0);
        }
    });
    d.pause();
    ART_DROP_TIMER.set(Some(d));

    theme::register_refresh(pills_paint);
    screen.on(LV_EVENT_SCREEN_LOADED, |_| screen_loaded());
    screen.on(LV_EVENT_SCREEN_UNLOADED, |_| {
        if let Some(t) = ART_DROP_TIMER.get() {
            t.reset();
            t.resume();
        }
    });
    switcher::attach_back_gesture(Some(screen));
    player::sheet_attach_drag(screen, true);
}
