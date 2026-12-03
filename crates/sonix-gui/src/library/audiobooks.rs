//! The audiobooks section (audiobooks.c): the tiles, the books page and the
//! authors/series page (windowed pools of rows), the options, the skip
//! controls and the scan page.

use crate::library::{audiobookextras, search};
use crate::shell::filterbar::{self, FilterBar};
use sonix_system::library::textmatch::{self, Query};
use crate::lv::{self, font, sys::*, Event, Obj, Timer, Ui, UiRef, RADIUS_CIRCLE, SIZE_CONTENT};
use crate::lv::{OPA_COVER, OPA_TRANSP};
use crate::nowplaying::cover::CoverImage;
use crate::nowplaying::{coverloader, player};
use crate::screens;
use crate::shell::gridpage::{self, Entry};
use crate::shell::gui::{self, GuiConfig};
use crate::shell::icons::*;
use crate::shell::popover::{self, Item};
use crate::shell::settingsrow::{self, Duration};
use crate::shell::theme::{self, STYLE_ACCENT_BG, STYLE_CARD, STYLE_CARD_PRESSED, STYLE_ICON, STYLE_SCREEN, STYLE_TEXT, STYLE_TEXT_DIM};
use crate::shell::{confirm, switcher};
use sonix_system::core::config;
use sonix_system::core::lang::tr;
use sonix_system::device::power;
use sonix_system::library::audiobookdb::{self, Index, ListKind, ListOrder, Names};
use sonix_system::playback::{audiobook, device_state, sleeptimer};

static BOOKS_SCREEN: Ui<Option<Obj>> = Ui::new(None);
static NAMES_SCREEN: Ui<Option<Obj>> = Ui::new(None);

// ---------------------------------------------------------------------------
// Which list a page shows, and the order it is read in: each list keeps its
// own under [audiobook], from the orders that mean something for it.
// ---------------------------------------------------------------------------

#[derive(Clone, Copy, PartialEq, Eq, Debug)]
enum ListId {
    Library,
    Continue,
    Finished,
    AuthorBooks,
    SeriesBooks,
    Authors,
    Series,
}

#[derive(Clone, Copy, PartialEq, Eq, Debug)]
enum Sort {
    Az = 0,
    Za,
    New,
    Old,
    Played,
    Series,
}

impl ListId {
    /// The config key, the fallback and the orders offered.
    fn sorts(self) -> (&'static str, Sort, &'static [Sort]) {
        use Sort::*;
        match self {
            ListId::Library => ("sort_library", Az, &[Az, Za, New, Old, Played]),
            ListId::Continue => ("sort_continue", Played, &[Played, Az, Za]),
            ListId::Finished => ("sort_finished", New, &[Az, Za, New, Old]),
            ListId::AuthorBooks => ("sort_author_books", Az, &[Az, Za, New, Old]),
            ListId::SeriesBooks => ("sort_series_books", Series, &[Series, Az, Za, New, Old]),
            ListId::Authors => ("sort_authors", Az, &[Az, Za, New, Old]),
            ListId::Series => ("sort_series", Az, &[Az, Za, New, Old]),
        }
    }

    fn sort(self) -> Sort {
        let (key, fallback, choices) = self.sorts();
        let v = config::main().get_int("audiobook", key, fallback as i64);
        choices.iter().copied().find(|c| *c as i64 == v).unwrap_or(fallback)
    }
}

impl Sort {
    fn label(self) -> &'static str {
        match self {
            Sort::Az => "medialist_sort_name_az",
            Sort::Za => "medialist_sort_name_za",
            Sort::New => "medialist_sort_added_new",
            Sort::Old => "medialist_sort_added_old",
            Sort::Played => "audiobook_sort_played",
            Sort::Series => "audiobook_sort_series",
        }
    }
    fn icon(self) -> &'static Icon {
        match self {
            Sort::Za => &ICON_SORT_ZA,
            Sort::New => &ICON_SORT_DATE_NEW,
            Sort::Old => &ICON_SORT_DATE_OLD,
            Sort::Played => &ICON_SORT_PLAYED,
            Sort::Series => &ICON_SORT_SERIES,
            Sort::Az => &ICON_SORT_AZ,
        }
    }
    fn order(self) -> (ListOrder, bool) {
        let desc = matches!(self, Sort::Za | Sort::New | Sort::Played);
        let order = match self {
            Sort::New | Sort::Old => ListOrder::Added,
            Sort::Played => ListOrder::Played,
            Sort::Series => ListOrder::Series,
            _ => ListOrder::Name,
        };
        (order, desc)
    }
}

/// The sort button's menu; `reload` puts the page back in the new order.
fn sort_menu_show(anchor: Obj, list: ListId, reload: fn()) {
    let (key, _, choices) = list.sorts();
    let current = list.sort();
    let items: Vec<Item> = choices
        .iter()
        .map(|&c| {
            let mut it = Item::new(c.label(), move || {
                let mut cfg = config::main();
                cfg.set_int("audiobook", key, c as i64);
                cfg.save();
                drop(cfg);
                reload();
            });
            it.checked = c == current;
            it
        })
        .collect();
    popover::show(anchor, &items);
}

/// A glyph button on the title row, counted from the right edge.
fn corner_button(screen: Obj, cfg: &GuiConfig, slot: i32, glyph: &'static Icon, cb: Option<fn(Event)>) -> Obj {
    let b = Obj::button(screen);
    b.size(56, 56);
    b.style_bg_opa(OPA_TRANSP, 0);
    b.style_border_width(0, 0);
    b.style_shadow_width(0, 0);
    b.style_pad_all(0, 0);
    b.align(LV_ALIGN_TOP_RIGHT, -cfg.padding - slot * (56 + 6), cfg.padding + cfg.top_bar_height);
    if let Some(cb) = cb {
        b.on(LV_EVENT_CLICKED, cb);
    }
    let i = Obj::image(b);
    i.src(&**glyph);
    i.add_style(&STYLE_ICON, 0);
    i.center();
    b
}

/// A windowed list's viewport: a scrolling page with a canvas inside.
/// Returns (list, body, empty label).
fn make_viewport(screen: Obj, cfg: &GuiConfig, row_width: i32, on_scroll: fn()) -> (Obj, Obj, Obj) {
    let top = settingsrow::content_top(cfg);
    let list = Obj::new_obj(screen);
    list.size(lv::pct(100), cfg.screen_height - top);
    list.align(LV_ALIGN_TOP_LEFT, 0, top);
    list.style_bg_opa(OPA_TRANSP, 0);
    list.style_border_width(0, 0);
    list.style_radius(0, 0);
    list.style_pad_hor(cfg.padding, 0);
    list.style_pad_ver(0, 0);
    list.scroll_dir(LV_DIR_VER);
    list.scrollbar_mode(LV_SCROLLBAR_MODE_AUTO);
    list.on(LV_EVENT_SCROLL, move |_| on_scroll());
    // Here: an empty list binds no row to set it later.
    list.event_bubble(true);

    let body = Obj::new_obj(list);
    body.width(row_width);
    body.height(1);
    body.pos(0, 0);
    body.style_bg_opa(OPA_TRANSP, 0);
    body.style_border_width(0, 0);
    body.style_pad_all(0, 0);
    body.scrollable(false);
    body.event_bubble(true);

    let empty = Obj::label(list);
    empty.width(row_width);
    empty.long_mode(LV_LABEL_LONG_MODE_WRAP);
    empty.style_text_align(LV_TEXT_ALIGN_CENTER, 0);
    empty.add_style(&STYLE_TEXT_DIM, 0);
    empty.style_text_font(font::ui24(), 0);
    empty.align(LV_ALIGN_TOP_MID, 0, 90);
    empty.hidden(true);

    player::sheet_attach_drag(list, true);
    switcher::attach_back_gesture(Some(list));
    (list, body, empty)
}

