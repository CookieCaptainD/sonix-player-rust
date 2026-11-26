//! The bookmarks: two pages, the books that have any and one book's marks.
//!
//! Which books those are is worked out by walking the Ebook folder and asking
//! the bookmarks store about each, rather than by keeping a list: nothing has
//! to store a path, a book deleted from the card disappears on its own, and the
//! list can never name a book that is not there. The covers come in behind
//! through ebookcovers, as the shelf's do.

use super::{ebookcovers, ebookpage};
use crate::lv::{font, pct, sys::*, Event, Obj, Ui, UiRef, OPA_50, OPA_COVER, SIZE_CONTENT};
use crate::nowplaying::cover::CoverImage;
use crate::nowplaying::player;
use crate::shell::gui::GuiConfig;
use crate::shell::icons::ICON_EBOOK_COVER_SMALL;
use crate::shell::popover::{self, Item};
use crate::shell::theme::{self, STYLE_CARD, STYLE_CARD_PRESSED, STYLE_SCREEN, STYLE_TEXT, STYLE_TEXT_DIM};
use crate::shell::{settingsrow, switcher, toast};
use sonix_system::core::lang::tr;
use sonix_system::ebook::bookmarks;

const BOOKS_MAX: usize = 300;
/// The cover beside a row: two-to-three like a paperback, and tall enough to
/// be recognisable next to two lines of text.
const ROW_COVER_W: i32 = 56;
const ROW_COVER_H: i32 = 84;
const COVER_LOOKAHEAD: i32 = 720;

#[derive(Default)]
struct Entry {
    file: String,
    name: String,
    count: i32, // how many bookmarks
    row: Option<Obj>,
    image: Option<Obj>,
    label: Option<Obj>,
    /// Boxed: LVGL keeps a pointer to the descriptor inside it.
    cover: Option<Box<CoverImage>>,
}

#[derive(Default)]
struct Books {
    dir: String,
    entries: Vec<Entry>,
    token: u32,
}

static SCREEN: Ui<Option<Obj>> = Ui::new(None);
static BOOK_SCREEN: Ui<Option<Obj>> = Ui::new(None);
static BOOKS_LIST: Ui<Option<Obj>> = Ui::new(None);
static BOOKS_CONTAINER: Ui<Option<Obj>> = Ui::new(None); // the scroller
static BOOKS_EMPTY: Ui<Option<Obj>> = Ui::new(None);
static MARKS_LIST: Ui<Option<Obj>> = Ui::new(None);
static MARKS_TITLE: Ui<Option<Obj>> = Ui::new(None);
static SD_ROOT: UiRef<String> = UiRef::new(String::new());
static BOOKS: UiRef<Option<Books>> = UiRef::new(None);
/// Which book the second page shows: (path, name).
static OPEN_BOOK: UiRef<(String, String)> = UiRef::new((String::new(), String::new()));
/// From a long press until its release: LVGL sends CLICKED on release whether
/// or not a long press came first, which would open the book behind the menu.
static SWALLOW_NEXT_CLICK: Ui<bool> = Ui::new(false);

/// The books with bookmarks.
pub fn screen() -> Option<Obj> {
    SCREEN.get()
}

/// One book's marks.
pub fn book_screen() -> Option<Obj> {
    BOOK_SCREEN.get()
}

fn dragging() -> bool {
    player::sheet_drag_active() || switcher::back_drag_active()
}

// TEMPORARY until ebookreader lands: ebookreader::open_at(path, spine, block, offset).
fn reader_open_at(path: &str, spine: u32, block: u32, offset: u32) {
    eprintln!("ebook: reader not ported yet ({path} at {spine}/{block}/{offset})");
}

// --- one book's marks -------------------------------------------------------

fn mark_pick(index: i32) {
    if SWALLOW_NEXT_CLICK.replace(false) || dragging() {
        return;
    }
    let path = OPEN_BOOK.with(|b| b.0.clone());
    if let Some(bm) = bookmarks::get(&path, index) {
        reader_open_at(&path, bm.spine, bm.block, bm.offset);
    }
}

fn mark_long_pressed(e: Event, index: i32) {
    if dragging() {
        return;
    }
    SWALLOW_NEXT_CLICK.set(true);
    // The menu closes before its action runs: the action keeps the index.
    let item = Item::new("ebookmarks_delete_bookmark", move || {
        let path = OPEN_BOOK.with(|b| b.0.clone());
        if bookmarks::remove(&path, index) {
            toast::plain("ebookmarks_bookmark_deleted");
            build_marks();
        }
    });
    popover::show(e.current_target(), &[item]);
}

