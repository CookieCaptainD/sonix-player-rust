//! The AirPods page (airpodspage.c): the three batteries, the noise control
//! and the press-and-hold page.

use crate::lv::{self, font, sys::*, Obj, Timer, Ui, OPA_30, OPA_COVER, OPA_TRANSP, RADIUS_CIRCLE, SIZE_CONTENT};
use crate::screens;
use crate::shell::gui::GuiConfig;
use crate::shell::icons::*;
use crate::shell::theme::{theme, STYLE_CARD, STYLE_ICON, STYLE_SCREEN, STYLE_TEXT, STYLE_TEXT_DIM};
use crate::shell::{settingsrow, switcher};
use sonix_system::bluetooth::airpods::{self, Charge, Level, Model, Noise, State};
use sonix_system::core::lang::tr;

const POLL_MS: u32 = 700;

// A column is a picture, a ring, and a number. The picture's box is a fixed
// height so a short case and a tall earbud put their rings on the same line.
const ART_HEIGHT: i32 = 72;
const RING_SIZE: i32 = 46;
const RING_WIDTH: i32 = 4;
const COLUMN_GAP: i32 = 10;

// Where the ring and the bolt in it turn from green to red. The same pair of
// colours the status bar's battery uses, so a level means the same thing
// wherever it is drawn.
const LOW_PERCENT: i32 = 25;
const COLOR_GOOD: lv_color_t = lv::rgb(60, 190, 90);
const COLOR_LOW: lv_color_t = lv::rgb(220, 60, 50);

// Three of them across 480 px, with the card's own padding either side.
const TAB_HEIGHT: i32 = 60;
const TAB_WIDTH: i32 = 124;

// The three modes that do something. There is no "off" tab: the headphones
// answer the off command with nothing at all -- on a pair whose owner has not
// enabled Off in the noise-control cycle, Apple's own firmware refuses it -- so
// a tab for it would be a button that does nothing.
const TAB_COUNT: usize = 3;
const TAB_MODES: [Noise; TAB_COUNT] = [Noise::Cancellation, Noise::Transparency, Noise::Adaptive];

// The press-and-hold page: which noise modes the long press steps through.
// Apple's own screen is the same shape -- a list of the modes with a switch
// each, and at least two of them have to stay on. No "off" row: these
// headphones do not put the off mode in that cycle, and the page belongs only
// to the models that have all three (see press_hold in airpods).
const HOLD_COUNT: usize = 3;
const HOLD_BITS: [u8; HOLD_COUNT] = [airpods::CYCLE_CANCELLATION, airpods::CYCLE_TRANSPARENCY, airpods::CYCLE_ADAPTIVE];

#[derive(Clone, Copy)]
struct Column {
    root: Obj,
    art: Obj,
    ring: Obj,
    bolt: Obj,
    value: Obj,
}

static COLUMNS: Ui<[Option<Column>; 3]> = Ui::new([None; 3]);
static WAITING: Ui<Option<Obj>> = Ui::new(None);
static TABBAR: Ui<Option<Obj>> = Ui::new(None);
static TABS: Ui<[Option<(Obj, Obj)>; TAB_COUNT]> = Ui::new([None; TAB_COUNT]);
static HOLD_SCREEN: Ui<Option<Obj>> = Ui::new(None);
static HOLD_ROW: Ui<Option<Obj>> = Ui::new(None);
static HOLD_SWITCHES: Ui<[Option<Obj>; HOLD_COUNT]> = Ui::new([None; HOLD_COUNT]);
static POLL: Ui<Option<Timer>> = Ui::new(None);
static DRAWN_SERIAL: Ui<u32> = Ui::new(u32::MAX);

/// The page's screen, once built.
pub fn screen() -> Option<Obj> {
    screens::AIRPODSPAGE.get()
}

// ---------------------------------------------------------------------------
// Which picture
// ---------------------------------------------------------------------------

/// The picture of a pair, for the device lists as well as this page.
pub fn model_icon(model: Model) -> &'static Icon {
    match model {
        Model::Gen3 => &ICON_AIRPODS_GEN3_HERO,
        Model::Gen4 => &ICON_AIRPODS_GEN4_HERO,
        Model::Pro => &ICON_AIRPODS_PRO_HERO,
        Model::Max => &ICON_AIRPODS_MAX_HERO,
        // The first two generations look the same from the outside, and an
        // unknown model gets the plain pair rather than nothing at all.
        _ => &ICON_AIRPODS_HERO,
    }
}

