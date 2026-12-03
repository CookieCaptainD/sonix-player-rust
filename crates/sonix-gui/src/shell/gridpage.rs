//! The tiled page layout of the main menu and the Music section
//! (gridpage.c), so both look and behave alike.

use super::gui::{self, GuiConfig};
use super::icons::ICON_SD_CARD;
use super::settingsrow;
use super::switcher;
use super::theme::{self, STYLE_CARD, STYLE_CARD_PRESSED, STYLE_ICON, STYLE_SCREEN, STYLE_TEXT, STYLE_TEXT_DIM};
use crate::lv::{self, font, sys::*, Event, Image, Obj, Timer, Ui, UiRef, OPA_40, OPA_COVER, RADIUS_CIRCLE};
use crate::nowplaying::{coverflow, player};
use crate::screens::Screen;
use sonix_system::core::lang::{tr, trf};
use sonix_system::device::usb;

const GRID_GAP: i32 = 14;
const TILE_RADIUS: i32 = 12;
const SCROLL_HINT_MS: u32 = 1500;
const CARD_CHECK_MS: u32 = 1000;

/// A tile. Neither `target` nor `action`: a section that does not exist yet,
/// dimmed, saying so when tapped.
#[derive(Clone, Copy)]
pub struct Entry {
    pub label: &'static str,
    pub icon: &'static Image,
    pub target: Option<&'static Screen>,
    /// For a destination that needs preparing first (an index page loading).
    pub action: Option<fn()>,
}

fn swiping() -> bool {
    player::sheet_drag_active() || switcher::back_drag_active() || coverflow::drag_active()
}

/// Repaints one tile in place: picture and caption.
pub fn set_tile(grid: Option<Obj>, index: i32, icon: Option<&'static Image>, label: Option<&str>) {
    let Some(tile) = grid.and_then(|g| g.child(index)) else { return };
    if let (Some(i), Some(img)) = (icon, tile.child(0)) {
        img.src(i);
    }
    if let (Some(l), Some(lab)) = (label, tile.child(1)) {
        lab.text(&tr(l));
    }
}

fn add_tile(grid: Obj, e: &Entry, w: i32, h: i32) {
    let tile = Obj::button(grid);
    tile.size(w, h);
    tile.add_style(&STYLE_CARD, 0);
    tile.add_style(&STYLE_CARD_PRESSED, LV_STATE_PRESSED);
    tile.style_radius(TILE_RADIUS, 0);
    tile.style_shadow_width(0, 0);
    tile.style_pad_all(8, 0);
    // Presses bubble to the grid: the whole page must be draggable.
    tile.event_bubble(true);
    tile.flex_flow(LV_FLEX_FLOW_COLUMN);
    tile.flex_align(LV_FLEX_ALIGN_CENTER, LV_FLEX_ALIGN_CENTER, LV_FLEX_ALIGN_CENTER);
    tile.style_pad_gap(8, 0);
    tile.scrollable(false);
    // The artwork keeps its own colours.
    let icon = Obj::image(tile);
    icon.src(e.icon);
    // Wrapping, centred: a tile is read as a block under its picture.
    let label = Obj::label(tile);
    label.text(&tr(e.label));
    label.add_style(&STYLE_TEXT, 0);
    label.style_text_font(font::ui24_bold(), 0);
    label.width(lv::pct(100));
    label.style_text_align(LV_TEXT_ALIGN_CENTER, 0);
    if let Some(t) = e.target {
        switcher::on_click_switch(tile, t);
    } else if let Some(a) = e.action {
        tile.on(LV_EVENT_CLICKED, move |_| {
            if !swiping() {
                a()
            }
        });
    } else {
        let name = e.label;
        tile.on(LV_EVENT_CLICKED, move |_| {
            if !swiping() {
                // The message names the tile the way the tile does.
                gui::notify_popup(&trf("grid_not_yet_available", &[&tr(name)]));
            }
        });
        icon.style_opa(OPA_40, 0);
        label.add_style(&STYLE_TEXT_DIM, 0);
    }
}

fn grid_top(cfg: &GuiConfig, clear_corner_buttons: bool) -> i32 {
    if clear_corner_buttons {
        settingsrow::content_top(cfg)
    } else {
        cfg.top_bar_height
    }
}

/// Another set of tiles on a grid build() made, with its arguments.
pub fn set_entries(grid: Option<Obj>, cfg: &GuiConfig, entries: &[Entry], columns: i32, rows: i32, clear: bool) {
    let Some(grid) = grid else { return };
    grid.clean();
    let top = grid_top(cfg, clear);
    let uw = cfg.screen_width - 2 * cfg.padding;
    let uh = (cfg.screen_height - top) - 2 * cfg.padding;
    let tw = (uw - (columns - 1) * GRID_GAP) / columns;
    let th = (uh - (rows - 1) * GRID_GAP) / rows;
    for e in entries {
        add_tile(grid, e, tw, th);
    }
}

