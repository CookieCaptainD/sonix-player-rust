//! The menu: a long press in the middle brings up the pop-overs' veil and a bar
//! along the bottom with three things on it. Each opens a card in the middle
//! (the shape Gearboy's in-game menu has), whose chevron comes back to the
//! bar. A tap on the veil puts the whole thing away.

use super::logic::Pos;
use super::*;
use crate::lv::font;
use crate::shell::icons::{
    ICON_CHECK, ICON_CHEVRON_LEFT, ICON_EBOOK_CHAPTER, ICON_EBOOK_FONT, ICON_EBOOK_THEME, ICON_EBOOK_TURN_FAST,
    ICON_EBOOK_TURN_SLIDE, ICON_EBOOK_TURN_VERTICAL,
};
use crate::shell::settingsrow;
use crate::shell::theme::{self, STYLE_ACCENT_BG, STYLE_CARD, STYLE_CARD_PRESSED, STYLE_PANEL, STYLE_SCREEN, STYLE_TEXT, STYLE_TEXT_DIM};
use sonix_system::core::lang::tr;

/// How far the menu stays off the screen's edges: a bar running to the bottom
/// and both sides reads as a panel fallen off the page, not one come up.
const MENU_INSET: i32 = 16;

const SECTION_CHAPTERS: i32 = 0;
const SECTION_FONT: i32 = 1;
const SECTION_THEME: i32 = 2;
const SECTION_TITLES: [&str; 3] = ["chapters", "ebookreader_font_settings", "ebookreader_book_theme"];

static VEIL: Ui<Option<Obj>> = Ui::new(None);
static BAR_PANEL: Ui<Option<Obj>> = Ui::new(None); // the three icons and the way out
static CARD: Ui<Option<Obj>> = Ui::new(None); // one section at a time, over the bar
static HEADING: Ui<Option<Obj>> = Ui::new(None);
static BODY: Ui<Option<Obj>> = Ui::new(None);
// The body is shared, so the chapter list's scroll handler has to know when
// what scrolls is not its list.
static SECTION: Ui<i32> = Ui::new(SECTION_CHAPTERS);

// How much of the chapter list is built; see build_chapters().
static CHAPTERS_BUILT: Ui<u32> = Ui::new(0);
static CHAPTERS_TOTAL: Ui<u32> = Ui::new(0);
static CHAPTERS_FROM_TOC: Ui<bool> = Ui::new(false); // its own index, or the spine
static PICKED: Ui<u32> = Ui::new(0);

// Icons recoloured by hand on a theme change: the recolour is a snapshot of
// the theme when built, and the menu is built once at startup.
static GLYPHS: UiRef<Vec<Obj>> = UiRef::new(Vec::new());

static STEPPER_VALUES: Ui<[Option<Obj>; 4]> = Ui::new([None; 4]);
static THEME_PILLS: Ui<[Option<Obj>; 3]> = Ui::new([None; 3]);
static TURN_ROWS: Ui<[Option<Obj>; 3]> = Ui::new([None; 3]);
static TURN_TICKS: Ui<[Option<Obj>; 3]> = Ui::new([None; 3]);

pub(super) fn theme_refresh() {
    let c = theme::theme().text_primary;
    for g in GLYPHS.with(|v| v.clone()) {
        g.style_image_recolor(c, 0);
    }
}

pub(super) fn close() {
    if let Some(v) = VEIL.get() {
        v.hidden(true);
    }
    if let Some(b) = BODY.get() {
        // A long chapter list's rows are the one thing here not worth keeping
        // while a book is read.
        b.clean();
        CHAPTERS_BUILT.set(0);
    }
}

/// The section rows are gone with the book: nothing may point at them.
pub(super) fn forget() {
    STEPPER_VALUES.set([None; 4]);
    THEME_PILLS.set([None; 3]);
    TURN_ROWS.set([None; 3]);
    TURN_TICKS.set([None; 3]);
}

pub(super) fn open() {
    let (Some(veil), Some(card), Some(bar)) = (VEIL.get(), CARD.get(), BAR_PANEL.get()) else { return };
    if !book_open() {
        return;
    }
    card.hidden(true);
    bar.hidden(false);
    veil.hidden(false);
    veil.move_foreground();
}

