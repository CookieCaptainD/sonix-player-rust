//! The interface's core (gui.c): the bridge from other threads onto the UI
//! thread, the three-second notice, the modal that stays until its job is
//! over, the check whether an object is still alive, the keys from the
//! button threads, and gui_init, which builds every page.

use super::icons::{ICON_BLUETOOTH_CONNECTING, ICON_HEADPHONES_BIG};
use super::theme::{self, STYLE_CARD, STYLE_ICON, STYLE_TEXT, STYLE_TEXT_DIM};
use super::{confirm, corners, lowbattery, main_menu, morepage, popover, powermenu, quickpanel, setupwifi, switcher, toast, topbar, volume_overlay, welcome};
use crate::audio::{dacpage, eqsettings, metronomepage, msebsettings, peqautoeq, peqsettings};
use crate::bluetooth::{airpodspage, btaudio, btreceiverpage, btsettings};
use crate::ebook::{ebookmarkspage, ebookpage, ebookreader, ebooksettings};
use crate::flappybird::flappybird;
use crate::gearboy::{gearboypage, gearboyplay, gearboysettings};
use crate::library::{audiobookextras, audiobooks, browser, filespage, imageview, libraryscan, medialist, music, playlistpage, search, textview};
use crate::lv::{self, font, sys::*, Image, Obj, Timer, Ui, OPA_60, SIZE_CONTENT};
use crate::nowplaying::{chapters, coverflow, lyricsearch, player, trackmenu};
use crate::screens;
use crate::settings::{appearance, ccsettings, devoptions, kblayoutpage, language, musicsettings, powersettings, processespage, remap, screensaver, settings, systempage, timeset};
use crate::streaming::{qobuzart, radiopage, streaming};
use crate::wireless::{airplay, dlna, sonixlink, wifisettings, wifitransfer, wireless};
use sonix_system::audio::usbdac;
use sonix_system::bluetooth::btreceiver;
use sonix_system::core::lang::{self, tr, Table};
use sonix_system::device::power;
use sonix_system::device::system::Key;
use sonix_system::device::{system::storage, usb};
use sonix_system::log_err;
use sonix_system::net::wifitransfer as transfer_server;
use std::collections::VecDeque;
use std::ptr;
use std::sync::Mutex;

/// The screen and the chrome's measures, as main.c sets them.
#[derive(Clone, Debug)]
pub struct GuiConfig {
    pub screen_width: i32,
    pub screen_height: i32,
    pub padding: i32,
    pub top_bar_height: i32,
    pub sd_root_path: String,
}

/// Above this the volume readout turns red, the status bar's number and the
/// pop-up's alike: this DAC is at -21 dB there, and every step above is loud.
pub const VOLUME_WARN_PERCENT: i32 = 55;
pub const VOLUME_WARN_COLOR: lv_color_t = lv::rgb(224, 60, 50);

// ---------------------------------------------------------------------------
// post: the bridge from any thread onto the UI thread.
//
// lv_async_call() is not that bridge: without LV_USE_OS LVGL takes no lock,
// and it appends a timer to the list lv_timer_handler() is walking on the UI
// thread at that moment -- a real SIGSEGV on the device. This one is a queue
// behind its own mutex and a single timer, created by the UI thread, that
// drains it. Posters never touch LVGL.
//
// The poster rings rather than the drainer polling: post() writes to an
// eventfd, which the main loop waits on with poll(). The timer stays, slow,
// as the safety net for an eventfd that could not be opened and for a lost
// ring.
// ---------------------------------------------------------------------------

type Job = Box<dyn FnOnce() + Send>;

const POST_MAX: usize = 32;
const POST_TIMER_MS: u32 = 1000;
const POST_TIMER_DARK_MS: u32 = 10_000;
/// Without a doorbell: back to polling.
const POST_TIMER_FALLBACK_MS: u32 = 30;

static POST_QUEUE: Mutex<VecDeque<Job>> = Mutex::new(VecDeque::new());
static POST_WAKE_FD: std::sync::atomic::AtomicI32 = std::sync::atomic::AtomicI32::new(-1);
static POST_TIMER: Ui<Option<Timer>> = Ui::new(None);

