//! The play screen (gearboyplay.c): the Game Boy scaled three times at the
//! top, the controls below.
//!
//! 160x144 times three is 480x432, exactly the panel width on both players
//! and 432 of its rows. What is left is the button pad: 288 rows on the R3 Pro
//! II, which happens to be almost exactly the screen-to-buttons proportion of
//! a real Game Boy, and 368 on the R1, where the extra 80 hold Select and
//! Start.

use super::gearboysettings;
use crate::lv::{self, font, sys::*, Event, Image, Obj, Timer, Ui, UiRef, OPA_60, OPA_COVER, RADIUS_CIRCLE, SIZE_CONTENT};
use crate::screens;
use crate::shell::gui::{self, GuiConfig};
use crate::shell::icons::{Icon, ICON_LOAD_STATE, ICON_SAVE_STATE};
use crate::shell::theme::{self, STYLE_CARD, STYLE_CARD_PRESSED, STYLE_SCREEN, STYLE_TEXT};
use crate::shell::{switcher, topbar, volume_overlay};
use sonix_system::core::lang::tr;
use sonix_system::gearboy::gbinput::{self, Zone, KEY_MENU};
use sonix_system::gearboy::{self, KEY_A, KEY_B, KEY_DOWN, KEY_LEFT, KEY_RIGHT, KEY_SELECT, KEY_START, KEY_UP};

// ---------------------------------------------------------------------------
// the layout
// ---------------------------------------------------------------------------
//
// The panel is 480 wide and 720 (R3 Pro II) or 800 (R1) tall. The game screen
// takes the first 432 rows at 3x; the controls take the rest.
//
// D-pad on the left, A/B on the right and diagonal with A higher. The sizes
// are in pixels because the same rectangles go to gbinput, which works in
// screen coordinates. The D-pad and A/B sit at the same place on both panels;
// the rows below them, where there are any, hold Select and Start (PILL_*).

const SCREEN_TOP: i32 = 0;
const GAME_W: i32 = gearboy::SCREEN_W as i32; // 480
const GAME_H: i32 = gearboy::SCREEN_H as i32; // 432

// The D-pad: a square split into nine cells. The corners give two directions
// at once, the centre none. The diagonals are not a luxury -- without them a
// finger sitting between up and right produces nothing instead of the obvious
// command, and a platformer cannot be played diagonally.
//
// 220 pixels a side, so the left thumb of a hand holding the device can find
// it without looking.
const DPAD_X0: i32 = 20;
const DPAD_Y0: i32 = 466;
const DPAD_SIZE: i32 = 220;
const DPAD_CELL: i32 = DPAD_SIZE / 3;
const DPAD_CX: i32 = DPAD_X0 + DPAD_SIZE / 2;
const DPAD_CY: i32 = DPAD_Y0 + DPAD_SIZE / 2;

// A and B, diagonal as on the real machine. The rectangle is both the drawing
// and the touch area: 110 pixels, already wider than a fingertip, and growing
// the area past the drawing would make the two buttons touch.
const BTN_SIZE: i32 = 110;
const A_X: i32 = 352;
const A_Y: i32 = 450;
const B_X: i32 = 300;
const B_Y: i32 = 592;

// Select and Start: two drawn pills in a row under the D-pad and A/B when the
// panel has PILL_ROW_NEEDS rows (the R1), otherwise two invisible rectangles
// in the bottom corners of the picture (the R3 Pro II).
const CORNER_W: i32 = 110;
const CORNER_H: i32 = 60;
const CORNER_Y: i32 = GAME_H - CORNER_H;

const PILL_W: i32 = 150;
const PILL_H: i32 = 52;
const PILL_GAP: i32 = 40; // between the two
const PILL_TOP_GAP: i32 = 16; // clear of B, the lowest of the round buttons
const PILL_BOTTOM_GAP: i32 = 24; // clear of the bottom edge
const PILL_X0: i32 = (GAME_W - 2 * PILL_W - PILL_GAP) / 2;

/// The lowest pixel the D-pad and A/B reach.
const CONTROLS_BOTTOM: i32 = B_Y + BTN_SIZE;
/// The shortest panel that fits the row.
const PILL_ROW_NEEDS: i32 = CONTROLS_BOTTOM + PILL_TOP_GAP + PILL_H + PILL_BOTTOM_GAP;

