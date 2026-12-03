//! The filter over a list: a funnel in the page's corner opens a field under
//! the heading with the keyboard below; what is typed narrows the list a
//! moment after the last key (textmatch's three stages, run by the page), and
//! the full list is back as soon as the field is empty again or closed.
//!
//! Several pages own one each; a bar is a handle into a table, as keyboards
//! are. The page passes a tag (which of its panels) and two plain functions:
//! one gets the query, the other the room the list has left.

use crate::lv::{self, font, sys::*, Image, Obj, Timer, Ui, UiRef};
use crate::lv::{OPA_70, OPA_TRANSP};
use crate::shell::gui::GuiConfig;
use crate::shell::icons::*;
use crate::shell::keyboard::{self, Accept, Keyboard};
use crate::shell::settingsrow;
use crate::shell::theme::{self, STYLE_CARD, STYLE_ICON};
use sonix_system::core::lang::tr;
use std::sync::OnceLock;

/// How long typing must pause before the list is narrowed.
pub const DEBOUNCE_MS: u32 = 300;
const FIELD_H: i32 = 62;
const FIELD_GAP: i32 = 10;
/// What the open bar takes off the top of the list.
pub const BAR_H: i32 = FIELD_H + FIELD_GAP;
pub const KEYBOARD_H: i32 = 316;

#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub struct FilterBar(usize);

#[derive(Clone, Copy)]
struct Bar {
    field: Obj,
    clear: Obj,
    kb: Keyboard,
    /// The funnel's glyph, lit while the bar is open.
    glyph: Option<Obj>,
    tag: usize,
    on_change: fn(usize, &str),
    on_layout: fn(usize),
    shown: bool,
}

static BARS: UiRef<Vec<Bar>> = UiRef::new(Vec::new());
static DEBOUNCE: Ui<Option<Timer>> = Ui::new(None);
/// The bar whose text the timer is waiting to hand over.
static PENDING: Ui<Option<usize>> = Ui::new(None);
/// The bar typed in last: the one the accept key belongs to.
static ACTIVE: Ui<Option<usize>> = Ui::new(None);

fn bar(fb: FilterBar) -> Option<Bar> {
    BARS.with(|b| b.get(fb.0).copied())
}

fn set_shown(fb: FilterBar, shown: bool) {
    BARS.with(|b| {
        if let Some(x) = b.get_mut(fb.0) {
            x.shown = shown;
        }
    });
}

// ---------------------------------------------------------------------------
// The funnel: drawn here, one more white bitmap like the generated icons.
// ---------------------------------------------------------------------------

const FUNNEL_PX: u32 = 34;

/// The funnel's outline in a 24-unit box, stroked 2 units wide.
const FUNNEL: [(f32, f32); 6] = [(3.0, 4.0), (21.0, 4.0), (14.0, 12.5), (14.0, 20.5), (10.0, 18.5), (10.0, 12.5)];

fn segment_distance(p: (f32, f32), a: (f32, f32), b: (f32, f32)) -> f32 {
    let (dx, dy) = (b.0 - a.0, b.1 - a.1);
    let len2 = dx * dx + dy * dy;
    let t = if len2 > 0.0 { (((p.0 - a.0) * dx + (p.1 - a.1) * dy) / len2).clamp(0.0, 1.0) } else { 0.0 };
    let (cx, cy) = (a.0 + t * dx - p.0, a.1 + t * dy - p.1);
    (cx * cx + cy * cy).sqrt()
}

/// The funnel's coverage, 0..=255 per pixel, row by row.
fn funnel_alpha(px: u32) -> Vec<u8> {
    const SUB: u32 = 4;
    let scale = 24.0 / px as f32;
    let mut out = Vec::with_capacity((px * px) as usize);
    for y in 0..px {
        for x in 0..px {
            let mut hit = 0;
            for sy in 0..SUB {
                for sx in 0..SUB {
                    let p = ((x as f32 + (sx as f32 + 0.5) / SUB as f32) * scale, (y as f32 + (sy as f32 + 0.5) / SUB as f32) * scale);
                    let near = (0..FUNNEL.len()).any(|k| segment_distance(p, FUNNEL[k], FUNNEL[(k + 1) % FUNNEL.len()]) <= 1.0);
                    hit += near as u32;
                }
            }
            out.push((hit * 255 / (SUB * SUB)) as u8);
        }
    }
    out
}

struct Funnel(Icon);
// The pixels are leaked and never written again.
unsafe impl Sync for Funnel {}
unsafe impl Send for Funnel {}

