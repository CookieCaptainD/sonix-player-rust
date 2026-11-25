//! The Bluetooth receiver page (btreceiverpage.c): the player as an A2DP sink.
//! Opening the page starts the mode, leaving it ends it; the page shows the
//! sender, the codec and rate it chose, and the track it names.

use crate::lv::{self, font, prop, sys::*, Event, Obj, Timer, Ui, UiRef, OPA_TRANSP};
use crate::screens;
use crate::shell::gui::{self, GuiConfig};
use crate::shell::icons::*;
use crate::shell::popover::{self, Item};
use crate::shell::theme::{STYLE_ICON, STYLE_TEXT, STYLE_TEXT_DIM};
use crate::shell::{confirm, pagetimer, settingsrow, switcher};
use sonix_system::bluetooth::{bluetooth, btreceiver};
use sonix_system::core::lang::tr;

const POLL_MS: u32 = 500;
const CODEC_BTN_SIZE: i32 = 56;
const CODEC_MENU_MAX: usize = 6;

#[derive(Clone, Copy)]
struct W {
    format: Obj,
    device: Obj,
    status: Obj,
    title: Obj,
}

static WIDGETS: Ui<Option<W>> = Ui::new(None);
static LAST_SERIAL: Ui<u32> = Ui::new(u32::MAX);
static LEAVING: Ui<bool> = Ui::new(false);
/// The device the mode was last started for from here. A start that ended in
/// an error is not tried again for the same device until it has gone away:
/// otherwise the page would restart a failing stream every half second.
static STARTED_FOR: UiRef<String> = UiRef::new(String::new());

/// The page's screen, once built.
pub fn screen() -> Option<Obj> {
    screens::BTRECEIVERPAGE.get()
}

/// "44100" -> "44.1 kHz". The rates that divide evenly lose the decimal: 48 kHz
/// written as 48.0 reads like a measurement rather than a number everyone knows.
fn format_rate(rate: u32) -> String {
    if rate == 0 {
        "--".into()
    } else if rate % 1000 == 0 {
        format!("{} kHz", rate / 1000)
    } else {
        format!("{:.1} kHz", rate as f64 / 1000.0)
    }
}

/// Artist and album on one line, with whichever of them there is.
fn artist_album(artist: &str, album: &str) -> String {
    match (artist.is_empty(), album.is_empty()) {
        (false, false) => format!("{artist}  --  {album}"),
        (false, true) => artist.to_owned(),
        _ => album.to_owned(),
    }
}

fn refresh() {
    let Some(w) = WIDGETS.get() else { return };
    let st = btreceiver::state();
    // Back to the theme's dim colour; an error paints it red below.
    w.status.remove_local_prop(prop::TEXT_COLOR, 0);
    w.title.hidden(true);

    if !st.error.is_empty() {
        w.device.text(&st.device);
        w.format.text("");
        w.status.text(&st.error);
        w.status.style_text_color(lv::rgb(224, 27, 36), 0);
        return;
    }

    if !st.active {
        // Asked now, not remembered. The name the mode last ran with belongs to
        // the mode: with nothing streaming here it is the name of a phone that
        // has gone, and showing it would read as one that is arriving.
        let source = bluetooth::receiver_device();
        w.device.text(source.as_ref().map_or("", |(_, name)| name.as_str()));
        w.format.text("");
        w.status.text(&tr(if source.is_some() { "btreceiver_connecting" } else { "btreceiver_no_source_note" }));
        return;
    }

    w.device.text(&st.device);
    // The codec and the rate, which is the whole of what this page is for: the
    // sender chose both and this is the only place the choice is visible.
    let rate = format_rate(st.sample_rate);
    w.format.text(&if st.codec.is_empty() { rate } else { format!("{}  {}", st.codec, rate) });

    // What the sender says it is playing, when it says anything. A phone
    // streaming from a music app names the track over AVRCP; a laptop sending
    // system audio usually names nothing, and then the line goes back to saying
    // what the stream is doing.
    if st.streaming {
        if let Some(track) = bluetooth::receiver_track().filter(|t| !t.title.is_empty()) {
            w.title.text(&track.title);
            w.title.hidden(false);
            w.status.text(&artist_album(&track.artist, &track.album));
            return;
        }
    }
    w.status.text(&tr(if st.streaming { "btreceiver_playing" } else { "btreceiver_waiting" }));
}