// The in-game menu: in the MIDDLE of the picture, not in a corner.
//
// On this page the touchscreen belongs to the emulator and no drawn object
// receives touch, so a back arrow would be a picture and not a control. It is
// hidden (see back_btn_force_hidden) and this takes its place: press the
// middle of the screen and the game stops. The middle because it is the only
// part of the picture a playing hand never rests on.
const MENU_W: i32 = 240;
const MENU_H: i32 = 200;
const MENU_X: i32 = (GAME_W - MENU_W) / 2;
const MENU_Y: i32 = SCREEN_TOP + (GAME_H - MENU_H) / 2;

/// How long the menu stays deaf after opening. It is opened by a finger still
/// on the glass. An instant later the glass goes back to LVGL (gbinput::stop),
/// and the release of THAT finger would land as a click on whatever is
/// underneath -- an entry of the menu that just appeared. 350 ms is longer
/// than a tap and shorter than a decision.
const MENU_DEAF_MS: u32 = 350;

/// The page's tick. Sixty times a second: the game runs at 59.73, and looking
/// more often than needed costs one integer comparison.
const POLL_MS: u32 = 16;

/// LVGL's refresh period while a game is running.
///
/// The game runs at 59.73 fps -- dictated by the sound card, since a
/// 738-sample write at 44100 Hz is exactly 16.743 ms -- and the panel runs at
/// 60. LVGL's default 33 ms period is 1.97 game frames, and that remainder
/// accumulates into a beat: roughly once a second a refresh skips a frame or
/// shows three. 16 ms puts LVGL in step with the game and the panel. ONLY on
/// this page: elsewhere it would double the interface's idle work, and the
/// standby logic rewrites this period for itself anyway.
const GAME_REFRESH_MS: u32 = 16;

/// How long the badge stays up. Top right rather than the middle of the
/// screen: what was just done needs confirming, not looking at.
const BADGE_SHOWN_MS: u32 = 1400;
/// A 56-pixel disc in the corner with the icon inside. It takes no touch.
const BADGE_SIZE: i32 = 56;

const MAX_ZONES: usize = 16;

#[derive(Clone, Copy)]
struct W {
    game_image: Obj,
    pause_veil: Obj,
    veil_label: Obj,
    controls_bg: Obj,
    menu_layer: Obj,
    badge: Obj,
    badge_icon: Obj,
    poll_timer: Timer,
    badge_timer: Timer,
}

static WIDGETS: Ui<Option<W>> = Ui::new(None);

/// Whether Select and Start are the drawn row at the foot of the screen
/// (true) or the invisible corners of the picture (false), and the row's y.
/// Decided once, from the panel height.
static PILL_ROW: Ui<bool> = Ui::new(false);
static PILL_Y: Ui<i32> = Ui::new(0);

static SAVED_REFRESH_MS: Ui<u32> = Ui::new(0);
static LAST_FRAME: Ui<u32> = Ui::new(0);
static MENU_OPENED_MS: Ui<u32> = Ui::new(0);
/// The descriptor pointing at the emulator's 480x432 image; boxed so the
/// address LVGL keeps stays put.
static GAME_DSC: UiRef<Option<Box<Image>>> = UiRef::new(None);

/// True between requesting a save/load state and the emulator thread serving
/// it. The game stays paused in between: the thread only looks at requests
/// while paused, so resuming before the result arrives would leave the
/// request sitting there until the next pause. The wait carries no on-screen
/// notice: it is a few milliseconds, and a message would just be a flash.
static WAITING_FOR_STATE: Ui<bool> = Ui::new(false);

/// Button state when LVGL is doing the pressing rather than the touchscreen
/// reader: on the simulator, and on the device if the evdev node did not
/// open. One finger at a time, but the page is usable enough to try.
static FALLBACK_KEYS: Ui<u16> = Ui::new(0);

/// The pending ROM and title: open() sets them aside and the game starts once
/// the screen is actually loaded. Starting it immediately would leave an
/// emulator running behind a page still animating into view.
static PENDING: UiRef<Option<(String, String)>> = UiRef::new(None);

/// True while the settings page was entered FROM THE GAME: unloading this
/// page must not stop the emulator (it stays paused with the ROM loaded), and
/// coming back resumes it where it was.
static VISITING_SETTINGS: Ui<bool> = Ui::new(false);

/// What the page is showing right now. Only there to avoid rewriting the same
/// label sixty times a second: setting a label's text copies it every time.
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
enum Veil {
    Starting,
    Failed,
    Gone,
}
static VEIL: Ui<Veil> = Ui::new(Veil::Gone);

/// The page's screen, once built.
pub fn screen() -> Option<Obj> {
    screens::GEARBOYPLAY.get()
}

fn now_ms() -> u32 {
    unsafe { lv_tick_get() }
}

