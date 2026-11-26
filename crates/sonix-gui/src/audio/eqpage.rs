//! The graphic equaliser page (eqpage.c): ten bands on a board, each dragged
//! up or down, the response curve drawn under them, the chosen band's card
//! with its steps, the band width and the headroom note.

use super::eqsettings;
use crate::lv::{self, font, sys::*, Event, Obj, Ui, OPA_30, OPA_40, OPA_50, OPA_COVER, OPA_TRANSP, RADIUS_CIRCLE, SIZE_CONTENT};
use crate::shell::gui::GuiConfig;
use crate::shell::icons::{Icon, ICON_MUSIC_SETTINGS, ICON_RESET};
use crate::shell::theme::{self, STYLE_CARD, STYLE_ICON, STYLE_TEXT, STYLE_TEXT_DIM};
use crate::shell::{confirm, settingsrow, switcher};
use sonix_system::audio::eq::{self, BANDS, BAND_FREQ, GAIN_MAX_DB, STEP_TENTHS, WIDTHS};
use sonix_system::core::lang::{tr, trf};

// The board: the plot with the dB scale on its left, each band's value above
// it and its frequency below.
const BOARD_HEIGHT: i32 = 330;
const CARD_PAD: i32 = 12;
const AXIS_WIDTH: i32 = 40;
const TOP_ROW: i32 = 30;
const BOTTOM_ROW: i32 = 30;
const RIGHT_PAD: i32 = 6;
const KNOB: i32 = 22;
const KNOB_CHOSEN: i32 = 30;
/// How far a finger moves before a press on the board is a drag.
const DRAG_SLOP: i32 = 4;
/// The curve is worked out at this many frequencies and drawn between them.
const CURVE_POINTS: usize = 160;
/// The curve as a 96 kHz stream has it. Nearer the rates of CD and 48 kHz the
/// top band is squeezed against half the rate and the curve drops to 0 dB
/// past 20 kHz, which nobody hears and which would only look like a fault.
const CURVE_RATE: i32 = 96000;
/// The lowest band's centre as the octave scale has it (BAND_FREQ rounds it).
const FIRST_CENTRE: f64 = 31.25;

#[derive(Clone, Copy)]
struct W {
    enable_sw: Obj,
    reset_btn: Obj,
    board: Obj,
    plot: Obj,
    knobs: [Obj; BANDS],
    values: [Obj; BANDS],
    band_card: Obj,
    band_title: Obj,
    band_value: Obj,
    band_btns: [Obj; 3],
    width_pills: [Obj; WIDTHS as usize],
    headroom: Obj,
}

static WIDGETS: Ui<Option<W>> = Ui::new(None);
static SCREEN: Ui<Option<Obj>> = Ui::new(None);
/// The plot's picture: exists only while the page is on screen.
static BUF: Ui<*mut lv_draw_buf_t> = Ui::new(std::ptr::null_mut());
static PLOT_W: Ui<i32> = Ui::new(0);
static PLOT_H: Ui<i32> = Ui::new(0);
static SELECTED: Ui<usize> = Ui::new(5);
static PRESSING: Ui<bool> = Ui::new(false);
static DRAGGING: Ui<bool> = Ui::new(false);
static PRESS_AT: Ui<(i32, i32)> = Ui::new((0, 0));
static PRESS_VALUE: Ui<i32> = Ui::new(0);

/// The page's screen, once built.
pub fn screen() -> Option<Obj> {
    SCREEN.get()
}

// ---------------------------------------------------------------------------
// Numbers
// ---------------------------------------------------------------------------

fn sign(tenths: i32) -> &'static str {
    match tenths {
        t if t < 0 => "-",
        t if t > 0 => "+",
        _ => "",
    }
}

/// "+3,5", "-12", "0": a band's value above it. The decimal comma follows the
/// Italian base interface, as on the parametric's page.
fn short_db(tenths: i32) -> String {
    let a = tenths.abs();
    if a % 10 == 0 {
        format!("{}{}", sign(tenths), a / 10)
    } else {
        format!("{}{},{}", sign(tenths), a / 10, a % 10)
    }
}

fn long_db(tenths: i32) -> String {
    let a = tenths.abs();
    format!("{}{},{} dB", sign(tenths), a / 10, a % 10)
}

