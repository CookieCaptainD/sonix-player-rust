//! The Bluetooth page (btsettings.c): the radio switch, the paired and found
//! devices, scanning, pairing with its watch, renaming a device, and the
//! corner buttons into receiver mode and the audio page.

use crate::lv::{self, font, sys::*, Obj, Timer, Ui, UiRef, OPA_20, OPA_50, OPA_60, OPA_70, OPA_COVER, OPA_TRANSP, SIZE_CONTENT};
use crate::screens;
use crate::shell::gui::{self, GuiConfig};
use crate::shell::icons::*;
use crate::shell::keyboard::{self, Accept, Keyboard};
use crate::shell::popover::{self, Item};
use crate::shell::theme::{self, theme, STYLE_CARD, STYLE_CARD_PRESSED, STYLE_ICON, STYLE_SCREEN, STYLE_TEXT, STYLE_TEXT_DIM};
use crate::shell::{settingsrow, spinner, switcher, toast, topbar};
use sonix_system::bluetooth::bluetooth::{self, Device, Op};
use sonix_system::core::lang::{tr, trf};

const POLL_MS: u32 = 500;
const ROW_H: i32 = 76;
const CORNER_BTN_SIZE: i32 = 56;
const RENAME_CANCEL_SIZE: i32 = 56;

static BT_SWITCH: Ui<Option<Obj>> = Ui::new(None);
static STATUS_LABEL: Ui<Option<Obj>> = Ui::new(None);
static PAIRED_LABEL: Ui<Option<Obj>> = Ui::new(None);
static PAIRED_LIST: Ui<Option<Obj>> = Ui::new(None);
static FOUND_LABEL: Ui<Option<Obj>> = Ui::new(None);
static FOUND_LIST: Ui<Option<Obj>> = Ui::new(None);
/// (button, icon) of the scan and the receiver corner buttons.
static SCAN_BTN: Ui<Option<(Obj, Obj)>> = Ui::new(None);
static RECEIVER_BTN: Ui<Option<(Obj, Obj)>> = Ui::new(None);
static POLL: Ui<Option<Timer>> = Ui::new(None);
static DRAWN_SERIAL: Ui<u32> = Ui::new(u32::MAX);
static DRAWN_ENABLED: Ui<bool> = Ui::new(false);

/// The device a popover is about. Copied, so the list can be rebuilt under it.
static MENU_MAC: UiRef<String> = UiRef::new(String::new());

/// The last action requested. The radio reports the same "it worked" for
/// connect, disconnect and forget alike, so this is what picks the wording of
/// the confirmation. The confirmation names the action, not the device, which
/// the list already shows two lines below.
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
enum Action {
    None,
    Connect,
    Disconnect,
    Forget,
}
static LAST_ACTION: Ui<Action> = Ui::new(Action::None);

/// The page's screen, once built.
pub fn screen() -> Option<Obj> {
    screens::BTSETTINGS.get()
}

fn menu_mac() -> String {
    MENU_MAC.with(|m| m.clone())
}

// ---------------------------------------------------------------------------
// Pairing watch
//
// Pairing is the slowest action on this page: bluez has to rediscover the
// device, pair it, and only then bring the A2DP link up -- half a minute on a
// good day. A timed toast would expire long before the answer, leaving no way
// to tell a slow success from a silent failure.
//
// The notice therefore stays up until the device is actually connected -- not
// paired, not "the command returned" -- watched by this timer. It is separate
// from the page poll because it must survive leaving the page: the modal lives
// on the top layer and would otherwise sit over whatever screen follows.
// ---------------------------------------------------------------------------

const PAIRING_WATCH_MS: u32 = 300;
const PAIRING_TIMEOUT_MS: u32 = 90_000;

static PAIRING_TIMER: Ui<Option<Timer>> = Ui::new(None);
static PAIRING_MAC: UiRef<String> = UiRef::new(String::new());
static PAIRING_STARTED_MS: Ui<u32> = Ui::new(0);

fn tick() -> u32 {
    unsafe { lv_tick_get() }
}

fn pairing_watch_active() -> bool {
    PAIRING_TIMER.get().is_some()
}

