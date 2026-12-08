//! Moving between pages (switcher.c): the back-stack, the floating chevron on
//! the top layer, and the iOS swipe-back with a snapshot of the page beneath.

use super::gui::GuiConfig;
use super::icons::ICON_CHEVRON_LEFT;
use super::theme::{self, STYLE_ICON};
use super::{animpark, topbar};
use crate::library::{browser, libraryscan};
use crate::lv::{self, prop, sys::*, Anim, Event, Obj, Ui, UiRef, OPA_30, OPA_COVER, OPA_TRANSP};
use crate::nowplaying::{coverflow, player};
use crate::screens::{self, Screen};
use sonix_system::log_err;
use std::ffi::c_void;

/// The round back button: out of the artwork's way, still a comfortable target.
const BACK_BTN_SIZE: i32 = 56;
/// On the player the status bar is hidden: the air the chevron keeps instead.
const BACK_BTN_PLAYER_TOP: i32 = 14;
const HISTORY_DEPTH: usize = 8;
const BACK_DRAG_COMMIT_PX: i32 = 10;
const BACK_COMMIT_FRACTION: i32 = 3;
const BACK_ANIM_MS: u32 = 140;
const BACK_GUARDS_MAX: usize = 16;

// Swipe-up from the bottom edge to go home. Same feel as swipe-back: the page
// follows the finger, the main menu shows underneath, release past a third of
// the height commits.
const HOME_DRAG_EDGE_PX: i32 = 96;
const HOME_DRAG_COMMIT_PX: i32 = 10;
const HOME_COMMIT_FRACTION: i32 = 3;
const HOME_ANIM_MS: u32 = 140;

static BACK_BTN: Ui<Option<Obj>> = Ui::new(None);
static BACK_ICON: Ui<Option<Obj>> = Ui::new(None);
/// White only over the player's dark artwork backdrop.
static IN_PLAYER: Ui<bool> = Ui::new(false);
static OVER_COVER: Ui<bool> = Ui::new(false);
/// A page painted in a colour of its own, and the chevron's colour on it.
/// `PAGE` is the page being shown, set as it is loaded.
static TINT_SCREEN: Ui<Option<Obj>> = Ui::new(None);
static TINT: Ui<lv_color_t> = Ui::new(lv::BLACK);
static PAGE: Ui<Option<Obj>> = Ui::new(None);
static PADDING: Ui<i32> = Ui::new(0);
static TOP_BAR_HEIGHT: Ui<i32> = Ui::new(0);
static PLAYER_BAR_SHOWN: Ui<bool> = Ui::new(false);

/// Where the way back goes: whatever was on screen before, since a page can
/// be reached by more than one route.
static HISTORY: UiRef<Vec<Obj>> = UiRef::new(Vec::new());
/// A page opened from the player's own menu: leaving it goes back into the
/// player.
static PLAYER_RETURN: Ui<Option<Obj>> = Ui::new(None);

fn player_top() -> i32 {
    if PLAYER_BAR_SHOWN.get() {
        TOP_BAR_HEIGHT.get()
    } else {
        BACK_BTN_PLAYER_TOP
    }
}

/// On the line of the round corner buttons; under the status bar except on
/// the player, unless the bar stays up there too.
fn place_back_btn(below_top_bar: bool) {
    let Some(b) = BACK_BTN.get() else { return };
    let y = PADDING.get() + if below_top_bar { TOP_BAR_HEIGHT.get() } else { player_top() };
    b.align(LV_ALIGN_TOP_LEFT, PADDING.get(), y);
}

fn history_push(s: Obj) {
    HISTORY.with(|h| {
        // Drop the oldest rather than refuse: a deep path still walks back
        // to the menu, just not through every step.
        if h.len() == HISTORY_DEPTH {
            h.remove(0);
        }
        h.push(s);
    });
}

fn history_pop() -> Option<Obj> {
    HISTORY.with(|h| h.pop())
}

fn history_top() -> Option<Obj> {
    HISTORY.with(|h| h.last().copied())
}

/// Forgets the back-stack: the next chevron press lands on the main menu.
pub fn history_reset() {
    HISTORY.with(|h| h.clear());
    set_player_return(None);
}

/// Loads a screen without touching the back-stack.
pub fn switch_screen_no_history(target: Obj) {
    load_screen(target);
}

