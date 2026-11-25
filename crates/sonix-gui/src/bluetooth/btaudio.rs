//! The Bluetooth audio page (btaudio.c): the player's name, the AirPods row,
//! the codec and its list, the volume sync switch -- and the routing watch
//! that reloads the track when the output moves.

use crate::bluetooth::airpodspage;
use crate::lv::{self, font, sys::*, Obj, Timer, Ui, UiRef, OPA_COVER, OPA_TRANSP};
use crate::nowplaying::player;
use crate::screens;
use crate::shell::gui::{self, GuiConfig};
use crate::shell::icons::*;
use crate::shell::keyboard::{self, Accept, Keyboard};
use crate::shell::theme::{theme, STYLE_CARD, STYLE_ICON, STYLE_SCREEN, STYLE_TEXT, STYLE_TEXT_DIM};
use crate::shell::{settingsrow, switcher, toast};
use sonix_system::audio::alsa_controls::{self, VolumeOutput};
use sonix_system::audio::player as audio;
use sonix_system::bluetooth::{airpods, bluetooth};
use sonix_system::core::lang::tr;
use sonix_system::device::power;

const POLL_MS: u32 = 700;
const AIRPODS_ICON_INSET: i32 = 48; // clears the chevron at the row's right edge
const NAME_CANCEL_SIZE: i32 = 56;

static VOLUME_SWITCH: Ui<Option<Obj>> = Ui::new(None);
static AIRPODS_ROW: Ui<Option<Obj>> = Ui::new(None);
static AIRPODS_ICON: Ui<Option<Obj>> = Ui::new(None);
static CODEC_ROW: Ui<Option<Obj>> = Ui::new(None);
static CODEC_VALUE: Ui<Option<Obj>> = Ui::new(None);
static POLL: Ui<Option<Timer>> = Ui::new(None);
// The codec list is its own page: how many entries there are depends on what
// the headphones answered with, so the rows are built every time it opens.
static CODEC_SCREEN: Ui<Option<Obj>> = Ui::new(None);
static CODEC_LIST: Ui<Option<Obj>> = Ui::new(None);
static NAME_ROW_VALUE: Ui<Option<Obj>> = Ui::new(None);
static NAME_LAYER: Ui<Option<Obj>> = Ui::new(None);
static NAME_FIELD: Ui<Option<Obj>> = Ui::new(None);
static NAME_KEYBOARD: Ui<Option<Keyboard>> = Ui::new(None);

/// The page's screen, once built.
pub fn screen() -> Option<Obj> {
    screens::BTAUDIO.get()
}

// ---------------------------------------------------------------------------
// Switching the output over
// ---------------------------------------------------------------------------

/// The ALSA device is only read when a stream is opened, so a change made
/// while something is playing would not be heard until the next track. Rather
/// than reach into the playback thread, the track is reloaded where it stands:
/// the same path a normal track change takes, and one it is known to survive.
fn restart_playback_if_running() {
    let file = audio::current_file();
    if file.is_empty() {
        return;
    }
    let status = audio::status();
    if status == audio::Status::Stopped {
        return;
    }
    let (position, _) = audio::progress();
    audio::play(&file);
    audio::seek(position);
    if status == audio::Status::Paused {
        audio::pause();
    }
    player::refresh_now_playing();
}

// ---------------------------------------------------------------------------
// The codec list
//
// What the two ends have in common on the link that is up, and nothing when
// nothing is connected. There is no preference to set in advance: the player
// takes the best of what the headphones offer by itself. Touching a row still
// moves the link onto that codec, for as long as that link lasts -- a way to
// hear the difference, not a setting.
//
// LDAC appears three times because its bit rate is a separate setting from the
// codec itself -- 990 and 660 fixed, and adaptive, which lets the rate follow
// the link. The stock player lays them out the same way.
// ---------------------------------------------------------------------------

#[derive(Clone, Debug, PartialEq, Eq)]
struct CodecRow {
    /// The row's name: "LDAC 990".
    label: String,
    /// What to ask bluealsa for.
    codec: String,
    /// The LDAC quality that goes with it.
    ldac: Option<&'static str>,
}

