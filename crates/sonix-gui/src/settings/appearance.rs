//! The Appearance page (appearance.c): theme (dark, the default, or light) as
//! two Adwaita-style segmented buttons rather than a row that silently flips,
//! plus the accent colour, the clock position, the text size and the status
//! bar's switches.

use super::{accentpage, bootlogopage};
use crate::fonts;
use crate::lv::{self, font, sys::*, Event, Obj, Ui, OPA_COVER, RADIUS_CIRCLE, SIZE_CONTENT};
use crate::nowplaying::player;
use crate::screens;
use crate::shell::gui::GuiConfig;
use crate::shell::icons;
use crate::shell::theme::{self, ACCENT_COUNT, STYLE_CARD, STYLE_ICON, STYLE_TEXT, STYLE_TEXT_DIM};
use crate::shell::{corners, settingsrow, switcher, topbar};
use sonix_system::core::config;
use sonix_system::core::lang::tr;

static BTN_DARK: Ui<Option<Obj>> = Ui::new(None);
static BTN_LIGHT: Ui<Option<Obj>> = Ui::new(None);
/// Left / centre / right / hidden, by the topbar's numbers.
static BTN_CLOCK: Ui<[Option<Obj>; 4]> = Ui::new([None; 4]);
/// The coloured circles.
static BTN_ACCENT: Ui<[Option<Obj>; ACCENT_COUNT]> = Ui::new([None; ACCENT_COUNT]);
/// The seventh swatch (opens picker) and its icon / value label.
static BTN_ACCENT_CUSTOM: Ui<Option<Obj>> = Ui::new(None);
static BTN_ACCENT_CUSTOM_ICON: Ui<Option<Obj>> = Ui::new(None);
static CUSTOM_VALUE: Ui<Option<Obj>> = Ui::new(None);
/// Normal / large, by the fonts' numbers.
static TEXT_SIZE_PILL: Ui<[Option<Obj>; 2]> = Ui::new([None; 2]);

fn cfg_set_int(section: &str, key: &str, v: i64) {
    let mut c = config::main();
    c.set_int(section, key, v);
    c.save();
}

/// The page's screen, once built.
pub fn screen() -> Option<Obj> {
    screens::APPEARANCE.get()
}

fn refresh_text_size_pills() {
    let active = if fonts::large_text() { fonts::TEXT_LARGE } else { fonts::TEXT_NORMAL };
    for (i, p) in TEXT_SIZE_PILL.get().into_iter().enumerate() {
        settingsrow::pill_active(p, i as i64 == active);
    }
}

/// Applied at once, on every page: see fonts::set_large_text.
fn text_size_cb(_: Event, size: i32) {
    if switcher::back_drag_active() {
        return;
    }
    if !fonts::set_large_text(size as i64 == fonts::TEXT_LARGE) {
        return;
    }
    cfg_set_int("ui", "text_size", size as i64);
    refresh_text_size_pills();
}

/// Paints the pair: the active choice is the filled accent button, the other a
/// quiet neutral, like libadwaita's suggested-action beside a regular button.
fn refresh_buttons() {
    let (Some(d), Some(l)) = (BTN_DARK.get(), BTN_LIGHT.get()) else { return };
    let dark = theme::is_dark();
    let (on, off) = if dark { (d, l) } else { (l, d) };
    let t = theme::theme();
    on.style_bg_color(t.accent, 0);
    if let Some(c) = on.child(0) {
        c.style_text_color(theme::on_accent(), 0);
    }
    off.style_bg_color(t.surface_pressed, 0);
    if let Some(c) = off.child(0) {
        c.style_text_color(t.text_primary, 0);
    }
}

/// The active circle wears a ring in the text colour; the rest sit flat.
/// While a custom colour is live, the seventh circle is ringed instead.
fn refresh_accent_buttons() {
    let custom = theme::is_custom();
    let active = theme::get_accent();
    for (i, b) in BTN_ACCENT.get().into_iter().enumerate() {
        let Some(b) = b else { continue };
        b.style_bg_color(theme::accent_preset(i as i32), 0);
        if !custom && i as i32 == active {
            b.style_border_width(3, 0);
            b.style_border_color(theme::theme().text_primary, 0);
            b.style_border_opa(OPA_COVER, 0);
        } else {
            b.style_border_width(0, 0);
        }
    }
    if let Some(b) = BTN_ACCENT_CUSTOM.get() {
        b.style_bg_color(if custom { theme::custom_color() } else { theme::theme().surface_pressed }, 0);
        if custom {
            b.style_border_width(3, 0);
            b.style_border_color(theme::theme().text_primary, 0);
            b.style_border_opa(OPA_COVER, 0);
        } else {
            b.style_border_width(0, 0);
        }
    }
    if let Some(icon) = BTN_ACCENT_CUSTOM_ICON.get() {
        icon.style_image_recolor(if custom { theme::on_accent() } else { theme::theme().text_primary }, 0);
        icon.style_image_recolor_opa(OPA_COVER, 0);
    }
}

