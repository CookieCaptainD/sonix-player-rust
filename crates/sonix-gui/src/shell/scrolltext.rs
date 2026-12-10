//! A label that scrolls its text sideways when it does not fit, after
//! standing still long enough to be read, pausing again after every pass
//! (scrolltext.c). Constant speed rather than constant time, and faded at the
//! edges instead of cut mid-letter. Every text goes through `set`.
//!
//! The pause: a label's scroll animation copies `act_time`/`repeat_delay`
//! from the "animation template" style property, and a negative act_time is
//! how lv_anim expresses a delay.

use super::animpark;
use crate::fonts;
use crate::lv::{self, sys::*, Image, Obj, Timer, Ui, UiRef};
use sonix_system::core::config;
use std::cell::UnsafeCell;
use std::ffi::c_void;

/// A reading pace at any length: an ICY on-air title is several times a track
/// title, and under a fixed duration it would fly past unreadable.
pub const SPEED_SLOW: i64 = 35;
pub const SPEED_NORMAL: i64 = 55;
pub const SPEED_FAST: i64 = 80;
const SPEED_DEFAULT: i64 = SPEED_NORMAL;
const SPEED_MIN: i64 = 20;
const SPEED_MAX: i64 = 120;
/// The floor stops a barely-overflowing title from twitching; the ceiling only
/// bounds the pathological case.
const MIN_MS: u32 = 4000;
const MAX_MS: u32 = 60000;
const DELAY_MS: u32 = 2500;
/// LVGL scrolls the text plus this many spaces (LV_LABEL_WAIT_CHAR_COUNT, not
/// a public header): the measured distance is exactly the animated one.
const WAIT_CHARS: i32 = 3;

/// Whether list rows scroll long names. Now Playing and other always-on
/// labels ignore this setting.
pub fn auto_enabled() -> bool {
    config::main().get_bool("ui", "scroll_names", false)
}

/// The current speed in pixels per second, clamped to 20..120.
pub fn speed_px_s() -> i64 {
    config::main().get_int("ui", "scroll_speed", SPEED_DEFAULT).clamp(SPEED_MIN, SPEED_MAX)
}

/// The template every scrolling label points at; the style keeps the pointer.
struct Template(UnsafeCell<lv_anim_t>);
unsafe impl Sync for Template {}
static TEMPLATE: Template = Template(UnsafeCell::new(unsafe { std::mem::zeroed() }));
static TEMPLATE_READY: Ui<bool> = Ui::new(false);

fn template() -> *mut lv_anim_t {
    let a = TEMPLATE.0.get();
    if !TEMPLATE_READY.get() {
        unsafe {
            lv_anim_init(a);
            // The pause before the first pass, and the same between passes,
            // so the beginning of the title can always be read.
            lv_anim_set_delay(a, DELAY_MS);
            lv_anim_set_repeat_delay(a, DELAY_MS);
            // Copied by the label too; without it it scrolls once and stops.
            lv_anim_set_repeat_count(a, LV_ANIM_REPEAT_INFINITE);
        }
        TEMPLATE_READY.set(true);
    }
    a
}

/// The text's width on one line in the label's own font.
fn text_width(label: Obj, text: &str) -> i32 {
    let font = label.get_text_font(LV_PART_MAIN);
    if font.0.is_null() || text.is_empty() {
        return 0;
    }
    let mut size = lv_point_t::default();
    unsafe {
        let ls = lv_obj_get_style_text_letter_space(label.raw(), LV_PART_MAIN);
        let lsp = label.get_text_line_space(LV_PART_MAIN);
        lv::with_cstr(text, |s| lv_text_get_size(&mut size, s, font.0, ls, lsp, LV_COORD_MAX as i32, LV_TEXT_FLAG_EXPAND));
    }
    size.x
}

// ---------------------------------------------------------------------------
// The fade at the ends: an A8 bitmap mask over the label's own layer, so what
// fades is the text over whatever is behind it (the player's blurred artwork
// as much as a flat card). Two masks per size: the right end always fades;
// the left one only while the text travels -- standing still, the first
// letter is at that edge and has to be read. Which is up follows the label's
// scroll animation, polled (no callback at the ends of a repetition, and a
// style must not be written from inside a draw). Masks are never freed: a
// style holds the pointer.
// ---------------------------------------------------------------------------

const FADE_EDGE_PX: i32 = 24;
const FADE_CACHE_MAX: usize = 8;
const FADE_POLL_MS: u32 = 80;

/// One size: `both` while the text moves, `tail` while it stands.
#[derive(Clone, Copy)]
struct Masks {
    w: i32,
    h: i32,
    both: &'static Image,
    tail: &'static Image,
}