/// Back to a visited screen, dropping it and newer pages from the history.
pub fn switch_screen_return_to(target: Obj) {
    HISTORY.with(|h| {
        if let Some(i) = h.iter().rposition(|s| *s == target) {
            h.truncate(i);
        }
    });
    load_screen(target);
}

pub fn set_player_return(s: Option<Obj>) {
    PLAYER_RETURN.set(s);
}

fn back_goes_to_player() -> bool {
    PLAYER_RETURN.get().is_some_and(|s| s == lv::screen_active())
}

fn main_menu() -> Obj {
    screens::MAIN_MENU.obj()
}

// ---------------------------------------------------------------------------
// The iOS swipe-back: the page follows the finger, the page it would go back
// to shows underneath (a snapshot, dimmed); past a third of the width on
// release it completes, short of that it snaps back.
// ---------------------------------------------------------------------------

static DRAGGING: Ui<bool> = Ui::new(false);
static ENGAGED: Ui<bool> = Ui::new(false);
static CLICK_GUARD: Ui<bool> = Ui::new(false);
static ANIM_RUNNING: Ui<bool> = Ui::new(false);
static DRAG_START: Ui<lv_point_t> = Ui::new(lv_point_t { x: 0, y: 0 });
static UNDERLAY: Ui<Option<Obj>> = Ui::new(None);
static SNAPSHOT: Ui<*mut lv_draw_buf_t> = Ui::new(std::ptr::null_mut());
static GESTURE_OFF: Ui<bool> = Ui::new(false);

static HOME_DRAGGING: Ui<bool> = Ui::new(false);
static HOME_ENGAGED: Ui<bool> = Ui::new(false);
static HOME_CLICK_GUARD: Ui<bool> = Ui::new(false);
static HOME_ANIM_RUNNING: Ui<bool> = Ui::new(false);
static HOME_DRAG_START: Ui<lv_point_t> = Ui::new(lv_point_t { x: 0, y: 0 });

/// True during (and for the tap at the end of) a swipe-back drag: click
/// handlers check it, as they check player::sheet_drag_active().
pub fn back_drag_active() -> bool {
    CLICK_GUARD.get() || HOME_CLICK_GUARD.get()
}

fn drag_offset(x: i32) {
    if let Some(b) = BACK_BTN.get() {
        b.style_translate_x(x, 0);
    }
}

fn home_drag_offset(y: i32) {
    if let Some(b) = BACK_BTN.get() {
        b.style_translate_y(y, 0);
    }
}

/// The chevron rides the player sheet while it slides.
pub fn back_btn_translate(x: i32) {
    drag_offset(x)
}

/// Where the chevron's middle sits while the player is open.
pub fn back_btn_centre_y() -> i32 {
    PADDING.get() + player_top() + BACK_BTN.get().map_or(0, |b| b.get_height() / 2)
}

pub fn back_btn_player_below_bar(below: bool) {
    PLAYER_BAR_SHOWN.set(below);
    if IN_PLAYER.get() {
        place_back_btn(false);
    }
}

fn underlay_destroy() {
    if let Some(u) = UNDERLAY.replace(None) {
        u.delete();
    }
    let s = SNAPSHOT.replace(std::ptr::null_mut());
    if !s.is_null() {
        unsafe { lv_draw_buf_destroy(s) };
    }
}

