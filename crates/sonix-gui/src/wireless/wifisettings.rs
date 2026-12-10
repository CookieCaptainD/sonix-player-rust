//! The Wi-Fi page (wifisettings.c): the switch, what the radio is doing, and
//! the list of networks -- the ones in the air and the ones wpa_supplicant
//! already knows, merged into one list with the connected one on top.
//!
//! Tapping a network joins it; a secured one never seen opens the passphrase
//! page first. Tapping the one in use opens a small menu instead (details /
//! disconnect / forget); a long press reaches it on any saved network.

use crate::lv::{self, font, sys::*, Image, Obj, Timer, Ui, UiRef, OPA_20, OPA_40, OPA_50, OPA_70, OPA_COVER, OPA_TRANSP, SIZE_CONTENT};
use crate::screens;
use crate::shell::gui::GuiConfig;
use crate::shell::icons::*;
use crate::shell::keyboard::{self, Accept, Keyboard};
use crate::shell::popover::{self, Item};
use crate::shell::theme::{self, STYLE_CARD, STYLE_CARD_PRESSED, STYLE_ICON, STYLE_SCREEN, STYLE_TEXT, STYLE_TEXT_DIM};
use crate::shell::{settingsrow, spinner, switcher, toast, topbar};
use sonix_system::core::lang::{tr, trf};
use sonix_system::net::wifi::{self, Network};

// The work happens on the wifi worker; this only redraws.
const POLL_MS: u32 = 500;
const ROW_H: i32 = 82;
const CORNER_BTN_SIZE: i32 = 56;
const KEYBOARD_H: i32 = 316; // the same keyboard the search page uses
const FIELD_H: i32 = 62;
// How long the last typed character stays readable: never. The eye is right
// there for reading it back, and a password flashing a letter at a time is a
// password read over a shoulder.
const PASSWORD_SHOW_MS: u32 = 0;

static SWITCH: Ui<Option<Obj>> = Ui::new(None);
static STATUS: Ui<Option<Obj>> = Ui::new(None);
static CURRENT_LABEL: Ui<Option<Obj>> = Ui::new(None);
static CURRENT_LIST: Ui<Option<Obj>> = Ui::new(None);
static SECTION_LABEL: Ui<Option<Obj>> = Ui::new(None);
static LIST: Ui<Option<Obj>> = Ui::new(None);
static SCAN_BTN: Ui<Option<Obj>> = Ui::new(None);
static SCAN_ICON: Ui<Option<Obj>> = Ui::new(None);
static POLL: Ui<Option<Timer>> = Ui::new(None);

static DRAWN_SERIAL: Ui<u32> = Ui::new(u32::MAX);
static DRAWN_ENABLED: Ui<bool> = Ui::new(false);
/// Whether a scan was running when the list was last drawn. With an empty list
/// the serial never moves, so switching Wi-Fi on would leave "no networks
/// found" up for the whole sweep -- exactly when the answer is "searching".
static DRAWN_SCANNING: Ui<bool> = Ui::new(false);
/// Whether a sweep has been asked for since the radio came up. Switching on
/// does not start one, and between the radio answering and the first results
/// nothing found is not "no networks found": until then the list searches.
static SCANNED_SINCE_ON: Ui<bool> = Ui::new(false);

// The passphrase page, built once and pointed at whichever network asked.
static PW_SCREEN: Ui<Option<Obj>> = Ui::new(None);
static PW_TITLE: Ui<Option<Obj>> = Ui::new(None);
static PW_FIELD: Ui<Option<Obj>> = Ui::new(None);
static PW_EYE_ICON: Ui<Option<Obj>> = Ui::new(None);
static PW_KEYBOARD: Ui<Option<Keyboard>> = Ui::new(None);
static PENDING_SSID: UiRef<String> = UiRef::new(String::new());

// Manual hidden-network page.
static MANUAL_SCREEN: Ui<Option<Obj>> = Ui::new(None);
static MANUAL_SSID: Ui<Option<Obj>> = Ui::new(None);
static MANUAL_PW: Ui<Option<Obj>> = Ui::new(None);
static MANUAL_EYE_ICON: Ui<Option<Obj>> = Ui::new(None);
static MANUAL_KEYBOARD: Ui<Option<Keyboard>> = Ui::new(None);