/// Best first, which is the order the automatic choice walks and the order
/// anybody reading the list expects.
fn codec_order(name: &str) -> i32 {
    match name.to_ascii_uppercase().as_str() {
        "LDAC" => 50,
        "APTX-HD" => 40,
        "APTX" => 30,
        "AAC" => 20,
        "SBC" => 10,
        _ => 5, // something this build has not heard of: after the known ones
    }
}

fn build_codec_rows(mut mine: Vec<String>) -> Vec<CodecRow> {
    // Stable: equal ranks keep the order the sink gave them.
    mine.sort_by_key(|c| -codec_order(c));
    let mut rows = Vec::new();
    for c in mine {
        if c.eq_ignore_ascii_case("LDAC") {
            for (suffix, quality) in [(" 990", "high"), (" 660", "standard"), ("", "abr")] {
                rows.push(CodecRow { label: format!("LDAC{suffix}"), codec: "LDAC".into(), ldac: Some(quality) });
            }
            continue;
        }
        rows.push(CodecRow { label: c.clone(), codec: c, ldac: None });
    }
    rows
}

fn codec_list_message(list: Obj, tag: &str) {
    let none = Obj::label(list);
    none.text(&tr(tag));
    none.add_style(&STYLE_TEXT_DIM, 0);
    none.style_text_font(font::ui22(), 0);
    none.width(lv::pct(100));
    none.long_mode(LV_LABEL_LONG_MODE_WRAP);
}

fn rebuild_codec_list() {
    let Some(list) = CODEC_LIST.get() else { return };
    list.clean();
    let (offered, selected) = bluetooth::codecs();
    if !bluetooth::audio_active() {
        codec_list_message(list, "btaudio_no_device");
        return;
    }
    if offered.is_empty() {
        // Connected, and bluealsa has not answered yet or the sink named nothing
        // this build understands. Either way there is nothing to offer.
        codec_list_message(list, "btaudio_no_codecs");
        return;
    }

    // One mark, for the one thing there is to say: which codec the link is
    // actually on. Nothing is remembered, so nothing can be set and not yet in
    // force.
    let quality = bluetooth::ldac_quality();
    for row in build_codec_rows(offered) {
        let ldac_matches = row.ldac.is_none_or(|q| q == quality);
        let in_force = !selected.is_empty() && selected.eq_ignore_ascii_case(&row.codec) && ldac_matches;
        let label = row.label.clone();
        let (_, value) = settingsrow::add(list, &label, true, move |_| {
            if let Some(q) = row.ldac {
                bluetooth::set_ldac_quality(q);
            }
            bluetooth::set_codec(&row.codec);
            if let Some(s) = screen() {
                switcher::switch_screen(s);
            }
        });
        if let Some(v) = value {
            v.text(&if in_force { tr("in_use") } else { String::new() });
            v.style_text_color(theme().accent, 0);
        }
    }
}

// ---------------------------------------------------------------------------
// The page itself
//
// The AirPods row exists only while a pair is actually connected, so the page
// is one row shorter with anything else on the other end. The picture at its
// right is the model that is in the room; it sits left of the chevron, in the
// space a value would use on any other row.
// ---------------------------------------------------------------------------

fn refresh_airpods_row() {
    let Some(row) = AIRPODS_ROW.get() else { return };
    match airpods::get() {
        Some(state) => {
            row.hidden(false);
            if let Some(icon) = AIRPODS_ICON.get() {
                icon.src(&**airpodspage::model_icon(state.model));
            }
            // The product name, not the tag: "AirPods Pro 2" rather than
            // "AirPods", so the row says which pair is on the other end.
            if let Some(l) = settingsrow::name_label(Some(row)) {
                l.text(&if state.name.is_empty() { tr("airpods") } else { state.name });
            }
        }
        None => row.hidden(true),
    }
}

fn refresh_name_row() {
    if let Some(v) = NAME_ROW_VALUE.get() {
        v.text(&bluetooth::local_name());
    }
}