fn build_marks() {
    let Some(list) = MARKS_LIST.get() else { return };
    list.clean();
    let (path, name) = OPEN_BOOK.with(|b| b.clone());
    if let Some(t) = MARKS_TITLE.get() {
        t.text(&name);
    }
    for i in 0..bookmarks::count(&path) {
        let Some(bm) = bookmarks::get(&path, i) else { continue };

        let row = Obj::button(list);
        row.width(pct(100));
        row.height(SIZE_CONTENT);
        row.add_style(&STYLE_CARD, 0);
        row.add_style(&STYLE_CARD_PRESSED, LV_STATE_PRESSED);
        row.style_radius(12, 0);
        row.style_border_width(0, 0);
        row.style_shadow_width(0, 0);
        row.style_pad_all(18, 0);
        row.style_min_height(88, 0);
        row.flex_flow(LV_FLEX_FLOW_COLUMN);
        row.style_pad_row(6, 0);
        row.event_bubble(true);
        row.on(LV_EVENT_CLICKED, move |_| mark_pick(i));
        row.on(LV_EVENT_LONG_PRESSED, move |e| mark_long_pressed(e, i));

        // The line that was on screen makes the list readable as places rather
        // than numbers, so it goes first; a mark without one has the chapter.
        if !bm.text.is_empty() {
            let text = Obj::label(row);
            text.long_mode(LV_LABEL_LONG_MODE_WRAP);
            text.width(pct(100));
            text.text(&bm.text);
            text.add_style(&STYLE_TEXT, 0);
            text.style_text_font(font::ui20(), 0);
            text.event_bubble(true);
        }
        let where_ = Obj::label(row);
        where_.text(&format!("{} {}", tr("chapter"), bm.spine + 1));
        where_.add_style(&STYLE_TEXT_DIM, 0);
        where_.style_text_font(font::ui18(), 0);
        where_.event_bubble(true);
    }
}

// --- the books that have any ------------------------------------------------

fn open_book(index: usize) {
    if dragging() {
        return;
    }
    let picked = BOOKS.with(|b| {
        b.as_ref().and_then(|b| b.entries.get(index).map(|e| (format!("{}/{}", b.dir, e.file), e.name.clone())))
    });
    if let (Some(p), Some(s)) = (picked, BOOK_SCREEN.get()) {
        OPEN_BOOK.with(|b| *b = p);
        switcher::switch_screen(s);
    }
}

fn cover_ready(index: usize, title: &str, cover: Option<CoverImage>) {
    let Some((label, image)) = BOOKS.with(|b| b.as_ref().and_then(|b| b.entries.get(index)).map(|e| (e.label, e.image)))
    else {
        return;
    };
    if !title.is_empty() {
        BOOKS.with(|b| {
            if let Some(e) = b.as_mut().and_then(|b| b.entries.get_mut(index)) {
                e.name = title.to_string();
            }
        });
        if let Some(l) = label {
            l.text(title);
        }
    }
    let (Some(cover), Some(image)) = (cover, image) else { return };
    let boxed = Box::new(cover);
    let ptr: *const CoverImage = &*boxed;
    BOOKS.with(|b| {
        if let Some(e) = b.as_mut().and_then(|b| b.entries.get_mut(index)) {
            e.cover = Some(boxed);
        }
    });
    // SAFETY: the box is owned by the list and outlives the image object.
    image.src(unsafe { (*ptr).image() });
    image.hidden(false);
}

fn books_free() {
    if let Some(token) = BOOKS.with(|b| b.as_ref().map(|b| b.token)) {
        ebookcovers::stop(token);
    }
    if let Some(list) = BOOKS_LIST.get() {
        list.clean();
    }
    // The covers go after the objects that pointed at them.
    let old = BOOKS.with(Option::take);
    drop(old);
}

fn scan_folder() {
    let dir = format!("{}/Ebook", SD_ROOT.with(|r| r.clone()));
    let mut counts = Vec::new();
    let files = ebookpage::epub_files(&dir, BOOKS_MAX, |file| {
        // A book nobody has marked is not on this page.
        let n = bookmarks::count(&format!("{dir}/{file}"));
        if n > 0 {
            counts.push((file.to_string(), n));
        }
        n > 0
    });
    let entries = files
        .into_iter()
        .map(|(file, name)| {
            let count = counts.iter().find(|c| c.0 == file).map_or(0, |c| c.1);
            Entry { file, name, count, ..Default::default() }
        })
        .collect();
    BOOKS.with(|b| *b = Some(Books { dir, entries, token: 0 }));
}