fn wake_fd() -> i32 {
    POST_WAKE_FD.load(std::sync::atomic::Ordering::Relaxed)
}

/// `f` runs on the UI thread within a few tens of milliseconds. False when the
/// queue was full and the job dropped: a lost notice beats an unbounded queue
/// while the interface is stalled.
pub fn post(f: impl FnOnce() + Send + 'static) -> bool {
    let queued = {
        let mut q = POST_QUEUE.lock().unwrap_or_else(|e| e.into_inner());
        if q.len() < POST_MAX {
            q.push_back(Box::new(f));
            true
        } else {
            false
        }
    };
    if !queued {
        log_err!("gui: message queue full, dropping one");
        return false;
    }
    // Outside the lock: one byte to a non-blocking eventfd.
    let fd = wake_fd();
    if fd >= 0 {
        let one: u64 = 1;
        unsafe { libc::write(fd, (&one as *const u64).cast(), 8) };
    }
    true
}

/// What the main loop waits on instead of sleeping; -1 when it could not be
/// opened (the loop then sleeps). Only the UI thread reads it.
pub fn post_wake_fd() -> i32 {
    wake_fd()
}

/// From the main loop when poll() says the doorbell rang: the drain runs on
/// the next pass of lv_timer_handler() instead of when its period is up.
pub fn post_service() {
    if let Some(t) = POST_TIMER.get() {
        t.ready();
    }
}

fn post_drain(_: Timer) {
    // Reading the eventfd clears it; here, so it also applies when the safety
    // net did the waking.
    let fd = wake_fd();
    if fd >= 0 {
        let mut n: u64 = 0;
        unsafe { libc::read(fd, (&mut n as *mut u64).cast(), 8) };
    }
    loop {
        let job = POST_QUEUE.lock().unwrap_or_else(|e| e.into_inner()).pop_front();
        match job {
            // Outside the lock: the job may post in turn.
            Some(f) => f(),
            None => return,
        }
    }
}

/// Created once, on the UI thread.
pub fn post_init() {
    let fd = unsafe { libc::eventfd(0, libc::EFD_NONBLOCK | libc::EFD_CLOEXEC) };
    if fd < 0 {
        log_err!("gui: eventfd: {}", std::io::Error::last_os_error());
    }
    POST_WAKE_FD.store(fd, std::sync::atomic::Ordering::Relaxed);
    let period = if fd >= 0 { POST_TIMER_MS } else { POST_TIMER_FALLBACK_MS };
    let t = Timer::new(period, post_drain);
    POST_TIMER.set(Some(t));
    if fd >= 0 {
        // The doorbell does the waking; in the dark the net can be wider.
        crate::standby::slow_in_standby(t, POST_TIMER_DARK_MS);
    }
}

// ---------------------------------------------------------------------------
// The notice: a card on a dimmed screen for three seconds
// ---------------------------------------------------------------------------

static POPUP_VEIL: Ui<Option<Obj>> = Ui::new(None);
static POPUP: Ui<Option<Obj>> = Ui::new(None);
static POPUP_ICON: Ui<Option<Obj>> = Ui::new(None);
static POPUP_LABEL: Ui<Option<Obj>> = Ui::new(None);
static POPUP_TIMER: Ui<Option<Timer>> = Ui::new(None);

/// The dimmed screen every notice card sits on: black at 60%, no shadow
/// anywhere. Both kinds swallow taps; only the handler differs.
pub fn veil_create() -> Obj {
    let veil = Obj::new_obj(lv::layer_top());
    veil.hidden(true);
    veil.size(lv::pct(100), lv::pct(100));
    veil.pos(0, 0);
    veil.style_bg_color(lv::BLACK, 0);
    veil.style_bg_opa(OPA_60, 0);
    veil.bare();
    veil.clickable(true);
    veil
}

fn popup_dismiss() {
    if let Some(v) = POPUP_VEIL.get() {
        v.hidden(true);
    }
    if let Some(t) = POPUP_TIMER.get() {
        t.reset();
        t.pause();
    }
}

