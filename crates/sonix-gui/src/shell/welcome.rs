//! The first thing seen on a freshly started device (welcome.c): a greeting
//! cycling through the shipped languages, and a button to begin.
//!
//! It asks nothing: the language is chosen on the next page. It says the
//! device has started and that it speaks the holder's language, which is the
//! only useful information before one has been picked.

use crate::lv::{self, font, sys::*, Anim, Obj, Timer, Ui, OPA_COVER, OPA_TRANSP, RADIUS_CIRCLE};
use crate::settings::language;
use crate::shell::gui::GuiConfig;
use crate::shell::theme::{self, STYLE_SCREEN, STYLE_TEXT};
use sonix_system::core::lang::tr;
use sonix_system::device::power;
use std::ffi::c_void;

// Literal rather than from tr(): the shipped languages greeting at once, not
// one string in the chosen language, which has not been chosen yet. English
// first: the player starts in it on first boot, and it is shown first. After
// that the cycle picks at random, never the same word twice running.
// The default face draws Cyrillic, kana and CJK, so none needs its own font.
const WORDS: [&str; 12] = [
    "Welcome",          // English
    "Benvenuto",        // Italian
    "Willkommen",       // German
    "Bienvenue",        // French
    "Bienvenido",       // Spanish
    "Welkom",           // Dutch
    "Witamy",           // Polish
    "Vítejte",          // Czech
    "Bem-vindo",        // Portuguese
    "Добро пожаловать", // Russian
    "欢迎",             // Chinese
    "ようこそ",         // Japanese
];

/// The word rests, slides out, and the next slides in over the same time.
const HOLD_MS: u32 = 1500;
const SLIDE_MS: u32 = 380;
/// Deliberately small: it accompanies the fade rather than being a carousel.
const SLIDE_PX: i32 = 46;

static PANEL: Ui<Option<Obj>> = Ui::new(None);
static WORD: Ui<Option<Obj>> = Ui::new(None);
static START_BTN: Ui<Option<Obj>> = Ui::new(None);
static HOLD_TIMER: Ui<Option<Timer>> = Ui::new(None);
static CURRENT: Ui<i32> = Ui::new(-1);
static RNG: Ui<u32> = Ui::new(1);

/// xorshift32. The cycle is random and needs a seed (init takes the clock):
/// without one the words would come in one fixed order on every boot.
fn rand() -> u32 {
    let mut x = RNG.get().max(1);
    x ^= x << 13;
    x ^= x >> 17;
    x ^= x << 5;
    RNG.set(x);
    x
}

/// Random, but never the same word twice in a row: with this few words a
/// repeat looks like a stuck animation rather than a random pick.
fn next_word(current: i32, mut rnd: impl FnMut() -> u32) -> i32 {
    let n = WORDS.len() as u32;
    if n <= 1 {
        return 0;
    }
    loop {
        let pick = (rnd() % n) as i32;
        if pick != current {
            return pick;
        }
    }
}

unsafe extern "C" fn set_x(obj: *mut c_void, v: i32) {
    lv_obj_set_style_translate_x(obj.cast(), v, 0);
}

unsafe extern "C" fn set_opa(obj: *mut c_void, v: i32) {
    lv_obj_set_style_opa(obj.cast(), v as lv_opa_t, 0);
}

/// Slides in from the right while fading up.
fn slide_in(w: Obj) {
    Anim::new(w, set_x).values(SLIDE_PX, 0).duration(SLIDE_MS).path(lv_anim_path_ease_out).start();
    Anim::new(w, set_opa).values(OPA_TRANSP as i32, OPA_COVER as i32).duration(SLIDE_MS).start();
    start_hold();
}

unsafe extern "C" fn slide_out_done(_a: *mut lv_anim_t) {
    let Some(w) = WORD.get() else { return };
    let c = next_word(CURRENT.get(), rand);
    CURRENT.set(c);
    w.text(WORDS[c as usize]);
    slide_in(w);
}

/// Slides out to the left while fading down, then swaps the word.
fn slide_out() {
    let Some(w) = WORD.get() else { return };
    Anim::new(w, set_x).values(0, -SLIDE_PX).duration(SLIDE_MS).path(lv_anim_path_ease_in).start();
    // The continuation hangs off the fade, not the slide: opacity decides when
    // the old word is no longer visible, the moment it can be swapped unseen.
    Anim::new(w, set_opa)
        .values(OPA_COVER as i32, OPA_TRANSP as i32)
        .duration(SLIDE_MS)
        .completed(slide_out_done)
        .start();
}

fn start_hold() {
    if let Some(t) = HOLD_TIMER.replace(None) {
        t.delete();
    }
    let t = Timer::new(HOLD_MS, |_| {
        HOLD_TIMER.set(None); // single shot: LVGL deletes it after this
        slide_out();
    });
    t.set_repeat_count(1);
    HOLD_TIMER.set(Some(t));
}