fn dragging() -> bool {
    player::sheet_drag_active() || switcher::back_drag_active()
}

// ---------------------------------------------------------------------------
// The books page: the all-tracks list's rows -- same height, thumbnail, mark
// and pool -- over a handle of four bytes a book, read in bands of 48.
// ---------------------------------------------------------------------------

const ROW_HEIGHT: i32 = 100;
const ROW_GAP: i32 = 8;
const ROW_PITCH: i32 = ROW_HEIGHT + ROW_GAP;
const ROW_RADIUS: i32 = 12;
const ROW_PAD: i32 = 14;
const THUMB_SIZE: i32 = 72;
const ROW_POOL: usize = 12;
/// Four times the pool: a screenful of scrolling stays off the database.
const WINDOW_ROWS: usize = 48;
const PLAYMARK_WIDTH: i32 = 6;
const PLAYMARK_HEIGHT: i32 = 52;
const PLAYMARK_INSET: i32 = 4;
const THUMB_POLL_MS: u32 = 150;

#[derive(Clone, Copy)]
struct RowW {
    button: Obj,
    icon: Obj,
    label: Obj,
    playmark: Obj,
}

#[derive(Clone, Copy)]
struct RowS {
    index: i32,
    thumb_requested: bool,
    thumb_settled: bool,
}

const ROW_IDLE: RowS = RowS { index: -1, thumb_requested: false, thumb_settled: false };
static ROW_W: Ui<[Option<RowW>; ROW_POOL]> = Ui::new([None; ROW_POOL]);
static ROW_S: Ui<[RowS; ROW_POOL]> = Ui::new([ROW_IDLE; ROW_POOL]);
static THUMBS: UiRef<Vec<Option<CoverImage>>> = UiRef::new(Vec::new());

fn rs(i: usize) -> RowS {
    ROW_S.get()[i]
}
fn set_rs(i: usize, s: RowS) {
    let mut a = ROW_S.get();
    a[i] = s;
    ROW_S.set(a);
}

static BOOKS_TITLE: Ui<Option<Obj>> = Ui::new(None);
static BOOKS_SORT_ICON: Ui<Option<Obj>> = Ui::new(None);
static BOOK_LIST: Ui<Option<Obj>> = Ui::new(None);
static BOOK_BODY: Ui<Option<Obj>> = Ui::new(None);
static BOOKS_EMPTY: Ui<Option<Obj>> = Ui::new(None);
static THUMB_TIMER: Ui<Option<Timer>> = Ui::new(None);

struct Books {
    index: Option<Index>,
    count: i32,
    window_first: i32,
    window: Vec<(String, String)>,
    list: ListId,
    /// The author or series for the two lists that are one of those.
    value: String,
    /// The book playing now, for the mark.
    np_book: String,
    /// What the filter holds ("" for the whole list).
    query: String,
}
static BOOKS: UiRef<Books> = UiRef::new(Books {
    index: None,
    count: 0,
    window_first: -1,
    window: Vec::new(),
    list: ListId::Library,
    value: String::new(),
    np_book: String::new(),
    query: String::new(),
});

// The filters, one on each list page.
const FILTER_BOOKS: usize = 0;
const FILTER_NAMES: usize = 1;
static FILTERS: Ui<[Option<FilterBar>; 2]> = Ui::new([None; 2]);
static CONTENT_TOP: Ui<i32> = Ui::new(0);
static SCREEN_H: Ui<i32> = Ui::new(0);

fn filter(tag: usize) -> Option<FilterBar> {
    FILTERS.get()[tag]
}

/// The list makes room for the bar and the keys.
fn filter_layout(tag: usize) {
    let (Some(fb), Some(list)) = (filter(tag), if tag == FILTER_BOOKS { BOOK_LIST.get() } else { NAMES_LIST.get() }) else { return };
    let (y, h) = filterbar::list_area(fb, CONTENT_TOP.get(), SCREEN_H.get());
    list.y(y);
    list.height(h);
    if tag == FILTER_BOOKS {
        window_update();
    } else {
        names_window_update();
    }
}

fn filter_changed(tag: usize, query: &str) {
    if tag == FILTER_BOOKS {
        books(|b| b.query = query.to_owned());
        reload_books();
    } else {
        NAMES_QUERY.with(|q| *q = query.to_owned());
        names_apply_filter();
    }
}

/// Another list on the page: the filter of the one before goes.
fn filter_reset(tag: usize) {
    if let Some(fb) = filter(tag) {
        filterbar::reset(fb);
        filter_layout(tag);
    }
}

fn filter_button(screen: Obj, cfg: &GuiConfig, tag: usize) -> Obj {
    let b = corner_button(screen, cfg, 1, filterbar::icon_funnel(), None);
    b.on(LV_EVENT_CLICKED, move |_| {
        if let Some(fb) = filter(tag) {
            filterbar::toggle(fb);
        }
    });
    b
}

fn books<R>(f: impl FnOnce(&mut Books) -> R) -> R {
    BOOKS.with(f)
}

fn slot(i: usize) -> usize {
    coverloader::AUDIOBOOKS_BASE + i
}

fn books_kind(list: ListId) -> ListKind {
    match list {
        ListId::Finished => ListKind::Finished,
        ListId::Continue => ListKind::Continue,
        ListId::AuthorBooks => ListKind::Author,
        ListId::SeriesBooks => ListKind::Series,
        _ => ListKind::All,
    }
}

fn books_index_open() -> Index {
    let (list, value, query) = books(|b| (b.list, b.value.clone(), b.query.clone()));
    let (order, desc) = list.sort().order();
    Index::open_matching(books_kind(list), &value, order, desc, &query).0
}

/// The book's (name, path), read through a band around it. None for a
/// stale handle or an index past the end.
fn row_at(index: i32) -> Option<(String, String)> {
    books(|b| {
        if index < 0 || index >= b.count {
            return None;
        }
        let ix = b.index.as_ref()?;
        if b.window_first < 0 || index < b.window_first || index >= b.window_first + b.window.len() as i32 {
            // A pool's worth before the wanted row, so scrolling back up a
            // little stays in the band.
            let first = (index - ROW_POOL as i32).min(b.count - WINDOW_ROWS as i32).max(0);
            b.window = ix.window(first as usize, WINDOW_ROWS);
            b.window_first = first;
        }
        b.window.get((index - b.window_first) as usize).cloned()
    })
}

