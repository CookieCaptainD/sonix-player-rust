//! What goes along the bottom of a page of a book.
//!
//! The switches, and above them a piece of paper showing the strip as it will
//! look, built by ebookbar -- the same code that draws the real one.
//!
//! The paper does not scroll with the switches: every switch changes it, and a
//! switch whose effect has just scrolled off the top is a switch nobody can
//! judge. So the paper is pinned under the heading and the switches scroll
//! underneath it.
//!
//! The numbers in it are made up on purpose: this page is reached while no
//! book is open, and a preview of the open book would then show nothing.

use super::ebookbar::{self, BarOption, BarState, EbookBar, Scope, OPTIONS, SCOPES};
use crate::lv::{hex, pct, sys::*, Event, Obj, Ui, OPA_20, OPA_COVER, OPA_TRANSP, SIZE_CONTENT};
use crate::nowplaying::player;
use crate::shell::gui::GuiConfig;
use crate::shell::theme::{self, STYLE_SCREEN};
use crate::shell::{settingsrow, switcher};

const PREVIEW: BarState = BarState {
    chapter: 2,
    chapters: 12,
    book_percent: 37,
    chapter_percent: 68,
    page: 7,
    ink: hex(PAPER_INK),
};

// The preview sits on paper, not on the page's background: what the strip
// looks like depends on what is behind it, and behind it is a book.
const PAPER_COLOUR: u32 = 0xFBFBF8;
const PAPER_INK: u32 = 0x1A1A18;

static SCREEN: Ui<Option<Obj>> = Ui::new(None);
static BAR: Ui<Option<EbookBar>> = Ui::new(None);
static PAPER: Ui<Option<Obj>> = Ui::new(None);
static LIST: Ui<Option<Obj>> = Ui::new(None);
static SWITCHES: Ui<[Option<Obj>; ebookbar::OPTION_COUNT]> = Ui::new([None; ebookbar::OPTION_COUNT]);
static SCOPE_PILLS: Ui<[Option<Obj>; 2]> = Ui::new([None; 2]);
static SCOPE_ROW: Ui<Option<Obj>> = Ui::new(None);
static LIST_TOP: Ui<i32> = Ui::new(0); // where the paper starts, and so the list
static LIST_BOTTOM: Ui<i32> = Ui::new(0); // the bottom of the screen

pub fn screen() -> Option<Obj> {
    SCREEN.get()
}

/// Keeps the scrolling part under the paper, whose height follows what is
/// switched on -- so the top of the list has to be read back after a change.
fn relayout() {
    let (Some(list), Some(paper)) = (LIST.get(), PAPER.get()) else { return };
    paper.update_layout();
    let top = LIST_TOP.get() + paper.get_height();
    list.y(top);
    list.height(LIST_BOTTOM.get() - top);
}

fn refresh_preview() {
    if let Some(bar) = BAR.get() {
        bar.refresh(&PREVIEW);
    }
    relayout();
}

/// The pills belong to the progress line and show only while it is on: what a
/// line that is not drawn should measure is a question with no answer.
fn scope_refresh() {
    let chosen = ebookbar::scope();
    for (s, pill) in SCOPES.iter().zip(SCOPE_PILLS.get()) {
        if pill.is_some() {
            settingsrow::pill_active(pill, *s == chosen);
        }
    }
    if let Some(row) = SCOPE_ROW.get() {
        row.hidden(!ebookbar::option(BarOption::Progress));
    }
}

fn option_changed(which: BarOption, e: Event) {
    ebookbar::set_option(which, e.target().checked());
    scope_refresh();
    refresh_preview();
}

fn scope_cb(_: Event, value: i32) {
    ebookbar::set_scope(if value == Scope::Chapter as i32 { Scope::Chapter } else { Scope::Book });
    scope_refresh();
    refresh_preview();
}

/// Read from the config every time the page is shown: it can be left and
/// returned to without being rebuilt.
fn loaded() {
    for (which, sw) in OPTIONS.iter().zip(SWITCHES.get()) {
        if let Some(sw) = sw {
            sw.set_state(LV_STATE_CHECKED, ebookbar::option(*which));
        }
    }
    scope_refresh();
    refresh_preview();
}

