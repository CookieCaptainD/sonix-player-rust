//! The USB DAC page (dacpage.c): the player as a sound card for a computer.
//! A switch turns the mode on, the page shows the format the host chose, and
//! a corner button decides whether the cable may charge meanwhile.

use crate::lv::{self, font, sys::*, Obj, Timer, Ui, OPA_40, OPA_COVER, OPA_TRANSP};
use crate::screens;
use crate::shell::gui::{self, GuiConfig};
use crate::shell::icons::{Icon, ICON_DAC_PAGE, ICON_ZAP, ICON_ZAP_OFF};
use crate::shell::theme::{STYLE_ICON, STYLE_TEXT, STYLE_TEXT_DIM};
use crate::shell::{confirm, pagetimer, settingsrow, switcher};
use sonix_system::audio::usbdac::{self, DacState};
use sonix_system::core::lang::tr;

#[derive(Clone, Copy)]
struct W {
    mode_switch: Obj,
    format: Obj,
    status: Obj,
    charge_glyph: Obj,
    /// The theme's colour, captured at build time.
    status_normal: lv_color_t,
}

static WIDGETS: Ui<Option<W>> = Ui::new(None);
static LAST_SERIAL: Ui<u32> = Ui::new(u32::MAX);
static LEAVING: Ui<bool> = Ui::new(false);

/// The page's screen, once built.
pub fn screen() -> Option<Obj> {
    screens::DACPAGE.get()
}

/// The numbers under the icon. Sample rate only: the driver always delivers
/// 32-bit words whatever the host negotiated, so a bit depth would always
/// read 32.
fn format_text(st: &DacState) -> String {
    if st.dsd {
        format!("DSD  {} Hz", st.sample_rate)
    } else if st.sample_rate % 1000 == 0 {
        format!("{} kHz", st.sample_rate / 1000)
    } else {
        format!("{:.1} kHz", st.sample_rate as f64 / 1000.0)
    }
}

fn refresh_charge_glyph() {
    let Some(w) = WIDGETS.get() else { return };
    // A lightning bolt when the cable may charge, the struck-through one when not.
    w.charge_glyph.src(if usbdac::charging_enabled() { &ICON_ZAP } else { &ICON_ZAP_OFF });
}

fn refresh() {
    let Some(w) = WIDGETS.get() else { return };
    let st = usbdac::state();

    // The switch follows the mode rather than the finger: a start that failed
    // must not leave the toggle sitting in the on position.
    w.mode_switch.set_state(LV_STATE_CHECKED, st.active || st.starting);

    // Dimmed when the mode is off, but never disabled: a disabled LVGL object
    // receives no presses, and the button should explain itself instead.
    w.charge_glyph.style_opa(if st.active { OPA_COVER } else { OPA_40 }, 0);
    refresh_charge_glyph();

    // Set, never removed: removing local styles drops width, font and
    // alignment along with the colour.
    w.status.style_text_color(w.status_normal, 0);

    let status = if !st.error.is_empty() {
        w.status.style_text_color(lv::rgb(224, 27, 36), 0);
        st.error.clone()
    } else if st.starting {
        tr("dac_turning_on_2")
    } else if !st.active {
        tr("dac_note")
    } else if !st.streaming {
        tr("dac_waiting")
    } else {
        w.format.text(&format_text(&st));
        w.status.text(&tr("dac_playing"));
        return;
    };
    w.format.text("");
    w.status.text(&status);
}

fn poll() {
    if !screens::DACPAGE.is(lv::screen_active()) {
        return;
    }
    let now = usbdac::serial();
    if now == LAST_SERIAL.get() {
        return;
    }
    LAST_SERIAL.set(now);
    refresh();
}

/// Applies whatever the switch currently says.
fn apply_mode_from_switch() {
    let Some(w) = WIDGETS.get() else { return };
    if w.mode_switch.checked() {
        usbdac::start(); // a failure lands in the state, and refresh() shows it
    } else {
        usbdac::stop();
    }
    LAST_SERIAL.set(u32::MAX);
    refresh();
}

/// Leaves for real. Deferred by one turn of the event loop: this runs from
/// inside the confirmation's own handler, and navigating out from under a
/// dialog that is still closing leaves the screen change undone.
fn really_leave() {
    usbdac::stop();
    LAST_SERIAL.set(u32::MAX);
    refresh();
    LEAVING.set(true);
    lv::async_call(|| {
        switcher::back();
        LEAVING.set(false);
    });
}

/// The chevron and the swipe both come through here; true means "stay put".
/// DAC mode is not something to wander out of by accident with a computer
/// streaming through the cable. Once it is off back works as anywhere else.
fn back_guard() -> bool {
    if LEAVING.get() || !usbdac::is_active() {
        return false;
    }
    confirm::show(
        Some("dac_leave_dac_mode"),
        Some("dac_leave_confirm_note"),
        Some("leave"),
        Some(Box::new(really_leave)),
    );
    true
}

