//! `src/system/streaming/qobuzsync.c`: the Qobuz account's favourites and
//! playlists for the player's star and "Add to playlist" (accountsync).

use super::accountsync::{Account, AccountSync};
use super::qobuz::{self, Playlist};

pub use super::accountsync::{Done, PLAYLISTS_MAX};

pub struct Qobuz;

impl Account for Qobuz {
    type Playlist = Playlist;
    type PlaylistId = i64;
    const NAME: &'static str = "qobuzsync";
    const TRACK_WITHOUT_ID: &'static str = "qobuz_track_without_id";
    const ALBUM_WITHOUT_ID: &'static str = "qobuz_album_without_id";
    fn last_error() -> String {
        qobuz::last_error()
    }
    fn logged_in() -> bool {
        qobuz::logged_in()
    }
    fn favorite_track_ids(max: usize) -> Option<Vec<i64>> {
        qobuz::favorite_track_ids(max)
    }
    fn favorite_add_track(id: i64) -> bool {
        qobuz::favorite_add_track(id)
    }
    fn favorite_remove_track(id: i64) -> bool {
        qobuz::favorite_remove_track(id)
    }
    fn user_playlists(max: usize) -> Option<Vec<Playlist>> {
        qobuz::user_playlists(0, max)
    }
    fn playlist_add_track(playlist: &i64, track_id: i64) -> bool {
        qobuz::playlist_add_track(*playlist, track_id)
    }
    fn playlist_create(name: &str) -> Option<i64> {
        qobuz::playlist_create(name)
    }
    fn favorite_add_album(id: &str) -> bool {
        qobuz::favorite_add_album(id)
    }
    fn favorite_remove_album(id: &str) -> bool {
        qobuz::favorite_remove_album(id)
    }
    fn playlist_delete(playlist: &i64) -> bool {
        qobuz::playlist_delete(*playlist)
    }
}

pub static SYNC: AccountSync<Qobuz> = AccountSync::new();
