//! The power menu (powermenu.c): what a long press on the power key brings
//! up. Shut down, restart, or back out; a short press still just toggles the
//! screen.
//!
//! iOS-style: two slide-to-confirm pills over a near-opaque black veil, and a
//! round cancel button that turns red under the finger. Sliding is the point:
//! powering off a music player in a pocket must take a deliberate gesture,
//! not a stray tap.

use crate::library::browser;
use crate::lv::{self, font, sys::*, Image, Obj, Ui, OPA_20, OPA_30, OPA_40, OPA_80, OPA_COVER, OPA_TRANSP, RADIUS_CIRCLE};
use crate::shell::gui::{self, GuiConfig};
use crate::shell::icons::{ICON_CLOSE, ICON_POWER_OFF, ICON_REBOOT};
use sonix_system::core::lang::tr;
use sonix_system::device::{clock, power, system};
use sonix_system::log_info;
use sonix_system::playback::device_state;
use sonix_system::remote::dlna;
use sonix_system::streaming::{podcastcache, qobuzcache, radio, tidalcache};

const SLIDE_WIDTH: i32 = 380;
const SLIDE_HEIGHT: i32 = 76;
const SLIDE_KNOB: i32 = 64;
/// How far along (percent of the track) the knob has to be on release.
const SLIDE_COMMIT_PCT: i32 = 88;
const CANCEL_SIZE: i32 = 76;
const RED: lv_color_t = lv::rgb(224, 27, 36);
/// A fixed blue, deliberately not the accent: with an accent set to red or
/// orange the two slides could not be told apart at a glance.
const BLUE: lv_color_t = lv::rgb(0, 122, 255);

#[derive(Clone, Copy)]
struct Slide {
    slider: Obj,
    knob_icon: Obj,
    /// The real bitmap width: the two action icons are 56 px.
    knob_icon_w: i32,
    label: Obj,
    action: fn(),
}

static PANEL: Ui<Option<Obj>> = Ui::new(None);
static SLIDES: Ui<[Option<Slide>; 2]> = Ui::new([None, None]);

pub fn is_open() -> bool {
    PANEL.get().is_some_and(|p| !p.is_hidden())
}

pub fn show() {
    let Some(panel) = PANEL.get() else { return };
    for s in SLIDES.get().into_iter().flatten() {
        slide_reset(&s);
    }
    panel.hidden(false);
    panel.move_foreground();
    power::hold_screen_on(true);
}

fn hide() {
    if let Some(p) = PANEL.get() {
        p.hidden(true);
    }
    power::hold_screen_on(false);
    power::notify_activity();
}

/// Safe to call from the input thread: the panel is raised on the UI thread
/// rather than from underneath it.
pub fn request_show() {
    gui::post(show);
}

// Both actions flush first: the settings file and the thumbnail cache are
// written lazily, and a DAP that loses them on every shutdown would be worse
// than one that takes an extra moment to stop.
fn do_power_off() {
    log_info!("power: shutting down");
    browser::state_flush();
    power::shutdown();
}

fn do_reboot() {
    log_info!("power: rebooting");
    device_state::remember_flush();
    browser::state_flush();
    clock::shutdown();
    radio::store_close();
    qobuzcache::clear_on_exit();
    tidalcache::clear_on_exit();
    podcastcache::clear_on_exit();
    dlna::clear_on_exit();
    power::screen_off(); // instant feedback, as on shutdown
    system::storage_release_for_shutdown();
    unsafe { libc::sync() };
    // Through init, the same way down as power::shutdown: reboot(2) from here
    // would skip init's hooks, leaving daemons running and nothing remounted
    // read-only. The syscall stays as the last resort, on the same 8 s guard,
    // for a firmware whose init never gets there.
    let _ = std::process::Command::new("sh").args(["-c", "reboot"]).status();
    std::thread::sleep(std::time::Duration::from_secs(8));
    unsafe { libc::reboot(libc::RB_AUTOBOOT) };
}

/// The knob's centre in pill coordinates. The slider is SLIDE_HEIGHT narrower
/// than the pill and centred in it, and LVGL runs the knob's centre from
/// slider edge to slider edge, so it travels [H/2, W - H/2]: always inside.
fn knob_center(value: i32) -> i32 {
    SLIDE_HEIGHT / 2 + (SLIDE_WIDTH - SLIDE_HEIGHT) * value / 100
}

