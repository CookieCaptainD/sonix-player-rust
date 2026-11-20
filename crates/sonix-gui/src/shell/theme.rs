//! The handful of colours the whole UI is built from (theme.c). Two presets,
//! dark and light; everything on screen pulls from the active one through the
//! shared styles, so switching themes is a style update and a repaint.

use crate::lv::{self, prop, sys::*, Obj, Style, Ui, UiRef, OPA_10, OPA_40, OPA_COVER, RADIUS_CIRCLE};
use sonix_system::core::config;
use sonix_system::device::bootlogo;

#[derive(Clone, Copy, Debug, PartialEq)]
pub struct Palette {
    pub screen_bg: lv_color_t,       // page background
    pub surface: lv_color_t,         // list rows, cards
    pub surface_pressed: lv_color_t, // the same, while a finger is on it
    pub panel: lv_color_t,           // status bar and the player's control block
    pub cover_bg: lv_color_t,        // behind the artwork, when a track has none
    pub text_primary: lv_color_t,
    pub text_secondary: lv_color_t,
    pub accent: lv_color_t, // the blue used for active things
    pub dark: bool,
}

// Shared styles. Widgets add these instead of setting colours themselves.
pub static STYLE_SCREEN: Style = Style::new();
pub static STYLE_PANEL: Style = Style::new();
pub static STYLE_CARD: Style = Style::new();
pub static STYLE_CARD_PRESSED: Style = Style::new();
pub static STYLE_TEXT: Style = Style::new();
pub static STYLE_TEXT_DIM: Style = Style::new();
pub static STYLE_ICON: Style = Style::new(); // image_recolor for monochrome icons
pub static STYLE_SWITCH: Style = Style::new(); // switch track, off state
pub static STYLE_SWITCH_CHECKED: Style = Style::new(); // switch indicator, on state
/// A plain accent fill, for anything that must follow the accent without the
/// page repainting it: a hand-set colour is a snapshot of the accent then.
pub static STYLE_ACCENT_BG: Style = Style::new();
/// A slider's unfilled part: secondary text at low opacity.
pub static STYLE_SLIDER_TRACK: Style = Style::new();

pub const ACCENT_COUNT: usize = 6;

// GNOME Adwaita (libadwaita) colours, dark variant: window #242424, cards
// #303030, accent blue #3584e4; secondary text white at 55% on the card.
const DARK: Palette = Palette {
    screen_bg: lv::rgb(36, 36, 36),
    surface: lv::rgb(48, 48, 48),
    surface_pressed: lv::rgb(64, 64, 64),
    panel: lv::rgb(30, 30, 30),
    cover_bg: lv::rgb(30, 30, 30),
    text_primary: lv::rgb(255, 255, 255),
    text_secondary: lv::rgb(160, 160, 160),
    accent: lv::rgb(53, 132, 228),
    dark: true,
};

// Adwaita light, with the window pushed further from white than stock
// #fafafa: on this panel white cards on it are indistinguishable.
const LIGHT: Palette = Palette {
    screen_bg: lv::rgb(236, 237, 240),
    surface: lv::rgb(255, 255, 255),
    surface_pressed: lv::rgb(221, 223, 228),
    panel: lv::rgb(255, 255, 255),
    cover_bg: lv::rgb(224, 226, 230),
    text_primary: lv::rgb(50, 50, 50),
    text_secondary: lv::rgb(115, 115, 115),
    accent: lv::rgb(53, 132, 228),
    dark: false,
};

/// Adwaita's named accents: blue (the default), then warm to cool.
const ACCENT_COLORS: [lv_color_t; ACCENT_COUNT] = [
    lv::rgb(53, 132, 228), // blue #3584e4
    lv::rgb(255, 120, 0),  // orange #ff7800
    lv::rgb(229, 165, 10), // yellow #e5a50a
    lv::rgb(46, 194, 126), // green #2ec27e
    lv::rgb(145, 65, 172), // purple #9141ac
    lv::rgb(213, 97, 153), // pink #d56199
];

// How much of the accent's saturation a neutral borrows: dark surfaces take
// more before the hue reads as a colour; the light ones would turn pastel.
const TINT_STRENGTH_DARK: f32 = 0.30;
const TINT_STRENGTH_LIGHT: f32 = 0.15;

/// The chosen preset, kept apart from the palette in force: with the dynamic
/// tint on, that is a derived copy.
static DARK_SELECTED: Ui<bool> = Ui::new(true);
static DYNAMIC_TINT: Ui<bool> = Ui::new(false);
static ACCENT_INDEX: Ui<usize> = Ui::new(0);
static ACTIVE: Ui<Palette> = Ui::new(DARK);

static REFRESH_CBS: UiRef<Vec<fn()>> = UiRef::new(Vec::new());

pub fn accent_preset(index: i32) -> lv_color_t {
    ACCENT_COLORS[if (0..ACCENT_COUNT as i32).contains(&index) { index as usize } else { 0 }]
}

pub fn get_accent() -> i32 {
    ACCENT_INDEX.get() as i32
}

