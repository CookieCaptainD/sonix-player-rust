//! The strip along the bottom of a page of a book.
//!
//! What is on it is the reader's choice -- chapter, a progress line, the page,
//! the battery, the clock -- so it is built here rather than inside the reader,
//! and the settings page builds one of its own as its preview. A preview drawn
//! by different code from the thing it previews lies as soon as one of the two
//! changes; both call [`EbookBar::refresh`], so there is nothing to keep in step.

use crate::lv::{font, pct, sys::*, Obj, OPA_20, OPA_50, OPA_70, OPA_COVER, SIZE_CONTENT};
use crate::shell::gui::GuiConfig;
use crate::shell::icons::ICON_BATTERY_SMALL;
use sonix_system::core::config;
use sonix_system::core::lang::tr;
use sonix_system::playback::device_state;

const BAR_TEXT_HEIGHT: i32 = 22;
const BAR_LINE_HEIGHT: i32 = 3;
const BAR_GAP: i32 = 5;

/// The status bar's battery, at the size that suits 16-point text.
const BATTERY_ICON_SIZE: i32 = 26;

// The hole inside the shell, in the icon's own pixels -- read off the rendered
// bitmap, since at 26 px the SVG coordinates do not divide evenly. Re-measure
// if BATTERY_ICON_SIZE changes.
const BATTERY_CAVITY_X: i32 = 4;
const BATTERY_CAVITY_Y: i32 = 8;
const BATTERY_CAVITY_W: i32 = 14;
const BATTERY_CAVITY_H: i32 = 10;

/// Between two facts on the strip, as the player puts between facts of a track.
const BAR_SEPARATOR: &str = "  \u{B7}  ";

/// The options, in the order the settings page lists them.
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub enum BarOption {
    Chapter = 0,
    Progress,
    Page,
    Battery,
    Clock,
}

pub const OPTION_COUNT: usize = 5;
pub const OPTIONS: [BarOption; OPTION_COUNT] =
    [BarOption::Chapter, BarOption::Progress, BarOption::Page, BarOption::Battery, BarOption::Clock];

// A plain array, which tools/extract_strings.py can read (see the C).
const BAR_TAGS: [&str; OPTION_COUNT] = [
    "ebookbar_bar_show_chapter",
    "ebookbar_bar_show_progress",
    "ebookbar_bar_show_page",
    "ebookbar_bar_show_battery",
    "ebookbar_bar_show_clock",
];

/// What each option is called on disk, and whether it starts on. The progress
/// line starts on because it is what a reader who changed nothing sees of where
/// they are.
const KEYS: [(&str, bool); OPTION_COUNT] =
    [("bar_chapter", true), ("bar_progress", true), ("bar_page", false), ("bar_battery", false), ("bar_clock", false)];

/// What the progress line measures. One that fills over a chapter says how far
/// the chapter has to go; one over the book how much book is left. Neither is
/// the other, so it is asked rather than assumed.
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub enum Scope {
    Book = 0,
    Chapter,
}

pub const SCOPES: [Scope; 2] = [Scope::Book, Scope::Chapter];
const SCOPE_TAGS: [&str; 2] = ["ebookbar_book", "chapter"];

pub fn option_tag(which: BarOption) -> &'static str {
    BAR_TAGS[which as usize]
}

pub fn option(which: BarOption) -> bool {
    let (key, on) = KEYS[which as usize];
    config::ebook().get_int("ebook", key, on as i64) != 0
}

pub fn set_option(which: BarOption, on: bool) {
    let mut c = config::ebook();
    c.set_int("ebook", KEYS[which as usize].0, on as i64);
    c.save();
}

pub fn scope_tag(scope: Scope) -> &'static str {
    SCOPE_TAGS[scope as usize]
}

pub fn scope() -> Scope {
    if config::ebook().get_int("ebook", "bar_progress_scope", 0) == Scope::Chapter as i64 {
        Scope::Chapter
    } else {
        Scope::Book
    }
}

pub fn set_scope(scope: Scope) {
    let mut c = config::ebook();
    c.set_int("ebook", "bar_progress_scope", scope as i64);
    c.save();
}

fn options() -> [bool; OPTION_COUNT] {
    OPTIONS.map(option)
}

fn height_for(o: [bool; OPTION_COUNT]) -> i32 {
    let mut height = 0;
    // The battery is taller than the words but sits on the same line.
    if o[0] || o[2] || o[3] || o[4] {
        height += if o[3] { BATTERY_ICON_SIZE } else { BAR_TEXT_HEIGHT };
    }
    if o[1] {
        height += BAR_LINE_HEIGHT + if height != 0 { BAR_GAP } else { 0 };
    }
    // With no room at all the page's last line would touch the glass.
    height + BAR_GAP
}

