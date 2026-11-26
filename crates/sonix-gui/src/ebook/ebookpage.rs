//! The shelf: every .epub in the Ebook folder at the root of the card, drawn as
//! its cover.
//!
//! A cover is inside the book, so opening thirty books while the page is built
//! would be a second or two of black screen. The tiles go up at once with the
//! file's name on them and ebookcovers fills the pictures in behind -- the
//! arrangement the album lists use, for the same reason.

use super::{ebookcovers, ebookmarkspage, ebooksettings};
use crate::lv::{font, pct, sys::*, Obj, Ui, UiRef, OPA_50, OPA_COVER, OPA_TRANSP, SIZE_CONTENT};
use crate::nowplaying::cover::CoverImage;
use crate::nowplaying::player;
use crate::shell::gui::GuiConfig;
use crate::shell::icons::{Icon, ICON_BOOKMARK, ICON_EBOOK_COVER, ICON_MUSIC_SETTINGS};
use crate::shell::theme::{self, STYLE_CARD, STYLE_ICON, STYLE_SCREEN, STYLE_TEXT, STYLE_TEXT_DIM};
use crate::shell::{settingsrow, switcher};
use sonix_system::core::lang::tr;

const SHELF_MAX: usize = 300;
const TILE_COLUMNS: i32 = 2;
const TILE_GAP: i32 = 14;
/// Covers are drawn 2:3, the shape of a paperback.
const COVER_RATIO: (i32, i32) = (3, 2);
/// One screen of margin, so the next screenful is decoded before it is
/// scrolled to and the reader never watches a cover appear.
const COVER_LOOKAHEAD: i32 = 720;

/// One book on the shelf. Only the file name: the folder is the same for all.
#[derive(Default)]
struct Entry {
    file: String,
    name: String, // the file name, until the book says what it is called
    tile: Option<Obj>,
    glyph: Option<Obj>, // the placeholder, recoloured at every theme switch
    image: Option<Obj>,
    label: Option<Obj>,
    /// Boxed: LVGL keeps a pointer to the descriptor inside it.
    cover: Option<Box<CoverImage>>,
}

#[derive(Default)]
struct Shelf {
    dir: String,
    entries: Vec<Entry>,
    token: u32,
}

static SCREEN: Ui<Option<Obj>> = Ui::new(None);
static GRID: Ui<Option<Obj>> = Ui::new(None);
static CONTAINER: Ui<Option<Obj>> = Ui::new(None); // what "on screen" is measured against
static EMPTY_NOTE: Ui<Option<Obj>> = Ui::new(None);
static SD_ROOT: UiRef<String> = UiRef::new(String::new());
static COVER_SIZE: Ui<(i32, i32)> = Ui::new((0, 0));
static SCREEN_W: Ui<(i32, i32)> = Ui::new((0, 0)); // screen width, padding
static SHELF: UiRef<Option<Shelf>> = UiRef::new(None);

pub fn screen() -> Option<Obj> {
    SCREEN.get()
}

/// The .epub files in `dir` as (file, name without the extension), sorted by
/// name regardless of case, at most `max`. Shared with the bookmarks page.
pub(crate) fn epub_files(dir: &str, max: usize, mut keep: impl FnMut(&str) -> bool) -> Vec<(String, String)> {
    let Ok(rd) = std::fs::read_dir(dir) else { return Vec::new() };
    let mut out = Vec::new();
    for de in rd.flatten() {
        if out.len() >= max {
            break;
        }
        let Ok(file) = de.file_name().into_string() else { continue };
        if let Some(name) = epub_name(&file) {
            if keep(&file) {
                out.push((file.clone(), name.to_string()));
            }
        }
    }
    out.sort_by(|a, b| a.1.to_ascii_lowercase().cmp(&b.1.to_ascii_lowercase()));
    out
}

/// The name without ".epub", for a file that is one.
fn epub_name(file: &str) -> Option<&str> {
    let len = file.len();
    if len < 6 || len >= 256 || !file.is_char_boundary(len - 5) {
        return None;
    }
    file[len - 5..].eq_ignore_ascii_case(".epub").then(|| &file[..len - 5])
}

