//! Custom accent picker (Appearance > Custom accent): HSV sliders, a live
//! preview, OK commits and leaving restores the persisted accent.

use crate::lv::{self, font, sys::*, Obj, Ui, OPA_30, OPA_COVER, RADIUS_CIRCLE, SIZE_CONTENT};
use crate::screens;
use crate::shell::gui::GuiConfig;
use crate::shell::theme::{self, STYLE_ACCENT_BG, STYLE_CARD, STYLE_CARD_PRESSED, STYLE_TEXT, STYLE_TEXT_DIM};
use crate::shell::{settingsrow, switcher};
use sonix_system::core::lang::tr;

const PREVIEW_SIZE: i32 = 116;
const TRACK_H: i32 = 18;

static PREVIEW_SWATCH: Ui<Option<Obj>> = Ui::new(None);
static PREVIEW_LABEL: Ui<Option<Obj>> = Ui::new(None);
static HUE_SLIDER: Ui<Option<Obj>> = Ui::new(None);
static SAT_SLIDER: Ui<Option<Obj>> = Ui::new(None);
static BRI_SLIDER: Ui<Option<Obj>> = Ui::new(None);
static HUE_VALUE: Ui<Option<Obj>> = Ui::new(None);
static SAT_VALUE: Ui<Option<Obj>> = Ui::new(None);
static BRI_VALUE: Ui<Option<Obj>> = Ui::new(None);
static OK_LABEL: Ui<Option<Obj>> = Ui::new(None);
static COMMITTED: Ui<bool> = Ui::new(false);
static TOUCHED: Ui<bool> = Ui::new(false);

pub fn screen() -> Option<Obj> {
    screens::ACCENTPAGE.get()
}

fn slider_val(s: &Ui<Option<Obj>>) -> i32 {
    s.get().map_or(0, |o| o.get_slider_value())
}

fn picked_color() -> lv_color_t {
    let h = slider_val(&HUE_SLIDER) as u16;
    let s = ((slider_val(&SAT_SLIDER) * 255 + 50) / 100) as u8;
    let v = ((slider_val(&BRI_SLIDER) * 255 + 50) / 100) as u8;
    theme::hsv(h, s, v)
}

fn set_label(o: &Ui<Option<Obj>>, txt: &str) {
    if let Some(l) = o.get() { l.text(txt); }
}

fn update_ui() {
    let (h, s, b) = (slider_val(&HUE_SLIDER), slider_val(&SAT_SLIDER), slider_val(&BRI_SLIDER));
    set_label(&HUE_VALUE, &h.to_string());
    set_label(&SAT_VALUE, &s.to_string());
    set_label(&BRI_VALUE, &b.to_string());
    let c = picked_color();
    if let Some(sw) = PREVIEW_SWATCH.get() {
        sw.style_bg_color(c, 0);
    }
    if let Some(l) = PREVIEW_LABEL.get() {
        l.style_text_color(theme::on_color(c), 0);
    }
}

fn on_changed() {
    TOUCHED.set(true);
    update_ui();
}

fn on_released() {
    if switcher::back_drag_active() { return; }
    TOUCHED.set(true);
    update_ui();
    theme::preview_accent(picked_color());
}

fn on_ok(_: lv::Event) {
    if switcher::back_drag_active() { return; }
    if !TOUCHED.get() {
        theme::restore_accent();
        COMMITTED.set(true);
        if let Some(s) = screens::APPEARANCE.get() { switcher::switch_screen_return_to(s); }
        return;
    }
    COMMITTED.set(true);
    theme::set_accent_custom(picked_color());
    if let Some(s) = screens::APPEARANCE.get() { switcher::switch_screen_return_to(s); }
}

fn on_loaded(_: lv::Event) {
    COMMITTED.set(false);
    TOUCHED.set(false);
    let (h, s, b) = theme::rgb_to_hsv(theme::accent_color());
    if let Some(sl) = HUE_SLIDER.get() { sl.slider_value(h as i32, false); }
    if let Some(sl) = SAT_SLIDER.get() { sl.slider_value(s as i32, false); }
    if let Some(sl) = BRI_SLIDER.get() { sl.slider_value(b as i32, false); }
    update_ui();
}

fn on_unloaded(_: lv::Event) {
    if !COMMITTED.get() {
        theme::restore_accent();
    }
    COMMITTED.set(false);
}

fn refresh_theme() {
    theme::apply_slider_knob(HUE_SLIDER.get());
    theme::apply_slider_knob(SAT_SLIDER.get());
    theme::apply_slider_knob(BRI_SLIDER.get());
    if let Some(l) = OK_LABEL.get() {
        l.style_text_color(theme::on_accent(), 0);
    }
}

