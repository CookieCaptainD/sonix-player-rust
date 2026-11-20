//! A page's own polling timer, run only while the page is on screen
//! (pagetimer.c). A page that follows something changing elsewhere polls it,
//! and an unbound timer keeps the main loop waking whichever page is open,
//! screen off as well. Bound here it is paused while neither of its screens
//! is loaded, and its first pass comes straight after the page appears.

use crate::lv::{self, sys::*, Obj, Timer};

fn follow(timer: Timer, a: Obj, b: Option<Obj>) {
    let active = lv::screen_active();
    if active == a || Some(active) == b {
        // A timer paused for longer than its period runs on the next pass.
        timer.resume();
    } else {
        timer.pause();
    }
}

/// `b` is for a timer shared by two pages. The screens live as long as the
/// timer.
pub fn bind(timer: Timer, a: Obj, b: Option<Obj>) {
    // SCREEN_LOADED comes before the old screen's SCREEN_UNLOADED, and the new
    // one is active by then: moving between a timer's two screens keeps it on.
    for s in std::iter::once(a).chain(b) {
        for code in [LV_EVENT_SCREEN_LOADED, LV_EVENT_SCREEN_UNLOADED] {
            s.on(code, move |_| follow(timer, a, b));
        }
    }
    follow(timer, a, b);
}
