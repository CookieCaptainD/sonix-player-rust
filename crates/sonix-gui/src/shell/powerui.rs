//! What power.c does to LVGL, which the Rust power module asks of the GUI
//! through `power::Ui`: input on and off, drawing stopped while the panel is
//! dark, the wake repaint, and the timer that runs the power state machine.

use super::{display, gui};
use crate::lv::{self, sys::*, Timer};
use crate::standby;
use sonix_system::device::power;
use std::ptr;

fn indevs() -> impl Iterator<Item = *mut lv_indev_t> {
    let mut cur = ptr::null_mut();
    std::iter::from_fn(move || {
        cur = unsafe { lv_indev_get_next(cur) };
        (!cur.is_null()).then_some(cur)
    })
}

/// Touch into LVGL or not. On the way back a finger already down is waited
/// out: the press that woke the screen must not also tap what is under it.
fn set_indevs_enabled(enable: bool) {
    for i in indevs() {
        unsafe {
            lv_indev_enable(i, enable);
            if enable && lv_indev_get_type(i) == LV_INDEV_TYPE_POINTER {
                lv_indev_wait_release(i);
            }
        }
    }
}

/// LVGL's input-read timers: even disabled, each still fires every 30 ms and
/// wakes the CPU for a pass of the handler.
fn indev_timers_set_paused(paused: bool) {
    for i in indevs() {
        let t = unsafe { lv_indev_get_read_timer(i) };
        if t.is_null() {
            continue;
        }
        unsafe {
            if paused {
                lv_timer_pause(t)
            } else {
                lv_timer_resume(t)
            }
        }
    }
}

fn refr_timer() -> *mut lv_timer_t {
    let d = display::display();
    if d.is_null() {
        ptr::null_mut()
    } else {
        unsafe { lv_display_get_refr_timer(d) }
    }
}

fn rendering_paused(paused: bool) {
    let refr = refr_timer();
    let anim = unsafe { lv_anim_get_timer() };
    if paused {
        // Nothing drawn while the panel is dark (the key threads still drive
        // the state machine); no input read; nothing painted that nobody sees;
        // and no animation frames -- the scrolling titles repeat for ever.
        unsafe {
            if !refr.is_null() {
                lv_timer_pause(refr);
            }
        }
        indev_timers_set_paused(true);
        standby::set_paused(true);
        unsafe {
            if !anim.is_null() {
                lv_timer_pause(anim);
            }
        }
    } else {
        indev_timers_set_paused(false);
        // Back before the repaint, and each runs once straight away, so the
        // first frame has the right time, battery and position on it.
        standby::set_paused(false);
        unsafe {
            if !refr.is_null() {
                lv_timer_resume(refr);
            }
            if !anim.is_null() {
                lv_timer_resume(anim);
            }
            // Animations left standing in the dark catch up to their clocks,
            // so a sheet that closed meanwhile is drawn closed.
            lv_anim_refr_now();
        }
    }
}

fn refresh_now(invalidate: bool) {
    if invalidate {
        lv::screen_active().invalidate();
        lv::layer_top().invalidate();
    }
    unsafe { lv_refr_now(display::display()) };
}

/// LVGL restarts the refresh timer from its own handler of this event, sent
/// whenever anything is invalidated, so the pause at the blank lasted only
/// until the first change. Added after LVGL's handler, this puts it back.
/// Nothing is lost: the areas stay marked and the wake redraws everything.
unsafe extern "C" fn refr_request_cb(_e: *mut lv_event_t) {
    if !power::screen_is_on() {
        let t = refr_timer();
        if !t.is_null() {
            lv_timer_pause(t);
        }
    }
}

/// From the main loop after every pass of the timers: an animation started in
/// the dark restarts LVGL's animation timer, which then runs ~30 times a
/// second for text nobody can see.
pub fn keep_animations_paused() {
    if power::screen_is_on() {
        return;
    }
    let t = unsafe { lv_anim_get_timer() };
    if !t.is_null() && unsafe { !lv_timer_get_paused(t) } {
        unsafe { lv_timer_pause(t) };
    }
}

/// Fills in power's LVGL half and starts its tick. After power::init, on the
/// UI thread (power_init's lv_* part in C).
pub fn init() {
    power::set_ui(power::Ui {
        inactive_ms: Some(|| unsafe { lv_display_get_inactive_time(display::display()) }),
        trigger_activity: Some(|| unsafe { lv_display_trigger_activity(display::display()) }),
        input: Some(set_indevs_enabled),
        rendering_paused: Some(rendering_paused),
        refresh_now: Some(refresh_now),
        wake_begin: Some(display::wake_begin),
        wake_end: Some(display::wake_end),
        post: Some(|f| {
            gui::post(f);
        }),
    });
    let d = display::display();
    if !d.is_null() {
        unsafe { lv_display_add_event_cb(d, Some(refr_request_cb), LV_EVENT_REFR_REQUEST, ptr::null_mut()) };
    }
    let t = Timer::new(power::TICK_MS, |_| power::tick());
    // power::tick takes its own idea of its period from the screen state.
    standby::slow_in_standby(t, power::TICK_DARK_MS);
}
