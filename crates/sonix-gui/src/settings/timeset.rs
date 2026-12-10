//! Date and time setter (timeset.c), shown over whatever is on screen.
//!
//! It comes up by itself the first time the player runs: a device with
//! nothing to sync against cannot know what time it is, and a wrong clock is
//! worse than an obviously empty one. It can be opened again from Settings.
//!
//! The panel sits on the top layer so it covers the status bar too: until the
//! clock is set there is nothing useful up there anyway.

use crate::lv::{self, font, sys::*, Event, Obj, Timer, Ui, UiRef, OPA_40, OPA_COVER, OPA_TRANSP};
use crate::lv::{RADIUS_CIRCLE, SIZE_CONTENT};
use crate::shell::confirm;
use crate::shell::gui::GuiConfig;
use crate::shell::icons::{ICON_CHECK, ICON_CHEVRON_LEFT};
use crate::shell::settingsrow;
use crate::shell::tabbar::Tabbar;
use crate::shell::theme::{self, STYLE_CARD, STYLE_CARD_PRESSED, STYLE_ICON, STYLE_SCREEN, STYLE_TEXT, STYLE_TEXT_DIM};
use crate::shell::topbar;
use crate::nowplaying::player;
use sonix_system::core::lang::tr;
use sonix_system::device::{clock, power};
use sonix_system::net::wifi;

const YEAR_FIRST: i32 = 2025;
const YEAR_LAST: i32 = 2044;
/// One 56 px button in the corner and the title beside it, as every page.
const HEADER_BTN: i32 = 56;

/// Manual or automatic, the tabs at the top. Automatic leaves date, time,
/// zone and daylight saving to the network; their cards stay, switched off
/// and following the clock. The 24-hour clock is still the user's.
const MODE_MANUAL: i32 = 0;
const MODE_AUTOMATIC: i32 = 1;

/// A link only just up can fail the first request (no route or DNS yet): the
/// attempts for Wi-Fi switched on from here are tried again before a failure
/// is shown.
const AUTO_FRESH_RETRIES: i32 = 2;
const AUTO_FRESH_RETRY_MS: u32 = 3000;

/// The green every list here uses to mark the chosen entry.
const TZ_CHECK_GREEN: lv_color_t = lv::rgb(46, 194, 126);

/// AM/PM are Latin abbreviations, the same in every language shipped.
const AMPM_OPTIONS: &str = "timeset_am_pm";
const MONTHS: &str = "timeset_month_names";

/// The fixed offsets, as the original firmware treats them; daylight saving
/// is a separate choice. `places` is a translation key for the cities.
struct Zone {
    minutes: i32,
    places: &'static str,
}

const fn z(minutes: i32, places: &'static str) -> Zone {
    Zone { minutes, places }
}

static TIMEZONES: [Zone; 38] = [
    z(-12 * 60, "timeset_tz_baker_island"),
    z(-11 * 60, "timeset_tz_pago_pago"),
    z(-10 * 60, "timeset_tz_honolulu"),
    z(-9 * 60 - 30, "timeset_tz_marquesas"),
    z(-9 * 60, "timeset_tz_anchorage"),
    z(-8 * 60, "timeset_tz_los_angeles"),
    z(-7 * 60, "timeset_tz_denver"),
    z(-6 * 60, "timeset_tz_chicago"),
    z(-5 * 60, "timeset_tz_new_york"),
    z(-4 * 60, "timeset_tz_halifax"),
    z(-3 * 60 - 30, "timeset_tz_newfoundland"),
    z(-3 * 60, "timeset_tz_sao_paulo"),
    z(-2 * 60, "timeset_tz_noronha"),
    z(-60, "timeset_tz_azores"),
    z(0, "timeset_tz_london"),
    z(60, "timeset_tz_rome"),
    z(2 * 60, "timeset_tz_athens"),
    z(3 * 60, "timeset_tz_moscow"),
    z(3 * 60 + 30, "timeset_tz_tehran"),
    z(4 * 60, "timeset_tz_dubai"),
    z(4 * 60 + 30, "timeset_tz_kabul"),
    z(5 * 60, "timeset_tz_karachi"),
    z(5 * 60 + 30, "timeset_tz_new_delhi"),
    z(5 * 60 + 45, "timeset_tz_kathmandu"),
    z(6 * 60, "timeset_tz_dhaka"),
    z(6 * 60 + 30, "timeset_tz_yangon"),
    z(7 * 60, "timeset_tz_bangkok"),
    z(8 * 60, "timeset_tz_beijing"),
    z(8 * 60 + 45, "timeset_tz_eucla"),
    z(9 * 60, "timeset_tz_tokyo"),
    z(9 * 60 + 30, "timeset_tz_adelaide"),
    z(10 * 60, "timeset_tz_sydney"),
    z(10 * 60 + 30, "timeset_tz_lord_howe"),
    z(11 * 60, "timeset_tz_noumea"),
    z(12 * 60, "timeset_tz_auckland"),
    z(12 * 60 + 45, "timeset_tz_chatham"),
    z(13 * 60, "timeset_tz_samoa"),
    z(14 * 60, "timeset_tz_kiritimati"),
];
const TZ_COUNT: usize = TIMEZONES.len();

