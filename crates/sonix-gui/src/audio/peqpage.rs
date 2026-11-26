//! Parametric equaliser (peqpage.c).
//!
//! Two screens. The main one shows the response curve plus the list of
//! PEQ_BANDS bands, so the whole filter can be read at a glance. The second
//! edits a single band and exists once for all of them: the same screen
//! refilled with different numbers, rather than one idle copy per band.

use super::{peqautoeq, peqsettings};
use crate::lv::{self, font, sys::*, Image, Obj, Timer, Ui, UiRef, OPA_40, OPA_50, OPA_COVER, OPA_TRANSP, RADIUS_CIRCLE, SIZE_CONTENT};
use crate::shell::gui::GuiConfig;
use crate::shell::icons::*;
use crate::shell::theme::{self, theme, STYLE_ACCENT_BG, STYLE_CARD, STYLE_CARD_PRESSED, STYLE_ICON, STYLE_SCREEN, STYLE_TEXT, STYLE_TEXT_DIM};
use crate::shell::{confirm, settingsrow, switcher};
use sonix_system::audio::eq::{self, peq, PeqBand};
use sonix_system::audio::eq::{
    PEQ_BANDS, PEQ_FREQ_MAX, PEQ_FREQ_MIN, PEQ_GAIN_MAX_TENTHS, PEQ_GAIN_MIN_TENTHS, PEQ_PREAMP_MIN_TENTHS, PEQ_Q_MAX, PEQ_Q_MIN,
    PEQ_TYPE_COUNT, PEQ_TYPE_HIGHPASS, PEQ_TYPE_HIGHSHELF, PEQ_TYPE_LOWPASS, PEQ_TYPE_LOWSHELF, PEQ_TYPE_PEAK,
};
use sonix_system::core::lang::{tr, trf};

static MAIN_SCREEN: Ui<Option<Obj>> = Ui::new(None);
static BAND_SCREEN: Ui<Option<Obj>> = Ui::new(None);

/// The page's screen, once built.
pub fn screen() -> Option<Obj> {
    MAIN_SCREEN.get()
}

// ---------------------------------------------------------------------------
// Number formatting
// ---------------------------------------------------------------------------

/// "105 Hz", "12,0 kHz". The decimal comma follows the Italian base UI; other
/// languages get the separator changed along with the rest of the translation.
fn freq_text(hz: i32) -> String {
    if hz < 1000 {
        format!("{hz} Hz")
    } else {
        format!("{},{} kHz", hz / 1000, (hz % 1000) / 100)
    }
}

/// "+4,5 dB", "-12,0 dB", "0,0 dB". The sign is explicit even when positive:
/// on an EQ curve, boost versus cut is the first thing read.
fn gain_text(tenths: i32) -> String {
    let a = tenths.abs();
    let sign = if tenths < 0 { "-" } else if tenths > 0 { "+" } else { "" };
    format!("{sign}{},{} dB", a / 10, a % 10)
}

fn q_text(cent: i32) -> String {
    format!("{},{:02}", cent / 100, cent % 100)
}

/// Filter shape names live in the UI, not in the engine: the engine builds
/// filters, naming them is presentation. Each tr() call is spelled out
/// literally because that is how the translation extractor finds the keys.
fn type_label(kind: i32) -> String {
    match kind {
        PEQ_TYPE_PEAK => tr("peq_peak"),
        PEQ_TYPE_LOWSHELF => tr("peq_low_shelf"),
        PEQ_TYPE_HIGHSHELF => tr("peq_high_shelf"),
        PEQ_TYPE_LOWPASS => tr("peq_low_pass"),
        PEQ_TYPE_HIGHPASS => tr("peq_high_pass"),
        _ => "?".to_owned(),
    }
}

// ---------------------------------------------------------------------------
// Sliders: position to value and back
//
// Frequency and Q move logarithmically. On a linear 20..20000 slider the whole
// range below 500 Hz -- where most corrections happen -- would fit in the
// first two percent of travel, unreachable with a finger.
// ---------------------------------------------------------------------------

const FREQ_STEPS: i32 = 121; // 120 steps from 20 Hz to 20 kHz: three decades, 40 per decade
const GAIN_STEPS: i32 = 61; // -15.0 to +15.0 dB in half-decibel steps
const Q_STEPS: i32 = 61; // 0.10 to 10.00: two decades
const PREAMP_STEPS: i32 = 43; // -15.0 to +6.0 dB in half-decibel steps

fn freq_from_index(index: i32) -> i32 {
    let hz = PEQ_FREQ_MIN as f64 * 10f64.powf(3.0 * index as f64 / (FREQ_STEPS - 1) as f64);
    ((hz + 0.5) as i32).clamp(PEQ_FREQ_MIN, PEQ_FREQ_MAX)
}

fn index_from_freq(hz: i32) -> i32 {
    if hz <= PEQ_FREQ_MIN {
        return 0;
    }
    let index = (FREQ_STEPS - 1) as f64 * (hz as f64 / PEQ_FREQ_MIN as f64).log10() / 3.0;
    ((index + 0.5) as i32).clamp(0, FREQ_STEPS - 1)
}

fn gain_from_index(index: i32) -> i32 {
    PEQ_GAIN_MIN_TENTHS + index * 5
}
fn index_from_gain(tenths: i32) -> i32 {
    (tenths - PEQ_GAIN_MIN_TENTHS) / 5
}

fn q_from_index(index: i32) -> i32 {
    let q = PEQ_Q_MIN as f64 * 10f64.powf(2.0 * index as f64 / (Q_STEPS - 1) as f64);
    ((q + 0.5) as i32).clamp(PEQ_Q_MIN, PEQ_Q_MAX)
}

