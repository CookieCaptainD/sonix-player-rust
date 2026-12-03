//! The row shape every settings page shares (settingsrow.c): the height,
//! radius and text of a file browser row, so a list of settings and a list
//! of tracks read as one interface. Names and titles are translation keys,
//! translated here; a name that is no key comes back unchanged.

use super::gui::GuiConfig;
use super::icons::ICON_CHEVRON_RIGHT;
use super::switcher;
use super::theme::{
    self, STYLE_ACCENT_BG, STYLE_CARD, STYLE_CARD_PRESSED, STYLE_ICON, STYLE_SCREEN, STYLE_SLIDER_TRACK,
    STYLE_SWITCH, STYLE_SWITCH_CHECKED, STYLE_TEXT, STYLE_TEXT_DIM,
};
use crate::fonts;
use crate::lv::{self, font, prop, sys::*, Event, Font, Obj, UiRef, OPA_30, OPA_60, OPA_COVER, OPA_TRANSP};
use crate::lv::{RADIUS_CIRCLE, SIZE_CONTENT};
use crate::nowplaying::player;
use sonix_system::core::lang::tr;

/// Matches the floating back button the heading sits beside.
const CORNER_BTN_SIZE: i32 = 56;
/// Gap between two corner buttons; the larger of the pages' values.
const CORNER_SLOT_GAP: i32 = 6;
const ROW_HEIGHT: i32 = 100;
const TOGGLE_SLIDER_OPEN_H: i32 = 180;
/// Thicker than Adwaita's trough: 6 px on this panel is a hairline.
const SLIDER_TRACK_HEIGHT: i32 = 10;
const SLIDER_TICK_WIDTH: i32 = 3;
const SLIDER_TICK_HEIGHT: i32 = 6;
/// Past this many positions the marks read as a dotted line.
const SLIDER_TICK_MAX_STEPS: i32 = 16;
const ROW_RADIUS: i32 = 12;
const ROW_GAP: i32 = 8;
const ROW_LABEL_GAP: i32 = 12;
/// The switch and the gap the name must not reach into.
const TOGGLE_RESERVED: i32 = 68 + 16;
/// A fingertip is wider than the switch is tall.
const SWITCH_TOUCH_MARGIN: i32 = 24;
const MAX_TITLES: usize = 160;
const MAX_SLIDERS: usize = 16;

/// Every heading, so a change of text size can fit them again.
static TITLES: UiRef<Vec<Obj>> = UiRef::new(Vec::new());
static SLIDERS: UiRef<Vec<Obj>> = UiRef::new(Vec::new());
/// Rows whose name wraps (name_lines) rather than stepping down.
static LINE_ROWS: UiRef<Vec<Obj>> = UiRef::new(Vec::new());

fn text_width(text: &str, f: Font) -> i32 {
    let mut p = lv_point_t::default();
    lv::with_cstr(text, |s| unsafe { lv_text_get_size(&mut p, s, f.0, 0, 0, LV_COORD_MAX as i32, LV_TEXT_FLAG_NONE) });
    p.x
}

fn refit_titles() {
    for t in TITLES.with(|v| v.clone()) {
        fit_title(t, t.get_style_width(LV_PART_MAIN));
    }
}

/// The heading, beside the back button and centred on it.
pub fn title(screen: Obj, cfg: &GuiConfig, text: &str) -> Obj {
    let label = Obj::label(screen);
    label.text(&tr(text));
    label.add_style(&STYLE_TEXT, 0);
    label.style_text_font(font::ui32(), 0);
    label.long_mode(LV_LABEL_LONG_MODE_DOTS);
    let left = cfg.padding + CORNER_BTN_SIZE + 14;
    let width = cfg.screen_width - left - cfg.padding - CORNER_BTN_SIZE - 14;
    label.width(width);
    // One line: pinned, so a long name truncates instead of growing the header.
    label.height(font::ui32().line_height());
    fit_title(label, width);
    label.align(LV_ALIGN_TOP_LEFT, left, cfg.top_bar_height + cfg.padding + 10);
    let first = TITLES.with(|v| v.is_empty());
    if first {
        fonts::register_change(refit_titles);
    }
    if TITLES.with(|v| v.len()) < MAX_TITLES {
        TITLES.with(|v| v.push(label));
        label.on(LV_EVENT_DELETE, move |_| TITLES.with(|v| v.retain(|x| *x != label)));
    }
    label
}