fn refresh_timer() -> Option<*mut lv_timer_t> {
    unsafe {
        let disp = lv_display_get_default();
        if disp.is_null() {
            return None;
        }
        let t = lv_display_get_refr_timer(disp);
        (!t.is_null()).then_some(t)
    }
}

fn refresh_period_set(ms: u32) {
    let Some(t) = refresh_timer() else { return };
    unsafe {
        if SAVED_REFRESH_MS.get() == 0 {
            SAVED_REFRESH_MS.set((*t).period);
        }
        lv_timer_set_period(t, ms);
    }
}

fn refresh_period_restore() {
    let Some(t) = refresh_timer() else { return };
    let saved = SAVED_REFRESH_MS.replace(0);
    if saved != 0 {
        unsafe { lv_timer_set_period(t, saved) };
    }
}

// ---------------------------------------------------------------------------
// the touch zones, which are the same geometry as the drawing
// ---------------------------------------------------------------------------

fn zone(x: i32, y: i32, w: i32, h: i32, keys: u16) -> Zone {
    Zone { x, y, w, h, keys }
}

fn build_zones(pill_row: bool, pill_y: i32) -> Vec<Zone> {
    // The nine D-pad cells, in reading order. The centre (1,1) is left out: a
    // thumb resting in the middle must produce nothing.
    const DPAD: [[u16; 3]; 3] = [
        [KEY_UP | KEY_LEFT, KEY_UP, KEY_UP | KEY_RIGHT],
        [KEY_LEFT, 0, KEY_RIGHT],
        [KEY_DOWN | KEY_LEFT, KEY_DOWN, KEY_DOWN | KEY_RIGHT],
    ];
    let mut out = Vec::with_capacity(MAX_ZONES);
    for (row, cells) in DPAD.iter().enumerate() {
        for (col, &keys) in cells.iter().enumerate() {
            if keys != 0 {
                out.push(zone(DPAD_X0 + col as i32 * DPAD_CELL, DPAD_Y0 + row as i32 * DPAD_CELL, DPAD_CELL, DPAD_CELL, keys));
            }
        }
    }
    out.push(zone(B_X, B_Y, BTN_SIZE, BTN_SIZE, KEY_B));
    out.push(zone(A_X, A_Y, BTN_SIZE, BTN_SIZE, KEY_A));
    // The menu BEFORE Select and Start: zones are tested in order and the
    // first match wins, so whichever sits on top must be listed first. These
    // do not overlap, but the rule holds and is worth keeping visible.
    out.push(zone(MENU_X, MENU_Y, MENU_W, MENU_H, KEY_MENU));
    if pill_row {
        out.push(zone(PILL_X0, pill_y, PILL_W, PILL_H, KEY_SELECT));
        out.push(zone(PILL_X0 + PILL_W + PILL_GAP, pill_y, PILL_W, PILL_H, KEY_START));
    } else {
        out.push(zone(0, CORNER_Y, CORNER_W, CORNER_H, KEY_SELECT));
        out.push(zone(GAME_W - CORNER_W, CORNER_Y, CORNER_W, CORNER_H, KEY_START));
    }
    out.truncate(MAX_ZONES);
    out
}

/// The menu request arrives on the touchscreen reader thread, and nothing in
/// LVGL may be touched from there: gui::post is the only bridge.
fn menu_requested() {
    gui::post(menu_open);
}

/// Takes the touchscreen back after the menu handed it to LVGL.
fn grab_glass() {
    let zones = build_zones(PILL_ROW.get(), PILL_Y.get());
    if !gbinput::start(&zones, Some(menu_requested)) {
        eprintln!("gearboyplay: single-finger controls (multitouch not available)");
    }
}

// ---------------------------------------------------------------------------
// the one-finger fallback
// ---------------------------------------------------------------------------

fn key_event(e: Event, bit: u16) {
    let keys = if e.code() == LV_EVENT_PRESSED { FALLBACK_KEYS.get() | bit } else { FALLBACK_KEYS.get() & !bit };
    FALLBACK_KEYS.set(keys);
    if !gbinput::active() {
        gearboy::set_keys(keys);
    }
}

/// A pressable object that sets key bits while held. Only for the one-finger
/// fallback: when the touchscreen reader is running, LVGL receives nothing at
/// all because its indev is switched off.
fn pressable(parent: Obj, x: i32, y: i32, w: i32, h: i32, keys: u16) -> Obj {
    let o = Obj::new_obj(parent);
    o.remove_style_all();
    o.pos(x, y);
    o.size(w, h);
    o.clickable(true);
    o.scrollable(false);
    for code in [LV_EVENT_PRESSED, LV_EVENT_RELEASED, LV_EVENT_PRESS_LOST] {
        o.on(code, move |e| key_event(e, keys));
    }
    o
}