fn row_show_glyph(w: RowW) {
    w.icon.src(&*ICON_BOOK_HEADPHONES_ROW);
    w.icon.add_style(&STYLE_ICON, 0);
    w.icon.style_image_recolor_opa(OPA_COVER, 0);
}

fn row_drop_thumb(i: usize) {
    coverloader::release(slot(i));
    let had = THUMBS.with(|t| t[i].take().is_some());
    if had {
        if let Some(w) = ROW_W.get()[i] {
            row_show_glyph(w); // stop pointing at the pixels before they go
        }
    }
    set_rs(i, RowS { thumb_requested: false, thumb_settled: false, ..rs(i) });
}

fn row_update_playmark(i: usize) {
    let Some(w) = ROW_W.get()[i] else { return };
    let np = books(|b| b.np_book.clone());
    let playing = !np.is_empty() && row_at(rs(i).index).is_some_and(|(_, p)| p == np);
    w.playmark.hidden(!playing);
}

/// The mark follows the book: every file of a folder book lights its row.
fn refresh_playmarks() {
    let s = device_state::get();
    let np = if !s.live && !s.current_file.is_empty() { audiobookdb::book_for_file(&s.current_file).unwrap_or_default() } else { String::new() };
    books(|b| b.np_book = np);
    (0..ROW_POOL).for_each(row_update_playmark);
}

fn row_bind(i: usize, index: i32) {
    let Some(w) = ROW_W.get()[i] else { return };
    if rs(i).index == index {
        return;
    }
    row_drop_thumb(i);
    set_rs(i, RowS { index, ..rs(i) });
    // A stale handle: hidden until the list is rebuilt.
    let Some((name, _)) = row_at(index) else {
        w.button.hidden(true);
        return;
    };
    w.button.hidden(false);
    w.button.y(index * ROW_PITCH);
    w.label.text(&name);
    row_show_glyph(w);
    row_update_playmark(i);
}

/// A book's own file, or a folder book's first part: its picture, else the
/// cover beside it.
pub fn cover_source(book: &str) -> String {
    if !audiobookdb::is_folder_book(book) {
        return book.to_owned();
    }
    audiobookdb::parts(book).into_iter().next().map_or_else(|| book.to_owned(), |(path, _)| path)
}

fn thumbs_update() {
    let count = books(|b| b.count);
    let mut pending = false;
    for i in 0..ROW_POOL {
        let s = rs(i);
        if s.index < 0 || s.index >= count || s.thumb_settled {
            continue;
        }
        let Some((_, source)) = row_at(s.index).filter(|(_, p)| !p.is_empty()) else {
            set_rs(i, RowS { thumb_settled: true, ..s });
            continue;
        };
        if !s.thumb_requested {
            coverloader::request(slot(i), &cover_source(&source), THUMB_SIZE);
            set_rs(i, RowS { thumb_requested: true, ..s });
        }
        match coverloader::take(slot(i)) {
            Some(Some(img)) => {
                set_rs(i, RowS { thumb_settled: true, ..rs(i) });
                if let Some(w) = ROW_W.get()[i] {
                    // A jacket is not tinted.
                    let dsc = THUMBS.with(|t| t[i].insert(img).image().raw().cast());
                    w.icon.src_raw(dsc);
                    w.icon.style_image_recolor_opa(OPA_TRANSP, 0);
                }
            }
            Some(None) => set_rs(i, RowS { thumb_settled: true, ..rs(i) }), // the glyph stays
            None => pending = true,
        }
    }
    if pending {
        if let Some(t) = THUMB_TIMER.get() {
            t.resume();
        }
    }
}

/// A rescan, a card change, a book finished: the rows moved, so the list is
/// rebuilt where it stands.
fn refresh_stale() {
    if !books(|b| b.index.as_ref().is_some_and(|i| i.stale())) {
        return;
    }
    let fresh = books_index_open();
    let count = fresh.count() as i32;
    books(|b| {
        b.index = Some(fresh);
        b.count = count;
        b.window_first = -1;
        b.window.clear();
    });
    for i in 0..ROW_POOL {
        row_drop_thumb(i);
        set_rs(i, RowS { index: -2, ..rs(i) }); // every row now stands for another book
    }
    BOOK_BODY.obj().height(if count > 0 { count * ROW_PITCH } else { 1 });
    BOOKS_EMPTY.obj().hidden(count != 0);
}

fn window_update() {
    refresh_stale();
    let count = books(|b| b.count);
    if count == 0 {
        (0..ROW_POOL).for_each(|i| row_bind(i, -1));
        return;
    }
    let scroll = BOOK_LIST.obj().scroll_y().max(0);
    let first = (scroll / ROW_PITCH - 1).min(count - ROW_POOL as i32).max(0);
    // index -> widget index % pool: a one-step slide rebinds one row.
    for k in 0..ROW_POOL as i32 {
        let index = first + k;
        row_bind(index as usize % ROW_POOL, if index < count { index } else { -1 });
    }
    thumbs_update();
}

fn books_empty_text(list: ListId) -> String {
    tr(match list {
        ListId::Finished => "audiobook_finished_empty",
        ListId::Continue => "audiobook_continue_empty",
        ListId::Library => "audiobook_empty_note",
        _ => "audiobook_list_empty",
    })
}

fn reload_books() {
    // Unbound by hand: two lists of the same length would keep old titles.
    for i in 0..ROW_POOL {
        row_bind(i, -1);
        set_rs(i, RowS { index: -1, ..rs(i) });
    }
    let ix = books_index_open();
    let count = ix.count() as i32;
    let list = books(|b| {
        b.index = Some(ix);
        b.count = count;
        b.window_first = -1;
        b.window.clear();
        b.list
    });
    BOOK_BODY.obj().height(if count > 0 { count * ROW_PITCH } else { 1 });
    BOOK_LIST.obj().scroll_to_y(0, false);
    let empty = BOOKS_EMPTY.obj();
    let filtered = books(|b| !b.query.is_empty());
    empty.text(&if filtered { tr("no_results") } else { books_empty_text(list) });
    empty.hidden(count != 0);
    BOOKS_SORT_ICON.obj().src(&**list.sort().icon());
    refresh_playmarks();
    window_update();
}

/// The books page on one of its lists: `value` the author or series.
fn books_open(list: ListId, value: &str, title: &str) {
    books(|b| {
        b.list = list;
        b.value = value.to_owned();
        b.query.clear();
    });
    filter_reset(FILTER_BOOKS);
    BOOKS_TITLE.obj().text(title);
    reload_books();
    if let Some(s) = BOOKS_SCREEN.get() {
        switcher::switch_screen(s);
    }
}

/// Starts `book` in `file` at `seconds`: a single-file book directly, a
/// folder book as a queue of its parts. A file no longer one of its parts
/// starts the book from the beginning.
fn play_from(book: &str, file: &str, seconds: f64) {
    if !audiobookdb::is_folder_book(book) {
        if seconds > 1.0 {
            device_state::play_file_at(file, seconds);
        } else {
            device_state::play_file(file);
        }
        return;
    }
    let list: Vec<String> = audiobookdb::parts(book).into_iter().map(|(p, _)| p).collect();
    if list.is_empty() {
        return;
    }
    let start = list.iter().position(|p| p == file);
    let at = if start.is_some() && seconds > 1.0 { seconds } else { -1.0 };
    device_state::play_list_ordered_at(&list, start.unwrap_or(0), at);
}