fn freq_short(hz: i32) -> String {
    let hz = hz & 0xffff;
    if hz >= 1000 {
        format!("{}k", hz / 1000)
    } else {
        hz.to_string()
    }
}

fn freq_long(hz: i32) -> String {
    let hz = hz & 0xffff;
    if hz >= 1000 {
        format!("{} kHz", hz / 1000)
    } else {
        format!("{hz} Hz")
    }
}

// ---------------------------------------------------------------------------
// Geometry, pixels from the board's top left
// ---------------------------------------------------------------------------

fn column_width(plot_w: i32) -> f32 {
    plot_w as f32 / BANDS as f32
}

fn column_x(band: usize) -> i32 {
    AXIS_WIDTH + (column_width(PLOT_W.get()) * (band as f32 + 0.5)).round() as i32
}

/// The distance from the 0 dB line to the top of the range.
fn half_range(plot_h: i32) -> f32 {
    plot_h as f32 / 2.0 - KNOB_CHOSEN as f32 / 2.0 - 2.0
}

fn value_y(tenths: i32) -> i32 {
    let h = PLOT_H.get();
    TOP_ROW + (h as f32 / 2.0 - tenths as f32 * half_range(h) / (GAIN_MAX_DB * 10) as f32).round() as i32
}

// ---------------------------------------------------------------------------
// The plot: the grid, the curve and the colour under it, drawn by hand into a
// picture of the plot's size (ARGB8888, BGRA in memory).
// ---------------------------------------------------------------------------

fn blend(px: &mut [u8], c: lv_color_t, a: f32) {
    if a <= 0.0 {
        return;
    }
    let a = a.min(1.0);
    let da = px[3] as f32 / 255.0;
    let oa = a + da * (1.0 - a);
    if oa <= 0.0 {
        return;
    }
    let k = a / oa;
    px[0] = (c.blue as f32 * k + px[0] as f32 * (1.0 - k)) as u8;
    px[1] = (c.green as f32 * k + px[1] as f32 * (1.0 - k)) as u8;
    px[2] = (c.red as f32 * k + px[2] as f32 * (1.0 - k)) as u8;
    px[3] = (oa * 255.0 + 0.5) as u8;
}

struct Canvas<'a> {
    data: &'a mut [u8],
    stride: usize,
    w: i32,
    h: i32,
}

impl Canvas<'_> {
    fn blend(&mut self, x: i32, y: i32, c: lv_color_t, a: f32) {
        if x < 0 || y < 0 || x >= self.w || y >= self.h {
            return;
        }
        let i = y as usize * self.stride + x as usize * 4;
        blend(&mut self.data[i..i + 4], c, a);
    }

    fn hline(&mut self, y: i32, c: lv_color_t, a: f32, thick: i32) {
        for t in 0..thick {
            let yy = y + t - thick / 2;
            for x in 0..self.w {
                self.blend(x, yy, c, a);
            }
        }
    }

    fn vline(&mut self, x: i32, c: lv_color_t, a: f32) {
        for y in 0..self.h {
            self.blend(x, y, c, a);
        }
    }
}

/// The frequencies the curve is worked out at: one band is one octave, so
/// frequency doubles every column.
fn curve_freqs(w: i32) -> Vec<i32> {
    let col = column_width(w) as f64;
    let first = col / 2.0;
    let lo = FIRST_CENTRE.log2() - first / col;
    let hi = FIRST_CENTRE.log2() + (w as f64 - first) / col;
    (0..=CURVE_POINTS)
        .map(|i| 2f64.powf(lo + (hi - lo) * i as f64 / CURVE_POINTS as f64).round() as i32)
        .collect()
}

/// The curve's height per pixel column, interpolated between the points.
fn curve_ys(curve: &[i32], w: i32, mid: f32, per_tenth: f32) -> Vec<f32> {
    (0..w)
        .map(|x| {
            let pos = x as f32 * CURVE_POINTS as f32 / (w - 1).max(1) as f32;
            let i = (pos as usize).min(CURVE_POINTS - 1);
            let t = pos - i as f32;
            let tenths = curve[i] as f32 + (curve[i + 1] - curve[i]) as f32 * t;
            mid - tenths * per_tenth
        })
        .collect()
}