// ---------------------------------------------------------------------------
// the drawing
// ---------------------------------------------------------------------------

fn block(parent: Obj, x: i32, y: i32, w: i32, h: i32, color: lv_color_t, radius: i32) -> Obj {
    let o = Obj::new_obj(parent);
    o.remove_style_all();
    o.size(w, h);
    o.pos(x, y);
    o.style_bg_color(color, 0);
    o.style_bg_opa(OPA_COVER, 0);
    o.style_radius(radius, 0);
    o
}

fn build_dpad(parent: Obj) {
    // Two overlapping rounded rectangles, which make a cross. The eight touch
    // cells go on top and are wider than the arms of the cross, on purpose: a
    // finger does not aim at the edge.
    let body = lv::rgb(58, 58, 62);
    block(parent, DPAD_CX - DPAD_CELL / 2, DPAD_Y0, DPAD_CELL, DPAD_SIZE, body, 16);
    block(parent, DPAD_X0, DPAD_CY - DPAD_CELL / 2, DPAD_SIZE, DPAD_CELL, body, 16);
    // The hub in the middle, as on the real D-pad.
    const HUB: i32 = 38;
    block(parent, DPAD_CX - HUB / 2, DPAD_CY - HUB / 2, HUB, HUB, lv::rgb(38, 38, 42), RADIUS_CIRCLE);
}

fn build_button(parent: Obj, x: i32, y: i32, label: &str, key: u16) {
    // The Game Boy button magenta.
    let o = block(parent, x, y, BTN_SIZE, BTN_SIZE, lv::rgb(150, 32, 74), RADIUS_CIRCLE);
    // Bold: on a 110-pixel circle a regular weight gets lost, and these are
    // the only two letters looked at while playing.
    let text = Obj::label(o);
    text.text(label);
    text.style_text_font(font::ui36_bold(), 0);
    text.style_text_color(lv::WHITE, 0);
    text.center();
    pressable(parent, x, y, BTN_SIZE, BTN_SIZE, key);
}

/// One of the Select/Start pills, in the D-pad's grey. Level rather than
/// slanted: gbinput zones are axis-aligned rectangles.
fn build_pill(parent: Obj, x: i32, y: i32, label: &str, key: u16) {
    let o = block(parent, x, y, PILL_W, PILL_H, lv::rgb(58, 58, 62), RADIUS_CIRCLE);
    let text = Obj::label(o);
    text.text(label);
    text.style_text_font(font::ui18(), 0);
    text.style_text_color(lv::rgb(190, 190, 195), 0);
    text.center();
    pressable(parent, x, y, PILL_W, PILL_H, key);
}

// ---------------------------------------------------------------------------
// the in-game menu
// ---------------------------------------------------------------------------
//
// Not one of the shared popovers: those dismiss themselves when the veil is
// touched, and here closing MUST resume emulation however it happened. A menu
// that closes without resuming leaves the device apparently alive and
// completely frozen.

/// True while the touch that opened the menu may still be on the glass.
fn menu_still_deaf() -> bool {
    now_ms().wrapping_sub(MENU_OPENED_MS.get()) < MENU_DEAF_MS
}

fn menu_open() {
    let Some(w) = WIDGETS.get() else { return };
    if !w.menu_layer.is_hidden() {
        return;
    }
    // Pause the game first, then hand back the glass. The other order leaves a
    // window in which the emulator runs with nobody feeding it keys, seen as a
    // character that keeps walking on its own.
    gearboy::set_paused(true);
    gbinput::stop();
    FALLBACK_KEYS.set(0);

    MENU_OPENED_MS.set(now_ms());
    w.menu_layer.hidden(false);
    w.menu_layer.move_foreground();
}

fn menu_close_and_resume() {
    let Some(w) = WIDGETS.get() else { return };
    w.menu_layer.hidden(true);
    grab_glass();
    gearboy::set_paused(false);
}

fn badge_show(icon: &'static Icon) {
    let Some(w) = WIDGETS.get() else { return };
    // A disc in the theme's background colour, because underneath it is the
    // game picture, which can be any colour.
    let t = theme::theme();
    w.badge.style_bg_color(t.screen_bg, 0);
    w.badge_icon.src(icon);
    w.badge_icon.style_image_recolor(t.text_primary, 0);
    w.badge_icon.style_image_recolor_opa(OPA_COVER, 0);
    w.badge.hidden(false);
    w.badge.move_foreground();
    w.badge_timer.reset();
    w.badge_timer.resume();
}