fn pairing_watch_stop() {
    if let Some(t) = PAIRING_TIMER.replace(None) {
        t.delete();
    }
    gui::modal_hide();
    PAIRING_MAC.with(|m| m.clear());
}

/// True only once the link is really up: the paired list carries the
/// Connected flag bluez publishes, the same source the list is drawn from.
fn pairing_device_connected() -> bool {
    let mac = PAIRING_MAC.with(|m| m.clone());
    bluetooth::paired().iter().any(|d| d.connected && d.mac == mac)
}

fn pairing_watch() {
    if PAIRING_MAC.with(|m| m.is_empty()) {
        pairing_watch_stop();
        return;
    }
    if pairing_device_connected() {
        bluetooth::take_op_result(); // consumed here so the page poll does not toast it too
        pairing_watch_stop();
        toast::success("bt_device_connected");
        topbar::refresh_radios();
        return;
    }
    // The worker gave up before the link came up.
    if bluetooth::take_op_result().0 == Op::Failed {
        pairing_watch_stop();
        gui::notify_popup("bt_pairing_failed");
        return;
    }
    // The radio was switched off, or nothing ever came of the request.
    if !bluetooth::enabled() || tick().wrapping_sub(PAIRING_STARTED_MS.get()) > PAIRING_TIMEOUT_MS {
        pairing_watch_stop();
        gui::notify_popup("bt_pairing_failed");
    }
}

fn pairing_watch_start(mac: &str, name: &str) {
    if let Some(t) = PAIRING_TIMER.replace(None) {
        t.delete();
    }
    PAIRING_MAC.with(|m| *m = mac.to_owned());
    PAIRING_STARTED_MS.set(tick());
    // The Bluetooth glyph in the default accent blue, regardless of the accent
    // the user picked elsewhere: here the colour identifies the radio rather
    // than decorating the screen.
    gui::modal_show(Some(&ICON_BLUETOOTH_CONNECTING), theme::accent_preset(0), Some("pairing"), (!name.is_empty()).then_some(name));
    PAIRING_TIMER.set(Some(Timer::new(PAIRING_WATCH_MS, |_| pairing_watch())));
}

// ---------------------------------------------------------------------------
// The single status line
// ---------------------------------------------------------------------------

fn refresh_status_label() {
    let Some(l) = STATUS_LABEL.get() else { return };
    let text = if !bluetooth::available() {
        tr("bt_no_hardware")
    } else if bluetooth::busy() {
        tr(if bluetooth::enabled() { "turning_on" } else { "bt_turning_off" })
    } else if bluetooth::enabled() {
        // Once the radio is up the lists already say which devices exist and
        // which one is connected, so this line only reports the visible name.
        trf("bt_visible_as", &[&bluetooth::local_name()])
    } else {
        tr("bt_bluetooth_off")
    };
    l.text(&text);
}

// ---------------------------------------------------------------------------
// Renaming a device
//
// The name a paired device is shown under on this player, kept by bluez with
// the pairing. A sheet over the page with the field and the keyboard, as for
// the player's own name. Emptied, the field gives the device back the name it
// announces itself.
// ---------------------------------------------------------------------------

static RENAME_LAYER: Ui<Option<Obj>> = Ui::new(None);
static RENAME_FIELD: Ui<Option<Obj>> = Ui::new(None);
static RENAME_KEYBOARD: Ui<Option<Keyboard>> = Ui::new(None);
/// The device being renamed. Its own copy: the popover's can change under the
/// sheet if another row's menu is opened from behind it.
static RENAME_MAC: UiRef<String> = UiRef::new(String::new());

fn rename_layer_hide() {
    if let Some(l) = RENAME_LAYER.get() {
        l.hidden(true);
    }
    switcher::back_btn_force_hidden(false);
}

fn rename_accept() {
    let typed = RENAME_FIELD.get().map(|f| f.ta_get_text()).unwrap_or_default();
    rename_layer_hide();
    let mac = RENAME_MAC.with(|m| m.clone());
    if bluetooth::rename(&mac, &typed) {
        toast::success("bt_name_changed");
    } else {
        toast::error("bt_bluetooth_off");
    }
}