/// Where a page's content starts, clear of the heading and corner buttons.
pub fn content_top(cfg: &GuiConfig) -> i32 {
    cfg.top_bar_height + cfg.padding + CORNER_BTN_SIZE + cfg.padding
}

/// The scaffolding (title + column container); returns the container.
pub fn page(screen: Obj, cfg: &GuiConfig, title_key: &str) -> Obj {
    screen.add_style(&STYLE_SCREEN, 0);
    title(screen, cfg, title_key);
    let top = content_top(cfg);
    let c = Obj::new_obj(screen);
    c.size(lv::pct(100), cfg.screen_height - top);
    c.align(LV_ALIGN_TOP_LEFT, 0, top);
    c.style_bg_opa(0, 0);
    c.style_border_width(0, 0);
    c.style_radius(0, 0);
    c.style_pad_hor(cfg.padding, 0);
    c.flex_flow(LV_FLEX_FLOW_COLUMN);
    c.flex_align(LV_FLEX_ALIGN_START, LV_FLEX_ALIGN_CENTER, LV_FLEX_ALIGN_CENTER);
    c.style_pad_gap(ROW_GAP, 0);
    // No player sheet here (a stray drag would pull it over the option), but
    // the swipe-back must start on the body.
    switcher::attach_back_gesture(Some(c));
    // Every page reopens at the top; reset on unload, invisibly (on load it
    // would run before pages rebuilding in SCREEN_LOADED have content).
    screen.on(LV_EVENT_SCREEN_UNLOADED, move |_| c.scroll_to_y(0, false));
    c
}

/// Steps the heading font down instead of truncating it, down to 24.
fn fit_title(label: Obj, width: i32) {
    let steps = [font::ui32(), font::ui28(), font::ui26(), font::ui24()];
    // A DOTS label keeps the shortened form; NULL restores the full text.
    unsafe { lv_label_set_text(label.raw(), std::ptr::null()) };
    let text = label.get_text();
    if text.is_empty() || width <= 0 {
        return;
    }
    for (i, f) in steps.iter().enumerate() {
        if text_width(&text, *f) <= width || i + 1 == steps.len() {
            label.style_text_font(*f, 0);
            label.height(f.line_height());
            break;
        }
    }
}

/// The same for a row name: only when it does not fit, and only on change
/// (this runs from a layout event).
fn fit_row_label(label: Obj, width: i32) {
    let steps = [font::ui24(), font::ui22(), font::ui20()];
    let text = label.get_text();
    if text.is_empty() || width <= 0 {
        return;
    }
    for (i, f) in steps.iter().enumerate() {
        if text_width(&text, *f) <= width || i + 1 == steps.len() {
            if label.get_text_font(LV_PART_MAIN) != *f {
                label.style_text_font(*f, 0);
            }
            return;
        }
    }
}

/// The width beside the chevron or value: neither belongs to the name.
fn name_room(row: Obj) -> Option<(Obj, i32)> {
    let label = row.child(0).filter(|l| l.is_label())?;
    let mut avail = row.content_width();
    if let Some(right) = row.child(1) {
        avail -= right.get_width() + ROW_LABEL_GAP;
    }
    Some((label, avail))
}

fn fit_row(row: Obj) {
    if LINE_ROWS.with(|v| v.contains(&row)) {
        return;
    }
    if let Some((label, avail)) = name_room(row) {
        fit_row_label(label, avail);
    }
}

/// Narrows a heading to clear `buttons` corner controls; 0 gives a page
/// without any the whole width.
pub fn title_corner_slots(title: Option<Obj>, cfg: &GuiConfig, buttons: i32) {
    let Some(title) = title.filter(|_| buttons >= 0) else { return };
    let left = cfg.padding + CORNER_BTN_SIZE + 14;
    let reserved = if buttons > 0 { buttons * CORNER_BTN_SIZE + (buttons - 1) * CORNER_SLOT_GAP } else { 0 };
    let width = cfg.screen_width - left - cfg.padding - reserved - 14;
    title.width(width);
    fit_title(title, width);
}

/// The heading page() built, found by class.
pub fn page_title(screen: Obj) -> Option<Obj> {
    screen.children().find(|c| c.is_label())
}

