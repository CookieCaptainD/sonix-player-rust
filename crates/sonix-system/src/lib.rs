//! Port of `sonix-player/src/system`. Module layout mirrors the C tree so a
//! C file and its Rust counterpart are easy to find side by side.

pub mod audio;
#[cfg(target_os = "linux")]
pub mod bluetooth;
pub mod core;
pub mod db;
pub mod decode;
pub mod device;
pub mod ebook;
pub mod gearboy;
pub mod image;
pub mod input;
pub mod lastfm;
pub mod library;
pub mod net;
pub mod playback;
#[cfg(target_os = "linux")]
pub mod remote;
pub mod streaming;
pub mod sync;
