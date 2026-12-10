//! Wi-Fi on first boot (setupwifi.c): the networks on the air, one tap to
//! join (a passphrase asked for when needed), or Skip. Either way it moves on
//! to the date and time, where the network can set them
//! (timeset::show_first_boot). Skipping leaves the radio as it was found.

use crate::lv::{self, font, sys::*, Image, Obj, Timer, Ui, UiRef, OPA_TRANSP, RADIUS_CIRCLE};
use crate::settings::timeset;
use crate::shell::gui::GuiConfig;
use crate::shell::icons::*;
use crate::shell::keyboard::{self, Accept, Keyboard};
use crate::shell::theme::{STYLE_CARD, STYLE_CARD_PRESSED, STYLE_ICON, STYLE_SCREEN, STYLE_TEXT, STYLE_TEXT_DIM};
use crate::shell::toast;
use sonix_system::core::lang::{tr, trf};
use sonix_system::device::power;
use sonix_system::net::wifi::{self, Fail, Network, Op, State};

const ROW_H: i32 = 76;
const HEADER_BTN: i32 = 56;
const POLL_MS: u32 = 500;
/// A list left alone is scanned again this often, so a network switched on
/// while the page is up appears without a button to ask for it.
const RESCAN_MS: u32 = 10000;
const PASSWORD_KEYBOARD_H: i32 = 316;

static PANEL: Ui<Option<Obj>> = Ui::new(None);
static STATUS: Ui<Option<Obj>> = Ui::new(None);
static LIST: Ui<Option<Obj>> = Ui::new(None);
static POLL_TIMER: Ui<Option<Timer>> = Ui::new(None);
static PW_PANEL: Ui<Option<Obj>> = Ui::new(None);
static PW_TITLE: Ui<Option<Obj>> = Ui::new(None);
static PW_FIELD: Ui<Option<Obj>> = Ui::new(None);
static PW_KEYBOARD: Ui<Option<Keyboard>> = Ui::new(None);

// Manual entry for a router whose SSID is not in any scan.
static MANUAL_BTN: Ui<Option<Obj>> = Ui::new(None);
static MANUAL_PANEL: Ui<Option<Obj>> = Ui::new(None);
static MANUAL_SSID: Ui<Option<Obj>> = Ui::new(None);
static MANUAL_PW: Ui<Option<Obj>> = Ui::new(None);
static MANUAL_KEYBOARD: Ui<Option<Keyboard>> = Ui::new(None);

/// The switch before the page turned it on.
static RADIO_WAS_ON: Ui<bool> = Ui::new(false);
/// A connect asked for from here is under way.
static JOINING: Ui<bool> = Ui::new(false);
/// The network list the rows show.
static DRAWN_SERIAL: Ui<u32> = Ui::new(0);
/// lv tick of the last scan asked for; 0 for none yet.
static LAST_SCAN: Ui<u32> = Ui::new(0);
static PENDING_SSID: UiRef<String> = UiRef::new(String::new());

fn glyph_for_bars(bars: i32) -> &'static Image {
    match bars {
        3 => &ICON_WIFI_MAX,
        2 => &ICON_WIFI_HIGH,
        1 => &ICON_WIFI_LOW,
        _ => &ICON_WIFI_ZERO,
    }
}

/// The line under a network's name.
fn state_key(n: &Network) -> &'static str {
    if n.saved {
        "wifi_saved"
    } else if n.secured {
        "wifi_secured"
    } else {
        "wifi_open"
    }
}

/// Only what is on the air: a saved network out of range cannot be joined
/// from here.
fn shown(n: &Network) -> bool {
    !n.ssid.is_empty() && n.signal != 0
}

/// The status line over the list, when not joining: none with rows to show.
fn list_status(shown: usize, scanning: bool) -> Option<&'static str> {
    match (shown, scanning) {
        (0, true) => Some("wifi_searching_again"),
        (0, false) => Some("wifi_no_networks_found"),
        _ => None,
    }
}

fn status_set(text: &str) {
    if let Some(l) = STATUS.get() {
        l.text(text);
    }
}