/// The richer rows' card, tall enough for a control under the name.
fn make_card(parent: Obj, name: &str, with_value: bool, height: i32) -> (Obj, Option<Obj>) {
    let card = Obj::new_obj(parent);
    card.width(lv::pct(100));
    card.height(height);
    card.add_style(&STYLE_CARD, 0);
    card.style_radius(ROW_RADIUS, 0);
    card.style_border_width(0, 0);
    card.style_shadow_width(0, 0);
    card.style_pad_hor(20, 0);
    card.style_pad_ver(14, 0);
    card.scrollable(false);
    // Presses on the body reach the page, so the swipe-back starts here too.
    card.event_bubble(true);
    let label = Obj::label(card);
    label.text(&tr(name));
    label.add_style(&STYLE_TEXT, 0);
    label.style_text_font(font::ui24(), 0);
    label.align(LV_ALIGN_TOP_LEFT, 0, 0);
    let value = with_value.then(|| {
        let v = Obj::label(card);
        v.add_style(&STYLE_TEXT_DIM, 0);
        v.style_text_font(font::ui24(), 0);
        v.align(LV_ALIGN_TOP_RIGHT, 0, 0);
        v
    });
    (card, value)
}

fn refresh_theme() {
    for s in SLIDERS.with(|v| v.clone()) {
        theme::apply_slider_knob(Some(s));
    }
}

/// The Adwaita slider: thin round trough, accent fill, white knob on a
/// shadow. Shared styles, so the accent is not frozen at build time.
fn make_slider(card: Obj, steps: i32, cb: Option<Box<dyn FnMut(Event)>>) -> Obj {
    let s = Obj::slider(card);
    s.width(lv::pct(100));
    s.height(SLIDER_TRACK_HEIGHT);
    // 0..steps-1: the value is an index into a list of choices.
    s.slider_range(0, if steps > 1 { steps - 1 } else { 1 });
    unsafe { lv_slider_set_mode(s.raw(), LV_SLIDER_MODE_NORMAL) };
    s.add_style(&STYLE_SLIDER_TRACK, LV_PART_MAIN);
    s.style_radius(RADIUS_CIRCLE, LV_PART_INDICATOR);
    s.add_style(&STYLE_ACCENT_BG, LV_PART_INDICATOR);
    s.style_radius(RADIUS_CIRCLE, LV_PART_KNOB);
    s.style_bg_color(lv::WHITE, LV_PART_KNOB);
    theme::apply_slider_knob(Some(s));
    let n = SLIDERS.with(|v| v.len());
    if n < MAX_SLIDERS {
        if n == 0 {
            theme::register_refresh(refresh_theme);
        }
        SLIDERS.with(|v| v.push(s));
    }
    s.style_pad_all(8, LV_PART_KNOB);
    s.style_shadow_width(8, LV_PART_KNOB);
    s.style_shadow_opa(OPA_30, LV_PART_KNOB);
    s.style_shadow_color(lv::BLACK, LV_PART_KNOB);
    s.style_shadow_offset_y(1, LV_PART_KNOB);
    if let Some(mut cb) = cb {
        s.on(LV_EVENT_VALUE_CHANGED, move |e| cb(e));
    }
    s
}

/// A light notch, inside the track, on the accent fill and the trough alike.
fn tick(parent: Obj, x: i32, y: i32) {
    let t = Obj::new_obj(parent);
    t.size(SLIDER_TICK_WIDTH, SLIDER_TICK_HEIGHT);
    t.pos(x, y);
    t.style_radius(RADIUS_CIRCLE, 0);
    t.style_bg_color(lv::WHITE, 0);
    t.style_bg_opa(OPA_60, 0);
    t.style_border_width(0, 0);
    t.clickable(false);
    t.scrollable(false);
}

/// A mark on every stop but the ends; the slider must be laid out.
fn make_ticks(parent: Obj, slider: Obj, steps: i32, y: i32) {
    if steps > SLIDER_TICK_MAX_STEPS {
        return;
    }
    let (x, w) = (slider.get_x(), slider.get_width());
    for i in 1..steps - 1 {
        tick(parent, x + ((w - SLIDER_TICK_WIDTH) * i) / (steps - 1), y);
    }
}