#[derive(Clone, Copy)]
struct W {
    panel: Obj,
    header_row: Obj,
    cancel_btn: Obj,
    day: Obj,
    month: Obj,
    year: Obj,
    hour: Obj,
    minute: Obj,
    /// Only shown in the 12-hour format.
    ampm: Obj,
    confirm_btn: Obj,
    h24_switch: Obj,
    tz_value: Obj,
    /// 0 = standard time, 1 = daylight saving.
    dst_pills: [Obj; 2],
    date_card: Obj,
    time_card: Obj,
    tz_card: Obj,
    dst_card: Obj,
    auto_status: Obj,
    tz_panel: Obj,
    tz_list: Obj,
}

static WIDGETS: Ui<Option<W>> = Ui::new(None);
static TZ_CHECKS: Ui<[Option<Obj>; TZ_COUNT]> = Ui::new([None; TZ_COUNT]);
static MODE_TABS: UiRef<Tabbar> = UiRef::new(Tabbar { bar: None, tabs: Vec::new(), labels: Vec::new(), active: -1 });
static AUTO_TIMER: Ui<Option<Timer>> = Ui::new(None);
/// clock::network_sync_result() when last looked at.
static AUTO_SEEN_SYNCS: Ui<u32> = Ui::new(0);
/// Wi-Fi switched on from here: ask the network once it connects.
static AUTO_WAITING_WIFI: Ui<bool> = Ui::new(false);
static AUTO_RETRIES_LEFT: Ui<i32> = Ui::new(0);
static AUTO_RETRY_PENDING: Ui<bool> = Ui::new(false);
static AUTO_RETRY_SINCE: Ui<u32> = Ui::new(0);
/// Shown as the first-boot page: no way back, no status bar. Decided when the
/// page opens: on the first boot the network may set the clock meanwhile.
static FIRST_BOOT: Ui<bool> = Ui::new(false);

/// A panel on the top layer, not a screen.
pub fn screen() -> Option<Obj> {
    None
}

fn w() -> Option<W> {
    WIDGETS.get()
}

fn tabs_set_active(i: i32) {
    // Out of the cell while LVGL is called.
    let mut t = MODE_TABS.with(std::mem::take);
    t.set_active(i);
    MODE_TABS.with(|m| *m = t);
}

/// Associated and with an address: what a request needs.
fn auto_wifi_online() -> bool {
    let s = wifi::status();
    s.state == wifi::State::Connected && !s.ip.is_empty()
}

fn numbers(first: i32, last: i32, two_digits: bool) -> String {
    (first..=last).map(|v| if two_digits { format!("{v:02}") } else { v.to_string() }).collect::<Vec<_>>().join("\n")
}

/// 12, then 1 to 11: the order of every clock face and 12-hour picker.
fn hours12() -> String {
    std::iter::once(12).chain(1..=11).map(|h| h.to_string()).collect::<Vec<_>>().join("\n")
}

/// "UTC+01:00": always a sign and two digits, so a column scans by eye.
fn tz_format_offset(minutes: i32) -> String {
    let a = minutes.unsigned_abs();
    format!("UTC{}{:02}:{:02}", if minutes < 0 { '-' } else { '+' }, (a / 60) % 100, a % 60)
}

/// "America/Argentina/Buenos_Aires" is "Buenos Aires".
fn zone_city(zone: &str) -> String {
    zone.rsplit('/').next().unwrap_or(zone).replace('_', " ")
}

/// The 0..23 hour from a 12-hour roller index (0 is "12") and AM/PM.
fn hour24_from_12(index: i32, pm: bool) -> i32 {
    index % 12 + if pm { 12 } else { 0 }
}

/// The list entry in use, or None until someone has chosen: on the first
/// boot the zone is unknown, and ticking London would state something the
/// user never said.
fn tz_selected_index() -> Option<usize> {
    if !clock::utc_offset_known() {
        return None;
    }
    let m = clock::utc_offset_minutes();
    TIMEZONES.iter().position(|z| z.minutes == m)
}

/// The right one lit, the other not: a choice between two things.
fn dst_paint() {
    let Some(w) = w() else { return };
    let on = clock::dst_enabled();
    for (i, p) in w.dst_pills.iter().enumerate() {
        settingsrow::pill_active(Some(*p), (i == 1) == on);
    }
}

fn paint_roller(r: Obj) {
    let t = theme::theme();
    r.style_text_color(t.text_secondary, 0);
    r.style_bg_color(t.surface_pressed, LV_PART_SELECTED);
    r.style_text_color(t.accent, LV_PART_SELECTED);
}