fn dragging() -> bool {
    player::sheet_drag_active() || switcher::back_drag_active()
}

// TEMPORARY until ebookreader lands: ebookreader::open(path).
fn reader_open(path: &str) {
    eprintln!("ebook: reader not ported yet ({path})");
}

fn open_book(index: usize) {
    if dragging() {
        return;
    }
    let path = SHELF.with(|s| {
        s.as_ref().and_then(|s| s.entries.get(index).map(|e| format!("{}/{}", s.dir, e.file)))
    });
    if let Some(path) = path {
        reader_open(&path);
    }
}

/// From ebookcovers, on the UI thread.
fn cover_ready(index: usize, title: &str, cover: Option<CoverImage>) {
    let Some((label, image)) =
        SHELF.with(|s| s.as_ref().and_then(|s| s.entries.get(index)).map(|e| (e.label, e.image)))
    else {
        return;
    };
    if !title.is_empty() {
        SHELF.with(|s| {
            if let Some(e) = s.as_mut().and_then(|s| s.entries.get_mut(index)) {
                e.name = title.to_string();
            }
        });
        if let Some(l) = label {
            l.text(title);
        }
    }
    let (Some(cover), Some(image)) = (cover, image) else { return };
    let boxed = Box::new(cover);
    let ptr: *const CoverImage = &*boxed;
    // Kept: dropped with the shelf, after its objects.
    SHELF.with(|s| {
        if let Some(e) = s.as_mut().and_then(|s| s.entries.get_mut(index)) {
            e.cover = Some(boxed);
        }
    });
    // SAFETY: the box is owned by the shelf and outlives the image object.
    image.src(unsafe { (*ptr).image() });
    image.hidden(false);
}

fn want_visible_covers() {
    let Some(container) = CONTAINER.get() else { return };
    let Some((token, tiles)) =
        SHELF.with(|s| s.as_ref().map(|s| (s.token, s.entries.iter().map(|e| e.tile).collect::<Vec<_>>())))
    else {
        return;
    };
    ebookcovers::want_visible(token, container, &tiles, COVER_LOOKAHEAD);
}

fn worker_begin() {
    let Some((dir, files)) =
        SHELF.with(|s| s.as_ref().map(|s| (s.dir.clone(), s.entries.iter().map(|e| e.file.clone()).collect::<Vec<_>>())))
    else {
        return;
    };
    if files.is_empty() {
        return;
    }
    let (w, h) = COVER_SIZE.get();
    let token = ebookcovers::start(&dir, &files, w, h, cover_ready);
    SHELF.with(|s| {
        if let Some(s) = s.as_mut() {
            s.token = token;
        }
    });
    want_visible_covers();
}

/// A glyph recolour is a snapshot of the theme; this matters only for a theme
/// changed from the control centre while the shelf is up.
fn shelf_theme_refresh() {
    let glyphs: Vec<Obj> = SHELF.with(|s| s.iter().flat_map(|s| s.entries.iter().filter_map(|e| e.glyph)).collect());
    let c = theme::theme().text_secondary;
    for g in glyphs {
        g.style_image_recolor(c, 0);
    }
}

fn shelf_free() {
    // Told, not waited for: joining would hold the page being left on screen.
    if let Some(token) = SHELF.with(|s| s.as_ref().map(|s| s.token)) {
        ebookcovers::stop(token);
    }
    if let Some(grid) = GRID.get() {
        grid.clean();
    }
    // The covers go after the objects that pointed at them.
    let old = SHELF.with(Option::take);
    drop(old);
}

fn scan_folder() {
    let dir = format!("{}/Ebook", SD_ROOT.with(|r| r.clone()));
    let entries = epub_files(&dir, SHELF_MAX, |_| true)
        .into_iter()
        .map(|(file, name)| Entry { file, name, ..Default::default() })
        .collect();
    SHELF.with(|s| *s = Some(Shelf { dir, entries, token: 0 }));
}