fn kb_visible(on: bool) {
    if let Some(kb) = PW_KEYBOARD.get() {
        keyboard::set_visible(kb, on);
    }
}

fn manual_carets_off() {
    for f in [MANUAL_SSID.get(), MANUAL_PW.get()].into_iter().flatten() {
        keyboard::show_caret(f, false);
    }
}

/// On to the date and time, the page put away. A radio that was off before
/// the page is turned off again when no network was joined.
fn finish(joined: bool) {
    if let Some(t) = POLL_TIMER.replace(None) {
        t.delete();
    }
    kb_visible(false);
    if let Some(kb) = MANUAL_KEYBOARD.get() {
        keyboard::set_visible(kb, false);
    }
    manual_carets_off();
    for p in [PW_PANEL.get(), MANUAL_PANEL.get(), MANUAL_BTN.get(), PANEL.get()].into_iter().flatten() {
        p.hidden(true);
    }
    if !joined && !RADIO_WAS_ON.get() {
        wifi::set_enabled(false);
    }
    // The next page holds the screen on itself: nothing is released here, or
    // the panel could blank between the two.
    timeset::show_first_boot();
}

// --- The passphrase ---

fn pw_close() {
    kb_visible(false);
    if let Some(p) = PW_PANEL.get() {
        p.hidden(true);
    }
    if let Some(b) = MANUAL_BTN.get() {
        b.hidden(false);
    }
}

fn join(ssid: &str, psk: &str, hidden: bool) {
    wifi::connect(ssid, psk, hidden);
    JOINING.set(true);
    status_set(&trf("setupwifi_connecting", &[&ssid]));
}

fn pw_accept() {
    let Some(f) = PW_FIELD.get() else { return };
    let psk = f.ta_get_text();
    if psk.is_empty() {
        return;
    }
    pw_close();
    let ssid = PENDING_SSID.with(|s| s.clone());
    join(&ssid, &psk, false);
}

fn ask_password(ssid: &str) {
    PENDING_SSID.with(|s| *s = ssid.to_string());
    let (Some(title), Some(field), Some(panel)) = (PW_TITLE.get(), PW_FIELD.get(), PW_PANEL.get()) else { return };
    title.text(ssid);
    field.ta_text("");
    if let Some(kb) = PW_KEYBOARD.get() {
        keyboard::reset(kb);
        keyboard::set_visible(kb, true);
    }
    panel.hidden(false);
    if let Some(b) = MANUAL_BTN.get() {
        b.hidden(true);
    }
    panel.move_foreground();
}

// --- Manual hidden-network entry ---

fn manual_close() {
    manual_carets_off();
    if let Some(kb) = MANUAL_KEYBOARD.get() {
        keyboard::set_visible(kb, false);
    }
    if let Some(p) = MANUAL_PANEL.get() {
        p.hidden(true);
    }
    if let Some(b) = MANUAL_BTN.get() {
        b.hidden(false);
    }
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
    PENDING_SSID.with(|s| *s = ssid.clone());
    manual_close();
    join(&ssid, &psk, true);
}

fn manual_show() {
    let (Some(ssid), Some(pw), Some(panel), Some(kb)) =
        (MANUAL_SSID.get(), MANUAL_PW.get(), MANUAL_PANEL.get(), MANUAL_KEYBOARD.get())
    else {
        return;
    };
    ssid.ta_text("");
    pw.ta_text("");
    keyboard::reset(kb);
    keyboard::set_visible(kb, true);
    manual_focus_field(ssid);
    panel.hidden(false);
    if let Some(b) = MANUAL_BTN.get() {
        b.hidden(true);
    }
    panel.move_foreground();
}

// --- The networks ---