/// A `columns` x `rows` grid on `screen`; the player can be pulled in from
/// it, tiles included. Returns the grid, the object a page's own gestures go
/// on (nothing below it bubbles further).
pub fn build(screen: Obj, cfg: &GuiConfig, entries: &[Entry], columns: i32, rows: i32, clear: bool) -> Obj {
    screen.add_style(&STYLE_SCREEN, 0);
    let top = grid_top(cfg, clear);
    let grid = Obj::new_obj(screen);
    grid.size(lv::pct(100), cfg.screen_height - top);
    grid.align(LV_ALIGN_TOP_LEFT, 0, top);
    grid.style_bg_opa(0, 0);
    grid.style_border_width(0, 0);
    grid.style_radius(0, 0);
    grid.style_pad_all(cfg.padding, 0);
    grid.style_pad_gap(GRID_GAP, 0);
    grid.scrollable(false);
    grid.flex_flow(LV_FLEX_FLOW_ROW_WRAP);
    // START: fewer entries read as the full grid with empty places.
    grid.flex_align(LV_FLEX_ALIGN_START, LV_FLEX_ALIGN_CENTER, LV_FLEX_ALIGN_START);
    set_entries(Some(grid), cfg, entries, columns, rows, clear);
    player::sheet_attach_drag(grid, true);
    switcher::attach_back_gesture(Some(grid));
    grid
}

/// The search field over a section's tiles: it looks like the field it
/// opens (the search page, where the typing happens) and is the grid's first
/// child, so it scrolls and hides with the tiles. Again after set_entries.
pub fn search_field(grid: Obj, placeholder: &str, open: fn()) -> Obj {
    let f = Obj::button(grid);
    f.size(lv::pct(100), 62);
    f.add_style(&STYLE_CARD, 0);
    f.add_style(&STYLE_CARD_PRESSED, LV_STATE_PRESSED);
    f.style_radius(12, 0);
    f.style_border_width(0, 0);
    f.style_shadow_width(0, 0);
    f.style_pad_hor(14, 0);
    f.style_pad_column(10, 0);
    f.event_bubble(true);
    f.flex_flow(LV_FLEX_FLOW_ROW);
    f.flex_align(LV_FLEX_ALIGN_START, LV_FLEX_ALIGN_CENTER, LV_FLEX_ALIGN_CENTER);
    f.on(LV_EVENT_CLICKED, move |_| {
        if !swiping() {
            open()
        }
    });
    let icon = Obj::image(f);
    icon.src(&*super::icons::ICON_SEARCH);
    icon.add_style(&STYLE_ICON, 0);
    let label = Obj::label(f);
    label.text(&tr(placeholder));
    label.add_style(&STYLE_TEXT_DIM, 0);
    label.style_text_font(font::ui24(), 0);
    label.long_mode(LV_LABEL_LONG_MODE_DOTS);
    label.flex_grow(1);
    f.move_to_index(0);
    f
}

/// More entries than the grid shows: it scrolls, tiles keeping their size.
pub fn set_scrolling(grid: Option<Obj>) {
    let Some(g) = grid else { return };
    g.scrollable(true);
    g.scroll_dir(LV_DIR_VER);
    g.scrollbar_mode(LV_SCROLLBAR_MODE_ACTIVE);
    // No give past either end: the bottom edge belongs to the carousel.
    unsafe { lv_obj_set_scroll_elastic(g.raw(), false) };
}

static HINT_TIMER: Ui<Option<Timer>> = Ui::new(None);
static HINT_GRID: Ui<Option<Obj>> = Ui::new(None);

/// The scrollbar for a moment, so a page running past the screen says so.
pub fn hint_scroll(grid: Option<Obj>) {
    let Some(g) = grid else { return };
    if !unsafe { lv_obj_is_scrollable(g.raw()) } {
        return;
    }
    g.update_layout();
    if unsafe { lv_obj_get_scroll_top(g.raw()) } + g.scroll_bottom() <= 0 {
        return;
    }
    if let Some(t) = HINT_TIMER.replace(None) {
        t.delete();
        if let Some(old) = HINT_GRID.get().filter(|o| *o != g) {
            old.scrollbar_mode(LV_SCROLLBAR_MODE_ACTIVE);
        }
    }
    HINT_GRID.set(Some(g));
    g.scrollbar_mode(LV_SCROLLBAR_MODE_ON);
    let t = Timer::new(SCROLL_HINT_MS, |_| {
        HINT_TIMER.set(None); // a repeat count of one deletes it after this
        if let Some(g) = HINT_GRID.replace(None) {
            g.scrollbar_mode(LV_SCROLLBAR_MODE_ACTIVE);
        }
    });
    t.set_repeat_count(1);
    HINT_TIMER.set(Some(t));
}

/// What a panel was built with, and the check that waits for the card.
struct PanelState {
    panel: Obj,
    icon: &'static Image,
    text: &'static str,
    card_timer: Option<Timer>,
    card_back: Option<fn()>,
}

static PANELS: UiRef<Vec<PanelState>> = UiRef::new(Vec::new());