// The details page: everything about the link that does not belong on the list.
static DETAILS_SCREEN: Ui<Option<Obj>> = Ui::new(None);
static DETAILS: Ui<[Option<Obj>; 5]> = Ui::new([None; 5]); // ssid, ip, mac, signal, security

/// The network a popover is about, copied so the list can be rebuilt under it.
static MENU_SSID: UiRef<String> = UiRef::new(String::new());

/// The page's screen, once built.
pub fn screen() -> Option<Obj> {
    screens::WIFISETTINGS.get()
}

fn glyph_for_bars(bars: i32) -> &'static Image {
    match bars {
        3 => &ICON_WIFI_MAX,
        2 => &ICON_WIFI_HIGH,
        1 => &ICON_WIFI_LOW,
        _ => &ICON_WIFI_ZERO,
    }
}

/// The state line under a network's name, as a key.
fn row_state(net: &Network) -> Option<&'static str> {
    if net.current {
        Some("wifi_network_connected")
    } else if net.saved {
        Some(if net.signal != 0 { "wifi_saved" } else { "wifi_saved_out_of_range" })
    } else if net.secured {
        Some("wifi_secured")
    } else {
        None
    }
}

/// Whether the list area shows a spinner. Not just "a sweep is running": the
/// radio coming up and the gap before the first sweep look the same to the
/// user and must read the same way.
fn searching_now() -> bool {
    if !wifi::enabled() || !wifi::available() {
        return false;
    }
    wifi::scan_running() || wifi::busy() || !SCANNED_SINCE_ON.get()
}

fn refresh_status_label() {
    let Some(l) = STATUS.get() else { return };
    let text = if !wifi::available() {
        tr("wifi_no_hardware")
    } else if wifi::busy() {
        tr(if wifi::enabled() { "turning_on" } else { "wifi_turning_off_2" })
    } else {
        match wifi::status().state {
            // With the radio up the headings below already say which network
            // is in use; "Connected to X" over a section holding X is the same
            // sentence twice.
            wifi::State::Connected | wifi::State::On => {
                l.hidden(true);
                return;
            }
            wifi::State::Connecting => tr("connecting"),
            _ => tr("wifi_wi_fi_off"),
        }
    };
    l.text(&text);
    l.hidden(false);
}

// --- what a tap on a network does --------------------------------------------

fn details_action() {
    let s = wifi::status();
    let ssid = MENU_SSID.with(|m| m.clone());
    let signal = if s.signal != 0 { trf("wifi_dbm", &[&s.signal]) } else { "--".into() };
    // Security comes from the scan: wpa_cli's status does not spell it out in
    // a form worth showing.
    let security = wifi::networks()
        .iter()
        .find(|n| n.ssid == ssid)
        .map_or_else(|| "--".into(), |n| tr(if n.secured { "wifi_secured" } else { "wifi_open" }));
    let or_dash = |v: &str| if v.is_empty() { "--".to_string() } else { v.to_string() };
    let texts = [if s.ssid.is_empty() { ssid.clone() } else { s.ssid.clone() }, or_dash(&s.ip), or_dash(&s.mac), signal, security];
    for (l, t) in DETAILS.get().iter().zip(texts) {
        if let Some(l) = l {
            l.text(&t);
        }
    }
    if let Some(d) = DETAILS_SCREEN.get() {
        switcher::switch_screen(d);
    }
}

fn menu_ssid() -> String {
    MENU_SSID.with(|m| m.clone())
}

fn password_eye_refresh() {
    let (Some(icon), Some(field)) = (PW_EYE_ICON.get(), PW_FIELD.get()) else { return };
    // The icon shows what the next tap will do.
    icon.src(if field.ta_get_password_mode() { &ICON_EYE } else { &ICON_EYE_OFF });
    // The tight kerning only applies while the bullets show.
    keyboard::refresh_password(field);
}

fn password_accept() {
    let Some(field) = PW_FIELD.get() else { return };
    let psk = field.ta_get_text();
    let ssid = PENDING_SSID.with(|s| s.clone());
    wifi::connect(&ssid, &psk, false);
    field.ta_text("");
    if let Some(s) = screen() {
        switcher::switch_screen(s);
    }
}

