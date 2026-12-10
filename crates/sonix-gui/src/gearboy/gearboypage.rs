//! The game list (gearboypage.c): whatever is in Games/GB and Games/GBC on
//! the card, titled from the database (see sonix_system::gearboy::gbdb)
//! rather than from the filename.

use super::{gearboyplay, gearboysettings};
use crate::lv::{self, font, sys::*, Obj, Ui, UiRef, OPA_TRANSP, RADIUS_CIRCLE, SIZE_CONTENT};
use crate::nowplaying::cover::{self, CoverImage, Fit};
use crate::nowplaying::player;
use crate::screens;
use crate::shell::gui::{self, GuiConfig};
use crate::shell::icons::{ICON_FILES_GAME, ICON_MUSIC_SETTINGS};
use crate::shell::theme::{self, STYLE_ICON, STYLE_SCREEN, STYLE_TEXT_DIM};
use crate::shell::{settingsrow, switcher};
use sonix_system::core::lang::tr;
use sonix_system::gearboy::gbdb::{self, Rom};

const COVER_SIZE: i32 = 72;

#[derive(Clone, Copy)]
struct W {
    list_box: Obj,
    status: Obj,
    btn_gb: Obj,
    btn_gbc: Obj,
}

static WIDGETS: Ui<Option<W>> = Ui::new(None);

// Which of the two pills is selected. ROMs live in two folders (Games/GB and
// Games/GBC) for two different machines, so they are shown as two lists rather
// than one list needing a subtitle on every entry.
static SHOW_COLOR: Ui<bool> = Ui::new(false);

// The list the rows are showing. Rows carry the index, not the entry, so the
// list can be replaced without a surviving row pointing at the old one.
static ROMS: UiRef<Vec<Rom>> = UiRef::new(Vec::new());

// Bumped on every scan. The thread carries the generation it started with and
// compares it on return: if the page was closed and reopened meanwhile, its
// result is stale and gets dropped instead of overwriting the newer one.
static SCAN_GENERATION: Ui<u32> = Ui::new(0);
static SCANNING: Ui<bool> = Ui::new(false);

struct Row {
    img: Obj,
    placeholder: Obj,
    cover: Option<CoverImage>,
    cover_path: String,
}

static ROWS: UiRef<Vec<Row>> = UiRef::new(Vec::new());
static COVER_GENERATION: Ui<u32> = Ui::new(0);

/// The page's screen, once built.
pub fn screen() -> Option<Obj> {
    screens::GEARBOYPAGE.get()
}

/// The indices of the ROMs one of the two lists shows.
fn visible(roms: &[Rom], color: bool) -> Vec<usize> {
    roms.iter().enumerate().filter(|(_, r)| r.color == color).map(|(i, _)| i).collect()
}

fn open_rom(index: usize) {
    // The release of a back swipe lands on whichever row is under the finger:
    // without this, swiping back from here would launch a game.
    if switcher::back_drag_active() || player::sheet_drag_active() {
        return;
    }
    let Some((path, name)) = ROMS.with(|r| r.get(index).map(|r| (r.path.clone(), r.name.clone()))) else { return };
    gearboyplay::open(&path, &name);
}

fn refresh_view_buttons() {
    let Some(w) = WIDGETS.get() else { return };
    let color = SHOW_COLOR.get();
    settingsrow::pill_active(Some(w.btn_gb), !color);
    settingsrow::pill_active(Some(w.btn_gbc), color);
}

fn path_is_file(path: &str) -> bool {
    std::fs::metadata(path).map(|m| m.is_file()).unwrap_or(false)
}

// Finds cover art for a ROM: <rom dir>/Cover Art/<rom basename>.<ext>.
// Basename comes from the ROM file, not the database title.
fn find_rom_cover(rom_path: &str) -> Option<String> {
    let path = std::path::Path::new(rom_path);
    let dir = path.parent()?;
    let stem = path.file_stem()?.to_str()?;
    if stem.is_empty() {
        return None;
    }

    let exts = ["png", "jpg", "jpeg", "PNG", "JPG", "JPEG"];
    for ext in exts {
        let p = dir.join("Cover Art").join(format!("{stem}.{ext}"));
        if let Some(s) = p.to_str() {
            if path_is_file(s) {
                return Some(s.to_string());
            }
        }
    }

    // Case-insensitive fallback for the folder/file name.
    let mut cover_dir_name = None;
    for de in std::fs::read_dir(dir).ok()?.flatten() {
        let name = de.file_name();
        let Some(name) = name.to_str() else { continue };
        if name.eq_ignore_ascii_case("Cover Art") {
            cover_dir_name = Some(de.path());
            break;
        }
    }
    let cdir = cover_dir_name?;
    for de in std::fs::read_dir(&cdir).ok()?.flatten() {
        let name = de.file_name();
        let Some(name) = name.to_str() else { continue };
        if name.starts_with('.') {
            continue;
        }
        let p = std::path::Path::new(name);
        let Some(ext) = p.extension().and_then(|e| e.to_str()) else { continue };
        if !ext.eq_ignore_ascii_case("png") && !ext.eq_ignore_ascii_case("jpg") && !ext.eq_ignore_ascii_case("jpeg") {
            continue;
        }
        let Some(nstem) = p.file_stem().and_then(|s| s.to_str()) else { continue };
        if nstem.eq_ignore_ascii_case(stem) {
            let full = cdir.join(name);
            if let Some(s) = full.to_str() {
                if path_is_file(s) {
                    return Some(s.to_string());
                }
            }
        }
    }
    None
}

