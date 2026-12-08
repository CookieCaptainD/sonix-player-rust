//! The e-book reader (ebookreader.c): one page of a book at a time, the
//! gestures that turn it, and the menu a long press brings up.
//!
//! The chapter is in memory as blocks of styled text (sonix_system::ebook); a
//! page is however many of those fit on the screen, and only that page exists
//! as LVGL objects. Turning lays out the next one and throws the old away, so
//! a chapter of four hundred paragraphs costs one screenful of objects.
//!
//! What is remembered between pages is a position, not a picture: which block
//! and how far into it. It survives a font-size change and is what goes to the
//! config so the book opens where it was left.
//!
//! The open book lives in BOOK and is taken out for the length of each piece of
//! work (`with_book`), so no borrow is held while LVGL runs: an event LVGL sends
//! meanwhile finds no book and leaves things alone, as the C did with `!book`.

mod layout;
pub(crate) mod logic;
mod menu;
#[cfg(test)]
mod tests;

use crate::ebook::ebookbar::{self, BarOption, BarState, EbookBar};
use crate::ebook::ebookfonts;
use crate::lv::{self, sys::*, Anim, Font, Obj, Timer, Ui, UiRef};
use crate::shell::gui::{self, GuiConfig};
use crate::shell::icons::ICON_BOOKMARK_CHECK;
use crate::shell::{switcher, toast, topbar};
use logic::Pos;
use sonix_system::core::config;
use sonix_system::device::power;
use sonix_system::ebook::{bookmarks, Book};
use std::ffi::c_void;

const READER_MARGIN_MIN: i32 = 8;
const READER_MARGIN_MAX: i32 = 40;
const READER_SIZE_MIN: i32 = 14;
const READER_SIZE_MAX: i32 = 50;
const READER_LINE_MIN: i32 = 0; // extra pixels between lines
const READER_LINE_MAX: i32 = 16;
/// Word spacing, in thin spaces added after every space (see widen_spaces).
const READER_WORD_MIN: i32 = 0;
const READER_WORD_MAX: i32 = 6;

/// Page starts remembered so going back a page does not mean laying the
/// chapter out again from its beginning. More than any chapter has.
const PAGE_STACK_MAX: usize = 512;

// The three ways a book can be lit. The publisher's colours are ignored on
// purpose: a book should look like the rest of the player.
const THEME_LIGHT: i32 = 0;
const THEME_SEPIA: i32 = 1;
const THEME_DARK: i32 = 2;

// How a page gives way to the next one.
//   INSTANT   the new page is simply there: one layout, one redraw.
//   SLIDE     the old page leaves and the new one arrives with it, in both
//             directions; two pages are laid out and drawn for its length.
//   VERTICAL  no pages: the whole chapter is one list and it scrolls.
const TURN_INSTANT: i32 = 0;
const TURN_SLIDE: i32 = 1;
const TURN_VERTICAL: i32 = 2;

/// Short enough not to be waited for, long enough to say which way it went.
const TURN_ANIM_MS: u32 = 220;

/// How long one tick of the page count may take; in practice a page a tick.
const COUNT_SLICE_MS: u32 = 8;

const NOT_A_BLOCK: usize = usize::MAX;

static SCREEN: Ui<Option<Obj>> = Ui::new(None);
static SCREEN_W: Ui<i32> = Ui::new(480);
static SCREEN_H: Ui<i32> = Ui::new(720);
static SD_ROOT: UiRef<String> = UiRef::new(String::new());

static BOOK: UiRef<Option<Book>> = UiRef::new(None);
// Two boxes: the slide needs the page it leaves and the one it arrives at on
// screen together. PAGE_BOX is always the one being read; PAGE_SPARE is empty
// and parked off-screen between turns.
static PAGE_BOX: Ui<Option<Obj>> = Ui::new(None);
static PAGE_SPARE: Ui<Option<Obj>> = Ui::new(None);
static TURNING: Ui<bool> = Ui::new(false); // a slide runs: gestures wait
static BAR: Ui<Option<EbookBar>> = Ui::new(None);

// Where the page on screen starts, the trail of the ones before it, and where
// the next one starts (worked out while laying this one out).
static PAGE: Ui<Pos> = Ui::new(Pos::new(0, 0));
static PAGE_STACK: UiRef<Vec<Pos>> = UiRef::new(Vec::new());
static NEXT: Ui<Pos> = Ui::new(Pos::new(0, 0));
static AT_CHAPTER_END: Ui<bool> = Ui::new(false);

// Which page of the chapter is on screen, from one; zero when nobody knows (the
// reader arrived without walking there). It cannot be remembered between
// visits -- how a chapter falls into pages depends on font, spacing, margins --
// so it is counted while reading or by the walk below.
static PAGE_NUMBER: Ui<i32> = Ui::new(0);
// And the pages of the book before this chapter, so the strip shows the page of
// the BOOK: guessed on arrival, then moved by pages really counted.
static PAGES_BEFORE: Ui<i32> = Ui::new(0);

