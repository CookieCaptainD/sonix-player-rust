//! The Music page (music.c): a grid of tiles into the library, in the user's
//! order, under the search field, music settings in the corner, the scan panel when
//! nothing is indexed, and the pull from the bottom edge into Cover Flow.

use crate::library::{libraryscan, medialist, playlistpage, search};
use crate::lv::{self, sys::*, Anim, Obj, Ui, UiRef, OPA_COVER, OPA_TRANSP};
use crate::nowplaying::coverflow;
use crate::screens;
use crate::shell::gridpage::{self, Entry};
use crate::shell::gui::{self, GuiConfig};
use crate::shell::icons::*;
use crate::shell::theme::STYLE_ICON;
use crate::shell::{settingsrow, switcher};
use sonix_system::core::config;
use sonix_system::core::lang::tr;
use sonix_system::library::library::{self, scan, Filter, List};
use std::ffi::c_void;

/// A tile of the page; the settings page arranges them by these.
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub enum Tile {
    All = 0,
    Albums,
    Artists,
    AlbumArtists,
    Genres,
    Years,
    Favourites,
    MostPlayed,
    Playlists,
    Collections,
    Browse,
}

pub const TILE_COUNT: usize = 11;

impl Tile {
    pub const ALL: [Tile; TILE_COUNT] = [
        Tile::All,
        Tile::Albums,
        Tile::Artists,
        Tile::AlbumArtists,
        Tile::Genres,
        Tile::Years,
        Tile::Favourites,
        Tile::MostPlayed,
        Tile::Playlists,
        Tile::Collections,
        Tile::Browse,
    ];

    /// Its name in the config, never translated.
    fn id(self) -> &'static str {
        match self {
            Tile::All => "all",
            Tile::Albums => "albums",
            Tile::Artists => "artists",
            Tile::AlbumArtists => "album_artists",
            Tile::Genres => "genres",
            Tile::Years => "years",
            Tile::Favourites => "favourites",
            Tile::MostPlayed => "most_played",
            Tile::Playlists => "playlists",
            Tile::Collections => "collections",
            Tile::Browse => "browse",
        }
    }

    /// The tile's label, a translation tag.
    pub fn tag(self) -> &'static str {
        match self {
            Tile::All => "music_all_tracks",
            Tile::Albums => "albums",
            Tile::Artists => "artists",
            Tile::AlbumArtists => "music_album_artists",
            Tile::Genres => "music_genres",
            Tile::Years => "music_year",
            Tile::Favourites => "favourites",
            Tile::MostPlayed => "music_most_played",
            Tile::Playlists => "playlists",
            Tile::Collections => "collections",
            Tile::Browse => "music_browse",
        }
    }

    pub fn icon(self) -> &'static Icon {
        match self {
            Tile::All => &ICON_MENU_ALL,
            Tile::Albums => &ICON_MENU_ALBUM,
            Tile::Artists => &ICON_MENU_ARTIST,
            Tile::AlbumArtists => &ICON_MENU_ALBUM_ARTIST,
            Tile::Genres => &ICON_MENU_GENRE,
            Tile::Years => &ICON_MENU_YEAR,
            Tile::Favourites => &ICON_MENU_FAVOURITES,
            Tile::MostPlayed => &ICON_MENU_MOST_PLAYED,
            Tile::Playlists => &ICON_MENU_PLAYLIST,
            Tile::Collections => &ICON_MENU_PLAYLIST,
            Tile::Browse => &ICON_MENU_EXPLORER,
        }
    }

    /// The index tiles load their list and then switch screen.
    fn action(self) -> fn() {
        fn list(t: Tile, l: List) {
            medialist::open(&tr(t.tag()), l, Filter::None, None);
        }
        match self {
            Tile::All => || list(Tile::All, List::Tracks),
            Tile::Albums => || list(Tile::Albums, List::Albums),
            Tile::Artists => || list(Tile::Artists, List::Artists),
            Tile::AlbumArtists => || list(Tile::AlbumArtists, List::AlbumArtists),
            Tile::Genres => || list(Tile::Genres, List::Genres),
            Tile::Years => || list(Tile::Years, List::Years),
            Tile::Favourites => || list(Tile::Favourites, List::Favourites),
            Tile::MostPlayed => || list(Tile::MostPlayed, List::MostPlayed),
            Tile::Playlists => playlistpage::open,
            Tile::Collections => crate::library::collectionspage::open,
            Tile::Browse => || {
                if let Some(b) = screens::BROWSER.get() {
                    switcher::switch_screen(b);
                }
            },
        }
    }

    fn entry(self) -> Entry {
        Entry { label: self.tag(), icon: self.icon(), target: None, action: Some(self.action()) }
    }
}

// ---------------------------------------------------------------------------
// Which tiles, in which order. Every tile is in use to begin with; the user
// can reorder and leave some out (at least one stays). Both lists are kept by
// name, so a tile added by a later build joins the end of the ones in use.
// ---------------------------------------------------------------------------

#[derive(Clone, Debug, PartialEq)]
pub struct Tiles {
    pub in_use: Vec<Tile>,
    pub hidden: Vec<Tile>,
}