/// Adwaita-style roller: dimmed digits, the chosen row on a soft highlight.
fn make_roller(parent: Obj, options: &str, width: i32) -> Obj {
    let r = Obj::roller(parent);
    r.roller_options(options, LV_ROLLER_MODE_NORMAL);
    r.width(width);
    r.style_bg_opa(OPA_TRANSP, 0);
    r.style_border_width(0, 0);
    r.style_shadow_width(0, 0);
    r.style_text_font(font::ui24(), 0);
    r.style_text_line_space(14, 0);
    r.style_bg_opa(OPA_COVER, LV_PART_SELECTED);
    r.style_radius(10, LV_PART_SELECTED);
    r.style_text_font(font::ui24_bold(), LV_PART_SELECTED);
    paint_roller(r);
    // After the font and the line spacing: the height is worked out there and
    // then from the font in force, not stored as a row count.
    r.roller_visible_rows(3);
    r
}

/// The hour chosen on the rollers, always 0 to 23.
fn selected_hour24(w: &W) -> i32 {
    let index = w.hour.get_roller_selected() as i32;
    if clock::use_24h() {
        index
    } else {
        hour24_from_12(index, w.ampm.get_roller_selected() == 1)
    }
}

fn show_hour24(w: &W, hour: i32) {
    let hour = if (0..24).contains(&hour) { hour } else { 0 };
    if clock::use_24h() {
        w.hour.roller_selected(hour as u32, false);
    } else {
        w.hour.roller_selected((hour % 12) as u32, false);
        w.ampm.roller_selected(if hour < 12 { 0 } else { 1 }, false);
    }
}

fn apply_time_format(w: &W, hour24: i32) {
    let h24 = clock::use_24h();
    w.hour.roller_options(&if h24 { numbers(0, 23, true) } else { hours12() }, LV_ROLLER_MODE_NORMAL);
    w.ampm.hidden(h24);
    // Setting the options rebuilds the height: the row count again.
    w.hour.roller_visible_rows(3);
    show_hour24(w, hour24);
}

/// Puts the rollers back on what the clock says: on opening, and after a
/// zone change, which moves exactly what they were showing.
fn seed_rollers_from_clock() {
    let Some(w) = w() else { return };
    let now = unsafe { libc::time(std::ptr::null_mut()) };
    let mut tm: libc::tm = unsafe { std::mem::zeroed() };
    unsafe { libc::localtime_r(&now, &mut tm) };
    let mut year = tm.tm_year + 1900;
    if !(YEAR_FIRST..=YEAR_LAST).contains(&year) {
        year = YEAR_FIRST;
        tm.tm_mon = 0;
        tm.tm_mday = 1;
        tm.tm_hour = 12;
        tm.tm_min = 0;
    }
    w.day.roller_selected((tm.tm_mday - 1) as u32, false);
    w.month.roller_selected(tm.tm_mon as u32, false);
    w.year.roller_selected((year - YEAR_FIRST) as u32, false);
    w.minute.roller_selected(tm.tm_min as u32, false);
    apply_time_format(&w, tm.tm_hour);
}

fn tz_paint() {
    let selected = tz_selected_index();
    for (i, c) in TZ_CHECKS.get().iter().enumerate() {
        if let Some(c) = c {
            c.hidden(Some(i) != selected);
        }
    }
    let Some(w) = w() else { return };
    let offset = tz_format_offset(clock::utc_offset_minutes());
    if clock::zone_automatic() {
        w.tz_value.text(&format!("{} ({offset})", zone_city(&clock::zone_name())));
    } else if selected.is_none() {
        w.tz_value.text(&tr("timeset_not_set"));
    } else {
        w.tz_value.text(&offset);
    }
}

fn tz_close() {
    let Some(w) = w() else { return };
    w.tz_panel.hidden(true);
    w.panel.move_foreground();
    // On the first boot the bar is only covered by the panels built after it:
    // an unguarded call would put it back on top for good.
    if !FIRST_BOOT.get() {
        topbar::bring_to_front();
    }
}

fn tz_pick(index: usize) {
    clock::set_utc_offset_minutes(TIMEZONES[index].minutes);
    tz_paint();
    // The zone changes what time it is now; confirming must not write the old
    // time under the new offset.
    seed_rollers_from_clock();
    topbar::refresh_clock();
    tz_close();
}

fn tz_open() {
    let Some(w) = w() else { return };
    tz_paint();
    w.tz_panel.hidden(false);
    w.tz_panel.move_foreground();
    // Both panels share the top layer with the bar: it goes back in front,
    // except on the first boot, when there is no clock to show yet.
    if !FIRST_BOOT.get() {
        topbar::bring_to_front();
    }
    // Opens on the chosen entry: scrolling from Baker Island to one's own is
    // a test of patience.
    match tz_selected_index().and_then(|i| w.tz_list.child(i as i32)) {
        Some(row) => row.scroll_to_view(false),
        None => w.tz_list.scroll_to_y(0, false),
    }
}

