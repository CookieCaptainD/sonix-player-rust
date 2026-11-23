//! The A-Z strip for a list that is not one of the library's (azindex.c):
//! letters down the right edge while the list moves, a jump on a tap, the
//! alphabet walked under a sliding finger, the letter drawn large in the
//! middle. The same buckets as the track lists: '#', A to Z, past Z.

use super::gui::GuiConfig;
use super::settingsrow;
use super::switcher;
use super::theme::{self, STYLE_TEXT_DIM};
use crate::lv::{self, font, sys::*, Event, Obj, Timer, Ui, UiRef, OPA_60, OPA_90};
use crate::nowplaying::player;
use crate::standby;
use sonix_system::library::library::INDEX_BUCKETS as BUCKETS;

/// Lists shorter than this get no strip.
pub const MIN_ROWS: usize = 30;
const BAR_WIDTH: i32 = 28;
/// No scrolling and no touch for this long: it goes.
const HIDE_MS: u32 = 2500;
/// The big letter outstays the finger by a moment.
const HINT_MS: u32 = 450;
/// Up or down movement that claims the press for the strip.
const ENGAGE_PX: i32 = 6;
const MAX_STRIPS: usize = 4;

const TEXT: [&str; BUCKETS] = [
    "#", "A", "B", "C", "D", "E", "F", "G", "H", "I", "J", "K", "L", "M", "N", "O", "P", "Q", "R", "S", "T", "U",
    "V", "W", "X", "Y", "Z", "\u{2026}",
];

struct Strip {
    list: Obj,
    row_pitch: i32,
    jumped: Option<fn()>,
    bar: Obj,
    letters: Vec<Obj>,
    hint: Obj,
    hint_label: Obj,
    /// The strip top to bottom (turned round on a Z-A list) and each slot's row.
    row: [i32; BUCKETS],
    enabled: bool,
    descending: bool,
    wanted_at: u32,
    hint_at: u32,
    /// Where a press started, and whether it has turned out to be the strip's.
    press: lv_point_t,
    engaged: bool,
}

/// A strip built by create().
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub struct AzIndex(usize);

static STRIPS: UiRef<Vec<Strip>> = UiRef::new(Vec::new());
/// Runs only while a strip or a letter is up.
static TIMER: Ui<Option<Timer>> = Ui::new(None);

fn with<R>(ix: AzIndex, f: impl FnOnce(&mut Strip) -> R) -> R {
    STRIPS.with(|v| f(&mut v[ix.0]))
}

fn tick() -> u32 {
    unsafe { lv_tick_get() }
}

fn timer_start() {
    if let Some(t) = TIMER.get() {
        t.resume();
    }
}

fn show_bar(bar: Obj, shown: bool) {
    bar.hidden(!shown);
    if shown {
        bar.move_foreground();
        timer_start();
    }
}

/// The list moved: the strip shows, and goes a moment after it stops.
pub fn flash(ix: Option<AzIndex>) {
    let Some(ix) = ix else { return };
    let bar = with(ix, |s| {
        if !s.enabled {
            return None;
        }
        s.wanted_at = tick();
        Some(s.bar)
    });
    if let Some(b) = bar.filter(|b| b.is_hidden()) {
        show_bar(b, true);
    }
}

fn hint_show(ix: AzIndex, slot: usize) {
    let (hint, label, descending) = with(ix, |s| {
        s.hint_at = tick();
        (s.hint, s.hint_label, s.descending)
    });
    label.text(TEXT[if descending { BUCKETS - 1 - slot } else { slot }]);
    hint.hidden(false);
    hint.move_foreground();
    timer_start();
}