/// What shows under the sliding page. Inside a browser subfolder, or a page
/// whose step back stays on the page, nothing ready-made: a plain panel.
fn underlay_build() {
    underlay_destroy();
    let u = Obj::new_obj(lv::layer_bottom());
    u.size(lv::pct(100), lv::pct(100));
    u.pos(0, 0);
    u.style_bg_color(theme::theme().screen_bg, 0);
    u.style_bg_opa(OPA_COVER, 0);
    u.bare();
    u.clickable(false);
    UNDERLAY.set(Some(u));

    let active = lv::screen_active();
    let mut going_to_player = false;
    let target = if screens::BROWSER.is(active) && browser::can_go_up() {
        None
    } else if back_stays_in_page() {
        // What will be there is not drawn anywhere yet; the top of the
        // history would show one page and land on another.
        None
    } else if back_goes_to_player() {
        going_to_player = true;
        screens::PLAYER.get()
    } else {
        Some(history_top().unwrap_or_else(main_menu))
    };
    if let Some(t) = target {
        // The player is parked hidden while closed: unhidden for the render.
        let was_hidden = t.is_hidden();
        if was_hidden {
            t.hidden(false);
        }
        // Its titles and spinners must look as they will once it lands.
        animpark::wake(t);
        let snap = unsafe { lv_snapshot_take(t.raw(), LV_COLOR_FORMAT_RGB565) };
        if was_hidden {
            t.hidden(true);
        }
        if !snap.is_null() {
            SNAPSHOT.set(snap);
            let img = Obj::image(u);
            img.src_raw(snap as *const c_void);
            img.pos(0, 0);
        }
    }
    // The page underneath shows its own chevron, as it will once the drag
    // lands; the floating one is busy riding the dragged page.
    if target != Some(main_menu()) {
        let c = Obj::image(u);
        c.src(&*ICON_CHEVRON_LEFT);
        let y = PADDING.get() + if going_to_player { BACK_BTN_PLAYER_TOP } else { TOP_BAR_HEIGHT.get() };
        c.pos(PADDING.get() + 10, y + 10);
        c.tint(if going_to_player && OVER_COVER.get() { lv::WHITE } else { theme::theme().text_primary });
    }
    // The iOS dimming: the parked page sits in shadow until it comes forward.
    let veil = Obj::new_obj(u);
    veil.size(lv::pct(100), lv::pct(100));
    veil.pos(0, 0);
    veil.style_bg_color(lv::BLACK, 0);
    veil.style_bg_opa(OPA_30, 0);
    veil.style_border_width(0, 0);
    veil.style_radius(0, 0);
    veil.scrollable(false);
    veil.clickable(false);
}

unsafe extern "C" fn anim_exec(var: *mut c_void, v: i32) {
    lv_obj_set_x(var.cast(), v);
    drag_offset(v);
}

unsafe extern "C" fn anim_commit_done(a: *mut lv_anim_t) {
    let screen = (*a).var as *mut lv_obj_t;
    back(); // pops history / walks the browser up, loads the page below
    lv_obj_set_x(screen, 0);
    drag_offset(0);
    underlay_destroy();
    ANIM_RUNNING.set(false);
    back_btn_sync_visibility();
}

unsafe extern "C" fn anim_cancel_done(_: *mut lv_anim_t) {
    drag_offset(0);
    underlay_destroy();
    ANIM_RUNNING.set(false);
    back_btn_sync_visibility();
}

/// Suspends the gesture, for a page that needs horizontal touch for itself.
pub fn back_gesture_blocked(blocked: bool) {
    GESTURE_OFF.set(blocked);
    if blocked {
        DRAGGING.set(false);
        HOME_DRAGGING.set(false);
    }
}

fn indev_point(indev: *mut lv_indev_t) -> lv_point_t {
    let mut p = lv_point_t::default();
    unsafe { lv_indev_get_point(indev, &mut p) };
    p
}

fn home_underlay_build() {
    underlay_destroy();
    let u = Obj::new_obj(lv::layer_bottom());
    u.size(lv::pct(100), lv::pct(100));
    u.pos(0, 0);
    u.style_bg_color(theme::theme().screen_bg, 0);
    u.style_bg_opa(OPA_COVER, 0);
    u.bare();
    u.clickable(false);
    UNDERLAY.set(Some(u));

    // Home is always the main menu. Snapshot it like the back gesture does for
    // its target so the page slides away to reveal it.
    let target = main_menu();
    let was_hidden = target.is_hidden();
    if was_hidden {
        target.hidden(false);
    }
    animpark::wake(target);
    let snap = unsafe { lv_snapshot_take(target.raw(), LV_COLOR_FORMAT_RGB565) };
    if was_hidden {
        target.hidden(true);
    }
    if !snap.is_null() {
        SNAPSHOT.set(snap);
        let img = Obj::image(u);
        img.src_raw(snap as *const c_void);
        img.pos(0, 0);
    }

    // Dim the parked home screen slightly, same as the back underlay.
    let veil = Obj::new_obj(u);
    veil.size(lv::pct(100), lv::pct(100));
    veil.pos(0, 0);
    veil.style_bg_color(lv::BLACK, 0);
    veil.style_bg_opa(OPA_30, 0);
    veil.style_border_width(0, 0);
    veil.style_radius(0, 0);
    veil.scrollable(false);
    veil.clickable(false);
}