fn bud_icon(model: Model, left: bool) -> &'static Icon {
    match (model, left) {
        (Model::Gen3, true) => &ICON_AIRPOD_GEN3_LEFT,
        (Model::Gen3, false) => &ICON_AIRPOD_GEN3_RIGHT,
        (Model::Gen4, true) => &ICON_AIRPOD_GEN4_LEFT,
        (Model::Gen4, false) => &ICON_AIRPOD_GEN4_RIGHT,
        (Model::Pro, true) => &ICON_AIRPOD_PRO_LEFT,
        (Model::Pro, false) => &ICON_AIRPOD_PRO_RIGHT,
        (_, true) => &ICON_AIRPOD_LEFT,
        (_, false) => &ICON_AIRPOD_RIGHT,
    }
}

/// The first two generations were sold with two different cases and nothing
/// the headphones say tells the two apart, so the plain one is drawn for the
/// first generation -- which never had another -- and the wireless one for the
/// second, which is the case it is remembered by.
fn case_icon(model: Model) -> &'static Icon {
    match model {
        Model::Gen3 => &ICON_AIRPODS_GEN3_CASE,
        Model::Gen4 => &ICON_AIRPODS_GEN4_CASE,
        Model::Pro => &ICON_AIRPODS_PRO_CASE,
        Model::Gen2 => &ICON_AIRPODS_CASE_WIRELESS,
        _ => &ICON_AIRPODS_CASE,
    }
}

/// None for a part that is not reporting, else (percent, low, charging).
fn reading(level: &Level) -> Option<(i32, bool, bool)> {
    (level.known && level.charge != Charge::Absent).then(|| (level.percent, level.percent <= LOW_PERCENT, level.charge == Charge::Charging))
}

/// The tabs shown: adaptive is the one not every model with noise control
/// has, so its tab comes and goes while the other two are always there.
fn tab_offered(mode: Noise, has_adaptive: bool) -> bool {
    mode != Noise::Adaptive || has_adaptive
}

/// The cycle with switch `i` turned on or off.
fn cycle_with(cycle: u8, i: usize, on: bool) -> u8 {
    if on {
        cycle | HOLD_BITS[i]
    } else {
        cycle & !HOLD_BITS[i]
    }
}

// ---------------------------------------------------------------------------
// Drawing a column
// ---------------------------------------------------------------------------

fn set_column(index: usize, art: &'static Icon, level: &Level) {
    let Some(c) = COLUMNS.get()[index] else { return };
    c.root.hidden(false);
    c.art.src(&**art);
    let t = theme();

    // A part that is not reporting -- an earbud sitting in the case, a case
    // that has not been opened -- is drawn faint with a dash instead of a
    // number, rather than left out: the space it occupies is what says the
    // headphones have three parts and this is the one with nothing to say.
    let Some((percent, low, charging)) = reading(level) else {
        c.art.style_image_opa(OPA_30, 0);
        unsafe { lv_arc_set_value(c.ring.raw(), 0) };
        c.ring.style_arc_opa(OPA_TRANSP, LV_PART_INDICATOR);
        c.bolt.style_image_opa(OPA_30, 0);
        c.bolt.style_image_recolor(t.text_secondary, 0);
        c.value.text("--");
        c.value.style_text_color(t.text_secondary, 0);
        return;
    };
    c.art.style_image_opa(OPA_COVER, 0);
    let colour = if low { COLOR_LOW } else { COLOR_GOOD };
    unsafe { lv_arc_set_value(c.ring.raw(), percent) };
    c.ring.style_arc_opa(OPA_COVER, LV_PART_INDICATOR);
    c.ring.style_arc_color(colour, LV_PART_INDICATOR);
    c.bolt.style_image_opa(OPA_COVER, 0);
    c.bolt.style_image_recolor(colour, 0);
    c.value.text(&format!("{percent}%"));
    // On the charger the number goes to the accent colour. The ring keeps
    // saying how full it is; this says which way it is going.
    c.value.style_text_color(if charging { t.accent } else { t.text_primary }, 0);
}

fn hide_column(index: usize) {
    if let Some(c) = COLUMNS.get()[index] {
        c.root.hidden(true);
    }
}

// ---------------------------------------------------------------------------
// The noise control and the press-and-hold page
// ---------------------------------------------------------------------------