fn ask_for_password(ssid: &str) {
    PENDING_SSID.with(|s| *s = ssid.to_string());
    if let Some(t) = PW_TITLE.get() {
        t.text(ssid);
    }
    if let Some(f) = PW_FIELD.get() {
        f.ta_text("");
        // Every network starts hidden: the eye's "in clear" belongs to the
        // entry it was tapped on.
        f.ta_password_mode(true);
    }
    password_eye_refresh();
    if let Some(kb) = PW_KEYBOARD.get() {
        keyboard::reset(kb);
        keyboard::set_visible(kb, true);
    }
    if let Some(s) = PW_SCREEN.get() {
        switcher::switch_screen(s);
    }
}

// --- manual hidden-network page -------------------------------------------------

fn manual_eye_refresh() {
    let (Some(icon), Some(field)) = (MANUAL_EYE_ICON.get(), MANUAL_PW.get()) else { return };
    icon.src(if field.ta_get_password_mode() { &ICON_EYE } else { &ICON_EYE_OFF });
    keyboard::refresh_password(field);
}

fn manual_focus_field(field: Obj) {
    let (Some(ssid), Some(pw)) = (MANUAL_SSID.get(), MANUAL_PW.get()) else { return };
    let other = if field == ssid { pw } else { ssid };
    if let Some(kb) = MANUAL_KEYBOARD.get() {
        keyboard::set_field(kb, field);
    }
    field.add_state(LV_STATE_FOCUSED);
    other.remove_state(LV_STATE_FOCUSED);
    keyboard::show_caret(field, true);
    keyboard::show_caret(other, false);
}

fn manual_carets_off() {
    for f in [MANUAL_SSID.get(), MANUAL_PW.get()].into_iter().flatten() {
        keyboard::show_caret(f, false);
    }
}

fn manual_accept() {
    let (Some(ssid_f), Some(pw_f)) = (MANUAL_SSID.get(), MANUAL_PW.get()) else { return };
    let ssid = ssid_f.ta_get_text();
    let psk = pw_f.ta_get_text();
    if ssid.is_empty() {
        return;
    }
    if ssid.len() > 32 {
        toast::error("wifi_connection_failed");
        return;
    }
    wifi::connect(&ssid, &psk, true);
    ssid_f.ta_text("");
    pw_f.ta_text("");
    manual_carets_off();
    if let Some(s) = screen() {
        switcher::switch_screen(s);
    }
}

fn manual_open() {
    let (Some(ssid), Some(pw), Some(screen), Some(kb)) =
        (MANUAL_SSID.get(), MANUAL_PW.get(), MANUAL_SCREEN.get(), MANUAL_KEYBOARD.get())
    else {
        return;
    };
    ssid.ta_text("");
    pw.ta_text("");
    pw.ta_password_mode(true);
    manual_eye_refresh();
    keyboard::reset(kb);
    keyboard::set_visible(kb, true);
    manual_focus_field(ssid);
    switcher::switch_screen(screen);
}

/// The menu behind the three dots and a long press on a saved network, so
/// "forget" stays reachable without a button on every row.
fn show_row_menu(anchor: Obj, current: bool) {
    let forget = Item::new("wifi_forget_network", || wifi::forget(&menu_ssid()));
    if current {
        popover::show(anchor, &[Item::new("details", details_action), Item::new("disconnect", wifi::disconnect), forget]);
    } else {
        popover::show(anchor, &[Item::new("connect", || wifi::connect(&menu_ssid(), "", false)), forget]);
    }
}

#[derive(Clone, Copy)]
struct Flags {
    current: bool,
    saved: bool,
    secured: bool,
}

fn row_clicked(row: Obj, ssid: &str, f: Flags) {
    if switcher::back_drag_active() || ssid.is_empty() {
        return; // a swipe across the row, not a tap on it
    }
    MENU_SSID.with(|m| *m = ssid.to_string());
    // A tap does the obvious thing; the menu lives behind the dots.
    if f.current {
        show_row_menu(row, true);
    } else if f.saved || !f.secured {
        wifi::connect(ssid, "", false);
    } else {
        ask_for_password(ssid);
    }
}

// --- the list -------------------------------------------------------------------