fn section_open(which: i32) {
    let body = BODY.obj();
    body.clean();
    CHAPTERS_BUILT.set(0);
    SECTION.set(which);
    HEADING.obj().text(&tr(SECTION_TITLES[which as usize]));
    match which {
        SECTION_CHAPTERS => build_chapters(),
        SECTION_FONT => build_font(),
        _ => build_theme(),
    }
    body.scroll_to_y(0, false);
    BAR_PANEL.obj().hidden(true);
    CARD.obj().hidden(false);
}

fn section_back() {
    BODY.obj().clean();
    CHAPTERS_BUILT.set(0);
    CARD.obj().hidden(true);
    BAR_PANEL.obj().hidden(false);
}

/// The way out of the book. In here and not on the screen edge: a sideways
/// drag turns a page, so the swipe that leaves every other page is the one
/// gesture the reader cannot have.
fn close_book() {
    close();
    switcher::back();
}

// ---------------------------------------------------------------------------
// the chapter list
//
// Every entry is a card with a title that wraps, and LVGL measures them all
// before drawing the first, at a cost growing faster than the list. So the
// first batch goes up and the rest follow as the list scrolls, appended below
// -- the one place adding something does not move what is on screen.
// ---------------------------------------------------------------------------

const CHAPTERS_FIRST: u32 = 12;
const CHAPTERS_MORE: u32 = 12;

fn pick_chapter() {
    close();
    with_book(|bk| load_chapter(bk, PICKED.get(), Pos::default()));
}

/// One entry. Not a settings row: that is a fixed height and steps its name
/// down a size when long, which makes a long title unreadable; here the row
/// grows and the title wraps.
fn chapter_entry(title: &str, spine: u32, depth: u8) {
    let row = Obj::button(BODY.obj());
    row.width(lv::pct(100));
    row.height(lv::SIZE_CONTENT);
    row.add_style(&STYLE_CARD, 0);
    row.add_style(&STYLE_CARD_PRESSED, LV_STATE_PRESSED);
    row.style_radius(12, 0);
    row.style_border_width(0, 0);
    row.style_shadow_width(0, 0);
    row.style_pad_hor(20, 0);
    // A one-line entry still looks like a row, a three-line one has the same
    // air above and below.
    row.style_pad_ver(22, 0);
    row.style_min_height(88, 0);
    // Later: picking cleans the list this row is in.
    row.on(LV_EVENT_CLICKED, move |_| {
        PICKED.set(spine);
        lv::async_call(pick_chapter);
    });

    let name = Obj::label(row);
    name.long_mode(LV_LABEL_LONG_MODE_WRAP);
    name.text(title);
    name.add_style(&STYLE_TEXT, 0);
    name.style_text_font(font::ui22(), 0);
    // A sub-entry is indented, not smaller: smaller here is unreadable.
    let indent = depth as i32 * 18;
    name.width(lv::pct(100 - indent));
    name.align(LV_ALIGN_LEFT_MID, indent, 0);
}

fn chapters_add(how_many: u32) {
    let from = CHAPTERS_BUILT.get();
    let end = (from + how_many).min(CHAPTERS_TOTAL.get());
    let toc = CHAPTERS_FROM_TOC.get();
    // Copied out first: no book borrowed while the rows are built.
    let entries: Vec<(String, u32, u8)> = with_book(|bk| {
        (from..end)
            .filter_map(|i| {
                if toc {
                    bk.toc().get(i as usize).map(|e| (e.label.clone(), e.spine, e.depth))
                } else {
                    // No table of contents: the spine is the list, and a
                    // numbered entry beats an empty panel.
                    Some((format!("{} {}", tr("chapter"), i + 1), i, 0))
                }
            })
            .collect()
    })
    .unwrap_or_default();
    CHAPTERS_BUILT.set(end);
    for (title, spine, depth) in entries {
        chapter_entry(&title, spine, depth);
    }
}

/// Keeps going until something is below the fold, so a panel taller than the
/// first batch still has a scroll to ask for more. Bounded: a book of one-line
/// chapters could otherwise walk the whole list here.
fn chapters_fill_panel() {
    let body = BODY.obj();
    for _ in 0..4 {
        if CHAPTERS_BUILT.get() >= CHAPTERS_TOTAL.get() {
            return;
        }
        body.update_layout();
        if body.scroll_bottom() > 0 {
            return;
        }
        chapters_add(CHAPTERS_MORE);
    }
}