fn build_tiles() {
    let Some(grid) = GRID.get() else { return };
    let (sw, pad) = SCREEN_W.get();
    let width = sw - 2 * pad;
    let cw = (width - (TILE_COLUMNS - 1) * TILE_GAP) / TILE_COLUMNS;
    let ch = cw * COVER_RATIO.0 / COVER_RATIO.1;
    COVER_SIZE.set((cw, ch));

    let names: Vec<String> = SHELF.with(|s| s.iter().flat_map(|s| s.entries.iter().map(|e| e.name.clone())).collect());
    let mut built = Vec::with_capacity(names.len());
    for (i, name) in names.iter().enumerate() {
        let tile = Obj::create(Some(grid));
        tile.remove_style_all();
        tile.size(cw, ch + 46);
        tile.scrollable(false);
        tile.clickable(true);
        // The press has to reach the page as well, where the swipe that goes
        // back is watched; open_book() refuses at the end of a drag.
        tile.event_bubble(true);
        tile.flex_flow(LV_FLEX_FLOW_COLUMN);
        tile.style_pad_row(6, 0);
        tile.on(LV_EVENT_CLICKED, move |_| open_book(i));

        // What is there before the cover, and what stays when the book has
        // none: a blank hole would read as a shelf that failed to load.
        let plate = Obj::create(Some(tile));
        plate.remove_style_all();
        plate.size(cw, ch);
        plate.add_style(&STYLE_CARD, 0);
        plate.style_radius(8, 0);
        plate.style_border_width(0, 0);
        plate.style_shadow_width(0, 0);
        plate.scrollable(false);
        plate.event_bubble(true);

        // Stored white like every SVG glyph, so recoloured; faint on purpose.
        let glyph = Obj::image(plate);
        glyph.src(&ICON_EBOOK_COVER);
        glyph.center();
        glyph.style_image_recolor(theme::theme().text_secondary, 0);
        glyph.style_image_recolor_opa(OPA_COVER, 0);
        glyph.style_image_opa(OPA_50, 0);

        let image = Obj::image(plate);
        image.center();
        image.hidden(true);
        image.event_bubble(true);

        let label = Obj::label(tile);
        label.long_mode(LV_LABEL_LONG_MODE_DOTS);
        label.width(cw);
        label.text(name);
        label.add_style(&STYLE_TEXT, 0);
        label.style_text_font(font::ui18(), 0);
        label.style_text_align(LV_TEXT_ALIGN_CENTER, 0);
        label.event_bubble(true);

        built.push((tile, glyph, image, label));
    }
    SHELF.with(|s| {
        if let Some(s) = s.as_mut() {
            for (e, (tile, glyph, image, label)) in s.entries.iter_mut().zip(built) {
                e.tile = Some(tile);
                e.glyph = Some(glyph);
                e.image = Some(image);
                e.label = Some(label);
            }
        }
    });
}

/// The shape of the Music page's corner buttons, so the two read alike.
fn corner_button(screen: Obj, cfg: &GuiConfig, slot: i32, glyph: &Icon) -> Obj {
    let button = Obj::button(screen);
    button.size(56, 56);
    button.style_bg_opa(OPA_TRANSP, 0);
    button.style_border_width(0, 0);
    button.style_shadow_width(0, 0);
    button.style_pad_all(0, 0);
    button.align(LV_ALIGN_TOP_RIGHT, -cfg.padding - slot * (56 + 6), cfg.padding + cfg.top_bar_height);
    let icon = Obj::image(button);
    icon.src(glyph);
    // A style, not a recolour: a style follows the theme by itself.
    icon.add_style(&STYLE_ICON, 0);
    icon.center();
    button
}

/// Reads the Ebook folder again and shows the shelf, so a book copied onto the
/// card while the player was running turns up without a restart.
pub fn open() {
    if let Some(s) = SCREEN.get() {
        switcher::switch_screen(s);
    }
}

/// Built on arrival and not in open(): closing a book comes back here through
/// the history, and the shelf must not be empty then.
fn loaded() {
    shelf_free();
    scan_folder();
    let any = SHELF.with(|s| s.as_ref().is_some_and(|s| !s.entries.is_empty()));
    if let Some(n) = EMPTY_NOTE.get() {
        n.hidden(any);
    }
    if any {
        build_tiles();
        worker_begin();
    }
}