/// Only the network in use carries the dots: for the rest the menu would
/// offer "connect" (the tap) and "forget" (the long press).
fn add_row(parent: Obj, net: &Network, with_menu: bool) {
    let row = Obj::button(parent);
    row.width(lv::pct(100));
    row.height(ROW_H);
    row.add_style(&STYLE_CARD, 0);
    row.add_style(&STYLE_CARD_PRESSED, LV_STATE_PRESSED);
    row.style_radius(12, 0);
    row.style_border_width(0, 0);
    row.style_shadow_width(0, 0);
    row.style_pad_hor(18, 0);
    // The button's own vertical padding cuts off the second line.
    row.style_pad_ver(0, 0);
    row.event_bubble(true);
    row.scrollable(false);
    row.flex_flow(LV_FLEX_FLOW_ROW);
    row.flex_align(LV_FLEX_ALIGN_START, LV_FLEX_ALIGN_CENTER, LV_FLEX_ALIGN_CENTER);
    row.style_pad_column(14, 0);

    let flags = Flags { current: net.current, saved: net.saved, secured: net.secured };
    let ssid = net.ssid.clone();
    let s = ssid.clone();
    row.on(LV_EVENT_CLICKED, move |_| row_clicked(row, &s, flags));
    let s = ssid.clone();
    row.on(LV_EVENT_LONG_PRESSED, move |_| {
        // Nothing to say about a network never joined.
        if s.is_empty() || !(flags.current || flags.saved) {
            return;
        }
        MENU_SSID.with(|m| m.clone_from(&s));
        show_row_menu(row, flags.current);
    });

    let icon = Obj::image(row);
    icon.src(glyph_for_bars(net.bars));
    icon.add_style(&STYLE_ICON, 0);
    icon.style_image_recolor_opa(OPA_COVER, 0);
    if net.current {
        icon.style_image_recolor(theme::theme().accent, 0);
    } else if net.signal == 0 {
        // Saved but not on the air: the glyph says "no bars", the dimming
        // "and not here at all".
        icon.style_image_opa(OPA_40, 0);
    }

    // Name over state, taking whatever width is left.
    let text = Obj::new_obj(row);
    text.flex_grow(1);
    text.height(lv::pct(100));
    text.style_bg_opa(0, 0);
    text.style_border_width(0, 0);
    text.style_pad_all(0, 0);
    text.scrollable(false);
    text.event_bubble(true);

    let name = Obj::label(text);
    name.text(&net.ssid);
    name.long_mode(LV_LABEL_LONG_MODE_DOTS);
    name.width(lv::pct(100));
    // One line's height: DOTS wraps first, so an unpinned long SSID would take
    // two lines and push the state line out of shape.
    name.height(font::ui24().line_height());
    name.add_style(&STYLE_TEXT, 0);
    name.style_text_font(font::ui24(), 0);

    if let Some(state) = row_state(net) {
        let sub = Obj::label(text);
        sub.text(&tr(state));
        sub.add_style(&STYLE_TEXT_DIM, 0);
        sub.style_text_font(font::ui20(), 0);
        if net.current {
            sub.style_text_color(theme::theme().accent, 0);
        }
        // From the middle: the pair sits centred whatever padding comes along.
        name.align(LV_ALIGN_LEFT_MID, 0, -15);
        sub.align(LV_ALIGN_LEFT_MID, 0, 16);
    } else {
        name.align(LV_ALIGN_LEFT_MID, 0, 0);
    }

    if with_menu {
        let b = Obj::button(row);
        b.size(44, 56);
        b.style_bg_opa(OPA_TRANSP, 0);
        b.style_border_width(0, 0);
        b.style_shadow_width(0, 0);
        b.style_pad_all(0, 0);
        let s = ssid;
        b.on(LV_EVENT_CLICKED, move |_| {
            if switcher::back_drag_active() || s.is_empty() {
                return;
            }
            MENU_SSID.with(|m| m.clone_from(&s));
            show_row_menu(b, flags.current);
        });
        let dots = Obj::image(b);
        dots.src(&ICON_ELLIPSIS_VERTICAL);
        dots.add_style(&STYLE_ICON, 0);
        dots.style_image_opa(OPA_70, 0);
        dots.center();
    }
}

fn dim_note(parent: Obj, key: &str) -> Obj {
    let l = Obj::label(parent);
    l.text(&tr(key));
    l.add_style(&STYLE_TEXT_DIM, 0);
    l.style_text_font(font::ui22(), 0);
    l
}

