//! The Gearboy settings (gearboysettings.c): Game Boy palette, shader (the
//! real panel's pixel grid), GBC colour correction, boot ROM at startup.
//! Opened from the Gearboy page's gear icon and from the in-game menu's
//! settings entry; changes take effect at once, including mid-game, except
//! boot ROMs which apply from the next game.

use crate::lv::{self, font, sys::*, Event, Obj, Ui, RADIUS_CIRCLE, SIZE_CONTENT};
use crate::shell::gui::GuiConfig;
use crate::shell::theme::{self, STYLE_CARD, STYLE_TEXT, STYLE_TEXT_DIM};
use crate::shell::{settingsrow, switcher};
use sonix_system::core::config;
use sonix_system::core::lang::tr;
use sonix_system::gearboy;

const PALETTE_NAMES: [&str; 5] = [
    "gearboy_palette_original",
    "gearboy_palette_sharp",
    "gearboy_palette_bw",
    "gearboy_palette_autumn",
    "gearboy_palette_soft",
];
const SHADER_NAMES: [&str; 4] = ["Pixel perfect", "GBC", "GBC Dot matrix", "GB Dot matrix"];

/// Not one of the gui_init pages: this one builds its own screen.
static SCREEN: Ui<Option<Obj>> = Ui::new(None);

// The two pill rows: 5 palettes and 4 shaders. Same shape as the MSEB radius
// and keyboard-type pills, but wrapped over several lines: five names do not
// fit across 480 pixels.
static PALETTE_PILLS: Ui<[Option<Obj>; 5]> = Ui::new([None; 5]);
static SHADER_PILLS: Ui<[Option<Obj>; 4]> = Ui::new([None; 4]);

/// The page's screen, once built.
pub fn screen() -> Option<Obj> {
    SCREEN.get()
}

fn setting(key: &str, default: i64) -> i64 {
    config::main().get_int("gearboy", key, default)
}

fn store(key: &str, value: i64) {
    let mut c = config::main();
    c.set_int("gearboy", key, value);
    c.save();
}

/// Repaints the pills: accent on the selected one, quiet on the rest.
fn refresh_pills() {
    let pal = setting("palette", 0);
    let sh = setting("shader", 0);
    for (i, p) in PALETTE_PILLS.get().into_iter().enumerate() {
        settingsrow::pill_active(p, i as i64 == pal);
    }
    for (i, p) in SHADER_PILLS.get().into_iter().enumerate() {
        settingsrow::pill_active(p, i as i64 == sh);
    }
}

fn palette_pick(_: Event, value: i32) {
    store("palette", value as i64);
    gearboy::refresh_video_settings();
    refresh_pills();
}

fn shader_pick(_: Event, value: i32) {
    store("shader", value as i64);
    gearboy::refresh_video_settings();
    refresh_pills();
}

fn make_pill(parent: Obj, text: &str, cb: fn(Event, i32), value: i32) -> Obj {
    let btn = Obj::button(parent);
    btn.size(SIZE_CONTENT, 60);
    btn.style_pad_hor(18, 0);
    btn.style_radius(RADIUS_CIRCLE, 0); // the Adwaita pill
    btn.style_shadow_width(0, 0);
    btn.style_border_width(0, 0);
    btn.on(LV_EVENT_CLICKED, move |e| cb(e, value));
    let label = Obj::label(btn);
    label.text(&tr(text));
    label.style_text_font(font::ui22(), 0);
    label.center();
    btn
}