/// An author's or a series' books, as their row on the names page opens them.
pub fn open_books_of(series: bool, value: &str) {
    let kind = if series { ListId::SeriesBooks } else { ListId::AuthorBooks };
    books_open(kind, value, &shown_name(value));
}

/// From where it was left.
pub fn play_book(book: &str) {
    let Some((file, resume)) = audiobook::resume_point(book) else { return };
    play_from(book, &file, resume);
    audiobookdb::touch(book); // last listened moves it to the top
    player::refresh_now_playing();
    player::sheet_open(true);
}

/// Starts `book` at a place (a bookmark), written through at once.
pub fn play_at(book: &str, file: &str, seconds: f64) {
    if book.is_empty() || file.is_empty() {
        return;
    }
    play_from(book, file, seconds);
    audiobookdb::save_position(book, file, seconds);
    audiobookdb::touch(book);
    player::refresh_now_playing();
}

fn build_books_page(cfg: &GuiConfig) {
    let screen = Obj::screen();
    BOOKS_SCREEN.set(Some(screen));
    screen.add_style(&STYLE_SCREEN, 0);
    let title = settingsrow::title(screen, cfg, "audiobooks");
    settingsrow::title_corner_slots(Some(title), cfg, 2);
    BOOKS_TITLE.set(Some(title));
    let sort = corner_button(screen, cfg, 0, &ICON_SORT_AZ, Some(|e: Event| {
        sort_menu_show(e.current_target(), books(|b| b.list), reload_books)
    }));
    BOOKS_SORT_ICON.set(sort.child(0));
    let funnel = filter_button(screen, cfg, FILTER_BOOKS);

    let width = cfg.screen_width - 2 * cfg.padding;
    let (list, body, empty) = make_viewport(screen, cfg, width, window_update);
    BOOK_LIST.set(Some(list));
    BOOK_BODY.set(Some(body));
    BOOKS_EMPTY.set(Some(empty));

    let mut rows = [None; ROW_POOL];
    for r in rows.iter_mut() {
        let button = Obj::button(body);
        button.size(width, ROW_HEIGHT);
        button.x(0);
        button.add_style(&STYLE_CARD, 0);
        button.add_style(&STYLE_CARD_PRESSED, LV_STATE_PRESSED);
        button.style_radius(ROW_RADIUS, 0);
        button.style_border_width(0, 0);
        button.style_shadow_width(0, 0);
        button.style_pad_all(ROW_PAD, 0);
        button.style_pad_column(ROW_PAD, 0);
        button.hidden(true);
        button.event_bubble(true);
        button.on(LV_EVENT_CLICKED, |e| {
            if dragging() {
                return; // a swipe across the list
            }
            let b = e.current_target();
            let Some(i) = (0..ROW_POOL).find(|i| ROW_W.get()[*i].is_some_and(|w| w.button == b)) else { return };
            if let Some((_, book)) = row_at(rs(i).index).filter(|(_, p)| !p.is_empty()) {
                play_book(&book);
            }
        });
        button.flex_flow(LV_FLEX_FLOW_ROW);
        button.flex_align(LV_FLEX_ALIGN_START, LV_FLEX_ALIGN_CENTER, LV_FLEX_ALIGN_CENTER);

        let icon = Obj::image(button);
        icon.size(THUMB_SIZE, THUMB_SIZE);
        icon.inner_align(LV_IMAGE_ALIGN_CENTER);

        let label = Obj::label(button);
        label.long_mode(LV_LABEL_LONG_MODE_DOTS);
        label.flex_grow(1);
        label.add_style(&STYLE_TEXT, 0);
        label.style_text_font(font::ui24(), 0);
        // Two lines at most: a cap, so one line stays centred.
        label.style_max_height(2 * font::ui24().line_height() + label.get_text_line_space(LV_PART_MAIN), 0);

        let playmark = Obj::new_obj(button);
        playmark.ignore_layout(true);
        playmark.size(PLAYMARK_WIDTH, PLAYMARK_HEIGHT);
        playmark.align(LV_ALIGN_LEFT_MID, PLAYMARK_INSET - ROW_PAD, 0);
        playmark.add_style(&STYLE_ACCENT_BG, 0);
        playmark.style_radius(RADIUS_CIRCLE, 0);
        playmark.style_border_width(0, 0);
        playmark.style_shadow_width(0, 0);
        playmark.style_pad_all(0, 0);
        playmark.scrollable(false);
        playmark.clickable(false);
        playmark.hidden(true);
        *r = Some(RowW { button, icon, label, playmark });
    }
    ROW_W.set(rows);
    THUMBS.with(|t| *t = (0..ROW_POOL).map(|_| None).collect());

    let t = Timer::new(THUMB_POLL_MS, |t| {
        t.pause(); // thumbs_update resumes it while work is pending
        if BOOKS_SCREEN.get() == Some(lv::screen_active()) {
            thumbs_update();
        }
    });
    t.pause();
    THUMB_TIMER.set(Some(t));

    let mut f = FILTERS.get();
    f[FILTER_BOOKS] = Some(filterbar::create(screen, cfg, Some(funnel), FILTER_BOOKS, filter_changed, filter_layout));
    FILTERS.set(f);
    screen.on(LV_EVENT_SCREEN_UNLOADED, |_| {
        if let Some(fb) = filter(FILTER_BOOKS) {
            filterbar::hide_keyboard(fb);
        }
    });

    player::sheet_attach_drag(screen, true);
    switcher::attach_back_gesture(Some(screen));
    // A scan, or a book reaching its end, may have happened since.
    screen.on(LV_EVENT_SCREEN_LOADED, |_| {
        refresh_stale();
        refresh_playmarks();
        window_update();
    });
}

// ---------------------------------------------------------------------------
// The authors and series page: the same pool, a name and a count per row.
// ---------------------------------------------------------------------------

const NAME_ROW_HEIGHT: i32 = 88;
const NAME_ROW_PITCH: i32 = NAME_ROW_HEIGHT + ROW_GAP;

#[derive(Clone, Copy)]
struct NameRow {
    button: Obj,
    label: Obj,
    count: Obj,
}

static NAME_W: Ui<[Option<NameRow>; ROW_POOL]> = Ui::new([None; ROW_POOL]);
static NAME_IX: Ui<[i32; ROW_POOL]> = Ui::new([-1; ROW_POOL]);
/// The rows shown: all of NAMES_ALL, or the ones the filter lets through.
static NAMES: UiRef<Vec<(String, i32)>> = UiRef::new(Vec::new());
static NAMES_ALL: UiRef<Vec<(String, i32)>> = UiRef::new(Vec::new());
static NAMES_QUERY: UiRef<String> = UiRef::new(String::new());
static NAMES_KIND: Ui<ListId> = Ui::new(ListId::Authors);
static NAMES_TITLE: Ui<Option<Obj>> = Ui::new(None);
static NAMES_SORT_ICON: Ui<Option<Obj>> = Ui::new(None);
static NAMES_LIST: Ui<Option<Obj>> = Ui::new(None);
static NAMES_BODY: Ui<Option<Obj>> = Ui::new(None);
static NAMES_EMPTY: Ui<Option<Obj>> = Ui::new(None);