fn add_row(list: Obj, net: &Network) {
    let row = Obj::button(list);
    row.size(lv::pct(100), ROW_H);
    row.add_style(&STYLE_CARD, 0);
    row.add_style(&STYLE_CARD_PRESSED, LV_STATE_PRESSED);
    row.style_radius(12, 0);
    row.style_border_width(0, 0);
    row.style_shadow_width(0, 0);
    row.style_pad_hor(18, 0);
    row.style_pad_ver(0, 0);
    row.style_pad_column(14, 0);
    row.scrollable(false);
    row.event_bubble(true);
    row.flex_flow(LV_FLEX_FLOW_ROW);
    row.flex_align(LV_FLEX_ALIGN_START, LV_FLEX_ALIGN_CENTER, LV_FLEX_ALIGN_CENTER);
    // A passphrase to ask for: secured and not already known.
    let ask = net.secured && !net.saved;
    let ssid = net.ssid.clone();
    row.on(LV_EVENT_CLICKED, move |_| {
        if ssid.is_empty() || JOINING.get() {
            return;
        }
        if ask {
            ask_password(&ssid);
        } else {
            join(&ssid, "", false);
        }
    });

    let icon = Obj::image(row);
    icon.src(glyph_for_bars(net.bars));
    icon.add_style(&STYLE_ICON, 0);

    let name = Obj::label(row);
    name.text(&net.ssid);
    name.long_mode(LV_LABEL_LONG_MODE_DOTS);
    name.flex_grow(1);
    name.height(font::ui24().line_height());
    name.add_style(&STYLE_TEXT, 0);
    name.style_text_font(font::ui24(), 0);

    let sub = Obj::label(row);
    sub.text(&tr(state_key(net)));
    sub.add_style(&STYLE_TEXT_DIM, 0);
    sub.style_text_font(font::ui20(), 0);
}

fn rebuild_list() {
    let Some(list) = LIST.get() else { return };
    list.clean();
    let mut n = 0;
    for net in wifi::networks().iter().filter(|n| shown(n)) {
        add_row(list, net);
        n += 1;
    }
    if !JOINING.get() {
        status_set(&list_status(n, wifi::scan_running()).map(tr).unwrap_or_default());
    }
}

fn poll() {
    let status = wifi::status();
    let (op, ssid) = wifi::take_op_result();
    if op == Op::Ok || (status.state == State::Connected && !JOINING.get()) {
        // Joined, from here or by the radio itself to a network it knew. The
        // toast comes after the next page, so it is drawn over it.
        finish(true);
        toast::success(if ssid.is_empty() { &status.ssid } else { &ssid });
        return;
    }
    if op == Op::Failed {
        JOINING.set(false);
        let wrong_key = wifi::last_failure() == Fail::WrongKey;
        let why = if wrong_key { "wifi_incorrect_password" } else { "wifi_connection_failed" };
        status_set(&tr(why));
        let pending = PENDING_SSID.with(|s| s.clone());
        if wrong_key && !pending.is_empty() {
            ask_password(&pending);
        }
        // After the passphrase panel, so the toast is drawn over it.
        toast::error(why);
        return;
    }
    if !wifi::enabled() || wifi::busy() {
        status_set(&tr("turning_on"));
        return;
    }
    let now = unsafe { lv_tick_get() };
    let last = LAST_SCAN.get();
    if !JOINING.get() && !wifi::scan_running() && (last == 0 || now.wrapping_sub(last) >= RESCAN_MS) {
        LAST_SCAN.set(now.max(1));
        wifi::scan_start();
    }
    let serial = wifi::networks_serial();
    if serial != DRAWN_SERIAL.get() {
        DRAWN_SERIAL.set(serial);
        rebuild_list();
    }
}

/// Brings the page up. On a device without Wi-Fi it goes straight on to the
/// date and time; with a network already joined, the first poll does.
pub fn show() {
    let (Some(panel), Some(list)) = (PANEL.get(), LIST.get()) else {
        timeset::show_first_boot();
        return;
    };
    if !wifi::available() {
        timeset::show_first_boot();
        return;
    }
    let was_on = wifi::enabled();
    RADIO_WAS_ON.set(was_on);
    if !was_on {
        wifi::set_enabled(true);
    }
    JOINING.set(false);
    PENDING_SSID.with(|s| s.clear());
    LAST_SCAN.set(0);
    DRAWN_SERIAL.set(wifi::networks_serial().wrapping_sub(1)); // the first poll draws the list
    list.clean();
    status_set(&tr("wifi_searching_again"));
    panel.hidden(false);
    panel.move_foreground();
    if let Some(b) = MANUAL_BTN.get() {
        b.hidden(false);
        b.move_foreground();
    }
    power::hold_screen_on(true);
    if POLL_TIMER.get().is_none() {
        POLL_TIMER.set(Some(Timer::new(POLL_MS, |_| poll())));
    }
    poll();
}

