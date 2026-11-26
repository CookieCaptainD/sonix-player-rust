//! The metronome (metronomepage.c), from the More page: a drawn metronome
//! whose arm swings with the beat, the tempo with its Italian name, a tap
//! button that takes the tempo from the finger, and the beats in a bar.
//!
//! It clicks only while its page is open: leaving stops it. It is never heard
//! over music: with something playing it says so and does not start. While it
//! clicks the screen stays on, and the play key stops it. The tempo and the
//! beats are kept in [metronome] bpm and beats.

use crate::lv::{self, font, sys::*, Event, Obj, Timer, Ui, OPA_30, OPA_40, OPA_COVER, OPA_TRANSP, RADIUS_CIRCLE, SIZE_CONTENT};
use crate::screens;
use crate::shell::gui::{self, GuiConfig};
use crate::shell::icons::{Icon, ICON_MINUS, ICON_PAUSE_LARGE, ICON_PLAY_LARGE, ICON_PLUS};
use crate::shell::popover::{self, Item};
use crate::shell::theme::{self, STYLE_ACCENT_BG, STYLE_SCREEN, STYLE_SLIDER_TRACK, STYLE_TEXT, STYLE_TEXT_DIM};
use crate::shell::{settingsrow, switcher, volume_overlay};
use sonix_system::audio::metronome::{self, BEATS_MAX, BPM_MAX, BPM_MIN};
use sonix_system::audio::player as audio;
use sonix_system::bluetooth::btreceiver;
use sonix_system::core::config;
use sonix_system::core::lang::tr;
use sonix_system::device::power;
use sonix_system::device::system::Key;
use sonix_system::remote::airplay;
use sonix_system::streaming::radio;
use std::f32::consts::PI;

const DEFAULT_BPM: i64 = 100;
const DEFAULT_BEATS: i64 = 4;
/// How often the arm is drawn again while it moves.
const FRAME_MS: u32 = 30;
/// The widest swing either side of upright, in degrees.
const SWING_DEG: f32 = 26.0;
/// Taps further apart than this start a new tempo; the last few taps within
/// it are averaged.
const TAP_RESET_MS: u32 = 2000;
const TAP_KEEP: usize = 5;
const ROUND_BTN: i32 = 64;
const PLAY_BTN: i32 = 88;
const PILL_H: i32 = 56;
const DOT: i32 = 16;
const DOT_FIRST: i32 = 20;
const NBEATS: usize = BEATS_MAX as usize;

/// The time signatures offered, by beats in a bar.
const BEAT_NAMES: [&str; NBEATS + 1] = ["", "1/4", "2/4", "3/4", "4/4", "5/4", "6/8", "7/8"];

/// The Italian tempo marks, which every score uses whatever its language: from
/// this many beats a minute up to the next entry.
const TEMPOS: [(i32, &str); 10] = [
    (0, "Grave"),
    (40, "Largo"),
    (60, "Larghetto"),
    (66, "Adagio"),
    (76, "Andante"),
    (108, "Moderato"),
    (120, "Allegro"),
    (156, "Vivace"),
    (176, "Presto"),
    (200, "Prestissimo"),
];

fn tempo_name(bpm: i32) -> &'static str {
    TEMPOS.iter().rev().find(|(from, _)| bpm >= *from).map_or(TEMPOS[0].1, |t| t.1)
}

fn beat_name(beats: i32) -> &'static str {
    BEAT_NAMES.get(beats as usize).copied().unwrap_or("")
}

#[derive(Clone, Copy)]
struct W {
    drawing: Obj,
    dots: [Obj; NBEATS],
    bpm_label: Obj,
    tempo_label: Obj,
    slider: Obj,
    round_btns: [Obj; 2],
    round_glyphs: [Obj; 2],
    pill_btns: [Obj; 2],
    pill_labels: [Obj; 2],
    play_btn: Obj,
    play_glyph: Obj,
    frame_timer: Timer,
}