/// The books with no author are one row of their own.
fn shown_name(name: &str) -> String {
    if name.is_empty() {
        tr("audiobook_unknown_author")
    } else {
        name.to_owned()
    }
}

fn name_row_bind(i: usize, index: i32) {
    let Some(w) = NAME_W.get()[i] else { return };
    let mut ix = NAME_IX.get();
    if ix[i] == index {
        return;
    }
    ix[i] = index;
    NAME_IX.set(ix);
    let Some((name, n)) = (index >= 0).then(|| NAMES.with(|v| v.get(index as usize).cloned())).flatten() else {
        w.button.hidden(true);
        return;
    };
    w.button.hidden(false);
    w.button.y(index * NAME_ROW_PITCH);
    w.label.text(&shown_name(&name));
    w.count.text(&n.to_string());
}

fn names_window_update() {
    let count = NAMES.with(|v| v.len()) as i32;
    let scroll = NAMES_LIST.obj().scroll_y().max(0);
    let first = (scroll / NAME_ROW_PITCH - 1).min(count - ROW_POOL as i32).max(0);
    for k in 0..ROW_POOL as i32 {
        let index = first + k;
        name_row_bind(index as usize % ROW_POOL, if index < count { index } else { -1 });
    }
}

fn reload_names() {
    for i in 0..ROW_POOL {
        name_row_bind(i, -1);
    }
    NAME_IX.set([-1; ROW_POOL]);
    let kind = NAMES_KIND.get();
    let sort = kind.sort();
    let by_added = matches!(sort, Sort::New | Sort::Old);
    let desc = matches!(sort, Sort::Za | Sort::New);
    let names = audiobookdb::names(if kind == ListId::Series { Names::Series } else { Names::Authors }, by_added, desc);
    NAMES_ALL.with(|v| *v = names);
    NAMES_SORT_ICON.obj().src(&**sort.icon());
    names_apply_filter();
}

/// NAMES from NAMES_ALL through the filter, matched by the name shown.
fn names_apply_filter() {
    for i in 0..ROW_POOL {
        name_row_bind(i, -1);
    }
    NAME_IX.set([-1; ROW_POOL]);
    let query = Query::new(&NAMES_QUERY.with(|q| q.clone()));
    let shown: Vec<(String, i32)> = NAMES_ALL.with(|all| {
        let (keep, _) = textmatch::filter_staged(all, &query, |(n, _)| if n.is_empty() { "" } else { n.as_str() });
        keep.into_iter().map(|k| all[k].clone()).collect()
    });
    let count = shown.len() as i32;
    NAMES.with(|v| *v = shown);
    NAMES_BODY.obj().height(if count > 0 { count * NAME_ROW_PITCH } else { 1 });
    NAMES_LIST.obj().scroll_to_y(0, false);
    let empty = NAMES_EMPTY.obj();
    let kind = NAMES_KIND.get();
    empty.text(&tr(if !query.is_empty() {
        "no_results"
    } else if kind == ListId::Series {
        "audiobook_series_empty"
    } else {
        "audiobook_empty_note"
    }));
    empty.hidden(count != 0);
    names_window_update();
}

fn names_open(kind: ListId) {
    NAMES_KIND.set(kind);
    NAMES_QUERY.with(|q| q.clear());
    filter_reset(FILTER_NAMES);
    NAMES_TITLE.obj().text(&tr(if kind == ListId::Series { "audiobook_series" } else { "audiobook_authors" }));
    reload_names();
    if let Some(s) = NAMES_SCREEN.get() {
        switcher::switch_screen(s);
    }
}

fn build_names_page(cfg: &GuiConfig) {
    let screen = Obj::screen();
    NAMES_SCREEN.set(Some(screen));
    screen.add_style(&STYLE_SCREEN, 0);
    let title = settingsrow::title(screen, cfg, "audiobook_authors");
    settingsrow::title_corner_slots(Some(title), cfg, 2);
    NAMES_TITLE.set(Some(title));
    let sort = corner_button(screen, cfg, 0, &ICON_SORT_AZ, Some(|e: Event| {
        sort_menu_show(e.current_target(), NAMES_KIND.get(), reload_names)
    }));
    NAMES_SORT_ICON.set(sort.child(0));
    let funnel = filter_button(screen, cfg, FILTER_NAMES);

    let width = cfg.screen_width - 2 * cfg.padding;
    let (list, body, empty) = make_viewport(screen, cfg, width, names_window_update);
    NAMES_LIST.set(Some(list));
    NAMES_BODY.set(Some(body));
    NAMES_EMPTY.set(Some(empty));

    let mut rows = [None; ROW_POOL];
    for (i, r) in rows.iter_mut().enumerate() {
        let button = Obj::button(body);
        button.size(width, NAME_ROW_HEIGHT);
        button.add_style(&STYLE_CARD, 0);
        button.add_style(&STYLE_CARD_PRESSED, LV_STATE_PRESSED);
        button.style_radius(ROW_RADIUS, 0);
        button.style_border_width(0, 0);
        button.style_shadow_width(0, 0);
        button.style_pad_hor(20, 0);
        button.style_pad_column(12, 0);
        button.hidden(true);
        button.event_bubble(true);
        button.on(LV_EVENT_CLICKED, move |_| {
            if dragging() {
                return;
            }
            let index = NAME_IX.get()[i];
            let Some((value, _)) = (index >= 0).then(|| NAMES.with(|v| v.get(index as usize).cloned())).flatten() else { return };
            open_books_of(NAMES_KIND.get() == ListId::Series, &value);
        });
        button.flex_flow(LV_FLEX_FLOW_ROW);
        button.flex_align(LV_FLEX_ALIGN_START, LV_FLEX_ALIGN_CENTER, LV_FLEX_ALIGN_CENTER);

        let label = Obj::label(button);
        label.long_mode(LV_LABEL_LONG_MODE_DOTS);
        label.flex_grow(1);
        label.height(font::ui24().line_height());
        label.add_style(&STYLE_TEXT, 0);
        label.style_text_font(font::ui24(), 0);

        let count = Obj::label(button);
        count.add_style(&STYLE_TEXT_DIM, 0);
        count.style_text_font(font::ui22(), 0);
        *r = Some(NameRow { button, label, count });
    }
    NAME_W.set(rows);

    let mut f = FILTERS.get();
    f[FILTER_NAMES] = Some(filterbar::create(screen, cfg, Some(funnel), FILTER_NAMES, filter_changed, filter_layout));
    FILTERS.set(f);
    screen.on(LV_EVENT_SCREEN_UNLOADED, |_| {
        if let Some(fb) = filter(FILTER_NAMES) {
            filterbar::hide_keyboard(fb);
        }
    });

    player::sheet_attach_drag(screen, true);
    switcher::attach_back_gesture(Some(screen));
    screen.on(LV_EVENT_SCREEN_LOADED, |_| names_window_update());
}