fn index_from_q(cent: i32) -> i32 {
    if cent <= PEQ_Q_MIN {
        return 0;
    }
    let index = (Q_STEPS - 1) as f64 * (cent as f64 / PEQ_Q_MIN as f64).log10() / 2.0;
    ((index + 0.5) as i32).clamp(0, Q_STEPS - 1)
}

fn preamp_from_index(index: i32) -> i32 {
    PEQ_PREAMP_MIN_TENTHS + index * 5
}
fn index_from_preamp(tenths: i32) -> i32 {
    (tenths - PEQ_PREAMP_MIN_TENTHS) / 5
}

// ---------------------------------------------------------------------------
// Response graph
//
// Sixty-one points from 20 Hz to 20 kHz, spaced by decade like any response
// plot. The grid then lands on useful values for free: four vertical lines
// over three decades fall exactly on 20, 200, 2k and 20k, and five horizontal
// lines over a symmetric scale put the middle one on zero.
//
// The plot rate is fixed at 48 kHz, the rate most material plays at. A curve
// that reshaped itself per track would be describing the file, not the filter.
// ---------------------------------------------------------------------------

const GRAPH_POINTS: usize = 61;
const GRAPH_RATE: i32 = 48000;
const GRAPH_RANGE_TENTHS: i32 = 180; // +/- 18 dB, covering everything the bands can ask for

static GRAPH: Ui<Option<Obj>> = Ui::new(None);
static GRAPH_SERIES: Ui<*mut lv_chart_series_t> = Ui::new(std::ptr::null_mut());
/// The chart reads the points straight from here (an external y array).
static GRAPH_VALUES: UiRef<[i32; GRAPH_POINTS]> = UiRef::new([0; GRAPH_POINTS]);

fn graph_freq(index: usize) -> i32 {
    let hz = PEQ_FREQ_MIN as f64 * 10f64.powf(3.0 * index as f64 / (GRAPH_POINTS - 1) as f64);
    (hz + 0.5) as i32
}

fn graph_refresh() {
    let Some(g) = GRAPH.get() else { return };
    let values: Vec<i32> = (0..GRAPH_POINTS)
        .map(|i| eq::peq_response_tenths(graph_freq(i), GRAPH_RATE).clamp(-GRAPH_RANGE_TENTHS, GRAPH_RANGE_TENTHS))
        .collect();
    GRAPH_VALUES.with(|a| a.copy_from_slice(&values));
    unsafe { lv_chart_refresh(g.raw()) };
}

fn graph_paint_theme() {
    let Some(g) = GRAPH.get() else { return };
    let t = theme();
    g.style_bg_color(t.surface_pressed, 0);
    g.style_line_color(t.text_secondary, LV_PART_MAIN);
    let series = GRAPH_SERIES.get();
    if !series.is_null() {
        unsafe { lv_chart_set_series_color(g.raw(), series, t.accent) };
    }
}

fn build_graph(parent: Obj) {
    let card = Obj::new_obj(parent);
    card.width(lv::pct(100));
    card.height(236);
    card.add_style(&STYLE_CARD, 0);
    card.style_radius(12, 0);
    card.style_border_width(0, 0);
    card.style_shadow_width(0, 0);
    card.style_pad_all(14, 0);
    card.scrollable(false);
    // Not clickable, so the back gesture can start on top of the graph.
    card.clickable(false);

    let g = Obj::from_raw(unsafe { lv_chart_create(card.raw()) }).expect("lv_chart_create");
    g.size(lv::pct(100), 168);
    g.align(LV_ALIGN_TOP_MID, 0, 0);
    g.clickable(false);
    g.style_border_width(0, 0);
    g.style_radius(8, 0);
    g.style_pad_all(6, 0);
    let values = GRAPH_VALUES.with(|a| a.as_mut_ptr());
    unsafe {
        lv_chart_set_type(g.raw(), LV_CHART_TYPE_LINE);
        lv_chart_set_point_count(g.raw(), GRAPH_POINTS as u32);
        lv_chart_set_axis_range(g.raw(), LV_CHART_AXIS_PRIMARY_Y, -GRAPH_RANGE_TENTHS, GRAPH_RANGE_TENTHS);
        lv_chart_set_div_line_count(g.raw(), 5, 4);
        // No point markers: with sixty-one points the bare line reads better.
        lv_obj_set_style_size(g.raw(), 0, 0, LV_PART_INDICATOR);
        let series = lv_chart_add_series(g.raw(), theme().accent, LV_CHART_AXIS_PRIMARY_Y);
        lv_chart_set_series_ext_y_array(g.raw(), series, values);
        GRAPH_SERIES.set(series);
    }
    g.style_line_width(3, LV_PART_ITEMS);
    GRAPH.set(Some(g));

    // Axis labels under the vertical grid lines. Laid out by a flex row rather
    // than at computed pixel offsets, since the card width depends on the page
    // padding.
    let marks = Obj::new_obj(card);
    marks.size(lv::pct(100), SIZE_CONTENT);
    marks.align(LV_ALIGN_BOTTOM_MID, 0, 0);
    marks.style_bg_opa(OPA_TRANSP, 0);
    marks.style_border_width(0, 0);
    marks.style_pad_all(0, 0);
    marks.scrollable(false);
    marks.clickable(false);
    marks.flex_flow(LV_FLEX_FLOW_ROW);
    marks.flex_align(LV_FLEX_ALIGN_SPACE_BETWEEN, LV_FLEX_ALIGN_CENTER, LV_FLEX_ALIGN_CENTER);
    for m in ["20", "200", "2k", "20k"] {
        let mark = Obj::label(marks);
        mark.text(m);
        mark.add_style(&STYLE_TEXT_DIM, 0);
        mark.style_text_font(font::ui18(), 0);
    }

    graph_paint_theme();
    graph_refresh();
}