/// Gives a neutral the accent's hue while keeping exactly how light it is: the
/// brightest channel of the result is that of the input. The two below it come
/// down, so a tinted surface is fractionally darker than the plain one.
fn tint_with(c: lv_color_t, accent: lv_color_t, strength: f32) -> lv_color_t {
    let amax = accent.red.max(accent.green).max(accent.blue);
    let amin = accent.red.min(accent.green).min(accent.blue);
    let cmax = c.red.max(c.green).max(c.blue);
    if amax == amin || cmax == 0 {
        return c; // a grey accent has no hue to lend, and black takes none
    }
    // The accent's shape: 1 on its brightest channel, 0 on its darkest, applied
    // to the neutral's own brightness.
    let span = (amax - amin) as f32;
    let sat = span / amax as f32 * strength;
    let ch = |a: u8| {
        let shape = (a as f32 - amin as f32) / span;
        (cmax as f32 * (1.0 - sat * (1.0 - shape)) + 0.5) as u8
    };
    lv::rgb(ch(accent.red), ch(accent.green), ch(accent.blue))
}

/// The palette in force: the chosen preset, or a tinted copy of it.
fn rebuild_active() {
    let mut base = if DARK_SELECTED.get() { DARK } else { LIGHT };
    base.accent = ACCENT_COLORS[ACCENT_INDEX.get()];
    if !DYNAMIC_TINT.get() {
        ACTIVE.set(base);
        return;
    }
    let s = if base.dark { TINT_STRENGTH_DARK } else { TINT_STRENGTH_LIGHT };
    let mut t = base;
    t.screen_bg = tint_with(base.screen_bg, base.accent, s);
    t.surface = tint_with(base.surface, base.accent, s);
    t.surface_pressed = tint_with(base.surface_pressed, base.accent, s);
    t.panel = tint_with(base.panel, base.accent, s);
    t.cover_bg = tint_with(base.cover_bg, base.accent, s);
    // Text keeps the plain colours: the monochrome icons are recoloured with
    // text_primary and are meant to come through the tint untouched.
    ACTIVE.set(t);
}

/// Pushes the active palette into the shared styles.
fn apply_palette() {
    let a = ACTIVE.get();
    STYLE_SCREEN.bg_color(a.screen_bg);
    STYLE_PANEL.bg_color(a.panel);
    STYLE_CARD.bg_color(a.surface);
    STYLE_CARD.text_color(a.text_primary);
    STYLE_CARD_PRESSED.bg_color(a.surface_pressed);
    STYLE_TEXT.text_color(a.text_primary);
    STYLE_TEXT_DIM.text_color(a.text_secondary);
    STYLE_ICON.image_recolor(a.text_primary);
    STYLE_SWITCH.bg_color(a.surface_pressed);
    STYLE_SWITCH_CHECKED.bg_color(a.accent);
    STYLE_ACCENT_BG.bg_color(a.accent);
    STYLE_SLIDER_TRACK.bg_color(a.text_secondary);
}

/// Builds the shared styles. Once, before any screen is created.
pub fn init() {
    for s in [&STYLE_SCREEN, &STYLE_PANEL, &STYLE_CARD, &STYLE_CARD_PRESSED] {
        s.init();
        s.bg_opa(OPA_COVER);
    }
    // The default theme grows a pressed button by a few pixels; on a list of
    // cards that reads as the row jumping out of the list.
    STYLE_CARD_PRESSED.transform_width(0);
    STYLE_CARD_PRESSED.transform_height(0);
    STYLE_TEXT.init();
    STYLE_TEXT_DIM.init();
    STYLE_ICON.init();
    STYLE_ICON.image_recolor_opa(OPA_COVER);
    for s in [&STYLE_SWITCH, &STYLE_SWITCH_CHECKED, &STYLE_ACCENT_BG] {
        s.init();
        s.bg_opa(OPA_COVER);
    }
    STYLE_SLIDER_TRACK.init();
    STYLE_SLIDER_TRACK.bg_opa(OPA_40);
    STYLE_SLIDER_TRACK.radius(RADIUS_CIRCLE);

    {
        let cfg = config::main();
        // Whatever was chosen last time; dark on a first boot.
        DARK_SELECTED.set(cfg.get_bool("ui", "dark_theme", true));
        let accent = cfg.get_int("ui", "accent", 0);
        ACCENT_INDEX.set(if (0..ACCENT_COUNT as i64).contains(&accent) { accent as usize } else { 0 });
        DYNAMIC_TINT.set(cfg.get_bool("ui", "dynamic_tint", false));
    }
    rebuild_active();
    apply_palette();
    // The marker on the flash may be missing or older than these settings.
    bootlogo::follow(ACTIVE.get().dark, ACCENT_INDEX.get() as i32);
}

