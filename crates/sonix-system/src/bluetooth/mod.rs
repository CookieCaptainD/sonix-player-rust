//! `src/system/bluetooth` (Linux: D-Bus over a unix socket, bluez, bluealsa).

pub mod airpods;
#[allow(clippy::module_inception)]
pub mod bluetooth;
pub mod btlog;
pub mod btplayer;
pub mod btreceiver;
pub mod btstack;
pub mod btvolume;
pub mod dbuslite;

pub use bluetooth::register_hooks;