// ---------------------------------------------------------------------------
// Single band screen
// ---------------------------------------------------------------------------

/// The band open in the edit screen, if any.
static EDITING: Ui<Option<usize>> = Ui::new(None);

static BAND_TITLE: Ui<Option<Obj>> = Ui::new(None);
static BAND_ON_SWITCH: Ui<Option<Obj>> = Ui::new(None);
static TYPE_PILLS: Ui<[Option<Obj>; PEQ_TYPE_COUNT as usize]> = Ui::new([None; PEQ_TYPE_COUNT as usize]);
/// (value label, slider) of each band slider.
static FREQ: Ui<Option<(Obj, Obj)>> = Ui::new(None);
static GAIN: Ui<Option<(Obj, Obj)>> = Ui::new(None);
static GAIN_CARD: Ui<Option<Obj>> = Ui::new(None);
static Q: Ui<Option<(Obj, Obj)>> = Ui::new(None);

/// Gain is meaningless on a low-pass or high-pass, so its card is hidden
/// instead of sitting there accepting changes that do nothing.
fn type_has_gain(kind: i32) -> bool {
    matches!(kind, PEQ_TYPE_PEAK | PEQ_TYPE_LOWSHELF | PEQ_TYPE_HIGHSHELF)
}

fn paint_pill(btn: Option<Obj>, on: bool) {
    let Some(btn) = btn else { return };
    let t = theme();
    btn.style_bg_color(if on { t.accent } else { t.surface_pressed }, 0);
    if let Some(l) = btn.child(0) {
        l.style_text_color(if on { lv::WHITE } else { t.text_primary }, 0);
    }
}

fn band_page_refresh() {
    let Some(i) = EDITING.get() else { return };
    let Some(b) = peq::band(i) else { return };

    if let Some(t) = BAND_TITLE.get() {
        t.text(&trf("peq_band", &[&(i + 1)]));
    }
    if let Some(s) = BAND_ON_SWITCH.get() {
        s.set_state(LV_STATE_CHECKED, b.on);
    }
    for (t, p) in TYPE_PILLS.get().into_iter().enumerate() {
        paint_pill(p, t as i32 == b.kind);
    }
    if let Some((v, s)) = FREQ.get() {
        s.slider_value(index_from_freq(b.freq), false);
        v.text(&freq_text(b.freq));
    }
    if let Some((v, s)) = GAIN.get() {
        s.slider_value(index_from_gain(b.gain_tenths), false);
        v.text(&gain_text(b.gain_tenths));
    }
    if let Some(c) = GAIN_CARD.get() {
        c.hidden(!type_has_gain(b.kind));
    }
    if let Some((v, s)) = Q.get() {
        s.slider_value(index_from_q(b.q_cent), false);
        v.text(&q_text(b.q_cent));
    }
}

/// Everything shown that depends on the bands.
fn refresh_all() {
    band_page_refresh();
    graph_refresh();
    refresh_main_rows();
    refresh_preamp(); // automatic headroom depends on the band just changed
}

/// Every edit goes through here: read the band, change one field, write it
/// back whole. Writing the full struct rather than a single field keeps the
/// engine seeing one already-validated state at a time.
fn band_commit(change: impl FnOnce(&mut PeqBand)) {
    let Some(i) = EDITING.get() else { return };
    let Some(mut b) = peq::band(i) else { return };
    change(&mut b);
    peq::set_band(i, b);
    refresh_all();
}

fn slider_value(s: &Ui<Option<(Obj, Obj)>>) -> i32 {
    s.get().map_or(0, |(_, sl)| sl.get_slider_value())
}

// ---------------------------------------------------------------------------
// Typing a value
//
// Tapping the gain or the Q over its slider opens a keypad, the way the stock
// player does it, and what is typed goes into the band as it is, clamped to
// the band's limits: the sliders move in steps of 0,5 dB and of a few
// hundredths of Q.
// ---------------------------------------------------------------------------

#[derive(Clone, Copy, PartialEq, Eq, Debug)]
enum EntryKind {
    Gain,
    Q,
}

const ENTRY_MAX_CHARS: usize = 7;
/// Room for digits, one comma and a leading minus.
const ENTRY_BUFFER: usize = 15;

static ENTRY_LAYER: Ui<Option<Obj>> = Ui::new(None);
static ENTRY_HEADING: Ui<Option<Obj>> = Ui::new(None);
static ENTRY_DISPLAY: Ui<Option<Obj>> = Ui::new(None);
static ENTRY_SIGN_BTN: Ui<Option<Obj>> = Ui::new(None);
static ENTRY_OK_BTN: Ui<Option<Obj>> = Ui::new(None);
static ENTRY_KIND: Ui<EntryKind> = Ui::new(EntryKind::Gain);

/// The typed text and whether it is still the old value shown for reading
/// (the first key then replaces it).
#[derive(Default, Debug, Clone, PartialEq)]
struct Entry {
    text: String,
    fresh: bool,
}
static ENTRY: UiRef<Entry> = UiRef::new(Entry { text: String::new(), fresh: false });

fn entry_paint() {
    let Some(d) = ENTRY_DISPLAY.get() else { return };
    let (text, fresh) = ENTRY.with(|e| (e.text.clone(), e.fresh));
    let unit = if ENTRY_KIND.get() == EntryKind::Gain { " dB" } else { "" };
    d.text(&format!("{}{unit}", if text.is_empty() { "0" } else { &text }));
    let t = theme();
    d.style_text_color(if fresh { t.text_secondary } else { t.text_primary }, 0);
}