fn stop_covers() {
    COVER_GENERATION.set(COVER_GENERATION.get().wrapping_add(1));
}

fn free_rows(widgets_alive: bool) {
    ROWS.with(|rows| {
        for row in rows.iter_mut() {
            if row.cover.is_some() {
                if widgets_alive {
                    row.img.src_raw(std::ptr::null());
                }
                row.cover = None;
            }
        }
        rows.clear();
    });
}

fn cover_ready(generation: u32, row_index: usize, cover: Option<CoverImage>) {
    if generation != COVER_GENERATION.get() {
        return;
    }
    ROWS.with(|rows| {
        let Some(row) = rows.get_mut(row_index) else { return };
        if let Some(cover) = cover {
            // Stop using old pixels before dropping them.
            if row.cover.is_some() {
                row.img.src_raw(std::ptr::null());
            }
            row.img.src(cover.image());
            row.img.hidden(false);
            row.placeholder.hidden(true);
            row.cover = Some(cover);
        } else {
            row.img.hidden(true);
            row.placeholder.hidden(false);
        }
    });
}

fn start_cover_load() {
    let generation = COVER_GENERATION.get();
    let jobs: Vec<(usize, String)> = ROWS.with(|rows| {
        rows.iter()
            .enumerate()
            .filter_map(|(i, r)| (!r.cover_path.is_empty()).then(|| (i, r.cover_path.clone())))
            .collect()
    });
    if jobs.is_empty() {
        return;
    }

    let spawned = std::thread::Builder::new().name("gbcovers".into()).spawn(move || {
        sonix_system::core::thread::be_background(Some("gbcovers"));
        for (row_index, path) in jobs {
            let cover = cover::load_image_file(&path, COVER_SIZE, COVER_SIZE, Fit::Cover);
            let g = generation;
            if !gui::post(move || cover_ready(g, row_index, cover)) {
                // closure dropped -> cover dropped
            }
        }
    });
    if spawned.is_err() {
        // no covers; rows stay with placeholders
    }
}

fn make_row(list_box: Obj, rom: &Rom, rom_index: usize) -> Row {
    let btn = Obj::button(list_box);
    btn.width(lv::pct(100));
    btn.height(100);
    btn.style_radius(12, 0);
    btn.style_shadow_width(0, 0);
    btn.style_border_width(0, 0);
    btn.style_bg_color(theme::theme().surface, 0);
    btn.style_bg_color(theme::theme().surface_pressed, LV_STATE_PRESSED as u32);
    btn.style_pad_left(14, 0);
    btn.style_pad_right(18, 0);
    btn.style_pad_ver(10, 0);
    btn.style_pad_gap(14, 0);
    btn.flex_flow(LV_FLEX_FLOW_ROW);
    btn.flex_align(LV_FLEX_ALIGN_START, LV_FLEX_ALIGN_CENTER, LV_FLEX_ALIGN_CENTER);
    btn.on(LV_EVENT_CLICKED, move |_| open_rom(rom_index));

    let thumb = Obj::new_obj(btn);
    thumb.size(COVER_SIZE, COVER_SIZE);
    thumb.style_radius(8, 0);
    thumb.style_bg_color(theme::theme().surface_pressed, 0);
    thumb.style_border_width(0, 0);
    thumb.style_pad_all(0, 0);
    thumb.scrollable(false);
    thumb.remove_flag(LV_OBJ_FLAG_CLICKABLE);

    let img = Obj::image(thumb);
    img.center();
    img.hidden(true);

    let placeholder = Obj::image(thumb);
    placeholder.src(&*ICON_FILES_GAME);
    placeholder.add_style(&STYLE_ICON, 0);
    placeholder.center();

    let label = Obj::label(btn);
    label.text(&tr(&rom.name));
    label.long_mode(LV_LABEL_LONG_MODE_DOTS);
    label.flex_grow(1);
    label.style_text_font(font::ui24(), 0);
    label.style_text_color(theme::theme().text_primary, 0);

    Row {
        img,
        placeholder,
        cover: None,
        cover_path: find_rom_cover(&rom.path).unwrap_or_default(),
    }
}