static WIDGETS: Ui<Option<W>> = Ui::new(None);
/// Of the arm as drawn, in degrees; positive leans right.
static ANGLE: Ui<f32> = Ui::new(0.0);
/// The dot shown as the beat being heard, -1 for none.
static LIT_BEAT: Ui<i32> = Ui::new(-1);
static SHOWN_RUNNING: Ui<bool> = Ui::new(false);
static CONFIG_DIRTY: Ui<bool> = Ui::new(false);
static TAPS: Ui<[u32; TAP_KEEP]> = Ui::new([0; TAP_KEEP]);
static TAP_COUNT: Ui<usize> = Ui::new(0);

/// The page's screen, once built.
pub fn screen() -> Option<Obj> {
    screens::METRONOMEPAGE.get()
}

// ---------------------------------------------------------------------------
// The drawing: a metronome as GNOME draws its icons, flat shapes with round
// corners in the theme's own colours. A body narrowing to the top, a darker
// slot in it with a scale, and the arm with its weight -- higher the slower
// the tempo, as on a real one.
// ---------------------------------------------------------------------------

fn pt(x: f32, y: f32) -> lv_point_precise_t {
    lv_point_precise_t { x: x.round() as i32, y: y.round() as i32 }
}

#[allow(clippy::too_many_arguments)]
unsafe fn line(layer: *mut lv_layer_t, x1: f32, y1: f32, x2: f32, y2: f32, width: f32, color: lv_color_t, opa: lv_opa_t) {
    let mut dsc: lv_draw_line_dsc_t = std::mem::zeroed();
    lv_draw_line_dsc_init(&mut dsc);
    dsc.p1 = pt(x1, y1);
    dsc.p2 = pt(x2, y2);
    dsc.width = width.round() as i32;
    dsc.color = color;
    dsc.opa = opa;
    dsc.set_round_start(1);
    dsc.set_round_end(1);
    lv_draw_line(layer, &dsc);
}

unsafe fn triangle(layer: *mut lv_layer_t, a: lv_point_precise_t, b: lv_point_precise_t, c: lv_point_precise_t, color: lv_color_t) {
    let mut dsc: lv_draw_triangle_dsc_t = std::mem::zeroed();
    lv_draw_triangle_dsc_init(&mut dsc);
    dsc.p = [a, b, c];
    dsc.color = color;
    dsc.opa = OPA_COVER;
    lv_draw_triangle(layer, &dsc);
}

unsafe fn rect(layer: *mut lv_layer_t, area: lv_area_t, radius: i32, color: lv_color_t) {
    let mut dsc: lv_draw_rect_dsc_t = std::mem::zeroed();
    lv_draw_rect_dsc_init(&mut dsc);
    dsc.bg_color = color;
    dsc.radius = radius;
    lv_draw_rect(layer, &dsc, &area);
}

unsafe fn circle(layer: *mut lv_layer_t, x: f32, y: f32, r: f32, color: lv_color_t) {
    let a = lv_area_t {
        x1: (x - r).round() as i32,
        y1: (y - r).round() as i32,
        x2: (x + r).round() as i32,
        y2: (y + r).round() as i32,
    };
    rect(layer, a, RADIUS_CIRCLE, color);
}

/// A trapezoid with rounded corners, symmetric about `cx`: filled inside its
/// corners' centres, and its edges stroked round with the corners' diameter.
#[allow(clippy::too_many_arguments)]
unsafe fn trapezoid(
    layer: *mut lv_layer_t,
    cx: f32,
    top: f32,
    bottom: f32,
    top_half: f32,
    bottom_half: f32,
    radius: f32,
    color: lv_color_t,
) {
    // Moved in along the slanted sides by a little more than the radius, so
    // the round stroke lands on the outline.
    let slant = (bottom_half - top_half) / (bottom - top);
    let inset = radius * (1.0 + slant * slant).sqrt();
    let (t, b) = (top + radius, bottom - radius);
    let th = top_half + slant * radius - inset;
    let bh = bottom_half - slant * radius - inset;
    // A rectangle down the middle and a triangle either side of it: the joins
    // run straight down on whole pixels, where a diagonal one would show as a
    // faint seam.
    let (il, ir) = ((cx - th).round() as i32, (cx + th).round() as i32);
    let (ti, bi) = (t.round() as i32, b.round() as i32);
    rect(layer, lv_area_t { x1: il, y1: ti, x2: ir, y2: bi }, 0, color);
    let tl = lv_point_precise_t { x: il, y: ti };
    let tr = lv_point_precise_t { x: ir, y: ti };
    let ml = lv_point_precise_t { x: il, y: bi };
    let mr = lv_point_precise_t { x: ir, y: bi };
    triangle(layer, tl, ml, pt(cx - bh, b), color);
    triangle(layer, tr, mr, pt(cx + bh, b), color);
    let w = radius * 2.0;
    line(layer, cx - th, t, cx + th, t, w, color, OPA_COVER);
    line(layer, cx + th, t, cx + bh, b, w, color, OPA_COVER);
    line(layer, cx + bh, b, cx - bh, b, w, color, OPA_COVER);
    line(layer, cx - bh, b, cx - th, t, w, color, OPA_COVER);
}

