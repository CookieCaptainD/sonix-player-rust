//! A modal yes/no card over a dimmed page (confirm.c): the shape of every
//! "are you sure?". One exists at a time; asking again replaces it. The
//! action runs after the card has closed, so it can switch screens or start a
//! long job without pulling the dialog out from under itself.
//!
//! Built once and reused: a modal that builds and tears down its widgets on
//! every question is a leak waiting to happen on 64 MB.

use super::gui::GuiConfig;
use super::theme::{self, STYLE_CARD, STYLE_SWITCH, STYLE_TEXT, STYLE_TEXT_DIM};
use crate::lv::{self, font, sys::*, Obj, Ui, UiRef, OPA_60, OPA_COVER, SIZE_CONTENT};
use sonix_system::core::lang::tr;

const CARD_W: i32 = 400;
const BUTTON_H: i32 = 64;

static VEIL: Ui<Option<Obj>> = Ui::new(None);
static TITLE: Ui<Option<Obj>> = Ui::new(None);
static MESSAGE: Ui<Option<Obj>> = Ui::new(None);
static OK_LABEL: Ui<Option<Obj>> = Ui::new(None);
static OK_BTN: Ui<Option<Obj>> = Ui::new(None);
static CANCEL_LABEL: Ui<Option<Obj>> = Ui::new(None);
static CANCEL_BTN: Ui<Option<Obj>> = Ui::new(None);
static PENDING: UiRef<Option<Box<dyn FnOnce()>>> = UiRef::new(None);

pub fn close() {
    if let Some(v) = VEIL.get() {
        v.hidden(true);
    }
}

/// One tick after the card is down, so a callback that loads another screen
/// never does it from under the dialog it was opened by.
fn run_pending() {
    if let Some(f) = PENDING.with(|p| p.take()) {
        f();
    }
}

fn make_button(parent: Obj, text: &str, accent: bool, on_click: fn()) -> (Obj, Obj) {
    let btn = Obj::button(parent);
    btn.height(BUTTON_H);
    btn.flex_grow(1);
    btn.style_radius(12, 0);
    btn.style_border_width(0, 0);
    btn.style_shadow_width(0, 0);
    btn.on(LV_EVENT_CLICKED, move |_| on_click());
    if accent {
        btn.style_bg_color(theme::theme().accent, 0);
        btn.style_bg_opa(OPA_COVER, 0);
    } else {
        btn.add_style(&STYLE_SWITCH, 0); // the quiet neutral fill
    }
    let label = Obj::label(btn);
    label.text(&tr(text));
    label.style_text_font(font::ui24(), 0);
    label.style_text_color(if accent { lv::WHITE } else { theme::theme().text_primary }, 0);
    label.center();
    (btn, label)
}

fn wrapped(parent: Obj, style: &lv::Style, f: lv::Font) -> Obj {
    let l = Obj::label(parent);
    l.long_mode(LV_LABEL_LONG_MODE_WRAP);
    l.width(lv::pct(100));
    l.add_style(style, 0);
    l.style_text_font(f, 0);
    l.style_text_align(LV_TEXT_ALIGN_CENTER, 0);
    l
}

pub fn init(cfg: &GuiConfig) {
    if VEIL.get().is_some() {
        return;
    }
    let veil = Obj::new_obj(lv::layer_top());
    veil.size(lv::pct(100), lv::pct(100));
    veil.pos(0, 0);
    veil.style_bg_color(lv::BLACK, 0);
    veil.style_bg_opa(OPA_60, 0);
    veil.style_border_width(0, 0);
    veil.style_radius(0, 0);
    veil.style_pad_all(0, 0);
    veil.scrollable(false);
    veil.hidden(true);
    // Taps on the surround are swallowed, not a "no": a scan or a deletion is
    // worth an explicit answer.
    veil.on(LV_EVENT_CLICKED, |_| {});

    let card = Obj::new_obj(veil);
    card.width(CARD_W.min(cfg.screen_width - 40));
    card.height(SIZE_CONTENT);
    card.center();
    card.add_style(&STYLE_CARD, 0);
    card.style_radius(18, 0);
    card.style_border_width(0, 0);
    card.style_shadow_width(0, 0);
    card.style_pad_all(22, 0);
    card.style_pad_gap(14, 0);
    card.scrollable(false);
    card.flex_flow(LV_FLEX_FLOW_COLUMN);
    card.flex_align(LV_FLEX_ALIGN_START, LV_FLEX_ALIGN_CENTER, LV_FLEX_ALIGN_CENTER);

    TITLE.set(Some(wrapped(card, &STYLE_TEXT, font::ui26())));
    MESSAGE.set(Some(wrapped(card, &STYLE_TEXT_DIM, font::ui22())));

    let buttons = Obj::new_obj(card);
    buttons.width(lv::pct(100));
    buttons.height(BUTTON_H);
    buttons.style_bg_opa(0, 0);
    buttons.style_border_width(0, 0);
    buttons.style_pad_all(0, 0);
    buttons.style_pad_gap(12, 0);
    buttons.scrollable(false);
    buttons.flex_flow(LV_FLEX_FLOW_ROW);
    buttons.flex_align(LV_FLEX_ALIGN_CENTER, LV_FLEX_ALIGN_CENTER, LV_FLEX_ALIGN_CENTER);

    let (cb, cl) = make_button(buttons, "cancel", false, || {
        PENDING.with(|p| *p = None);
        close();
    });
    let (ob, ol) = make_button(buttons, "ok", true, || {
        close();
        lv::async_call(run_pending);
    });
    CANCEL_BTN.set(Some(cb));
    CANCEL_LABEL.set(Some(cl));
    OK_BTN.set(Some(ob));
    OK_LABEL.set(Some(ol));
    VEIL.set(Some(veil));
    theme::register_refresh(refresh_theme);
}

/// Built under the theme active at startup; the accent fill and the cancel
/// label carry local colours, which win over the shared style.
fn refresh_theme() {
    if let Some(b) = OK_BTN.get() {
        b.style_bg_color(theme::theme().accent, 0);
    }
    if let Some(l) = CANCEL_LABEL.get() {
        l.style_text_color(theme::theme().text_primary, 0);
    }
}

/// `message` None for a title-only question; `ok_label` the accent button's
/// text ("Scan", "Delete"), None for "OK". Keys, translated here.
pub fn show(title: Option<&str>, message: Option<&str>, ok_label: Option<&str>, on_ok: Option<Box<dyn FnOnce()>>) {
    let Some(veil) = VEIL.get() else { return };
    PENDING.with(|p| *p = on_ok);
    TITLE.obj().text(&title.map(tr).unwrap_or_default());
    let m = MESSAGE.obj();
    match message.filter(|s| !s.is_empty()) {
        Some(s) => {
            m.text(&tr(s));
            m.hidden(false);
        }
        None => m.hidden(true),
    }
    OK_LABEL.obj().text(&tr(ok_label.filter(|s| !s.is_empty()).unwrap_or("ok")));
    // In case the theme changed while the dialog was hidden.
    refresh_theme();
    if let Some(c) = CANCEL_BTN.get() {
        c.hidden(false);
    }
    veil.hidden(false);
    veil.move_foreground();
}

/// The same card with one button: something to be told, not asked. Two
/// buttons that do the same thing ask a question that was never put.
pub fn notice(title: &str, message: Option<&str>) {
    show(Some(title), message, Some("ok"), None);
    if let Some(c) = CANCEL_BTN.get() {
        c.hidden(true);
    }
}