fn rebuild_rows() {
    let Some(w) = WIDGETS.get() else { return };
    stop_covers();
    w.list_box.clean();
    free_rows(false);

    let color = SHOW_COLOR.get();
    let visible_indices: Vec<usize> = ROMS.with(|r| visible(r, color));

    if !visible_indices.is_empty() {
        let new_rows: Vec<Row> = ROMS.with(|roms| {
            visible_indices
                .iter()
                .map(|&i| make_row(w.list_box, &roms[i], i))
                .collect()
        });
        ROWS.with(|rows| *rows = new_rows);
        w.status.hidden(true);
        start_cover_load();
        return;
    }

    w.status.text(&tr(if color { "gearboy_empty_note" } else { "gearboy_empty_gb_note" }));
    w.status.hidden(false);
}

fn pick_view(color: bool) {
    if switcher::back_drag_active() || player::sheet_drag_active() {
        return;
    }
    SHOW_COLOR.set(color);
    refresh_view_buttons();
    rebuild_rows();
    if let Some(w) = WIDGETS.get() {
        w.list_box.scroll_to_y(0, false);
    }
}

fn make_view_choice(parent: Obj, text: &str, color: bool) -> Obj {
    let btn = Obj::button(parent);
    btn.size(SIZE_CONTENT, 56);
    btn.style_pad_hor(26, 0);
    btn.style_radius(RADIUS_CIRCLE, 0); // Adwaita pill button
    btn.style_shadow_width(0, 0);
    btn.style_border_width(0, 0);
    btn.on(LV_EVENT_CLICKED, move |_| pick_view(color));

    // "GB" and "GBC" arrive as tags ("gearboy_gb"/"gearboy_gbc") and go
    // through tr(): each language maps them to the right capitalization, so
    // the pills never show up lowercase.
    let label = Obj::label(btn);
    label.text(&tr(text));
    label.style_text_font(font::ui24(), 0);
    label.center();
    btn
}

// ---------------------------------------------------------------------------
// the scan
// ---------------------------------------------------------------------------
//
// On its own thread because the first pass reads every ROM end to end to
// compute its CRC32: eight megabytes of cartridge takes well over a second on
// this card, and doing it on the UI thread freezes the page. Later passes are
// answered from the cache and read nothing, but they take the same path.

fn scan_done(generation: u32, list: Vec<Rom>) {
    if generation != SCAN_GENERATION.get() {
        // Stale: the page was closed and reopened while the thread worked.
        return;
    }
    ROMS.with(|r| *r = list);
    SCANNING.set(false);
    rebuild_rows();
}

fn start_scan() {
    if SCANNING.get() {
        return;
    }
    let Some(w) = WIDGETS.get() else { return };
    SCANNING.set(true);
    let generation = SCAN_GENERATION.get().wrapping_add(1);
    SCAN_GENERATION.set(generation);

    w.status.text(&tr("gearboy_looking_for_games"));
    w.status.hidden(false);

    let spawned = std::thread::Builder::new().name("gbscan".into()).spawn(move || {
        let list = gbdb::scan(None).unwrap_or_default();
        gui::post(move || scan_done(generation, list));
    });
    if spawned.is_err() {
        SCANNING.set(false);
        w.status.text(&tr("gearboy_search_failed"));
    }
}

fn screen_loaded() {
    refresh_view_buttons();
    if let Some(w) = WIDGETS.get() {
        w.list_box.scroll_to_y(0, false);
    }
    // Rescan on every entry: the card may have been removed, reinserted or
    // filled elsewhere. With a warm cache it costs one directory read.
    start_scan();
}