/// The hint fades as the knob approaches, like the real thing.
fn hint_opa(value: i32) -> lv_opa_t {
    (OPA_COVER as i32 - OPA_COVER as i32 * value / 100) as lv_opa_t
}

/// Keeps the icon riding on the knob, which LVGL draws at a position derived
/// from the value: the icon mirrors that maths.
fn slide_track_knob(s: &Slide) {
    let v = s.slider.get_slider_value();
    s.knob_icon.align(LV_ALIGN_LEFT_MID, knob_center(v) - s.knob_icon_w / 2, 0);
    s.label.style_opa(hint_opa(v), 0);
}

fn slide_reset(s: &Slide) {
    s.slider.slider_value(0, false);
    slide_track_knob(s);
}

fn slide(i: usize) -> Option<Slide> {
    SLIDES.get()[i]
}

/// One pill: a rounded container carrying the hint, with a transparent slider
/// half a knob narrower on each side, which keeps the disc inside the pill.
fn make_slide(parent: Obj, i: usize, icon: &'static Image, tint: lv_color_t, text: &str, action: fn()) {
    // Translucent white over the page, like iOS.
    let pill = Obj::new_obj(parent);
    pill.size(SLIDE_WIDTH, SLIDE_HEIGHT);
    pill.style_radius(RADIUS_CIRCLE, 0);
    pill.style_bg_color(lv::WHITE, 0);
    pill.style_bg_opa(OPA_20, 0);
    pill.style_border_width(0, 0);
    pill.style_pad_all(0, 0);
    pill.scrollable(false);

    let label = Obj::label(pill);
    label.text(&tr(text));
    label.style_text_font(font::ui24(), 0);
    label.style_text_color(lv::WHITE, 0);
    label.center();

    // Invisible track, white disc knob.
    let slider = Obj::slider(pill);
    slider.size(SLIDE_WIDTH - SLIDE_HEIGHT, SLIDE_HEIGHT);
    slider.center();
    slider.slider_range(0, 100);
    slider.slider_value(0, false);
    // Zero padding, or the theme's insets shift the knob's travel and the
    // icon riding it ends up off the disc's centre.
    slider.style_pad_all(0, LV_PART_MAIN);
    slider.style_bg_opa(OPA_TRANSP, LV_PART_MAIN);
    slider.style_bg_opa(OPA_TRANSP, LV_PART_INDICATOR);
    slider.style_radius(RADIUS_CIRCLE, LV_PART_KNOB);
    slider.style_bg_color(lv::WHITE, LV_PART_KNOB);
    slider.style_bg_opa(OPA_COVER, LV_PART_KNOB);
    slider.style_pad_all((SLIDE_KNOB - SLIDE_HEIGHT) / 2, LV_PART_KNOB);
    slider.style_shadow_width(10, LV_PART_KNOB);
    slider.style_shadow_opa(OPA_40, LV_PART_KNOB);
    slider.style_shadow_color(lv::BLACK, LV_PART_KNOB);
    // Drag only, never tap: a plain slider jumps to wherever the finger
    // presses, so one tap near the far end would pass the threshold. With
    // ADV_HITTEST it only answers a press that begins on the knob; the
    // extended area applies to the knob's hit-test, so it stays easy to grab.
    slider.add_flag(LV_OBJ_FLAG_ADV_HITTEST);
    slider.ext_click_area(SLIDE_HEIGHT / 2);

    slider.on(LV_EVENT_VALUE_CHANGED, move |_| {
        if let Some(s) = slide(i) {
            slide_track_knob(&s);
        }
    });
    let release = move |_| {
        let Some(s) = slide(i) else { return };
        if s.slider.get_slider_value() >= SLIDE_COMMIT_PCT {
            (s.action)();
        } else {
            slide_reset(&s); // not far enough: snap home
        }
    };
    slider.on(LV_EVENT_RELEASED, release);
    slider.on(LV_EVENT_PRESS_LOST, release);

    // The icon rides the knob in the pill's space (a knob holds no children).
    let knob_icon = Obj::image(pill);
    knob_icon.src(icon);
    // A touch smaller than the 56 px bitmap, so the disc keeps a clear rim;
    // scaling is about the centre, so the centring maths is unaffected.
    knob_icon.image_scale(200);
    knob_icon.style_image_recolor(tint, 0);
    knob_icon.style_image_recolor_opa(OPA_COVER, 0);
    knob_icon.ignore_layout(true);

    let s = Slide { slider, knob_icon, knob_icon_w: icon.width(), label, action };
    let mut all = SLIDES.get();
    all[i] = Some(s);
    SLIDES.set(all);
    slide_track_knob(&s);
}