fn top_panel(cfg: &GuiConfig) -> Obj {
    let p = Obj::new_obj(lv::layer_top());
    p.size(cfg.screen_width, cfg.screen_height);
    p.align(LV_ALIGN_TOP_LEFT, 0, 0);
    p.add_style(&STYLE_SCREEN, 0);
    p.style_border_width(0, 0);
    p.style_radius(0, 0);
    p.scrollable(false);
    p.hidden(true);
    p
}

fn build_password_panel(cfg: &GuiConfig) {
    let pw = top_panel(cfg);
    pw.style_pad_all(0, 0);

    let back = Obj::button(pw);
    back.size(HEADER_BTN, HEADER_BTN);
    back.align(LV_ALIGN_TOP_LEFT, cfg.padding, cfg.padding);
    back.style_bg_opa(OPA_TRANSP, 0);
    back.style_border_width(0, 0);
    back.style_shadow_width(0, 0);
    back.style_pad_all(0, 0);
    back.on(LV_EVENT_CLICKED, |_| pw_close());
    let bi = Obj::image(back);
    bi.src(&ICON_CHEVRON_LEFT);
    bi.add_style(&STYLE_ICON, 0);
    bi.center();

    let title = Obj::label(pw);
    title.long_mode(LV_LABEL_LONG_MODE_DOTS);
    title.width(cfg.screen_width - 2 * cfg.padding - HEADER_BTN - 14);
    title.add_style(&STYLE_TEXT, 0);
    title.style_text_font(font::ui32(), 0);
    title.align(
        LV_ALIGN_TOP_LEFT,
        cfg.padding + HEADER_BTN + 14,
        cfg.padding + (HEADER_BTN - font::ui32().line_height()) / 2,
    );

    let top = cfg.padding + HEADER_BTN + cfg.padding;
    let hint = Obj::label(pw);
    hint.text(&tr("wifi_network_password"));
    hint.add_style(&STYLE_TEXT_DIM, 0);
    hint.style_text_font(font::ui22(), 0);
    hint.align(LV_ALIGN_TOP_LEFT, cfg.padding, top);

    let field = Obj::textarea(pw);
    field.ta_one_line(true);
    field.ta_placeholder(&tr("password"));
    field.size(cfg.screen_width - 2 * cfg.padding, 62);
    field.scrollbar_mode(LV_SCROLLBAR_MODE_OFF);
    field.align(LV_ALIGN_TOP_LEFT, cfg.padding, top + 36);
    field.add_style(&STYLE_CARD, 0);
    field.style_radius(12, 0);
    field.style_border_width(0, 0);
    field.style_shadow_width(0, 0);
    field.style_pad_all(14, 0);
    field.style_text_font(font::ui24(), 0);
    keyboard::style_caret(field);
    keyboard::style_password(field, 0);

    let kb = keyboard::create(pw, cfg.screen_width, PASSWORD_KEYBOARD_H, field, Accept::Text("ok"), pw_accept);

    PW_PANEL.set(Some(pw));
    PW_TITLE.set(Some(title));
    PW_FIELD.set(Some(field));
    PW_KEYBOARD.set(Some(kb));
}

