//! Playback speed page: 0.25x to 4.00x in 0.05x steps on the slider, plus
//! presets and single-step pills. Books keep their audiobook speed, episodes
//! their podcast speed.

use crate::lv::{self, sys::*, Event, Obj, Ui};
use crate::nowplaying::player;
use crate::shell::gui::GuiConfig;
use crate::shell::settingsrow;
use crate::shell::switcher;
use crate::shell::theme::STYLE_SCREEN;
use sonix_system::core::config;

const SPEED_MIN_PERMILLE: i32 = 250;
const SPEED_MAX_PERMILLE: i32 = 4000;
const SPEED_STEP_PERMILLE: i32 = 50;
const SPEED_STEPS: i32 = (SPEED_MAX_PERMILLE - SPEED_MIN_PERMILLE) / SPEED_STEP_PERMILLE + 1;

const PRESETS: [i32; 5] = [750, 1000, 1250, 1500, 2000];
const PRESET_LABELS: [&str; 5] = ["0.75x", "1.0x", "1.25x", "1.5x", "2.0x"];

static SCREEN: Ui<Option<Obj>> = Ui::new(None);
static SLIDER: Ui<Option<Obj>> = Ui::new(None);
static VALUE: Ui<Option<Obj>> = Ui::new(None);
static STEP_MINUS: Ui<Option<Obj>> = Ui::new(None);
static STEP_PLUS: Ui<Option<Obj>> = Ui::new(None);
static PRESET_BTNS: Ui<[Option<Obj>; 5]> = Ui::new([None; 5]);

fn dragging() -> bool {
    player::sheet_drag_active() || switcher::back_drag_active()
}

/// "1.0x", "1.5x", "2.0x" on tenths, "1.05x"/"1.25x" when there are hundredths.
fn speed_text(permille: i32) -> String {
    let whole = permille / 1000;
    let fraction = permille % 1000;
    if fraction % 100 == 0 {
        format!("{whole}.{}x", fraction / 100)
    } else {
        format!("{whole}.{:02}x", fraction / 10)
    }
}

fn refresh() {
    let Some(slider) = SLIDER.get() else { return };
    let permille = player::speed_current_permille();
    let mut step = (permille - SPEED_MIN_PERMILLE + SPEED_STEP_PERMILLE / 2) / SPEED_STEP_PERMILLE;
    step = step.clamp(0, SPEED_STEPS - 1);
    slider.slider_value(step, false);

    if let Some(v) = VALUE.get() {
        v.text(&speed_text(permille));
    }
    for (i, &p) in PRESETS.iter().enumerate() {
        settingsrow::pill_active(PRESET_BTNS.get()[i], p == permille);
    }
    // The two step pills are actions, not choices: they never light up.
    settingsrow::pill_active(STEP_MINUS.get(), false);
    settingsrow::pill_active(STEP_PLUS.get(), false);
}

fn apply(permille: i32) {
    let permille = permille.clamp(SPEED_MIN_PERMILLE, SPEED_MAX_PERMILLE);
    player::speed_pick(permille);
    refresh();
}

fn save() {
    config::main().save();
}

fn slider_changed(_: Event) {
    if dragging() {
        return;
    }
    let Some(slider) = SLIDER.get() else { return };
    apply(SPEED_MIN_PERMILLE + slider.get_slider_value() * SPEED_STEP_PERMILLE);
}

fn slider_released(_: Event) {
    if dragging() {
        return;
    }
    save();
}

fn preset_cb(_: Event, value: i32) {
    if dragging() {
        return;
    }
    apply(value);
    save();
}

fn step_cb(_: Event, direction: i32) {
    if dragging() {
        return;
    }
    apply(player::speed_current_permille() + direction * SPEED_STEP_PERMILLE);
    save();
}

pub fn open() {
    player::sheet_close(false);
    let Some(s) = SCREEN.get() else { return };
    switcher::switch_screen(s);
    switcher::set_player_return(Some(s));
}

pub fn init(cfg: &GuiConfig) {
    let screen = Obj::screen();
    screen.add_style(&STYLE_SCREEN, 0);
    let container = settingsrow::page(screen, cfg, "playback_speed");
    // No corner buttons on this page, so the whole width belongs to the title.
    settingsrow::title_corner_slots(settingsrow::page_title(screen), cfg, 0);
    container.style_pad_row(10, 0);

    let (_card, value, slider) = settingsrow::slider(container, "speed", SPEED_STEPS, slider_changed);
    slider.on(LV_EVENT_RELEASED, slider_released);
    VALUE.set(Some(value));
    SLIDER.set(Some(slider));

    // Below the card, a bare wrapping row: the two single-step pills and the
    // presets. No card of its own, so the page stays two blocks tall.
    let pills = Obj::new_obj(container);
    pills.width(lv::pct(100));
    pills.height(lv::SIZE_CONTENT);
    pills.style_bg_opa(0, 0);
    pills.style_border_width(0, 0);
    pills.style_radius(0, 0);
    pills.style_pad_all(0, 0);
    pills.style_pad_gap(10, 0);
    pills.scrollable(false);
    pills.event_bubble(true);
    pills.flex_flow(LV_FLEX_FLOW_ROW_WRAP);
    pills.flex_align(LV_FLEX_ALIGN_START, LV_FLEX_ALIGN_CENTER, LV_FLEX_ALIGN_START);

    STEP_MINUS.set(Some(settingsrow::pill_text(pills, "-0.05x", -1, step_cb)));
    STEP_PLUS.set(Some(settingsrow::pill_text(pills, "+0.05x", 1, step_cb)));
    let mut preset_btns = [None; 5];
    for (i, (&p, &label)) in PRESETS.iter().zip(PRESET_LABELS.iter()).enumerate() {
        preset_btns[i] = Some(settingsrow::pill_text(pills, label, p, preset_cb));
    }
    PRESET_BTNS.set(preset_btns);

    screen.on(LV_EVENT_SCREEN_LOADED, |_| refresh());
    switcher::attach_back_gesture(Some(screen));
    SCREEN.set(Some(screen));

    // So the card and the pills carry a value even before the first visit.
    refresh();
}
