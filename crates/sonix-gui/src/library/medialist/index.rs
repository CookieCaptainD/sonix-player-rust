//! The A-Z strip: a column of letters down the right edge of the long
//! alphabetical lists, the way a phone's contacts do it. It appears while the
//! list is moving, a press anywhere on it jumps to that letter, and sliding a
//! finger down it walks the alphabet. The letter under the finger is drawn
//! large in the middle of the screen, because a finger on the strip covers
//! the strip.
//!
//! The C list has its own strip rather than shell/azindex's, because its rows
//! are not evenly pitched (the album head and disc headings) and its counts
//! come from the handle; this is that strip. The C's sentinel, which checked
//! the strip's pointers for being overwritten by the panel's buffers, has no
//! counterpart: here they cannot be.

use super::*;
use crate::lv::{font, Event};
use crate::shell::theme::STYLE_TEXT_DIM;
use sonix_system::library::library::{index_letter, index_slot};

/// '#' comes first because that is where the list itself starts: digits and
/// punctuation sort above A. The last slot is everything the collation files
/// below Z (Cyrillic, Greek, kana, Hangul, CJK): without it those rows sit
/// under the strip with no letter pointing at them.
const INDEX_TEXT: [&str; INDEX_BUCKETS] = [
    "#", "A", "B", "C", "D", "E", "F", "G", "H", "I", "J", "K", "L", "M", "N", "O", "P", "Q", "R", "S", "T", "U", "V", "W", "X", "Y",
    "Z", "\u{2026}",
];
const INDEX_BAR_WIDTH: i32 = 28;
const INDEX_HIDE_MS: u32 = 2500; // no scrolling and no touch for this long: it goes
const INDEX_HINT_MS: u32 = 450; // the big letter outstays the finger by a moment
const INDEX_MIN_ROWS: i32 = 30; // shorter lists are quicker to just scroll
const INDEX_ENGAGE_PX: i32 = 6; // upward or downward movement that claims the press

/// Takes the strip and the big letter away again. It runs only while one of
/// them is up: whatever shows them starts it.
static INDEX_TIMER: Ui<Option<Timer>> = Ui::new(None);
static LETTERS: UiRef<[Vec<Obj>; 3]> = UiRef::new([Vec::new(), Vec::new(), Vec::new()]);

fn letter(p: usize, slot: usize) -> Option<Obj> {
    LETTERS.with(|l| l[p].get(slot).copied())
}

fn timer_start() {
    if let Some(t) = INDEX_TIMER.get() {
        t.resume();
    }
}

fn show_bar(p: usize, shown: bool) {
    let Some(w) = pw(p) else { return };
    w.index_bar.hidden(!shown);
    if shown {
        w.index_bar.move_foreground();
        timer_start();
    }
}

/// The strip is wanted: it is scrolling, or a finger is on it. Called often,
/// so it only notes the moment; the timer takes it away again.
pub(super) fn index_flash(p: usize) {
    if !pc(p).index_enabled {
        return;
    }
    let now = unsafe { lv_tick_get() };
    pc_mut(p, |c| c.index_wanted_at = now);
    if pw(p).is_some_and(|w| w.index_bar.is_hidden()) {
        show_bar(p, true);
    }
}

fn hint_show(p: usize, slot: usize) {
    let Some(w) = pw(p) else { return };
    let bucket = if pc(p).index_desc { INDEX_BUCKETS - 1 - slot } else { slot };
    w.index_hint_label.text(INDEX_TEXT[bucket]);
    w.index_hint.hidden(false);
    w.index_hint.move_foreground();
    let now = unsafe { lv_tick_get() };
    pc_mut(p, |c| c.index_hint_at = now);
    timer_start();
}

/// Where each slot of the strip, read top to bottom, jumps to: from the
/// first row of each bucket (-1 where none starts), turned round on a Z-A
/// list. A letter nothing starts with lands on the first row of the next
/// letter that does, which is where those rows would be; the ones past the
/// last letter in use fall back to the previous.
pub(super) fn slot_rows(first: &[i32; INDEX_BUCKETS], descending: bool) -> [i32; INDEX_BUCKETS] {
    let mut rows = [-1; INDEX_BUCKETS];
    for (slot, r) in rows.iter_mut().enumerate() {
        *r = first[if descending { INDEX_BUCKETS - 1 - slot } else { slot }];
    }
    let mut next = -1;
    for r in rows.iter_mut().rev() {
        if *r >= 0 {
            next = *r;
        } else {
            *r = next;
        }
    }
    let mut previous = -1;
    for r in rows.iter_mut() {
        if *r >= 0 {
            previous = *r;
        } else {
            *r = previous;
        }
    }
    rows
}

/// Where each bucket's rows begin, from the counts the handle keeps: the first
/// row of a bucket is the sum of the ones before it. That holds only because
/// bucket order and collation order are the same thing. Descending, the list
/// is the same rows read from the other end, so a bucket starts that far from
/// the bottom.
pub(super) fn bucket_starts(counts: &[i32; INDEX_BUCKETS], total: i32, descending: bool) -> [i32; INDEX_BUCKETS] {
    let mut first = [-1; INDEX_BUCKETS];
    let mut seen = 0;
    for (bucket, n) in counts.iter().enumerate() {
        if *n > 0 {
            first[bucket] = if descending { total - seen - n } else { seen };
            seen += n;
        }
    }
    first
}