fn paint_plot(cv: &mut Canvas, curve: &[i32], ink: lv_color_t, accent: lv_color_t) {
    cv.data.fill(0);
    let (w, h) = (cv.w, cv.h);
    if w < 2 || h < 2 {
        return;
    }
    let mid = h as f32 / 2.0;
    let per_tenth = half_range(h) / (GAIN_MAX_DB * 10) as f32;

    // The scale every 6 dB, the 0 dB line stronger; a faint line down each band.
    for db in (-GAIN_MAX_DB..=GAIN_MAX_DB).step_by(6) {
        let y = (mid - db as f32 * 10.0 * per_tenth).round() as i32;
        cv.hline(y, ink, if db == 0 { 0.45 } else { 0.16 }, if db == 0 { 2 } else { 1 });
    }
    for i in 0..BANDS {
        let x = (column_width(w) * (i as f32 + 0.5)).round() as i32;
        cv.vline(x, ink, 0.08);
    }

    let ys = curve_ys(curve, w, mid, per_tenth);

    // The colour between the curve and 0 dB, strongest at the curve.
    for (x, &y) in ys.iter().enumerate() {
        let span = (y - mid).abs();
        if span < 0.5 {
            continue;
        }
        let a = y.min(mid).floor() as i32;
        let b = y.max(mid).ceil() as i32;
        for yy in a.max(0)..=b.min(h - 1) {
            let frac = ((yy as f32 + 0.5 - mid).abs() / span).min(1.0);
            cv.blend(x as i32, yy, accent, 0.06 + 0.30 * frac);
        }
    }

    // The line itself, its edges smoothed by the distance to it.
    let half = 1.6f32;
    for x in 0..w as usize {
        let slope = if x + 1 < w as usize { ys[x + 1] - ys[x] } else { ys[x] - ys[x - 1] };
        let norm = (1.0 + slope * slope).sqrt();
        let reach = half * norm + 2.0;
        let a = (ys[x] - reach).floor() as i32;
        let b = (ys[x] + reach).ceil() as i32;
        for yy in a.max(0)..=b.min(h - 1) {
            let d = (yy as f32 + 0.5 - ys[x]).abs() / norm;
            cv.blend(x as i32, yy, accent, half + 0.5 - d);
        }
    }
}

fn render_plot() {
    let buf = BUF.get();
    let Some(w) = WIDGETS.get() else { return };
    if buf.is_null() {
        return;
    }
    let t = theme::theme();
    let on = eq::enabled();
    let accent = if on { t.accent } else { t.text_secondary };
    unsafe {
        let (bw, bh, stride) = ((*buf).header.w() as i32, (*buf).header.h() as i32, (*buf).header.stride() as usize);
        let curve = eq::response_curve(&curve_freqs(bw), CURVE_RATE);
        let data = std::slice::from_raw_parts_mut((*buf).data, stride * bh as usize);
        paint_plot(&mut Canvas { data, stride, w: bw, h: bh }, &curve, t.text_secondary, accent);
        lv_image_cache_drop(buf as *const _);
    }
    w.plot.invalidate();
}

// ---------------------------------------------------------------------------
// The knobs, the values and the chosen band
// ---------------------------------------------------------------------------

fn paint_knob(band: usize) {
    let Some(w) = WIDGETS.get() else { return };
    let t = theme::theme();
    let k = w.knobs[band];
    let on = eq::enabled();
    let chosen = band == SELECTED.get();
    let size = if chosen { KNOB_CHOSEN } else { KNOB };
    let tenths = eq::band_tenths(band);
    k.size(size, size);
    k.pos(column_x(band) - size / 2, value_y(tenths) - size / 2);
    let accent = if on { t.accent } else { t.text_secondary };
    k.style_bg_color(if chosen { accent } else { lv::WHITE }, 0);
    k.style_border_color(if chosen { lv::WHITE } else { accent }, 0);
    k.style_border_width(if chosen { 3 } else { 4 }, 0);

    w.values[band].text(&short_db(tenths));
    w.values[band].style_text_color(if chosen && on { t.accent } else { t.text_secondary }, 0);
}

fn paint_band_card() {
    let Some(w) = WIDGETS.get() else { return };
    let sel = SELECTED.get();
    w.band_title.text(&freq_long(BAND_FREQ[sel]));
    w.band_value.text(&long_db(eq::band_tenths(sel)));
    let t = theme::theme();
    w.band_value.style_text_color(if eq::enabled() { t.accent } else { t.text_secondary }, 0);
}

