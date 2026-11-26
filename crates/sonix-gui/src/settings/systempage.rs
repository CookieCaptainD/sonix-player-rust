//! The system page (systempage.c): everything about the device itself rather
//! than how it sounds or looks -- the information page, firmware update and
//! factory reset. The headset controls are under Settings > More: this page is
//! entered twice a year, which has nothing to do with changing headphones.

use crate::lv::{self, font, sys::*, Obj, Ui, OPA_40, RADIUS_CIRCLE};
use crate::screens;
use crate::settings::fwupdate;
use crate::shell::confirm;
use crate::shell::gui::{self, GuiConfig};
use crate::shell::settingsrow;
use crate::shell::switcher;
use crate::shell::theme::{self, STYLE_CARD, STYLE_TEXT, STYLE_TEXT_DIM};
use sonix_system::core::config;
use sonix_system::core::lang::{tr, trf};
use sonix_system::device::{factoryreset, sysinfo, system};

// ---------------------------------------------------------------------------
// The thank-you on the system version row and its tap counter.
// ---------------------------------------------------------------------------
fn easteregg_attach(row: Obj) {
    crate::shell::easteregg::attach(Some(row));
}
fn easteregg_reset() {
    crate::shell::easteregg::reset();
}

/// Below this charge, and not charging, an update is refused.
const FIRMWARE_MIN_BATTERY_PERCENT: i32 = 30;
/// The Adwaita red.
const BAR_RED: lv_color_t = lv::rgb(224, 27, 36);
/// Below this share of free space the bar turns red.
const SD_LOW_PERCENT: u64 = 10;
/// As on Android: the build number tapped five times shows the developer
/// options. Not security, just a page that serves two people kept out of
/// everyone else's way.
const DEVOPTIONS_TAPS: i32 = 5;
/// The tap from which the remaining count is announced; nothing before it,
/// or there would be no discovery left.
const DEVOPTIONS_HINT_FROM: i32 = 3;

const EM_DASH: &str = "\u{2014}";

static SD_VALUE: Ui<Option<Obj>> = Ui::new(None);
static SD_BAR: Ui<Option<Obj>> = Ui::new(None);
static BUILD_TAPS: Ui<i32> = Ui::new(0);

pub fn screen() -> Option<Obj> {
    screens::SYSTEMPAGE.get()
}

/// The information page.
pub fn sysinfo_screen() -> Option<Obj> {
    screens::SYSINFO.get()
}

/// Whether the developer options have been unlocked; settings.c asks this to
/// decide whether to show the entry.
pub fn devoptions_unlocked() -> bool {
    config::main().get_int("system", "devoptions_unlocked", 0) != 0
}

/// The level from "!!" or "57": an unreadable gauge (the host, a firmware
/// naming the node differently) must not block an update, so it counts as 100.
fn battery_percent(text: &str) -> i32 {
    if text.starts_with(|c: char| c.is_ascii_digit()) {
        text.chars().take_while(char::is_ascii_digit).collect::<String>().parse().unwrap_or(100)
    } else {
        100
    }
}

/// Charge check first, like the stock player: an update that loses power
/// halfway leaves a half-written kernel, the one failure here the UI cannot undo.
fn firmware_clicked() {
    let percent = battery_percent(&system::read_battery_percent());
    if percent < FIRMWARE_MIN_BATTERY_PERCENT && !system::read_battery_charging() {
        gui::popup_show("system_battery_warning");
        return;
    }
    fwupdate::show();
}

/// Two confirmations in a row, like iOS and Android: the second only appears
/// after the first has closed, so they cannot be tapped through by accident.
fn factory_clicked() {
    confirm::show(
        Some("system_factory_reset"),
        Some("system_reset_confirm"),
        Some("system_continue"),
        Some(Box::new(|| {
            confirm::show(
                Some("system_are_you_sure"),
                Some("system_reset_confirm_note"),
                Some("system_reset_2"),
                // Point of no return: it reboots.
                Some(Box::new(factoryreset::run)),
            )
        })),
    );
}

/// Red once free space is at or below the threshold. Integer and multiplied
/// rather than divided, so the borderline cases are not lost.
fn sd_low(free: u64, total: u64) -> bool {
    free.saturating_mul(100) <= total.saturating_mul(SD_LOW_PERCENT)
}

fn sd_refresh() {
    let (Some(value), Some(bar)) = (SD_VALUE.get(), SD_BAR.get()) else { return };
    let usage = system::sd_root().and_then(|r| sysinfo::sd_usage(&r));
    let Some(u) = usage else {
        value.text(&tr("system_no_card"));
        bar.hidden(true);
        return;
    };
    let (used, total) = (sysinfo::format_size(u.used), sysinfo::format_size(u.total));
    // A read-only card is worth saying here rather than leaving it to be
    // discovered as five features that quietly do nothing.
    if system::sd_writable() {
        value.text(&format!("{used} / {total}"));
    } else {
        value.text(&format!("{used} / {total}  ({})", tr("system_read_only")));
    }
    bar.hidden(false);
    bar.bar_value(u.used_percent, false);
    bar.style_bg_color(if sd_low(u.free, u.total) { BAR_RED } else { theme::theme().accent }, LV_PART_INDICATOR);
}