/// The entries that hide the menu and leave the game paused; `f` does the rest.
fn menu_entry(f: fn()) {
    if menu_still_deaf() {
        return;
    }
    if let Some(w) = WIDGETS.get() {
        w.menu_layer.hidden(true);
    }
    f();
}

fn menu_savestate() {
    // The game does NOT resume here: it stays paused until the thread is
    // done, because the thread only looks at requests while paused. The poll
    // resumes it when the result arrives.
    WAITING_FOR_STATE.set(true);
    gearboy::request_savestate();
}

fn menu_loadstate() {
    WAITING_FOR_STATE.set(true);
    gearboy::request_loadstate();
}

fn menu_settings() {
    // The game stays PAUSED: it resumes on return to this page
    // (screen_loaded), which the settings page's back button or back swipe
    // reach on their own.
    VISITING_SETTINGS.set(true);
    if let Some(s) = gearboysettings::screen() {
        switcher::switch_screen(s);
    }
}

fn menu_exit() {
    // No resume and no gbinput: this is the way out, and unloading the page
    // tears everything down properly (see screen_unloaded).
    switcher::back();
}

fn menu_row(parent: Obj, text: &str, f: fn()) -> Obj {
    let row = Obj::button(parent);
    row.size(lv::pct(100), 76);
    row.add_style(&STYLE_CARD, 0);
    row.add_style(&STYLE_CARD_PRESSED, LV_STATE_PRESSED);
    row.style_radius(12, 0);
    row.style_border_width(0, 0);
    row.style_shadow_width(0, 0);
    row.style_pad_hor(20, 0);
    row.scrollable(false);
    row.on(LV_EVENT_CLICKED, move |_| menu_entry(f));
    let label = Obj::label(row);
    label.text(&tr(text));
    label.add_style(&STYLE_TEXT, 0);
    label.style_text_font(font::ui24(), 0);
    label.center();
    row
}

fn build_menu(scr: Obj, panel_h: i32) -> Obj {
    let layer = Obj::new_obj(scr);
    layer.remove_style_all();
    layer.size(GAME_W, panel_h);
    layer.pos(0, 0);
    layer.style_bg_color(lv::BLACK, 0);
    layer.style_bg_opa(OPA_60, 0);
    layer.clickable(true);
    layer.scrollable(false);
    layer.hidden(true);
    layer.on(LV_EVENT_CLICKED, |e| {
        // Only a tap on the dimmed backdrop itself; the rows handle their own.
        if e.target() == e.current_target() && !menu_still_deaf() {
            menu_close_and_resume();
        }
    });

    let card = Obj::new_obj(layer);
    card.size(360, SIZE_CONTENT);
    card.center();
    card.add_style(&STYLE_SCREEN, 0);
    card.style_bg_opa(OPA_COVER, 0);
    card.style_radius(18, 0);
    card.style_border_width(0, 0);
    card.style_shadow_width(0, 0);
    card.style_pad_all(16, 0);
    card.style_pad_gap(10, 0);
    card.scrollable(false);
    card.flex_flow(LV_FLEX_FLOW_COLUMN);
    card.flex_align(LV_FLEX_ALIGN_CENTER, LV_FLEX_ALIGN_CENTER, LV_FLEX_ALIGN_CENTER);

    menu_row(card, "gearboy_create_save_state", menu_savestate);
    menu_row(card, "gearboy_load_save_state", menu_loadstate);
    menu_row(card, "settings", menu_settings);
    menu_row(card, "gearboy_quit_the_game", menu_exit);
    layer
}

fn build_badge(scr: Obj) -> (Obj, Obj) {
    let badge = Obj::new_obj(scr);
    badge.remove_style_all();
    badge.size(BADGE_SIZE, BADGE_SIZE);
    badge.align(LV_ALIGN_TOP_RIGHT, -14, 14);
    badge.style_bg_color(theme::theme().screen_bg, 0);
    badge.style_bg_opa(OPA_COVER, 0);
    badge.style_radius(RADIUS_CIRCLE, 0);
    badge.scrollable(false);
    badge.clickable(false);
    badge.hidden(true);
    let icon = Obj::image(badge);
    icon.src(&ICON_SAVE_STATE);
    icon.center();
    (badge, icon)
}

// ---------------------------------------------------------------------------
// the tick
// ---------------------------------------------------------------------------