/// A card with a title and a wrapping row of pills inside; returns the row.
fn make_pill_card(parent: Obj, title_tag: &str) -> Obj {
    let card = Obj::new_obj(parent);
    card.width(lv::pct(100));
    card.height(SIZE_CONTENT);
    card.add_style(&STYLE_CARD, 0);
    card.style_radius(12, 0);
    card.style_border_width(0, 0);
    card.style_shadow_width(0, 0);
    card.style_pad_all(16, 0);
    card.style_pad_row(12, 0);
    card.scrollable(false);
    card.flex_flow(LV_FLEX_FLOW_COLUMN);
    card.flex_align(LV_FLEX_ALIGN_START, LV_FLEX_ALIGN_START, LV_FLEX_ALIGN_START);

    let title = Obj::label(card);
    title.text(&tr(title_tag));
    title.add_style(&STYLE_TEXT, 0);
    title.style_text_font(font::ui24(), 0);

    let pills = Obj::new_obj(card);
    pills.width(lv::pct(100));
    pills.height(SIZE_CONTENT);
    pills.style_bg_opa(0, 0);
    pills.style_border_width(0, 0);
    pills.style_pad_all(0, 0);
    pills.style_pad_column(8, 0);
    pills.style_pad_row(8, 0);
    pills.scrollable(false);
    pills.flex_flow(LV_FLEX_FLOW_ROW_WRAP);
    pills.flex_align(LV_FLEX_ALIGN_START, LV_FLEX_ALIGN_CENTER, LV_FLEX_ALIGN_CENTER);
    pills
}

pub fn init(cfg: &GuiConfig) {
    let scr = Obj::screen();
    SCREEN.set(Some(scr));
    let container = settingsrow::page(scr, cfg, "gearboy_settings");

    // Palette: applies to original Game Boy games only, since GBC titles carry
    // their own colours.
    let pal_pills = make_pill_card(container, "gearboy_palette");
    let mut pal = [None; 5];
    for (i, name) in PALETTE_NAMES.iter().enumerate() {
        pal[i] = Some(make_pill(pal_pills, name, palette_pick, i as i32));
    }
    PALETTE_PILLS.set(pal);

    // Shaders: the real panels' grid, drawn inside the 3x upscale.
    let sh_pills = make_pill_card(container, "gearboy_shaders");
    let mut sh = [None; 4];
    for (i, name) in SHADER_NAMES.iter().enumerate() {
        sh[i] = Some(make_pill(sh_pills, name, shader_pick, i as i32));
    }
    SHADER_PILLS.set(sh);

    let (_, correction) = settingsrow::toggle(container, "gearboy_gbc_color_correction", |e| {
        store("gbc_correction", e.target().checked() as i64);
        gearboy::refresh_video_settings();
    });
    correction.set_state(LV_STATE_CHECKED, setting("gbc_correction", 1) != 0);

    // Boot ROMs: the logo scrolling down at start-up, as on the real machine.
    // The toggle carries its instructions underneath, because without the two
    // files it does nothing and the user has to be told where to put them.
    let (_, bootrom) = settingsrow::toggle(container, "gearboy_show_boot_rom", |e| {
        // No refresh: the boot ROMs are only consulted when a game starts.
        store("bootrom", e.target().checked() as i64);
    });
    bootrom.set_state(LV_STATE_CHECKED, setting("bootrom", 0) != 0);
    let note = Obj::label(container);
    note.long_mode(LV_LABEL_LONG_MODE_WRAP);
    note.width(lv::pct(100));
    note.add_style(&STYLE_TEXT_DIM, 0);
    note.style_text_font(font::ui18(), 0);
    note.text(&tr("gearboy_boot_rom_note"));

    refresh_pills();
    theme::register_refresh(refresh_pills);
    switcher::attach_back_gesture(Some(scr));
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn page_builds() {
        use crate::testutil::{with_lvgl, H, W};
        with_lvgl(|| {
            let cfg = GuiConfig { screen_width: W, screen_height: H, padding: 12, top_bar_height: 48, sd_root_path: "/tmp".into() };
            init(&cfg);
            let s = screen().unwrap();
            assert!(PALETTE_PILLS.get().iter().all(|p| p.is_some()));
            s.send_event(LV_EVENT_SCREEN_LOADED, std::ptr::null_mut());
        });
    }
}