unsafe extern "C" fn home_anim_exec(var: *mut c_void, v: i32) {
    lv_obj_set_y(var.cast(), v);
    home_drag_offset(v);
}

unsafe extern "C" fn home_anim_commit_done(a: *mut lv_anim_t) {
    let screen = (*a).var as *mut lv_obj_t;
    switch_screen(main_menu());
    unsafe { lv_obj_set_y(screen, 0) };
    home_drag_offset(0);
    underlay_destroy();
    HOME_ANIM_RUNNING.set(false);
    back_btn_sync_visibility();
}

unsafe extern "C" fn home_anim_cancel_done(_: *mut lv_anim_t) {
    home_drag_offset(0);
    underlay_destroy();
    HOME_ANIM_RUNNING.set(false);
    back_btn_sync_visibility();
}

fn home_drag(e: Event) {
    if GESTURE_OFF.get() {
        return;
    }
    let code = e.code();
    let indev = unsafe { lv_indev_active() };
    if indev.is_null() {
        return;
    }
    if code == LV_EVENT_PRESSED {
        if ANIM_RUNNING.get() || HOME_ANIM_RUNNING.get() || player::sheet_is_open() {
            return;
        }
        let s = lv::screen_active();
        if screens::MAIN_MENU.is(s) || screens::LIBRARYSCAN.is(s) || screens::AUDIOBOOKSCAN.is(s) {
            return;
        }
        let point = indev_point(indev);
        let screen_h = s.get_height();
        // The Music page reserves a bottom-edge swipe for Cover Flow when it is
        // enabled, and back-swipe already reaches home from there.
        if screens::MUSIC.is(s) && coverflow::enabled() {
            return;
        }
        // Only a swipe that starts at the bottom edge counts -- otherwise it
        // would fight normal vertical scrolling.
        if point.y < screen_h - HOME_DRAG_EDGE_PX {
            return;
        }
        HOME_DRAG_START.set(point);
        HOME_DRAGGING.set(true);
        HOME_ENGAGED.set(false);
        return;
    }
    if !HOME_DRAGGING.get() {
        return;
    }
    let point = indev_point(indev);
    let start = HOME_DRAG_START.get();
    let (dy, dx) = (point.y - start.y, point.x - start.x);
    if code == LV_EVENT_PRESSING {
        if !HOME_ENGAGED.get() {
            if !unsafe { lv_indev_get_scroll_obj(indev) }.is_null() {
                HOME_DRAGGING.set(false);
                return;
            }
            // Decisively horizontal -> let the back gesture own it.
            if dx.abs() >= BACK_DRAG_COMMIT_PX && dx.abs() > dy.abs() {
                HOME_DRAGGING.set(false);
                return;
            }
            // Only commit on a clear upward swipe.
            if dy > -HOME_DRAG_COMMIT_PX || dy.abs() < 2 * dx.abs() {
                // A clear downward pull is just not our gesture.
                if dy >= HOME_DRAG_COMMIT_PX && dy.abs() > dx.abs() {
                    HOME_DRAGGING.set(false);
                }
                return;
            }
            HOME_ENGAGED.set(true);
            HOME_CLICK_GUARD.set(true);
            DRAGGING.set(false); // this press is a home drag, not a back drag
            home_underlay_build();
        }

        let y = dy.min(0);
        lv::screen_active().y(y);
        home_drag_offset(y);
        return;
    }
    if code == LV_EVENT_RELEASED || code == LV_EVENT_PRESS_LOST {
        HOME_DRAGGING.set(false);
        if !HOME_ENGAGED.replace(false) {
            return;
        }

        let screen = lv::screen_active();
        let height = screen.get_height();
        let from = dy.min(0);
        let go = -dy > height / HOME_COMMIT_FRACTION;

        HOME_ANIM_RUNNING.set(true);
        Anim::new(screen, home_anim_exec)
            .values(from, if go { -height } else { 0 })
            .duration(HOME_ANIM_MS)
            .path(lv_anim_path_ease_out)
            .completed(if go { home_anim_commit_done } else { home_anim_cancel_done })
            .start();

        lv::async_call(|| HOME_CLICK_GUARD.set(false));
    }
}

