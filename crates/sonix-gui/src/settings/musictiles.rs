//! Music settings > Library > Rearrange main page (musictiles.c): the Music
//! page's tiles, arranged by dragging them. The tiles on the page are the list
//! on top, in their order; the ones left out the list underneath. The order
//! itself lives in library::music, which owns the tiles; this page is only the
//! way to edit it. The canvas is the control centre's ([`twolists`]).

use super::ccsettings::twolists;
use crate::library::music::{self, Tile, TILE_COUNT};
use crate::lv::{Obj, Ui};
use crate::shell::gui::GuiConfig;
use crate::shell::icons::Icon;
use crate::shell::toast;

static SCREEN: Ui<Option<Obj>> = Ui::new(None);
static PAGE: twolists::Cell = twolists::Cell::new(None);

fn at(in_use: bool, i: usize) -> Option<(usize, &'static Icon, &'static str)> {
    let count = if in_use { music::tiles_in_use_count() } else { music::tiles_hidden_count() };
    if i >= count {
        return None;
    }
    let t: Tile = if in_use { music::tiles_in_use_at(i) } else { music::tiles_hidden_at(i) };
    Some((t as usize, t.icon(), t.tag()))
}

fn move_to(id: usize, in_use: bool, at: usize) {
    let Some(t) = Tile::ALL.get(id).copied() else { return };
    if in_use {
        music::tiles_move_in_use(t, at);
    } else if !music::tiles_move_hidden(t, at) {
        // The page keeps at least one tile.
        toast::error("musictiles_keep_one");
    }
}

fn refresh() {
    twolists::refresh(&SOURCE, &PAGE);
}

static SOURCE: twolists::Source = twolists::Source {
    rows: TILE_COUNT,
    slots: TILE_COUNT,
    in_use_count: music::tiles_in_use_count,
    hidden_count: music::tiles_hidden_count,
    at,
    move_to,
    // The tile's picture keeps its colours, as on the tile.
    tinted: false,
    refresh,
};

/// The page's screen, once built.
pub fn screen() -> Option<Obj> {
    SCREEN.get()
}

pub fn init(cfg: &GuiConfig) {
    if SCREEN.get().is_some() {
        return;
    }
    // No buttons in the corner, so the heading may run to the edge: the name
    // of the page is long in every language.
    let s = twolists::build(cfg, "musicsettings_rearrange_main_page", true, &SOURCE, &PAGE);
    SCREEN.set(Some(s));
}