fn refresh_custom_value() {
    let Some(l) = CUSTOM_VALUE.get() else { return };
    if theme::is_custom() {
        let c = theme::custom_color();
        l.text(&format!("#{:02x}{:02x}{:02x}", c.red, c.green, c.blue));
    } else {
        l.text(&tr("appearance_choose"));
    }
}

/// The clock-position pills the same way: accent on the active one.
fn refresh_clock_buttons() {
    let active = config::main().get_int("screen", "clock_pos", topbar::CLOCK_CENTER);
    let t = theme::theme();
    for (i, b) in BTN_CLOCK.get().into_iter().enumerate() {
        let Some(b) = b else { continue };
        let on = i as i64 == active;
        b.style_bg_color(if on { t.accent } else { t.surface_pressed }, 0);
        if let Some(c) = b.child(0) {
            c.style_text_color(if on { theme::on_accent() } else { t.text_primary }, 0);
        }
    }
}

/// An Adwaita pill button with a translated label.
fn pill_button(parent: Obj, text: &str, pad: i32) -> Obj {
    let b = Obj::button(parent);
    b.size(SIZE_CONTENT, 64);
    b.style_pad_hor(pad, 0);
    b.style_radius(RADIUS_CIRCLE, 0);
    b.style_shadow_width(0, 0);
    b.style_border_width(0, 0);
    let l = Obj::label(b);
    l.text(&tr(text));
    l.style_text_font(font::ui24(), 0);
    l.center();
    b
}

/// A card: the option's name on top, its choices in a row under it.
fn choice_card(parent: Obj, title: &str, bubble: bool) -> Obj {
    let card = Obj::new_obj(parent);
    card.width(lv::pct(100));
    card.height(SIZE_CONTENT);
    card.add_style(&STYLE_CARD, 0);
    card.style_radius(12, 0);
    card.style_border_width(0, 0);
    card.style_shadow_width(0, 0);
    card.style_pad_all(20, 0);
    card.style_pad_gap(18, 0);
    card.scrollable(false);
    if bubble {
        card.event_bubble(true);
    }
    card.flex_flow(LV_FLEX_FLOW_COLUMN);
    card.flex_align(LV_FLEX_ALIGN_START, LV_FLEX_ALIGN_START, LV_FLEX_ALIGN_START);
    let name = Obj::label(card);
    name.text(&tr(title));
    name.add_style(&STYLE_TEXT, 0);
    name.style_text_font(font::ui24(), 0);
    card
}

fn choice_row(card: Obj, gap: i32, flow: lv_flex_flow_t, main: lv_flex_align_t, track: lv_flex_align_t) -> Obj {
    let row = Obj::new_obj(card);
    row.size(lv::pct(100), SIZE_CONTENT);
    row.style_bg_opa(0, 0);
    row.style_border_width(0, 0);
    row.style_pad_all(0, 0);
    row.style_pad_gap(gap, 0);
    row.scrollable(false);
    row.flex_flow(flow);
    row.flex_align(main, LV_FLEX_ALIGN_CENTER, track);
    row
}

fn note(parent: Obj, tag: &str) {
    let n = Obj::label(parent);
    n.long_mode(LV_LABEL_LONG_MODE_WRAP);
    n.width(lv::pct(100));
    n.add_style(&STYLE_TEXT_DIM, 0);
    n.style_text_font(font::ui22(), 0);
    n.text(&tr(tag));
}

