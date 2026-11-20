//! Stops the endless animations of objects nobody can see (animpark.c).
//!
//! A spinner, a scrolling title and a text field's caret each run an
//! animation that never ends, and LVGL keeps its animation timer firing every
//! 16 ms while any exists, on screen or not. A watched object is parked -- its
//! animation taken away -- once it is not visible or the screen is off,
//! checked twice a second, and given back at the start of the first refresh
//! that would draw it, before anything is drawn, so it never shows parked.

use crate::lv::{sys::*, Event, Obj, Timer, Ui, UiRef};
use sonix_system::device::power;

/// How often the watched objects are looked at; parking late costs only a
/// few frames of an animation nobody sees.
const SWEEP_MS: u32 = 500;

pub type Cb = fn(Obj);

struct Entry {
    obj: Obj,
    park: Cb,
    unpark: Cb,
    parked: bool,
    /// Drawn while parked by something other than the panel's refresh (which
    /// refr_start sees first): taken back at the next sweep.
    drawn: bool,
}

static ENTRIES: UiRef<Vec<Entry>> = UiRef::new(Vec::new());
/// Runs while anything is unparked, or drawn while parked.
static SWEEP: Ui<Option<Timer>> = Ui::new(None);

fn sweep_start() {
    if let Some(t) = SWEEP.get() {
        t.resume();
    }
}

/// Sets the entry's state and runs its callback outside the borrow.
fn set_parked(obj: Obj, parked: bool) {
    let cb = ENTRIES.with(|v| {
        v.iter_mut().find(|e| e.obj == obj).map(|e| {
            e.parked = parked;
            if parked {
                e.park
            } else {
                e.unpark
            }
        })
    });
    if let Some(cb) = cb {
        cb(obj);
        if !parked {
            sweep_start();
        }
    }
}

fn visible(o: Obj) -> bool {
    unsafe { lv_obj_is_visible(o.raw()) }
}

fn sweep(t: Timer) {
    let screen_on = power::screen_is_on();
    let snapshot: Vec<(Obj, bool, bool)> = ENTRIES.with(|v| v.iter().map(|e| (e.obj, e.parked, e.drawn)).collect());
    for (obj, parked, drawn) in snapshot {
        if parked {
            if drawn && screen_on {
                set_parked(obj, false);
            }
            ENTRIES.with(|v| v.iter_mut().filter(|e| e.obj == obj).for_each(|e| e.drawn = false));
        } else if !screen_on || !visible(obj) {
            set_parked(obj, true);
        }
    }
    if ENTRIES.with(|v| v.iter().all(|e| e.parked)) {
        t.pause();
    }
}

fn display_roots(disp: *mut lv_display_t) -> [*mut lv_obj_t; 5] {
    unsafe {
        [
            lv_display_get_screen_active(disp),
            lv_display_get_screen_prev(disp),
            lv_display_get_layer_bottom(disp),
            lv_display_get_layer_top(disp),
            lv_display_get_layer_sys(disp),
        ]
    }
}

/// A parked object coming into sight is given back at the start of the
/// refresh about to draw it: given back once drawn, the frame would show it
/// parked -- a scrolling title back at its start -- for one frame.
unsafe extern "C" fn refr_start(ev: *mut lv_event_t) {
    let disp = lv_event_get_target(ev) as *mut lv_display_t;
    if !power::screen_is_on() {
        return;
    }
    let roots = display_roots(disp);
    let parked: Vec<Obj> = ENTRIES.with(|v| v.iter().filter(|e| e.parked).map(|e| e.obj).collect());
    let mine = |o: Obj| lv_obj_get_display(o.raw()) == disp;
    let any = parked.iter().any(|&o| mine(o) && roots.contains(&lv_obj_get_screen(o.raw())));
    if !any {
        return;
    }
    // LVGL lays these out right after this event; done first, so what is
    // checked is where things will be drawn.
    for r in roots.into_iter().filter_map(Obj::from_raw) {
        r.update_layout();
    }
    for o in parked {
        if mine(o) && visible(o) {
            set_parked(o, false);
        }
    }
}

fn draw(e: Event) {
    let obj = e.current_target();
    let wake = ENTRIES.with(|v| match v.iter_mut().find(|x| x.obj == obj) {
        Some(x) if x.parked && !x.drawn => {
            x.drawn = true;
            true
        }
        _ => false,
    });
    if wake {
        if let Some(t) = SWEEP.get() {
            t.ready();
        }
        sweep_start();
    }
}

/// Watches `obj`, whose animation is running now. The callbacks touch only
/// the object's own animation; the entry goes away with the object.
pub fn watch(obj: Obj, park: Cb, unpark: Cb) {
    if ENTRIES.with(|v| v.iter().any(|e| e.obj == obj)) {
        return;
    }
    if SWEEP.get().is_none() {
        SWEEP.set(Some(Timer::new(SWEEP_MS, sweep)));
        unsafe {
            lv_display_add_event_cb(lv_obj_get_display(obj.raw()), Some(refr_start), LV_EVENT_REFR_START, std::ptr::null_mut())
        };
    }
    ENTRIES.with(|v| v.push(Entry { obj, park, unpark, parked: false, drawn: false }));
    obj.on(LV_EVENT_DRAW_MAIN_BEGIN, draw);
    obj.on(LV_EVENT_DELETE, move |_| ENTRIES.with(|v| v.retain(|e| e.obj != obj)));
    sweep_start();
}

/// Whether `obj` is watched and parked right now.
pub fn is_parked(obj: Obj) -> bool {
    ENTRIES.with(|v| v.iter().any(|e| e.obj == obj && e.parked))
}

/// Gives back the animations of every parked object under `root` (included),
/// for something about to draw it off screen: the swipe back takes a picture
/// of the page underneath. Parked again at the next check if still unseen.
pub fn wake(root: Obj) {
    let parked: Vec<Obj> = ENTRIES.with(|v| v.iter().filter(|e| e.parked).map(|e| e.obj).collect());
    for o in parked {
        let mut p = Some(o);
        while let Some(x) = p {
            if x == root {
                set_parked(o, false);
                break;
            }
            p = x.parent();
        }
    }
}