// The settings, read from the config once a book opens.
static OPT_SIZE: Ui<i32> = Ui::new(20);
static OPT_LINE: Ui<i32> = Ui::new(4);
static OPT_MARGIN: Ui<i32> = Ui::new(20);
static OPT_WORD: Ui<i32> = Ui::new(0);
static OPT_THEME: Ui<i32> = Ui::new(THEME_LIGHT);
static OPT_TURN: Ui<i32> = Ui::new(TURN_INSTANT);

/// The book open is set in vertical columns.
static TATEGAKI: Ui<bool> = Ui::new(false);
/// The narrow space widen_spaces() adds, chosen per book by what the face has.
static GAP: Ui<&'static [u8]> = Ui::new(logic::THIN_SPACE);

// Where the next open should land when it is not where the reading was left:
// set by open_at() and consumed by the open it belongs to.
static WANT: Ui<Option<(u32, u32, u32)>> = Ui::new(None);

// ---------------------------------------------------------------------------
// the book
// ---------------------------------------------------------------------------

/// `f` with the open book, taken out of BOOK for the duration (see the module
/// docs). None when no book is open -- or when called from inside another.
fn with_book<R>(f: impl FnOnce(&mut Book) -> R) -> Option<R> {
    let mut b = BOOK.with(Option::take)?;
    let r = f(&mut b);
    BOOK.with(|s| {
        if s.is_none() {
            *s = Some(b);
        }
    });
    Some(r)
}

fn book_open() -> bool {
    BOOK.with(|b| b.is_some())
}

fn page_box() -> Obj {
    PAGE_BOX.obj()
}

fn page_spare() -> Obj {
    PAGE_SPARE.obj()
}

/// The strip along the bottom plus the gap that keeps the last line off it. Not
/// a constant: a strip with nothing on it reserves no room.
fn bar_space() -> i32 {
    ebookbar::height() + 6
}

/// The way pages turn, except that a vertical book is never one scrolling
/// list: its columns run sideways.
fn turn_mode() -> i32 {
    if TATEGAKI.get() && OPT_TURN.get() == TURN_VERTICAL {
        TURN_INSTANT
    } else {
        OPT_TURN.get()
    }
}

// ---------------------------------------------------------------------------
// the look
// ---------------------------------------------------------------------------

fn paper_colour() -> lv_color_t {
    match OPT_THEME.get() {
        THEME_SEPIA => lv::hex(0xF3E9D2),
        THEME_DARK => lv::hex(0x14140F),
        _ => lv::hex(0xFBFBF8),
    }
}

fn ink_colour() -> lv_color_t {
    match OPT_THEME.get() {
        THEME_SEPIA => lv::hex(0x40352A),
        THEME_DARK => lv::hex(0xC8C6BE),
        _ => lv::hex(0x1A1A18),
    }
}

fn apply_colours(bk: &mut Book) {
    let Some(s) = SCREEN.get() else { return };
    s.style_bg_color(paper_colour(), 0);
    s.style_bg_opa(lv::OPA_COVER, 0);
    update_status(bk);
}

/// U+2009 when the face has it, else U+00A0: a face without a thin space would
/// draw the missing-glyph box after every word.
fn choose_word_gap() {
    let face = ebookfonts::face(false, false);
    let mut dsc: lv_font_glyph_dsc_t = unsafe { std::mem::zeroed() };
    let thin = !face.0.is_null() && unsafe { lv_font_get_glyph_dsc(face.0, &mut dsc, 0x2009, 0) };
    GAP.set(if thin { logic::THIN_SPACE } else { logic::NBSP_SPACE });
}

// ---------------------------------------------------------------------------
// where the reading was left
// ---------------------------------------------------------------------------

fn position_save(bk: &Book) {
    let key = logic::position_key(bk.path());
    let p = PAGE.get();
    let value = format!("{}:{}:{}", bk.chapter_index(), p.block, p.offset);
    let mut c = config::ebook();
    c.set("ebook", &key, &value);
    c.save();
}

fn position_load(path: &str) -> (u32, u32, u32) {
    let key = logic::position_key(path);
    let c = config::ebook();
    logic::parse_position(c.get_or("ebook", &key, "")).unwrap_or((0, 0, 0))
}

// ---------------------------------------------------------------------------
// counting the chapter's pages
//
// After arriving somewhere without turning the pages to get there, the only
// way to know which page of the chapter this is, is to lay the chapter out from
// its beginning. Done in one go that held the screen for seconds, so it is done
// a page at a time from a timer, in a box of its own off screen, while the page
// is already there to be read. The walk also records where every page begins,
// which is what turning back needs after such an arrival.
// ---------------------------------------------------------------------------

