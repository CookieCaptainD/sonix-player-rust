//! Audiobook bookmarks and summaries (audiobookextras.c): the books that have
//! bookmarks, one book's marks, one book's summary, and the player's hooks.

use crate::library::audiobooks;
use crate::lv::{self, font, sys::*, Event, Obj, Ui, UiRef, SIZE_CONTENT};
use crate::nowplaying::player;
use crate::shell::gui::GuiConfig;
use crate::shell::icons::*;
use crate::shell::popover::{self, Item};
use crate::shell::theme::{STYLE_CARD, STYLE_CARD_PRESSED, STYLE_SCREEN, STYLE_TEXT, STYLE_TEXT_DIM};
use crate::shell::{settingsrow, switcher, toast};
use sonix_system::core::lang::tr;
use sonix_system::library::audiobookdb::{self, Bookmark, BookmarkResult};
use sonix_system::playback::{audiobook, device_state};

static BOOKS_SCREEN: Ui<Option<Obj>> = Ui::new(None); // the books with bookmarks
static MARKS_SCREEN: Ui<Option<Obj>> = Ui::new(None); // one book's
static SUMMARY_SCREEN: Ui<Option<Obj>> = Ui::new(None); // one book's summary

static BOOKS_LIST: Ui<Option<Obj>> = Ui::new(None);
static BOOKS_EMPTY: Ui<Option<Obj>> = Ui::new(None);
static MARKS_LIST: Ui<Option<Obj>> = Ui::new(None);
static MARKS_TITLE: Ui<Option<Obj>> = Ui::new(None);
static MARKS_EMPTY: Ui<Option<Obj>> = Ui::new(None);
static SUMMARY_BOOK: Ui<Option<Obj>> = Ui::new(None);
static SUMMARY_AUTHOR: Ui<Option<Obj>> = Ui::new(None);
static SUMMARY_TEXT: Ui<Option<Obj>> = Ui::new(None);

/// The book the marks and summary pages are about: (path, title).
static OPEN: UiRef<(String, String)> = UiRef::new((String::new(), String::new()));
/// Opened from the player's menu: a mark picked is heard there, and the page
/// goes back to it.
static MARKS_FROM_PLAYER: Ui<bool> = Ui::new(false);

const MARKS_MAX: usize = 64;
static MARKS: UiRef<Vec<Bookmark>> = UiRef::new(Vec::new());
/// From a long press until its release: LVGL sends CLICKED after a long
/// press too, which would play the mark behind the menu that just opened.
static SWALLOW_NEXT_CLICK: Ui<bool> = Ui::new(false);
/// The listed books: (path, title).
static BOOKS: UiRef<Vec<(String, String)>> = UiRef::new(Vec::new());

fn format_clock(seconds: f64) -> String {
    let total = seconds.max(0.0) as i64;
    let (h, m, s) = (total / 3600, total % 3600 / 60, total % 60);
    if h > 0 {
        format!("{h}:{m:02}:{s:02}")
    } else {
        format!("{m}:{s:02}")
    }
}

fn dragging() -> bool {
    player::sheet_drag_active() || switcher::back_drag_active()
}

/// A card row in a column list, holding a column of labels.
fn make_card(parent: Obj) -> Obj {
    let row = Obj::button(parent);
    row.width(lv::pct(100));
    row.height(SIZE_CONTENT);
    row.add_style(&STYLE_CARD, 0);
    row.add_style(&STYLE_CARD_PRESSED, LV_STATE_PRESSED);
    row.style_radius(12, 0);
    row.style_border_width(0, 0);
    row.style_shadow_width(0, 0);
    row.style_pad_all(18, 0);
    row.style_min_height(88, 0);
    row.flex_flow(LV_FLEX_FLOW_COLUMN);
    row.flex_align(LV_FLEX_ALIGN_CENTER, LV_FLEX_ALIGN_START, LV_FLEX_ALIGN_START);
    row.style_pad_row(6, 0);
    row.event_bubble(true);
    row
}