fn paint_headroom() {
    let Some(w) = WIDGETS.get() else { return };
    let tenths = if eq::enabled() { eq::auto_headroom_tenths() } else { 0 };
    if tenths >= 0 {
        w.headroom.hidden(true);
        return;
    }
    let db = format!("{},{} dB", -tenths / 10, -tenths % 10);
    w.headroom.text(&trf("eq_headroom_note", &[&db]));
    w.headroom.hidden(false);
}

fn set_controls_enabled(on: bool) {
    let Some(w) = WIDGETS.get() else { return };
    w.board.clickable(on);
    for b in w.band_btns {
        b.set_state(LV_STATE_DISABLED, !on);
    }
    w.band_card.style_opa(if on { OPA_COVER } else { OPA_50 }, 0);
    w.reset_btn.clickable(on);
    w.reset_btn.style_opa(if on { OPA_COVER } else { OPA_40 }, 0);
}

fn paint_all() {
    for i in 0..BANDS {
        paint_knob(i);
    }
    paint_band_card();
    render_plot();
}

/// A band's value changed: what it moves on the page.
fn band_changed(band: usize) {
    paint_knob(band);
    if band == SELECTED.get() {
        paint_band_card();
    }
    render_plot();
}

/// After a change is finished: the file, and what is worked out from all ten.
fn settled() {
    eq::save();
    paint_headroom();
}

fn select_band(band: usize) {
    let old = SELECTED.get();
    if band >= BANDS || band == old {
        return;
    }
    SELECTED.set(band);
    paint_knob(old);
    paint_knob(band);
    paint_band_card();
}

/// Repaints the page from the engine: after a preset, or the control centre.
pub fn refresh() {
    let Some(w) = WIDGETS.get() else { return };
    let on = eq::enabled();
    w.enable_sw.set_state(LV_STATE_CHECKED, on);
    set_controls_enabled(on);
    let width = eq::width();
    for (i, p) in w.width_pills.iter().enumerate() {
        settingsrow::pill_active(Some(*p), width == i as i32);
    }
    paint_all();
    paint_headroom();
}

// ---------------------------------------------------------------------------
// Touch
// ---------------------------------------------------------------------------

fn board_cb(e: Event) {
    let Some(w) = WIDGETS.get() else { return };
    let indev = unsafe { lv_indev_active() };
    if indev.is_null() || !eq::enabled() {
        return;
    }
    let mut p = lv_point_t { x: 0, y: 0 };
    let mut a = lv_area_t { x1: 0, y1: 0, x2: 0, y2: 0 };
    unsafe {
        lv_indev_get_point(indev, &mut p);
        lv_obj_get_coords(w.board.raw(), &mut a);
    }
    let code = e.code();
    if code == LV_EVENT_PRESSED {
        let band = ((p.x - a.x1 - AXIS_WIDTH) as f32 / column_width(PLOT_W.get())).floor() as i32;
        let band = band.clamp(0, BANDS as i32 - 1) as usize;
        select_band(band);
        PRESSING.set(true);
        DRAGGING.set(false);
        PRESS_AT.set((p.x, p.y));
        PRESS_VALUE.set(eq::band_tenths(band));
    } else if code == LV_EVENT_PRESSING && PRESSING.get() {
        let dy = p.y - PRESS_AT.get().1;
        if !DRAGGING.get() && dy.abs() < DRAG_SLOP {
            return;
        }
        DRAGGING.set(true);
        let sel = SELECTED.get();
        let tenths =
            PRESS_VALUE.get() - (dy as f32 * (GAIN_MAX_DB * 10) as f32 / half_range(PLOT_H.get())).round() as i32;
        let before = eq::band_tenths(sel);
        eq::set_band_tenths(sel, tenths);
        if eq::band_tenths(sel) != before {
            band_changed(sel);
        }
    } else if code == LV_EVENT_RELEASED || code == LV_EVENT_PRESS_LOST {
        if PRESSING.get() && DRAGGING.get() {
            settled();
        }
        PRESSING.set(false);
        DRAGGING.set(false);
    }
}