/// A card with a name, its value on the right and a stepped slider under it.
/// The caller turns a position into a value and writes the label.
pub fn slider(parent: Obj, name: &str, steps: i32, cb: impl FnMut(Event) + 'static) -> (Obj, Obj, Obj) {
    let (card, value) = make_card(parent, name, true, 140);
    let s = make_slider(card, steps, Some(Box::new(cb)));
    s.align(LV_ALIGN_BOTTOM_MID, 0, -18);
    card.update_layout();
    make_ticks(card, s, steps, s.get_y() + (SLIDER_TRACK_HEIGHT - SLIDER_TICK_HEIGHT) / 2);
    (card, value.unwrap(), s)
}

/// A switch as every page draws it: 68 x 36, a touch area larger than it,
/// changing on a tap only -- never at the end of a drag or scroll that started
/// on it (LVGL flips checkables on RELEASED; CLICKED is what a drag never
/// produces). `cb` gets VALUE_CHANGED with the new state set.
pub fn switch(parent: Obj, cb: Option<Box<dyn FnMut(Event)>>) -> Obj {
    let sw = Obj::switch(parent);
    sw.size(68, 36);
    unsafe { lv_obj_set_checkable(sw.raw(), false) };
    sw.ext_click_area(SWITCH_TOUCH_MARGIN);
    // Shared styles: a hand-set colour keeps the palette it was built under.
    sw.add_style(&STYLE_SWITCH, LV_PART_MAIN);
    sw.add_style(&STYLE_SWITCH_CHECKED, LV_PART_INDICATOR | LV_STATE_CHECKED);
    sw.on(LV_EVENT_CLICKED, move |_| {
        if sw.has_state(LV_STATE_DISABLED) || player::sheet_drag_active() || switcher::back_drag_active() {
            return;
        }
        sw.set_state(LV_STATE_CHECKED, !sw.checked());
        sw.send_event(LV_EVENT_VALUE_CHANGED, std::ptr::null_mut());
    });
    if let Some(mut cb) = cb {
        sw.on(LV_EVENT_VALUE_CHANGED, move |e| cb(e));
    }
    sw
}

/// The card with a switch on the right instead of a value.
pub fn toggle(parent: Obj, name: &str, cb: impl FnMut(Event) + 'static) -> (Obj, Obj) {
    let (card, _) = make_card(parent, name, false, ROW_HEIGHT);
    // On the midline, stopping before the switch, at most two lines.
    let label = card.child(0).unwrap();
    label.align(LV_ALIGN_LEFT_MID, 0, 0);
    label.long_mode(LV_LABEL_LONG_MODE_WRAP);
    label.width(lv::pct(100));
    label.style_max_width(lv::pct(100), 0);
    label.style_pad_right(TOGGLE_RESERVED, 0);
    let t = switch(card, Some(Box::new(cb)));
    t.align(LV_ALIGN_RIGHT_MID, 0, 0);
    (card, t)
}

/// The parts of a toggle+slider card.
#[derive(Clone, Copy)]
struct ToggleSlider {
    card: Obj,
    name: Obj,
    toggle: Obj,
    value: Obj,
    slider: Obj,
    ticks: Obj,
}

static TOGGLE_SLIDERS: UiRef<Vec<ToggleSlider>> = UiRef::new(Vec::new());

/// Grows the card to show the slider or collapses it to a toggle row; on
/// every switch change and once at startup.
pub fn toggle_slider_expanded(card: Option<Obj>, expanded: bool) {
    let Some(card) = card else { return };
    let Some(ts) = TOGGLE_SLIDERS.with(|v| v.iter().find(|t| t.card == card).copied()) else { return };
    card.height(if expanded { TOGGLE_SLIDER_OPEN_H } else { ROW_HEIGHT });
    for o in [ts.slider, ts.ticks, ts.value] {
        o.hidden(!expanded);
    }
    if expanded {
        // Name and switch up to the first line, the slider below.
        ts.name.align(LV_ALIGN_TOP_LEFT, 0, 0);
        ts.toggle.align(LV_ALIGN_TOP_RIGHT, 0, -4);
    } else {
        ts.name.align(LV_ALIGN_LEFT_MID, 0, 0);
        ts.toggle.align(LV_ALIGN_RIGHT_MID, 0, 0);
    }
}