/// Rebuilds the letter -> row map from the model, and decides whether this
/// list gets a strip at all.
pub(super) fn index_rebuild(p: usize, enabled: bool, descending: bool) {
    let c = pc(p);
    let enabled = enabled && c.count >= INDEX_MIN_ROWS;
    pc_mut(p, |c| {
        c.index_enabled = enabled;
        c.index_desc = descending;
    });
    let Some(w) = pw(p) else { return };
    show_bar(p, false);
    w.index_hint.hidden(true);
    if !enabled {
        return;
    }

    // A list of paths has no handle and no counts, so it walks its own names
    // -- those lists are a playlist long, not a library long.
    let first = if c.from_paths {
        pd(p, |d| {
            let mut first = [-1; INDEX_BUCKETS];
            for (i, e) in d.entries.iter().enumerate() {
                let bucket = index_slot(index_letter(&e.name));
                if first[bucket] < 0 {
                    first[bucket] = i as i32;
                }
            }
            Some(first)
        })
    } else {
        pd(p, |d| d.ix.as_ref().and_then(|ix| ix.buckets())).map(|counts| bucket_starts(&counts, c.count, descending))
    };
    let Some(first) = first else {
        // No trustworthy counts: better no strip than one that lands on the
        // wrong rows.
        pc_mut(p, |c| c.index_enabled = false);
        return;
    };

    // Top to bottom on screen, which is the alphabet turned round on a Z-A
    // list. The labels follow the same order, so the strip always reads the
    // way the list under it runs.
    let rows = slot_rows(&first, descending);
    pc_mut(p, |c| c.index_row = rows);
    for slot in 0..INDEX_BUCKETS {
        let bucket = if descending { INDEX_BUCKETS - 1 - slot } else { slot };
        if let Some(l) = letter(p, slot) {
            l.text(INDEX_TEXT[bucket]);
        }
    }
}

fn index_go(p: usize, slot: i32) {
    let slot = slot.clamp(0, INDEX_BUCKETS as i32 - 1) as usize;
    hint_show(p, slot); // the letter shows even where there are no rows
    let row = pc(p).index_row[slot];
    if row < 0 {
        return;
    }
    let Some(w) = pw(p) else { return };
    w.list.scroll_to_y(model::row_y(p, row), false);
    let y = w.list.scroll_y();
    pc_mut(p, |c| c.saved_scroll = y);
    rows::window_update(p);
}

/// The slot the finger is over. Asked of the letters themselves rather than
/// worked out from the strip's height: the labels are laid out with even gaps
/// around them, so they do not quite fill the box, and arithmetic on the box
/// answers a press near either end with the neighbouring letter.
fn index_go_at(p: usize, y: i32) {
    for slot in 0..INDEX_BUCKETS {
        if letter(p, slot).is_some_and(|l| y <= l.coords().y2) {
            index_go(p, slot as i32);
            return;
        }
    }
    index_go(p, INDEX_BUCKETS as i32 - 1); // past the last letter: the last letter
}

fn indev_point() -> Option<lv_point_t> {
    let indev = unsafe { lv_indev_active() };
    if indev.is_null() {
        return None;
    }
    let mut pt = lv_point_t::default();
    unsafe { lv_indev_get_point(indev, &mut pt) };
    Some(pt)
}

/// The strip carries the page's own gestures as well -- the swipe back and
/// the pull that brings the player in -- so a press on it does not commit to
/// the alphabet until it is clear that is what it is. Sideways belongs to the
/// page; up and down, or a tap that does not move at all, to the strip. Which
/// is why nothing jumps on the press itself: a swipe that begins over the
/// strip would have moved the list first and slid the page away over it.
fn index_bar_event(p: usize, e: Event) {
    let code = e.code();
    // The page took the gesture: the strip is out of it until the next press.
    if switcher::back_drag_active() || player::sheet_drag_active() {
        pc_mut(p, |c| c.index_engaged = false);
        return;
    }
    if code == LV_EVENT_RELEASED || code == LV_EVENT_PRESS_LOST {
        if code == LV_EVENT_RELEASED && !pc(p).index_engaged {
            // It never moved: a tap on a letter, acted on at the lift.
            if let Some(pt) = indev_point() {
                index_go_at(p, pt.y);
            }
        }
        let now = unsafe { lv_tick_get() };
        pc_mut(p, |c| {
            c.index_hint_at = now; // from here the big letter fades out
            c.index_engaged = false;
        });
        return;
    }
    let Some(pt) = indev_point() else { return };
    index_flash(p); // the strip stays up for as long as a finger is on it
    if code == LV_EVENT_PRESSED {
        pc_mut(p, |c| {
            c.index_press = (pt.x, pt.y);
            c.index_engaged = false;
        });
        return;
    }
    if code != LV_EVENT_PRESSING {
        return;
    }
    let c = pc(p);
    if !c.index_engaged {
        let dx = (pt.x - c.index_press.0).abs();
        let dy = (pt.y - c.index_press.1).abs();
        if dx > dy {
            return; // going sideways: this is the page's, not the strip's
        }
        if dy < INDEX_ENGAGE_PX {
            return; // not enough to tell yet
        }
        pc_mut(p, |c| c.index_engaged = true);
    }
    index_go_at(p, pt.y);
}