/// The funnel glyph, white, for the image recolour to tint.
pub fn icon_funnel() -> &'static Icon {
    static F: OnceLock<Funnel> = OnceLock::new();
    &F.get_or_init(|| {
        let px: &'static mut [u8] = Box::leak(funnel_alpha(FUNNEL_PX).into_iter().flat_map(|a| [255, 255, 255, a]).collect::<Vec<u8>>().into_boxed_slice());
        // 16: ARGB8888, as the generated icons are.
        let header = Image::header(16, FUNNEL_PX, FUNNEL_PX, FUNNEL_PX * 4);
        Funnel(Icon::from_image(Image::new(header, px.as_ptr(), px.len() as u32)))
    })
    .0
}

// ---------------------------------------------------------------------------
// The bar
// ---------------------------------------------------------------------------

fn paint(fb: FilterBar) {
    let Some(b) = bar(fb) else { return };
    if let Some(g) = b.glyph {
        let t = theme::theme();
        g.style_image_recolor(if b.shown { t.accent } else { t.text_primary }, 0);
    }
}

fn refresh_clear(b: &Bar) {
    b.clear.hidden(b.field.ta_get_text().is_empty());
}

fn deliver(i: usize) {
    let Some(b) = bar(FilterBar(i)) else { return };
    let text = b.field.ta_get_text();
    (b.on_change)(b.tag, &text);
}

/// What the timer was holding back, now.
fn flush() {
    if let Some(t) = DEBOUNCE.get() {
        t.pause();
    }
    if let Some(i) = PENDING.replace(None) {
        deliver(i);
    }
}

fn changed(i: usize) {
    let Some(b) = bar(FilterBar(i)) else { return };
    refresh_clear(&b);
    if !b.shown {
        return;
    }
    // Another bar's wait is over the moment this one is typed in.
    if PENDING.get().is_some_and(|p| p != i) {
        flush();
    }
    PENDING.set(Some(i));
    ACTIVE.set(Some(i));
    if let Some(t) = DEBOUNCE.get() {
        t.reset();
        t.resume();
    }
}

fn keyboard_show(fb: FilterBar, visible: bool) {
    let Some(b) = bar(fb) else { return };
    keyboard::set_visible(b.kb, visible);
    if visible {
        keyboard::obj(b.kb).move_foreground();
    }
    (b.on_layout)(b.tag);
}

/// The accent key: the list now, and the keys out of the way.
fn accept() {
    flush();
    if let Some(i) = ACTIVE.get() {
        keyboard_show(FilterBar(i), false);
    }
}

/// A bar on `screen`, under the heading, closed. `funnel` is the corner
/// button that opens it (its first child the glyph to light).
pub fn create(screen: Obj, cfg: &GuiConfig, funnel: Option<Obj>, tag: usize, on_change: fn(usize, &str), on_layout: fn(usize)) -> FilterBar {
    if DEBOUNCE.get().is_none() {
        let t = Timer::new(DEBOUNCE_MS, |t| {
            t.pause();
            if let Some(i) = PENDING.replace(None) {
                deliver(i);
            }
        });
        t.pause();
        DEBOUNCE.set(Some(t));
        theme::register_refresh(paint_all);
    }
    let i = BARS.with(|b| b.len());
    let top = settingsrow::content_top(cfg);

    let field = Obj::textarea(screen);
    field.ta_one_line(true);
    field.ta_placeholder(&tr("filter_placeholder"));
    field.size(cfg.screen_width - 2 * cfg.padding, FIELD_H);
    field.scrollbar_mode(LV_SCROLLBAR_MODE_OFF);
    field.align(LV_ALIGN_TOP_LEFT, cfg.padding, top);
    field.add_style(&STYLE_CARD, 0);
    field.style_radius(12, 0);
    field.style_border_width(0, 0);
    field.style_shadow_width(0, 0);
    field.style_pad_all(14, 0);
    field.style_pad_right(60, 0);
    field.style_text_font(font::ui24(), 0);
    field.on(LV_EVENT_VALUE_CHANGED, move |_| changed(i));
    field.on(LV_EVENT_CLICKED, move |_| {
        ACTIVE.set(Some(i));
        keyboard_show(FilterBar(i), true);
    });
    keyboard::style_caret(field);
    field.hidden(true);

    let clear = Obj::button(screen);
    clear.size(56, 56);
    clear.align(LV_ALIGN_TOP_RIGHT, -cfg.padding - 4, top + (FIELD_H - 56) / 2);
    clear.style_bg_opa(OPA_TRANSP, 0);
    clear.style_shadow_width(0, 0);
    clear.style_border_width(0, 0);
    clear.style_pad_all(0, 0);
    clear.hidden(true);
    clear.on(LV_EVENT_CLICKED, move |_| {
        if let Some(b) = bar(FilterBar(i)) {
            b.field.ta_text("");
            refresh_clear(&b);
        }
        // Emptied by hand: the whole list straight away.
        PENDING.set(Some(i));
        flush();
        keyboard_show(FilterBar(i), true);
    });
    let ci = Obj::image(clear);
    ci.src(&*ICON_CLEAR);
    ci.add_style(&STYLE_ICON, 0);
    ci.style_image_opa(OPA_70, 0);
    ci.center();

    let kb = keyboard::create(screen, cfg.screen_width, KEYBOARD_H, field, Accept::Icon(&ICON_CHECK), accept);
    keyboard::set_visible(kb, false);

    let glyph = funnel.and_then(|f| f.child(0));
    BARS.with(|b| b.push(Bar { field, clear, kb, glyph, tag, on_change, on_layout, shown: false }));
    FilterBar(i)
}