fn chapters_scrolled(_: lv::Event) {
    if SECTION.get() != SECTION_CHAPTERS || CHAPTERS_BUILT.get() >= CHAPTERS_TOTAL.get() {
        return;
    }
    // Within a panel's worth of the bottom: the batch is there before the finger.
    let body = BODY.obj();
    if body.scroll_bottom() < body.get_height() {
        chapters_add(CHAPTERS_MORE);
    }
}

fn build_chapters() {
    let (toc, spine) = with_book(|bk| (bk.toc().len() as u32, bk.spine_count())).unwrap_or((0, 0));
    CHAPTERS_BUILT.set(0);
    CHAPTERS_FROM_TOC.set(toc > 0);
    CHAPTERS_TOTAL.set(if toc > 0 { toc } else { spine });
    chapters_add(CHAPTERS_FIRST);
    chapters_fill_panel();
}

// ---------------------------------------------------------------------------
// how the text is set
// ---------------------------------------------------------------------------

struct TextOption {
    key: &'static str, // in the reader's config
    tag: &'static str,
    value: &'static Ui<i32>,
    min: i32,
    max: i32,
}

const OPT_SIZE_I: usize = 0;
const OPT_MARGIN_I: usize = 2;

static TEXT_OPTIONS: [TextOption; 4] = [
    TextOption { key: "font_size", tag: "ebookreader_text_size", value: &OPT_SIZE, min: READER_SIZE_MIN, max: READER_SIZE_MAX },
    TextOption { key: "line_space", tag: "ebookreader_line_spacing", value: &OPT_LINE, min: READER_LINE_MIN, max: READER_LINE_MAX },
    TextOption { key: "margin", tag: "ebookreader_page_margins", value: &OPT_MARGIN, min: READER_MARGIN_MIN, max: READER_MARGIN_MAX },
    TextOption { key: "word_space", tag: "ebookreader_word_spacing", value: &OPT_WORD, min: READER_WORD_MIN, max: READER_WORD_MAX },
];

fn steppers_refresh() {
    for (i, v) in STEPPER_VALUES.get().iter().enumerate() {
        if let Some(l) = v {
            l.text(&TEXT_OPTIONS[i].value.get().to_string());
        }
    }
}

fn option_step(which: usize, step: i32) {
    let def = &TEXT_OPTIONS[which];
    let want = def.value.get() + step;
    if want < def.min || want > def.max {
        return;
    }
    def.value.set(want);
    {
        let mut c = config::ebook();
        c.set_int("ebook", def.key, want as i64);
        c.save();
    }
    if which == OPT_SIZE_I {
        ebookfonts::set_size(want);
    } else if which == OPT_MARGIN_I {
        page_box().style_pad_all(want, 0);
        page_spare().style_pad_all(want, 0);
    }
    // The position survives all four, being a character offset and not a
    // pixel one: the same word stays at the top. The trail and the page number
    // do not, since every one of these moves where pages end.
    PAGE_STACK.with(Vec::clear);
    page_number_recount();
    with_book(show_page);
    steppers_refresh();
}

/// A round accent button with a glyph: the plus and minus of every stepper.
fn stepper_button(parent: Obj, glyph: &str, which: usize, up: bool) {
    let btn = Obj::button(parent);
    btn.size(56, 56);
    btn.add_style(&STYLE_ACCENT_BG, 0);
    btn.style_radius(lv::RADIUS_CIRCLE, 0);
    btn.style_border_width(0, 0);
    btn.style_shadow_width(0, 0);
    btn.style_pad_all(0, 0);
    btn.on(LV_EVENT_CLICKED, move |_| option_step(which, if up { 1 } else { -1 }));
    let label = Obj::label(btn);
    label.text(glyph);
    label.style_text_color(lv::WHITE, 0);
    label.style_text_font(font::ui24(), 0);
    label.center();
}

/// The name, then minus, the value, plus: the value between the buttons is
/// the thing they change, not a part of the name.
fn stepper_row(parent: Obj, which: usize) -> Obj {
    let (_, pills) = settingsrow::pills(parent, TEXT_OPTIONS[which].tag);
    stepper_button(pills, "\u{2212}", which, false);
    let value = Obj::label(pills);
    value.text("0");
    value.add_style(&STYLE_TEXT, 0);
    value.style_text_font(font::ui24(), 0);
    value.style_text_align(LV_TEXT_ALIGN_CENTER as _, 0);
    // Two digits wide at any of the four, so the plus does not walk.
    value.width(56);
    stepper_button(pills, "+", which, true);
    value
}