/// Name and switch on the top line, a stepped slider with its value under
/// them: an option whose "how long" only means anything while it is on.
/// Returns (card, switch, value, slider), built open.
pub fn toggle_slider(
    parent: Obj,
    name: &str,
    steps: i32,
    toggle_cb: impl FnMut(Event) + 'static,
    slider_cb: impl FnMut(Event) + 'static,
) -> (Obj, Obj, Obj, Obj) {
    let (card, _) = make_card(parent, name, false, TOGGLE_SLIDER_OPEN_H);
    let name_label = card.child(0).unwrap();
    name_label.align(LV_ALIGN_TOP_LEFT, 0, 0);
    let t = switch(card, Some(Box::new(toggle_cb)));
    t.align(LV_ALIGN_TOP_RIGHT, 0, -4);
    let value = Obj::label(card);
    value.add_style(&STYLE_TEXT_DIM, 0);
    value.style_text_font(font::ui22(), 0);
    value.align(LV_ALIGN_TOP_LEFT, 0, 42);
    let s = make_slider(card, steps, Some(Box::new(slider_cb)));
    s.align(LV_ALIGN_BOTTOM_MID, 0, -10);
    s.ext_click_area(20);
    // The marks in a box of their own, so the card can hide them as a group.
    card.update_layout();
    let ticks = Obj::new_obj(card);
    ticks.size(s.get_width(), SLIDER_TICK_HEIGHT);
    ticks.pos(s.get_x(), s.get_y() + (SLIDER_TRACK_HEIGHT - SLIDER_TICK_HEIGHT) / 2);
    ticks.style_bg_opa(OPA_TRANSP, 0);
    ticks.style_border_width(0, 0);
    ticks.style_pad_all(0, 0);
    ticks.scrollable(false);
    ticks.clickable(false);
    ticks.update_layout();
    if steps <= SLIDER_TICK_MAX_STEPS {
        for i in 1..steps - 1 {
            tick(ticks, ((s.get_width() - SLIDER_TICK_WIDTH) * i) / (steps - 1), 0);
        }
    }
    TOGGLE_SLIDERS.with(|v| v.push(ToggleSlider { card, name: name_label, toggle: t, value, slider: s, ticks }));
    (card, t, value, s)
}

/// The chevron of a row, if it has one: its only image.
fn row_chevron(row: Obj) -> Option<Obj> {
    row.children().find(|c| c.check_type(&raw const lv_image_class))
}

/// The "on" green at full strength, or back to the quiet themed chevron.
pub fn chevron_active(row: Option<Obj>, active: bool) {
    let Some(c) = row.and_then(row_chevron) else { return };
    if active {
        c.tint(lv::rgb(46, 194, 126));
        c.style_image_opa(OPA_COVER, 0);
    } else {
        c.remove_local_prop(prop::IMAGE_RECOLOR, 0);
        c.remove_local_prop(prop::IMAGE_RECOLOR_OPA, 0);
        c.style_image_opa(OPA_60, 0);
    }
}

/// A row without the chevron: an action that opens no page.
pub fn action(parent: Obj, name: &str, cb: impl FnMut(Event) + 'static) -> Obj {
    let (row, _) = add(parent, name, false, cb);
    if let Some(c) = row_chevron(row) {
        c.delete();
    }
    row
}

/// A section heading between groups: an album's disc-heading face, no card.
pub fn heading(parent: Obj, title: &str) -> Obj {
    let h = Obj::label(parent);
    h.text(&tr(title));
    h.long_mode(LV_LABEL_LONG_MODE_WRAP);
    h.width(lv::pct(100));
    h.add_style(&STYLE_TEXT_DIM, 0);
    h.style_text_font(font::ui20_bold(), 0);
    h.style_pad_top(14, 0);
    h.style_pad_hor(6, 0);
    h
}