fn paint_all() {
    let n = BARS.with(|b| b.len());
    (0..n).for_each(|i| paint(FilterBar(i)));
}

pub fn is_shown(fb: FilterBar) -> bool {
    bar(fb).is_some_and(|b| b.shown)
}

pub fn keyboard_visible(fb: FilterBar) -> bool {
    bar(fb).is_some_and(|b| keyboard::is_visible(b.kb))
}

/// What the bar holds; "" while it is closed.
pub fn text(fb: FilterBar) -> String {
    bar(fb).filter(|b| b.shown).map(|b| b.field.ta_get_text()).unwrap_or_default()
}

/// Opens the bar with the keyboard up.
pub fn open(fb: FilterBar) {
    let Some(b) = bar(fb) else { return };
    set_shown(fb, true);
    b.field.hidden(false);
    b.field.move_foreground();
    b.clear.move_foreground();
    refresh_clear(&b);
    ACTIVE.set(Some(fb.0));
    paint(fb);
    keyboard_show(fb, true);
}

/// Closes the bar; a list that was narrowed is whole again.
pub fn close(fb: FilterBar) {
    let Some(b) = bar(fb) else { return };
    let had = !b.field.ta_get_text().is_empty();
    if PENDING.get() == Some(fb.0) {
        PENDING.set(None);
    }
    b.field.ta_text("");
    // Only now: emptying the field above must not start the timer.
    set_shown(fb, false);
    b.field.hidden(true);
    b.clear.hidden(true);
    keyboard::set_visible(b.kb, false);
    paint(fb);
    (b.on_layout)(b.tag);
    if had {
        (b.on_change)(b.tag, "");
    }
}

/// Closed without a word to the page: another list is about to replace
/// the one it narrowed.
pub fn reset(fb: FilterBar) {
    let Some(b) = bar(fb) else { return };
    if PENDING.get() == Some(fb.0) {
        PENDING.set(None);
    }
    set_shown(fb, false);
    b.field.ta_text("");
    b.field.hidden(true);
    b.clear.hidden(true);
    keyboard::set_visible(b.kb, false);
    paint(fb);
}

/// The funnel's click: open, or close when open.
pub fn toggle(fb: FilterBar) {
    if is_shown(fb) {
        close(fb);
    } else {
        open(fb);
    }
}

/// The keys away (the page left, the list scrolled); the text stays.
pub fn hide_keyboard(fb: FilterBar) {
    if keyboard_visible(fb) {
        keyboard_show(fb, false);
    }
}

/// Where a list that starts at `top` and runs to the bottom of the screen
/// goes while this bar is as it is: (y, height).
pub fn list_area(fb: FilterBar, top: i32, screen_h: i32) -> (i32, i32) {
    let y = top + if is_shown(fb) { BAR_H } else { 0 };
    let h = screen_h - y - if keyboard_visible(fb) { KEYBOARD_H } else { 0 };
    (y, h.max(60))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn funnel_is_drawn() {
        let a = funnel_alpha(FUNNEL_PX);
        assert_eq!(a.len(), (FUNNEL_PX * FUNNEL_PX) as usize);
        // The rim across the top is solid, the inside and the corners empty.
        let at = |x: u32, y: u32| a[(y * FUNNEL_PX + x) as usize];
        assert!(at(FUNNEL_PX / 2, (4.0 * FUNNEL_PX as f32 / 24.0) as u32) > 200);
        assert_eq!(at(FUNNEL_PX / 2, FUNNEL_PX / 3), 0);
        assert_eq!(at(0, FUNNEL_PX - 1), 0);
    }

    #[test]
    fn segment_distances() {
        assert_eq!(segment_distance((0.0, 1.0), (0.0, 0.0), (2.0, 0.0)), 1.0);
        assert_eq!(segment_distance((3.0, 0.0), (0.0, 0.0), (2.0, 0.0)), 1.0);
    }
}