/// The card the pickers sit in: one boxed group, libadwaita-style.
fn make_card(parent: Obj) -> Obj {
    let c = Obj::new_obj(parent);
    c.size(lv::pct(100), SIZE_CONTENT);
    c.add_style(&STYLE_CARD, 0);
    c.style_radius(12, 0);
    c.style_border_width(0, 0);
    c.style_shadow_width(0, 0);
    c.style_pad_all(14, 0);
    c.style_pad_gap(10, 0);
    c.scrollable(false);
    c.flex_flow(LV_FLEX_FLOW_ROW);
    c.flex_align(LV_FLEX_ALIGN_CENTER, LV_FLEX_ALIGN_CENTER, LV_FLEX_ALIGN_CENTER);
    c
}

/// A card laid out as one row, name on the left and something on the right.
fn row_card(parent: Obj, pad_ver: i32) -> Obj {
    let c = Obj::new_obj(parent);
    c.size(lv::pct(100), SIZE_CONTENT);
    c.add_style(&STYLE_CARD, 0);
    c.style_radius(12, 0);
    c.style_border_width(0, 0);
    c.style_shadow_width(0, 0);
    c.style_pad_hor(20, 0);
    c.style_pad_ver(pad_ver, 0);
    c.scrollable(false);
    c.flex_flow(LV_FLEX_FLOW_ROW);
    c.flex_align(LV_FLEX_ALIGN_SPACE_BETWEEN, LV_FLEX_ALIGN_CENTER, LV_FLEX_ALIGN_CENTER);
    c
}

// ---------------------------------------------------------------------------
// Manual or automatic
// ---------------------------------------------------------------------------

/// Switched off, the cards stay where they are, dimmed and deaf to the finger.
fn cards_enable(w: &W, on: bool) {
    let opa = if on { OPA_COVER } else { OPA_40 };
    w.tz_card.style_opa(opa, 0);
    w.tz_card.clickable(on);
    for card in [w.date_card, w.time_card, w.dst_card] {
        card.style_opa(opa, 0);
        for child in card.children() {
            if child.check_type(&raw const lv_button_class) {
                // The daylight saving pills keep their colours, dimmed with
                // the card, so the one in force can still be read.
                child.clickable(on);
            } else if child.check_type(&raw const lv_roller_class) {
                child.set_state(LV_STATE_DISABLED, !on);
                child.clickable(on);
            }
        }
    }
}

/// The status line's key, from what the network has done or why it cannot.
#[allow(clippy::too_many_arguments)]
fn auto_status_key(
    running: bool,
    retry_pending: bool,
    joining: bool,
    news: bool,
    ok: bool,
    zone_auto: bool,
    wifi_on: bool,
    wifi_connected: bool,
    clock_set: bool,
) -> &'static str {
    if running || retry_pending || joining {
        "timeset_auto_syncing"
    } else if news && !ok {
        "timeset_auto_failed"
    } else if news && !zone_auto {
        "timeset_auto_no_zone"
    } else if news {
        "timeset_auto_synced"
    } else if !wifi_on {
        "timeset_auto_wifi_off"
    } else if !wifi_connected {
        "timeset_auto_no_network"
    } else if clock_set {
        "timeset_auto_synced"
    } else {
        "timeset_auto_syncing"
    }
}

fn auto_status_paint() {
    let Some(w) = w() else { return };
    let (syncs, running, ok) = clock::network_sync_result();
    let s = wifi::status();
    let joining = AUTO_WAITING_WIFI.get() && matches!(s.state, wifi::State::Connecting | wifi::State::Connected);
    let key = auto_status_key(
        running,
        AUTO_RETRY_PENDING.get(),
        joining,
        syncs != AUTO_SEEN_SYNCS.get(),
        ok,
        clock::zone_automatic(),
        wifi::enabled() && s.state != wifi::State::Off,
        s.state == wifi::State::Connected,
        clock::is_set(),
    );
    w.auto_status.text(&tr(key));
}

/// Once a second while the page is up in automatic: the rollers follow the
/// clock the network keeps, and Wi-Fi switched on from here is used as soon
/// as it has a network.
fn auto_tick() {
    let Some(w) = w() else { return };
    if w.panel.is_hidden() || !clock::auto_enabled() {
        return;
    }
    if AUTO_WAITING_WIFI.get() && auto_wifi_online() {
        AUTO_WAITING_WIFI.set(false);
        clock::network_sync_now();
    }
    if AUTO_RETRIES_LEFT.get() > 0 {
        let (syncs, running, ok) = clock::network_sync_result();
        if AUTO_RETRY_PENDING.get() {
            if unsafe { lv_tick_elaps(AUTO_RETRY_SINCE.get()) } >= AUTO_FRESH_RETRY_MS {
                AUTO_RETRY_PENDING.set(false);
                AUTO_RETRIES_LEFT.set(AUTO_RETRIES_LEFT.get() - 1);
                clock::network_sync_now();
            }
        } else if !running && syncs != AUTO_SEEN_SYNCS.get() {
            if ok {
                AUTO_RETRIES_LEFT.set(0);
            } else {
                // Not shown: another attempt follows.
                AUTO_SEEN_SYNCS.set(syncs);
                AUTO_RETRY_PENDING.set(true);
                AUTO_RETRY_SINCE.set(unsafe { lv_tick_get() });
            }
        }
    }
    // The zone may have come in with the time, and daylight saving may have
    // started or ended since the last tick.
    if clock::poll() {
        topbar::refresh_clock();
    }
    seed_rollers_from_clock();
    tz_paint();
    dst_paint();
    auto_status_paint();
}

