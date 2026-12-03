//! src/gui/shell: what every page sits in -- theme, icons, the core of the
//! interface and the chrome around the pages.

pub mod animpark;
pub mod azindex;
pub mod clocklabel;
pub mod confirm;
pub mod corners;
pub mod display;
pub mod filterbar;
pub mod gridpage;
pub mod gui;
pub mod icons;
pub mod keyboard;
pub mod lowbattery;
mod icons_gen;
pub mod pagetimer;
pub mod popover;
pub mod powerui;
pub mod quickpanel;
pub mod scrolltext;
pub mod settingsrow;
pub mod spinner;
pub mod switcher;
pub mod syshooks;
pub mod tabbar;
pub mod theme;
pub mod toast;
pub mod topbar;
pub mod volume_overlay;

#[cfg(test)]
mod tests;
pub mod easteregg;
pub mod main_menu;
pub mod morepage;
pub mod powermenu;
pub mod setupwifi;
pub mod welcome;
