//! `src/system/streaming/qobuzsync.c`: the account's favourites and
//! playlists mirrored for the player's star and "Add to playlist", written
//! back on one worker with one queue slot (the last tap wins; a running
//! request is always finished).

use super::qobuz::{self, Playlist};
use crate::core::lang::tr;
use std::sync::{Condvar, Mutex};

/// Beyond this the oldest favourites show an empty star until touched.
const FAVORITES_MAX: usize = 500;
pub const PLAYLISTS_MAX: usize = 60;

/// ok, and the error to show when not.
pub type Done = Box<dyn FnOnce(bool, Option<String>) + Send>;

#[derive(Default)]
struct Mirror {
    favorites: Vec<i64>,
    favorites_loaded: bool,
    playlists: Vec<Playlist>,
    playlists_loaded: bool,
}

static M: Mutex<Option<Mirror>> = Mutex::new(None);

fn mirror<T>(f: impl FnOnce(&mut Mirror) -> T) -> T {
    let mut m = M.lock().unwrap_or_else(|e| e.into_inner());
    f(m.get_or_insert_with(Mirror::default))
}

pub fn favorites_known() -> bool {
    mirror(|m| m.favorites_loaded)
}

pub fn is_favorite(track_id: i64) -> bool {
    track_id > 0 && mirror(|m| m.favorites.contains(&track_id))
}

fn mirror_set(track_id: i64, on: bool) {
    mirror(|m| match m.favorites.iter().position(|id| *id == track_id) {
        Some(i) if !on => {
            m.favorites.swap_remove(i);
        }
        None if on && m.favorites.len() < FAVORITES_MAX => m.favorites.push(track_id),
        _ => {}
    });
}

pub fn forget() {
    mirror(|m| *m = Mirror::default());
}

enum Job {
    FavoritesLoad(Option<fn()>),
    FavoriteToggle(i64, bool, Option<Done>),
    PlaylistsLoad(Option<fn()>),
    PlaylistAdd(i64, i64, Option<Done>),
    PlaylistCreate(String, i64, Option<Done>),
    AlbumFavorite(String, bool, Option<Done>),
    PlaylistRemove(i64, Option<Done>),
}

static PENDING: Mutex<(bool, Option<Job>)> = Mutex::new((false, None));
static READY: Condvar = Condvar::new();

fn finish(done: Option<Done>, ok: bool) {
    if let Some(d) = done {
        d(ok, (!ok).then(qobuz::last_error));
    }
}

fn run(job: Job) {
    match job {
        Job::FavoritesLoad(changed) => match qobuz::favorite_track_ids(FAVORITES_MAX) {
            None => crate::log_info!("qobuzsync: favorites not read: {}", qobuz::last_error()),
            Some(ids) => {
                let n = ids.len();
                mirror(|m| {
                    m.favorites = ids;
                    m.favorites_loaded = true;
                });
                crate::log_info!("qobuzsync: {n} favorite tracks");
                if let Some(f) = changed {
                    f();
                }
            }
        },
        Job::FavoriteToggle(track_id, want, done) => {
            let ok = if want { qobuz::favorite_add_track(track_id) } else { qobuz::favorite_remove_track(track_id) };
            if !ok {
                // The star answered the tap at once; it goes back on failure.
                mirror_set(track_id, !want);
            }
            finish(done, ok);
        }
        Job::PlaylistsLoad(changed) => match qobuz::user_playlists(0, PLAYLISTS_MAX) {
            None => crate::log_info!("qobuzsync: playlists not read: {}", qobuz::last_error()),
            Some(list) => {
                mirror(|m| {
                    m.playlists = list;
                    m.playlists_loaded = true;
                });
                if let Some(f) = changed {
                    f();
                }
            }
        },
        Job::PlaylistAdd(playlist_id, track_id, done) => finish(done, qobuz::playlist_add_track(playlist_id, track_id)),
        Job::PlaylistCreate(name, track_id, done) => {
            let mut ok = false;
            if let Some(id) = qobuz::playlist_create(&name) {
                ok = track_id <= 0 || qobuz::playlist_add_track(id, track_id);
            }
            if ok {
                mirror(|m| m.playlists_loaded = false); // one out of date: reload
            }
            finish(done, ok);
        }
        Job::AlbumFavorite(album_id, want, done) => {
            let ok = if want { qobuz::favorite_add_album(&album_id) } else { qobuz::favorite_remove_album(&album_id) };
            finish(done, ok);
        }
        Job::PlaylistRemove(playlist_id, done) => {
            let ok = qobuz::playlist_delete(playlist_id);
            if ok {
                mirror(|m| m.playlists_loaded = false);
            }
            finish(done, ok);
        }
    }
}