fn auto_timer_run(on: bool) {
    match (on, AUTO_TIMER.get()) {
        (true, None) => AUTO_TIMER.set(Some(Timer::new(1000, |_| auto_tick()))),
        (false, Some(t)) => {
            t.delete();
            AUTO_TIMER.set(None);
        }
        _ => {}
    }
}

/// The page as the mode says: tabs, cards, the status line and its timer.
fn mode_paint() {
    let Some(w) = w() else { return };
    let automatic = clock::auto_enabled();
    tabs_set_active(if automatic { MODE_AUTOMATIC } else { MODE_MANUAL });
    cards_enable(&w, !automatic);
    w.auto_status.hidden(!automatic);
    if automatic {
        seed_rollers_from_clock();
        auto_status_paint();
    }
    tz_paint();
    dst_paint();
    auto_timer_run(automatic && !w.panel.is_hidden());
}

/// Asks the network now, or, with Wi-Fi off, whether to switch it on.
fn auto_start() {
    if auto_wifi_online() {
        clock::network_sync_now();
    } else if wifi::enabled() {
        AUTO_WAITING_WIFI.set(true); // asked once the link has an address
    } else if wifi::available() {
        confirm::show(
            Some("timeset_enable_wifi"),
            Some("timeset_enable_wifi_note"),
            Some("timeset_enable_wifi_button"),
            Some(Box::new(|| {
                wifi::set_enabled(true);
                AUTO_WAITING_WIFI.set(true);
                AUTO_RETRIES_LEFT.set(AUTO_FRESH_RETRIES);
                AUTO_RETRY_PENDING.set(false);
                auto_status_paint();
            })),
        );
    }
    auto_status_paint();
}

fn mode_pick(automatic: bool) {
    if automatic == clock::auto_enabled() {
        return;
    }
    clock::set_auto(automatic);
    topbar::refresh_clock(); // the zone in use may have changed with the mode
    if !automatic {
        AUTO_WAITING_WIFI.set(false);
        AUTO_RETRIES_LEFT.set(0);
        AUTO_RETRY_PENDING.set(false);
    }
    // The count as it is now: a result from before the switch is not news.
    AUTO_SEEN_SYNCS.set(clock::network_sync_result().0);
    mode_paint();
    if automatic {
        auto_start();
    }
}

/// Leaving the page, whichever way.
fn panel_close() {
    auto_timer_run(false);
    AUTO_WAITING_WIFI.set(false);
    AUTO_RETRIES_LEFT.set(0);
    AUTO_RETRY_PENDING.set(false);
    FIRST_BOOT.set(false);
    if let Some(w) = w() {
        w.panel.hidden(true);
        w.tz_panel.hidden(true);
    }
}

fn leave() {
    power::hold_screen_on(false);
    power::notify_activity();
    panel_close();
}

fn confirm_clicked() {
    let Some(w) = w() else { return };
    // In automatic the rollers only showed what the network said.
    if !clock::auto_enabled() {
        let day = w.day.get_roller_selected() as i32 + 1;
        let month = w.month.get_roller_selected() as i32 + 1;
        let year = w.year.get_roller_selected() as i32 + YEAR_FIRST;
        let hour = selected_hour24(&w);
        let minute = w.minute.get_roller_selected() as i32;
        clock::set(year, month, day, hour, minute);
        topbar::refresh_clock();
    }
    // A clock makes the nightly window evaluable; re-check it now rather than
    // waiting for the next playback-status change.
    player::sleep_timer_sync();
    leave();
}

/// True when the clock has never been set: the panel comes up on its own.
pub fn needed() -> bool {
    !clock::is_set()
}

fn show_panel(setup: bool) {
    let Some(w) = w() else { return };
    FIRST_BOOT.set(setup);
    seed_rollers_from_clock();
    tz_paint();
    // The switch and the hour rollers afresh: the page reopens long after.
    w.h24_switch.set_state(LV_STATE_CHECKED, clock::use_24h());
    apply_time_format(&w, selected_hour24(&w));
    // From the settings: the way out. On the first boot there is none.
    w.cancel_btn.hidden(setup);
    // With the chevron hidden the row centres what is left, the title.
    w.header_row.flex_align(
        if setup { LV_FLEX_ALIGN_CENTER } else { LV_FLEX_ALIGN_START },
        LV_FLEX_ALIGN_CENTER,
        LV_FLEX_ALIGN_CENTER,
    );
    w.panel.hidden(false);
    w.panel.move_foreground();
    // From the settings this is a page like any other and the bar belongs on
    // top; on the first boot a bar reading "--:--" would be a poor welcome.
    if !setup {
        topbar::set_hidden(false);
        topbar::bring_to_front();
    }
    mode_paint();
    // Blanking this panel also kills the touchscreen: the screen stays on.
    power::hold_screen_on(true);
}