/// Takes the strip and the big letter away once nothing has asked for them
/// for a moment. True while the panel still shows either.
fn index_tick(p: usize) -> bool {
    let Some(w) = pw(p) else { return false };
    let c = pc(p);
    if !w.index_bar.is_hidden() && unsafe { lv_tick_elaps(c.index_wanted_at) } > INDEX_HIDE_MS {
        show_bar(p, false);
    }
    if !w.index_hint.is_hidden() && unsafe { lv_tick_elaps(c.index_hint_at) } > INDEX_HINT_MS {
        w.index_hint.hidden(true);
    }
    !w.index_bar.is_hidden() || !w.index_hint.is_hidden()
}

/// One timer for all three panels; only the one on screen can be showing
/// anything, but a panel left out would never hide its strip again.
fn index_timer_tick(t: Timer) {
    let mut showing = false;
    for p in PANELS {
        showing = index_tick(p) || showing;
    }
    if !showing {
        t.pause();
    }
}

/// The strip fades itself out on a timer -- registered for standby: with the
/// screen dark there is no strip to take away, and five wake-ups a second all
/// night is what standby exists to stop.
pub(super) fn timer_start_once() {
    if INDEX_TIMER.get().is_some() {
        return;
    }
    let t = Timer::new(200, |t| index_timer_tick(t));
    t.pause(); // nothing to take away until a strip is shown
    crate::standby::pause_in_standby(t);
    INDEX_TIMER.set(Some(t));
}

/// The strip's own tint is a hand-set colour, so it needs telling when the
/// palette moves; the letters and the big letter's label follow on their own.
pub(super) fn theme_refresh() {
    let t = theme::theme();
    for p in PANELS {
        if let Some(w) = pw(p) {
            w.index_bar.style_bg_color(t.surface, 0);
            w.index_hint.style_bg_color(t.accent, 0);
        }
        menus::reorder_icon_paint(p);
    }
}

/// The strip and the big letter, built once with the panel and hidden.
pub(super) fn index_build(p: usize, screen: Obj, cfg: &GuiConfig) -> (Obj, Obj, Obj) {
    let content_top = settingsrow::content_top(cfg);
    let t = theme::theme();

    let bar = Obj::new_obj(screen);
    bar.remove_style_all();
    bar.size(INDEX_BAR_WIDTH, cfg.screen_height - content_top - 8);
    bar.align(LV_ALIGN_TOP_RIGHT, -2, content_top + 4);
    bar.style_bg_color(t.surface, 0);
    bar.style_bg_opa(lv::OPA_60, 0);
    bar.style_radius(INDEX_BAR_WIDTH / 2, 0);
    bar.scrollable(false);
    bar.hidden(true);
    bar.flex_flow(LV_FLEX_FLOW_COLUMN);
    bar.flex_align(LV_FLEX_ALIGN_SPACE_AROUND, LV_FLEX_ALIGN_CENTER, LV_FLEX_ALIGN_CENTER);

    // The strip takes its own presses -- it must not scroll the list
    // underneath -- but it is still part of the page, so the swipe back and
    // the pull that brings the player in start on it as well.
    bar.clickable(true);
    for code in [LV_EVENT_PRESSED, LV_EVENT_PRESSING, LV_EVENT_RELEASED, LV_EVENT_PRESS_LOST] {
        bar.on(code, move |e| index_bar_event(p, e));
    }
    switcher::attach_back_gesture(Some(bar));
    player::sheet_attach_drag(bar, true);

    let letters: Vec<Obj> = INDEX_TEXT
        .iter()
        .map(|text| {
            let l = Obj::label(bar);
            l.text(text);
            l.add_style(&STYLE_TEXT_DIM, 0);
            l.style_text_font(font::ui14(), 0);
            // The presses belong to the strip as a whole: the letter under the
            // finger comes from where it is, not from which label it hit.
            l.clickable(false);
            l
        })
        .collect();
    LETTERS.with(|l| l[p] = letters);

    // The letter under the finger, in the middle of the screen where the hand
    // is not. In the accent rather than the card colour: it lands on a list
    // of cards, and a card on cards is a card nobody sees.
    let hint = Obj::new_obj(screen);
    hint.remove_style_all();
    hint.size(132, 124);
    hint.align(LV_ALIGN_CENTER, 0, 0);
    hint.style_bg_color(t.accent, 0);
    hint.style_bg_opa(lv::OPA_90, 0);
    hint.style_radius(26, 0);
    hint.scrollable(false);
    hint.clickable(false);
    hint.hidden(true);

    let label = Obj::label(hint);
    label.text("");
    label.style_text_font(font::ui64_bold(), 0);
    label.style_text_color(lv::WHITE, 0);
    label.center();
    (bar, hint, label)
}