fn set_tab_active(index: usize, active: bool) {
    let Some((tab, icon)) = TABS.get()[index] else { return };
    let t = theme();
    tab.style_bg_color(if active { t.accent } else { t.surface_pressed }, 0);
    icon.style_image_recolor(if active { lv::WHITE } else { t.text_primary }, 0);
}

fn redraw_tabbar(state: &State) {
    let Some(bar) = TABBAR.get() else { return };
    bar.hidden(!state.has_noise_control);
    if !state.has_noise_control {
        return;
    }
    for (i, mode) in TAB_MODES.iter().enumerate() {
        let offered = tab_offered(*mode, state.has_adaptive);
        if let Some((tab, _)) = TABS.get()[i] {
            tab.hidden(!offered);
        }
        set_tab_active(i, offered && state.noise == *mode);
    }
}

fn redraw_hold(state: &State) {
    for (i, sw) in HOLD_SWITCHES.get().into_iter().enumerate() {
        if let Some(sw) = sw {
            sw.set_state(LV_STATE_CHECKED, state.noise_cycle & HOLD_BITS[i] != 0);
        }
    }
}

fn hold_toggled(i: usize, on: bool) {
    let cycle = airpods::get().map_or(0, |s| s.noise_cycle);
    // Refused rather than sent when it would leave fewer than two: the
    // headphones would keep what they had and the switch would be lying. The
    // redraw below puts it back where the state says it is.
    airpods::set_noise_cycle(cycle_with(cycle, i, on));
    if let Some(s) = airpods::get() {
        redraw_hold(&s);
        DRAWN_SERIAL.set(s.serial);
    }
}

// ---------------------------------------------------------------------------

fn redraw(state: &State) {
    if let Some(title) = screen().and_then(settingsrow::page_title) {
        title.text(&if state.name.is_empty() { tr("airpods") } else { state.name.clone() });
    }
    redraw_tabbar(state);

    // The row into the press-and-hold page, on the models with three modes to
    // arrange. On the first Pro and the Max there are two and their order is
    // the only one there is; on the plain AirPods the long press is Siri.
    if let Some(row) = HOLD_ROW.get() {
        row.hidden(!state.has_press_hold);
    }
    if state.has_press_hold {
        redraw_hold(state);
    }

    let waiting = WAITING.get();
    if !state.have_battery {
        (0..3).for_each(hide_column);
        if let Some(w) = waiting {
            w.hidden(false);
        }
        return;
    }
    if let Some(w) = waiting {
        w.hidden(true);
    }

    // The Max are one headset with one battery and no case, so they get one
    // column in the middle instead of three. Reporting a single battery at all
    // is what says so -- a pair never reports one.
    if state.single.known {
        hide_column(0);
        set_column(1, &ICON_AIRPODS_MAX_BIG, &state.single);
        hide_column(2);
        return;
    }
    set_column(0, bud_icon(state.model, true), &state.left);
    set_column(1, bud_icon(state.model, false), &state.right);
    set_column(2, case_icon(state.model), &state.charging_case);
}

fn refresh(force: bool) {
    let Some(state) = airpods::get() else { return };
    if !force && state.serial == DRAWN_SERIAL.get() {
        return;
    }
    DRAWN_SERIAL.set(state.serial);
    redraw(&state);
}

// ---------------------------------------------------------------------------
// Building it
// ---------------------------------------------------------------------------

/// A container with no chrome of its own, for the boxes that only exist to
/// hold something in the middle of a space.
fn plain_box(parent: Obj) -> Obj {
    let b = Obj::new_obj(parent);
    b.style_bg_opa(OPA_TRANSP, 0);
    b.style_border_width(0, 0);
    b.style_shadow_width(0, 0);
    b.style_pad_all(0, 0);
    b.scrollable(false);
    b.event_bubble(true);
    b
}

