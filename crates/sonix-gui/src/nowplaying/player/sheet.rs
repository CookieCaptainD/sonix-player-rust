//! The player as a sheet: a panel parked off the right edge of the top layer,
//! pulled across with a finger; plus the public entry points that start or
//! restore playback and the settings the pages write.

use super::*;
use crate::library::medialist;
use sonix_system::library::library::Index;

const SHEET_COMMIT_FRACTION: i32 = 3;
const SHEET_ANIM_MS: u32 = 220;
/// Sideways past this is a drag, not a tap.
const DRAG_COMMIT_PX: i32 = 10;

/// The remembered track, paused at its position (boot).
pub fn restore_track(path: &str, position: f64) {
    device_state::restore_file(path, position);
    refresh_now_playing();
}

/// The same with the queue that was a library list.
pub fn restore_index(ix: Index, start: usize, extra: &[(String, i32)], path: &str, position: f64) {
    device_state::restore_index(ix, start, extra, path, position);
    refresh_now_playing();
}

pub fn restore_list(list: &[String], start: usize, custom: bool, path: &str, position: f64) {
    device_state::restore_list(list, start, custom, path, position);
    refresh_now_playing();
}

/// Starts `path` with its folder queue; the sheet is not opened.
pub fn play_file(path: &str) {
    device_state::play_file(path);
    refresh_now_playing();
}

pub fn layout_get() -> Layout {
    LAYOUT_CHOICE.get()
}

pub fn cover_accent() -> bool {
    COVER_ACCENT.get()
}

pub fn cover_accent_set(on: bool) {
    if COVER_ACCENT.replace(on) == on {
        return;
    }
    {
        let mut c = config::main();
        c.set_bool("screen", "cover_accent", on);
        c.save();
    }
    layout::paint_transport_tint();
}

/// Changes the answer update_layout() gives (Alternative over a station must
/// not put the arrangement up), then asks it again.
pub fn layout_set(l: Layout) {
    if LAYOUT_CHOICE.replace(l) == l {
        return;
    }
    {
        let mut c = config::main();
        c.set_int("screen", "player_layout_alt", l as i64);
        c.save();
    }
    layout::update_layout(&device_state::get());
}

/// The output the music went to was unplugged: paused, so taking the
/// headphones off does not cost three tracks.
pub fn output_unplugged(what: &str) {
    if audio::status() != audio::Status::Playing {
        return;
    }
    log_info!("player: {what} unplugged; pausing");
    audio::pause();
    apply_playback_status(audio::Status::Paused);
}

/// A pause, not a stop: falling asleep to something is finding it where it
/// was in the morning. A book also drops the rewind and writes its place.
pub(super) fn sleep_tick(_: Timer) {
    let expired = [sleeptimer::Kind::Music, sleeptimer::Kind::Audiobook, sleeptimer::Kind::Podcast]
        .into_iter()
        .fold(false, |acc, k| sleeptimer::expired(k) || acc);
    // The automatic one beside them: whichever runs out first stops it.
    let expired = sleeptimer::auto_expired() || expired;
    if !expired || audio::status() != audio::Status::Playing {
        return;
    }
    if audiobook::is_playing() {
        let s = device_state::get();
        audiobook::suppress_rewind_once();
        audio::pause();
        apply_playback_status(audio::Status::Paused);
        audiobook::note_position(s.progress_current_secs, 0.0, true);
        return;
    }
    audio::pause();
    apply_playback_status(audio::Status::Paused);
}

/// The sleep tick runs while a timer counts or the automatic one may start
/// (it watches the clock and the input itself); after a change in settings.
pub fn sleep_timer_sync() {
    if let Some(t) = super::SLEEP_TIMER.get() {
        if sleeptimer::any_running() || sleeptimer::auto_armed() {
            t.resume();
        } else {
            t.pause();
        }
    }
}

/// The artist line again after "Use track artist" moved.
pub fn refresh_artist() {
    let Some(a) = w().song_artist else { return };
    let s = device_state::get();
    if s.live || s.current_file.is_empty() {
        return;
    }
    scrolltext::set(Some(a), sonix_system::library::metadata::shown_artist(&s.metadata));
    lyrics::head_sync();
    layout::alt_pills_sync();
}

/// For callers that started playback through device_state themselves; the
/// mode glyph too (the favourites shuffle forces shuffle on its way in).
pub fn refresh_now_playing() {
    track::refresh_now_playing();
    update_repeat_button();
    apply_playback_status(device_state::get().status);
}

unsafe extern "C" fn anim_x(obj: *mut c_void, v: i32) {
    lv_obj_set_x(obj.cast(), v);
    // The chevron rides the sheet's edge, back in its corner once away.
    switcher::back_btn_translate(if v >= SHEET_WIDTH.get() { 0 } else { v });
}

