//! The small card in the middle of the screen for a moment (toast.c): a line
//! of text, with or without a glyph, on the confirmation dialog's card. Built
//! once. success (green tick), error (red alert), plain (nothing to celebrate
//! or warn about); the text is a translation key.

use super::gui::GuiConfig;
use super::icons::{ICON_CIRCLE_ALERT, ICON_CIRCLE_CHECK, ICON_LOADER_BIG};
use super::spinner;
use super::theme::{STYLE_CARD, STYLE_TEXT};
use crate::lv::{self, font, sys::*, Image, Obj, Timer, Ui, OPA_60, SIZE_CONTENT};
use sonix_system::core::lang::tr;

const TOAST_MS: u32 = 1400;
/// A longer sentence stays up longer: this much more per character past
/// QUICK_CHARS, up to MAX_MS.
const QUICK_CHARS: usize = 40;
const MS_PER_CHAR: u32 = 35;
const MAX_MS: u32 = 5000;
const WIDTH: i32 = 260;
/// Past this many characters the card widens: four lines at the narrow width
/// make a tall thin column of a sentence.
const WIDE_CHARS: usize = 60;
const WIDE_WIDTH: i32 = 380;
const SIDE_MARGIN: i32 = 30;
/// The least height with a glyph above the text; without one none, or a
/// single line sits lost in an empty box.
const HEIGHT: i32 = 200;
/// Adwaita's success green and its red.
const GREEN: lv_color_t = lv::rgb(0x2e, 0xc2, 0x7e);
const RED: lv_color_t = lv::rgb(0xe0, 0x1b, 0x24);

static VEIL: Ui<Option<Obj>> = Ui::new(None);
static CARD: Ui<Option<Obj>> = Ui::new(None);
static ICON: Ui<Option<Obj>> = Ui::new(None);
static LABEL: Ui<Option<Obj>> = Ui::new(None);
static HIDE: Ui<Option<Timer>> = Ui::new(None);
/// The busy card's spinner, alive only while it shows.
static BUSY_SPINNER: Ui<Option<Obj>> = Ui::new(None);
/// The busy card is about background work: a tap off it may put it away.
static BUSY_DISMISSABLE: Ui<bool> = Ui::new(false);

fn display_res() -> (i32, i32) {
    unsafe {
        let d = lv_display_get_default();
        (lv_display_get_horizontal_resolution(d), lv_display_get_vertical_resolution(d))
    }
}

fn drop_spinner() {
    if let Some(s) = BUSY_SPINNER.replace(None) {
        s.delete();
    }
}

fn dismiss() {
    if BUSY_SPINNER.get().is_some() {
        if !BUSY_DISMISSABLE.get() {
            return; // only busy_end() takes the busy card away
        }
        drop_spinner();
        BUSY_DISMISSABLE.set(false);
    }
    if let Some(v) = VEIL.get() {
        v.hidden(true);
    }
    if let Some(t) = HIDE.get() {
        t.pause();
    }
}

pub fn init(_cfg: &GuiConfig) {
    // The veil the notices and the confirmation dialog use, so a confirmation
    // and a warning read as the same kind of object. A tap off the card takes
    // it away early; the card swallows its own.
    let veil = Obj::new_obj(lv::layer_top());
    veil.hidden(true);
    veil.size(lv::pct(100), lv::pct(100));
    veil.pos(0, 0);
    veil.style_bg_color(lv::BLACK, 0);
    veil.style_bg_opa(OPA_60, 0);
    veil.bare();
    veil.clickable(true);
    veil.on(LV_EVENT_CLICKED, |_| dismiss());

    let card = Obj::new_obj(veil);
    card.size(WIDTH, SIZE_CONTENT);
    card.style_max_height(display_res().1 - 2 * SIDE_MARGIN, 0);
    card.center();
    card.add_style(&STYLE_CARD, 0);
    card.style_radius(20, 0);
    card.style_border_width(0, 0);
    card.style_shadow_width(0, 0);
    card.style_pad_all(20, 0);
    card.style_pad_gap(16, 0);
    card.scrollable(false);
    card.clickable(true);
    card.flex_flow(LV_FLEX_FLOW_COLUMN);
    card.flex_align(LV_FLEX_ALIGN_CENTER, LV_FLEX_ALIGN_CENTER, LV_FLEX_ALIGN_CENTER);

    let icon = Obj::image(card);
    icon.src(&*ICON_CIRCLE_CHECK);
    icon.tint(GREEN);

    let label = Obj::label(card);
    label.text("");
    label.add_style(&STYLE_TEXT, 0);
    label.style_text_font(font::ui24(), 0);
    label.style_text_align(LV_TEXT_ALIGN_CENTER, 0);
    label.long_mode(LV_LABEL_LONG_MODE_WRAP);
    label.width(lv::pct(100));

    let t = Timer::new(TOAST_MS, |_| dismiss());
    t.pause();
    VEIL.set(Some(veil));
    CARD.set(Some(card));
    ICON.set(Some(icon));
    LABEL.set(Some(label));
    HIDE.set(Some(t));
}