/// Shows `text` (a translation key) now; UI thread.
pub fn popup_show(text: &str) {
    popup_show_icon(text, None, lv::BLACK);
}

fn popup_show_icon(text: &str, icon: Option<&'static Image>, color: lv_color_t) {
    let (Some(popup), Some(veil), Some(label)) = (POPUP.get(), POPUP_VEIL.get(), POPUP_LABEL.get()) else {
        log_err!("popup_show() before the popup was built");
        return;
    };
    // A glyph over the sentence, for notices about a thing rather than a
    // failure: the headphones for "the volume lives over there".
    if let Some(i) = POPUP_ICON.get() {
        match icon {
            Some(img) => {
                i.src(img);
                i.tint(color);
                i.hidden(false);
            }
            None => i.hidden(true),
        }
    }
    label.text(&tr(text));
    // The card grows to what it has to say.
    popup.update_layout();
    popup.center();
    veil.move_foreground();
    veil.hidden(false);
    if let Some(t) = POPUP_TIMER.get() {
        t.reset();
        t.resume();
    }
}

/// From any thread: the notice, through the bridge.
pub fn notify_popup(text: &str) {
    let text = text.to_owned();
    post(move || popup_show(&text));
}

/// The same three-second notice with a glyph over it, recoloured to `color`.
pub fn notify_popup_icon(text: &str, icon: &'static Image, color: lv_color_t) {
    let text = text.to_owned();
    post(move || popup_show_icon(&text, Some(icon), color));
}

/// Whether the card is there and ours: false while it is exported to a
/// computer and false when the slot is empty.
pub fn card_available() -> bool {
    !usb::storage_active() && storage::card_attached()
}

/// Says which of the two it is: the wrong one sends the user looking for a
/// cable that is not plugged in, or for a card that is.
pub fn notify_no_card() {
    notify_popup(if usb::storage_active() { "usb_storage_shared" } else { "sd_card_missing" });
}

// ---------------------------------------------------------------------------
// The modal: a notice that stays until whatever it is about is over (pairing
// headphones takes the better part of half a minute). No timer; the backdrop
// swallows taps, since there is nothing useful to tap meanwhile.
// ---------------------------------------------------------------------------

static MODAL_BACKDROP: Ui<Option<Obj>> = Ui::new(None);
static MODAL_ICON: Ui<Option<Obj>> = Ui::new(None);
static MODAL_TITLE: Ui<Option<Obj>> = Ui::new(None);
static MODAL_SUBTITLE: Ui<Option<Obj>> = Ui::new(None);
static MODAL_BAR: Ui<Option<Obj>> = Ui::new(None);

pub fn modal_show(icon: Option<&'static Image>, color: lv_color_t, title: Option<&str>, subtitle: Option<&str>) {
    let Some(backdrop) = MODAL_BACKDROP.get() else { return };
    let mi = MODAL_ICON.obj();
    match icon {
        Some(img) => {
            mi.src(img);
            mi.tint(color);
            mi.hidden(false);
        }
        None => mi.hidden(true),
    }
    MODAL_TITLE.obj().text(&title.map(tr).unwrap_or_default());
    let sub = MODAL_SUBTITLE.obj();
    match subtitle.filter(|s| !s.is_empty()) {
        Some(s) => {
            sub.text(&tr(s));
            sub.hidden(false);
        }
        None => sub.hidden(true),
    }
    // Every modal starts without a bar: one left over would sit at whatever
    // share the last job reached.
    modal_progress(-1);
    backdrop.move_foreground();
    backdrop.hidden(false);
}

/// A bar under the title for jobs of known length; -1 hides it.
pub fn modal_progress(percent: i32) {
    let Some(bar) = MODAL_BAR.get() else { return };
    if percent < 0 {
        bar.hidden(true);
        return;
    }
    bar.hidden(false);
    // No animation: values arrive several times a second already.
    bar.bar_value(percent.min(100), false);
}

pub fn modal_hide() {
    if let Some(b) = MODAL_BACKDROP.get() {
        b.hidden(true);
    }
}

pub fn modal_visible() -> bool {
    MODAL_BACKDROP.get().is_some_and(|b| !b.is_hidden())
}