pub fn init(cfg: &GuiConfig) {
    let screen = Obj::screen();
    screen.add_style(&STYLE_SCREEN, 0);
    SCREEN.set(Some(screen));
    settingsrow::title(screen, cfg, "ebooksettings_reading_bar");

    let top = settingsrow::content_top(cfg);
    LIST_TOP.set(top);
    LIST_BOTTOM.set(cfg.screen_height);

    // The paper is a child of the screen, not of the list: that keeps it still
    // while the list moves under it.
    let paper = Obj::create(Some(screen));
    paper.remove_style_all();
    paper.size(cfg.screen_width - 2 * cfg.padding, SIZE_CONTENT);
    paper.pos(cfg.padding, top);
    paper.style_bg_color(hex(PAPER_COLOUR), 0);
    paper.style_bg_opa(OPA_COVER, 0);
    paper.style_radius(12, 0);
    paper.style_pad_all(14, 0);
    paper.style_pad_row(10, 0);
    paper.scrollable(false);
    paper.flex_flow(LV_FLEX_FLOW_COLUMN);
    paper.event_bubble(true);
    PAPER.set(Some(paper));

    // Two lines of a book above it, so the strip is seen where it lives.
    for w in [100, 72] {
        let line = Obj::create(Some(paper));
        line.remove_style_all();
        line.size(pct(w), 10);
        line.style_radius(5, 0);
        line.style_bg_color(hex(PAPER_INK), 0);
        line.style_bg_opa(OPA_20, 0);
        line.scrollable(false);
    }
    BAR.set(Some(EbookBar::create(paper, cfg.screen_width - 2 * cfg.padding - 28)));

    let list = Obj::create(Some(screen));
    list.width(pct(100));
    list.x(0);
    list.style_bg_opa(OPA_TRANSP, 0);
    list.style_border_width(0, 0);
    list.style_radius(0, 0);
    list.style_pad_hor(cfg.padding, 0);
    list.style_pad_top(12, 0);
    list.flex_flow(LV_FLEX_FLOW_COLUMN);
    list.flex_align(LV_FLEX_ALIGN_START, LV_FLEX_ALIGN_CENTER, LV_FLEX_ALIGN_CENTER);
    list.style_pad_gap(12, 0);
    LIST.set(Some(list));

    let mut switches = [None; ebookbar::OPTION_COUNT];
    for (i, &which) in OPTIONS.iter().enumerate() {
        let cb = move |e: Event| option_changed(which, e);
        if which == BarOption::Progress {
            // Not only on or off: a line has to measure something, and the two
            // things it can measure are not the same question.
            let (_, sw, row) = settingsrow::toggle_pills(list, ebookbar::option_tag(which), Some(Box::new(cb)));
            switches[i] = Some(sw);
            SCOPE_ROW.set(Some(row));
            let pills = SCOPES.map(|s| Some(settingsrow::pill(row, ebookbar::scope_tag(s), s as i32, scope_cb)));
            SCOPE_PILLS.set(pills);
            continue;
        }
        let (_, sw) = settingsrow::toggle(list, ebookbar::option_tag(which), cb);
        switches[i] = Some(sw);
    }
    SWITCHES.set(switches);

    relayout();

    screen.on(LV_EVENT_SCREEN_LOADED, |_| loaded());
    // Every settingsrow page reopens at the top; this one builds its own body.
    // On unload, not load: on load it would race the rebuild.
    screen.on(LV_EVENT_SCREEN_UNLOADED, |_| {
        if let Some(list) = LIST.get() {
            list.scroll_to_y(0, false);
        }
    });
    switcher::attach_back_gesture(Some(screen));
    switcher::attach_back_gesture(Some(list));
    player::sheet_attach_drag(list, true);
    // The pills are painted from the palette.
    theme::register_refresh(scope_refresh);
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn smoke() {
        crate::testutil::with_lvgl(|| {
            use crate::testutil::{H, W};
            let cfg =
                GuiConfig { screen_width: W, screen_height: H, padding: 12, top_bar_height: 48, sd_root_path: "/tmp".into() };
            init(&cfg);
            screen().unwrap().send_event(LV_EVENT_SCREEN_LOADED, std::ptr::null_mut());
            let row = SCOPE_ROW.get().unwrap();
            assert_eq!(row.is_hidden(), !ebookbar::option(BarOption::Progress));
        });
    }
}