fn build_manual_panel(cfg: &GuiConfig) {
    let p = top_panel(cfg);
    p.style_pad_all(0, 0);

    let back = Obj::button(p);
    back.size(HEADER_BTN, HEADER_BTN);
    back.align(LV_ALIGN_TOP_LEFT, cfg.padding, cfg.padding);
    back.style_bg_opa(OPA_TRANSP, 0);
    back.style_border_width(0, 0);
    back.style_shadow_width(0, 0);
    back.style_pad_all(0, 0);
    back.on(LV_EVENT_CLICKED, |_| manual_close());
    let bi = Obj::image(back);
    bi.src(&ICON_CHEVRON_LEFT);
    bi.add_style(&STYLE_ICON, 0);
    bi.center();

    let title = Obj::label(p);
    title.text(&tr("wifi_add_network"));
    title.long_mode(LV_LABEL_LONG_MODE_DOTS);
    title.width(cfg.screen_width - 2 * cfg.padding - HEADER_BTN - 14);
    title.add_style(&STYLE_TEXT, 0);
    title.style_text_font(font::ui32(), 0);
    title.align(
        LV_ALIGN_TOP_LEFT,
        cfg.padding + HEADER_BTN + 14,
        cfg.padding + (HEADER_BTN - font::ui32().line_height()) / 2,
    );

    let top = cfg.padding + HEADER_BTN + cfg.padding;
    let ssid_hint = Obj::label(p);
    ssid_hint.text(&tr("wifi_network_name"));
    ssid_hint.add_style(&STYLE_TEXT_DIM, 0);
    ssid_hint.style_text_font(font::ui22(), 0);
    ssid_hint.align(LV_ALIGN_TOP_LEFT, cfg.padding, top);

    let ssid = Obj::textarea(p);
    ssid.ta_one_line(true);
    ssid.ta_max_length(32);
    ssid.ta_placeholder(&tr("wifi_network_name"));
    ssid.size(cfg.screen_width - 2 * cfg.padding, 62);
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

    let pw_top = top + 36 + 62 + 12;
    let pw_hint = Obj::label(p);
    pw_hint.text(&tr("wifi_network_password"));
    pw_hint.add_style(&STYLE_TEXT_DIM, 0);
    pw_hint.style_text_font(font::ui22(), 0);
    pw_hint.align(LV_ALIGN_TOP_LEFT, cfg.padding, pw_top);

    let pw = Obj::textarea(p);
    pw.ta_one_line(true);
    pw.ta_placeholder(&tr("password"));
    pw.size(cfg.screen_width - 2 * cfg.padding, 62);
    pw.scrollbar_mode(LV_SCROLLBAR_MODE_OFF);
    pw.align(LV_ALIGN_TOP_LEFT, cfg.padding, pw_top + 36);
    pw.add_style(&STYLE_CARD, 0);
    pw.style_radius(12, 0);
    pw.style_border_width(0, 0);
    pw.style_shadow_width(0, 0);
    pw.style_pad_all(14, 0);
    pw.style_text_font(font::ui24(), 0);
    keyboard::style_caret(pw);
    keyboard::style_password(pw, 0);
    pw.on(LV_EVENT_CLICKED, move |_| manual_focus_field(pw));

    let kb = keyboard::create(p, cfg.screen_width, PASSWORD_KEYBOARD_H, ssid, Accept::Text("ok"), manual_accept);

    MANUAL_PANEL.set(Some(p));
    MANUAL_SSID.set(Some(ssid));
    MANUAL_PW.set(Some(pw));
    MANUAL_KEYBOARD.set(Some(kb));
}

/// No screen of its own: a panel on the top layer.
pub fn screen() -> Option<Obj> {
    None
}