fn tree_holds(parent: Obj, obj: *const lv_obj_t) -> bool {
    parent.children().any(|c| c.raw() as *const _ == obj || tree_holds(c, obj))
}

/// Whether `obj` is still on a display. Compares the pointer against the live
/// widget tree and never reads through it, so a pointer to an object already
/// deleted is safe to pass (lv_obj_is_valid follows its parent links).
pub fn obj_alive(obj: *const lv_obj_t) -> bool {
    !obj.is_null() && lv::all_screens().into_iter().any(|s| s.raw() as *const _ == obj || tree_holds(s, obj))
}

/// A card on the backdrop/veil: the card style, wrapping, only as tall as
/// what it says.
fn notice_card(parent: Obj, cfg: &GuiConfig, pad: i32, row: i32) -> Obj {
    let card = Obj::new_obj(parent);
    card.width(cfg.screen_width - 4 * cfg.padding);
    card.height(SIZE_CONTENT);
    card.add_style(&STYLE_CARD, 0);
    card.style_radius(16, 0);
    card.style_border_width(0, 0);
    card.style_shadow_width(0, 0);
    card.style_pad_all(pad, 0);
    card.style_pad_row(row, 0);
    card.scrollable(false);
    card.flex_flow(LV_FLEX_FLOW_COLUMN);
    card.flex_align(LV_FLEX_ALIGN_CENTER, LV_FLEX_ALIGN_CENTER, LV_FLEX_ALIGN_CENTER);
    card.center();
    card
}

fn wrapped_label(parent: Obj, style: &lv::Style, f: lv::Font) -> Obj {
    let l = Obj::label(parent);
    l.width(lv::pct(100));
    l.long_mode(LV_LABEL_LONG_MODE_WRAP);
    l.add_style(style, 0);
    l.style_text_font(f, 0);
    l.style_text_align(LV_TEXT_ALIGN_CENTER, 0);
    l
}

fn modal_init(cfg: &GuiConfig) {
    // No click handler: a stray tap must not take this one away.
    let backdrop = veil_create();
    let card = notice_card(backdrop, cfg, 26, 14);
    let icon = Obj::image(card);
    icon.src(&*ICON_BLUETOOTH_CONNECTING);
    icon.add_style(&STYLE_ICON, 0);
    MODAL_TITLE.set(Some(wrapped_label(card, &STYLE_TEXT, lv::font::ui24())));
    MODAL_SUBTITLE.set(Some(wrapped_label(card, &STYLE_TEXT_DIM, font::ui20())));
    // Hidden rather than absent, so a job with a length need not build one
    // mid-flight.
    let bar = Obj::bar(card);
    bar.width(lv::pct(100));
    bar.height(8);
    bar.bar_range(0, 100);
    bar.bar_value(0, false);
    bar.style_radius(4, 0);
    bar.style_radius(4, LV_PART_INDICATOR);
    bar.style_bg_color(theme::theme().accent, LV_PART_INDICATOR);
    bar.hidden(true);
    MODAL_BACKDROP.set(Some(backdrop));
    MODAL_ICON.set(Some(icon));
    MODAL_BAR.set(Some(bar));
}

// ---------------------------------------------------------------------------
// Notifications from the button threads
// ---------------------------------------------------------------------------

fn key_on_ui(key: Key) {
    // The side keys act on the local transport, and there are states in
    // which that transport is not what the device is doing: a press would
    // start a local track underneath, which is worse than nothing.
    if usbdac::is_active() || transfer_server::running() {
        return;
    }
    // The same while the metronome holds the output.
    if metronomepage::key(key) {
        return;
    }
    // Receiver mode is the one exception: the music is on the phone at the
    // other end, so the key goes there over AVRCP -- what a pair of
    // headphones does with its own buttons, and this device is the
    // headphones now.
    let sent = match key {
        Key::PlayPause => btreceiver::key(btreceiver::Key::PlayPause),
        Key::Next | Key::ChapterNext => btreceiver::key(btreceiver::Key::Next),
        Key::Prev | Key::ChapterPrev => btreceiver::key(btreceiver::Key::Prev),
        // AVRCP has no "seek by": in receiver mode a held key does nothing
        // rather than rewind a local track underneath.
        Key::Seek { .. } | Key::SeekEnd => btreceiver::is_active(),
    };
    if sent {
        return;
    }
    // This is where a hardware key reaches the player.
    match key {
        Key::PlayPause => player::key_play_pause(),
        Key::Next => player::key_next(),
        Key::Prev => player::key_prev(),
        Key::ChapterNext => player::key_chapter_next(),
        Key::ChapterPrev => player::key_chapter_prev(),
        Key::Seek { forward, was_playing } => player::key_seek(forward, was_playing),
        Key::SeekEnd => player::key_seek_end(),
    }
}