fn card_line(row: Obj, text: &str, dim: bool) {
    let l = Obj::label(row);
    l.long_mode(LV_LABEL_LONG_MODE_WRAP);
    l.width(lv::pct(100));
    l.text(text);
    l.add_style(if dim { &STYLE_TEXT_DIM } else { &STYLE_TEXT }, 0);
    l.style_text_font(if dim { font::ui18() } else { font::ui22() }, 0);
    l.event_bubble(true);
}

fn empty_note(parent: Obj, key: &str) -> Obj {
    let l = Obj::label(parent);
    l.long_mode(LV_LABEL_LONG_MODE_WRAP);
    l.width(lv::pct(100));
    l.add_style(&STYLE_TEXT_DIM, 0);
    l.style_text_font(font::ui20(), 0);
    l.style_text_align(LV_TEXT_ALIGN_CENTER, 0);
    l.style_pad_top(60, 0);
    l.text(&tr(key));
    l.hidden(true);
    l
}

fn column_list(container: Obj) -> Obj {
    let list = Obj::new_obj(container);
    list.remove_style_all();
    list.size(lv::pct(100), SIZE_CONTENT);
    list.flex_flow(LV_FLEX_FLOW_COLUMN);
    list.style_pad_row(10, 0);
    list.scrollable(false);
    // A row hands the press here, this to the container, where the swipe
    // that goes back is watched.
    list.event_bubble(true);
    list
}

// ---------------------------------------------------------------------------
// One book's bookmarks
// ---------------------------------------------------------------------------

/// Heard where it was picked: a mark in the file playing is a seek, anything
/// else starts the book there.
fn mark_picked(index: usize) {
    if SWALLOW_NEXT_CLICK.replace(false) || dragging() {
        return;
    }
    let Some(mark) = MARKS.with(|m| m.get(index).cloned()) else { return };
    let book = OPEN.with(|o| o.0.clone());
    match audiobook::current_book() {
        Some((b, f)) if b == book && f == mark.file => {
            device_state::seek(mark.seconds);
            audiobook::note_position(mark.seconds, 0.0, true);
            player::refresh_now_playing();
        }
        _ => audiobooks::play_at(&book, &mark.file, mark.seconds),
    }
    if MARKS_FROM_PLAYER.get() {
        switcher::back(); // back to the player, where the jump is heard
    } else {
        player::sheet_open(true);
    }
}

fn mark_long_pressed(e: Event, index: usize) {
    if dragging() {
        return;
    }
    SWALLOW_NEXT_CLICK.set(true);
    // The menu closes before its action runs: the action keeps the index.
    let item = Item::new("ebookmarks_delete_bookmark", move || {
        let Some(id) = MARKS.with(|m| m.get(index).map(|b| b.id)) else { return };
        if audiobookdb::bookmark_remove(id) {
            toast::plain("ebookmarks_bookmark_deleted");
            build_marks();
        }
    });
    popover::show(e.current_target(), &[item]);
}

fn build_marks() {
    let list = MARKS_LIST.obj();
    list.clean();
    let (book, title) = OPEN.with(|o| o.clone());
    if let Some(t) = MARKS_TITLE.get() {
        t.text(&if title.is_empty() { tr("bookmarks") } else { title });
    }
    let mut marks = audiobookdb::bookmarks(&book);
    marks.truncate(MARKS_MAX);
    for (i, m) in marks.iter().enumerate() {
        let row = make_card(list);
        row.on(LV_EVENT_CLICKED, move |_| mark_picked(i));
        row.on(LV_EVENT_LONG_PRESSED, move |e| mark_long_pressed(e, i));
        // The chapter or part reads as a place; the time under it says where.
        let clock = format_clock(m.seconds);
        if m.label.is_empty() {
            card_line(row, &clock, false);
        } else {
            card_line(row, &m.label, false);
            card_line(row, &clock, true);
        }
    }
    MARKS_EMPTY.obj().hidden(!marks.is_empty());
    MARKS.with(|m| *m = marks);
}

