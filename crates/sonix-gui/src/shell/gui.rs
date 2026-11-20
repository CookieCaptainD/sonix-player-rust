//! The interface's core (gui.c): the bridge from other threads onto the UI
//! thread, the three-second notice, the modal that stays until its job is
//! over, and the check whether an object is still alive.

use super::icons::{ICON_BLUETOOTH_CONNECTING, ICON_HEADPHONES_BIG};
use super::theme::{self, STYLE_CARD, STYLE_ICON, STYLE_TEXT, STYLE_TEXT_DIM};
use crate::lv::{self, font, sys::*, Image, Obj, Timer, Ui, OPA_60, SIZE_CONTENT};
use sonix_system::core::lang::tr;
use sonix_system::device::{system::storage, usb};
use sonix_system::log_err;
use std::collections::VecDeque;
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
    POST_TIMER.set(Some(Timer::new(period, post_drain)));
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