static FADE_CACHE: UiRef<Vec<Masks>> = UiRef::new(Vec::new());

fn mask(row: &[u8], h: i32) -> &'static Image {
    let w = row.len();
    let data: &'static [u8] = Box::leak(row.repeat(h as usize).into_boxed_slice());
    let hdr = Image::header(LV_COLOR_FORMAT_A8, w as u32, h as u32, w as u32);
    Box::leak(Box::new(Image::new(hdr, data.as_ptr(), (w * h as usize) as u32)))
}

fn fade_masks(w: i32, h: i32) -> Option<Masks> {
    // Narrower than three ramps the whole label would be a fade.
    if w < 3 * FADE_EDGE_PX || h <= 0 || w > u16::MAX as i32 || h > u16::MAX as i32 {
        return None;
    }
    if let Some(m) = FADE_CACHE.with(|c| c.iter().find(|m| m.w == w && m.h == h).copied()) {
        return Some(m);
    }
    if FADE_CACHE.with(|c| c.len()) >= FADE_CACHE_MAX {
        return None;
    }
    // The right ramp, which both share; then the left one on top for `both`.
    let mut row: Vec<u8> =
        (0..w).map(|x| if x >= w - FADE_EDGE_PX { ((w - 1 - x) * 255 / FADE_EDGE_PX) as u8 } else { 255 }).collect();
    let tail = mask(&row, h);
    for (x, v) in row.iter_mut().enumerate().take(FADE_EDGE_PX as usize) {
        *v = (x as i32 * 255 / FADE_EDGE_PX) as u8;
    }
    let m = Masks { w, h, both: mask(&row, h), tail };
    FADE_CACHE.with(|c| c.push(m));
    Some(m)
}

/// The labels a mask has been worked out for.
#[derive(Clone)]
struct Entry {
    label: Obj,
    masks: Option<Masks>, // None while the text fits
    /// Where the scroll stood when parked, as the animation's own clock;
    /// `resume` while it is still to be put back.
    resume_time: i32,
    resume: bool,
    /// A list row label obeys the scroll_names switch.
    list: bool,
    /// Full text last set through `set()`. LVGL rewrites the label buffer in
    /// DOT mode, so it cannot be used to measure the pass or the fade.
    source: String,
}

static LABELS: UiRef<Vec<Entry>> = UiRef::new(Vec::new());
static FADE_TIMER: Ui<Option<Timer>> = Ui::new(None);

fn entry(label: Obj) -> Option<Entry> {
    LABELS.with(|v| {
        if let Some(e) = v.iter().find(|e| e.label == label) {
            return Some(e.clone());
        }
        let e = Entry { label, masks: None, resume_time: 0, resume: false, list: false, source: String::new() };
        v.push(e.clone());
        Some(e)
    })
}

fn store(e: Entry) {
    LABELS.with(|v| {
        if let Some(x) = v.iter_mut().find(|x| x.label == e.label) {
            *x = e;
        }
    });
}

fn anim_of(label: Obj) -> *mut lv_anim_t {
    unsafe { lv_anim_get(label.raw().cast(), None) }
}

/// The text is travelling: a delay reads as a negative act_time, and no
/// animation means the text fits or was just replaced.
fn text_is_moving(label: Obj) -> bool {
    let a = anim_of(label);
    !a.is_null() && unsafe { (*a).act_time } > 0
}

fn list_enabled(e: &Entry) -> bool {
    !e.list || auto_enabled()
}

fn label_source(e: &Entry) -> String {
    if e.source.is_empty() { e.label.get_text() } else { e.source.clone() }
}

/// The right mask of the pair on the label, or none. Compared first: writing
/// it unchanged would invalidate the label twelve times a second.
fn fade_pick(e: &Entry) {
    let want: *const c_void = match e.masks {
        Some(m) => (if text_is_moving(e.label) { m.both } else { m.tail }).raw().cast(),
        None => std::ptr::null(),
    };
    unsafe {
        if lv_obj_get_style_bitmap_mask_src(e.label.raw(), LV_PART_MAIN) != want {
            lv_obj_set_style_bitmap_mask_src(e.label.raw(), want, 0);
        }
    }
}

/// A parked label keeps the mask it was parked with.
fn fade_poll(t: Timer) {
    let all = LABELS.with(|v| v.clone());
    let mut any = false;
    for e in all.iter().filter(|e| e.masks.is_some() && !animpark::is_parked(e.label)) {
        any = true;
        fade_pick(e);
    }
    if !any {
        t.pause();
    }
}