/// The ring that tells a slider's knob from what is behind it: a hairline of
/// black in the dark theme, a real grey outline on the near-white light cards.
/// When the slider is built and from the page's theme-refresh callback.
pub fn apply_slider_knob(slider: Option<Obj>) {
    let Some(s) = slider else { return };
    let dark = theme().dark;
    s.style_border_color(if dark { lv::BLACK } else { lv::rgb(120, 120, 120) }, LV_PART_KNOB);
    s.style_border_opa(if dark { OPA_10 } else { OPA_COVER }, LV_PART_KNOB);
    s.style_border_width(if dark { 1 } else { 2 }, LV_PART_KNOB);
}

/// Anything that can't be a shared style -- an icon recoloured at runtime, the
/// blurred artwork -- registers here and is called after every switch.
pub fn register_refresh(cb: fn()) {
    REFRESH_CBS.with(|v| v.push(cb));
}

pub fn theme() -> Palette {
    ACTIVE.get()
}

pub fn is_dark() -> bool {
    ACTIVE.get().dark
}

/// A specific theme rather than a flip; nothing when already active.
pub fn set_dark(dark: bool) {
    if ACTIVE.get().dark != dark {
        toggle();
    }
}

// Which palette each page was last walked for. Refreshing every object of
// every screen takes far longer than a frame for a change that moves only
// colours, so only the page in front is walked at the change; the others the
// first time they are shown again.
static PALETTE_GENERATION: Ui<u32> = Ui::new(1);
static SCREEN_GENS: UiRef<Vec<(Obj, u32)>> = UiRef::new(Vec::new());

/// True when `screen` carries an older palette than the one in force, and
/// records it as walked. A screen never seen is current: it was built from
/// the styles as they stand.
fn screen_is_stale(screen: Obj) -> bool {
    let gen = PALETTE_GENERATION.get();
    SCREEN_GENS.with(|v| match v.iter_mut().find(|(s, _)| *s == screen) {
        Some(e) if e.1 == gen => false,
        Some(e) => {
            e.1 = gen;
            true
        }
        None => {
            v.push((screen, gen));
            false
        }
    })
}

/// One tree, refreshed against its styles, children included.
fn refresh_tree(obj: Obj) {
    obj.refresh_style(LV_PART_ANY, prop::ANY);
}

/// With the page about to be put on screen: walks a page that was hidden when
/// the palette moved, and does nothing otherwise.
pub fn notify_screen_shown(screen: Option<Obj>) {
    if let Some(s) = screen {
        if screen_is_stale(s) {
            refresh_tree(s);
        }
    }
}

/// The page on screen, the three layers the chrome lives on, then the
/// callbacks, which run for every page and cost about one frame in total.
fn refresh_all() {
    PALETTE_GENERATION.set(PALETTE_GENERATION.get() + 1);
    let screen = lv::screen_active();
    screen_is_stale(screen);
    for o in [screen, lv::layer_top(), lv::layer_sys(), lv::layer_bottom()] {
        refresh_tree(o);
    }
    let cbs = REFRESH_CBS.with(|v| v.clone());
    for cb in cbs {
        cb();
    }
}

fn save_and_follow() {
    {
        let mut cfg = config::main();
        cfg.set_bool("ui", "dark_theme", ACTIVE.get().dark);
        cfg.set_int("ui", "accent", ACCENT_INDEX.get() as i64);
        cfg.set_bool("ui", "dynamic_tint", DYNAMIC_TINT.get());
        cfg.save();
    }
    // The boot logo follows the theme and the accent.
    bootlogo::follow(ACTIVE.get().dark, ACCENT_INDEX.get() as i32);
}

/// Switches between the two presets and repaints.
pub fn toggle() {
    DARK_SELECTED.set(!DARK_SELECTED.get());
    rebuild_active();
    apply_palette();
    save_and_follow();
    refresh_all();
}

/// Appearance > Accent colour: 0 blue (default), 1 orange, 2 yellow, 3 green,
/// 4 purple, 5 pink; both palettes, persisted.
pub fn set_accent(index: i32) {
    ACCENT_INDEX.set(if (0..ACCENT_COUNT as i32).contains(&index) { index as usize } else { 0 });
    rebuild_active(); // the tint is drawn from the accent
    apply_palette();
    save_and_follow();
    refresh_all();
}

pub fn dynamic_tint() -> bool {
    DYNAMIC_TINT.get()
}

/// Appearance > Dynamic tint: the neutral colours borrow the accent's hue.
pub fn set_dynamic_tint(on: bool) {
    if DYNAMIC_TINT.get() == on {
        return;
    }
    DYNAMIC_TINT.set(on);
    rebuild_active();
    apply_palette();
    save_and_follow();
    refresh_all();
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn tint_keeps_brightness_and_borrows_hue() {
        let blue = ACCENT_COLORS[0];
        let t = tint_with(DARK.surface, blue, TINT_STRENGTH_DARK);
        assert_eq!(t.red.max(t.green).max(t.blue), 48);
        assert!(t.blue >= t.green && t.green >= t.red);
        // A grey accent lends nothing; black takes nothing.
        assert_eq!(tint_with(DARK.surface, lv::rgb(9, 9, 9), 0.3), DARK.surface);
        assert_eq!(tint_with(lv::BLACK, blue, 0.3), lv::BLACK);
    }
}