impl Tiles {
    pub fn load(tiles: &str, hidden: &str) -> Tiles {
        let mut t = Tiles { in_use: Vec::new(), hidden: Vec::new() };
        // Names this build does not know, and repeats, are skipped.
        let parse = |text: &str, t: &Tiles| {
            let mut out: Vec<Tile> = Vec::new();
            for id in text.split(',') {
                if let Some(tile) = Tile::ALL.iter().copied().find(|x| x.id() == id) {
                    if !t.in_use.contains(&tile) && !t.hidden.contains(&tile) && !out.contains(&tile) {
                        out.push(tile);
                    }
                }
            }
            out
        };
        t.in_use = parse(tiles, &t);
        t.hidden = parse(hidden, &t);
        // Whatever neither names is in use, at the end, in the usual order.
        for tile in Tile::ALL {
            if !t.in_use.contains(&tile) && !t.hidden.contains(&tile) {
                t.in_use.push(tile);
            }
        }
        if t.in_use.is_empty() {
            if let Some(last) = t.hidden.pop() {
                t.in_use.push(last); // never an empty page
            }
        }
        t
    }

    fn ids(list: &[Tile]) -> String {
        list.iter().map(|t| t.id()).collect::<Vec<_>>().join(",")
    }

    fn take(&mut self, tile: Tile) {
        self.in_use.retain(|t| *t != tile);
        self.hidden.retain(|t| *t != tile);
    }

    pub fn move_in_use(&mut self, tile: Tile, position: usize) {
        self.take(tile);
        let at = position.min(self.in_use.len());
        self.in_use.insert(at, tile);
    }

    /// False for the last tile in use: a page with none has no way in.
    pub fn move_hidden(&mut self, tile: Tile, position: usize) -> bool {
        if self.in_use.contains(&tile) && self.in_use.len() <= 1 {
            return false;
        }
        self.take(tile);
        let at = position.min(self.hidden.len());
        self.hidden.insert(at, tile);
        true
    }
}

static TILES: UiRef<Option<Tiles>> = UiRef::new(None);

fn with_tiles<R>(f: impl FnOnce(&mut Tiles) -> R) -> R {
    TILES.with(|t| {
        let t = t.get_or_insert_with(|| {
            let c = config::main();
            Tiles::load(c.get("music", "tiles").unwrap_or(""), c.get("music", "tiles_hidden").unwrap_or(""))
        });
        f(t)
    })
}

/// The lists written down and the page rebuilt from them.
fn order_changed() {
    let (a, b) = with_tiles(|t| (Tiles::ids(&t.in_use), Tiles::ids(&t.hidden)));
    {
        let mut c = config::main();
        c.set("music", "tiles", &a);
        c.set("music", "tiles_hidden", &b);
        c.save();
    }
    rebuild_tiles();
}

pub fn tiles_in_use_count() -> usize {
    with_tiles(|t| t.in_use.len())
}
pub fn tiles_in_use_at(position: usize) -> Tile {
    with_tiles(|t| t.in_use.get(position).copied().unwrap_or(Tile::All))
}
pub fn tiles_hidden_count() -> usize {
    with_tiles(|t| t.hidden.len())
}
pub fn tiles_hidden_at(position: usize) -> Tile {
    with_tiles(|t| t.hidden.get(position).copied().unwrap_or(Tile::All))
}
pub fn tiles_move_in_use(tile: Tile, position: usize) {
    with_tiles(|t| t.move_in_use(tile, position));
    order_changed();
}
pub fn tiles_move_hidden(tile: Tile, position: usize) -> bool {
    let moved = with_tiles(|t| t.move_hidden(tile, position));
    if moved {
        order_changed();
    }
    moved
}

static GRID: Ui<Option<Obj>> = Ui::new(None);
static CFG: UiRef<Option<GuiConfig>> = UiRef::new(None);
static EMPTY_PANEL: Ui<Option<Obj>> = Ui::new(None);
static MORE_HINT: Ui<Option<Obj>> = Ui::new(None);

/// Tiles at the size of the other sections' six: past the third row the page
/// scrolls.
pub fn rebuild_tiles() {
    let Some(grid) = GRID.get() else { return };
    let Some(cfg) = CFG.with(|c| c.clone()) else { return };
    let entries: Vec<Entry> = with_tiles(|t| t.in_use.iter().map(|t| t.entry()).collect());
    gridpage::set_entries(Some(grid), &cfg, &entries, 2, 3, true);
    gridpage::search_field(grid, "search_music", search::open);
    grid.scroll_to_y(0, false);
}

// "More below": a chevron dropping off the bottom edge as the page opens with
// tiles under the fold, moved and faded together.
const MORE_HINT_TRAVEL: i32 = 40;
const MORE_HINT_DELAY_MS: u32 = 150;
const MORE_HINT_MS: u32 = 450;

unsafe extern "C" fn more_hint_exec(obj: *mut c_void, y: i32) {
    lv_obj_set_style_translate_y(obj.cast(), y, 0);
    lv_obj_set_style_image_opa(obj.cast(), (OPA_COVER as i32 - y * OPA_COVER as i32 / MORE_HINT_TRAVEL) as u8, 0);
}