/// Whether the label overflows, and which pair its size wants.
fn fade_update(label: Obj) {
    let Some(mut e) = entry(label) else { return };
    let (w, h) = (label.get_width(), label.get_height());
    e.masks = None;
    if list_enabled(&e) {
        let src = label_source(&e);
        if w > 0 && text_width(label, &src) > label.content_width() {
            e.masks = fade_masks(w, h);
        }
    }
    store(e.clone());
    fade_pick(&e);
    // One timer for every scrolling label, made when the first overflowing
    // one turns up and paused by the poll once none is left.
    if e.masks.is_some() && !animpark::is_parked(label) {
        match FADE_TIMER.get() {
            None => FADE_TIMER.set(Some(Timer::new(FADE_POLL_MS, fade_poll))),
            Some(t) => t.resume(),
        }
    }
}

/// What LVGL is about to animate, as a duration at the configured speed.
/// LVGL's own speed encoding caps a pass at 10230 ms, too short for a long
/// radio title.
fn apply_duration(label: Obj, text: &str) {
    let font = label.get_text_font(LV_PART_MAIN);
    if font.0.is_null() || text.is_empty() {
        return;
    }
    let space = unsafe { lv_font_get_glyph_width(font.0, ' ' as u32, ' ' as u32) } as i32;
    let distance = text_width(label, text) + space * WAIT_CHARS;
    if distance <= 0 {
        return;
    }
    let ms = ((distance as i64 * 1000) / speed_px_s()).clamp(MIN_MS as i64, MAX_MS as i64) as u32;
    label.style_anim_duration(ms, 0);
}

/// A change of text size: every pass measured again, the fades follow.
fn fonts_changed() {
    for e in LABELS.with(|v| v.clone()) {
        let src = label_source(&e);
        apply_duration(e.label, &src);
        fade_update(e.label);
    }
}

/// Out of sight the label stops scrolling, keeping the point it reached;
/// given back before it is drawn, it carries on from there.
fn scroll_park(label: Obj) {
    let a = anim_of(label);
    if let (Some(mut e), false) = (entry(label), a.is_null()) {
        e.resume = true;
        e.resume_time = unsafe { (*a).act_time };
        store(e);
    }
    label.long_mode(LV_LABEL_LONG_MODE_CLIP);
    fade_update(label);
}

/// Puts the scroll back where it was parked, right after LVGL rebuilt the
/// animation at the layout pass before the frame.
unsafe extern "C" fn resume_cb(ev: *mut lv_event_t) {
    let label_p = lv_event_get_user_data(ev) as *mut lv_obj_t;
    let Some(label) = Obj::from_raw(label_p) else { return };
    lv_display_remove_event_cb_with_user_data(lv_obj_get_display(label_p), Some(resume_cb), label_p.cast());
    let Some(mut e) = entry(label) else { return };
    if !e.resume || animpark::is_parked(label) {
        return;
    }
    e.resume = false;
    let resume_time = e.resume_time;
    store(e.clone());
    let a = anim_of(label);
    if a.is_null() || (*a).exec_cb.is_none() || (*a).path_cb.is_none() || (*a).duration == 0 {
        return;
    }
    // The pass may have got shorter (a smaller font): no further than its end.
    (*a).act_time = resume_time.min((*a).duration as i32);
    if (*a).act_time > 0 {
        (*a).current_value = ((*a).path_cb.unwrap())(a);
        ((*a).exec_cb.unwrap())((*a).var, (*a).current_value);
    }
    fade_pick(&e);
}

fn scroll_unpark(label: Obj) {
    let mode = if entry(label).is_some_and(|e| list_enabled(&e)) {
        LV_LABEL_LONG_MODE_SCROLL_CIRCULAR
    } else {
        LV_LABEL_LONG_MODE_DOTS
    };
    label.long_mode(mode);
    if entry(label).is_some_and(|e| e.resume) {
        // After the label's own handler, which set_long_mode just queued for
        // the same event: the animation exists by then.
        unsafe {
            lv_display_add_event_cb(
                lv_obj_get_display(label.raw()),
                Some(resume_cb),
                LV_EVENT_UPDATE_LAYOUT_COMPLETED,
                label.raw().cast(),
            );
        }
    }
    fade_update(label);
}

static REGISTERED: Ui<bool> = Ui::new(false);