fn refresh_page() {
    // The name is read from the firmware's file at startup and can be changed
    // from this page, so it is re-read here rather than written once.
    refresh_name_row();
    let connected = bluetooth::connected_device().is_some();
    let (codecs, selected) = bluetooth::codecs();
    if let Some(v) = CODEC_VALUE.get() {
        v.text(if connected && !selected.is_empty() { &selected } else { "--" });
    }
    // Only while something is connected: the list is what the other end offers,
    // so with nothing on the other end there is nothing behind the row.
    settingsrow::chevron_active(CODEC_ROW.get(), connected && !codecs.is_empty());
    refresh_airpods_row();
    if let Some(sw) = VOLUME_SWITCH.get() {
        let sync = bluetooth::volume_sync();
        if sw.checked() != sync {
            sw.set_state(LV_STATE_CHECKED, sync);
        }
    }
}

// ---------------------------------------------------------------------------
// The routing watch
//
// Watches where the sound is going and reloads the track when that changes --
// headphones connecting mid-song, or walking out of range. Runs whether or not
// this page is open, because that is when it matters. Once a second while the
// device is in use, once every five with the panel dark and nothing playing:
// there is no stream for a routing change to spoil then, and a slower tick
// leaves the main loop asleep in standby.
// ---------------------------------------------------------------------------

const ROUTING_WATCH_MS: u32 = 1000;
const ROUTING_WATCH_IDLE_MS: u32 = 5000;

static KNOWN_OUTPUT: UiRef<String> = UiRef::new(String::new());
static KNOWN_GENERATION: Ui<u32> = Ui::new(0);

/// The volume profile for an output device. The PCM name answers for
/// Bluetooth and USB-C; for the two holes in the side of the player only the
/// jack detect can, because they are the same ALSA device and differ in the
/// route.
fn output_kind(device: &str, jack: i32) -> VolumeOutput {
    if device.starts_with("bluealsa") {
        VolumeOutput::Bluetooth
    } else if device.starts_with("plughw:") {
        VolumeOutput::Usb
    } else if jack == alsa_controls::JACK_BALANCED {
        VolumeOutput::Balanced
    } else {
        VolumeOutput::Phones
    }
}

fn routing_watch(timer: Timer) {
    let matters = power::screen_is_on() || audio::status() == audio::Status::Playing;
    timer.set_period(if matters { ROUTING_WATCH_MS } else { ROUTING_WATCH_IDLE_MS });

    let now = audio::output_device();
    let now_bt = now.starts_with("bluealsa");

    // The volume profile first, and driven from where the sound is actually
    // going rather than from the change detection below, so a player started
    // with the headphones already connected also gets the right profile. Safe
    // on every tick: a call that changes nothing returns at once. Ordering
    // matters on connection: btvolume waits for this swap and then reads the
    // level the headphones are actually at, so the player adopts theirs.
    let jack = if now_bt || now.starts_with("plughw:") { 0 } else { alsa_controls::headphone_jack_state() };
    alsa_controls::volume_profile_set_output(output_kind(&now, jack));

    let known = KNOWN_OUTPUT.with(|k| k.clone());
    if known.is_empty() {
        // First look: nothing to reload.
        KNOWN_OUTPUT.with(|k| *k = now);
        KNOWN_GENERATION.set(bluetooth::output_generation());
        return;
    }

    // The same headphones behind a bluealsa that was restarted: same name, dead
    // PCM. Reloading opens it again on the new daemon.
    let generation = bluetooth::output_generation();
    if generation != KNOWN_GENERATION.get() {
        KNOWN_GENERATION.set(generation);
        if now_bt && known == now {
            println!("btaudio: '{now}' is a new bluealsa's now; reloading the track");
            restart_playback_if_running();
            return;
        }
    }
    if known == now {
        return;
    }
    let was_bt = known.starts_with("bluealsa");
    println!("btaudio: output moved to '{now}'; reloading the track");
    KNOWN_OUTPUT.with(|k| *k = now);

    // Leaving the headphones is a disconnection, whichever end caused it: they
    // walked out of range, their battery went, or the radio was switched off.
    // Nobody is listening any more, and the reload below would otherwise carry
    // the album on out of the jack. Pause first: the reload keeps whatever
    // state it finds.
    if was_bt && !now_bt {
        player::output_unplugged("the Bluetooth headphones");
    }
    restart_playback_if_running();
}