/// Tenths or hundredths out of "12,5" or "-3": the number times 10^decimals,
/// rounded on the last place kept.
fn entry_parse_scaled(text: &str, decimals: u32) -> i32 {
    let (negative, digits) = match text.strip_prefix('-') {
        Some(rest) => (true, rest),
        None => (false, text),
    };
    let (mut whole, mut frac, mut frac_digits, mut round_digit) = (0i64, 0i64, 0u32, 0i64);
    let mut after_comma = false;
    for c in digits.bytes() {
        let d = (c.wrapping_sub(b'0')) as i64;
        if c == b',' {
            after_comma = true;
        } else if !after_comma {
            whole = (whole * 10 + d).min(10_000_000);
        } else if frac_digits < decimals {
            frac = frac * 10 + d;
            frac_digits += 1;
        } else if frac_digits == decimals && round_digit == 0 {
            round_digit = d;
            frac_digits += 1;
        }
    }
    for _ in frac_digits.min(decimals)..decimals {
        frac *= 10;
    }
    let scale = 10i64.pow(decimals);
    let value = (whole * scale + frac + if round_digit >= 5 { 1 } else { 0 }).min(1_000_000);
    (if negative { -value } else { value }) as i32
}

fn flip_sign(text: &mut String) {
    if text.starts_with('-') {
        text.remove(0);
    } else if text.len() < ENTRY_BUFFER {
        text.insert(0, '-');
    }
}

/// One key: a digit, ',' or '-' (which flips the sign rather than typing one).
fn entry_apply_key(e: &mut Entry, kind: EntryKind, key: char) {
    if e.fresh {
        // The old value is there to be read, not edited: the first digit starts
        // a new number, keeping only its sign for the gain. The sign key flips
        // the old value and leaves it fresh, so a +4,5 that should have been
        // -4,5 is one tap, and ± then 3 is -3.
        if key == '-' {
            flip_sign(&mut e.text);
            return;
        }
        let negative = e.text.starts_with('-');
        e.text.clear();
        if negative && kind == EntryKind::Gain {
            e.text.push('-');
        }
        e.fresh = false;
    }

    let len = e.text.len();
    if key == '-' {
        flip_sign(&mut e.text);
    } else if key == ',' {
        if !e.text.contains(',') && len < ENTRY_MAX_CHARS {
            if len == 0 || e.text == "-" {
                e.text.push('0');
            }
            e.text.push(',');
        }
    } else if len < ENTRY_MAX_CHARS {
        // No run of leading zeros: "0" followed by a digit becomes the digit.
        if e.text.trim_start_matches('-') == "0" {
            e.text.pop();
        }
        e.text.push(key);
    }
}

fn entry_delete(e: &mut Entry) {
    if e.fresh {
        e.text.clear();
        e.fresh = false;
    } else {
        e.text.pop();
    }
}

/// The keypad's own X is its way out: the back arrow goes while it is up.
fn entry_hide() {
    if let Some(l) = ENTRY_LAYER.get() {
        l.hidden(true);
    }
    if let Some(s) = BAND_SCREEN.get() {
        switcher::back_btn_hide_on_screen(s, false);
    }
}

fn entry_accept() {
    let text = ENTRY.with(|e| e.text.clone());
    if text.is_empty() || text == "-" {
        entry_hide();
        return;
    }
    match ENTRY_KIND.get() {
        EntryKind::Gain => {
            let v = entry_parse_scaled(&text, 1).clamp(PEQ_GAIN_MIN_TENTHS, PEQ_GAIN_MAX_TENTHS);
            band_commit(|b| b.gain_tenths = v);
        }
        EntryKind::Q => {
            let v = entry_parse_scaled(&text, 2).clamp(PEQ_Q_MIN, PEQ_Q_MAX);
            band_commit(|b| b.q_cent = v);
        }
    }
    entry_hide();
}

fn entry_open(kind: EntryKind) {
    if switcher::back_drag_active() {
        return;
    }
    let Some(b) = EDITING.get().and_then(peq::band) else { return };
    let (Some(layer), Some(heading), Some(sign), Some(ok)) =
        (ENTRY_LAYER.get(), ENTRY_HEADING.get(), ENTRY_SIGN_BTN.get(), ENTRY_OK_BTN.get())
    else {
        return;
    };

    ENTRY_KIND.set(kind);
    let text = match kind {
        EntryKind::Gain => {
            heading.text(&tr("gain"));
            let t = b.gain_tenths.abs();
            format!("{}{},{}", if b.gain_tenths < 0 { "-" } else { "" }, t / 10, t % 10)
        }
        EntryKind::Q => {
            heading.text("Q");
            q_text(b.q_cent)
        }
    };
    ENTRY.with(|e| *e = Entry { text, fresh: true });

    // Only the gain has a sign.
    sign.hidden(kind != EntryKind::Gain);
    // OK takes the whole last row, or what the sign key leaves of it.
    ok.width(lv::pct(if kind == EntryKind::Gain { 66 } else { 100 }));

    entry_paint();
    layer.hidden(false);
    layer.move_foreground();
    if let Some(s) = BAND_SCREEN.get() {
        switcher::back_btn_hide_on_screen(s, true);
    }
}

fn entry_key(parent: Obj, text: &str, icon: Option<&'static Image>, width_pct: i32, cb: impl FnMut(lv::Event) + 'static) -> Obj {
    let btn = Obj::button(parent);
    btn.size(lv::pct(width_pct), lv::pct(18));
    btn.add_style(&STYLE_CARD, 0);
    btn.add_style(&STYLE_CARD_PRESSED, LV_STATE_PRESSED);
    btn.style_radius(14, 0);
    btn.style_border_width(0, 0);
    btn.style_shadow_width(0, 0);
    btn.on(LV_EVENT_CLICKED, cb);
    if let Some(icon) = icon {
        let image = Obj::image(btn);
        image.src(icon);
        image.add_style(&STYLE_ICON, 0);
        image.center();
    } else {
        let label = Obj::label(btn);
        label.text(text);
        label.add_style(&STYLE_TEXT, 0);
        label.style_text_font(font::ui32(), 0);
        label.center();
    }
    btn
}

