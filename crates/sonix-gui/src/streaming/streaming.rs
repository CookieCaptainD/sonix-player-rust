//! The Streaming section (streaming.c): the same tiled page as Music and
//! Wireless, with a tile each for Tidal, Qobuz, internet radio and podcasts.

use crate::lv::Obj;
use crate::screens;
use crate::shell::gridpage::{self, Entry};
use crate::shell::gui::GuiConfig;
use crate::shell::icons::*;
use crate::shell::settingsrow;

/// The page's screen, once built.
pub fn screen() -> Option<Obj> {
    screens::STREAMING.get()
}

pub fn init(cfg: &GuiConfig) {
    let Some(screen) = screen() else { return };
    // The services build their own pages, as the C did from here.
    crate::streaming::tidalpage::init(cfg);
    crate::streaming::qobuzpage::init(cfg);
    crate::streaming::podcastpage::init(cfg);
    crate::streaming::podcastplaylist::init(cfg);
    fn open(page: Option<crate::lv::Obj>) {
        if let Some(p) = page {
            crate::shell::switcher::switch_screen(p);
        }
    }
    let entries = [
        Entry { label: "tidal", icon: &ICON_MENU_TIDAL, target: None, action: Some(|| open(crate::streaming::tidalpage::screen())) },
        Entry { label: "qobuz", icon: &ICON_MENU_QOBUZ, target: None, action: Some(|| open(crate::streaming::qobuzpage::screen())) },
        Entry { label: "radio", icon: &ICON_MENU_RADIO, target: Some(&screens::RADIOPAGE), action: None },
        Entry { label: "podcasts", icon: &ICON_MENU_PODCAST, target: None, action: Some(|| open(crate::streaming::podcastpage::screen())) },
    ];
    // Two columns and three rows of tile, exactly like Music and Wireless, so a
    // tile here is the same size as a tile there. Four of them fill the first
    // two rows; the third stays empty rather than the tiles growing to fill it.
    gridpage::build(screen, cfg, &entries, 2, 3, true);
    settingsrow::title(screen, cfg, "streaming");
}

#[cfg(test)]
mod tests {
    use crate::lv::sys::*;
    use crate::screens;
    use crate::shell::gui::GuiConfig;
    use crate::testutil::{with_lvgl, H, W};

    #[test]
    fn streaming_builds_and_loads() {
        with_lvgl(|| {
            let cfg = GuiConfig { screen_width: W, screen_height: H, padding: 12, top_bar_height: 48, sd_root_path: "/tmp".into() };
            screens::create_all();
            super::init(&cfg);
            super::screen().unwrap().send_event(LV_EVENT_SCREEN_LOADED, std::ptr::null_mut());
        });
    }
}
