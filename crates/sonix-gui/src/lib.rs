//! Port of sonix-player/src/gui: the interface, on LVGL 9.6 through
//! sonix_ffi::lvgl. Linux only (host and R1), like the C player.
//!
//! Everything here runs on the UI thread, the one that drives
//! lv_timer_handler (see `lv`); other threads come in through
//! `shell::gui::post`.

#![cfg(unix)]

pub mod audio;
pub mod bluetooth;
pub mod ebook;
pub mod flappybird;
pub mod fonts;
pub mod gearboy;
pub mod library;
pub mod lv;
pub mod nowplaying;
pub mod screens;
pub mod settings;
pub mod shell;
pub mod standby;
pub mod streaming;
pub mod wireless;

#[cfg(test)]
pub(crate) mod testutil;