/// Brings the panel up, pre-filled with the current time.
pub fn show() {
    show_panel(needed());
}

/// The first-boot step after the Wi-Fi page: no way back, no status bar, and
/// automatic when that page connected.
pub fn show_first_boot() {
    let automatic = wifi::status().state == wifi::State::Connected;
    if automatic != clock::auto_enabled() {
        clock::set_auto(automatic);
    }
    show_panel(true);
    if automatic {
        auto_start();
    }
}

/// Hand-set colours repainted after a theme or accent switch.
fn refresh_theme() {
    let Some(w) = w() else { return };
    for r in [w.day, w.month, w.year, w.hour, w.minute, w.ampm] {
        paint_roller(r);
    }
    w.confirm_btn.style_bg_color(theme::theme().accent, 0);
    tabs_set_active(if clock::auto_enabled() { MODE_AUTOMATIC } else { MODE_MANUAL });
    dst_paint();
}

fn header_button(parent: Obj, cb: fn()) -> Obj {
    let b = Obj::button(parent);
    b.size(HEADER_BTN, HEADER_BTN);
    b.style_bg_opa(OPA_TRANSP, 0);
    b.style_border_width(0, 0);
    b.style_shadow_width(0, 0);
    b.style_pad_all(0, 0);
    b.on(LV_EVENT_CLICKED, move |_| cb());
    let i = Obj::image(b);
    i.src(&*ICON_CHEVRON_LEFT);
    i.add_style(&STYLE_ICON, 0);
    i.center();
    b
}

fn header_row(parent: Obj, cfg: &GuiConfig) -> Obj {
    let h = Obj::new_obj(parent);
    h.size(lv::pct(100), HEADER_BTN);
    h.style_bg_opa(OPA_TRANSP, 0);
    h.style_border_width(0, 0);
    h.style_pad_all(0, 0);
    h.style_pad_hor(cfg.padding, 0);
    h.style_pad_column(14, 0);
    h.scrollable(false);
    h.clickable(false);
    h.flex_flow(LV_FLEX_FLOW_ROW);
    h.flex_align(LV_FLEX_ALIGN_START, LV_FLEX_ALIGN_CENTER, LV_FLEX_ALIGN_CENTER);
    h
}

fn heading(parent: Obj, key: &str) {
    let t = Obj::label(parent);
    t.text(&tr(key));
    t.add_style(&STYLE_TEXT, 0);
    t.style_text_font(font::ui32(), 0);
}

/// A full-screen column on the top layer with the bar's height kept free
/// above it; no horizontal padding so the scrollbar reaches the edge.
fn top_panel(cfg: &GuiConfig) -> Obj {
    let p = Obj::new_obj(lv::layer_top());
    p.size(cfg.screen_width, cfg.screen_height);
    p.align(LV_ALIGN_TOP_LEFT, 0, 0);
    p.add_style(&STYLE_SCREEN, 0);
    p.style_border_width(0, 0);
    p.style_radius(0, 0);
    p.style_pad_all(cfg.padding, 0);
    p.style_pad_hor(0, 0);
    p.style_pad_top(cfg.padding + cfg.top_bar_height, 0);
    p.scrollable(false);
    p.hidden(true);
    p.flex_flow(LV_FLEX_FLOW_COLUMN);
    p.flex_align(LV_FLEX_ALIGN_START, LV_FLEX_ALIGN_CENTER, LV_FLEX_ALIGN_CENTER);
    p.style_pad_gap(0, 0);
    p
}