fn stop_cycle() {
    if let Some(t) = HOLD_TIMER.replace(None) {
        t.delete();
    }
    if let Some(w) = WORD.get() {
        lv::anim_delete(w, None);
    }
}

fn refresh_theme() {
    if let Some(b) = START_BTN.get() {
        b.style_bg_color(theme::theme().accent, 0);
    }
}

/// No screen of its own: a panel on the top layer.
pub fn screen() -> Option<Obj> {
    None
}

pub fn init(cfg: &GuiConfig) {
    let seed = std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH).map(|d| d.as_secs() as u32).unwrap_or(1);
    RNG.set(seed | 1);

    let panel = Obj::new_obj(lv::layer_top());
    panel.size(cfg.screen_width, cfg.screen_height);
    panel.align(LV_ALIGN_TOP_LEFT, 0, 0);
    panel.add_style(&STYLE_SCREEN, 0);
    panel.style_border_width(0, 0);
    panel.style_radius(0, 0);
    panel.style_pad_all(cfg.padding, 0);
    panel.scrollable(false);
    panel.hidden(true);
    // Only two elements, so they are centred rather than stacked from the top
    // as on the language page, which holds more.
    panel.flex_flow(LV_FLEX_FLOW_COLUMN);
    panel.flex_align(LV_FLEX_ALIGN_CENTER, LV_FLEX_ALIGN_CENTER, LV_FLEX_ALIGN_CENTER);
    panel.style_pad_gap(64, 0);

    let word = Obj::label(panel);
    word.text(WORDS[0]);
    word.add_style(&STYLE_TEXT, 0);
    word.style_text_font(font::ui32(), 0);
    // "Добро пожаловать" is the wide one at 32 px: one centred line, sized so
    // the longest word does not reach the edges.
    word.width(cfg.screen_width - 4 * cfg.padding);
    word.style_text_align(LV_TEXT_ALIGN_CENTER, 0);

    let btn = Obj::button(panel);
    btn.size(228, 64);
    btn.style_radius(RADIUS_CIRCLE, 0);
    btn.style_bg_color(theme::theme().accent, 0);
    btn.style_shadow_width(0, 0);
    btn.style_border_width(0, 0);
    btn.on(LV_EVENT_CLICKED, |_| {
        stop_cycle();
        if let Some(p) = PANEL.get() {
            p.hidden(true);
        }
        // The next page holds the display on itself, so nothing is released
        // here: the panel must not blank between the two pages.
        language::show_first_boot();
    });
    let l = Obj::label(btn);
    l.text(&tr("welcome_start"));
    l.style_text_font(font::ui24(), 0);
    l.style_text_color(lv::WHITE, 0);
    l.center();

    PANEL.set(Some(panel));
    WORD.set(Some(word));
    START_BTN.set(Some(btn));
    theme::register_refresh(refresh_theme);
}

/// Shows the page. The start button closes it and opens the language choice
/// itself, so the caller has nothing to chain.
pub fn show_first_boot() {
    let (Some(panel), Some(word)) = (PANEL.get(), WORD.get()) else { return };
    // Always starts on "Welcome", standing still while the page appears; the
    // cycle starts afterwards.
    CURRENT.set(0);
    word.text(WORDS[0]);
    word.style_translate_x(0, 0);
    word.style_opa(OPA_COVER, 0);
    panel.hidden(false);
    panel.move_foreground();
    start_hold();
    // As on the other first-boot pages: reading takes as long as it takes,
    // and blanking while a top-layer panel is up also kills the touchscreen.
    power::hold_screen_on(true);
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn next_word_never_repeats() {
        let mut seq = [3u32, 3, 3, 5].into_iter();
        assert_eq!(next_word(3, || seq.next().unwrap()), 5);
        for _ in 0..100 {
            let c = CURRENT.get().max(0);
            let n = next_word(c, rand);
            assert_ne!(n, c);
            assert!((n as usize) < WORDS.len());
            CURRENT.set(n);
        }
    }

    #[test]
    fn page_builds() {
        use crate::testutil::{with_lvgl, H, W};
        with_lvgl(|| {
            let cfg = GuiConfig { screen_width: W, screen_height: H, padding: 12, top_bar_height: 48, sd_root_path: "/tmp".into() };
            init(&cfg);
            assert!(PANEL.get().is_some());
            lv::screen_active().send_event(LV_EVENT_SCREEN_LOADED, std::ptr::null_mut());
            stop_cycle();
            if let Some(p) = PANEL.replace(None) {
                p.delete();
            }
            WORD.set(None);
            START_BTN.set(None);
        });
    }
}
