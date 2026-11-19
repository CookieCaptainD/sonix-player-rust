//! `src/system/remote`: the player driven from elsewhere. AirPlay
//! (shairport-sync), DLNA (dmrd) and SonixLink (the project's own app
//! protocol, over Wi-Fi and Bluetooth). Linux only: sockets, sys_server and
//! the external-audio path.

pub mod airplay;
pub mod dlna;
pub mod sonixlink;
pub mod sonixlink_bt;

/// Lets the Bluetooth code leave SonixLink phones out of its headphones.
pub fn register_hooks() {
    crate::bluetooth::bluetooth::set_sonixlink_is_peer(sonixlink_bt::is_peer);
}