fn back_drag(e: Event) {
    if GESTURE_OFF.get() {
        return;
    }
    let code = e.code();
    let indev = unsafe { lv_indev_active() };
    if indev.is_null() {
        return;
    }
    if code == LV_EVENT_PRESSED {
        if ANIM_RUNNING.get() || HOME_ANIM_RUNNING.get() || player::sheet_is_open() {
            return; // the sheet has its own horizontal gestures
        }
        let s = lv::screen_active();
        if screens::MAIN_MENU.is(s) || screens::LIBRARYSCAN.is(s) || screens::AUDIOBOOKSCAN.is(s) {
            return; // nowhere to go back to / scans exit through their buttons
        }
        DRAG_START.set(indev_point(indev));
        DRAGGING.set(true);
        ENGAGED.set(false);
        return;
    }
    if !DRAGGING.get() {
        return;
    }
    let p = indev_point(indev);
    let start = DRAG_START.get();
    let (dx, dy) = (p.x - start.x, p.y - start.y);
    if code == LV_EVENT_PRESSING {
        if !ENGAGED.get() {
            // Once LVGL scrolls something, this press belongs to the scroll:
            // the drift of a fast flick must not shimmy the list sideways.
            if !unsafe { lv_indev_get_scroll_obj(indev) }.is_null() {
                DRAGGING.set(false);
                return;
            }
            if dy.abs() >= BACK_DRAG_COMMIT_PX && dy.abs() > dx.abs() {
                DRAGGING.set(false); // clearly vertical
                return;
            }
            if dx <= -BACK_DRAG_COMMIT_PX {
                DRAGGING.set(false); // the player sheet's direction
                return;
            }
            if dx < BACK_DRAG_COMMIT_PX || dx.abs() < 2 * dy.abs() {
                return;
            }
            ENGAGED.set(true);
            CLICK_GUARD.set(true);
            HOME_DRAGGING.set(false); // this press is a back drag, not a home drag
            underlay_build();
        }
        lv::screen_active().x(dx.max(0));
        drag_offset(dx.max(0));
        return;
    }
    if code == LV_EVENT_RELEASED || code == LV_EVENT_PRESS_LOST {
        DRAGGING.set(false);
        if !ENGAGED.replace(false) {
            return;
        }
        let screen = lv::screen_active();
        let width = screen.get_width();
        let go = dx > width / BACK_COMMIT_FRACTION;
        ANIM_RUNNING.set(true);
        Anim::new(screen, anim_exec)
            .values(dx.max(0), if go { width } else { 0 })
            .duration(BACK_ANIM_MS)
            .path(lv_anim_path_ease_out)
            .completed(if go { anim_commit_done } else { anim_cancel_done })
            .start();
        // Deferred: the CLICKED of this same gesture still has to see it.
        lv::async_call(|| CLICK_GUARD.set(false));
    }
}

/// The swipe-back on a page surface (a screen, or a list that swallows
/// presses).
pub fn attach_back_gesture(obj: Option<Obj>) {
    let Some(o) = obj else { return };
    o.clickable(true);
    for code in [LV_EVENT_PRESSED, LV_EVENT_PRESSING, LV_EVENT_RELEASED, LV_EVENT_PRESS_LOST] {
        o.on(code, back_drag);
    }

    // Bottom-edge swipe up goes home (main menu), mirroring back-swipe.
    for code in [LV_EVENT_PRESSED, LV_EVENT_PRESSING, LV_EVENT_RELEASED, LV_EVENT_PRESS_LOST] {
        o.on(code, home_drag);
    }
}

pub fn switch_screen(target: Obj) {
    // The player is not a page: a panel sliding over whatever is on screen.
    if screens::PLAYER.is(target) {
        // Arriving from a page the player opened itself (the queue): that page
        // is done, closed as the chevron would close it, and the sheet opens
        // over the page beneath.
        if back_goes_to_player() {
            PLAYER_RETURN.set(None);
            load_screen(history_pop().unwrap_or_else(main_menu));
        }
        player::sheet_open(true);
        return;
    }
    let current = lv::screen_active();
    if screens::MAIN_MENU.is(target) {
        HISTORY.with(|h| h.clear()); // the menu is the root
        PLAYER_RETURN.set(None);
    } else if current != target {
        // Returning to the page just arrived from is a step back: otherwise
        // the stack grows like an accordion.
        if history_top() == Some(target) {
            history_pop();
        } else {
            history_push(current);
        }
    }
    load_screen(target);
}