// ---------------------------------------------------------------------------
// The name: the player's own Bluetooth name, and the sheet that changes it --
// a field and a keyboard over the page, the shape the playlist names use.
// ---------------------------------------------------------------------------

fn name_layer_hide() {
    if let Some(l) = NAME_LAYER.get() {
        l.hidden(true);
    }
    switcher::back_btn_force_hidden(false);
}

fn name_accept() {
    let typed = NAME_FIELD.get().map(|f| f.ta_get_text()).unwrap_or_default();
    if !bluetooth::set_local_name(&typed) {
        gui::notify_popup("name_required");
        return;
    }
    name_layer_hide();
    refresh_name_row();
    toast::success("bt_name_changed");
}

fn name_open() {
    let (Some(layer), Some(field)) = (NAME_LAYER.get(), NAME_FIELD.get()) else { return };
    if switcher::back_drag_active() {
        return;
    }
    field.ta_text(&bluetooth::local_name());
    if let Some(kb) = NAME_KEYBOARD.get() {
        keyboard::reset(kb);
    }
    layer.hidden(false);
    layer.move_foreground();
    // The sheet has its own close in the corner, and the chevron under it would
    // leave the page without putting the keyboard away.
    switcher::back_btn_force_hidden(true);
}

fn build_name_layer(scr: Obj, cfg: &GuiConfig) {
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
    NAME_LAYER.set(Some(layer));

    let heading = Obj::label(layer);
    heading.text(&tr("bt_rename"));
    heading.add_style(&STYLE_TEXT, 0);
    heading.style_text_font(font::ui24(), 0);
    heading.align(LV_ALIGN_TOP_LEFT, cfg.padding, cfg.padding + cfg.top_bar_height + 10);

    let cancel = Obj::button(layer);
    cancel.size(NAME_CANCEL_SIZE, NAME_CANCEL_SIZE);
    cancel.align(LV_ALIGN_TOP_RIGHT, -cfg.padding, cfg.padding + cfg.top_bar_height);
    cancel.style_bg_opa(OPA_TRANSP, 0);
    cancel.style_border_width(0, 0);
    cancel.style_shadow_width(0, 0);
    cancel.style_pad_all(0, 0);
    cancel.on(LV_EVENT_CLICKED, |_| name_layer_hide());
    let icon = Obj::image(cancel);
    icon.src(&*ICON_CLOSE);
    icon.add_style(&STYLE_ICON, 0);
    icon.center();

    let field = Obj::textarea(layer);
    field.ta_one_line(true);
    // One under the adapter's own limit, so a name that fits the field is a
    // name the adapter will take whole.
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
    NAME_FIELD.set(Some(field));
    NAME_KEYBOARD.set(Some(keyboard::create(layer, cfg.screen_width, 316, field, Accept::Text("ok"), name_accept)));
}