/// Where on the arm the weight sits, 0..1 of its length: higher the slower.
fn weight_at(bpm: i32) -> f32 {
    let slow = 1.0 - (bpm - BPM_MIN) as f32 / (BPM_MAX - BPM_MIN) as f32;
    0.40 + 0.46 * slow
}

fn draw(e: Event) {
    let obj = e.current_target();
    unsafe {
        let layer = lv_event_get_layer(e.0);
        if layer.is_null() {
            return;
        }
        let mut area = lv_area_t { x1: 0, y1: 0, x2: 0, y2: 0 };
        lv_obj_get_coords(obj.raw(), &mut area);
        let w = (area.x2 - area.x1 + 1) as f32;
        let h = (area.y2 - area.y1 + 1) as f32;

        // The whole figure fits the box: as tall as it can be at its proportions.
        let hh = h.min(w * 1.25);
        let ww = hh * 0.80;
        let cx = area.x1 as f32 + w / 2.0;
        let top = area.y1 as f32 + (h - hh) / 2.0;

        let t = theme::theme();
        let body = lv_color_mix(t.accent, t.surface, 96);
        let face = t.screen_bg;
        let arm = t.text_primary;

        let body_bottom = top + hh;
        trapezoid(layer, cx, top, body_bottom, ww * 0.17, ww * 0.42, hh * 0.045, body);

        // The slot the arm swings in front of, with its scale.
        let face_top = top + hh * 0.11;
        let face_bottom = body_bottom - hh * 0.10;
        trapezoid(layer, cx, face_top, face_bottom, ww * 0.065, ww * 0.20, hh * 0.02, face);
        for i in 1..=6 {
            let y = face_top + (face_bottom - face_top) * i as f32 / 8.0;
            let half = (ww * 0.065 + (ww * 0.20 - ww * 0.065) * (y - face_top) / (face_bottom - face_top)) * 0.45;
            line(layer, cx - half, y, cx + half, y, (hh * 0.008).max(2.0), t.text_secondary, OPA_40);
        }

        // The arm, from its pivot near the bottom of the slot.
        let (px, py) = (cx, face_bottom - hh * 0.045);
        let length = py - (top + hh * 0.02);
        let rad = ANGLE.get() * PI / 180.0;
        let (dx, dy) = (rad.sin(), -rad.cos());
        line(layer, px, py, px + dx * length, py + dy * length, (hh * 0.028).max(4.0), arm, OPA_COVER);

        // The weight.
        let at = length * weight_at(metronome::bpm());
        let half = hh * 0.035;
        let (wx, wy) = (px + dx * at, py + dy * at);
        line(layer, wx - dx * half, wy - dy * half, wx + dx * half, wy + dy * half, hh * 0.085, t.accent, OPA_COVER);

        circle(layer, px, py, hh * 0.032, arm);
        circle(layer, px, py, hh * 0.012, face);
    }
}

// ---------------------------------------------------------------------------
// The controls.
// ---------------------------------------------------------------------------