static COUNT_BOX: Ui<Option<Obj>> = Ui::new(None);
static COUNT_TIMER: Ui<Option<Timer>> = Ui::new(None);
static WALK_STARTS: UiRef<Vec<Pos>> = UiRef::new(Vec::new());
static WALK_NEXT: Ui<Pos> = Ui::new(Pos::new(0, 0)); // where the next one begins
static WALK_DONE: Ui<bool> = Ui::new(false); // the chapter ran out, or the record is full
static WALK_WANTED: Ui<bool> = Ui::new(false); // the strip is waiting for the number

/// Forgets the count: what it counted stopped being true.
fn walk_reset() {
    WALK_STARTS.with(Vec::clear);
    WALK_NEXT.set(Pos::default());
    WALK_DONE.set(false);
    WALK_WANTED.set(false);
    if let Some(t) = COUNT_TIMER.get() {
        t.pause();
    }
    if let Some(b) = COUNT_BOX.get() {
        b.clean();
    }
}

/// Lays out one more page and records where it began.
fn walk_page(bk: &mut Book) {
    if WALK_DONE.get() {
        return;
    }
    let at = WALK_NEXT.get();
    let full = WALK_STARTS.with(|w| {
        if w.len() >= PAGE_STACK_MAX {
            return true;
        }
        w.push(at);
        false
    });
    if full {
        WALK_DONE.set(true);
        return;
    }
    let (end, ended) = layout::lay_out(COUNT_BOX.obj(), bk, at);
    WALK_NEXT.set(end);
    if ended {
        WALK_DONE.set(true);
    }
}

/// Puts the pages the walk found before the first entry of the trail (or the
/// page on screen) in front of the trail, so turning back goes through them.
fn walk_fill_trail() {
    let walk = WALK_STARTS.with(|w| w.clone());
    PAGE_STACK.with(|st| {
        let first = st.first().copied().unwrap_or(PAGE.get());
        let before = logic::starts_before(&walk, first, false).min(PAGE_STACK_MAX - st.len().min(PAGE_STACK_MAX));
        st.splice(0..0, walk[..before].iter().copied());
    });
}

fn count_tick() {
    // Not while a page slides: the tick would take its frames.
    if TURNING.get() {
        return;
    }
    with_book(|bk| {
        let started = unsafe { lv_tick_get() };
        loop {
            walk_page(bk);
            if WALK_DONE.get() || unsafe { lv_tick_elaps(started) } >= COUNT_SLICE_MS {
                break;
            }
        }
        COUNT_BOX.obj().clean();
        if !WALK_DONE.get() {
            return;
        }
        if let Some(t) = COUNT_TIMER.get() {
            t.pause();
        }
        walk_fill_trail();
        if WALK_WANTED.replace(false) {
            let n = WALK_STARTS.with(|w| logic::starts_before(w, PAGE.get(), true)) as i32;
            PAGE_NUMBER.set(n.max(1));
            anchor_pages_before(bk, WALK_STARTS.with(|w| w.len()) as i32);
            update_status(bk);
        }
    });
}

/// The trail behind the page on screen when there is none: whatever the count
/// has not reached yet is walked now, as far as this page.
fn walk_to_page_on_screen(bk: &mut Book) {
    while !WALK_DONE.get() && WALK_NEXT.get() < PAGE.get() {
        walk_page(bk);
    }
    COUNT_BOX.obj().clean();
    walk_fill_trail();
}

/// The pages of the book before this chapter, guessed once on arrival from how
/// densely this chapter fills its pages; counting for real would mean laying
/// out every earlier chapter, and the reader holds one at a time.
fn anchor_pages_before(bk: &mut Book, pages_in_chapter: i32) {
    let chapter = bk.chapter_index();
    let before = bk.weight_before(chapter);
    let mine = bk.chapter_weight(chapter);
    PAGES_BEFORE.set(logic::pages_before_guess(before, mine, pages_in_chapter));
}

/// The strip along the bottom; what is on it is the reader's choice.
fn update_status(bk: &mut Book) {
    let Some(bar) = BAR.get() else { return };
    let blocks = layout::block_count(bk);
    let chapter = bk.chapter_index();
    let chapter_percent = if blocks > 0 { (PAGE.get().block as u64 * 100 / blocks as u64) as i32 } else { 0 };
    let (total, before, mine) = (bk.book_weight(), bk.weight_before(chapter), bk.chapter_weight(chapter));
    let page = PAGE_NUMBER.get();
    let state = BarState {
        chapter,
        chapters: bk.spine_count(),
        book_percent: logic::book_percent(total, before, mine, chapter, bk.spine_count(), chapter_percent),
        chapter_percent,
        // The page of the BOOK, which is what a page number means to a reader.
        page: if page > 0 { PAGES_BEFORE.get() + page } else { 0 },
        ink: ink_colour(),
    };
    bar.refresh(&state);
}