fn rebuild_list() {
    let (Some(list), Some(cur), Some(cur_label), Some(section)) = (LIST.get(), CURRENT_LIST.get(), CURRENT_LABEL.get(), SECTION_LABEL.get()) else {
        return;
    };
    list.clean();
    cur.clean();
    if !(wifi::enabled() && wifi::available()) {
        for o in [cur_label, cur, section, list] {
            o.hidden(true);
        }
        return;
    }
    section.hidden(false);
    list.hidden(false);

    let networks = wifi::networks();
    // The network in use gets a heading of its own, above the rest.
    let current = networks.iter().position(|n| n.current);
    cur_label.hidden(current.is_none());
    cur.hidden(current.is_none());
    if let Some(i) = current {
        add_row(cur, &networks[i], true);
    }

    // A sweep replaces the list: rows from the previous sweep invite a tap on
    // a network that may no longer be there.
    if searching_now() {
        let row = Obj::new_obj(list);
        row.remove_style_all();
        row.width(lv::pct(100));
        row.height(SIZE_CONTENT);
        row.style_pad_top(10, 0);
        row.style_pad_column(10, 0);
        row.scrollable(false);
        row.flex_flow(LV_FLEX_FLOW_ROW);
        row.flex_align(LV_FLEX_ALIGN_START, LV_FLEX_ALIGN_CENTER, LV_FLEX_ALIGN_CENTER);
        spinner::create(row, &ICON_LOADER_SMALL);
        dim_note(row, "wifi_searching_again");
        return;
    }

    let mut shown = 0;
    for (i, n) in networks.iter().enumerate() {
        if Some(i) != current {
            add_row(list, n, false);
            shown += 1;
        }
    }
    if shown == 0 {
        dim_note(list, "wifi_no_networks_found").style_pad_top(10, 0);
    }
}

// --- the page's own controls --------------------------------------------------

fn switch_changed() {
    let Some(sw) = SWITCH.get() else { return };
    let on = sw.has_state(LV_STATE_CHECKED);
    if on && !wifi::available() {
        sw.remove_state(LV_STATE_CHECKED);
        toast::error("wifi_wi_fi_not_available");
        return;
    }
    wifi::set_enabled(on);
    refresh_status_label();
    rebuild_list();
    topbar::refresh_radios();
}

/// The radio is up and answering -- not "the switch is on", true while
/// wpa_supplicant is still coming up. A sweep then finds nothing and reads as
/// a broken button, so the button is dead until this holds.
fn radio_ready() -> bool {
    wifi::enabled() && !wifi::busy()
}

fn scan_clicked() {
    if !radio_ready() {
        return;
    }
    wifi::scan_start();
    refresh_status_label();
    // With an empty list the serial does not move: say so now.
    rebuild_list();
}

/// Everything is polled: the worker cannot call into LVGL, and at two redraws
/// a second nobody can tell.
fn poll() {
    let on = wifi::enabled();
    if let Some(sw) = SWITCH.get() {
        if sw.has_state(LV_STATE_CHECKED) != on {
            sw.set_state(LV_STATE_CHECKED, on);
        }
    }
    // The first sweep after the radio comes up: a page that has not looked
    // must not say there is nothing there.
    if !on {
        SCANNED_SINCE_ON.set(false);
    } else if !SCANNED_SINCE_ON.get() && radio_ready() {
        wifi::scan_start();
        SCANNED_SINCE_ON.set(true);
    }
    refresh_status_label();

    let serial = wifi::networks_serial();
    let scanning = searching_now();
    if serial != DRAWN_SERIAL.get() || on != DRAWN_ENABLED.get() || scanning != DRAWN_SCANNING.get() {
        DRAWN_SERIAL.set(serial);
        DRAWN_ENABLED.set(on);
        DRAWN_SCANNING.set(scanning);
        rebuild_list();
    }

    // Dead while the radio comes up, faded while sweeping, solid otherwise.
    let ready = radio_ready();
    if let Some(b) = SCAN_BTN.get() {
        b.set_state(LV_STATE_DISABLED, !ready);
    }
    if let Some(i) = SCAN_ICON.get() {
        i.style_image_opa(if !ready { OPA_20 } else if wifi::scan_running() { OPA_50 } else { OPA_COVER }, 0);
    }

    let (op, ssid) = wifi::take_op_result();
    match op {
        wifi::Op::Ok => {
            // Only joining names the network; leaving or forgetting get a plain
            // sentence -- a name over a green tick reads as "connected".
            match wifi::last_op_kind() {
                wifi::OpKind::Forget => toast::plain("wifi_network_forgotten"),
                wifi::OpKind::Disconnect => toast::plain("wifi_network_disconnected"),
                _ => toast::success(if ssid.is_empty() { "done" } else { &ssid }),
            }
            topbar::refresh_radios();
        }
        wifi::Op::Failed => {
            // A passphrase turned down is the one failure the user can fix:
            // hand the keyboard back with that network on it. Otherwise a
            // saved network with a mistyped password is a dead end.
            if wifi::last_failure() == wifi::Fail::WrongKey {
                toast::error("wifi_incorrect_password");
                if !ssid.is_empty() {
                    ask_for_password(&ssid);
                }
            } else {
                toast::error("wifi_connection_failed");
            }
        }
        _ => {}
    }
}