unsafe extern "C" fn more_hint_done(_a: *mut lv_anim_t) {
    if let Some(h) = MORE_HINT.get() {
        h.hidden(true);
    }
}

fn more_hint_play() {
    let Some(h) = MORE_HINT.get() else { return };
    lv::anim_delete(h, Some(more_hint_exec));
    unsafe { more_hint_exec(h.raw().cast(), 0) };
    h.hidden(false);
    h.move_foreground();
    Anim::new(h, more_hint_exec)
        .values(0, MORE_HINT_TRAVEL)
        .delay(MORE_HINT_DELAY_MS)
        .duration(MORE_HINT_MS)
        .path(lv_anim_path_ease_in)
        .completed(more_hint_done)
        .start();
}

/// The tiles, or what stands in for them: the missing-card note, or the scan
/// panel while nothing is indexed.
fn show_tiles_or_panel() {
    let (grid, panel) = (GRID.get(), EMPTY_PANEL.get());
    if !gui::card_available() {
        gridpage::show_no_card(grid, panel, Some(show_tiles_or_panel));
        return;
    }
    let empty = !scan::running() && library::track_count() == 0;
    gridpage::show_empty(grid, panel, empty);
    // More than the screen holds: the scrollbar for a moment, and the chevron.
    if let (false, Some(g)) = (empty, grid) {
        gridpage::hint_scroll(grid);
        g.update_layout();
        if g.scroll_bottom() > 0 {
            more_hint_play();
        }
    }
}

fn corner_button(screen: Obj, cfg: &GuiConfig, slot: i32, glyph: &'static Icon, cb: fn()) -> Obj {
    let b = Obj::button(screen);
    b.size(56, 56);
    b.style_bg_opa(OPA_TRANSP, 0);
    b.style_border_width(0, 0);
    b.style_shadow_width(0, 0);
    b.style_pad_all(0, 0);
    b.align(LV_ALIGN_TOP_RIGHT, -cfg.padding - slot * (56 + 6), cfg.padding + cfg.top_bar_height);
    b.on(LV_EVENT_CLICKED, move |_| cb());
    let icon = Obj::image(b);
    icon.src(&**glyph);
    icon.add_style(&STYLE_ICON, 0);
    icon.center();
    b
}

pub fn init(cfg: &GuiConfig) {
    CFG.with(|c| *c = Some(cfg.clone()));
    let screen = screens::MUSIC.obj();
    // Built empty and filled from the saved order.
    let grid = gridpage::build(screen, cfg, &[], 2, 3, true);
    GRID.set(Some(grid));
    gridpage::set_scrolling(Some(grid));
    rebuild_tiles();

    // The pull into Cover Flow: on the grid, where a tile's press stops.
    coverflow::attach_edge(grid, cfg);

    // The settings in the corner; the search is the field over the tiles.
    let title = settingsrow::title(screen, cfg, "music");
    settingsrow::title_corner_slots(Some(title), cfg, 1);
    corner_button(screen, cfg, 0, &ICON_MUSIC_SETTINGS, || {
        if let Some(s) = screens::MUSICSETTINGS.get() {
            switcher::switch_screen(s);
        }
    });

    EMPTY_PANEL.set(Some(gridpage::empty_panel(screen, cfg, &ICON_MUSIC_NOTE, "music_no_database", |_| {
        libraryscan::choose_folders()
    })));

    // Never in the way, and floating: on its way down it leaves the screen,
    // which would make the screen itself scrollable.
    let hint = Obj::image(screen);
    hint.src(&*ICON_CHEVRON_DOWN);
    hint.add_style(&STYLE_ICON, 0);
    hint.align(LV_ALIGN_BOTTOM_MID, 0, -MORE_HINT_TRAVEL / 2);
    hint.clickable(false);
    hint.add_flag(LV_OBJ_FLAG_FLOATING);
    hint.hidden(true);
    MORE_HINT.set(Some(hint));
    screen.on(LV_EVENT_SCREEN_LOADED, |_| show_tiles_or_panel());
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn tile_lists() {
        let t = Tiles::load("", "");
        assert_eq!(t.in_use, Tile::ALL);
        let mut t = Tiles::load("browse,albums,bogus,albums", "all");
        assert_eq!(&t.in_use[..2], &[Tile::Browse, Tile::Albums]);
        assert_eq!(t.hidden, [Tile::All]);
        assert_eq!(t.in_use.len() + t.hidden.len(), TILE_COUNT);
        // Everything hidden still leaves one in use.
        let ids = Tiles::ids(&Tile::ALL);
        let t2 = Tiles::load("", &ids);
        assert_eq!(t2.in_use.len(), 1);
        t.move_in_use(Tile::All, 0);
        assert_eq!(t.in_use[0], Tile::All);
        assert!(t.hidden.is_empty());
        for tile in Tile::ALL {
            t.move_hidden(tile, 0);
        }
        assert_eq!(t.in_use.len(), 1);
    }
}
