//! `src/system/streaming/tidalsync.c`: the Tidal account's favourites and
//! playlists (accountsync). Playlists are UUIDs, so the job carries its own
//! copy of the id.

use super::accountsync::{Account, AccountSync, Done};
use super::tidal::{self, Playlist};
use crate::core::lang::tr;

pub use super::accountsync::PLAYLISTS_MAX;

pub struct Tidal;

impl Account for Tidal {
    type Playlist = Playlist;
    type PlaylistId = String;
    const NAME: &'static str = "tidalsync";
    const TRACK_WITHOUT_ID: &'static str = "tidal_track_without_id";
    const ALBUM_WITHOUT_ID: &'static str = "tidal_album_without_id";
    fn last_error() -> String {
        tidal::last_error()
    }
    fn logged_in() -> bool {
        tidal::logged_in()
    }
    fn favorite_track_ids(max: usize) -> Option<Vec<i64>> {
        tidal::favorite_track_ids(max)
    }
    fn favorite_add_track(id: i64) -> bool {
        tidal::favorite_add_track(id)
    }
    fn favorite_remove_track(id: i64) -> bool {
        tidal::favorite_remove_track(id)
    }
    fn user_playlists(max: usize) -> Option<Vec<Playlist>> {
        tidal::user_playlists(0, max)
    }
    fn playlist_add_track(playlist: &String, track_id: i64) -> bool {
        tidal::playlist_add_track(playlist, track_id)
    }
    fn playlist_create(name: &str) -> Option<String> {
        tidal::playlist_create(name)
    }
    fn favorite_add_album(id: &str) -> bool {
        tidal::favorite_add_album(id)
    }
    fn favorite_remove_album(id: &str) -> bool {
        tidal::favorite_remove_album(id)
    }
    fn playlist_delete(playlist: &String) -> bool {
        tidal::playlist_delete(playlist)
    }
}

pub static SYNC: AccountSync<Tidal> = AccountSync::new();

/// Refused at once without a UUID, as in C.
pub fn playlist_add(playlist_id: &str, track_id: i64, done: Option<Done>) {
    if playlist_id.is_empty() {
        if let Some(d) = done {
            d(false, Some(tr("tidal_playlist_without_id")));
        }
        return;
    }
    SYNC.playlist_add(playlist_id.to_string(), track_id, done);
}

pub fn playlist_remove(playlist_id: &str, done: Option<Done>) {
    if playlist_id.is_empty() {
        if let Some(d) = done {
            d(false, Some(tr("tidal_playlist_without_id")));
        }
        return;
    }
    SYNC.playlist_remove(playlist_id.to_string(), done);
}