fn count_text(count: i32) -> String {
    format!("{count} {}", tr(if count == 1 { "ebookmarks_bookmark_one" } else { "ebookmarks_bookmark_many" }))
}

fn build_rows() {
    let Some(list) = BOOKS_LIST.get() else { return };
    let rows: Vec<(String, i32)> =
        BOOKS.with(|b| b.iter().flat_map(|b| b.entries.iter().map(|e| (e.name.clone(), e.count))).collect());
    let mut built = Vec::with_capacity(rows.len());
    for (i, (name, count)) in rows.iter().enumerate() {
        let row = Obj::button(list);
        row.width(pct(100));
        row.height(SIZE_CONTENT);
        row.add_style(&STYLE_CARD, 0);
        row.add_style(&STYLE_CARD_PRESSED, LV_STATE_PRESSED);
        row.style_radius(12, 0);
        row.style_border_width(0, 0);
        row.style_shadow_width(0, 0);
        row.style_pad_all(14, 0);
        row.flex_flow(LV_FLEX_FLOW_ROW);
        row.flex_align(LV_FLEX_ALIGN_START, LV_FLEX_ALIGN_CENTER, LV_FLEX_ALIGN_CENTER);
        row.style_pad_column(14, 0);
        row.event_bubble(true);
        row.on(LV_EVENT_CLICKED, move |_| open_book(i));

        // The cover's place, held open whether or not one arrives: rows that
        // jump sideways as pictures land are worse than a grey rectangle.
        let plate = Obj::create(Some(row));
        plate.remove_style_all();
        plate.size(ROW_COVER_W, ROW_COVER_H);
        plate.style_bg_color(theme::theme().screen_bg, 0);
        plate.style_bg_opa(OPA_COVER, 0);
        plate.style_radius(6, 0);
        plate.scrollable(false);
        plate.event_bubble(true);

        let glyph = Obj::image(plate);
        glyph.src(&ICON_EBOOK_COVER_SMALL);
        glyph.center();
        glyph.style_image_recolor(theme::theme().text_secondary, 0);
        glyph.style_image_recolor_opa(OPA_COVER, 0);
        glyph.style_image_opa(OPA_50, 0);

        let image = Obj::image(plate);
        image.center();
        image.hidden(true);
        image.event_bubble(true);

        let column = Obj::create(Some(row));
        column.remove_style_all();
        column.height(SIZE_CONTENT);
        column.flex_grow(1);
        column.flex_flow(LV_FLEX_FLOW_COLUMN);
        column.style_pad_row(6, 0);
        column.scrollable(false);
        column.event_bubble(true);

        let label = Obj::label(column);
        label.long_mode(LV_LABEL_LONG_MODE_WRAP);
        label.width(pct(100));
        label.text(name);
        label.add_style(&STYLE_TEXT, 0);
        label.style_text_font(font::ui22(), 0);
        label.event_bubble(true);

        let n = Obj::label(column);
        n.text(&count_text(*count));
        n.add_style(&STYLE_TEXT_DIM, 0);
        n.style_text_font(font::ui18(), 0);
        n.event_bubble(true);

        built.push((row, image, label));
    }
    BOOKS.with(|b| {
        if let Some(b) = b.as_mut() {
            for (e, (row, image, label)) in b.entries.iter_mut().zip(built) {
                e.row = Some(row);
                e.image = Some(image);
                e.label = Some(label);
            }
        }
    });
}

fn want_visible_covers() {
    let Some(container) = BOOKS_CONTAINER.get() else { return };
    let Some((token, rows)) =
        BOOKS.with(|b| b.as_ref().map(|b| (b.token, b.entries.iter().map(|e| e.row).collect::<Vec<_>>())))
    else {
        return;
    };
    ebookcovers::want_visible(token, container, &rows, COVER_LOOKAHEAD);
}

fn covers_begin() {
    let Some((dir, files)) =
        BOOKS.with(|b| b.as_ref().map(|b| (b.dir.clone(), b.entries.iter().map(|e| e.file.clone()).collect::<Vec<_>>())))
    else {
        return;
    };
    if files.is_empty() {
        return;
    }
    let token = ebookcovers::start(&dir, &files, ROW_COVER_W, ROW_COVER_H, cover_ready);
    BOOKS.with(|b| {
        if let Some(b) = b.as_mut() {
            b.token = token;
        }
    });
    want_visible_covers();
}