fn press_key(key: char) {
    let kind = ENTRY_KIND.get();
    ENTRY.with(|e| entry_apply_key(e, kind, key));
    entry_paint();
}

fn press_delete() {
    ENTRY.with(entry_delete);
    entry_paint();
}

fn build_entry_layer(band_screen: Obj, cfg: &GuiConfig) {
    let layer = Obj::new_obj(band_screen);
    layer.size(cfg.screen_width, cfg.screen_height);
    layer.align(LV_ALIGN_TOP_LEFT, 0, 0);
    layer.add_style(&STYLE_SCREEN, 0);
    layer.style_bg_opa(OPA_COVER, 0);
    layer.style_border_width(0, 0);
    layer.style_radius(0, 0);
    layer.style_pad_all(0, 0);
    layer.scrollable(false);
    layer.hidden(true);
    ENTRY_LAYER.set(Some(layer));
    // Leaving the band page by the back arrow or the gesture closes the keypad
    // with it, rather than having it greet the next band opened.
    band_screen.on(LV_EVENT_SCREEN_UNLOADED, |_| entry_hide());

    let top = cfg.padding + cfg.top_bar_height;

    let heading = Obj::label(layer);
    heading.add_style(&STYLE_TEXT, 0);
    heading.style_text_font(font::ui24(), 0);
    heading.align(LV_ALIGN_TOP_LEFT, cfg.padding + 6, top + 10);
    ENTRY_HEADING.set(Some(heading));

    let cancel = Obj::button(layer);
    cancel.size(56, 56);
    cancel.align(LV_ALIGN_TOP_RIGHT, -cfg.padding, top);
    cancel.style_bg_opa(OPA_TRANSP, 0);
    cancel.style_border_width(0, 0);
    cancel.style_shadow_width(0, 0);
    cancel.style_pad_all(0, 0);
    cancel.on(LV_EVENT_CLICKED, |_| entry_hide());
    let cancel_icon = Obj::image(cancel);
    cancel_icon.src(&*ICON_CLOSE);
    cancel_icon.add_style(&STYLE_ICON, 0);
    cancel_icon.center();

    let field = Obj::new_obj(layer);
    field.size(cfg.screen_width - 2 * cfg.padding, 84);
    field.align(LV_ALIGN_TOP_LEFT, cfg.padding, top + 66);
    field.add_style(&STYLE_CARD, 0);
    field.style_radius(12, 0);
    field.style_border_width(0, 0);
    field.style_shadow_width(0, 0);
    field.scrollable(false);
    let display = Obj::label(field);
    display.style_text_font(font::ui36_bold(), 0);
    display.align(LV_ALIGN_RIGHT_MID, -10, 0);
    ENTRY_DISPLAY.set(Some(display));

    let pad_top = top + 66 + 84 + 16;
    let pad = Obj::new_obj(layer);
    pad.size(cfg.screen_width - 2 * cfg.padding, cfg.screen_height - pad_top - cfg.padding);
    pad.align(LV_ALIGN_TOP_LEFT, cfg.padding, pad_top);
    pad.style_bg_opa(OPA_TRANSP, 0);
    pad.style_border_width(0, 0);
    pad.style_pad_all(0, 0);
    pad.style_pad_row(10, 0);
    pad.style_pad_column(10, 0);
    pad.scrollable(false);
    pad.flex_flow(LV_FLEX_FLOW_ROW_WRAP);
    pad.flex_align(LV_FLEX_ALIGN_SPACE_BETWEEN, LV_FLEX_ALIGN_START, LV_FLEX_ALIGN_START);

    for d in '1'..='9' {
        entry_key(pad, &d.to_string(), None, 31, move |_| press_key(d));
    }
    entry_key(pad, ",", None, 31, |_| press_key(','));
    entry_key(pad, "0", None, 31, |_| press_key('0'));
    let del = entry_key(pad, "", Some(&*ICON_DELETE), 31, |_| press_delete());
    del.on(LV_EVENT_LONG_PRESSED_REPEAT, |_| press_delete());

    ENTRY_SIGN_BTN.set(Some(entry_key(pad, "+/-", None, 31, |_| press_key('-'))));
    let ok = entry_key(pad, &tr("ok"), None, 100, |_| entry_accept());
    ok.add_style(&STYLE_ACCENT_BG, 0);
    if let Some(l) = ok.child(0) {
        l.style_text_color(lv::WHITE, 0);
    }
    ENTRY_OK_BTN.set(Some(ok));
}

/// The number over a slider becomes the way into the keypad: set on a rounded
/// box of the pressed-card colour, with a margin round it a finger can find.
fn entry_attach(value_label: Obj, kind: EntryKind) {
    value_label.add_style(&STYLE_CARD_PRESSED, 0);
    value_label.style_radius(10, 0);
    value_label.style_pad_hor(12, 0);
    value_label.style_pad_ver(4, 0);
    value_label.clickable(true);
    value_label.ext_click_area(20);
    value_label.on(LV_EVENT_CLICKED, move |_| entry_open(kind));
}

fn make_pill(parent: Obj, text: &str, kind: i32) -> Obj {
    let btn = Obj::button(parent);
    btn.size(SIZE_CONTENT, 52);
    btn.style_pad_hor(20, 0);
    btn.style_radius(RADIUS_CIRCLE, 0);
    btn.style_shadow_width(0, 0);
    btn.style_border_width(0, 0);
    btn.on(LV_EVENT_CLICKED, move |_| {
        if !switcher::back_drag_active() {
            band_commit(|b| b.kind = kind);
        }
    });
    let label = Obj::label(btn);
    label.text(text); // already translated by the caller
    label.style_text_font(font::ui20(), 0);
    label.center();
    btn
}