/// From the key threads and the AVRCP reader: across the bridge, because the
/// player's progress timer (the one that advances the queue) lives on the
/// timer list the UI thread walks unlocked.
pub fn notify_key(key: Key) {
    post(move || key_on_ui(key));
}

/// From the AVRCP reader and btvolume when the headphones move the level
/// themselves, so across the bridge like the key.
pub fn notify_volume(percent: i32) {
    post(move || {
        volume_overlay::show(percent);
        topbar::refresh_volume(percent);
    });
}

/// Ask the user to explicitly confirm raising the volume above the configured
/// safety limit to `target_percent`. Runs on the UI thread.
pub fn request_volume_above_limit(target: i32) {
    post(move || {
        use sonix_system::audio::alsa_controls as alsa;
        let out = alsa::volume_profile_output();
        let ceiling = alsa::volume_limit_configured_ceiling(out);
        if !(alsa::volume_limit_enabled() && ceiling < 100 && target > ceiling) {
            return;
        }
        // Keep the user at the safe level and ask explicitly before going above it.
        alsa::set_volume_percent(ceiling);
        let p = alsa::volume_percent();
        volume_overlay::show(p);
        topbar::refresh_volume(p);
        confirm::show(
            Some("volume_limit_confirm_title"),
            Some("volume_limit_confirm_note"),
            Some("allow"),
            Some(Box::new(move || {
                let out = alsa::volume_profile_output();
                alsa::set_volume_limit_override_above(out, true);
                alsa::set_volume_percent(target);
                let p = alsa::volume_percent();
                volume_overlay::show(p);
                topbar::refresh_volume(p);
            })),
        );
    });
}

pub fn notify_power_menu() {
    post(powermenu::show);
}

// ---------------------------------------------------------------------------
// Re-labelling the screen on a language change (lang.c's relabel_everything,
// handed to lang as a hook). Each text on screen is looked up by value in the
// table being left and replaced by the same key's text in the new one; what
// is not a translation (a title, a count) is left alone.
// ---------------------------------------------------------------------------

fn relabel_tree(obj: Obj, from: &Table, to: &Table) {
    let raw = obj.raw();
    unsafe {
        // A roller is not a label: its options are one string it parses into
        // rows, keyed whole in the source. Translated at once, with the
        // selection put back (set_options resets it); never descended into.
        if obj.check_type(&raw const lv_roller_class) {
            let options = lv::from_cstr(lv_roller_get_options(raw));
            if !options.is_empty() {
                let now = Table::convert(from, to, &options);
                if now != options {
                    let selected = obj.get_roller_selected();
                    // A bitfield in the private struct, as in the C.
                    let mode = (*raw.cast::<lv_roller_t>()).mode();
                    obj.roller_options(now, mode as _);
                    obj.roller_selected(selected, false);
                }
            }
            return;
        }
        // A text field's placeholder is a string inside the widget, not a
        // child. The typed text is somebody's input and is never touched, so
        // no descending either.
        if obj.check_type(&raw const lv_textarea_class) {
            let hint = lv_textarea_get_placeholder_text(raw);
            if !hint.is_null() {
                let hint = lv::from_cstr(hint);
                if !hint.is_empty() {
                    let now = Table::convert(from, to, &hint);
                    if now != hint {
                        obj.ta_placeholder(now);
                    }
                }
            }
            return;
        }
        if obj.is_label() {
            // A dotted label hands back its shortened text, which matches
            // nothing; set_text(NULL) puts the characters back first.
            if lv_label_get_long_mode(raw) == LV_LABEL_LONG_MODE_DOTS {
                lv_label_set_text(raw, ptr::null());
            }
            let text = obj.get_text();
            if !text.is_empty() {
                let now = Table::convert(from, to, &text);
                if now != text {
                    obj.text(now);
                }
            }
        }
    }
    for c in obj.children() {
        relabel_tree(c, from, to);
    }
}