/// The page number goes unknown (a position restored, a bookmark followed, a
/// chapter picked, the size changed): the count starts again from the top of
/// the chapter and puts the number on the strip when done.
fn page_number_recount() {
    PAGE_NUMBER.set(0);
    PAGES_BEFORE.set(0);
    walk_reset();
    if !ebookbar::option(BarOption::Page) || turn_mode() == TURN_VERTICAL {
        return;
    }
    WALK_WANTED.set(true);
    if let Some(t) = COUNT_TIMER.get() {
        t.resume();
    }
}

fn render_page(bk: &mut Book) {
    let (next, ended) = layout::lay_out(page_box(), bk, PAGE.get());
    NEXT.set(next);
    AT_CHAPTER_END.set(ended);
    update_status(bk);
    apply_colours(bk);
}

// ---------------------------------------------------------------------------
// the chapter as one scrolling list
//
// Every block at once and LVGL scrolls it: about a kilobyte of objects per
// block for as long as the chapter is open. The chapter boundary is a button,
// not a gesture: scrolling past the end to arrive elsewhere either fires when
// it should not or refuses when it should.
// ---------------------------------------------------------------------------

fn step_chapter(step: i32) {
    with_book(|bk| {
        let index = bk.chapter_index();
        if step < 0 && index > 0 {
            load_chapter(bk, index - 1, Pos::default());
        } else if step > 0 && index + 1 < bk.spine_count() {
            load_chapter(bk, index + 1, Pos::default());
        }
    });
}

fn chapter_button(parent: Obj, tag: &str, step: i32) {
    let btn = Obj::button(parent);
    btn.width(lv::pct(100));
    btn.height(72);
    layout::set_block_index(btn, NOT_A_BLOCK);
    btn.style_bg_color(ink_colour(), 0);
    btn.style_bg_opa(lv::OPA_10, 0);
    btn.style_radius(12, 0);
    btn.style_border_width(0, 0);
    btn.style_shadow_width(0, 0);
    unsafe {
        lv_obj_set_style_margin_top(btn.raw(), 10, 0);
        lv_obj_set_style_margin_bottom(btn.raw(), 10, 0);
    }
    // Later: the list this button sits in is rebuilt by what it starts.
    if step < 0 {
        btn.on(LV_EVENT_CLICKED, |_| lv::async_call(|| step_chapter(-1)));
    } else {
        btn.on(LV_EVENT_CLICKED, |_| lv::async_call(|| step_chapter(1)));
    }
    let label = Obj::label(btn);
    label.text(&sonix_system::core::lang::tr(tag));
    label.style_text_color(ink_colour(), 0);
    label.style_text_font(lv::font::ui20(), 0);
    label.center();
}

fn render_vertical(bk: &mut Book) {
    let pb = page_box();
    pb.clean();
    let width = SCREEN_W.get() - 2 * OPT_MARGIN.get();
    let count = layout::block_count(bk);
    if bk.chapter_index() > 0 {
        chapter_button(pb, "ebookreader_previous_chapter", -1);
    }
    let wanted = PAGE.get().block;
    let mut first_wanted = None;
    for i in 0..count {
        let Some(b) = bk.chapter().and_then(|c| c.blocks.get(i as usize).copied()) else { break };
        let Some((obj, _)) = layout::build_block(pb, bk, &b, 0, u32::MAX, width) else { continue };
        // Which block each object is, so a scroll turns back into a position.
        layout::set_block_index(obj, i as usize);
        if i == wanted {
            first_wanted = Some(obj);
        }
    }
    if bk.chapter_index() + 1 < bk.spine_count() {
        chapter_button(pb, "ebookreader_next_chapter", 1);
    }
    apply_colours(bk);
    pb.update_layout();
    // To the TOP of that block, not merely into view: scroll_to_view puts it at
    // the bottom, and the topmost block -- an earlier one -- would be written
    // back as the reading position.
    let top = first_wanted.map_or(0, |o| o.get_y().max(0));
    pb.scroll_to_y(top, false);
    update_status(bk);
}

/// The topmost block still on screen: the reading position of the list.
fn vertical_scrolled(_: lv::Event) {
    if turn_mode() != TURN_VERTICAL {
        return;
    }
    with_book(|bk| {
        let pb = page_box();
        let top = pb.scroll_y();
        for child in pb.children() {
            let index = child.user_data() as usize;
            if index == NOT_A_BLOCK {
                continue;
            }
            if child.get_y() + child.get_height() > top {
                PAGE.set(Pos::new(index as u32, 0));
                break;
            }
        }
        update_status(bk);
        position_save(bk);
    });
}

// ---------------------------------------------------------------------------
// turning the pages
// ---------------------------------------------------------------------------

fn show_page(bk: &mut Book) {
    if turn_mode() == TURN_VERTICAL {
        render_vertical(bk);
    } else {
        render_page(bk);
    }
}