pub fn init(cfg: &GuiConfig) {
    SD_ROOT.with(|r| *r = cfg.sd_root_path.to_string());
    SCREEN_W.set((cfg.screen_width, cfg.padding));

    let screen = Obj::screen();
    screen.add_style(&STYLE_SCREEN, 0);
    SCREEN.set(Some(screen));

    let container = settingsrow::page(screen, cfg, "books");
    CONTAINER.set(Some(container));
    // SCROLL keeps up with a slow drag, SCROLL_END catches where a fast one landed.
    container.on(LV_EVENT_SCROLL, |_| want_visible_covers());
    container.on(LV_EVENT_SCROLL_END, |_| want_visible_covers());
    // Two buttons in the corner; the heading keeps clear of them.
    settingsrow::title_corner_slots(settingsrow::page_title(screen), cfg, 2);

    corner_button(screen, cfg, 0, &ICON_MUSIC_SETTINGS).on(LV_EVENT_CLICKED, |_| {
        if !dragging() {
            if let Some(s) = ebooksettings::screen() {
                switcher::switch_screen(s);
            }
        }
    });
    corner_button(screen, cfg, 1, &ICON_BOOKMARK).on(LV_EVENT_CLICKED, |_| {
        if !dragging() {
            ebookmarkspage::open();
        }
    });
    container.style_pad_row(TILE_GAP, 0);

    let grid = Obj::create(Some(container));
    grid.remove_style_all();
    grid.size(pct(100), SIZE_CONTENT);
    grid.flex_flow(LV_FLEX_FLOW_ROW_WRAP);
    grid.style_pad_column(TILE_GAP, 0);
    grid.style_pad_row(TILE_GAP, 0);
    grid.scrollable(false);
    // Bubbling is one step at a time: without this the press stops here
    // instead of reaching the container, where the back swipe is watched.
    grid.event_bubble(true);
    GRID.set(Some(grid));

    let note = Obj::label(container);
    note.long_mode(LV_LABEL_LONG_MODE_WRAP);
    note.width(pct(100));
    note.add_style(&STYLE_TEXT_DIM, 0);
    note.style_text_font(font::ui20(), 0);
    note.style_text_align(LV_TEXT_ALIGN_CENTER, 0);
    note.text(&tr("ebook_empty_note"));
    note.hidden(true);
    EMPTY_NOTE.set(Some(note));

    screen.on(LV_EVENT_SCREEN_LOADED, |_| loaded());
    // Not kept while away: the covers are a megabyte or two of pixels.
    screen.on(LV_EVENT_SCREEN_UNLOADED, |_| shelf_free());
    switcher::attach_back_gesture(Some(screen));
    // The container too: a press on it rather than on a tile starts the same gesture.
    switcher::attach_back_gesture(Some(container));
    player::sheet_attach_drag(container, true);
    theme::register_refresh(shelf_theme_refresh);
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn epub_names() {
        assert_eq!(epub_name("Dune.EPUB"), Some("Dune"));
        assert_eq!(epub_name(".epub"), None);
        assert_eq!(epub_name("a.pdf"), None);
    }

    #[test]
    fn scans_sorted() {
        let dir = std::env::temp_dir().join(format!("ebookpage-test-{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        for f in ["b.epub", "A.epub", "c.txt"] {
            std::fs::write(dir.join(f), b"").unwrap();
        }
        let got = epub_files(dir.to_str().unwrap(), 10, |_| true);
        std::fs::remove_dir_all(&dir).ok();
        assert_eq!(got, vec![("A.epub".into(), "A".into()), ("b.epub".into(), "b".into())]);
    }

    #[test]
    fn smoke() {
        crate::testutil::with_lvgl(|| {
            use crate::testutil::{H, W};
            let cfg =
                GuiConfig { screen_width: W, screen_height: H, padding: 12, top_bar_height: 48, sd_root_path: "/nonexistent".into() };
            init(&cfg);
            screen().unwrap().send_event(LV_EVENT_SCREEN_LOADED, std::ptr::null_mut());
            assert!(!EMPTY_NOTE.get().unwrap().is_hidden());
            screen().unwrap().send_event(LV_EVENT_SCREEN_UNLOADED, std::ptr::null_mut());
        });
    }
}