/// The zone list: a panel over this one, as the language page does (no
/// screen can be opened from the top layer).
fn build_timezone_panel(cfg: &GuiConfig) -> (Obj, Obj) {
    let panel = top_panel(cfg);
    let head = header_row(panel, cfg);
    header_button(head, tz_close);
    heading(head, "timeset_time_zone");

    let list = Obj::new_obj(panel);
    list.width(lv::pct(100));
    list.flex_grow(1);
    list.style_bg_opa(OPA_TRANSP, 0);
    list.style_border_width(0, 0);
    list.style_pad_hor(cfg.padding, 0);
    list.style_pad_ver(10, 0);
    list.style_pad_top(cfg.padding, 0);
    list.style_pad_gap(8, 0);
    list.flex_flow(LV_FLEX_FLOW_COLUMN);
    list.flex_align(LV_FLEX_ALIGN_START, LV_FLEX_ALIGN_CENTER, LV_FLEX_ALIGN_CENTER);
    list.scroll_dir(LV_DIR_VER);

    let mut checks = [None; TZ_COUNT];
    for (i, zone) in TIMEZONES.iter().enumerate() {
        let row = Obj::button(list);
        row.size(lv::pct(100), 74);
        row.add_style(&STYLE_CARD, 0);
        row.add_style(&STYLE_CARD_PRESSED, LV_STATE_PRESSED);
        row.style_radius(12, 0);
        row.style_border_width(0, 0);
        row.style_shadow_width(0, 0);
        row.style_pad_hor(20, 0);
        row.style_pad_ver(0, 0);
        row.style_pad_column(12, 0);
        row.scrollable(false);
        row.flex_flow(LV_FLEX_FLOW_ROW);
        row.flex_align(LV_FLEX_ALIGN_START, LV_FLEX_ALIGN_CENTER, LV_FLEX_ALIGN_CENTER);
        row.on(LV_EVENT_CLICKED, move |_| tz_pick(i));

        // The offset is what is looked for, the places make it recognisable.
        let off = Obj::label(row);
        off.text(&tz_format_offset(zone.minutes));
        off.width(118);
        off.add_style(&STYLE_TEXT, 0);
        off.style_text_font(font::ui22(), 0);

        let places = Obj::label(row);
        places.text(&tr(zone.places));
        places.long_mode(LV_LABEL_LONG_MODE_DOTS);
        places.flex_grow(1);
        places.height(font::ui20().line_height());
        places.add_style(&STYLE_TEXT_DIM, 0);
        places.style_text_font(font::ui20(), 0);

        let c = Obj::image(row);
        c.src(&*ICON_CHECK);
        c.tint(TZ_CHECK_GREEN);
        c.hidden(true);
        checks[i] = Some(c);
    }
    TZ_CHECKS.set(checks);
    (panel, list)
}