/// `direction` as in present(): a chapter reached by reading on slides like
/// any page, one picked from the list simply appears.
fn load_chapter_dir(bk: &mut Book, spine: u32, at: Pos, direction: i32) -> bool {
    // Read on into the next chapter: the page left was its chapter's last, so
    // its number is how many pages that chapter had and the sum carries over
    // exactly. Worked out before the old chapter is thrown away.
    let carry = direction > 0 && at == Pos::default() && PAGE_NUMBER.get() > 0;
    let carried = PAGES_BEFORE.get() + PAGE_NUMBER.get();

    walk_reset(); // it was counting the chapter being left
    if !bk.open_chapter(spine) {
        return false;
    }
    PAGE.set(at);
    PAGE_STACK.with(Vec::clear);
    if carry {
        PAGES_BEFORE.set(carried);
        PAGE_NUMBER.set(1);
    } else {
        page_number_recount();
    }
    present(bk, direction);
    position_save(bk);
    true
}

fn load_chapter(bk: &mut Book, spine: u32, at: Pos) -> bool {
    load_chapter_dir(bk, spine, at, 0)
}

/// Opens `spine` at its last page. Where that begins cannot be remembered (it
/// depends on settings the reader can change), so the chapter is laid out page
/// by page in the spare box until it runs out, keeping the trail on the way so
/// backing up again walks page by page instead of jumping to the top.
fn load_chapter_at_end(bk: &mut Book, spine: u32) -> bool {
    walk_reset();
    if !bk.open_chapter(spine) {
        return false;
    }
    let mut trail = Vec::new();
    let mut at = Pos::default();
    loop {
        let (end, ended) = layout::lay_out(page_spare(), bk, at);
        if ended {
            break; // this page reached the end: it is the last one
        }
        if trail.len() < PAGE_STACK_MAX {
            trail.push(at);
        }
        at = end;
    }
    page_spare().clean();
    let depth = trail.len() as i32;
    PAGE_STACK.with(|s| *s = trail);

    // The walk counted the pages, so the last one's number is known; and what
    // lies before this chapter is what lay before the one left, less this one.
    if ebookbar::option(BarOption::Page) && turn_mode() != TURN_VERTICAL {
        PAGE_NUMBER.set(depth + 1);
        PAGES_BEFORE.set(PAGES_BEFORE.get() - (depth + 1));
        if PAGES_BEFORE.get() < 0 {
            // Nothing to subtract from: anchored here instead.
            anchor_pages_before(bk, depth + 1);
        }
    } else {
        PAGE_NUMBER.set(0);
        PAGES_BEFORE.set(0);
    }
    PAGE.set(at);
    present(bk, -1);
    position_save(bk);
    true
}

/// The end of a slide: the page that left is emptied (not deleted: the next
/// turn wants a box to build in) and parked.
unsafe extern "C" fn slide_done(_: *mut lv_anim_t) {
    let spare = page_spare();
    spare.clean();
    spare.x(SCREEN_W.get());
    TURNING.set(false);
}

unsafe extern "C" fn anim_x(var: *mut c_void, v: i32) {
    lv_obj_set_x(var.cast(), v);
}

fn slide_in(mut direction: i32) {
    // The arriving page is laid out in the spare; from here it is two objects
    // moving. Forward comes from the right -- from the left in a vertical
    // book, which is read towards the left.
    if TATEGAKI.get() {
        direction = -direction;
    }
    let width = SCREEN_W.get();
    let leaving = page_box();
    let arriving = page_spare();
    arriving.x(if direction > 0 { width } else { -width });
    PAGE_BOX.set(Some(arriving));
    PAGE_SPARE.set(Some(leaving));
    TURNING.set(true);

    Anim::new(leaving, anim_x)
        .values(0, if direction > 0 { -width } else { width })
        .duration(TURN_ANIM_MS)
        .path(lv_anim_path_ease_out)
        .start();
    // The tidying hangs off the arriving page only; off both it would run twice.
    Anim::new(arriving, anim_x)
        .values(if direction > 0 { width } else { -width }, 0)
        .duration(TURN_ANIM_MS)
        .path(lv_anim_path_ease_out)
        .completed(slide_done)
        .start();
}

/// Puts whatever is at PAGE on screen. `direction` is +1/-1 when moving
/// through the book and 0 for a jump; only the slide cares.
fn present(bk: &mut Book, direction: i32) {
    if turn_mode() != TURN_SLIDE || direction == 0 {
        show_page(bk);
        return;
    }
    let (next, ended) = layout::lay_out(page_spare(), bk, PAGE.get());
    NEXT.set(next);
    AT_CHAPTER_END.set(ended);
    apply_colours(bk);
    slide_in(direction);
    update_status(bk);
}

fn turn_to(bk: &mut Book, at: Pos, direction: i32) {
    PAGE.set(at);
    present(bk, direction);
    position_save(bk);
}