/// Every screen, the top, system and bottom layers included: the top bar,
/// the quick panel, the pop-overs and the toasts live there.
fn relabel_everything(from: &Table, to: &Table) {
    for s in lv::all_screens() {
        relabel_tree(s, from, to);
    }
}

// ---------------------------------------------------------------------------
// gui_init
// ---------------------------------------------------------------------------

/// Builds the whole interface, every page in the order the pages need each
/// other, and opens the main menu (or the first-boot questions). Once, on the
/// UI thread, after the fonts and a display.
pub fn init(cfg: &GuiConfig) {
    // Colours first: every screen below styles itself from the palette.
    theme::init();

    // The player sheet is parked off the right edge of the top layer, which
    // makes that layer scrollable unless told otherwise -- and then a
    // sideways drag scrolls the whole layer, status bar and back button with
    // it.
    let top = lv::layer_top();
    top.scrollable(false);
    top.scrollbar_mode(LV_SCROLLBAR_MODE_OFF);

    screens::create_all();
    if screens::PLAYER.get().is_none() {
        screens::PLAYER.set(Some(Obj::new_obj(top))); // a sheet, not a page
    }

    // The persistent top bar, and the back button that hides on the main page.
    topbar::init(cfg);
    switcher::back_btn_init(cfg);

    // Before the settings pages: the display page draws its screensaver
    // switch from what this has read from the config.
    screensaver::init(cfg);
    // The rounded corners, above everything, the screensaver included.
    corners::init(cfg);

    main_menu::init(cfg);
    music::init(cfg);
    coverflow::init(cfg);

    // Wireless: the radio pages first, so the section's tiles and the control
    // centre's long presses have somewhere to point.
    wifisettings::init(cfg);
    wifitransfer::init(cfg); // after wifisettings: its "no Wi-Fi" row points there
    airplay::init(cfg); // likewise
    dlna::init(cfg); // likewise
    sonixlink::init(cfg); // likewise
    airpodspage::init(cfg); // before btaudio: its AirPods row points here
    btaudio::init(cfg); // before btsettings: its gear points here
    btreceiverpage::init(cfg); // likewise, the button beside the gear
    btsettings::init(cfg);
    wireless::init(cfg);

    // Radio before the section, so its tile has somewhere to point.
    radiopage::init(cfg);
    dacpage::init(cfg);
    // After dacpage: the More section points at its pages.
    gearboyplay::init(cfg); // before the list: one of its rows leads here
    gearboysettings::init(cfg); // before the page: its gear opens this
    gearboypage::init(cfg);
    flappybird::init(cfg);
    metronomepage::init(cfg);
    // Before morepage: the books tile opens the shelf, the shelf the reader.
    ebookreader::init(cfg);
    ebookmarkspage::init(cfg); // before ebookpage: its corner button opens it
    ebooksettings::init(cfg); // likewise, the other corner button
    ebookpage::init(cfg);
    morepage::init(cfg);
    textview::init(cfg); // before filespage: a text file tapped there opens here
    imageview::init(cfg); // likewise, a picture
    filespage::init(cfg);
    // The streamed artwork's cache on the card, before the services' pages.
    qobuzart::init(cfg);
    streaming::init(cfg);

    player::init(cfg);
    browser::init(cfg);

    // remap and the control centre's order page before settings: their rows
    // carry the screens, which have to exist already.
    remap::init(cfg);
    ccsettings::init(cfg);
    kblayoutpage::init(cfg); // the keyboard-language row on the same page
    settings::init(cfg);
    devoptions::init(cfg);
    processespage::init(cfg); // what the devoptions entry opens
    // After devoptions: the system entry opens the page that can unlock it.
    systempage::init(cfg);
    // appearance::init builds the boot-logo page its row carries first.
    appearance::init(cfg);
    language::init(cfg);
    libraryscan::init(cfg);
    msebsettings::init(cfg); // before musicsettings: the MSEB page hangs its gear off it
    eqsettings::init(cfg); // and the equalizer page its own
    peqsettings::init(cfg); // the parametric page's preset screen
    peqautoeq::init(cfg); // the AutoEq search on that page
    // Also builds the artist exceptions, Last.fm, EQ and PEQ pages.
    musicsettings::init(cfg);
    search::init(cfg);
    medialist::init(cfg);
    playlistpage::init(cfg);
    audiobookextras::init(cfg); // the bookmarks and summary pages
    audiobooks::init(cfg);
    chapters::init(cfg);
    lyricsearch::init(cfg);
    trackmenu::init(cfg);

    // The leftward swipe that pulls the player in works on the browsing
    // pages, NOT on the settings pages nor the queue, where a stray drag
    // would yank the player over what is being adjusted or read. The details
    // page is absent on purpose: it is reached FROM the player.
    for s in [
        &screens::MAIN_MENU,
        &screens::MUSIC,
        &screens::BROWSER,
        &screens::MEDIALIST,
        &screens::MEDIALIST_TRACKS,
        &screens::MEDIALIST_ALBUMS,
        &screens::AUDIOBOOKS,
        &screens::WIRELESS,
        &screens::STREAMING,
        &screens::RADIOPAGE,
        &screens::RADIOLIST,
        &screens::RADIOSEARCH,
        &screens::MOREPAGE,
    ] {
        if let Some(o) = s.get() {
            player::sheet_attach_drag(o, true);
        }
    }

    // The rightward swipe back works everywhere a page can go back from,
    // settings and queue included. The scan pages stay out -- their only
    // exits are their own buttons -- and the handler skips the main menu.
    for s in [
        &screens::MAIN_MENU,
        &screens::MUSIC,
        &screens::BROWSER,
        &screens::SETTINGS,
        &screens::DEVOPTIONS,
        &screens::PROCESSESPAGE,
        &screens::MUSICSETTINGS,
        &screens::POWERSETTINGS,
        &screens::APPEARANCE,
        &screens::LANGUAGE,
        &screens::MEDIALIST,
        &screens::MEDIALIST_TRACKS,
        &screens::MEDIALIST_ALBUMS,
        &screens::AUDIOBOOKS,
        &screens::AUDIOBOOKSETTINGS,
        &screens::QUEUE,
        &screens::CHAPTERS,
        &screens::DETAILS,
        &screens::AUDIOBOOKCONTROLS,
        &screens::LYRICSEARCH,
        &screens::WIRELESS,
        &screens::WIFISETTINGS,
        &screens::BTSETTINGS,
        &screens::BTAUDIO,
        &screens::AIRPODSPAGE,
        &screens::AIRPLAY,
        &screens::STREAMING,
        &screens::RADIOPAGE,
        &screens::RADIOLIST,
        &screens::RADIOSEARCH,
        &screens::DLNA,
        &screens::SONIXLINK,
        &screens::MOREPAGE,
        &screens::GEARBOYPAGE,
        &screens::METRONOMEPAGE,
    ] {
        switcher::attach_back_gesture(s.get());
    }

    quickpanel::init(cfg); // above the pages, under the popover and power menu
    popover::init(); // its veil must sit above the other top-layer chrome
    powersettings::init(cfg);
    confirm::init(cfg);
    toast::init(cfg);
    lowbattery::init(cfg);

    // The screensaver is drawn both when the panel goes dark (so the wake
    // opens on it) and when it lights up; and the player tells it to let go
    // of the artwork before freeing it, since a track can change behind a
    // blanked panel.
    power::set_wake_hook(Some(screensaver::prepare));
    player::set_cover_release_cb(Some(screensaver::release_artwork));

    // The notice card, the bridge's drain timer and the modal.
    init_core(cfg);

    // The volume HUD and the power menu, above every page.
    volume_overlay::init(cfg);
    powermenu::init(cfg);

    // On a first boot the clock panel comes up over everything: nothing the
    // player timestamps can be trusted until it knows the time.
    timeset::init(cfg);
    // Two questions on a player that has never run, language first, so the
    // clock is asked in a language just chosen. Confirming the language
    // brings the clock (via the Wi-Fi step) up itself.
    welcome::init(cfg);
    setupwifi::init(cfg); // the step between the language and the clock

    lang::set_relabel_hook(relabel_everything);

    if language::needed() {
        welcome::show_first_boot();
    } else if timeset::needed() {
        timeset::show();
    }

    if let Some(m) = screens::MAIN_MENU.get() {
        switcher::switch_screen(m);
    }
}