fn paint_dots() {
    let Some(w) = WIDGETS.get() else { return };
    let beats = metronome::beats();
    let lit_beat = LIT_BEAT.get();
    let t = theme::theme();
    for (i, d) in w.dots.iter().enumerate() {
        d.hidden(i as i32 >= beats);
        let lit = i as i32 == lit_beat;
        d.style_bg_color(if lit { t.accent } else { t.text_secondary }, 0);
        d.style_bg_opa(if lit { OPA_COVER } else { OPA_40 }, 0);
    }
}

fn show_tempo() {
    let Some(w) = WIDGETS.get() else { return };
    let bpm = metronome::bpm();
    w.bpm_label.text(&bpm.to_string());
    w.tempo_label.text(&format!("BPM \u{b7} {}", tempo_name(bpm)));
    if w.slider.get_slider_value() != bpm {
        w.slider.slider_value(bpm, false);
    }
    w.drawing.invalidate();
}

fn show_running(running: bool) {
    SHOWN_RUNNING.set(running);
    if let Some(w) = WIDGETS.get() {
        w.play_glyph.src(if running { &ICON_PAUSE_LARGE } else { &ICON_PLAY_LARGE });
    }
    // While it clicks the screen stays on: the beat is something to watch.
    power::hold_screen_for_view(running);
}

fn set_bpm(bpm: i32) {
    if bpm == metronome::bpm() {
        return;
    }
    metronome::set_bpm(bpm);
    CONFIG_DIRTY.set(true);
    show_tempo();
}

fn stop() {
    metronome::stop();
    LIT_BEAT.set(-1);
    paint_dots();
    show_running(false);
}

/// Anything sounding: a track, a station, a phone playing to the player over
/// Bluetooth or AirPlay. The metronome never plays over it.
fn something_playing() -> bool {
    audio::status() == audio::Status::Playing
        || radio::is_playing()
        || radio::is_connecting()
        || btreceiver::is_streaming()
        || (airplay::running() && airplay::state().playing)
}

fn play_cb() {
    if metronome::running() {
        stop();
        return;
    }
    if something_playing() {
        gui::notify_popup("metronome_stop_playback_first");
        return;
    }
    if metronome::start() {
        show_running(true);
    }
}

/// The tempo from the taps kept, in ms ticks: the last few averaged.
fn tapped_bpm(taps: &[u32]) -> Option<i32> {
    if taps.len() < 2 {
        return None;
    }
    let span = taps[taps.len() - 1].wrapping_sub(taps[0]);
    (span > 0).then(|| (60000.0 * (taps.len() - 1) as f32 / span as f32).round() as i32)
}

fn tap_cb() {
    let now = unsafe { lv_tick_get() };
    let mut taps = TAPS.get();
    let mut n = TAP_COUNT.get();
    if n > 0 && now.wrapping_sub(taps[n - 1]) > TAP_RESET_MS {
        n = 0;
    }
    if n == TAP_KEEP {
        taps.copy_within(1.., 0);
        n -= 1;
    }
    taps[n] = now;
    n += 1;
    TAPS.set(taps);
    TAP_COUNT.set(n);
    if let Some(bpm) = tapped_bpm(&taps[..n]) {
        set_bpm(bpm);
    }
}

fn beats_chosen(beats: i32) {
    if beats != metronome::beats() {
        metronome::set_beats(beats);
        CONFIG_DIRTY.set(true);
    }
    if let Some(w) = WIDGETS.get() {
        w.pill_labels[1].text(beat_name(metronome::beats()));
    }
    LIT_BEAT.set(-1);
    paint_dots();
}

fn beats_cb(e: Event) {
    let current = metronome::beats();
    let items: Vec<Item> = (1..=BEATS_MAX)
        .map(|b| Item::new(beat_name(b), move || beats_chosen(b)).checked(b == current))
        .collect();
    popover::show(e.current_target(), &items);
}

