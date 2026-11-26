//! The More page (morepage.c): the sixth tile of the main menu.
//!
//! The main menu has six places and not one more, so the sixth cannot be a
//! destination: it is the door to everything that does not fit. It is a
//! section page like Music and Wireless: same grid, same tiles, same size.

use crate::library::filespage;
use crate::lv::Obj;
use crate::screens;
use crate::shell::gridpage::{self, Entry};
use crate::shell::gui::GuiConfig;
use crate::shell::icons::*;
use crate::shell::settingsrow;

/// The page's screen, once built.
pub fn screen() -> Option<Obj> {
    screens::MOREPAGE.get()
}

pub fn init(cfg: &GuiConfig) {
    let Some(screen) = screen() else { return };
    let entries = [
        Entry { label: "dac", icon: &ICON_MENU_DAC, target: Some(&screens::DACPAGE), action: None },
        // The Game Boy emulator (GB_CORE builds in the C tree).
        Entry { label: "gearboy", icon: &ICON_MENU_GEARBOY, target: Some(&screens::GEARBOYPAGE), action: None },
        // An action in the C: the shelf reads the Ebook folder again every
        // time it is opened, so a book copied onto the card turns up without
        // a restart. TEMPORARY: the ebook page is not ported yet, so the tile
        // says "not yet available".
        Entry { label: "books", icon: &ICON_MENU_BOOKS, target: None, action: None },
        // An action: the listing is read when the page is entered, so a card
        // that changed under the player shows what is on it now.
        Entry { label: "file_explorer", icon: &ICON_MENU_FILE_EXPLORER, target: None, action: Some(filespage::open) },
        // An action in the C (the artwork is read on the way in). TEMPORARY:
        // Flappy Bird is not ported yet.
        Entry { label: "flappy_bird", icon: &ICON_MENU_FLAPPY_BIRD, target: None, action: None },
        Entry { label: "metronome", icon: &ICON_MENU_METRONOME, target: Some(&screens::METRONOMEPAGE), action: None },
    ];
    // Two columns by three rows, like Music and Wireless, so a tile here is
    // exactly the size of a tile there; the grid is laid out as full even with
    // fewer entries, so a lone tile sits top left.
    gridpage::build(screen, cfg, &entries, 2, 3, true);
    settingsrow::title(screen, cfg, "more");
}

#[cfg(test)]
mod tests {
    use crate::lv::sys::LV_EVENT_SCREEN_LOADED;
    use crate::shell::gui::GuiConfig;
    use crate::testutil::{with_lvgl, H, W};

    #[test]
    fn page_builds_and_loads() {
        with_lvgl(|| {
            let cfg = GuiConfig { screen_width: W, screen_height: H, padding: 12, top_bar_height: 48, sd_root_path: "/tmp".into() };
            crate::screens::create_all();
            super::init(&cfg);
            let s = super::screen().unwrap();
            s.send_event(LV_EVENT_SCREEN_LOADED, std::ptr::null_mut());
        });
    }
}