/// How tall the strip needs to be with the options as they are, so the page
/// above it knows how much room it has left.
pub fn height() -> i32 {
    height_for(options())
}

/// Where the reader is, as the strip needs to know it.
#[derive(Clone, Copy, Debug)]
pub struct BarState {
    pub chapter: u32,  // 0-based
    pub chapters: u32, // 0 when the book does not say
    pub book_percent: i32,
    pub chapter_percent: i32,
    pub page: i32,       // within the chapter, 1-based; 0 when unknown
    pub ink: lv_color_t, // the page's text colour: the strip belongs to the paper
}

/// The strip's objects. Copy handles; the caller positions `root`.
#[derive(Clone, Copy, Debug)]
pub struct EbookBar {
    pub root: Obj,
    pub line: Obj,
    pub facts: Obj,
    pub text: Obj,
    pub battery: Obj,
    pub charge: Obj,
    pub tail: Obj,
}

fn plain(parent: Obj) -> Obj {
    let o = Obj::create(Some(parent));
    o.remove_style_all();
    o.scrollable(false);
    o
}

impl EbookBar {
    /// Builds one inside `parent`.
    pub fn create(parent: Obj, width: i32) -> EbookBar {
        let root = plain(parent);
        root.size(width, SIZE_CONTENT);
        root.clickable(false);
        root.flex_flow(LV_FLEX_FLOW_COLUMN);
        root.flex_align(LV_FLEX_ALIGN_CENTER, LV_FLEX_ALIGN_CENTER, LV_FLEX_ALIGN_CENTER);
        root.style_pad_row(BAR_GAP, 0);

        // Two objects rather than a bar widget: a slider or a bar brings a
        // knob, a pressed state and a theme, none of which belong on paper.
        let line = plain(root);
        line.size(width - 40, BAR_LINE_HEIGHT);
        line.style_radius(BAR_LINE_HEIGHT / 2, 0);
        let fill = plain(line);
        fill.height(BAR_LINE_HEIGHT);
        fill.style_radius(BAR_LINE_HEIGHT / 2, 0);
        fill.align(LV_ALIGN_LEFT_MID, 0, 0);

        // A row rather than one label: the battery is a picture and belongs
        // beside its own number, so the text is cut in two where it goes.
        let facts = plain(root);
        facts.size(SIZE_CONTENT, SIZE_CONTENT);
        facts.flex_flow(LV_FLEX_FLOW_ROW);
        facts.flex_align(LV_FLEX_ALIGN_CENTER, LV_FLEX_ALIGN_CENTER, LV_FLEX_ALIGN_CENTER);
        facts.style_pad_column(3, 0);

        let text = Obj::label(facts);
        text.style_text_font(font::ui16(), 0);
        text.text("");

        // Fill first and shell over it, so the level shows through the hole.
        let battery = plain(facts);
        battery.size(BATTERY_ICON_SIZE, BATTERY_ICON_SIZE);
        let charge = plain(battery);
        charge.style_radius(1, 0);
        let shell = Obj::image(battery);
        shell.src(&ICON_BATTERY_SMALL);
        shell.style_image_recolor_opa(OPA_COVER, 0);
        shell.pos(0, 0);

        let tail = Obj::label(facts);
        tail.style_text_font(font::ui16(), 0);
        tail.text("");

        EbookBar { root, line, facts, text, battery, charge, tail }
    }

    /// Redraws it with the reader's current options and this position.
    pub fn refresh(&self, state: &BarState) {
        let o = options();

        if o[BarOption::Progress as usize] {
            let percent =
                if scope() == Scope::Chapter { state.chapter_percent } else { state.book_percent }.clamp(0, 100);
            self.line.hidden(false);
            self.line.style_bg_color(state.ink, 0);
            self.line.style_bg_opa(OPA_20, 0);
            if let Some(fill) = self.line.child(0) {
                fill.width(pct(percent));
                fill.style_bg_color(state.ink, 0);
                fill.style_bg_opa(OPA_70, 0);
            }
        } else {
            self.line.hidden(true);
        }

        let battery_on = o[BarOption::Battery as usize];
        let level = if battery_on { battery_level() } else { -1 };
        let hm = o[BarOption::Clock as usize].then(now_hm);
        let (head, tail) = facts_text(o, state, level, &tr("ebookbar_page_short"), hm);

        for (label, s) in [(self.text, &head), (self.tail, &tail)] {
            if s.is_empty() {
                label.hidden(true);
            } else {
                label.hidden(false);
                label.text(s);
                label.style_text_color(state.ink, 0);
                label.style_text_opa(OPA_50, 0);
            }
        }

        if !battery_on {
            self.battery.hidden(true);
            return;
        }
        self.battery.hidden(false);
        if let Some(shell) = self.battery.child(1) {
            shell.style_image_recolor(state.ink, 0);
            shell.style_image_opa(OPA_50, 0);
        }
        // The level in the page's own ink rather than green: a green battery
        // on a sepia page is the only thing on it not out of the book.
        if level <= 0 {
            self.charge.hidden(true);
        } else {
            // A nearly flat battery still has to be visible.
            let width = (BATTERY_CAVITY_W * level / 100).max(2);
            self.charge.hidden(false);
            self.charge.pos(BATTERY_CAVITY_X, BATTERY_CAVITY_Y);
            self.charge.size(width, BATTERY_CAVITY_H);
            self.charge.style_bg_color(state.ink, 0);
            self.charge.style_bg_opa(OPA_50, 0);
        }
    }
}