/// Reads the Ebook folder again and shows the books that have bookmarks. What
/// the corner button on the shelf calls.
pub fn open() {
    if let Some(s) = SCREEN.get() {
        switcher::switch_screen(s);
    }
}

/// Built on arrival: coming back from one book's marks lands here too, and a
/// bookmark deleted in between has to be gone from the count.
fn books_loaded() {
    books_free();
    scan_folder();
    let any = BOOKS.with(|b| b.as_ref().is_some_and(|b| !b.entries.is_empty()));
    if let Some(n) = BOOKS_EMPTY.get() {
        n.hidden(any);
    }
    if any {
        build_rows();
        covers_begin();
    }
}

fn plain_list(parent: Obj) -> Obj {
    let l = Obj::create(Some(parent));
    l.remove_style_all();
    l.size(pct(100), SIZE_CONTENT);
    l.flex_flow(LV_FLEX_FLOW_COLUMN);
    l.style_pad_row(10, 0);
    l.scrollable(false);
    // One step at a time: a row hands the press to this, and this to the
    // container, where the swipe that goes back is watched.
    l.event_bubble(true);
    l
}

pub fn init(cfg: &GuiConfig) {
    SD_ROOT.with(|r| *r = cfg.sd_root_path.to_string());

    // --- the books
    let screen = Obj::screen();
    screen.add_style(&STYLE_SCREEN, 0);
    SCREEN.set(Some(screen));
    let container = settingsrow::page(screen, cfg, "bookmarks");
    BOOKS_CONTAINER.set(Some(container));
    container.on(LV_EVENT_SCROLL, |_| want_visible_covers());
    container.on(LV_EVENT_SCROLL_END, |_| want_visible_covers());
    container.style_pad_row(10, 0);
    BOOKS_LIST.set(Some(plain_list(container)));

    let empty = Obj::label(container);
    empty.long_mode(LV_LABEL_LONG_MODE_WRAP);
    empty.width(pct(100));
    empty.add_style(&STYLE_TEXT_DIM, 0);
    empty.style_text_font(font::ui20(), 0);
    empty.style_text_align(LV_TEXT_ALIGN_CENTER, 0);
    empty.text(&tr("ebookmarks_empty_note"));
    empty.hidden(true);
    BOOKS_EMPTY.set(Some(empty));

    screen.on(LV_EVENT_SCREEN_LOADED, |_| books_loaded());
    screen.on(LV_EVENT_SCREEN_UNLOADED, |_| books_free());
    switcher::attach_back_gesture(Some(screen));
    switcher::attach_back_gesture(Some(container));
    player::sheet_attach_drag(container, true);

    // --- one book's marks
    let book_screen = Obj::screen();
    book_screen.add_style(&STYLE_SCREEN, 0);
    BOOK_SCREEN.set(Some(book_screen));
    let book_container = settingsrow::page(book_screen, cfg, "bookmarks");
    book_container.style_pad_row(10, 0);
    // The heading names the book, so it is rewritten for each one.
    MARKS_TITLE.set(settingsrow::page_title(book_screen));
    MARKS_LIST.set(Some(plain_list(book_container)));

    // Built on arrival: coming back from the reader is an arrival too, and a
    // bookmark saved in between has to be in the list.
    book_screen.on(LV_EVENT_SCREEN_LOADED, |_| build_marks());
    switcher::attach_back_gesture(Some(book_screen));
    switcher::attach_back_gesture(Some(book_container));
    player::sheet_attach_drag(book_container, true);
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn smoke() {
        crate::testutil::with_lvgl(|| {
            use crate::testutil::{H, W};
            let cfg =
                GuiConfig { screen_width: W, screen_height: H, padding: 12, top_bar_height: 48, sd_root_path: "/nonexistent".into() };
            init(&cfg);
            screen().unwrap().send_event(LV_EVENT_SCREEN_LOADED, std::ptr::null_mut());
            assert!(!BOOKS_EMPTY.get().unwrap().is_hidden());
            book_screen().unwrap().send_event(LV_EVENT_SCREEN_LOADED, std::ptr::null_mut());
            assert_eq!(MARKS_LIST.get().unwrap().child_count(), 0);
            assert!(count_text(1).starts_with("1 "));
        });
    }
}