/// Starts the mode when a sender is connected and the mode is not running --
/// on arrival, and for a phone or a computer that connects while the page is
/// open, which is when a sender usually turns up.
fn start_if_sender() {
    if LEAVING.get() || btreceiver::is_active() {
        return;
    }
    let Some((mac, _)) = bluetooth::receiver_device() else {
        STARTED_FOR.with(|s| s.clear());
        return;
    };
    if !btreceiver::state().error.is_empty() && STARTED_FOR.with(|s| *s == mac) {
        return;
    }
    STARTED_FOR.with(|s| *s = mac);
    btreceiver::start();
}

fn poll() {
    if screen() != Some(lv::screen_active()) {
        return;
    }
    start_if_sender();
    // The codec can be renegotiated mid-stream and the Bluetooth serial moves
    // when it is, so both serials count. The stream falling silent counts too
    // and has no serial of its own: nothing runs when frames stop arriving, so
    // there is nobody to bump one. It is read here instead. The metadata's own
    // counter rides in the receiver's stream serial, so a track change on the
    // phone redraws the page.
    let now = btreceiver::serial()
        .wrapping_add(bluetooth::devices_serial())
        .wrapping_add(bluetooth::receiver_stream_serial())
        .wrapping_add(btreceiver::state().streaming as u32);
    if now == LAST_SERIAL.get() {
        return;
    }
    LAST_SERIAL.set(now);
    refresh();
}

// ---------------------------------------------------------------------------
// Choosing the codec
//
// The sending device picks the codec when the link comes up, and on a phone
// that choice is buried in the developer options or not offered at all. What
// bluealsa exposes on the sink PCM is the same SelectCodec the headphone side
// uses, so the player can move the link itself. The list is whatever the two
// ends have in common on the link that is up; nothing is remembered.
// ---------------------------------------------------------------------------

fn codec_btn_cb(e: Event) {
    if switcher::back_drag_active() {
        return;
    }
    let (offered, selected) = bluetooth::receiver_codecs();
    if offered.is_empty() {
        gui::notify_popup("btreceiver_no_codecs");
        return;
    }
    let items: Vec<Item> = offered
        .into_iter()
        .take(CODEC_MENU_MAX)
        .map(|codec| {
            let checked = !selected.is_empty() && selected.eq_ignore_ascii_case(&codec);
            let label = codec.clone();
            let mut it = Item::new(&label, move || bluetooth::receiver_set_codec(&codec));
            it.checked = checked;
            it
        })
        .collect();
    popover::show(e.current_target(), &items);
}

// ---------------------------------------------------------------------------

/// Deferred by one turn of the event loop, as on the DAC page: this runs from
/// inside the confirmation's own handler, and navigating out from under a
/// dialog that is still closing leaves the screen change undone.
fn really_leave() {
    btreceiver::stop();
    LAST_SERIAL.set(u32::MAX);
    refresh();
    LEAVING.set(true);
    lv::async_call(|| {
        switcher::back();
        LEAVING.set(false);
    });
}

/// The back chevron and the swipe both come through here. True means "handled,
/// stay put": leaving stops the audio, and that is worth one question.
fn back_guard() -> bool {
    if LEAVING.get() || !btreceiver::is_active() {
        return false;
    }
    confirm::show(Some("btreceiver_leave_confirm"), Some("btreceiver_leave_confirm_note"), Some("leave"), Some(Box::new(really_leave)));
    true
}

fn label(container: Obj, f: lv::Font, dim: bool, long: lv_label_long_mode_t, margin: i32) -> Obj {
    let l = Obj::label(container);
    l.width(lv::pct(100));
    l.long_mode(long);
    l.add_style(if dim { &STYLE_TEXT_DIM } else { &STYLE_TEXT }, 0);
    l.style_text_align(LV_TEXT_ALIGN_CENTER, 0);
    l.style_text_font(f, 0);
    l.style_margin_top(margin, 0);
    l.text("");
    l
}