/// The round top-right buttons shared with the Music, graphic EQ and MSEB
/// screens. Slot 0 is the corner itself, slot 1 sits to its left.
fn corner_button(screen: Obj, cfg: &GuiConfig, slot: i32, glyph: &'static Image, cb: fn()) -> Obj {
    let button = Obj::button(screen);
    button.size(56, 56);
    button.style_bg_opa(OPA_TRANSP, 0);
    button.style_border_width(0, 0);
    button.style_shadow_width(0, 0);
    button.style_pad_all(0, 0);
    button.align(LV_ALIGN_TOP_RIGHT, -cfg.padding - slot * (56 + 6), cfg.padding + cfg.top_bar_height);
    button.on(LV_EVENT_CLICKED, move |_| cb());
    let icon = Obj::image(button);
    icon.src(glyph);
    icon.add_style(&STYLE_ICON, 0);
    icon.center();
    button
}

/// Reset of a single band. The main screen already resets them all, but one
/// botched band is redone far more often than the whole curve.
fn reset_band() {
    let Some(i) = EDITING.get() else { return };
    let title = trf("peq_band_reset_confirm", &[&(i + 1)]);
    confirm::show(
        Some(&title),
        Some("peq_band_reset_confirm_note"),
        Some("reset"),
        Some(Box::new(|| {
            if let Some(i) = EDITING.get() {
                peq::reset_band(i);
                refresh_all();
            }
        })),
    );
}

fn build_band_page(cfg: &GuiConfig) {
    let scr = Obj::screen();
    BAND_SCREEN.set(Some(scr));
    let container = settingsrow::page(scr, cfg, "peq_band");
    let title = settingsrow::page_title(scr);
    BAND_TITLE.set(title);
    settingsrow::title_corner_slots(title, cfg, 1);
    corner_button(scr, cfg, 0, &ICON_RESET, reset_band);

    let (_, on_switch) = settingsrow::toggle(container, "peq_on_2", |e| {
        let on = e.target().checked();
        band_commit(|b| b.on = on);
    });
    BAND_ON_SWITCH.set(Some(on_switch));

    // Shapes as pills rather than a list: only five, mutually exclusive, and
    // seeing the alternatives is half of making the choice.
    let shape_card = Obj::new_obj(container);
    shape_card.width(lv::pct(100));
    shape_card.height(SIZE_CONTENT);
    shape_card.add_style(&STYLE_CARD, 0);
    shape_card.style_radius(12, 0);
    shape_card.style_border_width(0, 0);
    shape_card.style_shadow_width(0, 0);
    shape_card.style_pad_all(18, 0);
    shape_card.style_pad_row(14, 0);
    shape_card.scrollable(false);
    shape_card.flex_flow(LV_FLEX_FLOW_COLUMN);
    shape_card.flex_align(LV_FLEX_ALIGN_START, LV_FLEX_ALIGN_START, LV_FLEX_ALIGN_START);

    let shape_name = Obj::label(shape_card);
    shape_name.text(&tr("peq_shape"));
    shape_name.add_style(&STYLE_TEXT, 0);
    shape_name.style_text_font(font::ui24(), 0);

    let pills = Obj::new_obj(shape_card);
    pills.size(lv::pct(100), SIZE_CONTENT);
    pills.style_bg_opa(OPA_TRANSP, 0);
    pills.style_border_width(0, 0);
    pills.style_pad_all(0, 0);
    pills.style_pad_gap(10, 0);
    pills.scrollable(false);
    pills.flex_flow(LV_FLEX_FLOW_ROW_WRAP);
    pills.flex_align(LV_FLEX_ALIGN_START, LV_FLEX_ALIGN_CENTER, LV_FLEX_ALIGN_START);

    let mut made = [None; PEQ_TYPE_COUNT as usize];
    for (t, slot) in made.iter_mut().enumerate() {
        *slot = Some(make_pill(pills, &type_label(t as i32), t as i32));
    }
    TYPE_PILLS.set(made);

    let (_, fv, fs) = settingsrow::slider(container, "peq_frequency", FREQ_STEPS, |_| {
        let v = slider_value(&FREQ);
        band_commit(|b| b.freq = freq_from_index(v));
    });
    FREQ.set(Some((fv, fs)));
    let (gc, gv, gs) = settingsrow::slider(container, "gain", GAIN_STEPS, |_| {
        let v = slider_value(&GAIN);
        band_commit(|b| b.gain_tenths = gain_from_index(v));
    });
    GAIN.set(Some((gv, gs)));
    GAIN_CARD.set(Some(gc));
    let (_, qv, qs) = settingsrow::slider(container, "Q", Q_STEPS, |_| {
        let v = slider_value(&Q);
        band_commit(|b| b.q_cent = q_from_index(v));
    });
    Q.set(Some((qv, qs)));

    build_entry_layer(scr, cfg);
    entry_attach(gv, EntryKind::Gain);
    entry_attach(qv, EntryKind::Q);

    switcher::attach_back_gesture(Some(scr));
}

// ---------------------------------------------------------------------------
// Main screen
// ---------------------------------------------------------------------------

static ENABLE_SWITCH: Ui<Option<Obj>> = Ui::new(None);
static RESET_BTN: Ui<Option<Obj>> = Ui::new(None);
static AUTOEQ_BTN: Ui<Option<Obj>> = Ui::new(None);
static AUTOEQ_TIMER: Ui<Option<Timer>> = Ui::new(None);
/// (value label, slider) of the preamp.
static PREAMP: Ui<Option<(Obj, Obj)>> = Ui::new(None);
static HEADROOM_LABEL: Ui<Option<Obj>> = Ui::new(None);
/// (row, value label) of each band.
static BAND_ROWS: Ui<[Option<(Obj, Obj)>; PEQ_BANDS]> = Ui::new([None; PEQ_BANDS]);