pub fn apply(label: Option<Obj>) {
    let Some(label) = label else { return };
    let t = template();
    if !REGISTERED.replace(true) {
        fonts::register_change(fonts_changed);
    }
    let mut e = entry(label).unwrap();
    if e.source.is_empty() {
        e.source = label.get_text();
        store(e.clone());
    }
    label.long_mode(LV_LABEL_LONG_MODE_SCROLL_CIRCULAR);
    unsafe { lv_obj_set_style_anim(label.raw(), t, LV_PART_MAIN) };
    let src = label_source(&e);
    apply_duration(label, &src);
    // The width is not known yet, and changes with the box around it.
    label.on(LV_EVENT_SIZE_CHANGED, |e| fade_update(e.target()));
    // A label that goes away leaves the list: the next one could land on the
    // same address and inherit its state.
    label.on(LV_EVENT_DELETE, |e| {
        let l = e.target();
        unsafe {
            lv_display_remove_event_cb_with_user_data(lv_obj_get_display(l.raw()), Some(resume_cb), l.raw().cast());
        }
        LABELS.with(|v| v.retain(|x| x.label != l));
    });
    fade_update(label);
    animpark::watch(label, scroll_park, scroll_unpark);
}

fn apply_mode(label: Obj) {
    if animpark::is_parked(label) {
        return;
    }
    let mode = if entry(label).is_some_and(|e| list_enabled(&e)) {
        LV_LABEL_LONG_MODE_SCROLL_CIRCULAR
    } else {
        LV_LABEL_LONG_MODE_DOTS
    };
    label.long_mode(mode);
    fade_update(label);
}

/// Applies the marquee to a list row's label. The row obeys the scroll_names
/// switch, unlike the always-on surfaces.
pub fn apply_list(label: Option<Obj>) {
    let Some(label) = label else { return };
    apply(Some(label));
    if let Some(mut e) = entry(label) {
        e.list = true;
        store(e);
    }
    apply_mode(label);
}

/// Called after either setting changes. Re-modes list rows and re-measures
/// durations for every scrolling label.
pub fn settings_changed() {
    let all = LABELS.with(|v| v.clone());
    for e in &all {
        if e.list {
            apply_mode(e.label);
        }
        let src = label_source(e);
        apply_duration(e.label, &src);
    }
}

/// `text` on one line: control characters become one space, trailing spaces
/// go. A break would make the label two lines tall.
fn one_line(text: &str) -> std::borrow::Cow<'_, str> {
    if !text.bytes().any(|c| c < 0x20 || c == 0x7F) {
        return text.into();
    }
    let mut out = String::with_capacity(text.len());
    let mut space = false;
    for c in text.chars() {
        if (c as u32) < 0x20 || c as u32 == 0x7F {
            if !space && !out.is_empty() {
                out.push(' ');
            }
            space = true;
            continue;
        }
        out.push(c);
        space = c == ' ';
    }
    out.truncate(out.trim_end_matches(' ').len());
    out.into()
}

/// Whether the label shows `text` already. A label keeps Arabic in its joined
/// forms, so a line with Arabic is joined before comparing; otherwise the same
/// Arabic title would restart its scroll every time it came in.
fn label_shows(label: Obj, text: &str) -> bool {
    let current = label.get_text();
    if current == text {
        return true;
    }
    // U+0600..U+06FF: UTF-8 lead bytes 0xD8..0xDB.
    if !text.bytes().any(|b| (0xD8..=0xDB).contains(&b)) {
        return false;
    }
    lv::with_cstr(text, |p| unsafe {
        let mut joined = vec![0u8; lv_text_ap_strlen(p) + 1];
        lv_text_ap_proc(p, joined.as_mut_ptr().cast());
        lv::from_cstr(joined.as_ptr().cast()) == current
    })
}

/// Sets the text only on a real change: LVGL rebuilds the scroll animation,
/// delay included, on every set, and a card repainted on a timer would push
/// the start of the scroll back for ever.
pub fn set(label: Option<Obj>, text: &str) {
    let Some(label) = label else { return };
    let line = one_line(text);
    if label_shows(label, &line) {
        return; // same words: leave the animation where it is
    }
    // A new text scrolls from its start.
    if let Some(mut e) = entry(label) {
        e.resume = false;
        e.source.clear();
        e.source.push_str(&line);
        store(e);
    }
    // The duration first: changing it rebuilds the animation, so the text
    // change is the last word.
    apply_duration(label, &line);
    label.text(&line);
    fade_update(label);
}

#[cfg(test)]
mod tests {
    use super::one_line;

    #[test]
    fn one_line_folds_control_characters() {
        assert_eq!(one_line("plain"), "plain");
        assert_eq!(one_line("a\r\nb\tc\n"), "a b c");
        assert_eq!(one_line("\nlead"), "lead");
    }
}