fn build_font() {
    let body = BODY.obj();
    let mut values = [None; 4];
    for (i, v) in values.iter_mut().enumerate() {
        *v = Some(stepper_row(body, i));
    }
    STEPPER_VALUES.set(values);
    steppers_refresh();

    if !ebookfonts::present() {
        // Said plainly: quietly using the interface font looks like a bug,
        // and the fix is to put the files on the card.
        let note = Obj::label(body);
        note.long_mode(LV_LABEL_LONG_MODE_WRAP);
        note.width(lv::pct(100));
        note.add_style(&STYLE_TEXT_DIM, 0);
        note.style_text_font(font::ui20(), 0);
        note.text(&tr("ebookreader_bookerly_missing"));
    }
}

// ---------------------------------------------------------------------------
// how the book looks, and how a page gives way to the next
// ---------------------------------------------------------------------------

fn theme_refresh_pills() {
    for (i, p) in THEME_PILLS.get().iter().enumerate() {
        settingsrow::pill_active(*p, i as i32 == OPT_THEME.get());
    }
}

fn theme_pick(_: lv::Event, which: i32) {
    OPT_THEME.set(which);
    {
        let mut c = config::ebook();
        c.set_int("ebook", "theme", which as i64);
        c.save();
    }
    theme_refresh_pills();
    with_book(show_page);
}

fn turn_refresh() {
    let (rows, ticks) = (TURN_ROWS.get(), TURN_TICKS.get());
    for i in 0..3 {
        let on = i as i32 == OPT_TURN.get();
        if let Some(t) = ticks[i] {
            t.style_image_opa(if on { lv::OPA_COVER } else { lv::OPA_TRANSP }, 0);
        }
        if let Some(r) = rows[i] {
            r.style_bg_opa(if on { lv::OPA_20 } else { lv::OPA_TRANSP }, 0);
        }
    }
}

fn turn_pick(want: i32) {
    if want == OPT_TURN.get() {
        return;
    }
    let was_list = turn_mode() == TURN_VERTICAL;
    OPT_TURN.set(want);
    let now_list = turn_mode() == TURN_VERTICAL;
    {
        let mut c = config::ebook();
        c.set_int("ebook", "turn", want as i64);
        c.save();
    }
    turn_refresh();

    // Whatever the slide was doing, it is not doing it any more.
    let (pb, ps) = (page_box(), page_spare());
    lv::anim_delete(pb, None);
    lv::anim_delete(ps, None);
    TURNING.set(false);
    ps.clean();
    pb.x(0);
    ps.x(SCREEN_W.get());

    if was_list == now_list {
        // Instant and Slide paginate identically, so the page on screen is
        // already right; re-rendering would seem to turn a page by itself.
        return;
    }
    // Between pages and one long list the trail means nothing, and a scroll
    // position is a block, so the block stays and the offset goes.
    PAGE_STACK.with(Vec::clear);
    PAGE.set(Pos::new(PAGE.get().block, 0));
    pb.scrollable(now_list);
    if !now_list {
        pb.scroll_to_y(0, false);
    }
    page_number_recount();
    with_book(show_page);
}

/// One way of turning a page: the icon, its name, a tick for the one in use.
fn turn_row(parent: Obj, index: usize, icon: &'static crate::shell::icons::Icon, tag: &str) {
    let t = theme::theme();
    let row = Obj::button(parent);
    row.width(lv::pct(100));
    row.height(76);
    row.add_style(&STYLE_CARD_PRESSED, LV_STATE_PRESSED);
    row.style_bg_color(t.accent, 0);
    row.style_radius(12, 0);
    row.style_border_width(0, 0);
    row.style_shadow_width(0, 0);
    row.style_pad_hor(16, 0);
    row.flex_flow(LV_FLEX_FLOW_ROW);
    row.flex_align(LV_FLEX_ALIGN_START, LV_FLEX_ALIGN_CENTER, LV_FLEX_ALIGN_CENTER);
    row.style_pad_column(14, 0);
    row.on(LV_EVENT_CLICKED, move |_| turn_pick(index as i32));

    let glyph = Obj::image(row);
    glyph.src(icon);
    glyph.style_image_recolor(t.text_primary, 0);
    glyph.style_image_recolor_opa(lv::OPA_COVER, 0);

    let name = Obj::label(row);
    name.text(&tr(tag));
    name.add_style(&STYLE_TEXT, 0);
    name.style_text_font(font::ui22(), 0);
    name.flex_grow(1);

    let tick = Obj::image(row);
    tick.src(&ICON_CHECK);
    tick.style_image_recolor(t.accent, 0);
    tick.style_image_recolor_opa(lv::OPA_COVER, 0);

    let mut rows = TURN_ROWS.get();
    let mut ticks = TURN_TICKS.get();
    rows[index] = Some(row);
    ticks[index] = Some(tick);
    TURN_ROWS.set(rows);
    TURN_TICKS.set(ticks);
}

