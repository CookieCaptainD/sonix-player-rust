//! The thank-you hidden in About (easteregg.c).
//!
//! Five taps on a row and then a press held down bring up a donation QR code
//! over the page. A tap anywhere outside it puts it away and leaves a red heart
//! bouncing in the middle of the screen for a second. It is hidden rather than
//! a settings button on purpose: whoever finds it was looking.

use crate::lv::{self, sys::*, Anim, Obj, Ui, UiRef, OPA_70, OPA_COVER, OPA_TRANSP};
use crate::nowplaying::cover::{self, CoverImage, Fit};
use crate::shell::gui::GuiConfig;
use crate::shell::icons::ICON_HEART;
use sonix_system::core::lang;
use sonix_system::core::respath::SONIX_RESOURCE_DIR;
use sonix_system::log_err;
use std::ffi::c_void;

// Ko-fi takes no cards issued in Russia, so the Russian interface gets a
// Boosty code instead. The language is the only thing to go on: the device
// has no country and no account.
//
// The pictures live in the resource tree rather than in the binary: a
// 380x380 RGB565 bitmap is not worth keeping resident for something seen
// once. 380 px for a 37-module code is about 9 px per module, which every
// phone camera reads at arm's length; drawn 1:1, so no scaling.
const QR_KOFI: &str = "ko-fi-qr-code.png";
const QR_BOOSTY: &str = "boosty-qr-code.png";
const QR_SIZE: i32 = 380;
/// The white card's margin, so its rounded corners do not eat the quiet zone.
const QR_PAD: i32 = 14;
/// Taps before the press that opens it.
const TAPS: i32 = 5;

// The heart grows from nothing to its own size: LVGL draws it 1:1 at the end
// of the animation and never above it.
const HEART_GROW_MS: u32 = 700;
const HEART_HOLD_MS: u32 = 250;
const HEART_FADE_MS: u32 = 500;
const HEART_COLOR: lv_color_t = lv::rgb(228, 55, 70);
const SCALE_NONE: i32 = 256;

static TAP_COUNT: Ui<i32> = Ui::new(0);
// LVGL sends CLICKED on release even after LONG_PRESSED, so the press that
// opens the code would otherwise count as the first tap of the next gesture.
static SWALLOW_NEXT_CLICK: Ui<bool> = Ui::new(false);

static VEIL: Ui<Option<Obj>> = Ui::new(None);
static QR_IMAGE: Ui<Option<Obj>> = Ui::new(None);
static QR: UiRef<Option<CoverImage>> = UiRef::new(None);
static HEART: Ui<Option<Obj>> = Ui::new(None);

/// The file for a language.
fn qr_file(language: &str) -> &'static str {
    if language == "Russian" {
        QR_BOOSTY
    } else {
        QR_KOFI
    }
}

fn qr_release() {
    if let Some(img) = QR_IMAGE.replace(None) {
        img.src_raw(std::ptr::null());
    }
    if let Some(q) = QR.with(|q| q.take()) {
        // The cache is indexed by pointer: the next code loaded could land on
        // the same address.
        unsafe { lv_image_cache_drop(q.image().raw().cast()) };
    }
}

// --- The heart ---

unsafe extern "C" fn heart_scale_cb(obj: *mut c_void, v: i32) {
    lv_image_set_scale(obj.cast(), v as u32);
}

unsafe extern "C" fn heart_opa_cb(obj: *mut c_void, v: i32) {
    lv_obj_set_style_image_opa(obj.cast(), v as lv_opa_t, 0);
}

unsafe extern "C" fn heart_faded_cb(_a: *mut lv_anim_t) {
    if let Some(h) = HEART.replace(None) {
        h.delete();
    }
}

unsafe extern "C" fn heart_grown_cb(_a: *mut lv_anim_t) {
    let Some(h) = HEART.get() else { return };
    Anim::new(h, heart_opa_cb)
        .values(OPA_COVER as i32, OPA_TRANSP as i32)
        .delay(HEART_HOLD_MS)
        .duration(HEART_FADE_MS)
        .completed(heart_faded_cb)
        .start();
}

fn heart_pop() {
    // A second one on top of the first: the old heart goes, animations and
    // all (deleting an object cancels its animations).
    if let Some(h) = HEART.replace(None) {
        h.delete();
    }
    let h = Obj::image(lv::layer_top());
    h.src(&ICON_HEART);
    h.style_image_recolor(HEART_COLOR, 0);
    h.style_image_recolor_opa(OPA_COVER, 0);
    h.center();
    // From a single pixel rather than zero: a zero scale is a zero-wide draw
    // area, and nothing downstream should be asked to divide by it.
    h.image_scale(1);
    HEART.set(Some(h));
    // bounce reaches full size at about two fifths, overshoots back by a
    // twentieth and settles at 1:1: growing with a bounce, never larger.
    Anim::new(h, heart_scale_cb)
        .values(1, SCALE_NONE)
        .duration(HEART_GROW_MS)
        .path(lv_anim_path_bounce)
        .completed(heart_grown_cb)
        .start();
}