/// Moves the arm and the lit dot to where the sound is. Stopped, the arm
/// settles back to upright instead of stopping where it was.
fn frame() {
    let Some(w) = WIDGETS.get() else { return };
    if !screens::METRONOMEPAGE.is(lv::screen_active()) {
        return;
    }
    let running = metronome::running();
    if running != SHOWN_RUNNING.get() && !running {
        // The output would not open, or something started playing and took
        // it: the metronome stops without a word.
        stop();
    }
    if running {
        // Again on every frame: the player lets go of the same hold when its
        // sheet closes over this page.
        power::hold_screen_for_view(true);
    }

    let angle = ANGLE.get();
    let mut target = angle;
    let mut beat = -1;
    if running {
        if let Some((b, count, phase)) = metronome::position() {
            beat = b;
            // Through the middle on every beat, out to one side and back
            // between them, the other side each time: the way a real one moves.
            target = SWING_DEG * (PI * phase).sin() * if count & 1 != 0 { -1.0 } else { 1.0 };
        }
    } else {
        target = if angle.abs() < 0.3 { 0.0 } else { angle * 0.7 };
    }
    if target != angle {
        ANGLE.set(target);
        w.drawing.invalidate();
    }
    let lit = LIT_BEAT.get();
    if beat != lit && (running || lit >= 0) {
        LIT_BEAT.set(beat);
        paint_dots();
    }
}

fn plain_row(parent: Obj) -> Obj {
    let row = Obj::new_obj(parent);
    row.size(lv::pct(100), SIZE_CONTENT);
    row.style_bg_opa(OPA_TRANSP, 0);
    row.style_border_width(0, 0);
    row.style_pad_all(0, 0);
    row.scrollable(false);
    row.flex_flow(LV_FLEX_FLOW_ROW);
    row.flex_align(LV_FLEX_ALIGN_CENTER, LV_FLEX_ALIGN_CENTER, LV_FLEX_ALIGN_CENTER);
    row
}

fn round_button(parent: Obj, size: i32, glyph: &'static Icon) -> (Obj, Obj) {
    let btn = Obj::button(parent);
    btn.size(size, size);
    btn.style_radius(RADIUS_CIRCLE, 0);
    btn.style_shadow_width(0, 0);
    btn.style_border_width(0, 0);
    btn.style_pad_all(0, 0);
    let icon = Obj::image(btn);
    icon.src(glyph);
    icon.center();
    (btn, icon)
}

fn pill_button(parent: Obj, text: &str) -> (Obj, Obj) {
    let btn = Obj::button(parent);
    btn.size(SIZE_CONTENT, PILL_H);
    unsafe { lv_obj_set_style_min_width(btn.raw(), 104, 0) };
    btn.style_pad_hor(24, 0);
    btn.style_radius(RADIUS_CIRCLE, 0); // Adwaita pill button
    btn.style_shadow_width(0, 0);
    btn.style_border_width(0, 0);
    let label = Obj::label(btn);
    label.text(text);
    label.style_text_font(font::ui22(), 0);
    label.center();
    (btn, label)
}

/// The colours set by hand, again after a theme or accent change.
fn refresh_theme() {
    let Some(w) = WIDGETS.get() else { return };
    let t = theme::theme();
    for i in 0..2 {
        w.round_btns[i].style_bg_color(t.surface_pressed, 0);
        w.round_glyphs[i].style_image_recolor(t.text_primary, 0);
        w.pill_btns[i].style_bg_color(t.surface_pressed, 0);
        w.pill_labels[i].style_text_color(t.text_primary, 0);
    }
    w.play_btn.style_bg_color(t.accent, 0);
    theme::apply_slider_knob(Some(w.slider));
    paint_dots();
    w.drawing.invalidate();
}

fn loaded() {
    let Some(w) = WIDGETS.get() else { return };
    volume_overlay::allow_outside_player(true);
    LIT_BEAT.set(-1);
    ANGLE.set(0.0);
    TAP_COUNT.set(0);
    w.pill_labels[1].text(beat_name(metronome::beats()));
    paint_dots();
    show_tempo();
    show_running(metronome::running());
    w.frame_timer.resume();
}

/// Leaving stops it: the output goes back to the music.
fn unloaded() {
    if let Some(w) = WIDGETS.get() {
        w.frame_timer.pause();
    }
    stop();
    volume_overlay::allow_outside_player(false);
    if CONFIG_DIRTY.replace(false) {
        let mut c = config::main();
        c.set_int("metronome", "bpm", metronome::bpm() as i64);
        c.set_int("metronome", "beats", metronome::beats() as i64);
        c.save();
    }
}