fn make_slider_card(parent: Obj, tag: &str, low: i32, high: i32) -> (Obj, Obj) {
    let card = Obj::new_obj(parent);
    card.width(lv::pct(100));
    card.height(92);
    card.add_style(&STYLE_CARD, 0);
    card.style_radius(12, 0);
    card.style_border_width(0, 0);
    card.style_shadow_width(0, 0);
    card.style_pad_hor(20, 0);
    card.style_pad_ver(8, 0);
    card.scrollable(false);
    card.event_bubble(true);

    let name = Obj::label(card);
    name.text(&tr(tag));
    name.add_style(&STYLE_TEXT, 0);
    name.style_text_font(font::ui24(), 0);
    name.align(LV_ALIGN_TOP_LEFT, 0, 0);

    let value = Obj::label(card);
    value.text("");
    value.add_style(&STYLE_TEXT_DIM, 0);
    value.style_text_font(font::ui24(), 0);
    value.align(LV_ALIGN_TOP_RIGHT, 0, 0);

    let slider = Obj::slider(card);
    slider.width(lv::pct(100));
    slider.height(TRACK_H);
    slider.slider_range(low, high);
    slider.add_style(&theme::STYLE_SLIDER_TRACK, LV_PART_MAIN);
    slider.add_style(&STYLE_ACCENT_BG, LV_PART_INDICATOR);
    slider.style_radius(RADIUS_CIRCLE, LV_PART_MAIN);
    slider.style_radius(RADIUS_CIRCLE, LV_PART_INDICATOR);
    slider.style_radius(RADIUS_CIRCLE, LV_PART_KNOB);
    slider.style_bg_color(lv::WHITE, LV_PART_KNOB);
    slider.style_pad_all(8, LV_PART_KNOB);
    slider.style_shadow_width(8, LV_PART_KNOB);
    slider.style_shadow_opa(OPA_30, LV_PART_KNOB);
    slider.style_shadow_color(lv::BLACK, LV_PART_KNOB);
    slider.style_shadow_offset_y(1, LV_PART_KNOB);
    theme::apply_slider_knob(Some(slider));
    slider.align(LV_ALIGN_BOTTOM_MID, 0, -8);
    slider.on(LV_EVENT_VALUE_CHANGED, move |_| on_changed());
    slider.on(LV_EVENT_RELEASED, move |_| on_released());

    (slider, value)
}

pub fn init(cfg: &GuiConfig) {
    let screen = screens::ACCENTPAGE.get().unwrap_or_else(|| {
        let s = Obj::screen();
        screens::ACCENTPAGE.set(Some(s));
        s
    });
    let container = settingsrow::page(screen, cfg, "appearance_custom_accent");

    let preview_card = Obj::new_obj(container);
    preview_card.width(lv::pct(100));
    preview_card.height(140);
    preview_card.add_style(&STYLE_CARD, 0);
    preview_card.style_radius(12, 0);
    preview_card.style_border_width(0, 0);
    preview_card.style_shadow_width(0, 0);
    preview_card.scrollable(false);
    preview_card.event_bubble(true);

    let swatch = Obj::new_obj(preview_card);
    swatch.size(PREVIEW_SIZE, PREVIEW_SIZE);
    swatch.style_radius(RADIUS_CIRCLE, 0);
    swatch.style_border_width(0, 0);
    swatch.style_shadow_width(0, 0);
    swatch.style_bg_color(theme::accent_color(), 0);
    swatch.style_bg_opa(OPA_COVER, 0);
    swatch.scrollable(false);
    swatch.center();

    let pl = Obj::label(swatch);
    pl.text("Aa");
    pl.style_text_font(font::ui32(), 0);
    pl.style_text_color(theme::on_accent(), 0);
    pl.center();
    PREVIEW_SWATCH.set(Some(swatch));
    PREVIEW_LABEL.set(Some(pl));

    let note = Obj::label(container);
    note.long_mode(LV_LABEL_LONG_MODE_WRAP);
    note.width(lv::pct(100));
    note.add_style(&STYLE_TEXT_DIM, 0);
    note.style_text_font(font::ui18(), 0);
    note.text(&tr("appearance_custom_accent_note"));

    let (h, hv) = make_slider_card(container, "appearance_hue", 0, 359);
    let (s, sv) = make_slider_card(container, "appearance_saturation", 0, 100);
    let (b, bv) = make_slider_card(container, "appearance_brightness", 20, 100);
    HUE_SLIDER.set(Some(h)); HUE_VALUE.set(Some(hv));
    SAT_SLIDER.set(Some(s)); SAT_VALUE.set(Some(sv));
    BRI_SLIDER.set(Some(b)); BRI_VALUE.set(Some(bv));

    let actions = Obj::new_obj(container);
    actions.size(lv::pct(100), SIZE_CONTENT);
    actions.style_bg_opa(0, 0);
    actions.style_border_width(0, 0);
    actions.style_pad_all(0, 0);
    actions.scrollable(false);
    actions.flex_flow(LV_FLEX_FLOW_ROW);
    actions.flex_align(LV_FLEX_ALIGN_CENTER, LV_FLEX_ALIGN_CENTER, LV_FLEX_ALIGN_CENTER);

    let ok = Obj::button(actions);
    ok.size(SIZE_CONTENT, 64);
    ok.style_pad_hor(34, 0);
    ok.style_radius(RADIUS_CIRCLE, 0);
    ok.style_shadow_width(0, 0);
    ok.style_border_width(0, 0);
    ok.add_style(&STYLE_ACCENT_BG, 0);
    ok.add_style(&STYLE_CARD_PRESSED, LV_STATE_PRESSED);
    let ol = Obj::label(ok);
    ol.text(&tr("ok"));
    ol.style_text_font(font::ui24(), 0);
    ol.style_text_color(theme::on_accent(), 0);
    ol.center();
    OK_LABEL.set(Some(ol));
    ok.on(LV_EVENT_CLICKED, on_ok);

    screen.on(LV_EVENT_SCREEN_LOADED, on_loaded);
    screen.on(LV_EVENT_SCREEN_UNLOADED, on_unloaded);
    theme::register_refresh(refresh_theme);
}