/// Where each bucket's rows start (-1 for none), '#' to past Z.
/// `descending` turns the strip round for a Z-A list.
pub fn set_rows(ix: Option<AzIndex>, first: Option<&[i32; BUCKETS]>, count: usize, descending: bool) {
    let Some(ix) = ix else { return };
    let (bar, hint, letters) = with(ix, |s| {
        s.enabled = first.is_some() && count >= MIN_ROWS;
        s.descending = descending;
        (s.bar, s.hint, s.letters.clone())
    });
    show_bar(bar, false);
    hint.hidden(true);
    let Some(first) = first.filter(|_| count >= MIN_ROWS) else { return };
    let mut row = [0i32; BUCKETS];
    for slot in 0..BUCKETS {
        let bucket = if descending { BUCKETS - 1 - slot } else { slot };
        row[slot] = first[bucket];
        letters[slot].text(TEXT[bucket]);
    }
    // A letter nothing starts with lands on the next letter that does; past
    // the last one in use, the previous.
    let mut next = -1;
    for r in row.iter_mut().rev() {
        if *r >= 0 {
            next = *r;
        } else {
            *r = next;
        }
    }
    let mut prev = -1;
    for r in row.iter_mut() {
        if *r >= 0 {
            prev = *r;
        } else {
            *r = prev;
        }
    }
    with(ix, |s| s.row = row);
}

fn go(ix: AzIndex, slot: usize) {
    let slot = slot.min(BUCKETS - 1);
    hint_show(ix, slot); // the letter shows even where there are no rows
    let (row, list, pitch, jumped) = with(ix, |s| (s.row[slot], s.list, s.row_pitch, s.jumped));
    if row < 0 {
        return;
    }
    list.scroll_to_y(row * pitch, false);
    if let Some(j) = jumped {
        j();
    }
}

/// The slot under the finger, asked of the letters themselves: they are laid
/// out with gaps around them and do not quite fill the box.
fn go_at(ix: AzIndex, p: lv_point_t) {
    let letters = with(ix, |s| s.letters.clone());
    let slot = letters.iter().position(|l| p.y <= l.coords().y2).unwrap_or(BUCKETS - 1);
    go(ix, slot);
}

/// The strip carries the page's gestures too: sideways belongs to the page,
/// up and down or a still tap to the strip.
fn bar_event(ix: AzIndex, e: Event) {
    let code = e.code();
    if switcher::back_drag_active() || player::sheet_drag_active() {
        with(ix, |s| s.engaged = false);
        return;
    }
    let indev = unsafe { lv_indev_active() };
    let point = || {
        let mut p = lv_point_t::default();
        unsafe { lv_indev_get_point(indev, &mut p) };
        p
    };
    if code == LV_EVENT_RELEASED || code == LV_EVENT_PRESS_LOST {
        let engaged = with(ix, |s| s.engaged);
        if code == LV_EVENT_RELEASED && !engaged && !indev.is_null() {
            go_at(ix, point()); // a tap on a letter, acted on at the lift
        }
        with(ix, |s| {
            s.hint_at = tick(); // from here the big letter fades
            s.engaged = false;
        });
        return;
    }
    if indev.is_null() {
        return;
    }
    let p = point();
    flash(Some(ix)); // up for as long as a finger is on it
    if code == LV_EVENT_PRESSED {
        with(ix, |s| {
            s.press = p;
            s.engaged = false;
        });
        return;
    }
    if code != LV_EVENT_PRESSING {
        return;
    }
    let go_on = with(ix, |s| {
        if !s.engaged {
            let (dx, dy) = ((p.x - s.press.x).abs(), (p.y - s.press.y).abs());
            if dx > dy || dy < ENGAGE_PX {
                return false;
            }
            s.engaged = true;
        }
        true
    });
    if go_on {
        go_at(ix, p);
    }
}

/// Takes strip and letter away once nothing asked for them, and stops itself.
fn timer_cb(t: Timer) {
    let parts: Vec<(Obj, Obj, u32, u32)> =
        STRIPS.with(|v| v.iter().map(|s| (s.bar, s.hint, s.wanted_at, s.hint_at)).collect());
    let mut showing = false;
    for (bar, hint, wanted, hint_at) in parts {
        if !bar.is_hidden() && unsafe { lv_tick_elaps(wanted) } > HIDE_MS {
            show_bar(bar, false);
        }
        if !hint.is_hidden() && unsafe { lv_tick_elaps(hint_at) } > HINT_MS {
            hint.hidden(true);
        }
        showing |= !bar.is_hidden() || !hint.is_hidden();
    }
    if !showing {
        t.pause();
    }
}