/// A side key, before it reaches the player. True when the metronome took it:
/// while it clicks, play stops it rather than starting the music, and the skip
/// keys do nothing.
pub fn key(key: Key) -> bool {
    if !metronome::running() {
        return false;
    }
    if key == Key::PlayPause {
        stop();
    }
    true
}

pub fn init(cfg: &GuiConfig) {
    {
        let c = config::main();
        metronome::set_bpm(c.get_int("metronome", "bpm", DEFAULT_BPM) as i32);
        metronome::set_beats(c.get_int("metronome", "beats", DEFAULT_BEATS) as i32);
    }

    let scr = screens::METRONOMEPAGE.obj();
    scr.add_style(&STYLE_SCREEN, 0);
    scr.scrollable(false);
    settingsrow::title(scr, cfg, "metronome");

    let top = settingsrow::content_top(cfg);
    let page = Obj::new_obj(scr);
    page.pos(cfg.padding, top);
    page.size(cfg.screen_width - 2 * cfg.padding, cfg.screen_height - top - cfg.padding);
    page.style_bg_opa(OPA_TRANSP, 0);
    page.style_border_width(0, 0);
    page.style_pad_all(0, 0);
    page.style_pad_row(0, 0);
    page.scrollable(false);
    page.flex_flow(LV_FLEX_FLOW_COLUMN);
    page.flex_align(LV_FLEX_ALIGN_START, LV_FLEX_ALIGN_CENTER, LV_FLEX_ALIGN_CENTER);
    switcher::attach_back_gesture(Some(page));

    // The drawing takes what the controls leave.
    let drawing = Obj::new_obj(page);
    drawing.remove_style_all();
    drawing.width(lv::pct(100));
    drawing.flex_grow(1);
    drawing.clickable(false);
    drawing.on(LV_EVENT_DRAW_MAIN, draw);

    // A dot for each beat of the bar, the first one larger.
    let dot_row = plain_row(page);
    dot_row.style_pad_column(14, 0);
    dot_row.style_margin_top(14, 0);
    dot_row.height(DOT_FIRST);
    let dots: [Obj; NBEATS] = std::array::from_fn(|i| {
        let d = Obj::new_obj(dot_row);
        d.remove_style_all();
        let size = if i == 0 { DOT_FIRST } else { DOT };
        d.size(size, size);
        d.style_radius(RADIUS_CIRCLE, 0);
        d.style_bg_opa(OPA_40, 0);
        d
    });

    // The tempo, with a step either side of it.
    let tempo_row = plain_row(page);
    tempo_row.style_pad_column(18, 0);
    tempo_row.style_margin_top(10, 0);
    let (minus, minus_glyph) = round_button(tempo_row, ROUND_BTN, &ICON_MINUS);
    let bpm_label = Obj::label(tempo_row);
    bpm_label.width(170);
    bpm_label.add_style(&STYLE_TEXT, 0);
    bpm_label.style_text_font(font::ui64_bold(), 0);
    bpm_label.style_text_align(LV_TEXT_ALIGN_CENTER, 0);
    let (plus, plus_glyph) = round_button(tempo_row, ROUND_BTN, &ICON_PLUS);
    for (btn, step) in [(minus, -1), (plus, 1)] {
        for code in [LV_EVENT_SHORT_CLICKED, LV_EVENT_LONG_PRESSED, LV_EVENT_LONG_PRESSED_REPEAT] {
            btn.on(code, move |_| set_bpm(metronome::bpm() + step));
        }
    }

    let tempo_label = Obj::label(page);
    tempo_label.add_style(&STYLE_TEXT_DIM, 0);
    tempo_label.style_text_font(font::ui22(), 0);

    let slider = Obj::slider(page);
    slider.width(lv::pct(92));
    slider.height(8);
    slider.style_margin_top(22, 0);
    slider.slider_range(BPM_MIN, BPM_MAX);
    slider.add_style(&STYLE_SLIDER_TRACK, LV_PART_MAIN);
    slider.style_radius(RADIUS_CIRCLE, LV_PART_INDICATOR);
    slider.add_style(&STYLE_ACCENT_BG, LV_PART_INDICATOR);
    slider.style_radius(RADIUS_CIRCLE, LV_PART_KNOB);
    slider.style_bg_color(lv::WHITE, LV_PART_KNOB);
    slider.style_pad_all(8, LV_PART_KNOB);
    slider.style_shadow_width(8, LV_PART_KNOB);
    slider.style_shadow_opa(OPA_30, LV_PART_KNOB);
    slider.style_shadow_color(lv::BLACK, LV_PART_KNOB);
    slider.style_shadow_offset_y(1, LV_PART_KNOB);
    slider.ext_click_area(20);
    slider.on(LV_EVENT_VALUE_CHANGED, move |_| set_bpm(slider.get_slider_value()));

    // Tap, start and stop, the bar.
    let bottom = plain_row(page);
    bottom.flex_align(LV_FLEX_ALIGN_SPACE_EVENLY, LV_FLEX_ALIGN_CENTER, LV_FLEX_ALIGN_CENTER);
    bottom.style_margin_top(24, 0);
    let (tap_btn, tap_label) = pill_button(bottom, &tr("metronome_tap"));
    // On the press, not the release: a tap is timed by when the finger lands.
    tap_btn.on(LV_EVENT_PRESSED, |_| tap_cb());
    let (play_btn, play_glyph) = round_button(bottom, PLAY_BTN, &ICON_PLAY_LARGE);
    play_glyph.style_image_recolor(lv::WHITE, 0);
    play_glyph.style_image_recolor_opa(OPA_COVER, 0);
    play_btn.on(LV_EVENT_CLICKED, |_| play_cb());
    let (beats_btn, beats_label) = pill_button(bottom, beat_name(metronome::beats()));
    beats_btn.on(LV_EVENT_CLICKED, beats_cb);

    for g in [minus_glyph, plus_glyph] {
        g.style_image_recolor_opa(OPA_COVER, 0);
    }

    let frame_timer = Timer::new(FRAME_MS, |_| frame());
    frame_timer.pause();

    WIDGETS.set(Some(W {
        drawing,
        dots,
        bpm_label,
        tempo_label,
        slider,
        round_btns: [minus, plus],
        round_glyphs: [minus_glyph, plus_glyph],
        pill_btns: [tap_btn, beats_btn],
        pill_labels: [tap_label, beats_label],
        play_btn,
        play_glyph,
        frame_timer,
    }));
    refresh_theme();
    theme::register_refresh(refresh_theme);

    scr.on(LV_EVENT_SCREEN_LOADED, |_| loaded());
    scr.on(LV_EVENT_SCREEN_UNLOADED, |_| unloaded());
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn names_and_taps() {
        assert_eq!(tempo_name(30), "Grave");
        assert_eq!(tempo_name(100), "Andante");
        assert_eq!(tempo_name(120), "Allegro");
        assert_eq!(tempo_name(250), "Prestissimo");
        assert_eq!(beat_name(4), "4/4");
        assert_eq!(beat_name(9), "");
        assert_eq!(tapped_bpm(&[1000]), None);
        assert_eq!(tapped_bpm(&[1000, 1500, 2000]), Some(120));
        assert!(weight_at(BPM_MIN) > weight_at(BPM_MAX));
    }

    #[test]
    fn page_builds_and_loads() {
        use crate::testutil::{with_lvgl, H, W as SW};
        with_lvgl(|| {
            let cfg = GuiConfig { screen_width: SW, screen_height: H, padding: 12, top_bar_height: 48, sd_root_path: "/tmp".into() };
            screens::create_all();
            popover::init();
            init(&cfg);
            let s = screen().unwrap();
            s.send_event(LV_EVENT_SCREEN_LOADED, std::ptr::null_mut());
            frame();
            s.send_event(LV_EVENT_SCREEN_UNLOADED, std::ptr::null_mut());
            assert!(!key(Key::PlayPause));
        });
    }
}