fn set_veil(want: Veil) {
    if VEIL.get() == want {
        return;
    }
    VEIL.set(want);
    let Some(w) = WIDGETS.get() else { return };
    if want == Veil::Gone {
        w.pause_veil.hidden(true);
        w.game_image.hidden(false);
        return;
    }
    w.game_image.hidden(true);
    w.pause_veil.hidden(false);
    w.veil_label.text(&tr(if want == Veil::Failed { "gearboy_start_failed" } else { "gearboy_starting_the_game" }));
}

/// Reports the outcome of a save or load once. The emulator thread leaves it
/// behind and this consumes it.
fn report_state_result() {
    let result = gearboy::take_state_result();
    if result == 0 {
        return;
    }
    // The result has arrived, so there is nothing left to wait for: resume.
    if WAITING_FOR_STATE.replace(false) {
        grab_glass();
        gearboy::set_paused(false);
    }
    match result {
        1 => badge_show(&ICON_SAVE_STATE),
        2 => badge_show(&ICON_LOAD_STATE),
        -1 => gui::notify_popup("gearboy_state_save_failed"),
        -2 => gui::notify_popup("gearboy_no_saved_state"),
        _ => {}
    }
}

fn poll() {
    report_state_result();
    let Some(w) = WIDGETS.get() else { return };

    let pixels = gearboy::with_screen(|s| s.as_ptr());
    // The signal is the frame COUNTER, not running(): that is true
    // immediately, while the thread is still opening the ROM. A counted frame
    // is a drawn frame, so the veil stays up until there is something to see.
    let frames = gearboy::frame_count();
    let running = gearboy::running();
    let Some(pixels) = pixels.filter(|_| running && frames != 0) else {
        // If the emulator went away while a result was pending, that result
        // will never come, so do not wait for it forever.
        if !running {
            WAITING_FOR_STATE.set(false);
        }
        set_veil(if gearboy::failed() { Veil::Failed } else { Veil::Starting });
        return;
    };

    let attach = GAME_DSC.with(|d| {
        if d.is_some() {
            return None;
        }
        let header = Image::header(LV_COLOR_FORMAT_RGB565 as u32, GAME_W as u32, GAME_H as u32, GAME_W as u32 * 2);
        let img = Box::new(Image::new(header, pixels as *const u8, (GAME_W * GAME_H * 2) as u32));
        let p = img.raw();
        *d = Some(img);
        Some(p)
    });
    if let Some(p) = attach {
        w.game_image.src_raw(p.cast());
    }
    set_veil(Veil::Gone);

    // Redraw only on a new frame. The counter is the only thing the interface
    // reads from the emulator thread, and without this comparison LVGL would
    // recompose 480x432 even when the pixels are identical -- exactly the
    // millisecond there is none to spare.
    //
    // The 3x scaling happens HERE, on the thread that then draws it: that is
    // what removes the horizontal tear.
    if frames != LAST_FRAME.get() {
        LAST_FRAME.set(frames);
        if gearboy::present() {
            w.game_image.invalidate();
        }
    }
}

// ---------------------------------------------------------------------------
// entering and leaving
// ---------------------------------------------------------------------------

fn screen_loaded() {
    let Some(w) = WIDGETS.get() else { return };
    // The status bar goes: a Game Boy has no clock and battery above it, and
    // those 44 rows are exactly the ones the picture needs.
    topbar::set_hidden(true);
    // And the back arrow with it: the way out of this page is the menu.
    switcher::back_btn_force_hidden(true);
    // Without the status bar the volume would have nowhere to appear. The
    // player's volume pill is the answer -- same drawing, same place -- and
    // applies here for as long as the page is on screen.
    volume_overlay::allow_outside_player(true);

    if let Some((rom, title)) = PENDING.with(|p| p.take()) {
        gearboy::start(&rom, &title);
    }

    // Coming back from settings: the game was left paused on purpose and now
    // resumes where it was, so "back" from settings returns to the game rather
    // than to a frozen frame.
    if VISITING_SETTINGS.replace(false) && gearboy::running() && gearboy::paused() {
        gearboy::set_paused(false);
    }

    // The glass goes to the emulator. If it cannot be claimed (no evdev node,
    // or the simulator) the LVGL buttons remain: one finger at a time, enough
    // to try the page and not enough to play.
    grab_glass();

    LAST_FRAME.set(0);
    VEIL.set(Veil::Gone);
    set_veil(Veil::Starting);
    w.poll_timer.resume();
    w.poll_timer.ready();
    refresh_period_set(GAME_REFRESH_MS);
}

