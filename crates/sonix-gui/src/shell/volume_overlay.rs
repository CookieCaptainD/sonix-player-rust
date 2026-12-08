//! The volume pill (volume_overlay.c), GNOME's OSD look: icon, number and a
//! real slider that takes the finger while the pill is up. It follows the
//! theme: a fixed dark pill would be the only black thing on a light screen.

use super::confirm;
use super::gui::{GuiConfig, VOLUME_WARN_COLOR, VOLUME_WARN_PERCENT};
use super::icons::{ICON_VOLUME_HIGH, ICON_VOLUME_LOW, ICON_VOLUME_MUTE};
use super::theme;
use crate::lv::{self, font, sys::*, Obj, Timer, Ui, OPA_20, OPA_30, OPA_90, OPA_COVER, OPA_TRANSP, RADIUS_CIRCLE};
use crate::nowplaying::player;
use crate::settings::screensaver;
use sonix_system::audio::alsa_controls as alsa;

const WIDTH: i32 = 340;
const HEIGHT: i32 = 72;
const TOP_Y: i32 = 96; // clear of the artwork
const HIDE_MS: u32 = 1600;
const VOLUME_LOW_PERCENT: i32 = 1;
const VOLUME_HIGH_PERCENT: i32 = 55;

#[derive(Clone, Copy)]
struct Parts {
    /// Invisible, full-screen, taking no input: taps elsewhere go through.
    veil: Obj,
    pill: Obj,
    icon: Obj,
    slider: Obj,
    label: Obj,
    timer: Timer,
}

static PARTS: Ui<Option<Parts>> = Ui::new(None);
/// What the pill shows, for a theme switch to recolour the number.
static SHOWN: Ui<i32> = Ui::new(0);
static OUTSIDE_PLAYER: Ui<bool> = Ui::new(false);

/// Always set, never cleared: cleared it drops to LVGL's default black.
fn label_color(p: &Parts, percent: i32) {
    let c = if percent > VOLUME_WARN_PERCENT { VOLUME_WARN_COLOR } else { theme::theme().text_primary };
    p.label.style_text_color(c, 0);
}

fn apply_theme() {
    let Some(p) = PARTS.get() else { return };
    let t = theme::theme();
    p.pill.style_bg_color(t.panel, 0);
    p.pill.style_bg_opa(OPA_90, 0);
    p.icon.tint(t.text_primary);
    label_color(&p, SHOWN.get());
    // The groove: the text colour, faint, reads on either background.
    p.slider.style_bg_color(t.text_primary, LV_PART_MAIN);
    p.slider.style_bg_opa(OPA_20, LV_PART_MAIN);
    p.slider.style_bg_color(t.accent, LV_PART_INDICATOR);
    theme::apply_slider_knob(Some(p.slider));
}

fn set_icon_for(p: &Parts, percent: i32) {
    let i = if percent < VOLUME_LOW_PERCENT {
        &ICON_VOLUME_MUTE
    } else if percent < VOLUME_HIGH_PERCENT {
        &ICON_VOLUME_LOW
    } else {
        &ICON_VOLUME_HIGH
    };
    p.icon.src(&**i);
}

fn show_level(p: &Parts, percent: i32) {
    set_icon_for(p, percent);
    SHOWN.set(percent);
    p.label.text(&percent.to_string());
    label_color(p, percent);
    p.timer.reset();
    p.timer.resume();
}

/// The finger moved the slider: applied, and what the output really is at
/// shown (line out holds a fixed level). If the user tries to go above the
/// configured safety limit, ask for explicit confirmation before allowing it.
fn slider_changed() {
    let Some(p) = PARTS.get() else { return };
    let percent = p.slider.get_slider_value();

    let out = alsa::volume_profile_output();
    let ceiling = alsa::volume_limit_configured_ceiling(out);
    if alsa::volume_limit_enabled() && ceiling < 100 && percent > ceiling && !alsa::volume_limit_override_active(out) {
        // Hold at the limit until the user explicitly confirms going above it.
        alsa::set_volume_percent(ceiling);
        let actual = alsa::volume_percent();
        p.slider.slider_value(actual, false);
        show_level(&p, actual);
        confirm::show(
            Some("volume_limit_confirm_title"),
            Some("volume_limit_confirm_note"),
            Some("allow"),
            Some(Box::new(move || {
                let out = alsa::volume_profile_output();
                alsa::set_volume_limit_override_above(out, true);
                alsa::set_volume_percent(percent);
                if let Some(p) = PARTS.get() {
                    let actual = alsa::volume_percent();
                    p.slider.slider_value(actual, false);
                    show_level(&p, actual);
                }
            })),
        );
        return;
    }

    alsa::set_volume_percent(percent);
    let actual = alsa::volume_percent();
    p.slider.slider_value(actual, false);
    show_level(&p, actual);
}