/// 0 fully open, the width fully away. Never racing a running slide: one
/// left to finish parks the sheet off screen while all believe it open.
fn move_to(x: i32, animate: bool) {
    let Some(p) = crate::screens::PLAYER.get() else { return };
    let x = x.clamp(0, SHEET_WIDTH.get());
    crate::lv::anim_delete(p, Some(anim_x));
    if !animate {
        p.x(x);
        switcher::back_btn_translate(if x >= SHEET_WIDTH.get() { 0 } else { x });
        return;
    }
    Anim::new(p, anim_x).values(p.get_x(), x).duration(SHEET_ANIM_MS).path(lv_anim_path_ease_out).start();
}

pub fn sheet_is_open() -> bool {
    SHEET_OPEN.get()
}

/// The gesture under way is a sideways drag: taps behind must not fire.
pub fn sheet_drag_active() -> bool {
    DRAG_COMMITTED.get()
}

/// The bar over the open player when it stays up: blurring the cover, on
/// nothing in Studio, in the page's colours with no picture.
pub(super) fn bar_over_player_update() {
    if !SHEET_OPEN.get() || !BAR_ALWAYS.get() {
        return;
    }
    topbar::set_hidden(false);
    if !track::has_cover() {
        topbar::set_over_artwork(false, false);
    } else {
        topbar::set_over_artwork(true, !LAYOUT_STUDIO_NOW.get());
    }
}

pub fn statusbar_always() -> bool {
    BAR_ALWAYS.get()
}

/// Settings > Appearance > Always show the status bar (the page saves it).
pub fn set_statusbar_always(on: bool) {
    if BAR_ALWAYS.replace(on) == on {
        return;
    }
    switcher::back_btn_player_below_bar(on);
    if !STUDIO_UP.get() {
        let w = w();
        for m in [w.live_badge, w.qobuz_badge, w.tidal_badge, w.podcast_badge].into_iter().flatten() {
            m.align(LV_ALIGN_TOP_RIGHT, -BADGE_INSET, badge_top());
        }
    }
    if LAYOUT_STUDIO_NOW.get() {
        layout::apply_layout();
    } else {
        lyrics::layout();
    }
    if !on {
        if SHEET_OPEN.get() {
            topbar::set_over_artwork(false, false);
            topbar::set_hidden(true);
        }
        return;
    }
    bar_over_player_update();
}

pub fn sheet_open(animate: bool) {
    // In receiver mode the track is on somebody else's machine.
    if btreceiver::is_active() {
        return;
    }
    let Some(p) = crate::screens::PLAYER.get() else { return };
    if !SHEET_OPEN.get() {
        // Leaving the player always lands back here.
        SHEET_UNDER.set(Some(crate::lv::screen_active()));
    }
    SHEET_OPEN.set(true);
    transport::smooth_timer_sync();
    switcher::back_btn_player_mode(true);
    lyrics::screen_hold_update();
    // The bottom of the top layer: the bar and the chevron stay drawn above.
    p.hidden(false);
    p.move_background();
    if BAR_ALWAYS.get() {
        bar_over_player_update();
    } else {
        topbar::set_hidden(true);
    }
    move_to(0, animate);
}

unsafe extern "C" fn hidden_ready(_: *mut lv_anim_t) {
    if !SHEET_OPEN.get() {
        if let Some(p) = crate::screens::PLAYER.get() {
            p.hidden(true);
        }
    }
    // Settled once more after the last frame: no chevron on the menu.
    switcher::back_btn_sync_visibility();
}

pub fn sheet_close(animate: bool) {
    let Some(p) = crate::screens::PLAYER.get() else { return };
    let was_open = SHEET_OPEN.replace(false);
    transport::smooth_timer_sync();
    switcher::back_btn_player_mode(false);
    lyrics::screen_hold_update();
    topbar::set_over_artwork(false, false);
    topbar::set_hidden(false);
    // Back where the player was opened from, always.
    if let Some(under) = SHEET_UNDER.get().filter(|u| was_open && *u != crate::lv::screen_active()) {
        switcher::switch_screen_no_history(under);
    }
    // The page underneath stayed loaded: nothing told it to look again.
    medialist::refresh_visible();
    if !animate {
        p.x(SHEET_WIDTH.get());
        switcher::back_btn_translate(0);
        p.hidden(true);
        switcher::back_btn_sync_visibility();
        return;
    }
    Anim::new(p, anim_x)
        .values(p.get_x(), SHEET_WIDTH.get())
        .duration(SHEET_ANIM_MS)
        .path(lv_anim_path_ease_out)
        .completed(hidden_ready)
        .start();
}