/// No screen of its own: a panel on the top layer.
pub fn screen() -> Option<Obj> {
    None
}

pub fn init(cfg: &GuiConfig) {
    let panel = Obj::new_obj(lv::layer_top());
    panel.size(cfg.screen_width, cfg.screen_height);
    panel.align(LV_ALIGN_TOP_LEFT, 0, 0);
    // Nearly opaque: the page underneath is still just visible, but the menu
    // clearly owns the screen.
    panel.style_bg_color(lv::BLACK, 0);
    panel.style_bg_opa(OPA_80, 0);
    panel.style_border_width(0, 0);
    panel.style_radius(0, 0);
    panel.style_pad_all(0, 0);
    panel.scrollable(false);
    panel.hidden(true);

    // The two pills in the upper third, like the real thing.
    let pills = Obj::new_obj(panel);
    pills.size(lv::pct(100), lv::SIZE_CONTENT);
    pills.align(LV_ALIGN_TOP_MID, 0, cfg.top_bar_height + 70);
    pills.style_bg_opa(0, 0);
    pills.style_border_width(0, 0);
    pills.style_pad_all(0, 0);
    pills.style_pad_gap(26, 0);
    pills.scrollable(false);
    pills.flex_flow(LV_FLEX_FLOW_COLUMN);
    pills.flex_align(LV_FLEX_ALIGN_START, LV_FLEX_ALIGN_CENTER, LV_FLEX_ALIGN_CENTER);
    make_slide(pills, 0, &ICON_POWER_OFF, RED, "powermenu_slide_to_power_off", do_power_off);
    make_slide(pills, 1, &ICON_REBOOT, BLUE, "powermenu_slide_to_restart", do_reboot);

    // Cancel: round, bottom centre, red under the finger, label underneath.
    let cancel = Obj::button(panel);
    cancel.size(CANCEL_SIZE, CANCEL_SIZE);
    cancel.align(LV_ALIGN_BOTTOM_MID, 0, -84);
    cancel.style_radius(RADIUS_CIRCLE, 0);
    cancel.style_bg_color(lv::WHITE, 0);
    cancel.style_bg_opa(OPA_30, 0);
    cancel.style_bg_color(RED, LV_STATE_PRESSED);
    cancel.style_bg_opa(OPA_COVER, LV_STATE_PRESSED);
    cancel.style_border_width(0, 0);
    cancel.style_shadow_width(0, 0);
    cancel.on(LV_EVENT_CLICKED, |_| hide());
    let ci = Obj::image(cancel);
    ci.src(&ICON_CLOSE);
    ci.style_image_recolor(lv::WHITE, 0);
    ci.style_image_recolor_opa(OPA_COVER, 0);
    ci.center();

    let cl = Obj::label(panel);
    cl.text(&tr("cancel"));
    cl.style_text_font(font::ui24(), 0);
    cl.style_text_color(lv::WHITE, 0);
    cl.align(LV_ALIGN_BOTTOM_MID, 0, -44);

    PANEL.set(Some(panel));
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn knob_stays_inside_the_pill() {
        assert_eq!(knob_center(0), SLIDE_HEIGHT / 2);
        assert_eq!(knob_center(100), SLIDE_WIDTH - SLIDE_HEIGHT / 2);
        assert_eq!(hint_opa(0), OPA_COVER);
        assert_eq!(hint_opa(100), 0);
    }

    #[test]
    fn menu_builds_shows_and_cancels() {
        use crate::testutil::{with_lvgl, H, W};
        with_lvgl(|| {
            let cfg = GuiConfig { screen_width: W, screen_height: H, padding: 12, top_bar_height: 48, sd_root_path: "/tmp".into() };
            init(&cfg);
            assert!(!is_open());
            show();
            assert!(is_open());
            lv::screen_active().send_event(LV_EVENT_SCREEN_LOADED, std::ptr::null_mut());
            hide();
            assert!(!is_open());
            if let Some(p) = PANEL.replace(None) {
                p.delete();
            }
            SLIDES.set([None, None]);
        });
    }
}
