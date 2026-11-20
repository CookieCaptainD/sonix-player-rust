//! src/gui/shell: what every page sits in -- theme, icons, the core of the
//! interface and the chrome around the pages.

pub mod animpark;
pub mod clocklabel;
pub mod confirm;
pub mod corners;
pub mod gui;
pub mod icons;
pub mod lowbattery;
mod icons_gen;
pub mod pagetimer;
pub mod popover;
pub mod scrolltext;
pub mod spinner;
pub mod tabbar;
pub mod theme;
pub mod toast;

#[cfg(test)]
mod tests;