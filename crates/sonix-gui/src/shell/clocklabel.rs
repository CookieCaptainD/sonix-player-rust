//! The time as a label of its own, with AM or PM after it in smaller letters
//! at the top of the figures (clocklabel.c). An ordinary label with the
//! suffix a child in its right padding, so whatever is done to the label the
//! suffix follows.

use crate::lv::{self, sys::*, Font, Obj};
use sonix_system::device::clock;

/// Between the last figure and the suffix.
const SUFFIX_GAP_PX: i32 = 3;
/// A figure's height as a share of the font size, in hundredths: what the top
/// of the suffix is lined up with.
const FIGURE_HEIGHT_PCT: i32 = 71;

/// How far down the top of a figure sits in a label set in `font`.
fn figure_top(font: Font, px: i32) -> i32 {
    let f = unsafe { &*font.0 };
    (f.line_height - f.base_line) - px * FIGURE_HEIGHT_PCT / 100
}

/// `font` for the time and `suffix_font` for AM/PM, with their pixel sizes.
pub fn create(parent: Obj, font: Font, font_px: i32, suffix_font: Font, suffix_px: i32) -> Obj {
    let label = Obj::label(parent);
    label.style_text_font(font, 0);
    // The suffix lives in the right padding: nothing to scroll to.
    label.scrollable(false);
    let suffix = Obj::label(label);
    // Floating: out of the label's content size, which the padding makes room
    // for; counted, it would push the centred time off to the left.
    unsafe { lv_obj_set_floating(suffix.raw(), true) };
    suffix.style_text_font(suffix_font, 0);
    suffix.y(figure_top(font, font_px) - figure_top(suffix_font, suffix_px));
    suffix.hidden(true);
    label
}

fn text_width(text: &str, font: Font) -> i32 {
    let mut p = lv_point_t::default();
    lv::with_cstr(text, |s| unsafe {
        lv_text_get_size(&mut p, s, font.0, 0, 0, LV_COORD_MAX as i32, LV_TEXT_FLAG_NONE)
    });
    p.x
}

/// The time now in the format the settings say; "--:--" while the clock has
/// never been set.
pub fn refresh(label: Option<Obj>) {
    let Some(label) = label else { return };
    let (time, suffix_text) = if clock::is_set() {
        let now = unsafe { libc::time(std::ptr::null_mut()) };
        let mut tm: libc::tm = unsafe { std::mem::zeroed() };
        unsafe { libc::localtime_r(&now, &mut tm) };
        clock::format_hm_parts(tm.tm_hour, tm.tm_min)
    } else {
        ("--:--".to_string(), "")
    };
    label.text(&time);
    let Some(suffix) = label.child(0) else { return };
    if suffix_text.is_empty() {
        suffix.hidden(true);
        label.style_pad_right(0, 0);
        return;
    }
    suffix.text(suffix_text);
    let tw = text_width(&time, label.get_text_font(0));
    let sw = text_width(suffix_text, suffix.get_text_font(0));
    suffix.x(tw + SUFFIX_GAP_PX);
    label.style_pad_right(SUFFIX_GAP_PX + sw, 0);
    suffix.hidden(false);
}