fn build_theme() {
    let body = BODY.obj();
    let (_, pills) = settingsrow::pills(body, "ebookreader_reading_theme");
    THEME_PILLS.set([
        Some(settingsrow::pill(pills, "ebookreader_theme_paper", THEME_LIGHT, theme_pick)),
        Some(settingsrow::pill(pills, "ebookreader_theme_sepia", THEME_SEPIA, theme_pick)),
        Some(settingsrow::pill(pills, "ebookreader_theme_night", THEME_DARK, theme_pick)),
    ]);
    theme_refresh_pills();

    let heading = Obj::label(body);
    heading.text(&tr("ebookreader_page_turn"));
    heading.add_style(&STYLE_TEXT_DIM, 0);
    heading.style_text_font(font::ui20(), 0);
    heading.style_margin_top(10, 0);

    turn_row(body, TURN_INSTANT as usize, &ICON_EBOOK_TURN_FAST, "ebookreader_turn_instant");
    turn_row(body, TURN_SLIDE as usize, &ICON_EBOOK_TURN_SLIDE, "ebookreader_turn_slide");
    turn_row(body, TURN_VERTICAL as usize, &ICON_EBOOK_TURN_VERTICAL, "ebookreader_turn_vertical");
    turn_refresh();
}

// ---------------------------------------------------------------------------
// building the menu
// ---------------------------------------------------------------------------

fn remember_glyph(g: Obj) {
    GLYPHS.with(|v| v.push(g));
}

/// One of the three on the bar: the icon above, its name under it.
fn bar_button(parent: Obj, icon: &'static crate::shell::icons::Icon, tag: &str, which: i32) {
    let btn = Obj::button(parent);
    btn.size(lv::SIZE_CONTENT, lv::SIZE_CONTENT);
    btn.flex_grow(1);
    btn.style_bg_opa(lv::OPA_TRANSP, 0);
    btn.add_style(&STYLE_CARD_PRESSED, LV_STATE_PRESSED);
    btn.style_radius(14, 0);
    btn.style_border_width(0, 0);
    btn.style_shadow_width(0, 0);
    btn.style_pad_ver(14, 0);
    btn.flex_flow(LV_FLEX_FLOW_COLUMN);
    btn.flex_align(LV_FLEX_ALIGN_CENTER, LV_FLEX_ALIGN_CENTER, LV_FLEX_ALIGN_CENTER);
    btn.style_pad_row(8, 0);
    btn.on(LV_EVENT_CLICKED, move |_| section_open(which));

    let glyph = Obj::image(btn);
    glyph.src(icon);
    glyph.style_image_recolor(theme::theme().text_primary, 0);
    glyph.style_image_recolor_opa(lv::OPA_COVER, 0);
    remember_glyph(glyph);

    let name = Obj::label(btn);
    name.text(&tr(tag));
    name.add_style(&STYLE_TEXT, 0);
    name.style_text_font(font::ui18(), 0);
}