/// The heading: the book's title, or the file's name for a book the index
/// has no row for.
fn remember_book(book: &str) {
    let title = audiobookdb::book_info(book)
        .map(|(t, _, _)| t)
        .filter(|t| !t.is_empty())
        .unwrap_or_else(|| book.rsplit('/').next().unwrap_or(book).to_owned());
    OPEN.with(|o| *o = (book.to_owned(), title));
}

// ---------------------------------------------------------------------------
// The books that have any
// ---------------------------------------------------------------------------

fn books_free() {
    if let Some(l) = BOOKS_LIST.get() {
        l.clean();
    }
    BOOKS.with(|b| b.clear());
}

/// Built on arrival: a book whose last mark went must be gone.
fn books_loaded() {
    books_free();
    let list = BOOKS_LIST.obj();
    let books = audiobookdb::bookmarked_books();
    for (i, (title, _, count)) in books.iter().enumerate() {
        let row = make_card(list);
        row.on(LV_EVENT_CLICKED, move |_| {
            if dragging() {
                return;
            }
            let Some(b) = BOOKS.with(|b| b.get(i).cloned()) else { return };
            OPEN.with(|o| *o = b);
            MARKS_FROM_PLAYER.set(false);
            if let Some(s) = MARKS_SCREEN.get() {
                switcher::switch_screen(s);
            }
        });
        card_line(row, title, false);
        let unit = tr(if *count == 1 { "ebookmarks_bookmark_one" } else { "ebookmarks_bookmark_many" });
        card_line(row, &format!("{count} {unit}"), true);
    }
    BOOKS_EMPTY.obj().hidden(!books.is_empty());
    BOOKS.with(|b| *b = books.into_iter().map(|(t, p, _)| (p, t)).collect());
}

pub fn open_bookmarks() {
    if let Some(s) = BOOKS_SCREEN.get() {
        switcher::switch_screen(s);
    }
}

// ---------------------------------------------------------------------------
// The summary
// ---------------------------------------------------------------------------

fn summary_fill() {
    let (book, open_title) = OPEN.with(|o| o.clone());
    let (title, author, summary) = audiobookdb::book_info(&book).unwrap_or_default();
    SUMMARY_BOOK.obj().text(if title.is_empty() { &open_title } else { &title });
    let a = SUMMARY_AUTHOR.obj();
    a.text(&author);
    a.hidden(author.is_empty());
    let t = SUMMARY_TEXT.obj();
    match summary {
        Some(s) => {
            t.text(&s);
            t.remove_style(Some(&STYLE_TEXT_DIM), 0);
            t.add_style(&STYLE_TEXT, 0);
        }
        // A book scanned before summaries were read has none yet.
        None => {
            t.text(&tr("audiobook_summary_empty"));
            t.remove_style(Some(&STYLE_TEXT), 0);
            t.add_style(&STYLE_TEXT_DIM, 0);
        }
    }
}

// ---------------------------------------------------------------------------
// From the player
// ---------------------------------------------------------------------------

pub fn add_bookmark() {
    let Some((book, file)) = audiobook::current_book() else { return };
    let seconds = device_state::get().progress_current_secs;
    let label = audiobook::place_label(seconds);
    match audiobookdb::bookmark_add(&book, &file, seconds, &label) {
        BookmarkResult::Saved => toast::glyph(&ICON_BOOKMARK_CHECK, "ebookreader_bookmark_saved"),
        BookmarkResult::Full => toast::error("audiobook_bookmarks_full"),
        BookmarkResult::Failed => toast::error("audiobook_bookmark_failed"),
    }
}

fn open_from_player(screen: &Ui<Option<Obj>>) {
    let Some((book, _)) = audiobook::current_book() else { return };
    remember_book(&book);
    player::sheet_close(false);
    let Some(s) = screen.get() else { return };
    switcher::switch_screen(s);
    switcher::set_player_return(Some(s));
}