fn screen_unloaded() {
    let Some(w) = WIDGETS.get() else { return };
    w.poll_timer.pause();
    w.menu_layer.hidden(true);
    WAITING_FOR_STATE.set(false);
    w.badge.hidden(true);
    w.badge_timer.pause();

    // Release the glass first, then stop the game. The other order leaves the
    // reader writing keys into an emulator that is shutting down.
    gbinput::stop();
    FALLBACK_KEYS.set(0);

    // The image stops pointing at the frame buffer BEFORE gearboy::stop()
    // frees it. LVGL redraws whenever it likes, and a descriptor pointing at
    // freed memory is a SIGSEGV that lands half a second later somewhere else
    // entirely.
    w.game_image.src_raw(std::ptr::null());
    GAME_DSC.with(|d| *d = None);
    VEIL.set(Veil::Gone); // force set_veil() to do the work again
    set_veil(Veil::Starting);

    // On the way to settings the game is NOT stopped: it stays paused with the
    // core alive and the ROM loaded, and returning to this page resumes it.
    // The image was detached from the buffer above regardless; it reattaches
    // itself on the first frame after the return.
    if !VISITING_SETTINGS.get() {
        gearboy::stop();
    }

    refresh_period_restore();
    volume_overlay::allow_outside_player(false);
    switcher::back_btn_force_hidden(false);
    topbar::set_hidden(false);
}

/// Starts a game and opens the screen. The title comes from the database.
pub fn open(rom_path: &str, title: &str) {
    if rom_path.is_empty() {
        return;
    }
    let title: String = title.chars().take(gearboy::TITLE_MAX - 1).collect();
    PENDING.with(|p| *p = Some((rom_path.to_string(), title)));
    if let Some(s) = screen() {
        switcher::switch_screen(s);
    }
}

/// The controls' background follows the theme, so it changes with it.
fn refresh_theme() {
    if let Some(w) = WIDGETS.get() {
        w.controls_bg.style_bg_color(theme::theme().screen_bg, 0);
    }
}

