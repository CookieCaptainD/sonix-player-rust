//! The Wireless section (wireless.c): the same tiled page the main menu and
//! Music use. Wi-Fi, Bluetooth, AirPlay, Wi-Fi transfer, SonixLink and DLNA
//! each open their own page.

use crate::lv::Obj;
use crate::screens;
use crate::shell::gridpage::{self, Entry};
use crate::shell::gui::GuiConfig;
use crate::shell::icons::*;
use crate::shell::settingsrow;

/// The page's screen, once built.
pub fn screen() -> Option<Obj> {
    screens::WIRELESS.get()
}

pub fn init(cfg: &GuiConfig) {
    let Some(screen) = screen() else { return };
    let entries = [
        Entry { label: "wi_fi", icon: &ICON_MENU_WIFI_SETTINGS, target: Some(&screens::WIFISETTINGS), action: None },
        Entry { label: "bluetooth", icon: &ICON_MENU_BLUETOOTH, target: Some(&screens::BTSETTINGS), action: None },
        Entry { label: "airplay", icon: &ICON_MENU_AIRPLAY, target: Some(&screens::AIRPLAY), action: None },
        Entry { label: "transfer", icon: &ICON_MENU_WIFI_TRANSFER, target: Some(&screens::WIFITRANSFER), action: None },
        Entry { label: "sonixlink", icon: &ICON_MENU_SONIXLINK, target: Some(&screens::SONIXLINK), action: None },
        Entry { label: "dlna", icon: &ICON_MENU_DLNA, target: Some(&screens::DLNA), action: None },
        Entry { label: "WireGuard", icon: &ICON_MENU_WIREGUARD, target: Some(&screens::WGSETTINGS), action: None },
    ];
    // Two columns and three rows, like the Music section, so a tile here is
    // exactly the size of a tile there. The extra row is scrollable.
    let grid = gridpage::build(screen, cfg, &entries, 2, 3, true);
    gridpage::set_scrolling(Some(grid));
    settingsrow::title(screen, cfg, "wireless");
}