pub fn init(cfg: &GuiConfig) {
    if WIDGETS.get().is_some() {
        return;
    }
    let panel = top_panel(cfg);

    // The chevron and the title on a real row in the column: a pinned header
    // stays put while a centred column grows over it.
    let header = header_row(panel, cfg);
    let cancel_btn = header_button(header, leave);
    cancel_btn.hidden(true);
    heading(header, "date_and_time");

    // What is left, scrolling vertically and aligned to the start: centring
    // content taller than its box starts it above the top edge.
    let content = Obj::new_obj(panel);
    content.width(lv::pct(100));
    content.flex_grow(1);
    content.style_bg_opa(OPA_TRANSP, 0);
    content.style_border_width(0, 0);
    content.style_pad_all(0, 0);
    content.style_pad_hor(cfg.padding, 0);
    content.style_pad_top(cfg.padding, 0);
    content.style_pad_gap(18, 0);
    content.clickable(false);
    content.flex_flow(LV_FLEX_FLOW_COLUMN);
    content.scrollable(true);
    content.scroll_dir(LV_DIR_VER);
    content.scrollbar_mode(LV_SCROLLBAR_MODE_AUTO);
    content.style_pad_bottom(12, 0);
    content.flex_align(LV_FLEX_ALIGN_START, LV_FLEX_ALIGN_CENTER, LV_FLEX_ALIGN_CENTER);

    // Manual or automatic first: it decides whether the cards are the user's.
    let mut tabs = Tabbar::default();
    tabs.create(content);
    let pick: fn(Event) = |_| mode_pick(false);
    tabs.add("timeset_manual", Some(pick));
    let pick: fn(Event) = |_| mode_pick(true);
    tabs.add("timeset_automatic", Some(pick));
    MODE_TABS.with(|t| *t = tabs);

    let auto_status = Obj::label(content);
    auto_status.long_mode(LV_LABEL_LONG_MODE_WRAP);
    auto_status.width(lv::pct(100));
    auto_status.style_text_align(LV_TEXT_ALIGN_CENTER, 0);
    auto_status.add_style(&STYLE_TEXT_DIM, 0);
    auto_status.style_text_font(font::ui20(), 0);
    auto_status.text("");
    auto_status.hidden(true);

    // Date in one card, time in the next: five rollers side by side would be
    // too narrow to hit on a 480 px panel.
    let date_card = make_card(content);
    let day = make_roller(date_card, &numbers(1, 31, false), 86);
    let month = make_roller(date_card, &tr(MONTHS), 184);
    let year = make_roller(date_card, &numbers(YEAR_FIRST, YEAR_LAST, false), 110);

    let time_card = make_card(content);
    let hour = make_roller(time_card, &numbers(0, 23, true), 118);
    let colon = Obj::label(time_card);
    colon.text(":");
    colon.add_style(&STYLE_TEXT_DIM, 0);
    colon.style_text_font(font::ui32(), 0);
    let minute = make_roller(time_card, &numbers(0, 59, true), 118);
    // Always there, merely hidden: rebuilding it on every format change would
    // mean restyling it too.
    let ampm = make_roller(time_card, &tr(AMPM_OPTIONS), 92);
    ampm.hidden(true);

    // The zone above "24 hour", because it decides what the rollers say.
    let tz_card = row_card(content, 16);
    tz_card.add_style(&STYLE_CARD_PRESSED, LV_STATE_PRESSED);
    tz_card.on(LV_EVENT_CLICKED, |_| tz_open());
    let tz_name = Obj::label(tz_card);
    tz_name.text(&tr("timeset_time_zone"));
    tz_name.add_style(&STYLE_TEXT, 0);
    tz_name.style_text_font(font::ui24(), 0);
    let tz_value = Obj::label(tz_card);
    tz_value.add_style(&STYLE_TEXT_DIM, 0);
    tz_value.style_text_font(font::ui20(), 0);
    tz_value.text("");

    // Daylight saving, two pills below the zone and not in the list: the list
    // says where one is, this says when, and in March and October a pill is
    // tapped instead of hunting for one's city on another row.
    let dst_card = row_card(content, 14);
    dst_card.style_pad_gap(10, 0);
    let dst_pill = |i: usize| {
        let p = Obj::button(dst_card);
        p.size(SIZE_CONTENT, 52);
        p.flex_grow(1);
        p.style_pad_hor(14, 0);
        p.style_radius(RADIUS_CIRCLE, 0);
        p.style_shadow_width(0, 0);
        p.style_border_width(0, 0);
        p.on(LV_EVENT_CLICKED, move |_| {
            let want = i == 1;
            if want == clock::dst_enabled() {
                return;
            }
            clock::set_dst(want);
            dst_paint();
            // Daylight saving changes what time it is now.
            seed_rollers_from_clock();
        });
        let l = Obj::label(p);
        l.text(&tr(if i == 0 { "timeset_standard_time" } else { "timeset_daylight_saving" }));
        l.style_text_font(font::ui20(), 0);
        l.center();
        p
    };
    let dst_pills = [dst_pill(0), dst_pill(1)];

    // 24 hour: decided while looking at the time being entered.
    let h24_card = row_card(content, 16);
    let h24_label = Obj::label(h24_card);
    h24_label.text(&tr("timeset_24_hour_clock"));
    h24_label.add_style(&STYLE_TEXT, 0);
    h24_label.style_text_font(font::ui24(), 0);
    let h24_switch = settingsrow::switch(
        h24_card,
        Some(Box::new(|e: Event| {
            let Some(w) = w() else { return };
            // Read first: a moment later the same rollers mean something else.
            let hour = selected_hour24(&w);
            clock::set_use_24h(e.target().checked());
            apply_time_format(&w, hour);
            topbar::refresh_clock();
        })),
    );
    h24_switch.set_state(LV_STATE_CHECKED, clock::use_24h());

    let confirm_btn = Obj::button(content);
    confirm_btn.size(230, 64);
    confirm_btn.add_style(&STYLE_CARD, 0);
    confirm_btn.add_style(&STYLE_CARD_PRESSED, LV_STATE_PRESSED);
    confirm_btn.style_bg_color(theme::theme().accent, 0);
    confirm_btn.style_radius(RADIUS_CIRCLE, 0); // Adwaita pill button
    confirm_btn.style_shadow_width(0, 0);
    confirm_btn.on(LV_EVENT_CLICKED, |_| confirm_clicked());
    let cl = Obj::label(confirm_btn);
    cl.text(&tr("confirm"));
    cl.style_text_font(font::ui24(), 0);
    cl.style_text_color(lv::WHITE, 0);
    cl.center();

    let (tz_panel, tz_list) = build_timezone_panel(cfg);

    WIDGETS.set(Some(W {
        panel,
        header_row: header,
        cancel_btn,
        day,
        month,
        year,
        hour,
        minute,
        ampm,
        confirm_btn,
        h24_switch,
        tz_value,
        dst_pills,
        date_card,
        time_card,
        tz_card,
        dst_card,
        auto_status,
        tz_panel,
        tz_list,
    }));
    dst_paint();
    tz_paint();
    theme::register_refresh(refresh_theme);
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn offsets_and_hours() {
        assert_eq!(tz_format_offset(60), "UTC+01:00");
        assert_eq!(tz_format_offset(-9 * 60 - 30), "UTC-09:30");
        assert_eq!(tz_format_offset(0), "UTC+00:00");
        assert_eq!(zone_city("America/Argentina/Buenos_Aires"), "Buenos Aires");
        assert_eq!(zone_city("UTC"), "UTC");
        assert_eq!(hours12().lines().take(3).collect::<Vec<_>>(), ["12", "1", "2"]);
        assert_eq!(hour24_from_12(0, false), 0);
        assert_eq!(hour24_from_12(0, true), 12);
        assert_eq!(hour24_from_12(11, true), 23);
        assert_eq!(numbers(0, 2, true), "00\n01\n02");
    }

    #[test]
    fn status_order() {
        assert_eq!(auto_status_key(true, false, false, true, false, true, true, true, true), "timeset_auto_syncing");
        assert_eq!(auto_status_key(false, false, false, true, false, true, true, true, true), "timeset_auto_failed");
        assert_eq!(auto_status_key(false, false, false, true, true, false, true, true, true), "timeset_auto_no_zone");
        assert_eq!(auto_status_key(false, false, false, false, true, true, false, false, false), "timeset_auto_wifi_off");
        assert_eq!(auto_status_key(false, false, false, false, true, true, true, false, false), "timeset_auto_no_network");
    }
}