// ---------------------------------------------------------------------------
// The section page: four tiles, the bookmarks, the finished books, options.
// ---------------------------------------------------------------------------

/// An index from an older scan has no authors, series or folder books: it is
/// read again once, the first time the section opens.
static UPGRADE_OFFERED: Ui<bool> = Ui::new(false);
static SECTION_GRID: Ui<Option<Obj>> = Ui::new(None);
static SECTION_EMPTY: Ui<Option<Obj>> = Ui::new(None);

/// The tiles, the missing-card note, or the scan panel while nothing is
/// indexed.
fn section_show() {
    let (grid, panel) = (SECTION_GRID.get(), SECTION_EMPTY.get());
    if !gui::card_available() {
        gridpage::show_no_card(grid, panel, Some(section_show));
        return;
    }
    gridpage::show_empty(grid, panel, !audiobookdb::scan_running() && audiobookdb::count() == 0);
}

fn build_section_page(cfg: &GuiConfig) {
    let screen = screens::AUDIOBOOKS.obj();
    let entries = [
        Entry { label: "audiobook_library", icon: &ICON_MENU_AUDIOBOOK_LIBRARY, target: None, action: Some(|| books_open(ListId::Library, "", &tr("audiobook_library"))) },
        Entry { label: "audiobook_series", icon: &ICON_MENU_AUDIOBOOK_SERIES, target: None, action: Some(|| names_open(ListId::Series)) },
        Entry { label: "audiobook_authors", icon: &ICON_MENU_AUDIOBOOK_AUTHOR, target: None, action: Some(|| names_open(ListId::Authors)) },
        Entry { label: "audiobook_continue", icon: &ICON_MENU_AUDIOBOOK_CONTINUE, target: None, action: Some(|| books_open(ListId::Continue, "", &tr("audiobook_continue"))) },
    ];
    // The Music page's grid of two by three: the same tile size.
    let grid = gridpage::build(screen, cfg, &entries, 2, 3, true);
    gridpage::search_field(grid, "search_audiobooks", || search::open_in(search::Domain::Audiobooks));
    SECTION_GRID.set(Some(grid));
    SECTION_EMPTY.set(Some(gridpage::empty_panel(screen, cfg, &ICON_BOOK_HEADPHONES, "audiobook_no_database", |_| start_scan())));

    // The options, the finished books to their left, the bookmarks left of those.
    let title = settingsrow::title(screen, cfg, "audiobooks");
    settingsrow::title_corner_slots(Some(title), cfg, 3);
    switcher::on_click_switch(corner_button(screen, cfg, 0, &ICON_MUSIC_SETTINGS, None), &screens::AUDIOBOOKSETTINGS);
    corner_button(screen, cfg, 1, &ICON_BOOK_FINISHED, Some(|_| books_open(ListId::Finished, "", &tr("audiobook_finished"))));
    corner_button(screen, cfg, 2, &ICON_BOOKMARK, Some(|_| audiobookextras::open_bookmarks()));

    screen.on(LV_EVENT_SCREEN_LOADED, |_| {
        section_show();
        if gui::card_available() && !UPGRADE_OFFERED.get() && audiobookdb::needs_rescan() {
            UPGRADE_OFFERED.set(true);
            // After this page's own load, not inside it.
            lv::async_call(start_scan);
        }
    });
}

// ---------------------------------------------------------------------------
// The options page
// ---------------------------------------------------------------------------

const REWIND_VALUES: [i32; 4] = [3, 5, 7, 10];
const REWIND_LABELS: [&str; 4] = ["audiobook_3_sec", "audiobook_5_sec", "audiobook_7_sec", "audiobook_10_sec"];

static DURATION_PILLS: Ui<Option<(Obj, Obj)>> = Ui::new(None); // total, chapter
static STOP_CHAPTER: Ui<Option<Obj>> = Ui::new(None);
static SLEEP_ROW: UiRef<Option<Duration>> = UiRef::new(None);
static REWIND_TOGGLE: Ui<Option<Obj>> = Ui::new(None);
static REWIND_PILLS_ROW: Ui<Option<Obj>> = Ui::new(None);
static REWIND_PILL: Ui<[Option<Obj>; 4]> = Ui::new([None; 4]);

fn paint_choice(btn: Option<Obj>, on: bool) {
    let Some(b) = btn else { return };
    let t = theme::theme();
    b.style_bg_color(if on { t.accent } else { t.surface_pressed }, 0);
    if let Some(l) = b.child(0) {
        l.style_text_color(if on { lv::WHITE } else { t.text_primary }, 0);
    }
}

fn refresh_settings_page() {
    let Some(stop) = STOP_CHAPTER.get() else { return };
    let per_chapter = audiobook::duration_per_chapter();
    if let Some((total, chapter)) = DURATION_PILLS.get() {
        settingsrow::pill_active(Some(total), !per_chapter);
        settingsrow::pill_active(Some(chapter), per_chapter);
    }
    stop.set_state(LV_STATE_CHECKED, audiobook::stop_at_chapter_end());
    // The control centre switches this timer too: read again, not trusted.
    SLEEP_ROW.with(|d| {
        if let Some(d) = d {
            settingsrow::duration_set_minutes(d, sleeptimer::minutes(sleeptimer::Kind::Audiobook));
            settingsrow::duration_expanded(d, sleeptimer::enabled(sleeptimer::Kind::Audiobook));
            settingsrow::duration_repaint(d);
        }
    });
    let rewind_on = audiobook::rewind_enabled();
    if let Some(t) = REWIND_TOGGLE.get() {
        t.set_state(LV_STATE_CHECKED, rewind_on);
    }
    if let Some(p) = REWIND_PILLS_ROW.get() {
        p.hidden(!rewind_on);
    }
    let seconds = audiobook::rewind_seconds();
    for (k, p) in REWIND_PILL.get().into_iter().enumerate() {
        paint_choice(p, REWIND_VALUES[k] == seconds);
    }
}

/// A toggle whose choices are pills under it and go with it. Returns the
/// switch and the pills row.
fn build_toggle_pills(parent: Obj, title: &str, toggle_cb: fn(Event)) -> (Obj, Obj) {
    let card = Obj::new_obj(parent);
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

    let head = flat_row(card);
    head.flex_align(LV_FLEX_ALIGN_SPACE_BETWEEN, LV_FLEX_ALIGN_CENTER, LV_FLEX_ALIGN_CENTER);
    let name = Obj::label(head);
    name.text(&tr(title));
    name.add_style(&STYLE_TEXT, 0);
    name.style_text_font(font::ui24(), 0);
    let toggle = settingsrow::switch(head, Some(Box::new(toggle_cb)));

    // Wrapping: four pills and more are more than one line of this screen.
    let pills = flat_row(card);
    pills.style_pad_gap(10, 0);
    pills.flex_flow(LV_FLEX_FLOW_ROW_WRAP);
    pills.flex_align(LV_FLEX_ALIGN_START, LV_FLEX_ALIGN_CENTER, LV_FLEX_ALIGN_START);
    (toggle, pills)
}