/// The notice card, the bridge and the modal. Part of gui_init in C; the
/// pages are built around it.
pub fn init_core(cfg: &GuiConfig) {
    // The veil is what makes "tap anywhere else to dismiss" possible; the card
    // is clickable so a tap on it is not a tap outside.
    let veil = veil_create();
    veil.on(LV_EVENT_CLICKED, |_| popup_dismiss());
    let popup = notice_card(veil, cfg, 22, 12);
    popup.clickable(true);
    let icon = Obj::image(popup);
    icon.src(&*ICON_HEADPHONES_BIG);
    icon.add_style(&STYLE_ICON, 0);
    icon.hidden(true);
    POPUP_LABEL.set(Some(wrapped_label(popup, &STYLE_TEXT, font::ui22())));
    POPUP_VEIL.set(Some(veil));
    POPUP.set(Some(popup));
    POPUP_ICON.set(Some(icon));

    // Three seconds: long enough to read a whole sentence.
    let t = Timer::new(3000, |_| popup_dismiss());
    t.pause(); // nothing to hide until a notice is shown
    POPUP_TIMER.set(Some(t));

    post_init();
    modal_init(cfg);
}

#[cfg(test)]
mod init_tests {
    use super::*;
    use crate::testutil::{with_lvgl, H, W};