pub fn init(cfg: &GuiConfig) {
    let scr = screens::BTAUDIO.obj();
    let container = settingsrow::page(scr, cfg, "btaudio_title");

    // No "audio via Bluetooth" switch and no "output" row: the stock player has
    // neither. Connected headphones are the output.

    // The player's own name, first: it is about this device rather than about
    // whatever is connected to it.
    let (_, name_value) = settingsrow::add(container, "bt_rename", true, |_| name_open());
    NAME_ROW_VALUE.set(name_value);

    // The AirPods row, above the codec: it is about the headphones themselves
    // rather than about the link, and it is the one row here that is not
    // always there.
    let (row, _) = settingsrow::add(container, "airpods", false, |_| {
        if let Some(s) = screens::AIRPODSPAGE.get() {
            switcher::switch_screen(s);
        }
    });
    let icon = Obj::image(row);
    icon.add_style(&STYLE_ICON, 0);
    icon.src(&**airpodspage::model_icon(airpods::Model::Unknown));
    icon.align(LV_ALIGN_RIGHT_MID, -AIRPODS_ICON_INSET, 0);
    row.hidden(true);
    AIRPODS_ROW.set(Some(row));
    AIRPODS_ICON.set(Some(icon));

    // The codec in use, and the list of what the sink offered.
    let (codec_row, codec_value) = settingsrow::add(container, "btaudio_codecs", true, |_| {
        if let Some(s) = CODEC_SCREEN.get() {
            switcher::switch_screen(s);
        }
    });
    CODEC_ROW.set(Some(codec_row));
    CODEC_VALUE.set(codec_value);

    // One level or two, on by default. On, the keys here move the headphones
    // over AVRCP absolute volume and their own buttons move the number on the
    // screen. Off, bluealsa attenuates the stream on this side and the
    // headphones keep their own level.
    let (_, sw) = settingsrow::toggle(container, "btaudio_synchronised_volume", |e| {
        bluetooth::set_volume_sync(e.target().checked());
    });
    sw.set_state(LV_STATE_CHECKED, bluetooth::volume_sync());
    VOLUME_SWITCH.set(Some(sw));

    // The codec list, on a page of its own.
    let codec_screen = Obj::screen();
    codec_screen.add_style(&STYLE_SCREEN, 0);
    CODEC_LIST.set(Some(settingsrow::page(codec_screen, cfg, "btaudio_codecs")));
    CODEC_SCREEN.set(Some(codec_screen));
    codec_screen.on(LV_EVENT_SCREEN_LOADED, |_| {
        bluetooth::refresh_codecs();
        rebuild_codec_list();
    });
    switcher::attach_back_gesture(Some(codec_screen));

    let t = Timer::new(POLL_MS, |_| refresh_page());
    t.pause();
    POLL.set(Some(t));

    // Never paused: the output can change while the user is on the player,
    // which is exactly when they would like to keep hearing the music.
    Timer::new(ROUTING_WATCH_MS, routing_watch);

    scr.on(LV_EVENT_SCREEN_LOADED, |_| {
        bluetooth::refresh_codecs();
        refresh_page();
        if let Some(t) = POLL.get() {
            t.resume();
        }
    });
    scr.on(LV_EVENT_SCREEN_UNLOADED, |_| {
        // Leaving the page puts the rename sheet away: coming back to a keyboard
        // nobody asked for is a page that looks stuck.
        name_layer_hide();
        if let Some(t) = POLL.get() {
            t.pause();
        }
    });
    switcher::attach_back_gesture(Some(scr));

    build_name_layer(scr, cfg);
    refresh_page();
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn codec_rows_and_outputs() {
        let rows = build_codec_rows(vec!["SBC".into(), "LDAC".into(), "Foo".into(), "aac".into()]);
        let labels: Vec<&str> = rows.iter().map(|r| r.label.as_str()).collect();
        assert_eq!(labels, ["LDAC 990", "LDAC 660", "LDAC", "aac", "SBC", "Foo"]);
        assert_eq!(rows[2].ldac, Some("abr"));
        assert_eq!(rows[3].ldac, None);
        assert_eq!(output_kind("bluealsa:XX", 0), VolumeOutput::Bluetooth);
        assert_eq!(output_kind("plughw:1,0", 0), VolumeOutput::Usb);
        assert_eq!(output_kind("default", alsa_controls::JACK_BALANCED), VolumeOutput::Balanced);
        assert_eq!(output_kind("default", alsa_controls::JACK_HEADSET), VolumeOutput::Phones);
    }

    #[test]
    fn page_builds_and_loads() {
        use crate::testutil::{with_lvgl, H, W};
        with_lvgl(|| {
            let cfg = GuiConfig { screen_width: W, screen_height: H, padding: 12, top_bar_height: 48, sd_root_path: "/tmp".into() };
            screens::create_all();
            init(&cfg);
            let s = screen().unwrap();
            s.send_event(LV_EVENT_SCREEN_LOADED, std::ptr::null_mut());
            s.send_event(LV_EVENT_SCREEN_UNLOADED, std::ptr::null_mut());
            if let Some(c) = CODEC_SCREEN.get() {
                c.send_event(LV_EVENT_SCREEN_LOADED, std::ptr::null_mut());
            }
        });
    }
}