fn screen_loaded() {
    DRAWN_SERIAL.set(u32::MAX);
    if let Some(t) = POLL.get() {
        t.resume();
        t.ready();
    }
    // Arriving on the page is reason enough to sweep.
    if wifi::enabled() {
        wifi::scan_start();
        SCANNED_SINCE_ON.set(true);
    }
}

fn corner_button(screen: Obj, cfg: &GuiConfig, glyph: &'static Image) -> (Obj, Obj) {
    let b = Obj::button(screen);
    b.size(CORNER_BTN_SIZE, CORNER_BTN_SIZE);
    b.style_bg_opa(OPA_TRANSP, 0);
    b.style_border_width(0, 0);
    b.style_shadow_width(0, 0);
    b.style_pad_all(0, 0);
    b.align(LV_ALIGN_TOP_RIGHT, -cfg.padding, cfg.padding + cfg.top_bar_height);
    let icon = Obj::image(b);
    icon.src(glyph);
    icon.add_style(&STYLE_ICON, 0);
    icon.center();
    (b, icon)
}

// --- the passphrase page --------------------------------------------------------

fn build_password_page(cfg: &GuiConfig) {
    let screen = Obj::screen();
    screen.add_style(&STYLE_SCREEN, 0);
    PW_SCREEN.set(Some(screen));
    // The heading is the network's name, rewritten per network.
    PW_TITLE.set(Some(settingsrow::title(screen, cfg, "")));
    let top = settingsrow::content_top(cfg);

    let hint = dim_note(screen, "wifi_network_password");
    hint.align(LV_ALIGN_TOP_LEFT, cfg.padding, top);

    let f = Obj::textarea(screen);
    f.ta_one_line(true);
    f.ta_placeholder(&tr("password"));
    f.size(cfg.screen_width - 2 * cfg.padding, FIELD_H);
    f.scrollbar_mode(LV_SCROLLBAR_MODE_OFF);
    f.align(LV_ALIGN_TOP_LEFT, cfg.padding, top + 36);
    f.add_style(&STYLE_CARD, 0);
    f.style_radius(12, 0);
    f.style_border_width(0, 0);
    f.style_shadow_width(0, 0);
    f.style_pad_all(14, 0);
    f.style_text_font(font::ui24(), 0);
    keyboard::style_caret(f);
    // Bullets from the keystroke itself; the eye rereads the whole thing.
    keyboard::style_password(f, PASSWORD_SHOW_MS);
    // Room for the eye, or a long password runs underneath it.
    f.style_pad_right(60, 0);
    PW_FIELD.set(Some(f));

    // The eye over the field's right edge, like the x that clears the search box.
    let eye = Obj::button(screen);
    eye.size(56, 56);
    eye.align(LV_ALIGN_TOP_RIGHT, -cfg.padding - 4, top + 36 + (FIELD_H - 56) / 2);
    eye.style_bg_opa(OPA_TRANSP, 0);
    eye.style_shadow_width(0, 0);
    eye.style_border_width(0, 0);
    eye.style_pad_all(0, 0);
    eye.on(LV_EVENT_CLICKED, move |_| {
        f.ta_password_mode(!f.ta_get_password_mode());
        password_eye_refresh();
    });
    let icon = Obj::image(eye);
    icon.add_style(&STYLE_ICON, 0);
    icon.style_image_opa(OPA_70, 0);
    icon.center();
    PW_EYE_ICON.set(Some(icon));
    password_eye_refresh();

    let kb = keyboard::create(screen, cfg.screen_width, KEYBOARD_H, f, Accept::Text("ok"), password_accept);
    PW_KEYBOARD.set(Some(kb));
    switcher::attach_back_gesture(Some(screen));
}