    /// gui_init end to end: every page built in the C order, without a card,
    /// then a few passes of the timers with a key and a notice through the
    /// bridge, as the button threads would send them.
    #[test]
    fn gui_init_builds_every_page() {
        with_lvgl(|| {
            let cfg = GuiConfig { screen_width: W, screen_height: H, padding: 15, top_bar_height: 44, sd_root_path: String::new() };
            init(&cfg);
            for s in [&screens::MAIN_MENU, &screens::PLAYER, &screens::SETTINGS, &screens::MUSICSETTINGS, &screens::STREAMING, &screens::MOREPAGE] {
                assert!(s.get().is_some_and(|o| o.child_count() > 0), "a page was left empty");
            }
            assert!(crate::audio::eqpage::screen().is_some() && crate::audio::peqpage::screen().is_some());
            std::thread::spawn(|| {
                notify_volume(30);
                notify_popup("sd_card_missing");
            })
            .join()
            .unwrap();
            for _ in 0..5 {
                post_service();
                lv::tick_inc(40);
                lv::timer_handler();
            }
            assert!(POPUP_VEIL.get().is_some_and(|v| !v.is_hidden()));
        });
    }

    #[test]
    fn relabel_follows_the_language() {
        with_lvgl(|| {
            let from = Table::parse("music = Music\nmonths = Jan\\nFeb\n");
            let to = Table::parse("music = Musik\nmonths = Jän\\nFeb\n");
            let scr = Obj::screen();
            let l = Obj::label(scr);
            l.text("Music");
            let other = Obj::label(scr);
            other.text("Some Track");
            let ta = Obj::textarea(scr);
            ta.ta_placeholder("Music");
            ta.ta_text("Music");
            relabel_tree(scr, &from, &to);
            assert_eq!(l.get_text(), "Musik");
            assert_eq!(other.get_text(), "Some Track");
            assert_eq!(unsafe { lv::from_cstr(lv_textarea_get_placeholder_text(ta.raw())) }, "Musik");
            assert_eq!(ta.ta_get_text(), "Music"); // typed text is never touched
            scr.delete();
        });
    }
}