pub fn init(cfg: &GuiConfig) {
    let scr = screens::GEARBOYPLAY.obj();
    let panel_h = cfg.screen_height;
    let pill_row = panel_h >= PILL_ROW_NEEDS;
    let pill_y = panel_h - PILL_BOTTOM_GAP - PILL_H;
    PILL_ROW.set(pill_row);
    PILL_Y.set(pill_y);

    // gbinput maps touches onto the display's resolution, the same surface
    // LVGL clamps its own touches to. Set before the first gbinput::start().
    let (glass_w, glass_h) = unsafe {
        let disp = lv_display_get_default();
        if disp.is_null() {
            (cfg.screen_width, panel_h)
        } else {
            (lv_display_get_horizontal_resolution(disp), lv_display_get_vertical_resolution(disp))
        }
    };
    gbinput::set_glass(glass_w, glass_h);
    println!(
        "gearboyplay: layout {}x{}, glass {glass_w}x{glass_h}, Select/Start {}",
        cfg.screen_width,
        cfg.screen_height,
        if pill_row { "below the controls" } else { "in the picture" }
    );

    scr.add_style(&STYLE_SCREEN, 0);
    scr.style_bg_color(lv::BLACK, 0);
    scr.scrollable(false);

    // Background for the controls half. This page's screen is black because
    // the game picture sits above it and any other colour would frame it;
    // below the picture there is nothing to frame, so the controls take the
    // theme's own background rather than leaving a black band on the light
    // theme.
    let controls_bg = block(scr, 0, SCREEN_TOP + GAME_H, GAME_W, panel_h - (SCREEN_TOP + GAME_H), theme::theme().screen_bg, 0);

    // What is shown until the first frame exists. Not a loading screen: it
    // lasts half a second, and is only there because an empty black rectangle
    // looks like a fault.
    let pause_veil = block(scr, 0, SCREEN_TOP, GAME_W, GAME_H, lv::rgb(24, 24, 26), 0);
    let veil_label = Obj::label(pause_veil);
    veil_label.text(&tr("gearboy_starting_the_game"));
    veil_label.long_mode(LV_LABEL_LONG_MODE_WRAP);
    veil_label.width(GAME_W - 64);
    veil_label.style_text_align(LV_TEXT_ALIGN_CENTER, 0);
    veil_label.style_text_font(font::ui18(), 0);
    veil_label.style_text_color(lv::rgb(150, 150, 155), 0);
    veil_label.center();

    let game_image = Obj::image(scr);
    game_image.pos(0, SCREEN_TOP);
    game_image.size(GAME_W, GAME_H);
    game_image.hidden(true);

    // Select and Start in the picture corners, when there is no row for them.
    // Invisible: the objects exist only for the simulator, which has no
    // touchscreen reader. The drawn row is built with the controls below.
    if !pill_row {
        pressable(scr, 0, SCREEN_TOP + CORNER_Y, CORNER_W, CORNER_H, KEY_SELECT);
        pressable(scr, GAME_W - CORNER_W, SCREEN_TOP + CORNER_Y, CORNER_W, CORNER_H, KEY_START);
    }

    // And the centre of the picture, which opens the menu. Invisible too. On
    // the simulator -- and on the device if the evdev node cannot be claimed
    // -- the glass stays with LVGL, so the menu zone must also exist as a
    // clickable object. With gbinput active it receives nothing, so it never
    // fires twice.
    let menu_zone = Obj::new_obj(scr);
    menu_zone.remove_style_all();
    menu_zone.pos(MENU_X, MENU_Y);
    menu_zone.size(MENU_W, MENU_H);
    menu_zone.clickable(true);
    menu_zone.scrollable(false);
    menu_zone.on(LV_EVENT_CLICKED, |_| menu_open());

    build_dpad(scr);

    // The eight D-pad touch cells, on top of the drawing. A, B, Select, Start
    // and the menu already have theirs: D-pad only here.
    for z in build_zones(pill_row, pill_y) {
        if z.keys & (KEY_A | KEY_B | KEY_SELECT | KEY_START | KEY_MENU) == 0 {
            pressable(scr, z.x, z.y, z.w, z.h, z.keys);
        }
    }

    build_button(scr, B_X, B_Y, "B", KEY_B);
    build_button(scr, A_X, A_Y, "A", KEY_A);

    if pill_row {
        // The legends printed on the machine, not translated.
        build_pill(scr, PILL_X0, pill_y, "SELECT", KEY_SELECT);
        build_pill(scr, PILL_X0 + PILL_W + PILL_GAP, pill_y, "START", KEY_START);
    }

    // The menu and the badge last: they are the only two things that must sit
    // above everything else on the page.
    let menu_layer = build_menu(scr, panel_h);
    let (badge, badge_icon) = build_badge(scr);

    let badge_timer = Timer::new(BADGE_SHOWN_MS, |t| {
        if let Some(w) = WIDGETS.get() {
            w.badge.hidden(true);
        }
        t.pause();
    });
    badge_timer.pause();

    let poll_timer = Timer::new(POLL_MS, |_| poll());
    poll_timer.pause();

    WIDGETS.set(Some(W { game_image, pause_veil, veil_label, controls_bg, menu_layer, badge, badge_icon, poll_timer, badge_timer }));

    scr.on(LV_EVENT_SCREEN_LOADED, |_| screen_loaded());
    scr.on(LV_EVENT_SCREEN_UNLOADED, |_| screen_unloaded());
    theme::register_refresh(refresh_theme);

    // No back swipe: while playing, a finger moving right means "run right",
    // not "leave". The way out is the menu, opened by pressing the middle of
    // the picture.
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn zones_match_the_drawing() {
        // R3 Pro II: Select/Start in the picture corners.
        let z = build_zones(false, 0);
        assert_eq!(z.len(), 13);
        assert!(z.iter().all(|z| z.keys != 0));
        let menu = z.iter().position(|z| z.keys == KEY_MENU).unwrap();
        let select = z.iter().position(|z| z.keys == KEY_SELECT).unwrap();
        assert!(menu < select);
        assert_eq!(z[select].y, CORNER_Y);
        // R1: the drawn row fits only on the taller panel.
        assert!(720 < PILL_ROW_NEEDS && 800 >= PILL_ROW_NEEDS);
        let z = build_zones(true, 800 - PILL_BOTTOM_GAP - PILL_H);
        let start = z.iter().find(|z| z.keys == KEY_START).unwrap();
        assert_eq!(start.x, PILL_X0 + PILL_W + PILL_GAP);
        assert_eq!(start.y + PILL_H, 800 - PILL_BOTTOM_GAP);
    }

    #[test]
    fn page_builds() {
        use crate::testutil::{with_lvgl, H, W as SW};
        with_lvgl(|| {
            let cfg = GuiConfig { screen_width: SW, screen_height: H, padding: 12, top_bar_height: 48, sd_root_path: "/tmp".into() };
            screens::create_all();
            init(&cfg);
            assert!(screen().is_some());
            // Not loaded: that would start the emulator and claim the glass.
            set_veil(Veil::Failed);
            assert!(WIDGETS.get().unwrap().game_image.is_hidden());
        });
    }
}