/// A row: name on the left, the value (if asked for) on the right, or a
/// chevron for a row that opens something. Clicks that end a swipe across
/// the row do not reach `cb`.
pub fn add(parent: Obj, name: &str, with_value: bool, mut cb: impl FnMut(Event) + 'static) -> (Obj, Option<Obj>) {
    let row = Obj::button(parent);
    row.width(lv::pct(100));
    row.height(ROW_HEIGHT);
    row.add_style(&STYLE_CARD, 0);
    row.add_style(&STYLE_CARD_PRESSED, LV_STATE_PRESSED);
    row.style_radius(ROW_RADIUS, 0);
    row.style_shadow_width(0, 0);
    row.style_pad_hor(20, 0);
    // Presses bubble to the page, so the swipe-back can start on a row.
    row.event_bubble(true);
    row.on(LV_EVENT_CLICKED, move |e| {
        if !player::sheet_drag_active() && !switcher::back_drag_active() {
            cb(e);
        }
    });
    let label = Obj::label(row);
    label.text(&tr(name));
    label.add_style(&STYLE_TEXT, 0);
    label.style_text_font(font::ui24(), 0);
    label.align(LV_ALIGN_LEFT_MID, 0, 0);
    // The name steps down when it does not fit, once the row has a width; the
    // style event is how a text size change reaches a row of fixed size.
    row.on(LV_EVENT_SIZE_CHANGED, |e| fit_row(e.target()));
    row.on(LV_EVENT_STYLE_CHANGED, |e| fit_row(e.target()));
    let value = if with_value {
        let v = Obj::label(row);
        v.add_style(&STYLE_TEXT_DIM, 0);
        v.style_text_font(font::ui24(), 0);
        v.align(LV_ALIGN_RIGHT_MID, 0, 0);
        // A value changing later changes the room left for the name.
        v.on(LV_EVENT_SIZE_CHANGED, move |_| fit_row(row));
        Some(v)
    } else {
        let c = Obj::image(row);
        c.src(&*ICON_CHEVRON_RIGHT);
        c.add_style(&STYLE_ICON, 0);
        c.style_image_opa(OPA_60, 0);
        c.align(LV_ALIGN_RIGHT_MID, 0, 0);
        None
    };
    (row, value)
}

/// The row's own name label (the AirPods row says which model it is).
pub fn name_label(row: Option<Obj>) -> Option<Obj> {
    row.and_then(|r| r.child(0))
}

fn fit_row_lines(row: Obj) {
    if let Some((label, avail)) = name_room(row) {
        if avail > 0 && label.get_style_width(LV_PART_MAIN) != avail {
            label.width(avail);
        }
    }
}

/// For a name that is data (a search result, a preset): it keeps its size
/// and wraps to at most `lines` lines, ending in an ellipsis.
pub fn name_lines(row: Option<Obj>, lines: i32) {
    let Some(row) = row else { return };
    let Some(label) = name_label(Some(row)).filter(|_| lines >= 1) else { return };
    LINE_ROWS.with(|v| v.push(row));
    label.style_text_font(font::ui24(), 0);
    label.long_mode(LV_LABEL_LONG_MODE_DOTS);
    label.height(SIZE_CONTENT);
    let lh = font::ui24().line_height();
    label.style_max_height(lines * lh + (lines - 1) * label.get_text_line_space(LV_PART_MAIN), 0);
    row.on(LV_EVENT_SIZE_CHANGED, |e| fit_row_lines(e.target()));
    row.on(LV_EVENT_DELETE, move |_| LINE_ROWS.with(|v| v.retain(|x| *x != row)));
    fit_row_lines(row);
}

// ---------------------------------------------------------------------------
// Pill cards: a setting that is a choice (ReplayGain off / track / album).
// ---------------------------------------------------------------------------

fn pill_card(parent: Obj) -> Obj {
    let card = Obj::new_obj(parent);
    card.width(lv::pct(100));
    card.height(SIZE_CONTENT);
    card.add_style(&STYLE_CARD, 0);
    card.style_radius(12, 0);
    card.style_border_width(0, 0);
    card.style_shadow_width(0, 0);
    card.style_pad_all(20, 0);
    card.style_pad_row(18, 0);
    card.scrollable(false);
    card.event_bubble(true);
    card.flex_flow(LV_FLEX_FLOW_COLUMN);
    card.flex_align(LV_FLEX_ALIGN_START, LV_FLEX_ALIGN_START, LV_FLEX_ALIGN_START);
    card
}

fn plain_box(parent: Obj, flow: lv_flex_flow_t) -> Obj {
    let b = Obj::new_obj(parent);
    b.size(lv::pct(100), SIZE_CONTENT);
    b.style_bg_opa(0, 0);
    b.style_border_width(0, 0);
    b.style_pad_all(0, 0);
    b.scrollable(false);
    b.event_bubble(true);
    b.flex_flow(flow);
    b
}

fn pills_row(card: Obj) -> Obj {
    let p = plain_box(card, LV_FLEX_FLOW_ROW_WRAP);
    p.style_pad_gap(12, 0);
    p.flex_align(LV_FLEX_ALIGN_START, LV_FLEX_ALIGN_CENTER, LV_FLEX_ALIGN_START);
    p
}