pub fn init(cfg: &GuiConfig) {
    let panel = top_panel(cfg);
    panel.style_pad_all(cfg.padding, 0);
    panel.style_pad_top(cfg.padding * 2, 0);
    panel.flex_flow(LV_FLEX_FLOW_COLUMN);
    panel.flex_align(LV_FLEX_ALIGN_START, LV_FLEX_ALIGN_CENTER, LV_FLEX_ALIGN_CENTER);
    panel.style_pad_gap(14, 0);

    let title = Obj::label(panel);
    title.text(&tr("setupwifi_title"));
    title.add_style(&STYLE_TEXT, 0);
    title.style_text_font(font::ui32(), 0);

    let note = Obj::label(panel);
    note.text(&tr("setupwifi_note"));
    note.long_mode(LV_LABEL_LONG_MODE_WRAP);
    note.width(lv::pct(100));
    note.style_text_align(LV_TEXT_ALIGN_CENTER, 0);
    note.add_style(&STYLE_TEXT_DIM, 0);
    note.style_text_font(font::ui20(), 0);

    let status = Obj::label(panel);
    status.long_mode(LV_LABEL_LONG_MODE_WRAP);
    status.width(lv::pct(100));
    status.style_text_align(LV_TEXT_ALIGN_CENTER, 0);
    status.add_style(&STYLE_TEXT_DIM, 0);
    status.style_text_font(font::ui20(), 0);
    status.text("");

    let list = Obj::new_obj(panel);
    list.width(lv::pct(100));
    list.flex_grow(1);
    list.style_bg_opa(OPA_TRANSP, 0);
    list.style_border_width(0, 0);
    list.style_pad_all(0, 0);
    list.style_pad_gap(8, 0);
    list.flex_flow(LV_FLEX_FLOW_COLUMN);
    list.scroll_dir(LV_DIR_VER);
    list.scrollbar_mode(LV_SCROLLBAR_MODE_AUTO);

    let skip = Obj::button(panel);
    skip.size(228, 64);
    skip.add_style(&STYLE_CARD, 0);
    skip.add_style(&STYLE_CARD_PRESSED, LV_STATE_PRESSED);
    skip.style_radius(RADIUS_CIRCLE, 0);
    skip.style_border_width(0, 0);
    skip.style_shadow_width(0, 0);
    skip.on(LV_EVENT_CLICKED, |_| finish(false));
    let sl = Obj::label(skip);
    sl.text(&tr("setupwifi_skip"));
    sl.add_style(&STYLE_TEXT, 0);
    sl.style_text_font(font::ui24(), 0);
    sl.center();

    PANEL.set(Some(panel));
    STATUS.set(Some(status));
    LIST.set(Some(list));
    build_password_panel(cfg);
    build_manual_panel(cfg);

    // The button that opens manual entry. On the top layer so it sits over the
    // page; hidden until the page is shown.
    let btn = Obj::button(lv::layer_top());
    btn.size(HEADER_BTN, HEADER_BTN);
    btn.align(LV_ALIGN_TOP_RIGHT, -cfg.padding, cfg.padding);
    btn.style_bg_opa(OPA_TRANSP, 0);
    btn.style_border_width(0, 0);
    btn.style_shadow_width(0, 0);
    btn.style_pad_all(0, 0);
    btn.on(LV_EVENT_CLICKED, |_| manual_show());
    let plus = Obj::image(btn);
    plus.src(&ICON_PLUS);
    plus.add_style(&STYLE_ICON, 0);
    plus.center();
    btn.hidden(true);
    MANUAL_BTN.set(Some(btn));
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn rows_and_status() {
        let mut n = Network { ssid: "a".into(), signal: -60, secured: true, ..Default::default() };
        assert!(shown(&n));
        assert_eq!(state_key(&n), "wifi_secured");
        n.saved = true;
        assert_eq!(state_key(&n), "wifi_saved");
        n.signal = 0;
        assert!(!shown(&n));
        assert_eq!(list_status(0, true), Some("wifi_searching_again"));
        assert_eq!(list_status(0, false), Some("wifi_no_networks_found"));
        assert_eq!(list_status(2, true), None);
    }

    #[test]
    fn page_builds() {
        use crate::testutil::{with_lvgl, H, W};
        with_lvgl(|| {
            let cfg = GuiConfig { screen_width: W, screen_height: H, padding: 12, top_bar_height: 48, sd_root_path: "/tmp".into() };
            init(&cfg);
            let list = LIST.get().unwrap();
            add_row(list, &Network { ssid: "net".into(), signal: -50, bars: 2, secured: true, ..Default::default() });
            ask_password("net");
            pw_close();
            lv::screen_active().send_event(LV_EVENT_SCREEN_LOADED, std::ptr::null_mut());
            // Left on the top layer, hidden: the keyboard keeps a registry.
            assert!(PANEL.get().unwrap().is_hidden());
        });
    }
}