fn step(step: i32) {
    if !eq::enabled() {
        return;
    }
    let sel = SELECTED.get();
    let before = eq::band_tenths(sel);
    eq::set_band_tenths(sel, if step == 0 { 0 } else { before + step });
    if eq::band_tenths(sel) != before {
        band_changed(sel);
        settled();
    }
}

fn width_cb(_: Event, width: i32) {
    if switcher::back_drag_active() {
        return;
    }
    eq::set_width(width);
    refresh();
}

/// The plot's picture exists only while the page is on screen.
fn screen_loaded() {
    let Some(w) = WIDGETS.get() else { return };
    if BUF.get().is_null() {
        let buf = unsafe {
            lv_draw_buf_create(PLOT_W.get().max(1) as u32, PLOT_H.get().max(1) as u32, LV_COLOR_FORMAT_ARGB8888, LV_STRIDE_AUTO)
        };
        if !buf.is_null() {
            BUF.set(buf);
            unsafe { lv_image_set_src(w.plot.raw(), buf as *const _) };
        }
    }
    refresh();
}

fn screen_unloaded() {
    let Some(w) = WIDGETS.get() else { return };
    let buf = BUF.replace(std::ptr::null_mut());
    if !buf.is_null() {
        unsafe {
            lv_image_set_src(w.plot.raw(), std::ptr::null());
            lv_image_cache_drop(buf as *const _);
            lv_draw_buf_destroy(buf);
        }
    }
}

fn theme_changed() {
    let Some(w) = WIDGETS.get() else { return };
    let t = theme::theme();
    for b in w.band_btns {
        b.style_bg_color(t.surface_pressed, 0);
    }
    refresh();
}

// ---------------------------------------------------------------------------
// Construction
// ---------------------------------------------------------------------------

fn corner_button(scr: Obj, cfg: &GuiConfig, slot: i32, glyph: &'static Icon, cb: fn()) -> Obj {
    let b = Obj::button(scr);
    b.size(56, 56);
    b.style_bg_opa(OPA_TRANSP, 0);
    b.style_border_width(0, 0);
    b.style_shadow_width(0, 0);
    b.style_pad_all(0, 0);
    b.align(LV_ALIGN_TOP_RIGHT, -cfg.padding - slot * (56 + 6), cfg.padding + cfg.top_bar_height);
    b.on(LV_EVENT_CLICKED, move |_| cb());
    let i = Obj::image(b);
    i.src(glyph);
    i.add_style(&STYLE_ICON, 0);
    i.center();
    b
}

fn small_label(parent: Obj) -> Obj {
    let l = Obj::label(parent);
    l.style_text_font(font::ui16(), 0);
    l.add_style(&STYLE_TEXT_DIM, 0);
    l.clickable(false);
    l
}

fn card_create(parent: Obj) -> Obj {
    let card = Obj::new_obj(parent);
    card.width(lv::pct(100));
    card.add_style(&STYLE_CARD, 0);
    card.style_radius(12, 0);
    card.style_border_width(0, 0);
    card.style_shadow_width(0, 0);
    card.scrollable(false);
    card
}

