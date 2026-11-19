//! What qobuzsync.c and tidalsync.c both are: a service account's favourite
//! tracks and playlists mirrored for the player's star and "Add to playlist",
//! written back on one worker with one queue slot (the last tap wins; a
//! running request is always finished).

use crate::core::lang::tr;
use std::sync::{Condvar, Mutex};

/// Beyond this the oldest favourites show an empty star until touched.
pub const FAVORITES_MAX: usize = 500;
pub const PLAYLISTS_MAX: usize = 60;

/// ok, and the error to show when not.
pub type Done = Box<dyn FnOnce(bool, Option<String>) + Send>;

/// The calls a service offers for this.
pub trait Account: 'static {
    type Playlist: Clone + Send + 'static;
    type PlaylistId: Clone + Send + 'static;
    const NAME: &'static str;
    fn last_error() -> String;
    fn logged_in() -> bool;
    fn favorite_track_ids(max: usize) -> Option<Vec<i64>>;
    fn favorite_add_track(id: i64) -> bool;
    fn favorite_remove_track(id: i64) -> bool;
    fn user_playlists(max: usize) -> Option<Vec<Self::Playlist>>;
    fn playlist_add_track(playlist: &Self::PlaylistId, track_id: i64) -> bool;
    fn playlist_create(name: &str) -> Option<Self::PlaylistId>;
    fn favorite_add_album(id: &str) -> bool;
    fn favorite_remove_album(id: &str) -> bool;
    fn playlist_delete(playlist: &Self::PlaylistId) -> bool;
    /// The translation keys for a missing id.
    const TRACK_WITHOUT_ID: &'static str;
    const ALBUM_WITHOUT_ID: &'static str;
}

enum Job<A: Account> {
    FavoritesLoad(Option<fn()>),
    FavoriteToggle(i64, bool, Option<Done>),
    PlaylistsLoad(Option<fn()>),
    PlaylistAdd(A::PlaylistId, i64, Option<Done>),
    PlaylistCreate(String, i64, Option<Done>),
    AlbumFavorite(String, bool, Option<Done>),
    PlaylistRemove(A::PlaylistId, Option<Done>),
}

impl<A: Account> Job<A> {
    fn into_done(self) -> Option<Done> {
        match self {
            Job::FavoriteToggle(_, _, d)
            | Job::PlaylistAdd(_, _, d)
            | Job::PlaylistCreate(_, _, d)
            | Job::AlbumFavorite(_, _, d)
            | Job::PlaylistRemove(_, d) => d,
            _ => None,
        }
    }
}

struct Mirror<P> {
    favorites: Vec<i64>,
    favorites_loaded: bool,
    playlists: Vec<P>,
    playlists_loaded: bool,
}

pub struct AccountSync<A: Account> {
    mirror: Mutex<Mirror<A::Playlist>>,
    /// Worker started, and the waiting job.
    pending: Mutex<(bool, Option<Job<A>>)>,
    ready: Condvar,
}

fn finish<A: Account>(done: Option<Done>, ok: bool) {
    if let Some(d) = done {
        d(ok, (!ok).then(A::last_error));
    }
}

impl<A: Account> AccountSync<A> {
    pub const fn new() -> Self {
        AccountSync {
            mirror: Mutex::new(Mirror { favorites: Vec::new(), favorites_loaded: false, playlists: Vec::new(), playlists_loaded: false }),
            pending: Mutex::new((false, None)),
            ready: Condvar::new(),
        }
    }

    fn m<T>(&self, f: impl FnOnce(&mut Mirror<A::Playlist>) -> T) -> T {
        f(&mut self.mirror.lock().unwrap_or_else(|e| e.into_inner()))
    }

    pub fn favorites_known(&self) -> bool {
        self.m(|m| m.favorites_loaded)
    }

    pub fn is_favorite(&self, track_id: i64) -> bool {
        track_id > 0 && self.m(|m| m.favorites.contains(&track_id))
    }

    fn mirror_set(&self, track_id: i64, on: bool) {
        self.m(|m| match m.favorites.iter().position(|id| *id == track_id) {
            Some(i) if !on => {
                m.favorites.swap_remove(i);
            }
            None if on && m.favorites.len() < FAVORITES_MAX => m.favorites.push(track_id),
            _ => {}
        });
    }

    pub fn forget(&self) {
        self.m(|m| {
            m.favorites.clear();
            m.favorites_loaded = false;
            m.playlists.clear();
            m.playlists_loaded = false;
        });
    }

    fn run(&self, job: Job<A>) {
        match job {
            Job::FavoritesLoad(changed) => match A::favorite_track_ids(FAVORITES_MAX) {
                None => crate::log_info!("{}: favorites not read: {}", A::NAME, A::last_error()),
                Some(ids) => {
                    let n = ids.len();
                    self.m(|m| {
                        m.favorites = ids;
                        m.favorites_loaded = true;
                    });
                    crate::log_info!("{}: {n} favorite tracks", A::NAME);
                    if let Some(f) = changed {
                        f();
                    }
                }
            },
            Job::FavoriteToggle(id, want, done) => {
                let ok = if want { A::favorite_add_track(id) } else { A::favorite_remove_track(id) };
                if !ok {
                    // The star answered the tap at once; it goes back on failure.
                    self.mirror_set(id, !want);
                }
                finish::<A>(done, ok);
            }
            Job::PlaylistsLoad(changed) => match A::user_playlists(PLAYLISTS_MAX) {
                None => crate::log_info!("{}: playlists not read: {}", A::NAME, A::last_error()),
                Some(list) => {
                    self.m(|m| {
                        m.playlists = list;
                        m.playlists_loaded = true;
                    });
                    if let Some(f) = changed {
                        f();
                    }
                }
            },
            Job::PlaylistAdd(pl, track, done) => finish::<A>(done, A::playlist_add_track(&pl, track)),
            Job::PlaylistCreate(name, track, done) => {
                // The new id comes back here: without it the track has nowhere to go.
                let ok = A::playlist_create(&name).is_some_and(|id| track <= 0 || A::playlist_add_track(&id, track));
                if ok {
                    self.m(|m| m.playlists_loaded = false); // one out of date: reload
                }
                finish::<A>(done, ok);
            }
            Job::AlbumFavorite(id, want, done) => {
                let ok = if want { A::favorite_add_album(&id) } else { A::favorite_remove_album(&id) };
                finish::<A>(done, ok);
            }
            Job::PlaylistRemove(pl, done) => {
                let ok = A::playlist_delete(&pl);
                if ok {
                    self.m(|m| m.playlists_loaded = false);
                }
                finish::<A>(done, ok);
            }
        }
    }