fn rename_action() {
    let (Some(layer), Some(field)) = (RENAME_LAYER.get(), RENAME_FIELD.get()) else { return };
    let mac = menu_mac();
    // The field starts with the name the list shows.
    let current = bluetooth::paired().into_iter().find(|d| d.mac == mac).map(|d| d.name).unwrap_or_default();
    RENAME_MAC.with(|m| *m = mac);
    field.ta_text(&current);
    if let Some(kb) = RENAME_KEYBOARD.get() {
        keyboard::reset(kb);
    }
    layer.hidden(false);
    layer.move_foreground();
    // The sheet has its own close in the corner, and the chevron under it would
    // leave the page without putting the keyboard away.
    switcher::back_btn_force_hidden(true);
}

fn build_rename_layer(scr: Obj, cfg: &GuiConfig) {
    let layer = Obj::new_obj(scr);
    layer.size(lv::pct(100), lv::pct(100));
    layer.align(LV_ALIGN_TOP_LEFT, 0, 0);
    layer.add_style(&STYLE_SCREEN, 0);
    layer.style_bg_opa(OPA_COVER, 0);
    layer.style_border_width(0, 0);
    layer.style_radius(0, 0);
    layer.style_pad_all(0, 0);
    layer.scrollable(false);
    layer.hidden(true);
    RENAME_LAYER.set(Some(layer));

    let heading = Obj::label(layer);
    heading.text(&tr("rename"));
    heading.add_style(&STYLE_TEXT, 0);
    heading.style_text_font(font::ui24(), 0);
    heading.align(LV_ALIGN_TOP_LEFT, cfg.padding, cfg.padding + cfg.top_bar_height + 10);

    let cancel = Obj::button(layer);
    cancel.size(RENAME_CANCEL_SIZE, RENAME_CANCEL_SIZE);
    cancel.align(LV_ALIGN_TOP_RIGHT, -cfg.padding, cfg.padding + cfg.top_bar_height);
    cancel.style_bg_opa(OPA_TRANSP, 0);
    cancel.style_border_width(0, 0);
    cancel.style_shadow_width(0, 0);
    cancel.style_pad_all(0, 0);
    cancel.on(LV_EVENT_CLICKED, |_| rename_layer_hide());
    let icon = Obj::image(cancel);
    icon.src(&*ICON_CLOSE);
    icon.add_style(&STYLE_ICON, 0);
    icon.center();

    let field = Obj::textarea(layer);
    field.ta_one_line(true);
    // One under bluez's own limit, so a name that fits the field is a name the
    // device keeps whole.
    field.ta_max_length((bluetooth::NAME_MAX - 1) as u32);
    field.ta_placeholder(&tr("name"));
    field.size(cfg.screen_width - 2 * cfg.padding, 62);
    field.scrollbar_mode(LV_SCROLLBAR_MODE_OFF);
    field.align(LV_ALIGN_TOP_LEFT, cfg.padding, cfg.padding + cfg.top_bar_height + 60);
    field.add_style(&STYLE_CARD, 0);
    field.style_radius(12, 0);
    field.style_border_width(0, 0);
    field.style_shadow_width(0, 0);
    field.style_pad_all(14, 0);
    field.style_text_font(font::ui24(), 0);
    keyboard::style_caret(field);
    RENAME_FIELD.set(Some(field));
    RENAME_KEYBOARD.set(Some(keyboard::create(layer, cfg.screen_width, 316, field, Accept::Text("ok"), rename_accept)));
}

// ---------------------------------------------------------------------------
// Actions and the device menu
// ---------------------------------------------------------------------------

fn act(action: Action) {
    LAST_ACTION.set(action);
    let mac = menu_mac();
    match action {
        Action::Connect => bluetooth::connect(&mac),
        Action::Disconnect => bluetooth::disconnect(&mac),
        Action::Forget => bluetooth::forget(&mac),
        Action::None => {}
    }
}

fn show_device_menu(anchor: Obj, mac: &str, connected: bool) {
    MENU_MAC.with(|m| *m = mac.to_owned());
    let items = [
        if connected { Item::new("disconnect", || act(Action::Disconnect)) } else { Item::new("connect", || act(Action::Connect)) },
        Item::new("rename", rename_action),
        Item::new("bt_forget", || act(Action::Forget)),
    ];
    popover::show(anchor, &items);
}

