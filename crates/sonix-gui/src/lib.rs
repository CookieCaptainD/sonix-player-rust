//! Port of sonix-player/src/gui: the interface, on LVGL 9.6 through
//! sonix_ffi::lvgl. Linux only (host and R1), like the C player.
//!
//! Everything here runs on the UI thread, the one that drives
//! lv_timer_handler (see `lv`); other threads come in through
//! `shell::gui::post`.

#![cfg(unix)]

pub mod fonts;
pub mod lv;
pub mod shell;

#[cfg(test)]
pub(crate) mod testutil;