fn build_manual_page(cfg: &GuiConfig) {
    let screen = Obj::screen();
    screen.add_style(&STYLE_SCREEN, 0);
    MANUAL_SCREEN.set(Some(screen));
    settingsrow::title(screen, cfg, "wifi_add_network");
    let top = settingsrow::content_top(cfg);

    let ssid_hint = dim_note(screen, "wifi_network_name");
    ssid_hint.align(LV_ALIGN_TOP_LEFT, cfg.padding, top);

    let ssid = Obj::textarea(screen);
    ssid.ta_one_line(true);
    ssid.ta_max_length(32);
    ssid.ta_placeholder(&tr("wifi_network_name"));
    ssid.size(cfg.screen_width - 2 * cfg.padding, FIELD_H);
    ssid.scrollbar_mode(LV_SCROLLBAR_MODE_OFF);
    ssid.align(LV_ALIGN_TOP_LEFT, cfg.padding, top + 36);
    ssid.add_style(&STYLE_CARD, 0);
    ssid.style_radius(12, 0);
    ssid.style_border_width(0, 0);
    ssid.style_shadow_width(0, 0);
    ssid.style_pad_all(14, 0);
    ssid.style_text_font(font::ui24(), 0);
    keyboard::style_caret(ssid);
    ssid.on(LV_EVENT_CLICKED, move |_| manual_focus_field(ssid));
    MANUAL_SSID.set(Some(ssid));

    let pw_top = top + 36 + FIELD_H + 12;
    let pw_hint = dim_note(screen, "wifi_network_password");
    pw_hint.align(LV_ALIGN_TOP_LEFT, cfg.padding, pw_top);

    let pw = Obj::textarea(screen);
    pw.ta_one_line(true);
    pw.ta_placeholder(&tr("password"));
    pw.size(cfg.screen_width - 2 * cfg.padding, FIELD_H);
    pw.scrollbar_mode(LV_SCROLLBAR_MODE_OFF);
    pw.align(LV_ALIGN_TOP_LEFT, cfg.padding, pw_top + 36);
    pw.add_style(&STYLE_CARD, 0);
    pw.style_radius(12, 0);
    pw.style_border_width(0, 0);
    pw.style_shadow_width(0, 0);
    pw.style_pad_all(14, 0);
    pw.style_text_font(font::ui24(), 0);
    keyboard::style_caret(pw);
    keyboard::style_password(pw, PASSWORD_SHOW_MS);
    pw.style_pad_right(60, 0);
    pw.on(LV_EVENT_CLICKED, move |_| manual_focus_field(pw));
    MANUAL_PW.set(Some(pw));

    let eye = Obj::button(screen);
    eye.size(56, 56);
    eye.align(LV_ALIGN_TOP_RIGHT, -cfg.padding - 4, pw_top + 36 + (FIELD_H - 56) / 2);
    eye.style_bg_opa(OPA_TRANSP, 0);
    eye.style_shadow_width(0, 0);
    eye.style_border_width(0, 0);
    eye.style_pad_all(0, 0);
    eye.on(LV_EVENT_CLICKED, move |_| {
        pw.ta_password_mode(!pw.ta_get_password_mode());
        manual_eye_refresh();
    });
    let icon = Obj::image(eye);
    icon.add_style(&STYLE_ICON, 0);
    icon.style_image_opa(OPA_70, 0);
    icon.center();
    MANUAL_EYE_ICON.set(Some(icon));
    manual_eye_refresh();

    let kb = keyboard::create(screen, cfg.screen_width, KEYBOARD_H, ssid, Accept::Text("ok"), manual_accept);
    MANUAL_KEYBOARD.set(Some(kb));

    screen.on(LV_EVENT_SCREEN_UNLOADED, |_| manual_carets_off());
    switcher::attach_back_gesture(Some(screen));
}

fn build_details_page(cfg: &GuiConfig) {
    let screen = Obj::screen();
    DETAILS_SCREEN.set(Some(screen));
    let c = settingsrow::page(screen, cfg, "wifi_network_details");
    let mut values = [None; 5];
    for (v, key) in values.iter_mut().zip(["wifi_network", "wifi_ip_address", "wifi_mac_address", "wifi_signal", "wifi_security"]) {
        *v = settingsrow::add(c, key, true, |_| {}).1;
    }
    DETAILS.set(values);
    switcher::attach_back_gesture(Some(screen));
}