fn build_column(card: Obj) -> Column {
    let root = plain_box(card);
    root.size(SIZE_CONTENT, SIZE_CONTENT);
    root.style_pad_row(COLUMN_GAP, 0);
    root.flex_flow(LV_FLEX_FLOW_COLUMN);
    root.flex_align(LV_FLEX_ALIGN_CENTER, LV_FLEX_ALIGN_CENTER, LV_FLEX_ALIGN_CENTER);

    let art_box = plain_box(root);
    art_box.size(SIZE_CONTENT, ART_HEIGHT);
    let art = Obj::image(art_box);
    art.add_style(&STYLE_ICON, 0);
    art.center();

    // The ring. A whole circle of background with the level drawn over it from
    // the top, no knob and nothing to drag: it is a reading, not a control.
    let ring = Obj::arc(root);
    ring.size(RING_SIZE, RING_SIZE);
    unsafe {
        lv_arc_set_rotation(ring.raw(), 270);
        lv_arc_set_bg_angles(ring.raw(), 0, 360);
        lv_arc_set_range(ring.raw(), 0, 100);
        lv_arc_set_value(ring.raw(), 0);
        lv_obj_remove_style(ring.raw(), std::ptr::null_mut(), LV_PART_KNOB);
    }
    ring.clickable(false);
    ring.event_bubble(true);
    ring.style_arc_width(RING_WIDTH, 0);
    ring.style_arc_width(RING_WIDTH, LV_PART_INDICATOR);
    ring.style_arc_color(theme().surface_pressed, 0);
    ring.style_arc_opa(OPA_COVER, 0);
    ring.style_bg_opa(OPA_TRANSP, 0);
    ring.style_pad_all(0, 0);

    let bolt = Obj::image(ring);
    bolt.src(&*ICON_AIRPODS_CHARGE);
    // Recoloured by hand rather than through the icon style, because it follows
    // the ring's green or red instead of the theme's text colour -- but the
    // recolouring still has to be switched on for the colour to apply at all.
    bolt.style_image_recolor_opa(OPA_COVER, 0);
    bolt.center();

    let value = Obj::label(root);
    value.add_style(&STYLE_TEXT, 0);
    value.style_text_font(font::ui18(), 0);
    value.text("--");
    Column { root, art, ring, bolt, value }
}