/// The text before the battery (ending with its level) and the clock after it.
fn facts_text(
    o: [bool; OPTION_COUNT],
    state: &BarState,
    level: i32,
    page_word: &str,
    hm: Option<(i32, i32)>,
) -> (String, String) {
    let mut head = String::new();
    let sep = |s: &mut String| {
        if !s.is_empty() {
            s.push_str(BAR_SEPARATOR);
        }
    };
    if o[BarOption::Chapter as usize] && state.chapters != 0 {
        head += &format!("{}/{}", state.chapter + 1, state.chapters);
    }
    if o[BarOption::Page as usize] && state.page > 0 {
        sep(&mut head);
        head += &format!("{page_word} {}", state.page);
    }
    let battery_on = o[BarOption::Battery as usize];
    if battery_on {
        sep(&mut head);
        head += &if level >= 0 { format!("{level}%") } else { "--%".to_string() };
    }
    let mut tail = String::new();
    if let Some((h, m)) = hm {
        // The battery counts as something in front, though in neither string.
        if !head.is_empty() || battery_on {
            tail.push_str(BAR_SEPARATOR);
        }
        tail += &format!("{h:02}:{m:02}");
    }
    (head, tail)
}

fn now_hm() -> (i32, i32) {
    let now = unsafe { libc::time(std::ptr::null_mut()) };
    let mut tm: libc::tm = unsafe { std::mem::zeroed() };
    unsafe { libc::localtime_r(&now, &mut tm) };
    (tm.tm_hour, tm.tm_min)
}

/// The battery as a number, or -1 when there is nothing to read: device_state
/// puts "!!" there when sysfs gave nothing, and "!!%" on a page is a puzzle.
fn battery_level() -> i32 {
    device_state::refresh_battery();
    parse_level(&device_state::get().battery_percent)
}

fn parse_level(text: &str) -> i32 {
    let digits: String = text.chars().take_while(char::is_ascii_digit).collect();
    digits.parse::<i32>().map_or(-1, |l| l.min(100))
}

/// A helper, no page.
pub fn screen() -> Option<Obj> {
    None
}

pub fn init(_cfg: &GuiConfig) {}

#[cfg(test)]
mod tests {
    use super::*;

    fn st() -> BarState {
        BarState { chapter: 2, chapters: 12, book_percent: 37, chapter_percent: 68, page: 7, ink: crate::lv::BLACK }
    }

    #[test]
    fn heights() {
        assert_eq!(height_for([false; 5]), BAR_GAP);
        assert_eq!(height_for([true, true, false, false, false]), 22 + 3 + 5 + 5);
        assert_eq!(height_for([false, false, false, true, false]), 26 + 5);
    }

    #[test]
    fn facts() {
        let (h, t) = facts_text([true, false, true, true, true], &st(), 80, "p.", Some((9, 5)));
        assert_eq!(h, format!("3/12{BAR_SEPARATOR}p. 7{BAR_SEPARATOR}80%"));
        assert_eq!(t, format!("{BAR_SEPARATOR}09:05"));
        let (h, t) = facts_text([false, false, false, true, true], &st(), -1, "p.", Some((23, 59)));
        assert_eq!(h, "--%");
        assert_eq!(t, format!("{BAR_SEPARATOR}23:59"));
        assert_eq!(facts_text([false; 5], &st(), -1, "p.", Some((1, 2))).1, "01:02");
        assert_eq!(parse_level("!!"), -1);
        assert_eq!(parse_level("57%"), 57);
        assert_eq!(parse_level("120"), 100);
    }

    #[test]
    fn builds_and_refreshes() {
        crate::testutil::with_lvgl(|| {
            let scr = Obj::screen();
            let bar = EbookBar::create(scr, 300);
            bar.refresh(&st());
            scr.delete();
        });
    }
}