pub fn init(cfg: &GuiConfig) {
    let scr = screens::GEARBOYPAGE.obj();
    scr.add_style(&STYLE_SCREEN, 0);
    let page_title = settingsrow::title(scr, cfg, "gearboy");
    settingsrow::title_corner_slots(Some(page_title), cfg, 1);

    // The top-right gear, like the one on the Music page: opens Gearboy settings.
    let button = Obj::button(scr);
    button.size(56, 56);
    button.style_bg_opa(OPA_TRANSP, 0);
    button.style_border_width(0, 0);
    button.style_shadow_width(0, 0);
    button.style_pad_all(0, 0);
    button.align(LV_ALIGN_TOP_RIGHT, -cfg.padding, cfg.padding + cfg.top_bar_height);
    button.on(LV_EVENT_CLICKED, |_| {
        if let Some(s) = gearboysettings::screen() {
            switcher::switch_screen(s);
        }
    });
    let icon = Obj::image(button);
    icon.src(&*ICON_MUSIC_SETTINGS);
    icon.add_style(&STYLE_ICON, 0);
    icon.center();

    let content_top = settingsrow::content_top(cfg);

    // The pills stay put while only the list below them scrolls. Same
    // construction as the Audiobooks page: a fixed column holding the chooser
    // row and, under it, the list.
    let container = Obj::new_obj(scr);
    container.size(lv::pct(100), cfg.screen_height - content_top);
    container.align(LV_ALIGN_TOP_LEFT, 0, content_top);
    container.style_bg_opa(0, 0);
    container.style_border_width(0, 0);
    container.style_radius(0, 0);
    container.style_pad_hor(cfg.padding, 0);
    container.style_pad_ver(0, 0);
    container.style_pad_gap(12, 0);
    container.scrollable(false);
    container.flex_flow(LV_FLEX_FLOW_COLUMN);
    container.flex_align(LV_FLEX_ALIGN_START, LV_FLEX_ALIGN_START, LV_FLEX_ALIGN_START);
    switcher::attach_back_gesture(Some(container));

    let chooser = Obj::new_obj(container);
    chooser.size(lv::pct(100), SIZE_CONTENT);
    chooser.style_bg_opa(0, 0);
    chooser.style_border_width(0, 0);
    chooser.style_pad_all(0, 0);
    chooser.style_pad_gap(10, 0);
    chooser.scrollable(false);
    chooser.flex_flow(LV_FLEX_FLOW_ROW);

    let btn_gb = make_view_choice(chooser, "gearboy_gb", false);
    let btn_gbc = make_view_choice(chooser, "gearboy_gbc", true);

    let list_box = Obj::new_obj(container);
    list_box.width(lv::pct(100));
    list_box.flex_grow(1);
    list_box.style_bg_opa(0, 0);
    list_box.style_border_width(0, 0);
    list_box.style_radius(0, 0);
    list_box.style_pad_all(0, 0);
    list_box.style_pad_bottom(cfg.padding, 0);
    list_box.style_pad_gap(10, 0);
    list_box.flex_flow(LV_FLEX_FLOW_COLUMN);
    list_box.flex_align(LV_FLEX_ALIGN_START, LV_FLEX_ALIGN_CENTER, LV_FLEX_ALIGN_CENTER);
    list_box.scroll_dir(LV_DIR_VER);
    switcher::attach_back_gesture(Some(list_box));

    let status = Obj::label(scr);
    status.text("");
    status.long_mode(LV_LABEL_LONG_MODE_WRAP);
    status.width(lv::pct(80));
    status.style_text_align(LV_TEXT_ALIGN_CENTER, 0);
    status.style_text_font(font::ui20(), 0);
    status.add_style(&STYLE_TEXT_DIM, 0);
    status.center();

    WIDGETS.set(Some(W { list_box, status, btn_gb, btn_gbc }));

    refresh_view_buttons();
    theme::register_refresh(refresh_view_buttons);

    scr.on(LV_EVENT_SCREEN_LOADED, |_| screen_loaded());
    switcher::attach_back_gesture(Some(scr));
}

#[cfg(test)]
mod tests {
    use super::*;

    fn rom(name: &str, color: bool) -> Rom {
        Rom { name: name.into(), color, ..Default::default() }
    }

    #[test]
    fn lists_split_by_machine() {
        let roms = [rom("a", false), rom("b", true), rom("c", false)];
        assert_eq!(visible(&roms, false), vec![0, 2]);
        assert_eq!(visible(&roms, true), vec![1]);
    }

    #[test]
    fn page_builds_and_loads() {
        use crate::testutil::{with_lvgl, H, W as SW};
        with_lvgl(|| {
            let cfg = GuiConfig { screen_width: SW, screen_height: H, padding: 12, top_bar_height: 48, sd_root_path: "/tmp".into() };
            screens::create_all();
            gearboysettings::init(&cfg);
            init(&cfg);
            let s = screen().unwrap();
            s.send_event(LV_EVENT_SCREEN_LOADED, std::ptr::null_mut());
            // The scan's own result arrives through gui::post; one delivered by
            // hand under the current generation applies.
            scan_done(SCAN_GENERATION.get(), vec![rom("Tetris", false)]);
            assert_eq!(WIDGETS.get().unwrap().list_box.child_count(), 1);
            pick_view(true);
            assert_eq!(WIDGETS.get().unwrap().list_box.child_count(), 0);
        });
    }
}