pub fn init(cfg: &GuiConfig) {
    let scr = screens::BTRECEIVERPAGE.obj();
    let container = settingsrow::page(scr, cfg, "btreceiver_title");

    // The codec button, in the corner every other page puts its options in.
    let codec_btn = Obj::button(scr);
    codec_btn.size(CODEC_BTN_SIZE, CODEC_BTN_SIZE);
    codec_btn.style_bg_opa(OPA_TRANSP, 0);
    codec_btn.style_border_width(0, 0);
    codec_btn.style_shadow_width(0, 0);
    codec_btn.style_pad_all(0, 0);
    codec_btn.align(LV_ALIGN_TOP_RIGHT, -cfg.padding, cfg.padding + cfg.top_bar_height);
    codec_btn.on(LV_EVENT_CLICKED, codec_btn_cb);
    let glyph = Obj::image(codec_btn);
    glyph.src(&*ICON_CHANGE_CODEC);
    glyph.add_style(&STYLE_ICON, 0);
    glyph.center();

    // Straight into the flex flow with no alignment of its own: the container
    // settingsrow::page() builds already centres its children, and an object
    // positioned by alignment leaves the flow and is measured as taking no space.
    let big = Obj::image(container);
    big.src(&*ICON_BLUETOOTH_RECEIVER_PAGE);
    big.style_margin_top(40, 0);

    let format = label(container, font::ui24_bold(), false, LV_LABEL_LONG_MODE_WRAP, 20);
    let device = label(container, font::ui22(), true, LV_LABEL_LONG_MODE_DOTS, 10);
    // The track the sender names, under the device it comes from. Hidden when
    // there is nothing to name, so a laptop's system audio leaves no empty row.
    let title = label(container, font::ui24(), false, LV_LABEL_LONG_MODE_DOTS, 18);
    title.hidden(true);
    let status = label(container, font::ui22(), true, LV_LABEL_LONG_MODE_WRAP, 10);
    WIDGETS.set(Some(W { format, device, status, title }));

    scr.on(LV_EVENT_SCREEN_LOADED, |_| {
        // The A2DP sink exists only while this page is open: a phone connects
        // to it from here on.
        bluetooth::set_receiver_profile(true);
        LAST_SERIAL.set(u32::MAX);
        // Arriving is the switch: there is nothing else this page does, so a
        // toggle on it would only repeat what opening it already said.
        STARTED_FOR.with(|s| s.clear());
        start_if_sender();
        refresh();
    });
    scr.on(LV_EVENT_SCREEN_UNLOADED, |_| {
        // Every other way out -- the power menu, a notification, a screen change
        // this page did not ask for -- ends the mode too. The guard catches the
        // deliberate ones; this catches the rest, so the device is never left
        // holding a stream nobody can see.
        btreceiver::stop();
        bluetooth::set_receiver_profile(false);
    });
    switcher::set_back_guard(Some(scr), back_guard);

    let t = Timer::new(POLL_MS, |_| poll());
    pagetimer::bind(t, scr, None);
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn rates_and_lines() {
        assert_eq!(format_rate(0), "--");
        assert_eq!(format_rate(48000), "48 kHz");
        assert_eq!(format_rate(44100), "44.1 kHz");
        assert_eq!(artist_album("A", "B"), "A  --  B");
        assert_eq!(artist_album("", "B"), "B");
        assert_eq!(artist_album("A", ""), "A");
    }

    #[test]
    fn page_builds_and_loads() {
        use crate::testutil::{with_lvgl, H, W as SW};
        with_lvgl(|| {
            let cfg = GuiConfig { screen_width: SW, screen_height: H, padding: 12, top_bar_height: 48, sd_root_path: "/tmp".into() };
            screens::create_all();
            confirm::init(&cfg);
            popover::init();
            init(&cfg);
            let s = screen().unwrap();
            s.send_event(LV_EVENT_SCREEN_LOADED, std::ptr::null_mut());
            s.send_event(LV_EVENT_SCREEN_UNLOADED, std::ptr::null_mut());
        });
    }
}