/// A page showing a dialog with its own close button.
static HIDDEN_ON: Ui<Option<Obj>> = Ui::new(None);

/// The pages without a chevron: the menu, the scan pages (their own buttons),
/// a page with a dialog that has its own way out.
fn page_has_no_chevron(s: Obj) -> bool {
    screens::MAIN_MENU.is(s) || screens::LIBRARYSCAN.is(s) || screens::AUDIOBOOKSCAN.is(s) || HIDDEN_ON.get() == Some(s)
}

fn load_screen(target: Obj) {
    // Every page keeps the status bar; the player slides over one.
    topbar::set_hidden(false);
    if let Some(b) = BACK_BTN.get() {
        b.hidden(page_has_no_chevron(target));
        place_back_btn(true);
    }
    PAGE.set(Some(target));
    chevron_apply_color();
    topbar::page_shown(target);
    // The card may have finished mounting since the browser last looked.
    if screens::BROWSER.is(target) {
        browser::refresh();
    }
    // Opening the scan page is the request to scan.
    if screens::LIBRARYSCAN.is(target) {
        libraryscan::begin();
    }
    // A page hidden through a palette change catches up here.
    theme::notify_screen_shown(Some(target));
    unsafe { lv_screen_load(target.raw()) };
}

// Pages that have something to say before they let go of the chevron. A
// table, not one slot: the last page built would silently take the guard
// from the other.
#[derive(Clone, Copy)]
struct Guard {
    screen: Obj,
    handler: Option<fn() -> bool>,
    /// Will the step back stay on this page?
    peek: Option<fn() -> bool>,
}

static GUARDS: UiRef<Vec<Guard>> = UiRef::new(Vec::new());

/// While `screen` is on screen `handler` runs before the chevron does
/// anything: true means it dealt with the press and the page stays.
pub fn set_back_guard(screen: Option<Obj>, handler: fn() -> bool) {
    let Some(screen) = screen else { return };
    let full = GUARDS.with(|g| {
        if let Some(x) = g.iter_mut().find(|x| x.screen == screen) {
            x.handler = Some(handler);
            return false;
        }
        if g.len() >= BACK_GUARDS_MAX {
            return true;
        }
        g.push(Guard { screen, handler: Some(handler), peek: None });
        false
    });
    if full {
        log_err!("switcher: no room for another back guard (the table holds {BACK_GUARDS_MAX})");
    }
}

/// The guard's preview, for the drag to choose what to draw underneath.
pub fn set_back_guard_peek(screen: Option<Obj>, peek: fn() -> bool) {
    let Some(screen) = screen else { return };
    GUARDS.with(|g| {
        if let Some(x) = g.iter_mut().find(|x| x.screen == screen) {
            x.peek = Some(peek);
        }
    });
}

fn active_guard() -> Option<Guard> {
    let a = lv::screen_active();
    GUARDS.with(|g| g.iter().find(|x| x.screen == a).copied())
}

fn back_stays_in_page() -> bool {
    active_guard().and_then(|g| g.peek).is_some_and(|p| p())
}

/// What the chevron does.
pub fn back() {
    // The player sits on top of everything: dismissed first.
    if player::sheet_is_open() {
        player::sheet_close(true);
        return;
    }
    if active_guard().and_then(|g| g.handler).is_some_and(|h| h()) {
        return;
    }
    // In the file browser the chevron walks up the tree first.
    if screens::BROWSER.is(lv::screen_active()) && browser::go_up() {
        return;
    }
    if back_goes_to_player() {
        PLAYER_RETURN.set(None);
        load_screen(history_pop().unwrap_or_else(main_menu));
        player::sheet_open(false);
        return;
    }
    load_screen(history_pop().unwrap_or_else(main_menu));
}