pub(super) fn build(screen: Obj, w: i32, h: i32) {
    // The pop-overs' veil, for their reason: what is underneath stays visible
    // and every tap that misses the menu closes it.
    let veil = Obj::new_obj(screen);
    veil.remove_style_all();
    veil.size(w, h);
    veil.style_bg_color(lv::BLACK, 0);
    veil.style_bg_opa(lv::OPA_60, 0);
    veil.clickable(true);
    veil.scrollable(false);
    veil.on(LV_EVENT_CLICKED, |_| close());
    veil.hidden(true);
    VEIL.set(Some(veil));

    // --- the bar along the bottom
    let bar = Obj::new_obj(veil);
    bar.add_style(&STYLE_PANEL, 0);
    bar.size(w - 2 * MENU_INSET, lv::SIZE_CONTENT);
    bar.align(LV_ALIGN_BOTTOM_MID, 0, -MENU_INSET);
    bar.style_radius(18, 0);
    bar.style_border_width(0, 0);
    bar.style_shadow_width(0, 0);
    bar.style_pad_all(10, 0);
    bar.flex_flow(LV_FLEX_FLOW_COLUMN);
    bar.style_pad_row(8, 0);
    bar.scrollable(false);
    BAR_PANEL.set(Some(bar));

    let icons = Obj::new_obj(bar);
    icons.remove_style_all();
    icons.size(lv::pct(100), lv::SIZE_CONTENT);
    icons.flex_flow(LV_FLEX_FLOW_ROW);
    icons.scrollable(false);
    bar_button(icons, &ICON_EBOOK_CHAPTER, "chapters", SECTION_CHAPTERS);
    bar_button(icons, &ICON_EBOOK_FONT, "ebookreader_font_settings", SECTION_FONT);
    bar_button(icons, &ICON_EBOOK_THEME, "ebookreader_book_theme", SECTION_THEME);

    // Under the three, apart: leaving is not a fourth thing to look at while
    // reading, but it has to be somewhere. The page colour, because on the
    // light theme a card on a panel is white on white.
    let close_row = Obj::button(bar);
    close_row.size(lv::pct(100), 68);
    close_row.add_style(&STYLE_SCREEN, 0);
    close_row.add_style(&STYLE_CARD_PRESSED, LV_STATE_PRESSED);
    close_row.style_radius(12, 0);
    close_row.style_border_width(0, 0);
    close_row.style_shadow_width(0, 0);
    close_row.on(LV_EVENT_CLICKED, |_| close_book());
    let close_label = Obj::label(close_row);
    close_label.text(&tr("ebookreader_close_the_book"));
    close_label.add_style(&STYLE_TEXT, 0);
    close_label.style_text_font(font::ui22(), 0);
    close_label.center();

    // --- the card each of the three opens. The page's background and not a
    // panel's: setting rows are cards, and on the light theme card and panel
    // are the same white -- cards on the page colour, like every other page.
    let card = Obj::new_obj(veil);
    card.add_style(&STYLE_SCREEN, 0);
    card.size(w - 2 * MENU_INSET, h * 3 / 4);
    card.center();
    card.style_radius(18, 0);
    card.style_border_width(0, 0);
    card.style_shadow_width(0, 0);
    card.style_pad_all(12, 0);
    card.flex_flow(LV_FLEX_FLOW_COLUMN);
    card.style_pad_row(10, 0);
    // Only the body scrolls; a scrolling card slides the heading -- the way
    // back -- off the top.
    card.scrollable(false);
    card.hidden(true);
    CARD.set(Some(card));

    let header = Obj::new_obj(card);
    header.remove_style_all();
    header.size(lv::pct(100), lv::SIZE_CONTENT);
    header.flex_flow(LV_FLEX_FLOW_ROW);
    header.flex_align(LV_FLEX_ALIGN_START, LV_FLEX_ALIGN_CENTER, LV_FLEX_ALIGN_CENTER);
    header.style_pad_column(10, 0);
    header.scrollable(false);

    let back = Obj::button(header);
    back.size(56, 56);
    back.style_bg_opa(lv::OPA_TRANSP, 0);
    back.add_style(&STYLE_CARD_PRESSED, LV_STATE_PRESSED);
    back.style_radius(lv::RADIUS_CIRCLE, 0);
    back.style_border_width(0, 0);
    back.style_shadow_width(0, 0);
    back.on(LV_EVENT_CLICKED, |_| section_back());
    let chev = Obj::image(back);
    chev.src(&ICON_CHEVRON_LEFT);
    chev.center();
    chev.style_image_recolor(theme::theme().text_primary, 0);
    chev.style_image_recolor_opa(lv::OPA_COVER, 0);
    remember_glyph(chev);

    let heading = Obj::label(header);
    heading.text("");
    heading.add_style(&STYLE_TEXT, 0);
    heading.style_text_font(font::ui24(), 0);
    HEADING.set(Some(heading));

    let body = Obj::new_obj(card);
    body.remove_style_all();
    // What the heading leaves, not the whole card: a full height is a body
    // taller than its room, which makes the card scroll when only it should.
    body.width(lv::pct(100));
    body.flex_grow(1);
    body.flex_flow(LV_FLEX_FLOW_COLUMN);
    body.style_pad_row(8, 0);
    body.style_pad_right(6, 0);
    // The rest of a long chapter list arrives as it is scrolled to.
    body.on(LV_EVENT_SCROLL, chapters_scrolled);
    BODY.set(Some(body));
}