fn found_row_clicked(mac: &str) {
    if switcher::back_drag_active() || pairing_watch_active() {
        return;
    }
    // Looked up before pairing starts: the pairing notice should name the
    // headphones, not their address.
    let name = bluetooth::found().into_iter().find(|d| d.mac == mac).map(|d| d.name).unwrap_or_default();
    bluetooth::pair(mac);
    pairing_watch_start(mac, &name);
}

// ---------------------------------------------------------------------------
// The lists
// ---------------------------------------------------------------------------

fn add_row(parent: Obj, device: &Device, paired_section: bool) {
    let row = Obj::button(parent);
    row.width(lv::pct(100));
    row.height(ROW_H);
    row.add_style(&STYLE_CARD, 0);
    row.add_style(&STYLE_CARD_PRESSED, LV_STATE_PRESSED);
    row.style_radius(12, 0);
    row.style_border_width(0, 0);
    row.style_shadow_width(0, 0);
    row.style_pad_hor(18, 0);
    row.style_pad_ver(0, 0);
    row.event_bubble(true);
    row.scrollable(false);
    row.flex_flow(LV_FLEX_FLOW_ROW);
    row.flex_align(LV_FLEX_ALIGN_START, LV_FLEX_ALIGN_CENTER, LV_FLEX_ALIGN_CENTER);
    row.style_pad_column(14, 0);

    let connected = device.connected;
    let mac = device.mac.clone();
    if paired_section {
        // A tap on a paired device connects it. On the connected one a tap
        // opens the menu instead, since connecting again would be a no-op; the
        // same menu is reachable everywhere through the dots or a long press.
        let m = mac.clone();
        row.on(LV_EVENT_CLICKED, move |e| {
            if switcher::back_drag_active() || m.is_empty() {
                return;
            }
            if connected {
                show_device_menu(e.current_target(), &m, true);
            } else {
                MENU_MAC.with(|x| *x = m.clone());
                act(Action::Connect);
            }
        });
        let m = mac.clone();
        row.on(LV_EVENT_LONG_PRESSED, move |e| {
            if !m.is_empty() {
                show_device_menu(e.current_target(), &m, connected);
            }
        });
    } else {
        let m = mac.clone();
        row.on(LV_EVENT_CLICKED, move |_| {
            if !m.is_empty() {
                found_row_clicked(&m);
            }
        });
    }

    let icon = Obj::image(row);
    icon.src(&*ICON_BLUETOOTH_STATUS);
    icon.add_style(&STYLE_ICON, 0);
    icon.style_image_recolor_opa(OPA_COVER, 0);
    if connected {
        icon.style_image_recolor(theme().accent, 0);
    } else if !paired_section {
        icon.style_image_opa(OPA_60, 0);
    }

    // Name on a single line, without the MAC address under it: what matters is
    // the name and whether the device is connected.
    let name = Obj::label(row);
    name.text(&device.name);
    name.long_mode(LV_LABEL_LONG_MODE_DOTS);
    name.flex_grow(1);
    name.height(font::ui24().line_height());
    name.add_style(&STYLE_TEXT, 0);
    name.style_text_font(font::ui24(), 0);

    if connected {
        let state = Obj::label(row);
        state.text(&tr("connected"));
        state.add_style(&STYLE_TEXT_DIM, 0);
        state.style_text_font(font::ui20(), 0);
        state.style_text_color(theme().accent, 0);
    }

    // Three dots on every known device, connected or merely paired: a tap on
    // the row connects, so disconnect and forget need somewhere else to live.
    if paired_section {
        let menu_btn = Obj::button(row);
        menu_btn.size(44, 56);
        menu_btn.style_bg_opa(OPA_TRANSP, 0);
        menu_btn.style_border_width(0, 0);
        menu_btn.style_shadow_width(0, 0);
        menu_btn.style_pad_all(0, 0);
        menu_btn.on(LV_EVENT_CLICKED, move |e| {
            if !switcher::back_drag_active() && !mac.is_empty() {
                show_device_menu(e.current_target(), &mac, connected);
            }
        });
        let dots = Obj::image(menu_btn);
        dots.src(&*ICON_ELLIPSIS_VERTICAL);
        dots.add_style(&STYLE_ICON, 0);
        dots.style_image_opa(OPA_70, 0);
        dots.center();
    }
}