// --- The code itself ---

fn qr_close() {
    let Some(veil) = VEIL.replace(None) else { return };
    qr_release();
    veil.delete();
    heart_pop();
}

fn qr_open() {
    if VEIL.get().is_some() {
        return;
    }
    let path = format!("{SONIX_RESOURCE_DIR}/gui/{}", qr_file(&lang::current()));
    let Some(img) = cover::load_image_file(&path, QR_SIZE, QR_SIZE, Fit::Contain) else {
        log_err!("easteregg: cannot read {path}");
        return;
    };
    let src = img.image().raw();
    QR.with(|q| *q = Some(img));

    let veil = Obj::new_obj(lv::layer_top());
    veil.size(lv::pct(100), lv::pct(100));
    veil.pos(0, 0);
    veil.style_bg_color(lv::BLACK, 0);
    veil.style_bg_opa(OPA_70, 0);
    veil.style_border_width(0, 0);
    veil.style_radius(0, 0);
    veil.style_shadow_width(0, 0);
    veil.style_pad_all(0, 0);
    veil.scrollable(false);
    veil.clickable(true);
    veil.on(LV_EVENT_CLICKED, |_| qr_close());
    VEIL.set(Some(veil));

    // White whatever the theme: a code read by a camera is black on white.
    // The card is clickable, which is how a tap on the code is told apart
    // from a tap beside it: the one closes, the other does not.
    let card = Obj::new_obj(veil);
    card.size(QR_SIZE + 2 * QR_PAD, QR_SIZE + 2 * QR_PAD);
    card.style_bg_color(lv::WHITE, 0);
    card.style_bg_opa(OPA_COVER, 0);
    card.style_border_width(0, 0);
    card.style_radius(18, 0);
    card.style_shadow_width(0, 0);
    card.style_pad_all(QR_PAD, 0);
    card.scrollable(false);
    card.center();

    let qi = Obj::image(card);
    qi.src_raw(src.cast());
    qi.center();
    QR_IMAGE.set(Some(qi));
}

// --- The gesture ---

fn row_clicked() {
    if SWALLOW_NEXT_CLICK.replace(false) {
        return;
    }
    if TAP_COUNT.get() < TAPS {
        TAP_COUNT.set(TAP_COUNT.get() + 1);
    }
}

/// Whether the press opens the code; either way the count starts over.
fn row_long_pressed() -> bool {
    SWALLOW_NEXT_CLICK.set(true);
    TAP_COUNT.replace(0) >= TAPS
}

/// Wires the gesture to a settings row. The row must be clickable, which is
/// what settingsrow::add builds and an info row takes away.
pub fn attach(row: Option<Obj>) {
    let Some(row) = row else { return };
    row.clickable(true);
    row.on(LV_EVENT_CLICKED, |_| row_clicked());
    row.on(LV_EVENT_LONG_PRESSED, |_| {
        if row_long_pressed() {
            qr_open();
        }
    });
}

/// Forgets a half-finished gesture. The page calls this when it is opened,
/// so taps left over from the last visit do not count towards this one.
pub fn reset() {
    TAP_COUNT.set(0);
    SWALLOW_NEXT_CLICK.set(false);
}

/// No screen of its own: it lives on the top layer over About.
pub fn screen() -> Option<Obj> {
    None
}

pub fn init(_cfg: &GuiConfig) {}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn language_picks_code() {
        assert_eq!(qr_file("Russian"), QR_BOOSTY);
        assert_eq!(qr_file("English"), QR_KOFI);
    }

    #[test]
    fn gesture_needs_five_taps_then_a_press() {
        crate::testutil::with_lvgl(|| {
            reset();
            for _ in 0..4 {
                row_clicked();
            }
            assert!(!row_long_pressed());
            row_clicked(); // the release of that press, swallowed
            for _ in 0..5 {
                row_clicked();
            }
            assert!(row_long_pressed());
            reset();
        });
    }

    #[test]
    fn heart_pops_and_attach_builds() {
        crate::testutil::with_lvgl(|| {
            let row = Obj::new_obj(lv::screen_active());
            attach(Some(row));
            row.send_event(LV_EVENT_SCREEN_LOADED, std::ptr::null_mut());
            heart_pop();
            assert!(HEART.get().is_some());
            if let Some(h) = HEART.replace(None) {
                h.delete();
            }
            row.delete();
        });
    }
}