/// Pages that want the pill without the player open.
pub fn allow_outside_player(allow: bool) {
    OUTSIDE_PLAYER.set(allow);
}

/// Over the player, an allowed page or the screensaver (no status bar there,
/// and the keys are what is being touched).
pub fn show(percent: i32) {
    let Some(p) = PARTS.get() else { return };
    if !(player::sheet_is_open() || OUTSIDE_PLAYER.get() || screensaver::is_visible()) {
        return;
    }
    let percent = percent.clamp(0, 100);
    SHOWN.set(percent);
    // The palette read each time, so a theme change shows without a restart.
    apply_theme();
    // Never yank the knob out from under a finger.
    if !p.slider.has_state(LV_STATE_PRESSED) {
        p.slider.slider_value(percent, false);
    }
    p.veil.hidden(false);
    p.veil.move_foreground();
    // Every key press pushes the dismissal back.
    show_level(&p, percent);
}

pub fn init(_cfg: &GuiConfig) {
    let veil = Obj::new_obj(lv::layer_top());
    veil.size(lv::pct(100), lv::pct(100));
    veil.pos(0, 0);
    veil.style_bg_opa(OPA_TRANSP, 0);
    veil.style_border_width(0, 0);
    veil.style_pad_all(0, 0);
    veil.scrollable(false);
    veil.clickable(false);
    veil.hidden(true);

    let pill = Obj::new_obj(veil);
    pill.size(WIDTH, HEIGHT);
    pill.align(LV_ALIGN_TOP_MID, 0, TOP_Y);
    pill.style_radius(HEIGHT / 2, 0);
    pill.style_border_width(0, 0);
    pill.style_shadow_width(0, 0);
    pill.style_pad_hor(22, 0);
    pill.style_pad_ver(0, 0);
    pill.style_pad_gap(16, 0);
    pill.scrollable(false);
    pill.event_bubble(false);
    pill.flex_flow(LV_FLEX_FLOW_ROW);
    pill.flex_align(LV_FLEX_ALIGN_START, LV_FLEX_ALIGN_CENTER, LV_FLEX_ALIGN_CENTER);

    let icon = Obj::image(pill);
    icon.src(&*ICON_VOLUME_HIGH);
    let label = Obj::label(pill);
    label.text("0");
    label.style_text_font(font::ui24(), 0);
    label.width(42);
    label.style_text_align(LV_TEXT_ALIGN_CENTER, 0);

    let s = Obj::slider(pill);
    s.height(10);
    s.flex_grow(1);
    s.slider_range(0, 100);
    s.style_radius(RADIUS_CIRCLE, LV_PART_MAIN);
    s.style_radius(RADIUS_CIRCLE, LV_PART_INDICATOR);
    s.style_bg_opa(OPA_COVER, LV_PART_INDICATOR);
    s.style_radius(RADIUS_CIRCLE, LV_PART_KNOB);
    s.style_bg_color(lv::WHITE, LV_PART_KNOB);
    s.style_bg_opa(OPA_COVER, LV_PART_KNOB);
    s.style_pad_all(7, LV_PART_KNOB);
    s.style_shadow_width(6, LV_PART_KNOB);
    s.style_shadow_opa(OPA_30, LV_PART_KNOB);
    s.style_shadow_color(lv::BLACK, LV_PART_KNOB);
    // A slim trough is a hard target: the pill's whole height to land on.
    s.ext_click_area((HEIGHT - 6) / 2);
    s.on(LV_EVENT_VALUE_CHANGED, |_| slider_changed());

    let timer = Timer::new(HIDE_MS, |t| {
        let Some(p) = PARTS.get() else { return };
        // Never mid-drag.
        if p.slider.has_state(LV_STATE_PRESSED) {
            t.reset();
            return;
        }
        p.veil.hidden(true);
        t.pause();
    });
    timer.pause();
    PARTS.set(Some(Parts { veil, pill, icon, slider: s, label, timer }));
    apply_theme();
    theme::register_refresh(apply_theme);
}