/// One-line band summary for the list: where it acts and by how much. Pass
/// filters have no gain, so the shape name replaces it -- printing "0,0 dB"
/// there would look like a reading rather than an absence.
fn band_summary(b: &PeqBand) -> String {
    if !b.on {
        return tr("peq_off");
    }
    if !type_has_gain(b.kind) {
        return format!("{}  {}", type_label(b.kind), freq_text(b.freq));
    }
    format!("{}  {}", freq_text(b.freq), gain_text(b.gain_tenths))
}

fn refresh_main_rows() {
    for (i, r) in BAND_ROWS.get().into_iter().enumerate() {
        let (Some((row, value)), Some(b)) = (r, peq::band(i)) else { continue };
        // The name is rewritten on every refresh, not only at build time: the
        // translation file holds "Band %d", so the formatted "Band 3" on screen
        // is not a key the language switch can retranslate on its own.
        if let Some(name) = row.child(0) {
            name.text(&trf("peq_band", &[&(i + 1)]));
        }
        value.text(&band_summary(&b));
    }
}

fn refresh_preamp() {
    let Some((value, slider)) = PREAMP.get() else { return };
    let tenths = peq::preamp();
    slider.slider_value(index_from_preamp(tenths), false);
    value.text(&gain_text(tenths));

    // What the engine does to the level on its own, which is not always a cut:
    // MSEB hands level back when its curve takes more away than it adds, so
    // this can read either way. Shown only when non-zero, since a "0,0 dB" line
    // is noise.
    if let Some(l) = HEADROOM_LABEL.get() {
        let headroom = eq::auto_headroom_tenths();
        if headroom == 0 {
            l.hidden(true);
        } else {
            l.text(&trf("peq_headroom_auto", &[&gain_text(headroom)]));
            l.hidden(false);
        }
    }
}

/// Everything on the page except the switch itself follows the switch: the
/// reset, the preamp and the band rows go dead and half-lit while the
/// parametric is off, the way the graphic equaliser and MSEB do it.
fn apply_enabled(on: bool) {
    if let Some(b) = RESET_BTN.get() {
        b.set_state(LV_STATE_DISABLED, !on);
        b.clickable(on);
        b.style_opa(if on { OPA_COVER } else { OPA_40 }, 0);
    }
    if let Some((_, s)) = PREAMP.get() {
        s.set_state(LV_STATE_DISABLED, !on);
    }
    for (row, _) in BAND_ROWS.get().into_iter().flatten() {
        row.clickable(on);
        row.style_opa(OPA_COVER, 0);
        for c in row.children() {
            c.style_opa(if on { OPA_COVER } else { OPA_50 }, 0);
        }
    }
}

fn reset_all() {
    // The band count is substituted into the translated sentence from
    // PEQ_BANDS, so the two cannot drift apart.
    let message = trf("peq_reset_all_confirm_note", &[&PEQ_BANDS]);
    confirm::show(
        Some("peq_reset_the_parametric_equaliser"),
        Some(&message),
        Some("reset"),
        Some(Box::new(|| {
            peq::reset();
            refresh_preamp();
            refresh_main_rows();
            graph_refresh();
        })),
    );
}

fn open_settings() {
    if let Some(s) = peqsettings::screen() {
        switcher::switch_screen(s);
    }
}

fn open_autoeq() {
    if peqautoeq::network_needed() {
        return;
    }
    peqautoeq::open();
}

/// The AutoEq button at half strength without a network; a tap on it then only
/// says why.
fn autoeq_btn_refresh() {
    if let Some(b) = AUTOEQ_BTN.get() {
        b.style_opa(if peqautoeq::network_ready() { OPA_COVER } else { OPA_40 }, 0);
    }
}

fn screen_loaded() {
    // The switch as well, and not only at build time: the parametric can also
    // be turned on from the control centre, so the page must show the engine's
    // state on every load.
    if let Some(s) = ENABLE_SWITCH.get() {
        s.set_state(LV_STATE_CHECKED, peq::enabled());
    }
    apply_enabled(peq::enabled());
    refresh_main_rows();
    refresh_preamp();
    graph_refresh();

    autoeq_btn_refresh();
    if let Some(t) = AUTOEQ_TIMER.get() {
        t.resume();
    }
}

/// After a preset is loaded: the band rows, the preamp, the graph and, if a
/// band screen is open, that screen too.
fn reload_after_preset() {
    refresh_main_rows();
    refresh_preamp();
    graph_refresh();
    band_page_refresh();
}

fn refresh_theme() {
    graph_paint_theme();
    let kind = EDITING.get().and_then(peq::band).map(|b| b.kind);
    for (t, p) in TYPE_PILLS.get().into_iter().enumerate() {
        paint_pill(p, Some(t as i32) == kind);
    }
}