pub fn init(cfg: &GuiConfig) {
    let screen = screens::APPEARANCE.get().unwrap_or_else(|| {
        let s = Obj::screen();
        screens::APPEARANCE.set(Some(s));
        s
    });
    let container = settingsrow::page(screen, cfg, "appearance");

    // One tall card: the option's name on top, the two choices under it.
    let card = choice_card(container, "appearance_theme", false);
    let row = choice_row(card, 14, LV_FLEX_FLOW_ROW, LV_FLEX_ALIGN_START, LV_FLEX_ALIGN_CENTER);
    for dark in [true, false] {
        let b = pill_button(row, if dark { "appearance_dark" } else { "appearance_light" }, 34);
        b.on(LV_EVENT_CLICKED, move |_| {
            theme::set_dark(dark);
            refresh_buttons();
        });
        if dark { BTN_DARK.set(Some(b)) } else { BTN_LIGHT.set(Some(b)) }
    }

    // A second card: where the clock sits in the status bar. Wrapped, not a
    // single line: four pills of translated words do not fit across 480
    // pixels in every language, and one that does not fit is drawn off the
    // card rather than shrunk.
    let clock_card = choice_card(container, "appearance_clock_position", true);
    let clock_row = choice_row(clock_card, 10, LV_FLEX_FLOW_ROW_WRAP, LV_FLEX_ALIGN_START, LV_FLEX_ALIGN_START);
    let mut clocks = [None; 4];
    for (pos, text) in [
        (topbar::CLOCK_LEFT, "left"),
        (topbar::CLOCK_CENTER, "centre"),
        (topbar::CLOCK_RIGHT, "right"),
        (topbar::CLOCK_HIDDEN, "hide"),
    ] {
        let b = pill_button(clock_row, text, 14);
        b.on(LV_EVENT_CLICKED, move |_| {
            cfg_set_int("screen", "clock_pos", pos);
            topbar::set_clock_position(pos);
            refresh_clock_buttons();
        });
        clocks[pos as usize] = Some(b);
    }
    BTN_CLOCK.set(clocks);

    // A third card: the accent colour, as a row of coloured circles.
    let accent_card = choice_card(container, "appearance_accent_colour", true);
    let accent_row =
        choice_row(accent_card, 10, LV_FLEX_FLOW_ROW, LV_FLEX_ALIGN_SPACE_BETWEEN, LV_FLEX_ALIGN_CENTER);
    let mut accents = [None; ACCENT_COUNT];
    for (i, slot) in accents.iter_mut().enumerate() {
        let b = Obj::button(accent_row);
        b.size(48, 48);
        b.style_radius(RADIUS_CIRCLE, 0);
        b.style_shadow_width(0, 0);
        b.style_bg_color(theme::accent_preset(i as i32), 0);
        b.style_bg_opa(OPA_COVER, 0);
        b.on(LV_EVENT_CLICKED, move |_| {
            theme::set_accent(i as i32);
            refresh_accent_buttons();
        });
        *slot = Some(b);
    }
    BTN_ACCENT.set(accents);

    // Seventh swatch: opens the custom picker.
    let custom = Obj::button(accent_row);
    custom.size(48, 48);
    custom.style_radius(RADIUS_CIRCLE, 0);
    custom.style_shadow_width(0, 0);
    custom.style_bg_opa(OPA_COVER, 0);
    custom.style_border_width(0, 0);
    custom.on(LV_EVENT_CLICKED, |_| {
        if let Some(s) = accentpage::screen() { switcher::switch_screen(s); }
    });
    let icon = Obj::image(custom);
    icon.src(&*icons::ICON_PLUS);
    icon.add_style(&STYLE_ICON, 0);
    icon.center();
    BTN_ACCENT_CUSTOM.set(Some(custom));
    BTN_ACCENT_CUSTOM_ICON.set(Some(icon));

    let (_, v) = settingsrow::add(container, "appearance_custom_accent", true, |_| {
        if let Some(s) = accentpage::screen() { switcher::switch_screen(s); }
    });
    CUSTOM_VALUE.set(v);

    // Straight under the accent, because it is what the tint is made from: the
    // same hue carried across the backgrounds, the cards and the status bar.
    // set_dynamic_tint repaints the interface itself, including this page.
    let (_, tint) = settingsrow::toggle(container, "appearance_dynamic_tint", |e| {
        theme::set_dynamic_tint(e.target().checked());
    });
    tint.set_state(LV_STATE_CHECKED, theme::dynamic_tint());
    note(container, "appearance_dynamic_tint_note");

    // The picture shown while the player boots, which follows the theme and
    // the accent unless one of the user's own is chosen.
    bootlogopage::init(cfg);
    settingsrow::add(container, "bootlogo", false, |_| {
        if let Some(s) = bootlogopage::screen() {
            switcher::switch_screen(s);
        }
    });

    // How big the small text on every page is: the secondary lines, notes,
    // clocks and counters. See fonts.rs for which sizes grow and by how much.
    let (_, pills) = settingsrow::pills(container, "appearance_text_size");
    let normal = settingsrow::pill(pills, "appearance_text_normal", fonts::TEXT_NORMAL as i32, text_size_cb);
    let large = settingsrow::pill(pills, "appearance_text_large", fonts::TEXT_LARGE as i32, text_size_cb);
    TEXT_SIZE_PILL.set([Some(normal), Some(large)]);

    // A plain switch: whether the status bar prints the charge as a number as
    // well as drawing it. On by default.
    let (_, battery) = settingsrow::toggle(container, "appearance_battery_percentage", |e| {
        let shown = e.target().checked();
        topbar::set_battery_percent(shown);
        cfg_set_int("screen", "battery_percent", shown as i64);
    });
    battery.set_state(LV_STATE_CHECKED, config::main().get_int("screen", "battery_percent", 1) != 0);

    // The bar up in the player too, where it otherwise steps aside for the
    // artwork.
    let (_, bar) = settingsrow::toggle(container, "appearance_statusbar_always", |e| {
        let on = e.target().checked();
        player::set_statusbar_always(on);
        cfg_set_int("screen", "statusbar_always", on as i64);
    });
    bar.set_state(LV_STATE_CHECKED, player::statusbar_always());
    note(container, "appearance_statusbar_always_note");

    // Rounds off the four corners of the screen, over every page and overlay.
    let (_, corners_sw) = settingsrow::toggle(container, "appearance_rounded_corners", |e| {
        corners::set_enabled(e.target().checked());
    });
    corners_sw.set_state(LV_STATE_CHECKED, corners::enabled());

    refresh_buttons();
    refresh_clock_buttons();
    refresh_accent_buttons();
    refresh_custom_value();
    refresh_text_size_pills();
    theme::register_refresh(refresh_buttons);
    theme::register_refresh(refresh_text_size_pills);
    theme::register_refresh(refresh_clock_buttons);
    theme::register_refresh(refresh_accent_buttons);
    theme::register_refresh(refresh_custom_value);
}