fn charge_cb() {
    if !usbdac::is_active() {
        gui::notify_popup("dac_turn_dac_mode_on_first");
        return;
    }
    // Written to the config, so a player set never to charge in DAC mode stays
    // that way across reboots.
    let now_on = !usbdac::charging_enabled();
    usbdac::set_charging(now_on);
    refresh_charge_glyph();
    // The two glyphs differ by one thin stroke, not enough to tell a state
    // change from a button that did nothing: say it in words as well.
    gui::notify_popup(if now_on { "dac_usb_charging_on" } else { "dac_usb_charging_off" });
}

/// Whether the page holds the cable: DAC mode on and the page in front.
pub fn is_holding() -> bool {
    usbdac::is_active() && screens::DACPAGE.is(lv::screen_active())
}

/// Same shape as the corner buttons on the music page.
fn corner_button(scr: Obj, cfg: &GuiConfig, slot: i32, glyph: &'static Icon) -> (Obj, Obj) {
    let b = Obj::button(scr);
    b.size(56, 56);
    b.style_bg_opa(OPA_TRANSP, 0);
    b.style_border_width(0, 0);
    b.style_shadow_width(0, 0);
    b.style_pad_all(0, 0);
    b.align(LV_ALIGN_TOP_RIGHT, -cfg.padding - slot * (56 + 6), cfg.padding + cfg.top_bar_height);
    let i = Obj::image(b);
    i.src(glyph);
    i.add_style(&STYLE_ICON, 0);
    i.center();
    (b, i)
}

fn label(container: Obj, f: lv::Font, dim: bool, margin: i32) -> Obj {
    let l = Obj::label(container);
    l.width(lv::pct(100));
    l.long_mode(LV_LABEL_LONG_MODE_WRAP);
    // The theme's own text style, not the inherited default, which is black
    // and so invisible on the dark theme.
    l.add_style(if dim { &STYLE_TEXT_DIM } else { &STYLE_TEXT }, 0);
    l.style_text_align(LV_TEXT_ALIGN_CENTER, 0);
    l.style_text_font(f, 0);
    l.style_margin_top(margin, 0);
    l.text("");
    l
}

pub fn init(cfg: &GuiConfig) {
    let scr = screens::DACPAGE.obj();
    let container = settingsrow::page(scr, cfg, "dac");

    // The mode is a switch, not a side effect of arriving: the page can be
    // looked at without the cable being taken over the moment it opens. The
    // stored switch, not the event target, is read: the target of a
    // VALUE_CHANGED can be the row depending on how it was built.
    let (mode_row, mode_switch) = settingsrow::toggle(container, "dac_mode", |_| apply_mode_from_switch());
    // The whole row toggles, not just the switch: a 68x36 switch at the edge
    // of the screen is a small target.
    mode_row.clickable(true);
    mode_row.on(LV_EVENT_CLICKED, move |_| {
        mode_switch.set_state(LV_STATE_CHECKED, !mode_switch.checked());
        apply_mode_from_switch();
    });

    // Straight into the flex flow with no alignment of its own: an aligned
    // object leaves the flow, takes no space and would overlap the row above.
    let big = Obj::image(container);
    big.src(&ICON_DAC_PAGE);
    big.style_margin_top(40, 0);

    let format = label(container, font::ui24_bold(), false, 20);
    let status = label(container, font::ui22(), true, 10);
    let status_normal = unsafe { lv_obj_get_style_text_color(status.raw(), LV_PART_MAIN) };

    let (charge_btn, charge_glyph) = corner_button(scr, cfg, 0, &ICON_ZAP);
    charge_btn.on(LV_EVENT_CLICKED, |_| charge_cb());
    // The settings container spans the whole screen and is built before this
    // button reaches the front, so the button is brought forward to stay
    // reachable.
    charge_btn.move_foreground();
    charge_glyph.style_opa(OPA_40, 0);

    WIDGETS.set(Some(W { mode_switch, format, status, charge_glyph, status_normal }));
    refresh_charge_glyph();

    scr.on(LV_EVENT_SCREEN_LOADED, |_| {
        LAST_SERIAL.set(u32::MAX);
        refresh();
    });
    switcher::set_back_guard(Some(scr), back_guard);

    let t = Timer::new(500, |_| poll());
    pagetimer::bind(t, scr, None);
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn format_texts() {
        let mut st = DacState { sample_rate: 48000, ..usbdac::state() };
        st.dsd = false;
        assert_eq!(format_text(&st), "48 kHz");
        st.sample_rate = 44100;
        assert_eq!(format_text(&st), "44.1 kHz");
        st.dsd = true;
        st.sample_rate = 2822400;
        assert_eq!(format_text(&st), "DSD  2822400 Hz");
    }

    #[test]
    fn page_builds_and_loads() {
        use crate::testutil::{with_lvgl, H, W as SW};
        with_lvgl(|| {
            let cfg = GuiConfig { screen_width: SW, screen_height: H, padding: 12, top_bar_height: 48, sd_root_path: "/tmp".into() };
            screens::create_all();
            confirm::init(&cfg);
            init(&cfg);
            let s = screen().unwrap();
            s.send_event(LV_EVENT_SCREEN_LOADED, std::ptr::null_mut());
            assert!(!is_holding());
        });
    }
}