/// A section heading, full width so the text sits on the left.
fn make_heading(parent: Obj, key: &str) -> Obj {
    let h = dim_note(parent, key);
    h.width(lv::pct(100));
    h.style_pad_top(6, 0);
    h.style_pad_hor(4, 0);
    h
}

fn make_rows(parent: Obj) -> Obj {
    let b = Obj::new_obj(parent);
    b.width(lv::pct(100));
    b.height(SIZE_CONTENT);
    b.style_bg_opa(0, 0);
    b.style_border_width(0, 0);
    b.style_pad_all(0, 0);
    b.style_pad_bottom(12, 0);
    b.style_pad_gap(8, 0);
    b.scrollable(false);
    b.event_bubble(true);
    b.flex_flow(LV_FLEX_FLOW_COLUMN);
    b
}

pub fn init(cfg: &GuiConfig) {
    let Some(screen) = screen() else { return };
    let c = settingsrow::page(screen, cfg, "wi_fi");
    let (_, sw) = settingsrow::toggle(c, "wi_fi", |_| switch_changed());
    sw.set_state(LV_STATE_CHECKED, wifi::enabled());
    SWITCH.set(Some(sw));

    let status = Obj::label(c);
    status.width(lv::pct(100));
    status.add_style(&STYLE_TEXT_DIM, 0);
    status.style_text_font(font::ui20(), 0);
    status.style_pad_hor(4, 0);
    status.long_mode(LV_LABEL_LONG_MODE_WRAP);
    STATUS.set(Some(status));

    // Two sections, each a heading over a box of rows; both exist from the
    // start and hide when empty, so a refresh is one clean().
    CURRENT_LABEL.set(Some(make_heading(c, "wifi_current_network")));
    CURRENT_LIST.set(Some(make_rows(c)));
    SECTION_LABEL.set(Some(make_heading(c, "wifi_available_networks")));
    LIST.set(Some(make_rows(c)));

    let (b, icon) = corner_button(screen, cfg, &ICON_WIFI_SEARCH);
    b.on(LV_EVENT_CLICKED, |_| scan_clicked());
    b.add_state(LV_STATE_DISABLED); // until the radio answers
    icon.style_image_opa(OPA_20, 0);
    SCAN_BTN.set(Some(b));
    SCAN_ICON.set(Some(icon));

    // Manual entry shares the corner with scan; scan moves left to make room.
    let (manual_btn, _) = corner_button(screen, cfg, &ICON_PLUS);
    manual_btn.on(LV_EVENT_CLICKED, |_| manual_open());
    b.align(LV_ALIGN_TOP_RIGHT, -(cfg.padding as i32) - CORNER_BTN_SIZE - 12, cfg.padding + cfg.top_bar_height);

    build_password_page(cfg);
    build_manual_page(cfg);
    build_details_page(cfg);

    let t = Timer::new(POLL_MS, |_| poll());
    t.pause();
    POLL.set(Some(t));

    screen.on(LV_EVENT_SCREEN_LOADED, |_| screen_loaded());
    // The control centre switched the radio: the poll follows anyway, this
    // only saves waiting for its next round.
    screen.on(LV_EVENT_REFRESH, |_| {
        if let Some(t) = POLL.get() {
            t.ready();
        }
    });
    screen.on(LV_EVENT_SCREEN_UNLOADED, |_| {
        if let Some(t) = POLL.get() {
            t.pause();
        }
    });
    switcher::attach_back_gesture(Some(screen));
    refresh_status_label();
    rebuild_list();
}

#[cfg(test)]
mod tests {
    use super::*;

    fn net(current: bool, saved: bool, secured: bool, signal: i32) -> Network {
        Network { ssid: "x".into(), signal, bars: 0, secured, saved, current, id: 0 }
    }

    #[test]
    fn states() {
        assert_eq!(row_state(&net(true, true, true, -50)), Some("wifi_network_connected"));
        assert_eq!(row_state(&net(false, true, true, 0)), Some("wifi_saved_out_of_range"));
        assert_eq!(row_state(&net(false, true, false, -60)), Some("wifi_saved"));
        assert_eq!(row_state(&net(false, false, true, -60)), Some("wifi_secured"));
        assert_eq!(row_state(&net(false, false, false, -60)), None);
    }
}