fn flat_row(parent: Obj) -> Obj {
    let r = Obj::new_obj(parent);
    r.size(lv::pct(100), SIZE_CONTENT);
    r.style_bg_opa(OPA_TRANSP, 0);
    r.style_border_width(0, 0);
    r.style_pad_all(0, 0);
    r.scrollable(false);
    r.event_bubble(true);
    r.flex_flow(LV_FLEX_FLOW_ROW);
    r
}

fn make_pill(parent: Obj, text: &str, height: i32, pad: i32, f: lv::Font, cb: impl FnMut(Event) + 'static) -> Obj {
    let b = Obj::button(parent);
    b.size(SIZE_CONTENT, height);
    b.style_pad_hor(pad, 0);
    b.style_radius(RADIUS_CIRCLE, 0); // Adwaita pill button
    b.style_shadow_width(0, 0);
    b.style_border_width(0, 0);
    b.on(LV_EVENT_CLICKED, cb);
    let l = Obj::label(b);
    l.text(&tr(text));
    l.style_text_font(f, 0);
    l.center();
    b
}

fn build_settings_page(cfg: &GuiConfig) {
    let screen = screens::AUDIOBOOKSETTINGS.obj();
    let container = settingsrow::page(screen, cfg, "audiobooks");
    settingsrow::add(container, "change_controls", false, |_| {
        if let Some(s) = screens::AUDIOBOOKCONTROLS.get() {
            switcher::switch_screen(s);
        }
    });

    // What the player's progress bar stands for: the book, or the chapter.
    let (_, pills) = settingsrow::pills(container, "audiobook_show_duration");
    fn pick(_: Event, v: i32) {
        if switcher::back_drag_active() {
            return;
        }
        audiobook::set_duration_per_chapter(v != 0);
        config::main().save();
        refresh_settings_page();
    }
    let total = settingsrow::pill(pills, "audiobook_duration_total", 0, pick);
    let chapter = settingsrow::pill(pills, "audiobook_duration_chapter", 1, pick);
    DURATION_PILLS.set(Some((total, chapter)));

    let (_, stop) = settingsrow::toggle(container, "audiobook_stop_at_end_of_chapter", |e| {
        audiobook::set_stop_at_chapter_end(e.target().checked());
    });
    STOP_CHAPTER.set(Some(stop));

    // The music page's wheels; "end of chapter" is the switch above.
    let sleep = settingsrow::toggle_duration(
        container,
        "sleep_timer",
        Some(Box::new(|_| {
            let on = SLEEP_ROW.with(|d| d.as_ref().and_then(|d| d.toggle).is_some_and(Obj::checked));
            sleeptimer::set_enabled(sleeptimer::Kind::Audiobook, on);
            refresh_settings_page();
        })),
        Some(|_| {
            let m = SLEEP_ROW.with(|d| d.as_ref().map(settingsrow::duration_minutes));
            if let Some(m) = m {
                sleeptimer::set_minutes(sleeptimer::Kind::Audiobook, m);
            }
        }),
    );
    settingsrow::duration_set_minutes(&sleep, sleeptimer::minutes(sleeptimer::Kind::Audiobook));
    SLEEP_ROW.with(|d| *d = Some(sleep));

    let (toggle, pills) = build_toggle_pills(container, "audiobook_rewind_after_pause", |e| {
        audiobook::set_rewind_enabled(e.target().checked());
        refresh_settings_page();
    });
    REWIND_TOGGLE.set(Some(toggle));
    REWIND_PILLS_ROW.set(Some(pills));
    let mut rp = [None; 4];
    for (k, p) in rp.iter_mut().enumerate() {
        let v = REWIND_VALUES[k];
        *p = Some(make_pill(pills, REWIND_LABELS[k], 56, 18, font::ui22(), move |_| {
            if !switcher::back_drag_active() {
                audiobook::set_rewind_seconds(v);
                refresh_settings_page();
            }
        }));
    }
    REWIND_PILL.set(rp);

    // An action, not a page: it asks before it starts.
    settingsrow::action(container, "audiobook_scan_audiobooks_2", |_| {
        confirm::show(Some("audiobook_scan_audiobooks"), Some("audiobook_rescan_confirm_note"), Some("scan"), Some(Box::new(start_scan)));
    });
    // Said on the row: a scan finding nothing because the books are elsewhere
    // looks broken.
    let note = Obj::label(container);
    note.long_mode(LV_LABEL_LONG_MODE_WRAP);
    note.width(lv::pct(100));
    note.add_style(&STYLE_TEXT_DIM, 0);
    note.style_text_font(font::ui22(), 0);
    note.text(&tr("audiobook_folder_note"));

    refresh_settings_page();
    theme::register_refresh(refresh_settings_page);
    screen.on(LV_EVENT_SCREEN_LOADED, |_| refresh_settings_page());
    // And when the control centre switches the timer with the page under it.
    screen.on(LV_EVENT_REFRESH, |_| refresh_settings_page());
}

// ---------------------------------------------------------------------------
// Change controls: how far each transport button jumps. Two settings: back
// thirty to catch a sentence and forward ten over a pause are different moves.
// ---------------------------------------------------------------------------

const SKIP_VALUES: [i32; 3] = [audiobook::SKIP_SHORT, audiobook::SKIP_LONG, audiobook::SKIP_HUGE];
static BACK_CHOICE: Ui<[Option<Obj>; 3]> = Ui::new([None; 3]);
static FORWARD_CHOICE: Ui<[Option<Obj>; 3]> = Ui::new([None; 3]);

fn refresh_control_buttons() {
    let (back, forward) = (audiobook::skip_back(), audiobook::skip_forward());
    for k in 0..3 {
        paint_choice(BACK_CHOICE.get()[k], SKIP_VALUES[k] == back);
        paint_choice(FORWARD_CHOICE.get()[k], SKIP_VALUES[k] == forward);
    }
}

/// One card per button: its name, then its pills.
fn make_control_card(parent: Obj, title: &str) -> Obj {
    let card = Obj::new_obj(parent);
    card.width(lv::pct(100));
    card.height(SIZE_CONTENT);
    card.add_style(&STYLE_CARD, 0);
    card.style_radius(12, 0);
    card.style_border_width(0, 0);
    card.style_shadow_width(0, 0);
    card.style_pad_all(20, 0);
    card.style_pad_gap(18, 0);
    card.scrollable(false);
    card.event_bubble(true);
    card.flex_flow(LV_FLEX_FLOW_COLUMN);
    card.flex_align(LV_FLEX_ALIGN_START, LV_FLEX_ALIGN_START, LV_FLEX_ALIGN_START);
    let name = Obj::label(card);
    name.text(&tr(title));
    name.add_style(&STYLE_TEXT, 0);
    name.style_text_font(font::ui24(), 0);
    let row = flat_row(card);
    row.style_pad_gap(14, 0);
    row.flex_align(LV_FLEX_ALIGN_START, LV_FLEX_ALIGN_CENTER, LV_FLEX_ALIGN_CENTER);
    row
}