pub fn init(cfg: &GuiConfig) {
    let scr = Obj::screen();
    MAIN_SCREEN.set(Some(scr));
    let container = settingsrow::page(scr, cfg, "peq");

    // Reset, AutoEq search and the preset gear share the title's corner slots.
    settingsrow::title_corner_slots(settingsrow::page_title(scr), cfg, 3);
    RESET_BTN.set(Some(corner_button(scr, cfg, 0, &ICON_RESET, reset_all)));
    corner_button(scr, cfg, 1, &ICON_MUSIC_SETTINGS, open_settings);
    AUTOEQ_BTN.set(Some(corner_button(scr, cfg, 2, &ICON_AUDIO_WAVEFORM, open_autoeq)));
    // Wi-Fi can come and go while the page is open.
    let timer = Timer::new(1000, |t| {
        if MAIN_SCREEN.get() != Some(lv::screen_active()) {
            t.pause();
            return;
        }
        autoeq_btn_refresh();
    });
    timer.pause();
    AUTOEQ_TIMER.set(Some(timer));

    peqsettings::set_reload_cb(reload_after_preset);
    peqautoeq::set_reload_cb(reload_after_preset);

    let (_, enable) = settingsrow::toggle(container, "on", |e| {
        let on = e.target().checked();
        peq::set_enabled(on);
        apply_enabled(on);
        refresh_preamp();
        graph_refresh();
    });
    enable.set_state(LV_STATE_CHECKED, peq::enabled());
    ENABLE_SWITCH.set(Some(enable));

    build_graph(container);

    let (_, pv, ps) = settingsrow::slider(container, "peq_preamp", PREAMP_STEPS, |_| {
        if let Some((_, s)) = PREAMP.get() {
            peq::set_preamp(preamp_from_index(s.get_slider_value()));
        }
        refresh_preamp();
        graph_refresh();
    });
    PREAMP.set(Some((pv, ps)));
    // A dead slider looks dead, the same half opacity the graphic equaliser and
    // MSEB use for theirs.
    ps.style_opa(OPA_40, LV_STATE_DISABLED);

    // The automatic anti-clipping cut, placed under the preamp because it is
    // the same quantity: one chosen by the listener, one by the engine, and
    // they add up.
    let headroom = Obj::label(container);
    headroom.long_mode(LV_LABEL_LONG_MODE_WRAP);
    headroom.width(lv::pct(100));
    headroom.add_style(&STYLE_TEXT_DIM, 0);
    headroom.style_text_font(font::ui18(), 0);
    headroom.text("");
    headroom.hidden(true);
    HEADROOM_LABEL.set(Some(headroom));

    let mut rows = [None; PEQ_BANDS];
    for (i, slot) in rows.iter_mut().enumerate() {
        let (row, value) = settingsrow::add(container, "peq_band", true, move |_| {
            EDITING.set(Some(i));
            band_page_refresh();
            if let Some(s) = BAND_SCREEN.get() {
                switcher::switch_screen(s);
            }
        });
        *slot = value.map(|v| (row, v));
    }
    BAND_ROWS.set(rows);

    build_band_page(cfg);

    apply_enabled(peq::enabled());
    refresh_preamp();
    refresh_main_rows();
    graph_refresh();

    scr.on(LV_EVENT_SCREEN_LOADED, |_| screen_loaded());
    // The same reading when the control centre switches the equaliser with the
    // page open under it.
    scr.on(LV_EVENT_REFRESH, |_| screen_loaded());
    switcher::attach_back_gesture(Some(scr));
    theme::register_refresh(refresh_theme);
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn formatting() {
        assert_eq!(freq_text(105), "105 Hz");
        assert_eq!(freq_text(12000), "12,0 kHz");
        assert_eq!(gain_text(45), "+4,5 dB");
        assert_eq!(gain_text(-120), "-12,0 dB");
        assert_eq!(gain_text(0), "0,0 dB");
        assert_eq!(q_text(71), "0,71");
    }

    #[test]
    fn slider_scales_round_trip() {
        assert_eq!(freq_from_index(0), PEQ_FREQ_MIN);
        assert_eq!(freq_from_index(FREQ_STEPS - 1), PEQ_FREQ_MAX);
        for i in 0..FREQ_STEPS {
            assert_eq!(index_from_freq(freq_from_index(i)), i);
        }
        for i in 0..Q_STEPS {
            assert_eq!(index_from_q(q_from_index(i)), i);
        }
        assert_eq!(gain_from_index(index_from_gain(45)), 45);
        assert_eq!(preamp_from_index(PREAMP_STEPS - 1), 60);
    }

    #[test]
    fn parse_scaled() {
        assert_eq!(entry_parse_scaled("12,5", 1), 125);
        assert_eq!(entry_parse_scaled("-3", 1), -30);
        assert_eq!(entry_parse_scaled("1,234", 2), 123);
        assert_eq!(entry_parse_scaled("1,235", 2), 124);
        assert_eq!(entry_parse_scaled("0,7", 2), 70);
    }

    #[test]
    fn keypad() {
        let mut e = Entry { text: "4,5".into(), fresh: true };
        entry_apply_key(&mut e, EntryKind::Gain, '-');
        assert_eq!(e, Entry { text: "-4,5".into(), fresh: true });
        entry_apply_key(&mut e, EntryKind::Gain, '3');
        assert_eq!(e, Entry { text: "-3".into(), fresh: false });
        let mut e = Entry { text: "1,00".into(), fresh: true };
        entry_apply_key(&mut e, EntryKind::Q, ',');
        assert_eq!(e.text, "0,");
        let mut e = Entry::default();
        entry_apply_key(&mut e, EntryKind::Gain, '0');
        entry_apply_key(&mut e, EntryKind::Gain, '7');
        assert_eq!(e.text, "7");
        entry_delete(&mut e);
        assert_eq!(e.text, "");
    }

    #[test]
    fn page_builds_and_loads() {
        use crate::testutil::{with_lvgl, H, W};
        with_lvgl(|| {
            let cfg = GuiConfig { screen_width: W, screen_height: H, padding: 12, top_bar_height: 48, sd_root_path: "/tmp".into() };
            peqsettings::init(&cfg);
            peqautoeq::init(&cfg);
            init(&cfg);
            let s = screen().unwrap();
            s.send_event(LV_EVENT_SCREEN_LOADED, std::ptr::null_mut());
            EDITING.set(Some(2));
            band_page_refresh();
            entry_open(EntryKind::Gain);
            press_key('5');
            entry_hide();
            refresh_theme();
        });
    }
}