fn page_next(bk: &mut Book) {
    if TURNING.get() {
        return;
    }
    if AT_CHAPTER_END.get() {
        let next = bk.chapter_index() + 1;
        if next < bk.spine_count() {
            load_chapter_dir(bk, next, Pos::default(), 1);
        }
        return;
    }
    PAGE_STACK.with(|s| {
        if s.len() < PAGE_STACK_MAX {
            s.push(PAGE.get());
        }
    });
    if PAGE_NUMBER.get() > 0 {
        PAGE_NUMBER.set(PAGE_NUMBER.get() + 1);
    }
    turn_to(bk, NEXT.get(), 1);
}

fn page_prev(bk: &mut Book) {
    if TURNING.get() {
        return;
    }
    if PAGE_STACK.with(|s| s.is_empty()) && PAGE.get() != Pos::default() {
        walk_to_page_on_screen(bk);
    }
    if let Some(back) = PAGE_STACK.with(Vec::pop) {
        if PAGE_NUMBER.get() > 1 {
            PAGE_NUMBER.set(PAGE_NUMBER.get() - 1);
        }
        turn_to(bk, back, -1);
        return;
    }
    // The start of the chapter: the chapter before, at its LAST page -- the
    // page that actually comes before this one.
    let index = bk.chapter_index();
    if index > 0 {
        load_chapter_at_end(bk, index - 1);
    }
}

// ---------------------------------------------------------------------------
// the gestures
// ---------------------------------------------------------------------------

/// How long a press lasts to be a press and not a tap.
const LONG_PRESS_MS: u32 = 600;
/// Where a tap turns a page: left of the first, right of the second (percent
/// of the width). Between them a tap does nothing -- the room the long press
/// needs, so a reader holding still for the menu turns no page on release.
const TAP_BACK_UNTIL_PCT: i32 = 36;
const TAP_NEXT_FROM_PCT: i32 = 64;
/// Where a long press opens the menu: the middle half across, two thirds down.
/// Wider than the dead band on purpose: a hold is already told by its length.
const CENTRE_FRACTION_W: i32 = 4;
const CENTRE_FRACTION_H: i32 = 3;
/// Where a double tap saves a bookmark: the top of the page inside the dead
/// band -- two taps on the right edge must stay two page turns.
const BOOKMARK_ZONE_HEIGHT_PCT: i32 = 25;
const DOUBLE_TAP_MS: u32 = 400;

static PRESS_START: Ui<(i32, i32)> = Ui::new((0, 0));
static PRESSED_AT: Ui<u32> = Ui::new(0);
static TRACKING: Ui<bool> = Ui::new(false);
// The tap before this one, for telling a double tap from two taps.
static LAST_TAP_AT: Ui<u32> = Ui::new(0);
static LAST_TAP_POINT: Ui<(i32, i32)> = Ui::new((0, 0));

fn in_the_bookmark_zone(x: i32, y: i32) -> bool {
    let (w, h) = (SCREEN_W.get(), SCREEN_H.get());
    y < h * BOOKMARK_ZONE_HEIGHT_PCT / 100 && x >= w * TAP_BACK_UNTIL_PCT / 100 && x <= w * TAP_NEXT_FROM_PCT / 100
}

fn in_the_centre(x: i32, y: i32) -> bool {
    let (w, h) = (SCREEN_W.get(), SCREEN_H.get());
    (x - w / 2).abs() < w / CENTRE_FRACTION_W && (y - h / 2).abs() < h / CENTRE_FRACTION_H
}

/// The first line of the page, so the bookmark list reads as places in a book
/// and not as three numbers.
fn page_snippet(bk: &Book) -> String {
    let p = PAGE.get();
    let Some(ch) = bk.chapter() else { return String::new() };
    let Some(b) = ch.blocks.get(p.block as usize) else { return String::new() };
    if b.span_count == 0 {
        return String::new();
    }
    // The offset counts from the block's start, as does its first span, so a
    // page beginning mid-paragraph begins mid-span.
    let text = ch.span_text(&layout::span_at(ch, b.first_span));
    logic::snippet(text, p.offset as usize, bookmarks::TEXT_MAX)
}

fn save_bookmark() {
    let Some(added) = with_book(|bk| {
        let text = page_snippet(bk);
        let p = PAGE.get();
        bookmarks::add(bk.path(), bk.chapter_index(), p.block, p.offset, Some(&text))
    }) else {
        return;
    };
    if added {
        toast::glyph(&ICON_BOOKMARK_CHECK, "ebookreader_bookmark_saved");
    } else {
        // Already there, or the book is full: better said than a dead tap.
        toast::plain("ebookreader_bookmark_duplicate");
    }
}