/// What a section shows instead of its tiles while its index is empty: a
/// picture, a line saying a scan is needed, a Scan button. Hidden at first.
pub fn empty_panel(screen: Obj, cfg: &GuiConfig, icon: &'static Image, text: &'static str, scan: fn(Event)) -> Obj {
    let top = settingsrow::content_top(cfg);
    let panel = Obj::new_obj(screen);
    panel.remove_style_all();
    panel.size(lv::pct(100), cfg.screen_height - top);
    panel.align(LV_ALIGN_TOP_LEFT, 0, top);
    panel.style_pad_hor(cfg.padding * 2, 0);
    panel.style_pad_bottom(cfg.padding * 2, 0);
    panel.style_pad_row(22, 0);
    panel.scrollable(false);
    panel.flex_flow(LV_FLEX_FLOW_COLUMN);
    panel.flex_align(LV_FLEX_ALIGN_CENTER, LV_FLEX_ALIGN_CENTER, LV_FLEX_ALIGN_CENTER);
    panel.hidden(true);
    let pic = Obj::image(panel);
    pic.src(icon);
    pic.add_style(&STYLE_ICON, 0);
    pic.style_image_recolor_opa(OPA_COVER, 0);
    let label = Obj::label(panel);
    label.text(&tr(text));
    label.long_mode(LV_LABEL_LONG_MODE_WRAP);
    label.width(lv::pct(100));
    label.style_text_align(LV_TEXT_ALIGN_CENTER, 0);
    label.add_style(&STYLE_TEXT_DIM, 0);
    label.style_text_font(font::ui24(), 0);
    let b = Obj::button(panel);
    b.size(240, 68);
    b.add_style(&STYLE_CARD_PRESSED, LV_STATE_PRESSED);
    b.style_bg_color(theme::theme().accent, 0);
    b.style_bg_opa(OPA_COVER, 0);
    b.style_radius(RADIUS_CIRCLE, 0);
    b.style_shadow_width(0, 0);
    b.on(LV_EVENT_CLICKED, scan);
    let bl = Obj::label(b);
    bl.text(&tr("scan"));
    bl.style_text_font(font::ui24(), 0);
    bl.style_text_color(lv::WHITE, 0);
    bl.center();
    PANELS.with(|v| v.push(PanelState { panel, icon, text, card_timer: None, card_back: None }));
    panel
}

fn panel_say(panel: Obj, icon: &'static Image, text: &str, button: bool) {
    if let Some(p) = panel.child(0) {
        p.src(icon);
    }
    if let Some(l) = panel.child(1) {
        l.text(&tr(text));
    }
    if let Some(b) = panel.child(2) {
        b.hidden(!button);
    }
}

/// Only while the panel is up on the page on show; when the card is back,
/// the page decides again.
fn card_check(t: Timer) {
    let panel = Obj::from_raw(t.user_data().cast());
    let Some(panel) = panel else { return };
    let back = PANELS.with(|v| v.iter().find(|p| p.panel == panel).map(|p| p.card_back));
    let on_show = !panel.is_hidden() && unsafe { lv_obj_get_screen(panel.raw()) } == lv::screen_active().raw();
    let Some(back) = back.filter(|_| on_show) else {
        t.pause();
        return;
    };
    if gui::card_available() {
        t.pause();
        if let Some(f) = back {
            f();
        }
    }
}

unsafe extern "C" fn card_check_cb(t: *mut lv_timer_t) {
    card_check(Timer(std::ptr::NonNull::new_unchecked(t)));
}

/// The panel saying there is no card (or it is at a computer), without a
/// Scan button; the card is looked for every second.
pub fn show_no_card(grid: Option<Obj>, panel: Option<Obj>, card_back: Option<fn()>) {
    if let Some(g) = grid {
        g.hidden(true);
    }
    let Some(panel) = panel else { return };
    panel_say(panel, &ICON_SD_CARD, if usb::storage_active() { "usb_storage_shared" } else { "sd_card_missing" }, false);
    panel.hidden(false);
    let timer = PANELS.with(|v| {
        let s = v.iter_mut().find(|p| p.panel == panel)?;
        s.card_back = card_back;
        Some(*s.card_timer.get_or_insert_with(|| Timer::raw(card_check_cb, CARD_CHECK_MS, panel.raw().cast())))
    });
    if let Some(t) = timer {
        t.resume();
    }
}

/// Either the tiles or the panel.
pub fn show_empty(grid: Option<Obj>, panel: Option<Obj>, empty: bool) {
    if let Some(g) = grid {
        g.hidden(empty);
    }
    let Some(panel) = panel else { return };
    let st = PANELS.with(|v| v.iter().find(|p| p.panel == panel).map(|p| (p.icon, p.text, p.card_timer)));
    if let Some((icon, text, timer)) = st {
        if let Some(t) = timer {
            t.pause();
        }
        panel_say(panel, icon, text, true);
    }
    if empty {
        // The accent may have changed since the panel was built.
        if let Some(b) = panel.child(2) {
            b.style_bg_color(theme::theme().accent, 0);
        }
    }
    panel.hidden(!empty);
}