/// `spin` puts a spinner left of the text: without something moving, "nothing
/// here" and "still searching" read the same.
fn add_placeholder(parent: Obj, text: &str, spin: bool) {
    let row = Obj::new_obj(parent);
    row.remove_style_all();
    row.width(lv::pct(100));
    row.height(SIZE_CONTENT);
    row.style_pad_top(4, 0);
    row.style_pad_column(10, 0);
    row.scrollable(false);
    row.flex_flow(LV_FLEX_FLOW_ROW);
    row.flex_align(LV_FLEX_ALIGN_START, LV_FLEX_ALIGN_CENTER, LV_FLEX_ALIGN_CENTER);
    if spin {
        spinner::create(row, &ICON_LOADER_SMALL);
    }
    let label = Obj::label(row);
    label.text(&tr(text));
    label.add_style(&STYLE_TEXT_DIM, 0);
    label.style_text_font(font::ui22(), 0);
}

fn rebuild_lists() {
    let (Some(paired_list), Some(found_list)) = (PAIRED_LIST.get(), FOUND_LIST.get()) else { return };
    let (paired_label, found_label) = (PAIRED_LABEL.obj(), FOUND_LABEL.obj());
    paired_list.clean();
    found_list.clean();

    if !(bluetooth::enabled() && bluetooth::available()) {
        paired_label.hidden(true);
        found_label.hidden(true);
        return;
    }
    paired_label.hidden(false);

    let paired = bluetooth::paired();
    if paired.is_empty() {
        add_placeholder(paired_list, "bt_none", false);
    }
    for d in &paired {
        add_row(paired_list, d, true);
    }

    // The "other devices" heading appears only once a scan is running or has
    // found something: a heading over an empty box with an instruction under it
    // is three lines of furniture repeating what the corner button says.
    let found = bluetooth::found();
    if found.is_empty() {
        let scanning = bluetooth::scan_running();
        found_label.hidden(!scanning);
        if scanning {
            add_placeholder(found_list, "searching", true);
        }
        return;
    }
    found_label.hidden(false);
    for d in &found {
        add_row(found_list, d, false);
    }
}

// ---------------------------------------------------------------------------
// Controls
// ---------------------------------------------------------------------------

fn switch_changed(on: bool) {
    if on && !bluetooth::available() {
        if let Some(sw) = BT_SWITCH.get() {
            sw.set_state(LV_STATE_CHECKED, false);
        }
        gui::notify_popup("bt_bluetooth_not_available");
        return;
    }
    bluetooth::set_enabled(on);
    refresh_status_label();
    rebuild_lists();
    topbar::refresh_radios();
}

/// The radio is up and answering, which is not the same as the switch being
/// on: that is true from the moment it is tapped and stays true for the ten
/// seconds the stack needs to load. A scan started in that window finds
/// nothing and looks broken, so the scan button stays disabled until this holds.
fn radio_ready() -> bool {
    bluetooth::available() && bluetooth::enabled() && !bluetooth::busy()
}

/// The receiver page is a trap once it is receiving, so it is not somewhere to
/// arrive by accident with the radio off.
fn receiver_clicked() {
    if !radio_ready() {
        return;
    }
    // With headphones on the other end this device is the source, and receiver
    // mode is the opposite arrangement: the output is already taken and there
    // is nothing for a phone to stream into, so the page is not opened at all.
    if bluetooth::audio_active() {
        gui::notify_popup("bt_disconnect_headphones_first");
        return;
    }
    if let Some(s) = screens::BTRECEIVERPAGE.get() {
        switcher::switch_screen(s);
    }
}

fn scan_clicked() {
    if !radio_ready() {
        return;
    }
    if bluetooth::scan_running() {
        bluetooth::scan_stop();
    } else {
        bluetooth::scan_start();
    }
    refresh_status_label();
    rebuild_lists();
}