/// Name, switch, and a row of pills the caller shows with the switch.
/// Returns (card, switch, pills).
pub fn toggle_pills(parent: Obj, title: &str, toggle_cb: Option<Box<dyn FnMut(Event)>>) -> (Obj, Obj, Obj) {
    let card = pill_card(parent);
    let head = plain_box(card, LV_FLEX_FLOW_ROW);
    head.flex_align(LV_FLEX_ALIGN_SPACE_BETWEEN, LV_FLEX_ALIGN_CENTER, LV_FLEX_ALIGN_CENTER);
    head.style_pad_gap(12, 0);
    let name = Obj::label(head);
    name.text(&tr(title));
    name.add_style(&STYLE_TEXT, 0);
    name.style_text_font(font::ui24(), 0);
    // What the switch leaves, wrapping: long titles must not run under it.
    name.long_mode(LV_LABEL_LONG_MODE_WRAP);
    name.flex_grow(1);
    let t = switch(head, toggle_cb);
    (card, t, pills_row(card))
}

/// The same without the switch: a choice that is always one of its options.
pub fn pills(parent: Obj, title: &str) -> (Obj, Obj) {
    let card = pill_card(parent);
    let name = Obj::label(card);
    name.text(&tr(title));
    name.add_style(&STYLE_TEXT, 0);
    name.style_text_font(font::ui24(), 0);
    (card, pills_row(card))
}

fn pill_make(parent: Obj, text: &str, value: i32, cb: fn(Event, i32)) -> Obj {
    let b = Obj::button(parent);
    b.size(SIZE_CONTENT, 56);
    b.style_pad_hor(26, 0);
    b.style_radius(RADIUS_CIRCLE, 0); // Adwaita pill
    b.style_shadow_width(0, 0);
    b.style_border_width(0, 0);
    b.on(LV_EVENT_CLICKED, move |e| cb(e, value));
    let l = Obj::label(b);
    l.text(text);
    l.style_text_font(font::ui22(), 0);
    l.center();
    b
}

/// One pill; `value` reaches the callback.
pub fn pill(parent: Obj, text: &str, value: i32, cb: fn(Event, i32)) -> Obj {
    pill_make(parent, &tr(text), value, cb)
}

/// A pill whose text is a number and a unit ("+3 dB"), not translated.
pub fn pill_text(parent: Obj, text: &str, value: i32, cb: fn(Event, i32)) -> Obj {
    pill_make(parent, text, value, cb)
}

/// The chosen one or not; again after a theme change (hand-set colours).
pub fn pill_active(pill: Option<Obj>, active: bool) {
    let Some(p) = pill else { return };
    let t = theme::theme();
    p.style_bg_color(if active { t.accent } else { t.surface_pressed }, 0);
    if let Some(l) = p.child(0) {
        l.style_text_color(if active { lv::WHITE } else { t.text_primary }, 0);
    }
}

// ---------------------------------------------------------------------------
// A length of time on two wheels (the sleep timers): the clock's look, quiet
// dimmed digits, the chosen row on a soft accent highlight.
// ---------------------------------------------------------------------------

#[derive(Clone, Copy, Default)]
pub struct Duration {
    pub card: Option<Obj>,
    pub toggle: Option<Obj>,
    /// Hidden while the switch is off; the card shrinks with it.
    pub wheels: Option<Obj>,
    pub hours: Option<Obj>,
    pub minutes: Option<Obj>,
}

fn paint_roller(r: Option<Obj>) {
    let Some(r) = r else { return };
    let t = theme::theme();
    r.style_text_color(t.text_secondary, 0);
    r.style_bg_color(t.surface_pressed, LV_PART_SELECTED);
    r.style_text_color(t.accent, LV_PART_SELECTED);
}

fn wheel_numbers(last: i32, two_digits: bool) -> String {
    (0..=last).map(|v| if two_digits { format!("{v:02}") } else { v.to_string() }).collect::<Vec<_>>().join("\n")
}

fn make_roller(parent: Obj, options: &str, width: i32, change: Option<fn(Event)>) -> Obj {
    let r = Obj::roller(parent);
    r.roller_options(options, LV_ROLLER_MODE_NORMAL);
    r.width(width);
    r.style_bg_opa(OPA_TRANSP, 0);
    r.style_border_width(0, 0);
    r.style_shadow_width(0, 0);
    r.style_text_font(font::ui24(), 0);
    r.style_text_line_space(14, 0);
    r.style_bg_opa(OPA_COVER, LV_PART_SELECTED);
    r.style_radius(10, LV_PART_SELECTED);
    r.style_text_font(font::ui24_bold(), LV_PART_SELECTED);
    paint_roller(Some(r));
    if let Some(cb) = change {
        r.on(LV_EVENT_VALUE_CHANGED, cb);
    }
    // After the font and line spacing: it sizes the box from the font in force.
    r.roller_visible_rows(3);
    r
}