fn build_tabbar(container: Obj) {
    let icons: [&'static Icon; TAB_COUNT] = [&ICON_AIRPODS_ANC, &ICON_AIRPODS_TRANSPARENCY, &ICON_AIRPODS_ADAPTIVE];
    let bar = Obj::new_obj(container);
    bar.width(lv::pct(100));
    bar.height(SIZE_CONTENT);
    bar.add_style(&STYLE_CARD, 0);
    bar.style_radius(12, 0);
    bar.style_border_width(0, 0);
    bar.style_shadow_width(0, 0);
    bar.style_pad_all(10, 0);
    bar.scrollable(false);
    bar.event_bubble(true);
    bar.flex_flow(LV_FLEX_FLOW_ROW);
    bar.flex_align(LV_FLEX_ALIGN_SPACE_EVENLY, LV_FLEX_ALIGN_CENTER, LV_FLEX_ALIGN_CENTER);
    TABBAR.set(Some(bar));

    let mut tabs = [None; TAB_COUNT];
    for (i, t) in tabs.iter_mut().enumerate() {
        let tab = Obj::button(bar);
        tab.size(TAB_WIDTH, TAB_HEIGHT);
        tab.style_radius(RADIUS_CIRCLE, 0);
        tab.style_shadow_width(0, 0);
        tab.style_border_width(0, 0);
        let mode = TAB_MODES[i];
        tab.on(LV_EVENT_CLICKED, move |_| airpods::set_noise(mode));
        let icon = Obj::image(tab);
        icon.src(&**icons[i]);
        icon.center();
        *t = Some((tab, icon));
    }
    TABS.set(tabs);
    (0..TAB_COUNT).for_each(|i| set_tab_active(i, false));
}

fn build_hold_page(cfg: &GuiConfig) -> Obj {
    let scr = Obj::screen();
    scr.add_style(&STYLE_SCREEN, 0);
    let container = settingsrow::page(scr, cfg, "airpods_press_and_hold");

    let hint = Obj::label(container);
    hint.text(&tr("airpods_stem_note"));
    hint.long_mode(LV_LABEL_LONG_MODE_WRAP);
    hint.width(lv::pct(100));
    hint.add_style(&STYLE_TEXT_DIM, 0);
    hint.style_text_font(font::ui20(), 0);
    hint.style_pad_hor(4, 0);
    hint.style_margin_bottom(6, 0);

    // Written out rather than looped over a table of names: the tool that keeps
    // the language files honest follows literals into the function that
    // translates them. Same order as HOLD_BITS.
    let (_, s0) = settingsrow::toggle(container, "airpods_noise_cancellation", |e| hold_toggled(0, e.target().checked()));
    let (_, s1) = settingsrow::toggle(container, "airpods_transparency", |e| hold_toggled(1, e.target().checked()));
    let (_, s2) = settingsrow::toggle(container, "airpods_adaptive", |e| hold_toggled(2, e.target().checked()));
    HOLD_SWITCHES.set([Some(s0), Some(s1), Some(s2)]);

    switcher::attach_back_gesture(Some(scr));
    scr
}

fn on_loaded() {
    refresh(true);
    if let Some(t) = POLL.get() {
        t.resume();
    }
}

fn on_unloaded() {
    if let Some(t) = POLL.get() {
        t.pause();
    }
}

pub fn init(cfg: &GuiConfig) {
    let scr = screens::AIRPODSPAGE.obj();
    let container = settingsrow::page(scr, cfg, "airpods");

    let card = Obj::new_obj(container);
    card.width(lv::pct(100));
    card.height(SIZE_CONTENT);
    card.add_style(&STYLE_CARD, 0);
    card.style_radius(12, 0);
    card.style_border_width(0, 0);
    card.style_shadow_width(0, 0);
    card.style_pad_ver(22, 0);
    card.style_pad_hor(10, 0);
    card.scrollable(false);
    card.event_bubble(true);
    card.flex_flow(LV_FLEX_FLOW_ROW);
    card.flex_align(LV_FLEX_ALIGN_SPACE_EVENLY, LV_FLEX_ALIGN_CENTER, LV_FLEX_ALIGN_CENTER);
    COLUMNS.set([Some(build_column(card)), Some(build_column(card)), Some(build_column(card))]);

    // Between the session opening and the first notification there is a second
    // or so with nothing to show, and an empty card in its place would read as
    // a page that does not work.
    let waiting = Obj::label(card);
    waiting.text(&tr("airpods_battery_reading"));
    waiting.add_style(&STYLE_TEXT_DIM, 0);
    waiting.style_text_font(font::ui22(), 0);
    waiting.hidden(true);
    WAITING.set(Some(waiting));

    build_tabbar(container);
    TABBAR.obj().hidden(true);

    let hold = build_hold_page(cfg);
    HOLD_SCREEN.set(Some(hold));
    let (row, _) = settingsrow::add(container, "airpods_press_and_hold", false, |_| {
        if let Some(s) = HOLD_SCREEN.get() {
            switcher::switch_screen(s);
        }
    });
    row.hidden(true);
    HOLD_ROW.set(Some(row));

    let t = Timer::new(POLL_MS, |_| refresh(false));
    t.pause();
    POLL.set(Some(t));

    // The press-and-hold page follows the same session, so it keeps the same
    // tick: entering it from here would otherwise leave it drawing whatever the
    // state was at the moment it was built.
    for s in [scr, hold] {
        s.on(LV_EVENT_SCREEN_LOADED, |_| on_loaded());
        s.on(LV_EVENT_SCREEN_UNLOADED, |_| on_unloaded());
    }
    switcher::attach_back_gesture(Some(scr));
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn readings_tabs_and_cycle() {
        let l = |known, percent, charge| Level { known, percent, charge };
        assert_eq!(reading(&l(false, 50, Charge::NotCharging)), None);
        assert_eq!(reading(&l(true, 50, Charge::Absent)), None);
        assert_eq!(reading(&l(true, 25, Charge::Charging)), Some((25, true, true)));
        assert_eq!(reading(&l(true, 80, Charge::NotCharging)), Some((80, false, false)));
        assert!(tab_offered(Noise::Cancellation, false));
        assert!(!tab_offered(Noise::Adaptive, false));
        assert_eq!(cycle_with(airpods::CYCLE_ALL, 2, false), airpods::CYCLE_CANCELLATION | airpods::CYCLE_TRANSPARENCY);
        assert_eq!(cycle_with(0, 0, true), airpods::CYCLE_CANCELLATION);
    }

    #[test]
    fn page_builds_and_loads() {
        use crate::testutil::{with_lvgl, H, W};
        with_lvgl(|| {
            let cfg = GuiConfig { screen_width: W, screen_height: H, padding: 12, top_bar_height: 48, sd_root_path: "/tmp".into() };
            screens::create_all();
            init(&cfg);
            let s = screen().unwrap();
            s.send_event(LV_EVENT_SCREEN_LOADED, std::ptr::null_mut());
            s.send_event(LV_EVENT_SCREEN_UNLOADED, std::ptr::null_mut());
        });
    }
}