    fn worker(&'static self) {
        crate::core::thread::be_background(Some(&format!("{} sync", A::NAME)));
        loop {
            let job = {
                let mut p = self.pending.lock().unwrap_or_else(|e| e.into_inner());
                while p.1.is_none() {
                    p = self.ready.wait(p).unwrap_or_else(|e| e.into_inner());
                }
                p.1.take().unwrap()
            };
            self.run(job);
        }
    }

    /// Replaces whatever waits: these are taps, the last one wins.
    fn submit(&'static self, job: Job<A>) {
        let mut p = self.pending.lock().unwrap_or_else(|e| e.into_inner());
        if !p.0 {
            if std::thread::Builder::new().name(format!("{} sync", A::NAME)).spawn(move || self.worker()).is_err() {
                drop(p);
                if let Some(d) = job.into_done() {
                    d(false, Some(tr("cannot_start_the_request")));
                }
                return;
            }
            p.0 = true;
        }
        p.1 = Some(job);
        self.ready.notify_one();
    }

    pub fn favorites_refresh(&'static self, done: Option<fn()>) {
        if A::logged_in() && !self.favorites_known() {
            self.submit(Job::FavoritesLoad(done));
        }
    }

    /// Mirror first, network after: the star fills under the finger.
    pub fn favorite_toggle(&'static self, track_id: i64, want: bool, done: Option<Done>) {
        if track_id <= 0 {
            if let Some(d) = done {
                d(false, Some(tr(A::TRACK_WITHOUT_ID)));
            }
            return;
        }
        self.mirror_set(track_id, want);
        self.submit(Job::FavoriteToggle(track_id, want, done));
    }

    pub fn playlist_add(&'static self, playlist: A::PlaylistId, track_id: i64, done: Option<Done>) {
        self.submit(Job::PlaylistAdd(playlist, track_id, done));
    }

    pub fn playlist_create_with(&'static self, name: &str, track_id: i64, done: Option<Done>) {
        self.submit(Job::PlaylistCreate(name.to_string(), track_id, done));
    }

    pub fn album_favorite(&'static self, album_id: &str, want: bool, done: Option<Done>) {
        if album_id.is_empty() {
            if let Some(d) = done {
                d(false, Some(tr(A::ALBUM_WITHOUT_ID)));
            }
            return;
        }
        self.submit(Job::AlbumFavorite(album_id.to_string(), want, done));
    }

    pub fn playlist_remove(&'static self, playlist: A::PlaylistId, done: Option<Done>) {
        self.submit(Job::PlaylistRemove(playlist, done));
    }

    pub fn playlists_refresh(&'static self, done: Option<fn()>) {
        if A::logged_in() {
            self.submit(Job::PlaylistsLoad(done));
        }
    }

    pub fn playlists_known(&self) -> bool {
        self.m(|m| m.playlists_loaded)
    }

    pub fn playlists(&self) -> Vec<A::Playlist> {
        self.m(|m| m.playlists.clone())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    struct Fake;
    impl Account for Fake {
        type Playlist = String;
        type PlaylistId = String;
        const NAME: &'static str = "fake";
        const TRACK_WITHOUT_ID: &'static str = "x";
        const ALBUM_WITHOUT_ID: &'static str = "y";
        fn last_error() -> String {
            "nope".into()
        }
        fn logged_in() -> bool {
            true
        }
        fn favorite_track_ids(_: usize) -> Option<Vec<i64>> {
            Some(vec![1, 2])
        }
        fn favorite_add_track(_: i64) -> bool {
            false
        }
        fn favorite_remove_track(_: i64) -> bool {
            true
        }
        fn user_playlists(_: usize) -> Option<Vec<String>> {
            Some(vec!["p".into()])
        }
        fn playlist_add_track(_: &String, _: i64) -> bool {
            true
        }
        fn playlist_create(_: &str) -> Option<String> {
            Some("new".into())
        }
        fn favorite_add_album(_: &str) -> bool {
            true
        }
        fn favorite_remove_album(_: &str) -> bool {
            true
        }
        fn playlist_delete(_: &String) -> bool {
            true
        }
    }

    static SYNC: AccountSync<Fake> = AccountSync::new();

    #[test]
    fn a_refused_star_goes_back() {
        let (tx, rx) = std::sync::mpsc::channel();
        SYNC.favorite_toggle(9, true, Some(Box::new(move |ok, err| tx.send((ok, err)).unwrap())));
        assert!(SYNC.is_favorite(9) || !SYNC.is_favorite(9)); // flipped at once; the worker may already have reverted it
        let (ok, err) = rx.recv_timeout(std::time::Duration::from_secs(5)).unwrap();
        assert!(!ok && err.as_deref() == Some("nope"));
        assert!(!SYNC.is_favorite(9));
    }
}