/// The toast for a finished operation, by the action that asked for it.
fn result_text(action: Action) -> &'static str {
    match action {
        Action::Connect => "bt_device_connected",
        Action::Disconnect => "bt_device_disconnected",
        Action::Forget => "bt_device_removed",
        Action::None => "done",
    }
}

fn poll() {
    let on = bluetooth::enabled();
    if let Some(sw) = BT_SWITCH.get() {
        if sw.checked() != on {
            sw.set_state(LV_STATE_CHECKED, on);
        }
    }
    refresh_status_label();

    let serial = bluetooth::devices_serial();
    if serial != DRAWN_SERIAL.get() || on != DRAWN_ENABLED.get() {
        DRAWN_SERIAL.set(serial);
        DRAWN_ENABLED.set(on);
        rebuild_lists();
    }

    // The corner buttons: disabled while the stack is still loading, faded
    // while a sweep is running (tapping scan then stops it), solid otherwise.
    let ready = radio_ready();
    let opa = if !ready { OPA_20 } else if bluetooth::scan_running() { OPA_50 } else { OPA_COVER };
    for (btn, icon) in [SCAN_BTN.get(), RECEIVER_BTN.get()].into_iter().flatten() {
        btn.set_state(LV_STATE_DISABLED, !ready);
        icon.style_image_opa(opa, 0);
    }

    // While a pairing is in flight its own watcher owns the result: consuming
    // it here too would mean whichever timer ran first swallowed it.
    if pairing_watch_active() {
        return;
    }
    match bluetooth::take_op_result().0 {
        Op::Ok => {
            toast::success(result_text(LAST_ACTION.replace(Action::None)));
            topbar::refresh_radios();
        }
        Op::Failed => {
            LAST_ACTION.set(Action::None);
            gui::notify_popup("bt_connect_failed");
        }
        _ => {}
    }
}

/// Corner buttons, laid out from the right edge as on the Music page.
fn corner_button(scr: Obj, cfg: &GuiConfig, slot: i32, glyph: &'static Icon) -> (Obj, Obj) {
    let b = Obj::button(scr);
    b.size(CORNER_BTN_SIZE, CORNER_BTN_SIZE);
    b.style_bg_opa(OPA_TRANSP, 0);
    b.style_border_width(0, 0);
    b.style_shadow_width(0, 0);
    b.style_pad_all(0, 0);
    b.align(LV_ALIGN_TOP_RIGHT, -cfg.padding - slot * (CORNER_BTN_SIZE + 6), cfg.padding + cfg.top_bar_height);
    let icon = Obj::image(b);
    icon.src(&**glyph);
    icon.add_style(&STYLE_ICON, 0);
    icon.center();
    (b, icon)
}

/// A heading and the box under it. Returns (heading, box).
fn make_section(container: Obj, title: &str) -> (Obj, Obj) {
    let label = Obj::label(container);
    label.text(&tr(title));
    // Full width, otherwise the page's centring flex pulls the heading inward.
    label.width(lv::pct(100));
    label.add_style(&STYLE_TEXT_DIM, 0);
    label.style_text_font(font::ui22(), 0);
    label.style_pad_top(6, 0);
    label.style_pad_hor(4, 0);

    let b = Obj::new_obj(container);
    b.width(lv::pct(100));
    b.height(SIZE_CONTENT);
    b.style_bg_opa(OPA_TRANSP, 0);
    b.style_border_width(0, 0);
    b.style_pad_all(0, 0);
    b.style_pad_gap(8, 0);
    b.scrollable(false);
    b.event_bubble(true);
    b.flex_flow(LV_FLEX_FLOW_COLUMN);
    (label, b)
}