fn page_pressed(e: lv::Event) {
    let indev = unsafe { lv_indev_active() };
    if indev.is_null() {
        return;
    }
    let point = || {
        let mut p = lv_point_t { x: 0, y: 0 };
        unsafe { lv_indev_get_point(indev, &mut p) };
        (p.x, p.y)
    };
    let code = e.code();
    if code == LV_EVENT_PRESSED {
        PRESS_START.set(point());
        PRESSED_AT.set(unsafe { lv_tick_get() });
        TRACKING.set(true);
        return;
    }
    if !TRACKING.get() || (code != LV_EVENT_RELEASED && code != LV_EVENT_PRESS_LOST) {
        return;
    }
    TRACKING.set(false);
    if code == LV_EVENT_PRESS_LOST {
        return;
    }

    let (ex, ey) = point();
    let (sx, sy) = PRESS_START.get();
    let (dx, dy) = (ex - sx, ey - sy);
    let moved = dx.abs() > 20 || dy.abs() > 20;

    // Two quick taps at the top in the middle: a bookmark. First, because its
    // band is one where a single tap does nothing.
    if !moved && in_the_bookmark_zone(ex, ey) {
        let last = LAST_TAP_AT.get();
        let soon = unsafe { lv_tick_elaps(last) } < DOUBLE_TAP_MS;
        let (lx, ly) = LAST_TAP_POINT.get();
        let near = (ex - lx).abs() < 60 && (ey - ly).abs() < 60;
        if last != 0 && soon && near {
            LAST_TAP_AT.set(0); // a third tap starts a new pair
            save_bookmark();
            return;
        }
        LAST_TAP_AT.set(unsafe { lv_tick_get() });
        LAST_TAP_POINT.set((ex, ey));
        return;
    }
    LAST_TAP_AT.set(0);

    // Held still: the menu, if held in the middle. Either way a hold never
    // turns a page -- whoever held a finger down meant something by it.
    if !moved && unsafe { lv_tick_elaps(PRESSED_AT.get()) } > LONG_PRESS_MS {
        if in_the_centre(ex, ey) {
            menu::open();
        }
        return;
    }

    // From here on it is turning pages, which the list does not do.
    if turn_mode() == TURN_VERTICAL {
        return;
    }
    // A sideways drag turns the way it is dragged; a vertical book is read
    // towards the left, so there a drag to the right is the next page.
    let forward_dx = if TATEGAKI.get() { -dx } else { dx };
    if dx.abs() > dy.abs() && forward_dx < -40 {
        with_book(page_next);
        return;
    }
    if dx.abs() > dy.abs() && forward_dx > 40 {
        with_book(page_prev);
        return;
    }
    if moved {
        return; // a drag that went nowhere in particular
    }
    // A tap: left edge back, right edge forward (mirrored in a vertical book),
    // each more than a third of the width so neither has to be aimed at.
    let w = SCREEN_W.get();
    let forward = if ex < w * TAP_BACK_UNTIL_PCT / 100 {
        TATEGAKI.get()
    } else if ex > w * TAP_NEXT_FROM_PCT / 100 {
        !TATEGAKI.get()
    } else {
        return;
    };
    if forward {
        with_book(page_next);
    } else {
        with_book(page_prev);
    }
}

// ---------------------------------------------------------------------------
// opening and closing
// ---------------------------------------------------------------------------

// The page of a book wants the whole panel: the clock and battery are rows of
// something else to look at, and the chevron sits where the text begins.
fn reader_loaded(_: lv::Event) {
    topbar::set_hidden(true);
    switcher::back_btn_force_hidden(true);
}

fn reader_unloaded(_: lv::Event) {
    switcher::back_btn_force_hidden(false);
    topbar::set_hidden(false);

    // Everything the book owns goes, in this order: the objects pointing at
    // the fonts, then the fonts, then the book. The other way round is a
    // label drawing from a destroyed face.
    for b in [PAGE_BOX.get(), PAGE_SPARE.get()].into_iter().flatten() {
        lv::anim_delete(b, None);
    }
    TURNING.set(false);
    walk_reset();
    for b in [PAGE_BOX.get(), PAGE_SPARE.get()].into_iter().flatten() {
        b.clean();
    }
    menu::close();
    menu::forget();
    ebookfonts::close();
    if let Some(bk) = BOOK.with(Option::take) {
        position_save(&bk);
        bk.log_memory("before closing");
        drop(bk);
    }
    power::hold_screen_on(false);
}