/// The board, its plot, scale, values, frequencies and knobs.
fn build_board(container: Obj) -> (Obj, Obj, [Obj; BANDS], [Obj; BANDS]) {
    let card = card_create(container);
    card.height(BOARD_HEIGHT + 2 * CARD_PAD);
    card.style_pad_all(CARD_PAD, 0);

    let board = Obj::new_obj(card);
    board.remove_style_all();
    board.size(lv::pct(100), BOARD_HEIGHT);
    board.scrollable(false);
    board.scroll_chain_hor(false);
    board.scroll_chain_ver(false);
    board.clickable(true);
    for code in [LV_EVENT_PRESSED, LV_EVENT_PRESSING, LV_EVENT_RELEASED, LV_EVENT_PRESS_LOST] {
        board.on(code, board_cb);
    }
    card.update_layout();

    PLOT_W.set(board.get_width() - AXIS_WIDTH - RIGHT_PAD);
    PLOT_H.set(BOARD_HEIGHT - TOP_ROW - BOTTOM_ROW);

    let plot = Obj::image(board);
    plot.size(PLOT_W.get(), PLOT_H.get());
    plot.pos(AXIS_WIDTH, TOP_ROW);
    plot.clickable(false);

    // The scale, right-aligned against the plot.
    let lh = font::ui16().line_height();
    for db in (-GAIN_MAX_DB..=GAIN_MAX_DB).rev().step_by(6) {
        let l = small_label(board);
        l.text(&if db > 0 { format!("+{db}") } else { db.to_string() });
        l.width(AXIS_WIDTH - 8);
        l.style_text_align(LV_TEXT_ALIGN_RIGHT, 0);
        l.pos(0, value_y(db * 10) - lh / 2);
    }

    let col = column_width(PLOT_W.get()) as i32;
    let mut values = [board; BANDS];
    let mut knobs = [board; BANDS];
    for i in 0..BANDS {
        let v = small_label(board);
        v.width(col + 6);
        v.style_text_align(LV_TEXT_ALIGN_CENTER, 0);
        v.pos(column_x(i) - (col + 6) / 2, 2);
        values[i] = v;

        let f = small_label(board);
        f.text(&freq_short(BAND_FREQ[i]));
        f.width(col + 6);
        f.style_text_align(LV_TEXT_ALIGN_CENTER, 0);
        f.pos(column_x(i) - (col + 6) / 2, BOARD_HEIGHT - BOTTOM_ROW + 6);

        let k = Obj::new_obj(board);
        k.remove_style_all();
        k.style_radius(RADIUS_CIRCLE, 0);
        k.style_bg_opa(OPA_COVER, 0);
        k.style_border_opa(OPA_COVER, 0);
        k.style_shadow_width(8, 0);
        k.style_shadow_opa(OPA_30, 0);
        k.style_shadow_color(lv::BLACK, 0);
        k.clickable(false);
        k.scrollable(false);
        knobs[i] = k;
    }
    (board, plot, knobs, values)
}

fn round_button(parent: Obj, text: &str, glyph: Option<&'static Icon>, by: i32) -> Obj {
    let b = Obj::button(parent);
    b.size(56, 56);
    b.style_radius(RADIUS_CIRCLE, 0);
    b.style_bg_color(theme::theme().surface_pressed, 0);
    b.style_bg_opa(OPA_COVER, 0);
    b.style_border_width(0, 0);
    b.style_shadow_width(0, 0);
    b.style_pad_all(0, 0);
    b.style_opa(OPA_40, LV_STATE_DISABLED);
    b.on(LV_EVENT_SHORT_CLICKED, move |_| step(by));
    if by != 0 {
        // Held, it keeps stepping.
        b.on(LV_EVENT_LONG_PRESSED_REPEAT, move |_| step(by));
    }
    if let Some(g) = glyph {
        let icon = Obj::image(b);
        icon.src(g);
        icon.add_style(&STYLE_ICON, 0);
        icon.center();
    } else {
        let l = Obj::label(b);
        l.text(text);
        l.add_style(&STYLE_TEXT, 0);
        l.style_text_font(font::ui32(), 0);
        l.center();
    }
    b
}

fn build_band_card(container: Obj) -> (Obj, Obj, Obj, [Obj; 3]) {
    let card = card_create(container);
    card.height(96);
    card.style_pad_hor(18, 0);
    card.style_pad_ver(0, 0);
    card.style_pad_column(10, 0);
    card.flex_flow(LV_FLEX_FLOW_ROW);
    card.flex_align(LV_FLEX_ALIGN_START, LV_FLEX_ALIGN_CENTER, LV_FLEX_ALIGN_CENTER);

    let text = Obj::new_obj(card);
    text.remove_style_all();
    text.flex_grow(1);
    text.height(SIZE_CONTENT);
    text.flex_flow(LV_FLEX_FLOW_COLUMN);
    text.style_pad_row(2, 0);
    text.clickable(false);

    let title = Obj::label(text);
    title.add_style(&STYLE_TEXT, 0);
    title.style_text_font(font::ui24(), 0);
    let value = Obj::label(text);
    value.style_text_font(font::ui22(), 0);

    let btns = [
        round_button(card, "-", None, -STEP_TENTHS),
        round_button(card, "+", None, STEP_TENTHS),
        round_button(card, "", Some(&ICON_RESET), 0),
    ];
    (card, title, value, btns)
}

fn note(parent: Obj, text: Option<&str>) -> Obj {
    let l = Obj::label(parent);
    l.long_mode(LV_LABEL_LONG_MODE_WRAP);
    l.width(lv::pct(100));
    l.add_style(&STYLE_TEXT_DIM, 0);
    l.style_text_font(font::ui20(), 0);
    if let Some(t) = text {
        l.text(&tr(t));
    }
    l
}