fn worker() {
    crate::core::thread::be_background(Some("qobuz sync"));
    loop {
        let job = {
            let mut p = PENDING.lock().unwrap_or_else(|e| e.into_inner());
            while p.1.is_none() {
                p = READY.wait(p).unwrap_or_else(|e| e.into_inner());
            }
            p.1.take().unwrap()
        };
        run(job);
    }
}

/// Replaces whatever waits: these are taps, the last one wins.
fn submit(job: Job) {
    let mut p = PENDING.lock().unwrap_or_else(|e| e.into_inner());
    if !p.0 {
        if std::thread::Builder::new().name("qobuz sync".into()).spawn(worker).is_err() {
            drop(p);
            let done = match job {
                Job::FavoriteToggle(_, _, d)
                | Job::PlaylistAdd(_, _, d)
                | Job::PlaylistCreate(_, _, d)
                | Job::AlbumFavorite(_, _, d)
                | Job::PlaylistRemove(_, d) => d,
                _ => None,
            };
            if let Some(d) = done {
                d(false, Some(tr("cannot_start_the_request")));
            }
            return;
        }
        p.0 = true;
    }
    p.1 = Some(job);
    READY.notify_one();
}

pub fn favorites_refresh(done: Option<fn()>) {
    if qobuz::logged_in() && !favorites_known() {
        submit(Job::FavoritesLoad(done));
    }
}

/// Mirror first, network after: the star fills under the finger.
pub fn favorite_toggle(track_id: i64, want: bool, done: Option<Done>) {
    if track_id <= 0 {
        if let Some(d) = done {
            d(false, Some(tr("qobuz_track_without_id")));
        }
        return;
    }
    mirror_set(track_id, want);
    submit(Job::FavoriteToggle(track_id, want, done));
}

pub fn playlist_add(playlist_id: i64, track_id: i64, done: Option<Done>) {
    submit(Job::PlaylistAdd(playlist_id, track_id, done));
}

pub fn playlist_create_with(name: &str, track_id: i64, done: Option<Done>) {
    submit(Job::PlaylistCreate(name.to_string(), track_id, done));
}

pub fn album_favorite(album_id: &str, want: bool, done: Option<Done>) {
    if album_id.is_empty() {
        if let Some(d) = done {
            d(false, Some(tr("qobuz_album_without_id")));
        }
        return;
    }
    submit(Job::AlbumFavorite(album_id.to_string(), want, done));
}

pub fn playlist_remove(playlist_id: i64, done: Option<Done>) {
    submit(Job::PlaylistRemove(playlist_id, done));
}

pub fn playlists_refresh(done: Option<fn()>) {
    if qobuz::logged_in() {
        submit(Job::PlaylistsLoad(done));
    }
}

pub fn playlists_known() -> bool {
    mirror(|m| m.playlists_loaded)
}

pub fn playlists() -> Vec<Playlist> {
    mirror(|m| m.playlists.clone())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn mirror_flips() {
        forget();
        mirror_set(5, true);
        mirror_set(5, true);
        mirror_set(6, true);
        assert!(is_favorite(5) && is_favorite(6));
        mirror_set(5, false);
        assert!(!is_favorite(5) && is_favorite(6));
        assert!(!favorites_known());
    }
}