fn build_tapped() {
    if devoptions_unlocked() {
        gui::popup_show("system_devoptions_already_on");
        return;
    }
    let taps = BUILD_TAPS.get() + 1;
    BUILD_TAPS.set(taps);
    let missing = DEVOPTIONS_TAPS - taps;
    if missing > 0 {
        if taps >= DEVOPTIONS_HINT_FROM {
            gui::popup_show(&trf("system_devoptions_countdown", &[&missing]));
        }
        return;
    }
    {
        let mut c = config::main();
        c.set_int("system", "devoptions_unlocked", 1);
        c.save();
    }
    BUILD_TAPS.set(0);
    // The main settings page shows the entry from now on.
    crate::settings::settings::refresh_devoptions();
    gui::popup_show("system_devoptions_on");
}

/// A row with the name on the left and the value on the right, not
/// clickable: information, not a command.
fn info_row(parent: Obj, name: &str, value: &str) -> Obj {
    let (row, v) = settingsrow::add(parent, name, true, |_| {});
    row.clickable(false);
    if let Some(v) = v {
        v.text(if value.is_empty() { EM_DASH } else { value });
    }
    row
}

fn build_sysinfo_page(cfg: &GuiConfig) {
    let screen = screens::SYSINFO.get().unwrap_or_else(|| {
        let s = Obj::screen();
        screens::SYSINFO.set(Some(s));
        s
    });
    let container = settingsrow::page(screen, cfg, "system_about");

    // From system-info.json, the one place that knows which player this is;
    // a device name and a part number read the same in every language.
    let v = sysinfo::versions();
    info_row(container, "system_device", &v.device_name);
    info_row(container, "dac", &v.dac_info);
    // From the SoC efuse: the number printed on the box.
    info_row(container, "system_serial_number", sysinfo::serial_number());

    // The card: value on the right, bar underneath.
    let card = Obj::new_obj(container);
    card.width(lv::pct(100));
    card.height(116);
    card.add_style(&STYLE_CARD, 0);
    card.style_radius(12, 0);
    card.style_border_width(0, 0);
    card.style_shadow_width(0, 0);
    card.style_pad_hor(20, 0);
    card.style_pad_ver(16, 0);
    card.scrollable(false);
    card.clickable(false);

    let name = Obj::label(card);
    name.text(&tr("system_sd_card"));
    name.add_style(&STYLE_TEXT, 0);
    name.style_text_font(font::ui24(), 0);
    name.align(LV_ALIGN_TOP_LEFT, 0, 0);

    let value = Obj::label(card);
    value.add_style(&STYLE_TEXT_DIM, 0);
    value.style_text_font(font::ui20(), 0);
    value.align(LV_ALIGN_TOP_RIGHT, 0, 0);
    value.text("");
    SD_VALUE.set(Some(value));

    let bar = Obj::bar(card);
    bar.width(lv::pct(100));
    bar.height(10);
    bar.align(LV_ALIGN_BOTTOM_MID, 0, 0);
    bar.bar_range(0, 100);
    bar.style_radius(RADIUS_CIRCLE, LV_PART_MAIN);
    bar.style_bg_color(theme::theme().text_secondary, LV_PART_MAIN);
    bar.style_bg_opa(OPA_40, LV_PART_MAIN);
    bar.style_radius(RADIUS_CIRCLE, LV_PART_INDICATOR);
    bar.style_bg_color(theme::theme().accent, LV_PART_INDICATOR);
    SD_BAR.set(Some(bar));

    // The system version carries the thank-you, so it stays clickable.
    let os_row = info_row(container, "system_operating_system_version", &v.os_version);
    os_row.clickable(true);
    easteregg_attach(os_row);

    // Five taps reveal the developer options.
    let (_, build_value) = settingsrow::add(container, "system_build_number", true, |_| build_tapped());
    if let Some(b) = build_value {
        b.text(if v.build_version.is_empty() { EM_DASH } else { &v.build_version });
    }

    // Card usage changes while the player runs: re-read on every opening,
    // and the tap counters start over.
    screen.on(LV_EVENT_SCREEN_LOADED, |_| {
        sd_refresh();
        BUILD_TAPS.set(0);
        easteregg_reset();
    });
    switcher::attach_back_gesture(Some(screen));
    // The usage bar is redrawn with the new palette.
    theme::register_refresh(sd_refresh);
}

pub fn init(cfg: &GuiConfig) {
    build_sysinfo_page(cfg);

    let screen = screens::SYSTEMPAGE.get().unwrap_or_else(|| {
        let s = Obj::screen();
        screens::SYSTEMPAGE.set(Some(s));
        s
    });
    let container = settingsrow::page(screen, cfg, "system");
    settingsrow::add(container, "system_about", false, |_| {
        if let Some(s) = screens::SYSINFO.get() {
            switcher::switch_screen(s);
        }
    });
    // Actions, not pages: no chevron.
    settingsrow::action(container, "system_update_firmware", |_| firmware_clicked());
    settingsrow::action(container, "system_factory_reset", |_| factory_clicked());
    switcher::attach_back_gesture(Some(screen));
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn battery_and_card_thresholds() {
        assert_eq!(battery_percent("!!"), 100);
        assert_eq!(battery_percent("29"), 29);
        assert_eq!(battery_percent("57%"), 57);
        assert!(sd_low(10, 100));
        assert!(!sd_low(11, 100));
        assert!(sd_low(0, 0));
    }
}