/// The card's width and least height for `text`, with or without something
/// above it.
fn fit_card(card: Obj, text: &str, above: bool) {
    let mut width = WIDTH;
    if text.len() > WIDE_CHARS {
        width = (display_res().0 - 2 * SIDE_MARGIN).min(WIDE_WIDTH).max(WIDTH);
    }
    card.width(width);
    card.height(SIZE_CONTENT);
    card.style_min_height(if above { HEIGHT } else { 0 }, 0);
}

fn shown_for(text: &str) -> u32 {
    let extra = text.len().saturating_sub(QUICK_CHARS) as u32 * MS_PER_CHAR;
    (TOAST_MS + extra).min(MAX_MS)
}

fn put_up(veil: Obj) {
    veil.hidden(false);
    veil.move_foreground();
}

/// No glyph leaves the text alone, centred by the flex layout once the image
/// is hidden (out of the flow).
fn show(glyph: Option<&'static Image>, colour: lv_color_t, text: &str) {
    let (Some(card), Some(veil), Some(icon), Some(label)) = (CARD.get(), VEIL.get(), ICON.get(), LABEL.get()) else {
        return;
    };
    drop_spinner();
    BUSY_DISMISSABLE.set(false);
    let shown = tr(text);
    match glyph {
        Some(g) => {
            icon.src(g);
            icon.style_image_recolor(colour, 0);
            icon.hidden(false);
        }
        None => icon.hidden(true),
    }
    fit_card(card, &shown, glyph.is_some());
    label.text(&shown);
    put_up(veil);
    if let Some(t) = HIDE.get() {
        t.set_period(shown_for(&shown));
        t.reset();
        t.resume();
    }
}

pub fn success(text: &str) {
    show(Some(&ICON_CIRCLE_CHECK), GREEN, text)
}
pub fn error(text: &str) {
    show(Some(&ICON_CIRCLE_ALERT), RED, text)
}
pub fn plain(text: &str) {
    show(None, GREEN, text)
}
/// The green card with the caller's glyph: a bookmark saved wears a bookmark.
pub fn glyph(g: &'static Image, text: &str) {
    show(Some(g), GREEN, text)
}

/// A spinner instead of a glyph, for work the user waits on. Stays, and a tap
/// does not take it away, until busy_end() or the next toast.
pub fn busy(text: &str) {
    let (Some(card), Some(veil), Some(icon), Some(label)) = (CARD.get(), VEIL.get(), ICON.get(), LABEL.get()) else {
        return;
    };
    BUSY_DISMISSABLE.set(false);
    if let Some(t) = HIDE.get() {
        t.pause();
    }
    icon.hidden(true);
    if BUSY_SPINNER.get().is_none() {
        let s = spinner::create(card, &ICON_LOADER_BIG);
        s.move_to_index(0);
        BUSY_SPINNER.set(Some(s));
    }
    let shown = tr(text);
    fit_card(card, &shown, true);
    label.text(&shown);
    put_up(veil);
}

pub fn busy_end() {
    if BUSY_SPINNER.get().is_none() {
        return;
    }
    drop_spinner();
    BUSY_DISMISSABLE.set(false);
    if let Some(v) = VEIL.get() {
        v.hidden(true);
    }
}

/// For work that goes on whether or not anybody waits: a tap off the card
/// puts it away, and it is not brought back.
pub fn busy_dismissable(text: &str) {
    busy(text);
    BUSY_DISMISSABLE.set(true);
}

pub fn busy_showing() -> bool {
    BUSY_SPINNER.get().is_some()
}
