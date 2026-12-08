// The wireless pages (src/gui/wireless).
pub mod airplay;
pub mod dlna;
pub mod sonixlink;
pub mod wgsettings;
pub mod wifisettings;
pub mod wifitransfer;
pub mod wireless;

#[cfg(test)]
mod tests {
    use crate::lv::sys::*;
    use crate::screens;
    use crate::shell::gui::GuiConfig;
    use crate::testutil::{with_lvgl, H, W};

    /// Every wireless page built, opened, refreshed and left once.
    #[test]
    fn pages_build_and_load() {
        with_lvgl(|| {
            let cfg = GuiConfig { screen_width: W, screen_height: H, padding: 12, top_bar_height: 48, sd_root_path: "/tmp".into() };
            screens::create_all();
            crate::shell::confirm::init(&cfg);
            crate::shell::popover::init();
            super::wireless::init(&cfg);
            super::wifisettings::init(&cfg);
            super::airplay::init(&cfg);
            super::dlna::init(&cfg);
            super::sonixlink::init(&cfg);
            super::wifitransfer::init(&cfg);
            super::wgsettings::init(&cfg);
            let pages = [
                super::wireless::screen(),
                super::wifisettings::screen(),
                super::airplay::screen(),
                super::dlna::screen(),
                super::sonixlink::screen(),
                super::wifitransfer::screen(),
                super::wgsettings::screen(),
            ];
            for s in pages.into_iter().flatten() {
                for code in [LV_EVENT_SCREEN_LOAD_START, LV_EVENT_SCREEN_LOADED, LV_EVENT_REFRESH, LV_EVENT_SCREEN_UNLOADED] {
                    s.send_event(code, std::ptr::null_mut());
                }
            }
            super::wifitransfer::page_stop();
            crate::lv::timer_handler();
        });
    }
}