/// For a button opening `target`: a swipe that started on it is no tap.
pub fn on_click_switch(btn: Obj, target: &'static Screen) {
    btn.on(LV_EVENT_CLICKED, move |_| {
        if player::sheet_drag_active() || back_drag_active() || coverflow::drag_active() {
            return;
        }
        if let Some(t) = target.get() {
            switch_screen(t);
        }
    });
}

/// Over the player's always-dark artwork the chevron is white whatever the
/// theme; on a page in its own colours it takes that page's tint.
fn chevron_apply_color() {
    let Some(i) = BACK_ICON.get() else { return };
    let page = PAGE.get();
    if IN_PLAYER.get() && OVER_COVER.get() {
        i.tint(lv::WHITE);
    } else if !IN_PLAYER.get() && TINT_SCREEN.get().is_some() && page == TINT_SCREEN.get() {
        i.tint(TINT.get());
    } else {
        i.remove_local_prop(prop::IMAGE_RECOLOR, 0);
        i.remove_local_prop(prop::IMAGE_RECOLOR_OPA, 0);
    }
}

pub fn back_btn_over_cover(over: bool) {
    OVER_COVER.set(over);
    chevron_apply_color();
}

/// The chevron in `color` while `screen` is on screen; false with the same
/// screen gives it back its theme colour.
pub fn back_btn_tint_on_screen(screen: Obj, on: bool, color: lv_color_t) {
    if on {
        TINT_SCREEN.set(Some(screen));
        TINT.set(color);
    } else if TINT_SCREEN.get() == Some(screen) {
        TINT_SCREEN.set(None);
    }
    if PAGE.get().is_none() {
        PAGE.set(Some(lv::screen_active()));
    }
    chevron_apply_color();
}

/// Gearboy while a game runs: the touchscreen belongs to the emulator.
static FORCED_HIDDEN: Ui<bool> = Ui::new(false);

pub fn back_btn_force_hidden(hidden: bool) {
    FORCED_HIDDEN.set(hidden);
    back_btn_sync_visibility();
}

pub fn back_btn_hide_on_screen(screen: Obj, hidden: bool) {
    if hidden {
        HIDDEN_ON.set(Some(screen));
    } else if HIDDEN_ON.get() == Some(screen) {
        HIDDEN_ON.set(None);
    }
    back_btn_sync_visibility();
}

/// The one visibility rule, re-applied after every animation: idempotent, so
/// no ordering inside a transition leaves a stray chevron on the menu.
pub fn back_btn_sync_visibility() {
    let Some(b) = BACK_BTN.get() else { return };
    if FORCED_HIDDEN.get() {
        b.hidden(true);
    } else if player::sheet_is_open() {
        b.hidden(false);
    } else if page_has_no_chevron(lv::screen_active()) {
        b.hidden(true);
        b.style_translate_x(0, 0);
        b.style_translate_y(0, 0);
    } else {
        b.hidden(false);
    }
}

/// The player has no title row: the chevron sits up in the corner and is
/// forced visible, since the sheet can be pulled in over the main menu.
pub fn back_btn_player_mode(in_player: bool) {
    let Some(b) = BACK_BTN.get() else { return };
    if FORCED_HIDDEN.get() {
        b.hidden(true);
    } else if in_player {
        b.hidden(false);
    } else if page_has_no_chevron(lv::screen_active()) {
        b.hidden(true);
    }
    IN_PLAYER.set(in_player);
    chevron_apply_color();
    place_back_btn(!in_player);
}

/// The chevron lives on the top layer: one button serves every page.
pub fn back_btn_init(cfg: &GuiConfig) {
    PADDING.set(cfg.padding);
    TOP_BAR_HEIGHT.set(cfg.top_bar_height);
    let b = Obj::button(lv::layer_top());
    b.size(BACK_BTN_SIZE, BACK_BTN_SIZE);
    // A bare chevron; the button keeps its size as a target.
    b.style_bg_opa(OPA_TRANSP, 0);
    b.style_border_width(0, 0);
    b.style_shadow_width(0, 0);
    b.style_pad_all(0, 0);
    b.on(LV_EVENT_CLICKED, |_| back());
    BACK_BTN.set(Some(b));
    place_back_btn(true);
    let i = Obj::image(b);
    i.src(&*ICON_CHEVRON_LEFT);
    i.add_style(&STYLE_ICON, 0);
    i.center();
    BACK_ICON.set(Some(i));
}