#[derive(Clone, Copy, Default)]
struct Drag {
    origin_x: i32,
    start: lv_point_t,
    dragging: bool,
}

static DRAG: Ui<Drag> = Ui::new(Drag { origin_x: 0, start: lv_point_t { x: 0, y: 0 }, dragging: false });

fn point() -> Option<lv_point_t> {
    let indev = unsafe { lv_indev_active() };
    if indev.is_null() {
        return None;
    }
    let mut p = lv_point_t::default();
    unsafe { lv_indev_get_point(indev, &mut p) };
    Some(p)
}

/// One handler for both directions: `opening` on a surface behind the
/// sheet, not on the sheet itself.
fn drag(e: Event, opening: bool) {
    let Some(pt) = point() else { return };
    let Some(p) = crate::screens::PLAYER.get() else { return };
    let code = e.code();
    let mut d = DRAG.get();
    if code == LV_EVENT_PRESSED {
        if opening == SHEET_OPEN.get() {
            return; // the wrong way for the current state
        }
        d.start = pt;
        d.origin_x = if opening { SHEET_WIDTH.get() } else { 0 };
        d.dragging = true;
        DRAG.set(d);
        DRAG_COMMITTED.set(false);
        if opening {
            // On screen to be dragged, if only by a pixel.
            p.hidden(false);
            p.move_background();
            p.x(SHEET_WIDTH.get());
        }
        return;
    }
    if !d.dragging {
        return;
    }
    let dx = pt.x - d.start.x;
    if code == LV_EVENT_PRESSING {
        // A scroll stays a scroll: no sideways shimmy during a fast flick.
        if !DRAG_COMMITTED.get() {
            let indev = unsafe { lv_indev_active() };
            let dy = pt.y - d.start.y;
            if !unsafe { lv_indev_get_scroll_obj(indev) }.is_null() || (dy.abs() >= DRAG_COMMIT_PX && dy.abs() > dx.abs()) {
                d.dragging = false;
                DRAG.set(d);
                return;
            }
            if dx.abs() < DRAG_COMMIT_PX || dx.abs() < 2 * dy.abs() {
                return;
            }
            DRAG_COMMITTED.set(true);
        }
        move_to(d.origin_x + dx, false);
        return;
    }
    if code == LV_EVENT_RELEASED || code == LV_EVENT_PRESS_LOST {
        d.dragging = false;
        DRAG.set(d);
        let travelled = if opening { -dx } else { dx };
        let commit = travelled > SHEET_WIDTH.get() / SHEET_COMMIT_FRACTION;
        if opening == commit {
            sheet_open(true);
        } else {
            sheet_close(true);
        }
        // Cleared after this gesture's CLICKED, never left for the next press.
        crate::lv::async_call(|| DRAG_COMMITTED.set(false));
    }
}

/// `obj` a place the sheet is dragged from: behind it (`opening`), or the
/// sheet itself.
pub fn sheet_attach_drag(obj: Obj, opening: bool) {
    obj.clickable(true);
    for code in [LV_EVENT_PRESSED, LV_EVENT_PRESSING, LV_EVENT_RELEASED, LV_EVENT_PRESS_LOST] {
        obj.on(code, move |e| drag(e, opening));
    }
}

#[derive(Clone, Copy, Default)]
struct Edge {
    start: lv_point_t,
    tracking: bool,
    engaged: bool,
}

static EDGE: Ui<Edge> = Ui::new(Edge { start: lv_point_t { x: 0, y: 0 }, tracking: false, engaged: false });

/// The control centre from the player, which hides the status bar: the same
/// gesture on a strip of the artwork, engaging only on a vertical pull.
pub(super) fn panel_edge_drag(e: Event) {
    let Some(pt) = point() else { return };
    let code = e.code();
    let mut s = EDGE.get();
    if code == LV_EVENT_PRESSED {
        EDGE.set(Edge { start: pt, tracking: !quickpanel::is_open(), engaged: false });
        return;
    }
    if !s.tracking {
        return;
    }
    let (dx, dy) = (pt.x - s.start.x, pt.y - s.start.y);
    if code == LV_EVENT_PRESSING {
        if !s.engaged {
            if dy < 8 || dy <= dx.abs() {
                return; // a press, or a sideways one
            }
            s.engaged = true;
            EDGE.set(s);
            quickpanel::drag_begin();
        }
        quickpanel::drag_update(dy);
    } else if code == LV_EVENT_RELEASED || code == LV_EVENT_PRESS_LOST {
        let engaged = s.engaged;
        EDGE.set(Edge { tracking: false, engaged: false, ..s });
        if engaged {
            quickpanel::drag_end();
        }
    }
}