pub fn open_current_bookmarks() {
    MARKS_FROM_PLAYER.set(true);
    open_from_player(&MARKS_SCREEN);
}

pub fn open_current_summary() {
    open_from_player(&SUMMARY_SCREEN);
}

// ---------------------------------------------------------------------------

fn page(cfg: &GuiConfig, slot: &Ui<Option<Obj>>, title: &str, row_gap: i32) -> (Obj, Obj) {
    let screen = Obj::screen();
    screen.add_style(&STYLE_SCREEN, 0);
    let container = settingsrow::page(screen, cfg, title);
    container.style_pad_row(row_gap, 0);
    slot.set(Some(screen));
    (screen, container)
}

fn wrap(parent: Obj, f: lv::Font, dim: bool) -> Obj {
    let l = Obj::label(parent);
    l.long_mode(LV_LABEL_LONG_MODE_WRAP);
    l.width(lv::pct(100));
    l.add_style(if dim { &STYLE_TEXT_DIM } else { &STYLE_TEXT }, 0);
    l.style_text_font(f, 0);
    l
}

pub fn init(cfg: &GuiConfig) {
    // The books that have bookmarks.
    let (screen, container) = page(cfg, &BOOKS_SCREEN, "bookmarks", 10);
    BOOKS_LIST.set(Some(column_list(container)));
    BOOKS_EMPTY.set(Some(empty_note(container, "audiobook_bookmarks_empty")));
    screen.on(LV_EVENT_SCREEN_LOADED, |_| books_loaded());
    screen.on(LV_EVENT_SCREEN_UNLOADED, |_| books_free());
    switcher::attach_back_gesture(Some(screen));
    switcher::attach_back_gesture(Some(container));
    player::sheet_attach_drag(container, true);

    // One book's. The heading names the book, rewritten on every opening.
    let (screen, container) = page(cfg, &MARKS_SCREEN, "bookmarks", 10);
    MARKS_TITLE.set(settingsrow::page_title(screen));
    MARKS_LIST.set(Some(column_list(container)));
    MARKS_EMPTY.set(Some(empty_note(container, "audiobook_bookmarks_empty")));
    // Built on arrival: a mark added from the player in between must show.
    screen.on(LV_EVENT_SCREEN_LOADED, |_| build_marks());
    screen.on(LV_EVENT_SCREEN_UNLOADED, |_| {
        if let Some(l) = MARKS_LIST.get() {
            l.clean();
        }
        MARKS.with(|m| m.clear());
    });
    // No player-sheet swipe: the page is often reached from the player.
    switcher::attach_back_gesture(Some(screen));
    switcher::attach_back_gesture(Some(container));

    // The summary.
    let (screen, container) = page(cfg, &SUMMARY_SCREEN, "audiobook_summary", 8);
    SUMMARY_BOOK.set(Some(wrap(container, font::ui24(), false)));
    SUMMARY_AUTHOR.set(Some(wrap(container, font::ui20(), true)));
    let text = wrap(container, font::ui20(), false);
    text.style_text_line_space(4, 0);
    text.style_pad_top(12, 0);
    text.event_bubble(true);
    SUMMARY_TEXT.set(Some(text));
    screen.on(LV_EVENT_SCREEN_LOADED, |_| {
        summary_fill();
        if let Some(p) = SUMMARY_TEXT.get().and_then(Obj::parent) {
            p.scroll_to_y(0, false);
        }
    });
    // Kilobytes of text in a label: let go when the page is left.
    screen.on(LV_EVENT_SCREEN_UNLOADED, |_| SUMMARY_TEXT.obj().text(""));
    switcher::attach_back_gesture(Some(screen));
    switcher::attach_back_gesture(Some(container));
}

#[cfg(test)]
mod tests {
    #[test]
    fn clock() {
        assert_eq!(super::format_clock(59.9), "0:59");
        assert_eq!(super::format_clock(7322.0), "2:02:02");
    }
}