pub fn init(cfg: &GuiConfig) {
    SELECTED.set(5);
    eqsettings::set_reload_cb(refresh);

    let scr = Obj::screen();
    SCREEN.set(Some(scr));
    let container = settingsrow::page(scr, cfg, "equaliser");
    settingsrow::title_corner_slots(settingsrow::page_title(scr), cfg, 2);

    // The stored switch, not the event's target, is read.
    let (_, enable_sw) = settingsrow::toggle(container, "on", |e| {
        eq::set_enabled(e.target().checked());
        refresh();
    });

    let (board, plot, knobs, values) = build_board(container);
    let (band_card, band_title, band_value, band_btns) = build_band_card(container);

    let (_, pills) = settingsrow::pills(container, "eq_width");
    const WIDTH_KEYS: [&str; WIDTHS as usize] = ["eq_width_wide", "eq_width_normal", "eq_width_narrow"];
    let width_pills: [Obj; WIDTHS as usize] =
        std::array::from_fn(|i| settingsrow::pill(pills, WIDTH_KEYS[i], i as i32, width_cb));
    note(container, Some("eq_width_note"));

    let headroom = note(container, None);
    note(container, Some("eq_page_note"));

    corner_button(scr, cfg, 0, &ICON_MUSIC_SETTINGS, eqsettings::open);
    let reset_btn = corner_button(scr, cfg, 1, &ICON_RESET, || {
        confirm::show(
            Some("musicsettings_reset_the_equaliser"),
            Some("musicsettings_eq_reset_confirm_note"),
            Some("reset"),
            Some(Box::new(|| {
                eq::reset();
                refresh();
            })),
        );
    });

    WIDGETS.set(Some(W {
        enable_sw,
        reset_btn,
        board,
        plot,
        knobs,
        values,
        band_card,
        band_title,
        band_value,
        band_btns,
        width_pills,
        headroom,
    }));

    refresh();
    scr.on(LV_EVENT_SCREEN_LOADED, |_| screen_loaded());
    scr.on(LV_EVENT_SCREEN_UNLOADED, |_| screen_unloaded());
    switcher::attach_back_gesture(Some(scr));
    theme::register_refresh(theme_changed);
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn numbers() {
        assert_eq!(short_db(35), "+3,5");
        assert_eq!(short_db(-120), "-12");
        assert_eq!(short_db(0), "0");
        assert_eq!(long_db(-5), "-0,5 dB");
        assert_eq!(long_db(0), "0,0 dB");
        assert_eq!(freq_short(16000), "16k");
        assert_eq!(freq_short(500), "500");
        assert_eq!(freq_long(31), "31 Hz");
        assert_eq!(freq_long(2000), "2 kHz");
    }

    #[test]
    fn plot_paints_a_flat_curve() {
        let (w, h) = (100, 60);
        let mut data = vec![0u8; w * h * 4];
        let curve = vec![0; CURVE_POINTS + 1];
        let freqs = curve_freqs(w as i32);
        assert_eq!(freqs.len(), CURVE_POINTS + 1);
        assert!(freqs[0] < freqs[CURVE_POINTS]);
        paint_plot(&mut Canvas { data: &mut data, stride: w * 4, w: w as i32, h: h as i32 }, &curve, lv::WHITE, lv::WHITE);
        // The 0 dB line runs through the middle.
        let mid = (h / 2) * w * 4 + 50 * 4;
        assert!(data[mid + 3] > 200);
    }

    #[test]
    fn page_builds_and_loads() {
        use crate::testutil::{with_lvgl, H, W as SW};
        with_lvgl(|| {
            let cfg = GuiConfig { screen_width: SW, screen_height: H, padding: 12, top_bar_height: 48, sd_root_path: "/tmp".into() };
            crate::screens::create_all();
            confirm::init(&cfg);
            eqsettings::init(&cfg);
            init(&cfg);
            let s = screen().unwrap();
            s.send_event(LV_EVENT_SCREEN_LOADED, std::ptr::null_mut());
            step(STEP_TENTHS);
            s.send_event(LV_EVENT_SCREEN_UNLOADED, std::ptr::null_mut());
        });
    }
}