/// Opens `path` where the reading was left. The book stays open while this
/// screen is up and is closed -- arenas, ZIP and fonts -- the moment it is left.
pub fn open(path: &str) {
    if path.is_empty() {
        return;
    }
    BOOK.with(|b| *b = None);
    let Some(bk) = Book::open(path) else {
        WANT.set(None); // it was for this open, which is not happening
        gui::notify_popup("ebookreader_open_failed");
        return;
    };

    {
        let c = config::ebook();
        let get = |k: &str, d: i64| c.get_int("ebook", k, d) as i32;
        OPT_SIZE.set(get("font_size", 20));
        OPT_LINE.set(get("line_space", 4).clamp(READER_LINE_MIN, READER_LINE_MAX));
        OPT_MARGIN.set(get("margin", 20).clamp(READER_MARGIN_MIN, READER_MARGIN_MAX));
        let word = get("word_space", 0);
        OPT_WORD.set(if (READER_WORD_MIN..=READER_WORD_MAX).contains(&word) { word } else { 0 });
        let theme = get("theme", THEME_LIGHT as i64);
        OPT_THEME.set(if (THEME_LIGHT..=THEME_DARK).contains(&theme) { theme } else { THEME_LIGHT });
        let turn = get("turn", TURN_INSTANT as i64);
        OPT_TURN.set(if (TURN_INSTANT..=TURN_VERTICAL).contains(&turn) { turn } else { TURN_INSTANT });
    }
    if !(READER_SIZE_MIN..=READER_SIZE_MAX).contains(&OPT_SIZE.get()) {
        OPT_SIZE.set(20);
    }

    TATEGAKI.set(bk.is_vertical());
    let root = SD_ROOT.with(|s| s.clone());
    ebookfonts::open(&root, OPT_SIZE.get(), bk.is_japanese(), bk.is_korean());
    choose_word_gap();

    // The strip may have grown or shrunk since the last book: its options are
    // on their own page and change while no book is open.
    let box_h = SCREEN_H.get() - bar_space();
    for b in [page_box(), page_spare()] {
        b.height(box_h);
        b.style_pad_all(OPT_MARGIN.get(), 0);
    }
    page_box().x(0);
    page_spare().x(SCREEN_W.get());
    TURNING.set(false);
    page_box().scrollable(turn_mode() == TURN_VERTICAL);

    let (mut spine, mut block, mut offset) = WANT.replace(None).unwrap_or_else(|| position_load(path));
    if spine >= bk.spine_count() {
        (spine, block, offset) = (0, 0, 0);
    }
    BOOK.with(|b| *b = Some(bk));
    with_book(|bk| {
        if !load_chapter(bk, spine, Pos::new(block, offset)) {
            load_chapter(bk, 0, Pos::default());
        }
    });

    // A page is looked at for minutes without a touch -- exactly what the
    // screen timeout is for -- so it is held off while the reader is up.
    power::hold_screen_on(true);
    switcher::switch_screen(SCREEN.obj());
}

/// The same, landing at a named place instead of where the reading was left:
/// what the bookmarks page opens a book with.
pub fn open_at(path: &str, spine: u32, block: u32, offset: u32) {
    WANT.set(Some((spine, block, offset)));
    open(path);
}

/// The page's screen, once built.
pub fn screen() -> Option<Obj> {
    SCREEN.get()
}

// The two page boxes are built by the same lines: the slide swaps them, and a
// difference between them would appear every other turn.
fn make_page_box(screen: Obj, w: i32, h: i32) -> Obj {
    let b = Obj::new_obj(screen);
    b.remove_style_all();
    b.size(w, h - bar_space());
    b.pos(0, 0);
    b.style_pad_all(OPT_MARGIN.get(), 0);
    b.scrollable(false);
    b.flex_flow(LV_FLEX_FLOW_COLUMN);
    b.clickable(true);
    for code in [LV_EVENT_PRESSED, LV_EVENT_PRESSING, LV_EVENT_RELEASED, LV_EVENT_PRESS_LOST] {
        b.on(code, page_pressed);
    }
    b.on(LV_EVENT_SCROLL_END, vertical_scrolled);
    b
}

pub fn init(cfg: &GuiConfig) {
    let (w, h) = (cfg.screen_width, cfg.screen_height);
    SCREEN_W.set(w);
    SCREEN_H.set(h);
    SD_ROOT.with(|s| *s = cfg.sd_root_path.clone());

    let screen = Obj::screen();
    screen.remove_style_all();
    screen.size(w, h);
    screen.scrollable(false);
    SCREEN.set(Some(screen));

    PAGE_BOX.set(Some(make_page_box(screen, w, h)));
    let spare = make_page_box(screen, w, h);
    spare.x(w);
    PAGE_SPARE.set(Some(spare));

    // Where pages are counted: laid out like the others but never shown,
    // parked a whole screen to the left, past where the slide ever goes.
    let count = Obj::new_obj(screen);
    count.remove_style_all();
    count.size(w, h - bar_space());
    count.pos(-2 * w, 0);
    count.scrollable(false);
    count.clickable(false);
    count.flex_flow(LV_FLEX_FLOW_COLUMN);
    COUNT_BOX.set(Some(count));
    let timer = Timer::new(1, |_| count_tick());
    timer.pause();
    COUNT_TIMER.set(Some(timer));

    let bar = EbookBar::create(screen, w);
    bar.root.align(LV_ALIGN_BOTTOM_MID, 0, -6);
    BAR.set(Some(bar));

    menu::build(screen, w, h);

    // No back gesture here, deliberately: the swipe-back and the page turn are
    // the same gesture, and the page turn is made a thousand times an hour.
    // Leaving is the menu's "close the book".
    crate::shell::theme::register_refresh(menu::theme_refresh);

    screen.on(LV_EVENT_SCREEN_LOADED, reader_loaded);
    screen.on(LV_EVENT_SCREEN_UNLOADED, reader_unloaded);
}
