//! The main menu (main_menu.c): six tiles on the grid page.

use crate::lv::Obj;
use crate::screens;
use crate::shell::gridpage::{self, Entry};
use crate::shell::gui::GuiConfig;
use crate::shell::icons::*;

/// The page's screen, once built.
pub fn screen() -> Option<Obj> {
    screens::MAIN_MENU.get()
}

pub fn init(cfg: &GuiConfig) {
    let Some(screen) = screen() else { return };
    // Music and Audiobooks both open with the card out or at a computer, and
    // say so on their own page.
    let entries = [
        Entry { label: "music", icon: &ICON_MENU_MUSIC, target: Some(&screens::MUSIC), action: None },
        Entry { label: "streaming", icon: &ICON_MENU_STREAMING, target: Some(&screens::STREAMING), action: None },
        Entry { label: "wireless", icon: &ICON_MENU_WIRELESS, target: Some(&screens::WIRELESS), action: None },
        Entry { label: "audiobooks", icon: &ICON_MENU_AUDIOBOOKS, target: Some(&screens::AUDIOBOOKS), action: None },
        // The door to the More page: the main menu has exactly six tiles,
        // and one of them has to be able to keep growing.
        Entry { label: "more", icon: &ICON_MENU_MORE, target: Some(&screens::MOREPAGE), action: None },
        Entry { label: "settings", icon: &ICON_MENU_SETTINGS, target: Some(&screens::SETTINGS), action: None },
    ];
    gridpage::build(screen, cfg, &entries, 2, 3, false);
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
