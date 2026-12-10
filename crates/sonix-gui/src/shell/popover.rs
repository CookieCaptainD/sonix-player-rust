//! A small modal menu by the control that asked for it (popover.c), iOS
//! style: the page stays visible, a dim veil catches taps, a compact card
//! with a few actions appears by the anchor. One at a time.

use super::icons::ICON_CHECK;
use super::theme::{self, STYLE_CARD, STYLE_CARD_PRESSED, STYLE_TEXT};
use crate::lv::{self, font, sys::*, Obj, Ui, UiRef, OPA_20, OPA_60, OPA_TRANSP, SIZE_CONTENT};
use sonix_system::core::lang::tr;
use std::rc::Rc;

const MAX_ITEMS: usize = 8;
const WIDTH: i32 = 284;
const RADIUS: i32 = 16;
/// Gap between the anchor and the card, and to the screen edges.
const MARGIN: i32 = 10;
const ROW_HEIGHT: i32 = 62;

/// One entry. `checked` puts a tick at the right, for a menu that is a choice
/// between alternatives (Qobuz audio quality) rather than a list of actions.
#[derive(Clone)]
pub struct Item {
    pub label: String,
    /// Called after the popover has closed.
    pub action: Option<Rc<dyn Fn()>>,
    pub checked: bool,
}

impl Item {
    pub fn new(label: &str, action: impl Fn() + 'static) -> Item {
        Item { label: label.into(), action: Some(Rc::new(action)), checked: false }
    }
    pub fn checked(mut self, on: bool) -> Item {
        self.checked = on;
        self
    }
}

static VEIL: Ui<Option<Obj>> = Ui::new(None);
static CARD: Ui<Option<Obj>> = Ui::new(None);
static ITEMS: UiRef<Vec<Item>> = UiRef::new(Vec::new());

pub fn close() {
    if let Some(v) = VEIL.get() {
        v.hidden(true);
    }
}

/// Builds the hidden veil and card once (gui init).
pub fn init() {
    if VEIL.get().is_some() {
        return;
    }
    let veil = Obj::new_obj(lv::layer_top());
    veil.size(lv::pct(100), lv::pct(100));
    veil.style_bg_color(lv::BLACK, 0);
    veil.style_bg_opa(OPA_60, 0); // heavy dim: the menu owns the screen
    veil.style_border_width(0, 0);
    veil.style_radius(0, 0);
    veil.style_pad_all(0, 0);
    veil.scrollable(false);
    veil.hidden(true);
    veil.on(LV_EVENT_CLICKED, |_| close());

    let card = Obj::new_obj(veil);
    card.width(WIDTH);
    card.height(SIZE_CONTENT);
    card.add_style(&STYLE_CARD, 0);
    card.style_radius(RADIUS, 0);
    card.style_border_width(0, 0);
    card.style_pad_all(8, 0);
    card.style_pad_gap(0, 0);
    card.style_shadow_width(0, 0);
    card.flex_flow(LV_FLEX_FLOW_COLUMN);
    card.scrollable(false);
    // A tap on the card must not fall through to the veil.
    card.event_bubble(false);
    VEIL.set(Some(veil));
    CARD.set(Some(card));
}

fn clicked(index: usize) {
    // Close first: the action may open another page.
    let item = ITEMS.with(|v| v.get(index).cloned());
    close();
    if let Some(a) = item.and_then(|i| i.action) {
        a();
    }
}

/// Opens the menu near `anchor` (at most 7 items shown).
pub fn show(anchor: Obj, items: &[Item]) {
    let (Some(veil), Some(card)) = (VEIL.get(), CARD.get()) else { return };
    if items.is_empty() {
        return;
    }
    let items = &items[..items.len().min(MAX_ITEMS)];
    ITEMS.with(|v| *v = items.to_vec());
    card.clean();
    let t = theme::theme();
    for (i, it) in items.iter().enumerate() {
        let row = Obj::button(card);
        // One line tall, taller when a translated label needs two.
        row.size(lv::pct(100), SIZE_CONTENT);
        row.style_min_height(ROW_HEIGHT, 0);
        row.style_pad_ver(12, 0);
        // With a tick a row (text left, mark right); without, a column, which
        // the two-line text of long entries needs.
        row.flex_flow(if it.checked { LV_FLEX_FLOW_ROW } else { LV_FLEX_FLOW_COLUMN });
        row.flex_align(
            if it.checked { LV_FLEX_ALIGN_START } else { LV_FLEX_ALIGN_CENTER },
            LV_FLEX_ALIGN_CENTER,
            LV_FLEX_ALIGN_START,
        );
        row.style_bg_opa(OPA_TRANSP, 0);
        row.add_style(&STYLE_CARD_PRESSED, LV_STATE_PRESSED);
        row.style_radius(10, 0);
        row.style_border_width(0, 0);
        row.style_shadow_width(0, 0);
        row.style_pad_hor(14, 0);
        row.on(LV_EVENT_CLICKED, move |_| clicked(i));

        let label = Obj::label(row);
        label.text(&tr(&it.label));
        label.add_style(&STYLE_TEXT, 0);
        label.style_text_font(font::ui24(), 0);
        // Left on both lines: a menu is read down its left edge.
        label.style_text_align(LV_TEXT_ALIGN_LEFT, 0);
        if it.checked {
            label.flex_grow(1);
            let check = Obj::image(row);
            check.src(&*ICON_CHECK);
            check.tint(t.accent);
        } else {
            label.width(lv::pct(100));
        }
        // A hairline between rows, not after the last.
        if i + 1 < items.len() {
            let sep = Obj::new_obj(card);
            sep.size(lv::pct(94), 1);
            sep.style_bg_color(t.text_secondary, 0);
            sep.style_bg_opa(OPA_20, 0);
            sep.style_border_width(0, 0);
        }
    }
    // Below the anchor when there is room, above otherwise; slid sideways to
    // stay on screen.
    let a = anchor.coords();
    card.update_layout();
    let (sw, sh, ch) = (veil.get_width(), veil.get_height(), card.get_height());
    let x = (a.x1 + (a.x2 - a.x1) / 2 - WIDTH / 2).max(MARGIN).min(sw - MARGIN - WIDTH);
    let mut y = a.y2 + MARGIN;
    if y + ch > sh - MARGIN {
        y = a.y1 - MARGIN - ch;
    }
    card.pos(x, y.max(MARGIN));
    veil.hidden(false);
    veil.move_foreground();
}