/// The unit beside a wheel, "h" and "min" as everywhere a length is printed.
fn wheel_unit(parent: Obj, text: &str) {
    let l = Obj::label(parent);
    l.text(text);
    l.add_style(&STYLE_TEXT_DIM, 0);
    l.style_text_font(font::ui22(), 0);
}

/// `change` fires on either wheel; read the answer with duration_minutes.
pub fn toggle_duration(parent: Obj, title: &str, toggle_cb: Option<Box<dyn FnMut(Event)>>, change: Option<fn(Event)>) -> Duration {
    let (card, t, wheels) = toggle_pills(parent, title, toggle_cb);
    wheels.flex_align(LV_FLEX_ALIGN_CENTER, LV_FLEX_ALIGN_CENTER, LV_FLEX_ALIGN_CENTER);
    wheels.style_pad_gap(10, 0);
    let hours = make_roller(wheels, &wheel_numbers(23, false), 76, change);
    wheel_unit(wheels, "h");
    let minutes = make_roller(wheels, &wheel_numbers(59, true), 86, change);
    wheel_unit(wheels, "min");
    Duration { card: Some(card), toggle: Some(t), wheels: Some(wheels), hours: Some(hours), minutes: Some(minutes) }
}

/// A length on two wheels under a title, no switch: always in force.
pub fn duration(parent: Obj, title: &str, change: Option<fn(Event)>) -> Duration {
    let (card, wheels) = pills(parent, title);
    wheels.flex_align(LV_FLEX_ALIGN_CENTER, LV_FLEX_ALIGN_CENTER, LV_FLEX_ALIGN_CENTER);
    wheels.style_pad_gap(10, 0);
    let hours = make_roller(wheels, &wheel_numbers(23, false), 76, change);
    wheel_unit(wheels, "h");
    let minutes = make_roller(wheels, &wheel_numbers(59, true), 86, change);
    wheel_unit(wheels, "min");
    Duration { card: Some(card), toggle: None, wheels: Some(wheels), hours: Some(hours), minutes: Some(minutes) }
}

/// A time of day, 00:00 to 23:59, on the same two wheels; read and set it
/// as minutes of the day with duration_minutes / duration_set_minutes.
pub fn time_of_day(parent: Obj, title: &str, change: Option<fn(Event)>) -> Duration {
    let (card, wheels) = pills(parent, title);
    wheels.flex_align(LV_FLEX_ALIGN_CENTER, LV_FLEX_ALIGN_CENTER, LV_FLEX_ALIGN_CENTER);
    wheels.style_pad_gap(10, 0);
    let hours = make_roller(wheels, &wheel_numbers(23, true), 86, change);
    wheel_unit(wheels, ":");
    let minutes = make_roller(wheels, &wheel_numbers(59, true), 86, change);
    Duration { card: Some(card), toggle: None, wheels: Some(wheels), hours: Some(hours), minutes: Some(minutes) }
}

/// Shows or hides the wheels and matches the switch to `on`.
pub fn duration_expanded(d: &Duration, on: bool) {
    let (Some(t), Some(w)) = (d.toggle, d.wheels) else { return };
    t.set_state(LV_STATE_CHECKED, on);
    w.hidden(!on);
}

pub fn duration_minutes(d: &Duration) -> i32 {
    match (d.hours, d.minutes) {
        (Some(h), Some(m)) => h.get_roller_selected() as i32 * 60 + m.get_roller_selected() as i32,
        _ => 0,
    }
}

pub fn duration_set_minutes(d: &Duration, minutes: i32) {
    let (Some(h), Some(m)) = (d.hours, d.minutes) else { return };
    let minutes = minutes.max(0);
    h.roller_selected((minutes / 60) as u32, false);
    m.roller_selected((minutes % 60) as u32, false);
}

/// After a theme or accent change (hand-set colours).
pub fn duration_repaint(d: &Duration) {
    paint_roller(d.hours);
    paint_roller(d.minutes);
}