fn build_controls_page(cfg: &GuiConfig) {
    let screen = screens::AUDIOBOOKCONTROLS.obj();
    let container = settingsrow::page(screen, cfg, "change_controls");
    // Three across, tighter than a pair: -60 stays on the card.
    let choices = |row: Obj, labels: [&'static str; 3], set: fn(i32)| {
        let mut out = [None; 3];
        for (k, o) in out.iter_mut().enumerate() {
            let v = SKIP_VALUES[k];
            *o = Some(make_pill(row, labels[k], 64, 22, font::ui24(), move |_| {
                if !switcher::back_drag_active() {
                    set(v);
                    refresh_control_buttons();
                    player::refresh_now_playing(); // the button's glyph changes
                }
            }));
        }
        out
    };
    let back = make_control_card(container, "back_button");
    BACK_CHOICE.set(choices(back, ["-10", "-30", "-60"], audiobook::set_skip_back));
    let forward = make_control_card(container, "forward_button");
    FORWARD_CHOICE.set(choices(forward, ["+10", "+30", "+60"], audiobook::set_skip_forward));
    refresh_control_buttons();
    theme::register_refresh(refresh_control_buttons);
    screen.on(LV_EVENT_SCREEN_LOADED, |_| refresh_control_buttons());
}

// ---------------------------------------------------------------------------
// The scan page: the music scan's layout with its own icon and words
// ---------------------------------------------------------------------------

const SCAN_POLL_MS: u32 = 200;
static SCAN_COUNT: Ui<Option<Obj>> = Ui::new(None);
static SCAN_STATUS: Ui<Option<Obj>> = Ui::new(None);
static SCAN_OK: Ui<Option<Obj>> = Ui::new(None);
static SCAN_CANCEL: Ui<Option<Obj>> = Ui::new(None);
static SCAN_POLL: Ui<Option<Timer>> = Ui::new(None);
static SCAN_ROOT: UiRef<String> = UiRef::new(String::new());

fn scan_show_finished(found: i32) {
    SCAN_COUNT.obj().text(&found.to_string());
    SCAN_STATUS.obj().text(&tr(if found == 1 { "audiobook_found" } else { "audiobook_found_count" }));
    SCAN_CANCEL.obj().hidden(true);
    SCAN_OK.obj().hidden(false);
    power::hold_screen_on(false);
}

/// Back to the section; walking back through a finished scan would confuse.
fn scan_leave() {
    if let Some(s) = screens::AUDIOBOOKS.get() {
        switcher::switch_screen(s);
    }
    switcher::history_reset();
}

fn scan_begin() {
    SCAN_COUNT.obj().text("0");
    SCAN_STATUS.obj().text(&tr("audiobook_found_count"));
    SCAN_OK.obj().hidden(true);
    SCAN_CANCEL.obj().hidden(false);
    if !audiobookdb::scan_start(&SCAN_ROOT.with(|r| r.clone())) {
        SCAN_STATUS.obj().text(&tr("no_card_to_scan"));
        SCAN_CANCEL.obj().hidden(true);
        SCAN_OK.obj().hidden(false);
        return;
    }
    power::hold_screen_on(true);
    if let Some(t) = SCAN_POLL.get() {
        t.reset();
        t.resume();
    }
}

fn start_scan() {
    if let Some(s) = screens::AUDIOBOOKSCAN.get() {
        switcher::switch_screen(s);
    }
    scan_begin();
}

fn scan_button(screen: Obj, text: &str, colour: lv_color_t, cfg: &GuiConfig, cb: fn()) -> Obj {
    let b = Obj::button(screen);
    b.size(240, 68);
    b.align(LV_ALIGN_BOTTOM_MID, 0, -(cfg.padding * 2));
    b.add_style(&STYLE_CARD_PRESSED, LV_STATE_PRESSED);
    b.style_bg_color(colour, 0);
    b.style_bg_opa(OPA_COVER, 0);
    b.style_radius(RADIUS_CIRCLE, 0);
    b.style_shadow_width(0, 0);
    b.on(LV_EVENT_CLICKED, move |_| cb());
    let l = Obj::label(b);
    l.text(&tr(text));
    l.style_text_font(font::ui24(), 0);
    l.style_text_color(lv::WHITE, 0);
    l.center();
    b
}

fn build_scan_page(cfg: &GuiConfig) {
    // The folder, not the whole card: built once so the scan and the note
    // agree about where books live.
    SCAN_ROOT.with(|r| *r = format!("{}/{}", cfg.sd_root_path, audiobookdb::FOLDER));
    let screen = screens::AUDIOBOOKSCAN.obj();
    screen.add_style(&STYLE_SCREEN, 0);
    let title = settingsrow::title(screen, cfg, "scan_2");
    title.style_text_align(LV_TEXT_ALIGN_CENTER, 0);
    let top = settingsrow::content_top(cfg);

    let c = Obj::new_obj(screen);
    c.size(lv::pct(100), cfg.screen_height - top);
    c.align(LV_ALIGN_TOP_LEFT, 0, top);
    c.style_bg_opa(OPA_TRANSP, 0);
    c.style_border_width(0, 0);
    c.style_radius(0, 0);
    c.style_pad_all(cfg.padding, 0);
    c.style_pad_gap(10, 0);
    c.scrollable(false);
    c.flex_flow(LV_FLEX_FLOW_COLUMN);
    c.flex_align(LV_FLEX_ALIGN_CENTER, LV_FLEX_ALIGN_CENTER, LV_FLEX_ALIGN_CENTER);

    let book = Obj::image(c);
    book.src(&*ICON_BOOK_HEADPHONES);
    book.add_style(&STYLE_ICON, 0);
    book.style_image_recolor_opa(OPA_COVER, 0);
    book.style_pad_bottom(16, 0);

    let count = Obj::label(c);
    count.text("0");
    count.style_text_color(theme::theme().accent, 0);
    count.style_text_font(font::ui32(), 0);
    SCAN_COUNT.set(Some(count));
    let status = Obj::label(c);
    status.text(&tr("audiobook_found_count"));
    status.add_style(&STYLE_TEXT, 0);
    status.style_text_font(font::ui26(), 0);
    SCAN_STATUS.set(Some(status));

    SCAN_CANCEL.set(Some(scan_button(screen, "cancel", lv::rgb(210, 66, 58), cfg, || {
        audiobookdb::scan_stop();
        if let Some(t) = SCAN_POLL.get() {
            t.pause();
        }
        power::hold_screen_on(false);
        scan_leave();
    })));
    let ok = scan_button(screen, "ok", theme::theme().accent, cfg, scan_leave);
    ok.hidden(true);
    SCAN_OK.set(Some(ok));

    let t = Timer::new(SCAN_POLL_MS, |t| {
        let found = audiobookdb::scan_found();
        SCAN_COUNT.obj().text(&found.to_string());
        if audiobookdb::scan_running() {
            return;
        }
        t.pause();
        scan_show_finished(found);
    });
    t.pause();
    SCAN_POLL.set(Some(t));
}

pub fn init(cfg: &GuiConfig) {
    CONTENT_TOP.set(settingsrow::content_top(cfg));
    SCREEN_H.set(cfg.screen_height);
    build_section_page(cfg);
    build_books_page(cfg);
    build_names_page(cfg);
    build_settings_page(cfg);
    build_controls_page(cfg);
    build_scan_page(cfg);
}