/// The two hand-set colours.
fn theme_refresh() {
    let t = theme::theme();
    for (bar, hint) in STRIPS.with(|v| v.iter().map(|s| (s.bar, s.hint)).collect::<Vec<_>>()) {
        bar.style_bg_color(t.surface, 0);
        hint.style_bg_color(t.accent, 0);
    }
}

/// The strip and the big letter on `screen`, both hidden. `jumped` after
/// every jump, for a windowed list that binds its rows again.
pub fn create(screen: Obj, cfg: &GuiConfig, list: Obj, row_pitch: i32, jumped: Option<fn()>) -> Option<AzIndex> {
    let n = STRIPS.with(|v| v.len());
    if n >= MAX_STRIPS {
        return None;
    }
    let ix = AzIndex(n);
    let top = settingsrow::content_top(cfg);
    let bar = Obj::new_obj(screen);
    bar.remove_style_all();
    bar.size(BAR_WIDTH, cfg.screen_height - top - 8);
    bar.align(LV_ALIGN_TOP_RIGHT, -2, top + 4);
    bar.style_bg_color(theme::theme().surface, 0);
    bar.style_bg_opa(OPA_60, 0);
    bar.style_radius(BAR_WIDTH / 2, 0);
    bar.scrollable(false);
    bar.hidden(true);
    bar.flex_flow(LV_FLEX_FLOW_COLUMN);
    bar.flex_align(LV_FLEX_ALIGN_SPACE_AROUND, LV_FLEX_ALIGN_CENTER, LV_FLEX_ALIGN_CENTER);
    // It takes its own presses (no scrolling the list underneath) but stays
    // part of the page: bar_event tells the gestures apart.
    bar.clickable(true);
    for code in [LV_EVENT_PRESSED, LV_EVENT_PRESSING, LV_EVENT_RELEASED, LV_EVENT_PRESS_LOST] {
        bar.on(code, move |e| bar_event(ix, e));
    }
    switcher::attach_back_gesture(Some(bar));
    player::sheet_attach_drag(bar, true);
    let letters: Vec<Obj> = TEXT
        .iter()
        .map(|t| {
            let l = Obj::label(bar);
            l.text(t);
            l.add_style(&STYLE_TEXT_DIM, 0);
            l.style_text_font(font::ui14(), 0);
            l.clickable(false);
            l
        })
        .collect();
    // The letter under the finger, where the hand is not, in the accent.
    let hint = Obj::new_obj(screen);
    hint.remove_style_all();
    hint.size(132, 124);
    hint.align(LV_ALIGN_CENTER, 0, 0);
    hint.style_bg_color(theme::theme().accent, 0);
    hint.style_bg_opa(OPA_90, 0);
    hint.style_radius(26, 0);
    hint.scrollable(false);
    hint.clickable(false);
    hint.hidden(true);
    let hint_label = Obj::label(hint);
    hint_label.text("");
    hint_label.style_text_font(font::ui64_bold(), 0);
    hint_label.style_text_color(lv::WHITE, 0);
    hint_label.center();
    STRIPS.with(|v| {
        v.push(Strip {
            list,
            row_pitch,
            jumped,
            bar,
            letters,
            hint,
            hint_label,
            row: [-1; BUCKETS],
            enabled: false,
            descending: false,
            wanted_at: 0,
            hint_at: 0,
            press: lv_point_t::default(),
            engaged: false,
        })
    });
    if TIMER.get().is_none() {
        let t = Timer::new(200, timer_cb);
        t.pause(); // nothing to take away until a strip shows
        standby::pause_in_standby(t);
        TIMER.set(Some(t));
        theme::register_refresh(theme_refresh);
    }
    Some(ix)
}