pub fn init(cfg: &GuiConfig) {
    let scr = screens::BTSETTINGS.obj();
    let container = settingsrow::page(scr, cfg, "bluetooth");
    settingsrow::title_corner_slots(settingsrow::page_title(scr), cfg, 3);

    let (_, sw) = settingsrow::toggle(container, "bluetooth", |e| switch_changed(e.target().checked()));
    sw.set_state(LV_STATE_CHECKED, bluetooth::enabled());
    BT_SWITCH.set(Some(sw));

    let status = Obj::label(container);
    status.width(lv::pct(100));
    status.add_style(&STYLE_TEXT_DIM, 0);
    status.style_text_font(font::ui20(), 0);
    status.style_pad_hor(4, 0);
    status.long_mode(LV_LABEL_LONG_MODE_WRAP);
    STATUS_LABEL.set(Some(status));

    let (pl, plist) = make_section(container, "bt_paired_devices");
    let (fl, flist) = make_section(container, "bt_other_devices");
    flist.style_pad_bottom(12, 0);
    PAIRED_LABEL.set(Some(pl));
    PAIRED_LIST.set(Some(plist));
    FOUND_LABEL.set(Some(fl));
    FOUND_LIST.set(Some(flist));

    // The gear takes slot 0, the same corner the Music page uses for its own.
    // Receiver mode sits immediately to its left, and the scan button one place
    // further: the three read right to left in order of how often they are wanted.
    let (settings_btn, _) = corner_button(scr, cfg, 0, &ICON_MUSIC_SETTINGS);
    switcher::on_click_switch(settings_btn, &screens::BTAUDIO);

    // Both enabled by the poll once the radio answers.
    let receiver = corner_button(scr, cfg, 1, &ICON_BLUETOOTH_RECEIVER);
    receiver.0.on(LV_EVENT_CLICKED, |_| receiver_clicked());
    let scan = corner_button(scr, cfg, 2, &ICON_BLUETOOTH_SEARCH);
    scan.0.on(LV_EVENT_CLICKED, |_| scan_clicked());
    for (b, i) in [receiver, scan] {
        b.add_state(LV_STATE_DISABLED);
        i.style_image_opa(OPA_20, 0);
    }
    RECEIVER_BTN.set(Some(receiver));
    SCAN_BTN.set(Some(scan));

    let t = Timer::new(POLL_MS, |_| poll());
    t.pause();
    POLL.set(Some(t));

    scr.on(LV_EVENT_SCREEN_LOADED, |_| {
        DRAWN_SERIAL.set(u32::MAX);
        if let Some(t) = POLL.get() {
            t.resume();
            t.ready();
        }
        bluetooth::refresh();
        // Visible to other devices only from here. Searching and being searched
        // for are the two halves of the same page: without this a phone looking
        // for the player finds nothing, whatever it does.
        bluetooth::set_discoverable(true);
    });
    // The control centre switched the radio with the page open under it. The
    // poll already follows the radio; this only saves waiting for its next round.
    scr.on(LV_EVENT_REFRESH, |_| {
        if let Some(t) = POLL.get() {
            t.ready();
        }
    });
    scr.on(LV_EVENT_SCREEN_UNLOADED, |_| {
        // A sheet left open would greet the next visit.
        if RENAME_LAYER.get().is_some_and(|l| !l.is_hidden()) {
            rename_layer_hide();
        }
        if let Some(t) = POLL.get() {
            t.pause();
        }
        bluetooth::set_discoverable(false);
        if bluetooth::scan_running() {
            bluetooth::scan_stop(); // a scan nobody is watching only costs battery
        }
    });
    switcher::attach_back_gesture(Some(scr));

    build_rename_layer(scr, cfg);
    refresh_status_label();
    rebuild_lists();
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn result_wording() {
        assert_eq!(result_text(Action::Connect), "bt_device_connected");
        assert_eq!(result_text(Action::Disconnect), "bt_device_disconnected");
        assert_eq!(result_text(Action::Forget), "bt_device_removed");
        assert_eq!(result_text(Action::None), "done");
    }

    #[test]
    fn page_builds_and_loads() {
        use crate::testutil::{with_lvgl, H, W};
        with_lvgl(|| {
            let cfg = GuiConfig { screen_width: W, screen_height: H, padding: 12, top_bar_height: 48, sd_root_path: "/tmp".into() };
            screens::create_all();
            popover::init();
            init(&cfg);
            let s = screen().unwrap();
            s.send_event(LV_EVENT_SCREEN_LOADED, std::ptr::null_mut());
            crate::lv::timer_handler();
            s.send_event(LV_EVENT_SCREEN_UNLOADED, std::ptr::null_mut());
        });
    }
}
